// Copyright 2023 MOSEC Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::time::{Duration, Instant};

use async_channel::Sender;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, HeaderValue, SERVER};
use axum::http::{Response, StatusCode};
use axum::response::IntoResponse;
use axum::response::sse::{Event, KeepAlive, Sse};
use bytes::Bytes;
use log::warn;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use tokio::sync::{mpsc, oneshot};

use crate::metrics::{CodeLabel, Metrics};
use crate::tasks::{FLAG_OK, Reply, ShutdownState, SseError, Task, flag_info};

const SERVER_INFO: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const RESPONSE_SHUTDOWN: &[u8] = b"gracefully shutting down";
const RESPONSE_TOO_LARGE: &[u8] = b"request body is too large";
const RESPONSE_TOO_MANY: &[u8] = b"too many request: task queue is full";

pub(crate) struct RouteState {
    pub(crate) endpoint: String,
    pub(crate) mime: HeaderValue,
    pub(crate) stages: &'static [Sender<Task>],
    pub(crate) max_request_size: usize,
    pub(crate) timeout: Duration,
    pub(crate) shutdown: &'static ShutdownState,
    pub(crate) ok_counter: Counter,
}

impl RouteState {
    fn record_status(&self, status: StatusCode) {
        if status == StatusCode::OK {
            self.ok_counter.inc();
            return;
        }
        Metrics::global()
            .throughput
            .get_or_create(&CodeLabel {
                code: status.as_u16(),
                endpoint: self.endpoint.clone(),
            })
            .inc();
    }
}

fn build_response(
    status: StatusCode,
    content: Bytes,
    content_type: Option<HeaderValue>,
) -> Response<Body> {
    let mut resp = Response::new(Body::from(content));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(SERVER, HeaderValue::from_static(SERVER_INFO));
    if let Some(ct) = content_type {
        h.insert(CONTENT_TYPE, ct);
    }
    resp
}

pub(crate) async fn index(State(shutdown): State<&'static ShutdownState>) -> Response<Body> {
    let (status, body) = if shutdown.is_shutdown() {
        (StatusCode::SERVICE_UNAVAILABLE, RESPONSE_SHUTDOWN)
    } else {
        (StatusCode::OK, b"MOSEC service".as_slice())
    };
    build_response(
        status,
        Bytes::from_static(body),
        Some(HeaderValue::from_static("text/plain; charset=utf-8")),
    )
}

pub(crate) async fn metrics(State(shutdown): State<&'static ShutdownState>) -> Response<Body> {
    let m = Metrics::global();
    m.remaining_task.set(shutdown.active() as i64);
    let mut encoded = String::new();
    encode(&mut encoded, &m.registry).unwrap();
    build_response(
        StatusCode::OK,
        Bytes::from(encoded),
        Some(HeaderValue::from_static(
            "text/plain; version=0.0.4; charset=utf-8",
        )),
    )
}

pub(crate) async fn inference(
    State(route): State<&'static RouteState>,
    body: Body,
) -> Response<Body> {
    if route.shutdown.is_shutdown() {
        return build_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Bytes::from_static(RESPONSE_SHUTDOWN),
            None,
        );
    }
    let Ok(data) = to_bytes(body, route.max_request_size).await else {
        warn!("failed to read request body (too large)");
        return build_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            Bytes::from_static(RESPONSE_TOO_LARGE),
            None,
        );
    };
    if data.is_empty() {
        return build_response(
            StatusCode::OK,
            Bytes::from_static(b"no data provided"),
            None,
        );
    }

    let Some(guard) = route.shutdown.try_enter() else {
        return build_response(
            StatusCode::SERVICE_UNAVAILABLE,
            Bytes::from_static(RESPONSE_SHUTDOWN),
            None,
        );
    };
    let (start, (tx, rx)) = (Instant::now(), oneshot::channel());
    let task = Task(data, 0, route.stages, Reply::Once(tx));
    let (status, content) = if route.stages[0].try_send(task).is_err() {
        warn!("task queue full");
        (
            StatusCode::TOO_MANY_REQUESTS,
            Bytes::from_static(RESPONSE_TOO_MANY),
        )
    } else {
        match tokio::time::timeout(route.timeout, rx).await {
            Ok(Ok((flag, content))) => {
                if flag & FLAG_OK != 0 {
                    Metrics::global()
                        .total_duration
                        .observe(start.elapsed().as_secs_f64());
                }
                (flag_info(flag).0, content)
            }
            Ok(Err(_)) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Bytes::from_static(b"mosec unknown error"),
            ),
            Err(_) => {
                warn!("inference timeout");
                (
                    StatusCode::REQUEST_TIMEOUT,
                    Bytes::from_static(b"inference timeout"),
                )
            }
        }
    };
    drop(guard);
    route.record_status(status);
    build_response(
        status,
        content,
        (status == StatusCode::OK).then(|| route.mime.clone()),
    )
}

pub(crate) async fn sse_inference(
    State(route): State<&'static RouteState>,
    body: Body,
) -> Response<Body> {
    if route.shutdown.is_shutdown() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Bytes::from_static(RESPONSE_SHUTDOWN),
        )
            .into_response();
    }
    let Ok(data) = to_bytes(body, route.max_request_size).await else {
        warn!("failed to read request body (too large)");
        return build_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            Bytes::from_static(RESPONSE_TOO_LARGE),
            None,
        );
    };
    if data.is_empty() {
        return (StatusCode::OK, Bytes::from_static(b"no data provided")).into_response();
    }

    let Some(guard) = route.shutdown.try_enter() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Bytes::from_static(RESPONSE_SHUTDOWN),
        )
            .into_response();
    };
    let start = Instant::now();
    let deadline = tokio::time::Instant::from_std(start) + route.timeout;
    let (tx, mut rx) = mpsc::channel(16);
    if route.stages[0]
        .try_send(Task(data, 0, route.stages, Reply::Sse(tx, deadline)))
        .is_err()
    {
        route.record_status(StatusCode::TOO_MANY_REQUESTS);
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Bytes::from_static(RESPONSE_TOO_MANY),
        )
            .into_response();
    }

    // Body polling may stop indefinitely under HTTP backpressure. End accounting
    // on body completion, disconnect (including before first poll), or timeout.
    let (done, finished) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tokio::time::timeout_at(deadline, finished).await;
        Metrics::global()
            .total_duration
            .observe(start.elapsed().as_secs_f64());
        route.record_status(StatusCode::OK);
        drop(guard);
    });
    let stream = async_stream::stream! {
        let _done = done;
        while let Ok(Some((msg, flag))) = tokio::time::timeout_at(deadline, rx.recv()).await {
            // Tokio may return a ready item even after the deadline has elapsed.
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            let text = String::from_utf8_lossy(&msg);
            yield if flag & FLAG_OK != 0 {
                Ok::<Event, SseError>(Event::default().data(text))
            } else {
                Ok(Event::default().event("error").data(format!("{}: {text}", SseError(flag))))
            };
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(3)))
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::METRICS;

    #[tokio::test]
    async fn unpolled_sse_releases_guard_on_disconnect_or_deadline() {
        METRICS.get_or_init(|| Metrics::init_with_namespace("test", 1000));
        let (tx, rx) = async_channel::bounded(1);
        let route: &'static RouteState = Box::leak(Box::new(RouteState {
            endpoint: "/stream".into(),
            mime: HeaderValue::from_static("text/event-stream"),
            stages: Box::leak(Box::new([tx])),
            max_request_size: 1024,
            timeout: Duration::from_millis(50),
            shutdown: Box::leak(Box::new(ShutdownState::new())),
            ok_counter: Counter::default(),
        }));
        let response = sse_inference(State(route), Body::from("first")).await;
        let first = rx.try_recv().unwrap();
        drop(response);
        assert!(first.is_closed());
        let response = sse_inference(State(route), Body::from("second")).await;
        let task = rx.try_recv().unwrap();
        for _ in 0..16 {
            task.3
                .send_event(Bytes::from_static(b"event"), FLAG_OK)
                .await;
        }
        tokio::time::timeout(Duration::from_secs(1), async {
            task.3.send_event(Bytes::new(), FLAG_OK).await;
            while route.shutdown.active() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(task.is_closed());
        assert_eq!(route.ok_counter.get(), 2);
        assert!(
            to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
