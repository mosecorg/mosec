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
use crate::tasks::{TaskCode, TaskManager};

const BIT_STATUS_OK: u16 = 0b1;
const BIT_STATUS_BAD_REQ: u16 = 0b10;
const BIT_STATUS_VALIDATION_ERR: u16 = 0b100;
const BIT_STATUS_TIMEOUT_ERR: u16 = 0b10000;
const BIT_STATUS_STREAM_EVENT: u16 = 0b1000000000000000;
const BUF_CAP: usize = 64 * 1024;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn communicate(
    path: PathBuf,
    batch_size: usize,
    wait_time: Duration,
    stage_name: String,
    receiver: Receiver<u32>,
    barrier: Arc<Barrier>,
) {
    let listener = UnixListener::bind(&path).expect("failed to bind to the socket");
    let mut connection_id: u32 = 0;
    loop {
        connection_id += 1;
        let receiver_clone = receiver.clone();
        let stage_name_label = stage_name.clone();
        let connection_id_label = connection_id.to_string();
        info!(path:?; "begin listening to socket");
        match listener.accept().await {
            Ok((mut stream, addr)) => {
                info!(addr:?; "socket accepted connection from");
                tokio::spawn(async move {
                    let mut code: TaskCode = TaskCode::InternalError;
                    let mut ids: Vec<u32> = Vec::with_capacity(batch_size);
                    let mut data: Vec<Bytes> = Vec::with_capacity(batch_size);
                    let mut states: Vec<u16> = Vec::with_capacity(batch_size);
                    let mut write_buf = BytesMut::with_capacity(BUF_CAP);
                    let mut read_buf = BytesMut::with_capacity(BUF_CAP);
                    let task_manager = TaskManager::global();
                    let metrics = Metrics::global();
                    let metric_label = StageConnectionLabel {
                        stage: stage_name_label.clone(),
                        connection: connection_id_label,
                    };
                    let dur_h = metrics.duration.get_or_create(&metric_label).clone();
                    let bs_h = (batch_size > 1)
                        .then(|| metrics.batch_size.get_or_create(&metric_label).clone());
                    let bd_h = (batch_size > 1)
                        .then(|| metrics.batch_duration.get_or_create(&metric_label).clone());

                    'conn: loop {
                        ids.clear();
                        data.clear();
                        states.clear();
                        let Ok(batch_timer) =
                            get_batch(&receiver_clone, batch_size, &mut ids, wait_time).await
                        else {
                            break;
                        };
                        if let (Some(timer), Some(h)) = (batch_timer, &bd_h) {
                            h.observe(timer.elapsed().as_secs_f64());
                        }
                        // Start recording duration after receiving the first task.
                        let start_timer = Instant::now();
                        task_manager.get_multi_tasks_data(&mut ids, &mut data, &mut states);
                        if data.is_empty() {
                            continue;
                        }
                        if let Some(h) = &bs_h {
                            h.observe(data.len() as f64);
                        }
                        if let Err(err) =
                            send_message(&mut stream, &mut write_buf, &ids, &data, &states).await
                        {
                            error!(err:%, stage_name_label:%, connection_id:%; "socket send message error");
                            info!(
                                "service failed to write data to stream, will try to send task \
                                 back to see if other thread can handle it"
                            );
                            for id in &ids {
                                task_manager.send_task(id).await;
                            }
                            break;
                        }
                        debug!(stage_name_label:%, connection_id:%; "socket finished to send message");

                        loop {
                            ids.clear();
                            data.clear();
                            states.clear();
                            if let Err(err) = read_message(
                                &mut stream,
                                &mut read_buf,
                                &mut code,
                                &mut ids,
                                &mut data,
                                &mut states,
                            )
                            .await
                            {
                                error!(err:%, stage_name_label:%, connection_id:%; "socket receive message error");
                                break 'conn;
                            }
                            debug!(stage_name_label:%, connection_id:%; "socket finished to read message");
                            if code == TaskCode::StreamEvent {
                                send_stream_event(&ids, &data).await;
                                continue;
                            }
                            break;
                        }
                        task_manager.update_multi_tasks(code, &ids, &data).await;
                        match code {
                            TaskCode::Normal => {
                                for id in &ids {
                                    task_manager.send_task(id).await;
                                }
                                dur_h.observe(start_timer.elapsed().as_secs_f64());
                            }
                            _ => {
                                warn!(
                                    ids:?,
                                    code:?,
                                    stage_name_label:?,
                                    connection_id:?;
                                    "abnormal tasks, check Python log for more details"
                                );
                            }
                        }
                    }
                });
                // Ensure every stage is properly initialized (including warmup).
                if connection_id == 1 {
                    barrier.wait().await;
                }
            }
            Err(err) => {
                error!(err:%, stage_name:%, connection_id:%; "socket failed to accept the connection");
                break;
            }
        }
    }
}

async fn send_stream_event(ids: &[u32], data: &[Bytes]) {
    let task_manager = TaskManager::global();
    debug!("sending stream event");
    for (id, data) in ids.iter().zip(data.iter()) {
        match task_manager.get_stream_sender(id) {
            Some(sender) => {
                if let Err(err) = sender.send((data.clone(), TaskCode::Normal)).await {
                    info!(err:%, id:%; "failed to send stream event");
                }
            }
            None => {
                info!(id:%; "stream sender not found");
            }
        }
    }
}

async fn read_message(
    stream: &mut UnixStream,
    buf: &mut BytesMut,
    code: &mut TaskCode,
    ids: &mut Vec<u32>,
    data: &mut Vec<Bytes>,
    states: &mut Vec<u16>,
) -> Result<(), io::Error> {
    async fn fill(s: &mut UnixStream, b: &mut BytesMut, need: usize) -> io::Result<()> {
        // Reuse the tail even when earlier payloads still share the allocation.
        if b.capacity() < need {
            b.reserve((need - b.len()).max(BUF_CAP));
        }
        while b.len() < need {
            if s.read_buf(b).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(())
    }

    if buf.is_empty() && buf.capacity() > 1024 * 1024 {
        *buf = BytesMut::with_capacity(BUF_CAP);
    }
    fill(stream, buf, 4).await?;
    let flag = buf.get_u16();
    let num = buf.get_u16();

    *code = if flag & BIT_STATUS_OK > 0 {
        TaskCode::Normal
    } else if flag & BIT_STATUS_BAD_REQ > 0 {
        TaskCode::BadRequestError
    } else if flag & BIT_STATUS_VALIDATION_ERR > 0 {
        TaskCode::ValidationError
    } else if flag & BIT_STATUS_TIMEOUT_ERR > 0 {
        TaskCode::TimeoutError
    } else if flag & BIT_STATUS_STREAM_EVENT > 0 {
        TaskCode::StreamEvent
    } else {
        TaskCode::InternalError
    };
    debug!(flag:?; "read message");

    for _ in 0..num {
        fill(stream, buf, 10).await?;
        let id = buf.get_u32();
        let state = buf.get_u16();
        let length = buf.get_u32() as usize;
        fill(stream, buf, length).await?;
        ids.push(id);
        states.push(state);
        data.push(buf.split_to(length).freeze());
    }
    let byte_size = data.iter().fold(0, |acc, x| acc + x.len());
    debug!(
        ids:?,
        code:?,
        num:?,
        flag:?,
        byte_size:?;
        "received tasks from the socket"
    );
    Ok(())
}

async fn get_batch(
    receiver: &Receiver<u32>,
    batch_size: usize,
    ids: &mut Vec<u32>,
    wait_time: Duration,
) -> Result<Option<Instant>, async_channel::RecvError> {
    let id = receiver.recv().await?;
    ids.push(id);
    if batch_size <= 1 {
        return Ok(None);
    }
    let start_time = Instant::now();
    // Drain immediately queued tasks synchronously before arming any timer.
    while ids.len() < batch_size
        && let Ok(id) = receiver.try_recv()
    {
        ids.push(id);
    }
    if ids.len() < batch_size && !wait_time.is_zero() {
        // The wait budget starts with the first task, before draining the queue.
        let deadline = tokio::time::Instant::from_std(start_time) + wait_time;
        let _ = tokio::time::timeout_at(deadline, async {
            while ids.len() < batch_size
                && let Ok(id) = receiver.recv().await
            {
                ids.push(id);
            }
        })
        .await;
    }
    debug!("batch size: {}/{}", ids.len(), batch_size);
    Ok(Some(start_time))
}

async fn send_message(
    stream: &mut UnixStream,
    buffer: &mut BytesMut,
    ids: &[u32],
    data: &[Bytes],
    states: &[u16],
) -> Result<(), io::Error> {
    let payload_total: usize = data.iter().map(Bytes::len).sum();
    buffer.clear();
    buffer.reserve(4 + ids.len() * 10 + payload_total);
    buffer.put_u16(0); // flag
    buffer.put_u16(ids.len() as u16);
    for i in 0..ids.len() {
        buffer.put_u32(ids[i]);
        buffer.put_u16(states[i]);
        buffer.put_u32(data[i].len() as u32);
        buffer.extend_from_slice(&data[i]);
    }
    stream.write_all(buffer).await?;
    debug!(ids:?, batch_size = ids.len(), byte_size = buffer.len(); "send data to the socket");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{env, vec};

    use super::*;

    #[tokio::test]
    async fn get_batch_from_channel() {
        let (sender, receiver) = async_channel::bounded(64);
        let wait = Duration::from_millis(1);
        for i in 0..32 {
            sender.send(i as u32).await.expect("sender is closed");
        }

        let mut ids = Vec::new();
        get_batch(&receiver, 8, &mut ids, wait).await.unwrap();
        assert_eq!(ids, vec![0, 1, 2, 3, 4, 5, 6, 7]);

        ids.clear();
        get_batch(&receiver, 1, &mut ids, wait).await.unwrap();
        assert_eq!(ids, vec![8]);

        ids.clear();
        get_batch(&receiver, 20, &mut ids, wait).await.unwrap();
        assert_eq!(ids.len(), 20);

        ids.clear();
        get_batch(&receiver, 8, &mut ids, wait).await.unwrap();
        assert_eq!(ids, vec![29, 30, 31]);

        // channel is empty
        ids.clear();
        let fut = tokio::time::timeout(wait * 2, get_batch(&receiver, 1, &mut ids, wait)).await;
        assert!(fut.is_err());

        sender.send(0).await.expect("sender is closed");
        ids.clear();
        get_batch(&receiver, 1, &mut ids, wait).await.unwrap();
        assert_eq!(ids, vec![0]);
    }

    #[tokio::test]
    async fn read_reuses_tail_with_outstanding_payloads() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let mut buf = BytesMut::with_capacity(BUF_CAP);
        let mut retained = Vec::new();
        for value in 0..16u8 {
            // Write separately so every frame requires a socket refill.
            let mut frame = BytesMut::new();
            frame.put_u16(BIT_STATUS_STREAM_EVENT);
            frame.put_u16(1);
            frame.put_u32(1);
            frame.put_u16(0);
            frame.put_u32(1);
            frame.put_u8(value);
            writer.write_all(&frame).await.unwrap();

            let capacity = buf.capacity();
            let mut code = TaskCode::InternalError;
            let mut data = Vec::new();
            read_message(
                &mut reader,
                &mut buf,
                &mut code,
                &mut Vec::new(),
                &mut data,
                &mut Vec::new(),
            )
            .await
            .unwrap();
            assert_eq!(code, TaskCode::StreamEvent);
            assert_eq!(buf.capacity(), capacity - frame.len());
            retained.extend(data);
        }
        for (value, payload) in retained.iter().enumerate() {
            assert_eq!(payload[..], [value as u8]);
        }
    }

    #[tokio::test]
    async fn stream_read_write() {
        let path = env::temp_dir().join("mosec_test.ipc");
        if path.exists() {
            std::fs::remove_file(&path).expect("remove file error");
        }
        let listener = UnixListener::bind(&path).expect("bind error");
        let ids = vec![0u32, 1];
        let data = vec![Bytes::from_static(b"hello"), Bytes::from_static(b"world")];
        let states = vec![1u16, 2];

        let ids_clone = ids.clone();
        let data_clone = data.clone();
        let states_clone = states.clone();
        tokio::spawn(async move {
            let (mut stream, _addr) = listener.accept().await.unwrap();
            let mut wbuf = BytesMut::new();
            send_message(
                &mut stream,
                &mut wbuf,
                &ids_clone,
                &data_clone,
                &states_clone,
            )
            .await
            .expect("send message error");
            tokio::time::sleep(Duration::from_millis(1)).await;
        });

        let mut stream = UnixStream::connect(&path).await.unwrap();
        let mut rbuf = BytesMut::new();
        let mut recv_ids = Vec::new();
        let mut recv_states = Vec::new();
        let mut recv_data = Vec::new();
        let mut code = TaskCode::InternalError;
        read_message(
            &mut stream,
            &mut rbuf,
            &mut code,
            &mut recv_ids,
            &mut recv_data,
            &mut recv_states,
        )
        .await
        .expect("read message error");

        assert_eq!(recv_ids, ids);
        assert_eq!(recv_data, data);
        assert_eq!(recv_states, states);
        std::fs::remove_file(&path).expect("failed to remove the test socket file");
    }
}
