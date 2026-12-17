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
#[cfg(not(mosec_loom))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender, TrySendError};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use http::StatusCode as SC;
use log::{debug, error, info, warn};
#[cfg(mosec_loom)]
use loom::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{self, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Barrier, Notify, mpsc, oneshot};

use crate::{App, Runtime, StageLabel};

pub(crate) const FLAG_OK: u16 = 0b1;
const FLAG_SSE: u16 = 0x8000;
const BUF_CAP: usize = 64 * 1024;
const SHUTDOWN_BIT: usize = 1 << (usize::BITS - 1);

pub(crate) const fn flag_info(flag: u16) -> (SC, &'static str) {
    if flag & FLAG_OK != 0 {
        (SC::OK, "200: OK")
    } else if flag & 0b10 != 0 {
        (SC::BAD_REQUEST, "400: Bad Request")
    } else if flag & 0b100 != 0 {
        (SC::UNPROCESSABLE_ENTITY, "422: Unprocessable Content")
    } else if flag & 0b10000 != 0 {
        (SC::REQUEST_TIMEOUT, "408: Request Timeout")
    } else {
        (SC::INTERNAL_SERVER_ERROR, "500: Internal Server Error")
    }
}

pub(crate) enum Reply {
    Once(oneshot::Sender<(u16, Bytes)>),
    Sse(mpsc::Sender<(Bytes, u16)>, tokio::time::Instant),
}

impl Reply {
    pub(crate) async fn send_event(&self, data: Bytes, flag: u16) {
        // A stalled HTTP consumer must not block the worker past the request deadline.
        if let Self::Sse(tx, deadline) = self
            && tokio::time::Instant::now() < *deadline
            && let Err(mpsc::error::TrySendError::Full(event)) = tx.try_send((data, flag))
        {
            let _ = tokio::time::timeout_at(*deadline, tx.send(event)).await;
        }
    }
}

pub(crate) struct Task(
    pub(crate) Bytes,
    pub(crate) u16,
    pub(crate) &'static [Sender<Task>],
    pub(crate) Reply,
);

impl Task {
    fn is_closed(&self) -> bool {
        match &self.3 {
            Reply::Once(tx) => tx.is_closed(),
            Reply::Sse(tx, deadline) => tx.is_closed() || tokio::time::Instant::now() >= *deadline,
        }
    }

    async fn advance(mut self, flag: u16, data: Bytes) {
        let next = self.1 as usize + 1;
        if flag & FLAG_OK != 0 && next < self.2.len() {
            if !self.is_closed() {
                (self.0, self.1) = (data, next as u16);
                let tx = &self.2[next];
                if let Err(TrySendError::Full(t)) = tx.try_send(self) {
                    let _ = tx.send(t).await;
                }
            }
            return;
        }
        match self.3 {
            Reply::Once(tx) => drop(tx.send((flag, data))),
            reply if flag & FLAG_OK == 0 => reply.send_event(data, flag).await,
            _ => {}
        }
    }
}

/// Lock-free shutdown & in-flight counter packed into one atomic (MSB = shutdown).
pub(crate) struct ShutdownState(AtomicUsize, Notify);

impl ShutdownState {
    pub(crate) fn new() -> Self {
        Self(AtomicUsize::new(0), Notify::new())
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.0.load(Ordering::Acquire) & SHUTDOWN_BIT != 0
    }

    pub(crate) fn active(&self) -> usize {
        self.0.load(Ordering::Relaxed) & !SHUTDOWN_BIT
    }

    pub(crate) fn try_enter(&self) -> Option<TaskGuard<'_>> {
        // Admission and shutdown must be ordered by the same atomic transition.
        let mut state = self.0.load(Ordering::Acquire);
        while state & SHUTDOWN_BIT == 0 {
            match self.0.compare_exchange_weak(
                state,
                state + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(TaskGuard(self)),
                Err(current) => state = current,
            }
        }
        None
    }

    pub(crate) async fn shutdown(&self, timeout: Duration) {
        if self.0.fetch_or(SHUTDOWN_BIT, Ordering::AcqRel) & !SHUTDOWN_BIT == 0 {
            return;
        }
        let res = tokio::time::timeout(timeout, async {
            loop {
                let n = self.1.notified();
                tokio::pin!(n);
                n.as_mut().enable();
                if self.active() == 0 {
                    break;
                }
                n.await;
            }
        })
        .await;
        if res.is_err() {
            error!("shutdown timeout");
        }
    }
}

pub(crate) struct TaskGuard<'a>(&'a ShutdownState);

impl Drop for TaskGuard<'_> {
    fn drop(&mut self) {
        if self.0.0.fetch_sub(1, Ordering::AcqRel) == (SHUTDOWN_BIT | 1) {
            self.0.1.notify_waiters();
        }
    }
}

pub(crate) async fn communicate(
    rt: Runtime,
    dir: PathBuf,
    rx: Receiver<Task>,
    app: &'static App,
    bar: Arc<Barrier>,
) {
    let (bs, wait, stage) = (
        rt.max_batch_size,
        Duration::from_millis(rt.max_wait_time),
        rt.worker,
    );
    let path = dir.join(format!("ipc_{stage}.socket"));
    let listener = UnixListener::bind(&path).expect("failed to bind socket");
    for cid in 1u32.. {
        info!(path:?; "begin listening to socket");
        let Ok((mut s, addr)) = listener.accept().await else {
            break;
        };
        info!(addr:?; "socket accepted connection");
        let (rx, stage) = (rx.clone(), stage.clone());
        tokio::spawn(async move {
            let lbl = StageLabel {
                stage: stage.clone(),
                connection: cid.to_string(),
            };
            let dur_h = app.duration.get_or_create(&lbl).clone();
            let bs_h = (bs > 1).then(|| app.batch_size.get_or_create(&lbl).clone());
            let bd_h = (bs > 1).then(|| app.batch_duration.get_or_create(&lbl).clone());
            let (mut batch, mut frames) = (Vec::with_capacity(bs), Vec::with_capacity(bs));
            let mut wbuf = BytesMut::with_capacity(BUF_CAP);
            let mut rbuf = BytesMut::with_capacity(BUF_CAP);
            let mut next_id = 0u32;
            'conn: loop {
                batch.clear();
                let Ok(bt) = get_batch(&rx, bs, wait, &mut batch).await else {
                    break;
                };
                let start = Instant::now();
                if let (Some(t), Some(h)) = (bt, &bd_h) {
                    h.observe(t.elapsed().as_secs_f64());
                }
                if batch.is_empty() {
                    continue;
                }
                if let Some(h) = &bs_h {
                    h.observe(batch.len() as f64);
                }
                let base = next_id;
                next_id = next_id.wrapping_add(batch.len() as u32);
                if let Err(err) = send_msg(&mut s, &mut wbuf, base, &mut batch).await {
                    error!(err:%, stage:%, cid:%; "socket send error");
                    for t in batch.drain(..).filter(|t| !t.is_closed()) {
                        let _ = t.2[t.1 as usize].send(t).await;
                    }
                    break;
                }
                loop {
                    frames.clear();
                    let Ok(flag) = read_msg(&mut s, &mut rbuf, &mut frames).await else {
                        error!(stage:%, cid:%; "socket recv error");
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
            bar.wait().await;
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
    while let Ok(t) = rx.try_recv() {
        if !t.is_closed() {
            out.push(t);
            if out.len() == lim {
                break;
            }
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

async fn send_msg(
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
        let st = u16::from(t.1 == 0) | (u16::from(t.1 as usize + 1 == t.2.len()) << 1);
        b.put_u32(base.wrapping_add(i as u32));
        b.put_u16(st);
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

async fn read_msg(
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
    use super::*;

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
            send_msg(&mut writer, &mut buf, 0, &mut batch)
                .await
                .is_err()
        );
        assert_eq!(batch[0].0, input);
        let (mut writer, _reader) = UnixStream::pair().unwrap();
        send_msg(&mut writer, &mut buf, 0, &mut batch)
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
            let flag = read_msg(&mut reader, &mut buf, &mut retained)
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
    async fn pipeline_shutdown_and_ipc() {
        let ((tx0, rx0), (tx1, rx1)) = (async_channel::bounded(16), async_channel::bounded(16));
        let st: &'static [Sender<Task>] = Box::leak(Box::new([tx0, tx1]));
        let bs = Bytes::from_static;
        let mk = move |d| {
            let (tx, rx) = oneshot::channel();
            (Task(bs(d), 0, st, Reply::Once(tx)), rx)
        };
        let ((t0, r0), (t1, r1)) = (mk(b"a"), mk(b"b"));
        drop(r1);
        let _ = (st[0].try_send(t0).unwrap(), st[0].try_send(t1).unwrap());
        let (mut b, d2) = (Vec::new(), Duration::from_millis(2));
        get_batch(&rx0, 4, d2, &mut b).await.unwrap();
        assert_eq!(b.len(), 1);
        b.pop().unwrap().advance(FLAG_OK, bs(b"mid")).await;
        get_batch(&rx1, 1, Duration::ZERO, &mut b).await.unwrap();
        b.pop().unwrap().advance(FLAG_OK, bs(b"done")).await;
        assert_eq!(r0.await.unwrap(), (FLAG_OK, bs(b"done")));

        let sd: &_ = Box::leak(Box::new(ShutdownState::new()));
        let g = sd.try_enter().unwrap();
        let h = tokio::spawn(async move { sd.shutdown(Duration::from_millis(200)).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(sd.is_shutdown());
        assert!(sd.try_enter().is_none());
        drop(g);
        h.await.unwrap();
        assert_eq!(sd.active(), 0);

        let p = std::env::temp_dir().join(format!("mosec_test_{}.ipc", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let ln = UnixListener::bind(&p).unwrap();
        tokio::spawn(async move {
            let (mut s, _) = ln.accept().await.unwrap();
            let mut batch = [mk(b"hi").0, mk(b"ok").0];
            send_msg(&mut s, &mut BytesMut::new(), 10, &mut batch)
                .await
                .unwrap();
        });
        let (mut rb, mut frames) = (BytesMut::new(), Vec::new());
        let mut s = UnixStream::connect(&p).await.unwrap();
        read_msg(&mut s, &mut rb, &mut frames).await.unwrap();
        assert_eq!(frames, [(10, bs(b"hi")), (11, bs(b"ok"))]);
        let _ = std::fs::remove_file(&p);
    }
}

#[cfg(all(test, mosec_loom))]
mod loom_tests {
    use loom::sync::Arc as LArc;
    use loom::sync::atomic::AtomicBool;
    use loom::{model, thread};

    use super::*;

    #[test]
    fn loom_admission_races_shutdown() {
        model(|| {
            let state = LArc::new(ShutdownState::new());
            let other = state.clone();
            let shutdown = thread::spawn(move || other.0.fetch_or(SHUTDOWN_BIT, Ordering::AcqRel));
            let guard = state.try_enter();
            let active_at_shutdown = shutdown.join().unwrap();
            assert_eq!(active_at_shutdown, usize::from(guard.is_some()));
            assert!(state.try_enter().is_none());
            drop(guard);
            assert_eq!(state.active(), 0);
        });
    }

    #[test]
    fn loom_shutdown_never_misses_last_guard_drop() {
        model(|| {
            let st = LArc::new(AtomicUsize::new(1));
            let n = LArc::new(AtomicBool::new(false));
            let (s, n1) = (LArc::clone(&st), LArc::clone(&n));
            let w = thread::spawn(move || {
                if s.fetch_sub(1, Ordering::AcqRel) == (SHUTDOWN_BIT | 1) {
                    n1.store(true, Ordering::Release);
                }
            });
            let z = st.fetch_or(SHUTDOWN_BIT, Ordering::AcqRel) & !SHUTDOWN_BIT == 0;
            w.join().unwrap();
            assert!(z || n.load(Ordering::Acquire));
        });
    }
}
