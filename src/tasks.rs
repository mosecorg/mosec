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

use std::fmt;
#[cfg(not(mosec_loom))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_channel::{Sender, TrySendError};
use axum::http::StatusCode;
use bytes::Bytes;
use log::error;
#[cfg(mosec_loom)]
use loom::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Notify, mpsc, oneshot};

pub(crate) const FLAG_OK: u16 = 0b1;
pub(crate) const FLAG_SSE: u16 = 0x8000;
const SHUTDOWN_BIT: usize = 1 << (usize::BITS - 1);

pub(crate) const fn flag_info(flag: u16) -> (StatusCode, &'static str) {
    if flag & FLAG_OK != 0 {
        (StatusCode::OK, "200: OK")
    } else if flag & 0b10 != 0 {
        (StatusCode::BAD_REQUEST, "400: Bad Request")
    } else if flag & 0b100 != 0 {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "422: Unprocessable Content",
        )
    } else if flag & 0b10000 != 0 {
        (StatusCode::REQUEST_TIMEOUT, "408: Request Timeout")
    } else {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "500: Internal Server Error",
        )
    }
}

#[derive(Debug)]
pub(crate) struct SseError(pub(crate) u16);

impl fmt::Display for SseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SSE inference error: {}", flag_info(self.0).1)
    }
}

impl std::error::Error for SseError {}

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
    pub(crate) fn is_closed(&self) -> bool {
        match &self.3 {
            Reply::Once(tx) => tx.is_closed(),
            Reply::Sse(tx, deadline) => tx.is_closed() || tokio::time::Instant::now() >= *deadline,
        }
    }

    /// Encode current pipeline position: bit 0 = ingress, bit 1 = egress.
    pub(crate) fn encode_state(&self) -> u16 {
        u16::from(self.1 == 0) | (u16::from(self.1 as usize + 1 == self.2.len()) << 1)
    }

    pub(crate) async fn advance(mut self, flag: u16, data: Bytes) {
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
            error!("service task manager shutdown timeout");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn task_advance_and_shutdown() {
        let ((tx0, _rx0), (tx1, rx1)) = (async_channel::bounded(4), async_channel::bounded(4));
        let stages: &'static [Sender<Task>] = Box::leak(Box::new([tx0, tx1]));
        let (rtx, rrx) = oneshot::channel();
        let t = Task(Bytes::from_static(b"in"), 0, stages, Reply::Once(rtx));
        assert_eq!(t.encode_state(), 0b01);
        t.advance(FLAG_OK, Bytes::from_static(b"mid")).await;
        let t = rx1.recv().await.unwrap();
        assert_eq!(t.encode_state(), 0b10);
        t.advance(FLAG_OK, Bytes::from_static(b"out")).await;
        assert_eq!(rrx.await.unwrap(), (FLAG_OK, Bytes::from_static(b"out")));

        let sd: &_ = Box::leak(Box::new(ShutdownState::new()));
        let g = sd.try_enter().unwrap();
        let h = tokio::spawn(async move { sd.shutdown(Duration::from_millis(200)).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(sd.is_shutdown());
        assert!(sd.try_enter().is_none());
        drop(g);
        h.await.unwrap();
        assert_eq!(sd.active(), 0);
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
