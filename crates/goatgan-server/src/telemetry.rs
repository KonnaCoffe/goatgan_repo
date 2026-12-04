//! OTLP export of traces and metrics (docs/architecture.md 10.5).
//!
//! The exporters send OTLP/HTTP with protobuf bodies from their own threads,
//! so they start before the async runtime, together with logging
//! (`host::init_logging`). Metric values are the same snapshot `GET /metrics`
//! prints; [`export_metrics`] refreshes it in the runtime and the exporter's
//! callbacks read the latest copy.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use opentelemetry::metrics::{AsyncInstrument, Meter, ObservableCounter, ObservableGauge};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
use opentelemetry_sdk::Resource;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::registry::LookupSpan;

use crate::config::OtlpConfig;
use crate::http::AppState;
use crate::metrics::{Family, Snapshot};

/// The instrumentation scope of every span and metric.
const SCOPE: &str = "goatgan";
/// The snapshot behind the metric callbacks is at most this old.
const REFRESH: Duration = Duration::from_secs(10);

/// The running exporters. Dropping it sends what is still queued.
#[derive(Default)]
pub struct Telemetry {
    tracer: Option<SdkTracerProvider>,
    meter: Option<SdkMeterProvider>,
}

impl Telemetry {
    /// Starts the exporters `cfg` turns on; with `None` nothing is sent.
    pub fn start(cfg: Option<&OtlpConfig>) -> anyhow::Result<Self> {
        let Some(cfg) = cfg else {
            return Ok(Self::default());
        };
        anyhow::ensure!(
            (0.0..=1.0).contains(&cfg.sample_ratio),
            "telemetry.otlp.sampleRatio must be between 0 and 1"
        );
        let headers = cfg
            .headers
            .iter()
            .map(|(k, v)| {
                v.resolve()
                    .with_context(|| format!("telemetry.otlp.headers.{k}"))
                    .map(|v| (k.clone(), v))
            })
            .collect::<anyhow::Result<HashMap<_, _>>>()?;
        let base = cfg.endpoint.trim_end_matches('/');
        let resource = Resource::builder()
            .with_service_name(cfg.service_name.clone())
            .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
            .build();
        let mut out = Self::default();
        if cfg.traces {
            let exporter = opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(format!("{base}/v1/traces"))
                .with_headers(headers.clone())
                .build()
                .context("telemetry.otlp: trace exporter")?;
            out.tracer = Some(
                SdkTracerProvider::builder()
                    .with_batch_exporter(exporter)
                    .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
                        cfg.sample_ratio,
                    ))))
                    .with_resource(resource.clone())
                    .build(),
            );
        }
        if cfg.metrics {
            let exporter = opentelemetry_otlp::MetricExporter::builder()
                .with_http()
                .with_protocol(Protocol::HttpBinary)
                .with_endpoint(format!("{base}/v1/metrics"))
                .with_headers(headers)
                .build()
                .context("telemetry.otlp: metric exporter")?;
            let reader = PeriodicReader::builder(exporter)
                .with_interval(cfg.interval)
                .build();
            let provider = SdkMeterProvider::builder()
                .with_reader(reader)
                .with_resource(resource)
                .build();
            opentelemetry::global::set_meter_provider(provider.clone());
            out.meter = Some(provider);
        }
        Ok(out)
    }

    /// The `tracing` layer that turns spans into OTLP spans, when traces are on.
    pub fn layer<S>(&self) -> Option<tracing_opentelemetry::OpenTelemetryLayer<S, SdkTracer>>
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a>,
    {
        let tracer = self.tracer.as_ref()?.tracer(SCOPE);
        Some(tracing_opentelemetry::layer().with_tracer(tracer))
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        if let Some(t) = self.tracer.take() {
            if let Err(e) = t.shutdown() {
                eprintln!("telemetry: sending the last spans: {e}");
            }
        }
        if let Some(m) = self.meter.take() {
            if let Err(e) = m.shutdown() {
                eprintln!("telemetry: sending the last metrics: {e}");
            }
        }
    }
}

/// Exports the `/metrics` families through the global meter until `stop`.
/// Counters and gauges are observed from the latest snapshot; the request
/// duration histogram is recorded as requests finish.
pub fn export_metrics(st: AppState, interval: Duration, stop: CancellationToken) {
    let meter = opentelemetry::global::meter(SCOPE);
    st.svc.events.metrics.export_duration(&meter);
    let latest: Arc<Mutex<Snapshot>> = Arc::default();
    tokio::spawn(async move {
        let mut instruments = Instruments::default();
        let mut tick = tokio::time::interval(interval.min(REFRESH));
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tick.tick() => {}
            }
            match crate::metrics::snapshot(&st).await {
                Ok(snap) => {
                    // A family can appear later (the first GC, the first probe).
                    for f in snap.families.iter().filter(|f| f.kind != "histogram") {
                        instruments.add(&meter, f, &latest);
                    }
                    *latest.lock().unwrap() = snap;
                }
                Err(e) => tracing::warn!(err = %e, "collecting metrics for OTLP"),
            }
        }
    });
}

/// Observable instruments live as long as they are held.
#[derive(Default)]
struct Instruments {
    names: BTreeSet<&'static str>,
    counters: Vec<ObservableCounter<f64>>,
    gauges: Vec<ObservableGauge<f64>>,
}

impl Instruments {
    fn add(&mut self, meter: &Meter, f: &Family, latest: &Arc<Mutex<Snapshot>>) {
        if !self.names.insert(f.name) {
            return;
        }
        let (name, latest) = (f.name, latest.clone());
        let observe = move |o: &dyn AsyncInstrument<f64>| {
            let snap = latest.lock().unwrap();
            let Some(f) = snap.families.iter().find(|f| f.name == name) else {
                return;
            };
            for s in &f.samples {
                let attrs: Vec<KeyValue> = s
                    .labels
                    .iter()
                    .map(|(k, v)| KeyValue::new(*k, v.clone()))
                    .collect();
                o.observe(s.value, &attrs);
            }
        };
        if f.kind == "counter" {
            self.counters.push(
                meter
                    .f64_observable_counter(name)
                    .with_description(f.help)
                    .with_callback(observe)
                    .build(),
            );
        } else {
            self.gauges.push(
                meter
                    .f64_observable_gauge(name)
                    .with_description(f.help)
                    .with_callback(observe)
                    .build(),
            );
        }
    }
}
