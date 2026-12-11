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

use std::sync::OnceLock;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::{Family, MetricConstructor};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::registry::Registry;

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub(crate) struct CodeLabel {
    pub code: u16,
    pub endpoint: String,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub(crate) struct StageConnectionLabel {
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

pub(crate) struct Metrics {
    pub(crate) throughput: Family<CodeLabel, Counter>,
    pub(crate) duration: Family<StageConnectionLabel, Histogram, Buckets>,
    pub(crate) total_duration: Histogram,
    pub(crate) batch_size: Family<StageConnectionLabel, Histogram, Buckets>,
    pub(crate) batch_duration: Family<StageConnectionLabel, Histogram, Buckets>,
    pub(crate) remaining_task: Gauge,
    pub(crate) registry: Registry,
}

impl Metrics {
    pub(crate) fn global() -> &'static Metrics {
        METRICS.get().expect("Metrics is not initialized")
    }

    pub(crate) fn init_with_namespace(namespace: &str, timeout: u64) -> Self {
        let len = (timeout as f64).log2().ceil() as u16 + 1;
        let throughput = Family::default();
        let duration = Family::new_with_constructor(Buckets(1e-3, len));
        let lbl = StageConnectionLabel {
            stage: "total".into(),
            connection: "total".into(),
        };
        let total_duration = duration.get_or_create(&lbl).clone();
        let batch_size = Family::new_with_constructor(Buckets(1.0, 10));
        let batch_duration = Family::new_with_constructor(Buckets(1e-3, 13));
        let remaining_task = Gauge::default();

        let mut registry = Registry::default();
        macro_rules! reg {
            ($k:expr, $h:expr, $m:expr) => {
                registry.register(format!("{namespace}_{}", $k), $h, $m.clone());
            };
        }
        reg!(
            "throughput",
            "service inference endpoint throughput",
            throughput
        );
        reg!(
            "process_duration_second",
            "process duration for each connection in each stage",
            duration
        );
        reg!(
            "batch_size",
            "batch size for each connection in each stage",
            batch_size
        );
        reg!(
            "batch_duration_second",
            "dynamic batching duration for each connection in each stage",
            batch_duration
        );
        reg!(
            "remaining_task",
            "remaining tasks for the whole service",
            remaining_task
        );
        Self {
            throughput,
            duration,
            total_duration,
            batch_size,
            batch_duration,
            remaining_task,
            registry,
        }
    }
}

pub(crate) static METRICS: OnceLock<Metrics> = OnceLock::new();
