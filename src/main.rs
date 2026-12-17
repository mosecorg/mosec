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
use std::fs::read_to_string;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::HeaderValue;
use axum::response::Redirect;
use axum::routing::{get, post};
use log::{debug, info, warn};
use logforth::filter::LevelFilter;
use logforth::record::Level;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Barrier;
use tower::ServiceBuilder;
use tower_http::compression::CompressionLayer;
use tower_http::decompression::RequestDecompressionLayer;
use tower_http::services::ServeFile;

use crate::config::Config;
use crate::layouts::{ColoredLayout, JsonLayout};
use crate::metrics::{CodeLabel, METRICS, Metrics};
use crate::protocol::communicate;
use crate::routes::{RouteState, index, inference, metrics, sse_inference};
use crate::tasks::{ShutdownState, Task};

async fn shutdown_signal(shutdown: &'static ShutdownState, timeout: Duration) {
    let mut interrupt = signal(SignalKind::interrupt()).unwrap();
    let mut terminate = signal(SignalKind::terminate()).unwrap();
    loop {
        tokio::select! {
            _ = interrupt.recv() => {
                info!("service received interrupt signal, will ignore it here \
                    since it should be controlled by the main process (send SIGTERM \
                    to `mosec` if you really want to kill it manually)");
            },
            _ = terminate.recv() => {
                info!("service received terminate signal");
                shutdown.shutdown(timeout).await;
                info!("service shutdown complete");
                break;
            },
        }
    }
}

const OPENAPI_METADATA_FILE: &str = "openapi-metadata.json";
const OPENAPI_SWAGGER_FILE: &str = "openapi-swagger.html";

#[tokio::main]
async fn run(conf: &Config, config_dir: &Path) {
    let metadata = config_dir.join(OPENAPI_METADATA_FILE);
    let swagger = config_dir.join(OPENAPI_SWAGGER_FILE);
    for artifact in [&metadata, &swagger] {
        if !artifact.exists() {
            warn!(artifact:?; "openapi artifact not found, its endpoint will return 404");
        }
    }

    let metrics_instance = Metrics::init_with_namespace(&conf.namespace, conf.timeout);
    METRICS.set(metrics_instance).ok().unwrap();

    let timeout = Duration::from_millis(conf.timeout);
    let shutdown: &'static ShutdownState = Box::leak(Box::new(ShutdownState::new()));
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

    let mut router = Router::new()
        .route_service("/openapi/metadata.json", ServeFile::new(metadata))
        .route(
            "/openapi/swagger",
            get(|| async { Redirect::temporary("/openapi/swagger/") }),
        )
        .route_service("/openapi/swagger/", ServeFile::new(swagger))
        .route("/", get(index).with_state(shutdown))
        .route("/metrics", get(metrics).with_state(shutdown));

    for route in &conf.routes {
        let v: Vec<_> = route
            .workers
            .iter()
            .map(|w| senders[w.as_str()].clone())
            .collect();
        let mime = HeaderValue::from_str(&route.mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/json"));
        let state: &'static RouteState = Box::leak(Box::new(RouteState {
            endpoint: route.endpoint.clone(),
            mime,
            stages: Box::leak(v.into_boxed_slice()),
            max_request_size: conf.max_request_size,
            timeout,
            shutdown,
            ok_counter: Metrics::global()
                .throughput
                .get_or_create(&CodeLabel {
                    code: 200,
                    endpoint: route.endpoint.clone(),
                })
                .clone(),
        }));
        let handler = if route.is_sse {
            post(sse_inference).with_state(state)
        } else {
            post(inference).with_state(state)
        };
        router = router.route(&route.endpoint, handler);
    }

    if conf.compression {
        router = router.layer(
            ServiceBuilder::new()
                .layer(RequestDecompressionLayer::new())
                .layer(CompressionLayer::new()),
        );
    }

    // wait until each stage has at least one worker alive
    barrier.wait().await;
    let addr: SocketAddr = format!("{}:{}", conf.address, conf.port).parse().unwrap();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    info!(addr:?; "http service is running");
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal(shutdown, timeout))
        .await
        .unwrap();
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
