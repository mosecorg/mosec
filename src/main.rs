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

mod config;
mod layouts;
mod metrics;
mod protocol;
mod routes;
mod tasks;

use std::collections::HashMap;
use std::env;
use std::fs::{read, read_to_string};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::HeaderValue;
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::graceful::GracefulShutdown;
use log::{debug, error, info, warn};
use logforth::filter::LevelFilter;
use logforth::record::Level;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Barrier;

use crate::config::Config;
use crate::layouts::{ColoredLayout, JsonLayout};
use crate::metrics::{CodeLabel, METRICS, Metrics};
use crate::protocol::communicate;
use crate::routes::{App, RouteState, handle};
use crate::tasks::{ShutdownState, Task};

#[tokio::main]
async fn run(conf: &Config, config_dir: &Path) {
    let load = |name: &str| {
        let artifact = config_dir.join(name);
        read(&artifact).map(Bytes::from).ok().or_else(|| {
            warn!(artifact:?; "openapi artifact not found, its endpoint will return 404");
            None
        })
    };

    METRICS
        .set(Metrics::init_with_namespace(&conf.namespace, conf.timeout))
        .ok()
        .unwrap();

    let timeout = Duration::from_millis(conf.timeout);
    let barrier = Arc::new(Barrier::new(conf.runtimes.len() + 1));
    let socket_dir = Path::new(&conf.path);
    let mut senders = HashMap::new();
    for rt in &conf.runtimes {
        let (tx, rx) = async_channel::bounded::<Task>(conf.capacity);
        senders.insert(rt.worker.as_str(), tx);
        tokio::spawn(communicate(
            socket_dir.join(format!("ipc_{}.socket", rt.worker)),
            rt.max_batch_size,
            Duration::from_millis(rt.max_wait_time),
            rt.worker.clone(),
            rx,
            Arc::clone(&barrier),
        ));
    }

    let routes = conf
        .routes
        .iter()
        .map(|route| {
            let v: Vec<_> = route
                .workers
                .iter()
                .map(|w| senders[w.as_str()].clone())
                .collect();
            let mime = HeaderValue::from_str(&route.mime)
                .unwrap_or_else(|_| HeaderValue::from_static("application/json"));
            RouteState {
                endpoint: route.endpoint.clone(),
                mime,
                is_sse: route.is_sse,
                stages: Box::leak(v.into_boxed_slice()),
                ok_counter: Metrics::global()
                    .throughput
                    .get_or_create(&CodeLabel {
                        code: 200,
                        endpoint: route.endpoint.clone(),
                    })
                    .clone(),
            }
        })
        .collect();

    let app: &'static App = Box::leak(Box::new(App {
        routes,
        max_req: conf.max_request_size,
        timeout,
        compression: conf.compression,
        meta: load("openapi-metadata.json"),
        html: load("openapi-swagger.html"),
        shutdown: ShutdownState::new(),
    }));

    // Wait until each stage has at least one worker alive.
    barrier.wait().await;
    let addr: SocketAddr = format!("{}:{}", conf.address, conf.port).parse().unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    info!(addr:?; "http service is running");

    let graceful = GracefulShutdown::new();
    let mut interrupt = signal(SignalKind::interrupt()).unwrap();
    let mut terminate = signal(SignalKind::terminate()).unwrap();
    loop {
        tokio::select! {
            _ = interrupt.recv() => {
                info!("service received interrupt signal, will ignore it here \
                    since it should be controlled by the main process (send SIGTERM \
                    to `mosec` if you really want to kill it manually)");
            }
            _ = terminate.recv() => {
                info!("service received terminate signal");
                app.shutdown.shutdown(timeout).await;
                break;
            }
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
                        if h2 {
                            let _ = w.watch(http2::Builder::new(TokioExecutor::new()).serve_connection(io, svc)).await;
                        } else {
                            let _ = w.watch(http1::Builder::new().pipeline_flush(true).serve_connection(io, svc)).await;
                        }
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
    let cmd_args: Vec<String> = env::args().collect();
    if cmd_args.len() != 2 {
        println!("expect one argument as the config path but got {cmd_args:?}");
        return;
    }
    let config_path = Path::new(&cmd_args[1]);
    let config_str = read_to_string(config_path).expect("read config file failure");
    let conf: Config = serde_json::from_str(&config_str).expect("parse config failure");

    if conf.log_level == "debug" {
        // use colorful log for debug
        logforth::starter_log::stderr()
            .filter(LevelFilter::MoreSevereEqual(Level::Debug))
            .layout(ColoredLayout)
            .install();
    } else {
        // use JSON format for production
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
    run(
        &conf,
        config_path.parent().unwrap_or_else(|| Path::new(".")),
    );
}
