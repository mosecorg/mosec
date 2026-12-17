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

#![forbid(unsafe_code)]

mod layouts;
mod pipeline;

use std::collections::HashMap;
use std::convert::Infallible;
use std::env;
use std::fs::{read, read_to_string};
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::graceful::GracefulShutdown;
use log::{debug, error, info, warn};
use logforth::filter::LevelFilter;
use logforth::record::Level;
use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::encoding::text::encode;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::{Family, MetricConstructor};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::registry::Registry;
use serde::Deserialize;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{Barrier, mpsc, oneshot};
use tokio::time::Sleep;

use crate::layouts::{ColoredLayout, JsonLayout};
use crate::pipeline::{FLAG_OK, Reply, ShutdownState, Task, communicate, flag_info};

const SERVER_INFO: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const RESP_SHUTDOWN: &[u8] = b"gracefully shutting down";
const RESP_TOO_LARGE: &[u8] = b"request body is too large";
const RESP_TOO_MANY: &[u8] = b"too many request: task queue is full";

type ConnTimer = Arc<Mutex<Option<Pin<Box<Sleep>>>>>;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct CodeLabel {
    code: u16,
    endpoint: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub(crate) struct StageLabel {
    pub stage: String,
    pub connection: String,
}

#[derive(Clone)]
pub(crate) struct Buckets(f64, u16);

impl MetricConstructor<Histogram> for Buckets {
    fn new_metric(&self) -> Histogram {
        Histogram::new(exponential_buckets(self.0, 2.0, self.1))
    }
}

enum RespBody {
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

struct RouteState {
    endpoint: String,
    mime: HeaderValue,
    is_sse: bool,
    stages: &'static [Sender<Task>],
    ok_counter: Counter,
}

impl RouteState {
    fn inc(&self, app: &App, st: SC) {
        if st == SC::OK {
            self.ok_counter.inc();
            return;
        }
        app.throughput
            .get_or_create(&CodeLabel {
                code: st.as_u16(),
                endpoint: self.endpoint.clone(),
            })
            .inc();
    }
}

pub(crate) struct App {
    routes: Vec<RouteState>,
    max_req: usize,
    timeout: Duration,
    compression: bool,
    meta: Option<Bytes>,
    html: Option<Bytes>,
    throughput: Family<CodeLabel, Counter>,
    pub(crate) duration: Family<StageLabel, Histogram, Buckets>,
    total_duration: Histogram,
    pub(crate) batch_size: Family<StageLabel, Histogram, Buckets>,
    pub(crate) batch_duration: Family<StageLabel, Histogram, Buckets>,
    remaining_task: Gauge,
    registry: Registry,
    shutdown: ShutdownState,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Runtime {
    pub max_batch_size: usize,
    pub max_wait_time: u64,
    pub worker: String,
}

#[derive(Deserialize, Debug)]
struct Route {
    endpoint: String,
    workers: Vec<String>,
    mime: String,
    is_sse: bool,
}

#[derive(Deserialize, Debug)]
struct Config {
    path: String,
    capacity: usize,
    timeout: u64,
    address: String,
    port: u16,
    namespace: String,
    log_level: String,
    compression: bool,
    max_request_size: usize,
    runtimes: Vec<Runtime>,
    routes: Vec<Route>,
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

async fn handle(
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
                rt.inc(app, SC::TOO_MANY_REQUESTS);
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
                app.total_duration.observe(start.elapsed().as_secs_f64());
                rt.inc(app, SC::OK);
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
                        app.total_duration.observe(start.elapsed().as_secs_f64());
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
        rt.inc(app, st);
        resp(st, body, (st == SC::OK).then(|| rt.mime.clone()))
    } else if *req.method() == Method::GET {
        let txt = ct("text/plain; charset=utf-8");
        match req.uri().path() {
            "/" if app.shutdown.is_shutdown() => resp(SC::SERVICE_UNAVAILABLE, RESP_SHUTDOWN, txt),
            "/" => resp(SC::OK, &b"MOSEC service"[..], txt),
            "/metrics" => {
                app.remaining_task.set(app.shutdown.active() as i64);
                let mut out = String::new();
                encode(&mut out, &app.registry).unwrap();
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

#[tokio::main]
async fn run(c: Config, dir: &Path) {
    let timeout = Duration::from_millis(c.timeout);
    let barrier = Arc::new(Barrier::new(c.runtimes.len() + 1));
    let (mut txs, mut rxs) = (HashMap::new(), Vec::with_capacity(c.runtimes.len()));
    for rt in c.runtimes {
        let (tx, rx) = async_channel::bounded::<Task>(c.capacity);
        txs.insert(rt.worker.clone(), tx);
        rxs.push((rt, rx));
    }
    let tp = Family::<CodeLabel, Counter>::default();
    let routes = c
        .routes
        .into_iter()
        .map(|r| {
            let v: Vec<_> = r.workers.iter().map(|w| txs[w].clone()).collect();
            let mime = HeaderValue::from_str(&r.mime)
                .unwrap_or_else(|_| HeaderValue::from_static("application/json"));
            let ok_counter = tp
                .get_or_create(&CodeLabel {
                    code: 200,
                    endpoint: r.endpoint.clone(),
                })
                .clone();
            let stages = Box::leak(v.into_boxed_slice());
            RouteState {
                endpoint: r.endpoint,
                mime,
                is_sse: r.is_sse,
                stages,
                ok_counter,
            }
        })
        .collect();

    let (ns, len) = (&c.namespace, (c.timeout as f64).log2().ceil() as u16 + 1);
    let rem = Gauge::default();
    let dur = Family::new_with_constructor(Buckets(1e-3, len));
    let lbl = StageLabel {
        stage: "total".into(),
        connection: "total".into(),
    };
    let total_duration = dur.get_or_create(&lbl).clone();
    let bs = Family::new_with_constructor(Buckets(1.0, 10));
    let bd = Family::new_with_constructor(Buckets(1e-3, 13));
    let mut reg = Registry::default();
    macro_rules! reg {
        ($k:expr, $m:expr) => {
            reg.register(format!("{ns}_{}", $k), $k, $m.clone());
        };
    }
    reg!("throughput", tp);
    reg!("process_duration_second", dur);
    reg!("batch_size", bs);
    reg!("batch_duration_second", bd);
    reg!("remaining_task", rem);

    let app: &'static App = Box::leak(Box::new(App {
        routes,
        max_req: c.max_request_size,
        timeout,
        compression: c.compression,
        meta: read(dir.join("openapi-metadata.json"))
            .map(Bytes::from)
            .ok(),
        html: read(dir.join("openapi-swagger.html")).map(Bytes::from).ok(),
        throughput: tp,
        duration: dur,
        total_duration,
        batch_size: bs,
        batch_duration: bd,
        remaining_task: rem,
        registry: reg,
        shutdown: ShutdownState::new(),
    }));
    for (rt, rx) in rxs {
        let (dir, bar) = (PathBuf::from(&c.path), Arc::clone(&barrier));
        tokio::spawn(communicate(rt, dir, rx, app, bar));
    }

    barrier.wait().await;
    let addr: SocketAddr = format!("{}:{}", c.address, c.port).parse().unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    info!(addr:?; "http service is running");

    let graceful = GracefulShutdown::new();
    let mut sigint = signal(SignalKind::interrupt()).unwrap();
    let mut sigterm = signal(SignalKind::terminate()).unwrap();
    loop {
        tokio::select! {
            _ = sigint.recv() => info!("received SIGINT, ignoring (send SIGTERM to stop)"),
            _ = sigterm.recv() => { info!("service received terminate signal"); app.shutdown.shutdown(timeout).await; break; }
            res = listener.accept() => match res {
                Ok((stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let w = graceful.watcher();
                    tokio::spawn(async move {
                        let mut p = [0u8; 4];
                        let h2 = stream.peek(&mut p).await.is_ok_and(|n| n >= 4 && &p == b"PRI ");
                        let timer = Arc::new(Mutex::new(None));
                        let svc = service_fn(move |req| handle(app, req, Arc::clone(&timer)));
                        let io = TokioIo::new(stream);
                        if h2 { let _ = w.watch(http2::Builder::new(TokioExecutor::new()).serve_connection(io, svc)).await; }
                        else { let _ = w.watch(http1::Builder::new().pipeline_flush(true).serve_connection(io, svc)).await; }
                    });
                }
                Err(err) => error!(err:%; "tcp accept error"),
            }
        }
    }
    let _ = tokio::time::timeout(timeout, graceful.shutdown()).await;
    info!("service shutdown complete");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 2 {
        println!("expect one argument as the config path but got {args:?}");
        return;
    }
    let path = Path::new(&args[1]);
    let raw = read_to_string(path).expect("read config file failure");
    let conf: Config = serde_json::from_str(&raw).expect("parse config failure");

    if conf.log_level == "debug" {
        logforth::starter_log::stderr()
            .filter(LevelFilter::MoreSevereEqual(Level::Debug))
            .layout(ColoredLayout)
            .install();
    } else {
        let level_filter =
            LevelFilter::MoreSevereEqual(match conf.log_level.to_ascii_lowercase().as_str() {
                "error" => Level::Error,
                "warning" => Level::Warn,
                _ => Level::Info,
            });
        logforth::starter_log::stderr()
            .filter(level_filter)
            .layout(JsonLayout)
            .install();
    }

    debug!(conf:?; "parse service arguments");
    run(conf, path.parent().unwrap_or_else(|| Path::new(".")));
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
