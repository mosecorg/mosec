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

use std::convert::Infallible;
use std::io::{Read, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_channel::Sender;
use bytes::Bytes;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, HeaderName, HeaderValue,
    LOCATION, SERVER,
};
use http::{Method, Request, Response, StatusCode as SC};
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use log::warn;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Sleep;

use crate::metrics::{CodeLabel, Metrics};
use crate::tasks::{FLAG_OK, Reply, ShutdownState, Task, flag_info};

const SERVER_INFO: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const RESP_SHUTDOWN: &[u8] = b"gracefully shutting down";
const RESP_TOO_LARGE: &[u8] = b"request body is too large";
const RESP_TOO_MANY: &[u8] = b"too many request: task queue is full";

pub(crate) type ConnTimer = Arc<Mutex<Option<Pin<Box<Sleep>>>>>;

pub(crate) enum RespBody {
    Full(Option<Bytes>),
    Stream(mpsc::Receiver<Bytes>, tokio::time::Instant),
}

impl Body for RespBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match &mut *self {
            Self::Full(b) => Poll::Ready(b.take().map(|d| Ok(Frame::data(d)))),
            Self::Stream(_, deadline) if tokio::time::Instant::now() >= *deadline => {
                Poll::Ready(None)
            }
            Self::Stream(rx, _) => rx.poll_recv(cx).map(|o| o.map(|d| Ok(Frame::data(d)))),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Full(Some(b)) => SizeHint::with_exact(b.len() as u64),
            Self::Full(None) => SizeHint::with_exact(0),
            Self::Stream(..) => SizeHint::default(),
        }
    }
}

pub(crate) struct RouteState {
    pub(crate) endpoint: String,
    pub(crate) mime: HeaderValue,
    pub(crate) is_sse: bool,
    pub(crate) stages: &'static [Sender<Task>],
    pub(crate) ok_counter: Counter,
}

impl RouteState {
    fn inc(&self, st: SC) {
        if st == SC::OK {
            self.ok_counter.inc();
            return;
        }
        Metrics::global()
            .throughput
            .get_or_create(&CodeLabel {
                code: st.as_u16(),
                endpoint: self.endpoint.clone(),
            })
            .inc();
    }
}

pub(crate) struct App {
    pub(crate) routes: Vec<RouteState>,
    pub(crate) max_req: usize,
    pub(crate) timeout: Duration,
    pub(crate) compression: bool,
    pub(crate) meta: Option<Bytes>,
    pub(crate) html: Option<Bytes>,
    pub(crate) shutdown: ShutdownState,
}

fn resp(st: SC, body: impl Into<Bytes>, ct: Option<HeaderValue>) -> Response<RespBody> {
    let mut r = Response::new(RespBody::Full(Some(body.into())));
    *r.status_mut() = st;
    r.headers_mut()
        .insert(SERVER, HeaderValue::from_static(SERVER_INFO));
    if let Some(ct) = ct {
        r.headers_mut().insert(CONTENT_TYPE, ct);
    }
    r
}

fn hdr(app: &App, req: &Request<Incoming>, name: HeaderName) -> Option<String> {
    app.compression
        .then(|| req.headers().get(name)?.to_str().ok().map(str::to_owned))
        .flatten()
}

pub(crate) async fn handle(
    app: &'static App,
    req: Request<Incoming>,
    timer: ConnTimer,
) -> Result<Response<RespBody>, Infallible> {
    let ae = hdr(app, &req, ACCEPT_ENCODING);
    let ct = |s| Some(HeaderValue::from_static(s));
    let bs = Bytes::from_static;
    let mut r = if *req.method() == Method::POST {
        let p = req.uri().path();
        let Some(rt) = app.routes.iter().find(|rt| rt.endpoint == p) else {
            return Ok(resp(SC::NOT_FOUND, &b""[..], None));
        };
        if app.shutdown.is_shutdown() {
            return Ok(resp(SC::SERVICE_UNAVAILABLE, RESP_SHUTDOWN, None));
        }
        let ce = hdr(app, &req, CONTENT_ENCODING);
        let Ok(col) = Limited::new(req.into_body(), app.max_req).collect().await else {
            warn!("request body too large");
            return Ok(resp(SC::PAYLOAD_TOO_LARGE, RESP_TOO_LARGE, None));
        };
        let mut data = col.to_bytes();
        if let Some(enc @ ("gzip" | "zstd")) = ce.as_deref() {
            let (cap, mut out) = ((app.max_req + 1) as u64, Vec::new());
            let res = match enc {
                "gzip" => GzDecoder::new(&data[..]).take(cap).read_to_end(&mut out),
                _ => zstd::stream::read::Decoder::new(&data[..])
                    .and_then(|d| d.take(cap).read_to_end(&mut out)),
            };
            if res.is_err() || out.len() > app.max_req {
                return Ok(resp(SC::PAYLOAD_TOO_LARGE, RESP_TOO_LARGE, None));
            }
            data = out.into();
        }
        if data.is_empty() {
            return Ok(resp(SC::OK, &b"no data provided"[..], None));
        }
        let Some(guard) = app.shutdown.try_enter() else {
            return Ok(resp(SC::SERVICE_UNAVAILABLE, RESP_SHUTDOWN, None));
        };
        let start = Instant::now();
        if rt.is_sse {
            let (tx, mut rx) = mpsc::channel(16);
            let dl = tokio::time::Instant::from_std(start) + app.timeout;
            let t = Task(data, 0, rt.stages, Reply::Sse(tx, dl));
            if rt.stages[0].try_send(t).is_err() {
                drop(guard);
                rt.inc(SC::TOO_MANY_REQUESTS);
                return Ok(resp(SC::TOO_MANY_REQUESTS, RESP_TOO_MANY, None));
            }
            let (otx, orx) = mpsc::channel(16);
            tokio::spawn(async move {
                let (_g, mut ka) = (guard, tokio::time::interval(Duration::from_secs(3)));
                ka.tick().await;
                // Bound both sides of the relay, including a full HTTP output channel.
                let deadline = tokio::time::sleep_until(dl);
                tokio::pin!(deadline);
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = &mut deadline => break,
                        _ = otx.closed() => break,
                        _ = ka.tick() => Some(bs(b": keep-alive\n\n")),
                        item = rx.recv() => item.map(|(msg, f)| {
                            let t = String::from_utf8_lossy(&msg);
                            Bytes::from(if f & FLAG_OK != 0 {
                                format!("data: {}\n\n", t.replace('\n', "\ndata: "))
                            } else {
                                format!("event: error\ndata: SSE inference error: {}: {t}\n\n", flag_info(f).1)
                            })
                        }),
                    };
                    let Some(frame) = frame else { break };
                    tokio::select! {
                        biased;
                        _ = &mut deadline => break,
                        result = otx.send(frame) => if result.is_err() { break },
                    }
                }
                Metrics::global()
                    .total_duration
                    .observe(start.elapsed().as_secs_f64());
                rt.inc(SC::OK);
            });
            let mut r = resp(SC::OK, &b""[..], ct("text/event-stream"));
            *r.body_mut() = RespBody::Stream(orx, dl);
            r.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            return Ok(r);
        }
        let (tx, mut rx) = oneshot::channel();
        let t = Task(data, 0, rt.stages, Reply::Once(tx));
        let (st, body) = if rt.stages[0].try_send(t).is_err() {
            warn!("task queue full");
            (SC::TOO_MANY_REQUESTS, bs(RESP_TOO_MANY))
        } else {
            // Reuse one lazily reset `Sleep` per connection to avoid Tokio's global timer mutex.
            let dl = start + app.timeout;
            let cached = timer.lock().unwrap().take();
            let mut sleep = cached.unwrap_or_else(|| Box::pin(tokio::time::sleep(app.timeout)));
            let res = loop {
                tokio::select! {
                    biased;
                    r = &mut rx => break Ok(r),
                    _ = &mut sleep => {
                        if Instant::now() >= dl { break Err(()); }
                        sleep.as_mut().reset(tokio::time::Instant::from_std(dl));
                    }
                }
            };
            timer.lock().unwrap().get_or_insert(sleep);
            match res {
                Ok(Ok((f, b))) => {
                    if f & FLAG_OK != 0 {
                        Metrics::global()
                            .total_duration
                            .observe(start.elapsed().as_secs_f64());
                    }
                    (flag_info(f).0, b)
                }
                Ok(Err(_)) => (SC::INTERNAL_SERVER_ERROR, bs(b"mosec unknown error")),
                Err(()) => {
                    warn!("inference timeout");
                    (SC::REQUEST_TIMEOUT, bs(b"inference timeout"))
                }
            }
        };
        drop(guard);
        rt.inc(st);
        resp(st, body, (st == SC::OK).then(|| rt.mime.clone()))
    } else if *req.method() == Method::GET {
        let txt = ct("text/plain; charset=utf-8");
        match req.uri().path() {
            "/" if app.shutdown.is_shutdown() => resp(SC::SERVICE_UNAVAILABLE, RESP_SHUTDOWN, txt),
            "/" => resp(SC::OK, &b"MOSEC service"[..], txt),
            "/metrics" => {
                let m = Metrics::global();
                m.remaining_task.set(app.shutdown.active() as i64);
                let mut out = String::new();
                encode(&mut out, &m.registry).unwrap();
                resp(SC::OK, out, ct("text/plain; version=0.0.4; charset=utf-8"))
            }
            "/openapi/metadata.json" if app.meta.is_some() => {
                resp(SC::OK, app.meta.clone().unwrap(), ct("application/json"))
            }
            "/openapi/swagger/" if app.html.is_some() => resp(
                SC::OK,
                app.html.clone().unwrap(),
                ct("text/html; charset=utf-8"),
            ),
            "/openapi/swagger" => {
                let mut r = resp(SC::TEMPORARY_REDIRECT, &b""[..], None);
                r.headers_mut()
                    .insert(LOCATION, HeaderValue::from_static("/openapi/swagger/"));
                r
            }
            _ => resp(SC::NOT_FOUND, &b""[..], None),
        }
    } else {
        resp(SC::METHOD_NOT_ALLOWED, &b""[..], None)
    };
    if let (Some(ae), RespBody::Full(Some(b))) = (ae.as_deref(), r.body()) {
        let out = if ae.contains("zstd") {
            zstd::bulk::compress(b, 0).ok().map(|c| (c, "zstd"))
        } else if ae.contains("gzip") {
            let mut e = GzEncoder::new(Vec::new(), Compression::default());
            e.write_all(b)
                .and_then(|_| e.finish())
                .ok()
                .map(|c| (c, "gzip"))
        } else {
            None
        };
        if let Some((c, enc)) = out {
            *r.body_mut() = RespBody::Full(Some(c.into()));
            r.headers_mut()
                .insert(CONTENT_ENCODING, HeaderValue::from_static(enc));
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_sse_body_does_not_deliver_buffered_events() {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Bytes::from_static(b"event")).unwrap();
        let mut body = RespBody::Stream(rx, tokio::time::Instant::now());
        assert!(body.frame().await.is_none());
    }
}
