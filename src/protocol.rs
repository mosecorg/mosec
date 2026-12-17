// Copyright 2022 MOSEC Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use log::{debug, error, info, warn};
use tokio::io::{self, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Barrier;

use crate::metrics::{Metrics, StageConnectionLabel};
use crate::tasks::{FLAG_OK, FLAG_SSE, Task};

const BUF_CAP: usize = 64 * 1024;

pub(crate) async fn communicate(
    path: PathBuf,
    batch_size: usize,
    wait_time: Duration,
    stage_name: String,
    receiver: Receiver<Task>,
    barrier: Arc<Barrier>,
) {
    let listener = UnixListener::bind(&path).expect("failed to bind to the socket");
    for cid in 1u32.. {
        info!(path:?; "begin listening to socket");
        let Ok((mut stream, addr)) = listener.accept().await else {
            error!(stage_name:%, cid:%; "socket failed to accept the connection");
            break;
        };
        info!(addr:?; "socket accepted connection from");
        let (rx, stage) = (receiver.clone(), stage_name.clone());
        tokio::spawn(async move {
            let m = Metrics::global();
            let lbl = StageConnectionLabel {
                stage: stage.clone(),
                connection: cid.to_string(),
            };
            let dur_h = m.duration.get_or_create(&lbl).clone();
            let bs_h = (batch_size > 1).then(|| m.batch_size.get_or_create(&lbl).clone());
            let bd_h = (batch_size > 1).then(|| m.batch_duration.get_or_create(&lbl).clone());
            let (mut batch, mut frames) = (
                Vec::with_capacity(batch_size),
                Vec::with_capacity(batch_size),
            );
            let mut wbuf = BytesMut::with_capacity(BUF_CAP);
            let mut rbuf = BytesMut::with_capacity(BUF_CAP);
            let mut next_id = 0u32;

            'conn: loop {
                batch.clear();
                let Ok(bt) = get_batch(&rx, batch_size, wait_time, &mut batch).await else {
                    break;
                };
                if let (Some(t), Some(h)) = (bt, &bd_h) {
                    h.observe(t.elapsed().as_secs_f64());
                }
                if batch.is_empty() {
                    continue;
                }
                let start = Instant::now();
                if let Some(h) = &bs_h {
                    h.observe(batch.len() as f64);
                }
                let base = next_id;
                next_id = next_id.wrapping_add(batch.len() as u32);
                if let Err(err) = send_message(&mut stream, &mut wbuf, base, &mut batch).await {
                    error!(err:%, stage:%, cid:%; "socket send message error");
                    for t in batch.drain(..).filter(|t| !t.is_closed()) {
                        let _ = t.2[t.1 as usize].send(t).await;
                    }
                    break;
                }
                loop {
                    frames.clear();
                    let Ok(flag) = read_message(&mut stream, &mut rbuf, &mut frames).await else {
                        error!(stage:%, cid:%; "socket receive message error");
                        break 'conn;
                    };
                    if flag & FLAG_SSE != 0 {
                        for (id, p) in frames.drain(..) {
                            if let Some(task) = batch.get(id.wrapping_sub(base) as usize) {
                                task.3.send_event(p, FLAG_OK).await;
                            }
                        }
                        continue;
                    }
                    for (t, (_, p)) in batch.drain(..).zip(frames.drain(..)) {
                        t.advance(flag, p).await;
                    }
                    if flag & FLAG_OK != 0 {
                        dur_h.observe(start.elapsed().as_secs_f64());
                    } else {
                        warn!(flag, stage:%, cid:%; "abnormal tasks");
                    }
                    break;
                }
            }
        });
        if cid == 1 {
            barrier.wait().await;
        }
    }
}

async fn get_batch(
    rx: &Receiver<Task>,
    lim: usize,
    wait: Duration,
    out: &mut Vec<Task>,
) -> Result<Option<Instant>, async_channel::RecvError> {
    while out.is_empty() {
        let t = rx.recv().await?;
        if !t.is_closed() {
            out.push(t);
        }
    }
    if lim <= 1 {
        return Ok(None);
    }
    let start = Instant::now();
    // Drain immediately queued tasks synchronously before arming any timer.
    while out.len() < lim
        && let Ok(t) = rx.try_recv()
    {
        if !t.is_closed() {
            out.push(t);
        }
    }
    if out.len() < lim && !wait.is_zero() {
        // The wait budget starts with the first task, before draining the queue.
        let deadline = tokio::time::Instant::from_std(start) + wait;
        let _ = tokio::time::timeout_at(deadline, async {
            while out.len() < lim
                && let Ok(t) = rx.recv().await
            {
                if !t.is_closed() {
                    out.push(t);
                }
            }
        })
        .await;
    }
    // Earlier arrivals may have timed out while we waited for the rest of the batch.
    out.retain(|task| !task.is_closed());
    debug!("batch size: {}/{}", out.len(), lim);
    Ok(Some(start))
}

async fn send_message(
    s: &mut UnixStream,
    b: &mut BytesMut,
    base: u32,
    batch: &mut [Task],
) -> io::Result<()> {
    b.clear();
    b.reserve(4 + batch.len() * 10 + batch.iter().map(|t| t.0.len()).sum::<usize>());
    b.put_u16(0);
    b.put_u16(batch.len() as u16);
    for (i, t) in batch.iter().enumerate() {
        b.put_u32(base.wrapping_add(i as u32));
        b.put_u16(t.encode_state());
        b.put_u32(t.0.len() as u32);
        b.extend_from_slice(&t.0);
    }
    s.write_all(b).await?;
    // Failed writes are retried with the original input. After success only routing
    // and reply metadata are needed while the worker runs inference.
    for task in batch {
        task.0 = Bytes::new();
    }
    Ok(())
}

async fn read_message(
    s: &mut UnixStream,
    b: &mut BytesMut,
    out: &mut Vec<(u32, Bytes)>,
) -> io::Result<u16> {
    async fn fill(s: &mut UnixStream, b: &mut BytesMut, n: usize) -> io::Result<()> {
        // Reuse the tail even when earlier payloads still share the allocation.
        if b.capacity() < n {
            b.reserve((n - b.len()).max(BUF_CAP));
        }
        while b.len() < n {
            if s.read_buf(b).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(())
    }
    if b.is_empty() && b.capacity() > 1024 * 1024 {
        *b = BytesMut::with_capacity(BUF_CAP);
    }
    fill(s, b, 4).await?;
    let (flag, num) = (b.get_u16(), b.get_u16());
    for _ in 0..num {
        fill(s, b, 10).await?;
        let (id, _, len) = (b.get_u32(), b.get_u16(), b.get_u32() as usize);
        fill(s, b, len).await?;
        out.push((id, b.split_to(len).freeze()));
    }
    Ok(flag)
}

#[cfg(test)]
mod tests {
    use std::env;

    use async_channel::Sender;
    use tokio::sync::oneshot;

    use super::*;
    use crate::tasks::Reply;

    #[tokio::test]
    async fn cancelled_while_batching() {
        let (tx, rx) = async_channel::bounded(1);
        let (reply, client) = oneshot::channel();
        tx.try_send(Task(Bytes::new(), 0, &[], Reply::Once(reply)))
            .unwrap();
        let mut batch = Vec::new();
        let (result, ()) = tokio::join!(
            biased;
            get_batch(&rx, 2, Duration::from_secs(1), &mut batch),
            async {
                assert!(rx.is_empty());
                drop(client);
                tx.close();
            }
        );
        result.unwrap();
        assert!(batch.is_empty());
    }

    #[tokio::test]
    async fn release_inputs_only_after_successful_write() {
        let (mut writer, reader) = UnixStream::pair().unwrap();
        drop(reader);
        let (reply, _client) = oneshot::channel();
        let input = Bytes::from_static(b"image");
        let mut batch = [Task(input.clone(), 0, &[], Reply::Once(reply))];
        let mut buf = BytesMut::new();
        assert!(
            send_message(&mut writer, &mut buf, 0, &mut batch)
                .await
                .is_err()
        );
        assert_eq!(batch[0].0, input);
        let (mut writer, _reader) = UnixStream::pair().unwrap();
        send_message(&mut writer, &mut buf, 0, &mut batch)
            .await
            .unwrap();
        assert!(batch[0].0.is_empty());
    }

    #[tokio::test]
    async fn read_reuses_tail_with_outstanding_payloads() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let mut buf = BytesMut::with_capacity(BUF_CAP);
        let mut retained = Vec::new();
        for value in 0..16u8 {
            // Write separately so every frame requires a socket refill.
            let mut frame = BytesMut::new();
            frame.put_u16(FLAG_SSE);
            frame.put_u16(1);
            frame.put_u32(1);
            frame.put_u16(0);
            frame.put_u32(1);
            frame.put_u8(value);
            writer.write_all(&frame).await.unwrap();

            let capacity = buf.capacity();
            let flag = read_message(&mut reader, &mut buf, &mut retained)
                .await
                .unwrap();
            assert_eq!(flag, FLAG_SSE);
            assert_eq!(buf.capacity(), capacity - frame.len());
        }
        for (value, (_, payload)) in retained.iter().enumerate() {
            assert_eq!(payload[..], [value as u8]);
        }
    }

    #[tokio::test]
    async fn get_batch_and_stream_roundtrip() {
        let (tx, rx) = async_channel::bounded(16);
        let stages: &'static [Sender<Task>] = Box::leak(Box::new([tx]));
        let bs = Bytes::from_static;
        let mk = move |d| {
            let (rtx, rrx) = oneshot::channel();
            (Task(bs(d), 0, stages, Reply::Once(rtx)), rrx)
        };
        let ((t0, _r0), (t1, r1)) = (mk(b"a"), mk(b"b"));
        drop(r1);
        stages[0].try_send(t0).unwrap();
        stages[0].try_send(t1).unwrap();
        let mut batch = Vec::new();
        get_batch(&rx, 4, Duration::from_millis(2), &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 1);

        let path = env::temp_dir().join(format!("mosec_test_{}.ipc", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let ln = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (mut s, _) = ln.accept().await.unwrap();
            let mut b = [mk(b"hi").0, mk(b"ok").0];
            send_message(&mut s, &mut BytesMut::new(), 10, &mut b)
                .await
                .unwrap();
        });
        let mut s = UnixStream::connect(&path).await.unwrap();
        let (mut rb, mut frames) = (BytesMut::new(), Vec::new());
        read_message(&mut s, &mut rb, &mut frames).await.unwrap();
        assert_eq!(frames, [(10, bs(b"hi")), (11, bs(b"ok"))]);
        let _ = std::fs::remove_file(&path);
    }
}
