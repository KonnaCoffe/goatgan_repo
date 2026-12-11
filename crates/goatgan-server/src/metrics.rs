//! `GET /metrics` in the Prometheus text format (version 0.0.4).
//!
//! Written by hand rather than with a metrics crate: the server exports a
//! fixed, small set of families, most of them read from state it keeps anyway
//! (the database, the job list, the network prober) at scrape time. Request
//! counters are recorded where the console's request events are counted.
//! See docs/architecture.md 10.4 for the list and the access rule.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;

use crate::config::RepoKind;
use crate::db::{now_unix, RepoUsage};
use crate::events::{Outcome, RequestEvent};
use crate::http::AppState;
use crate::permissions::Permission;

/// Upper bounds (seconds) of the request duration histogram.
const BUCKETS: [f64; 13] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
const OUTCOMES: [(Outcome, &str); 6] = [
    (Outcome::Hit, "hit"),
    (Outcome::Fetch, "fetch"),
    (Outcome::Stale, "stale"),
    (Outcome::Miss, "miss"),
    (Outcome::Upload, "upload"),
    (Outcome::Error, "error"),
];
pub(crate) const DURATION: &str = "goatgan_request_duration_seconds";
const DURATION_HELP: &str = "Time to answer a repository request.";
/// Storage figures come from a GROUP BY over all assets: reuse them briefly.
const USAGE_TTL: Duration = Duration::from_secs(10);

/// Per-repository usage and blob totals per storage, with when they were read.
type Usage = (Instant, Vec<RepoUsage>, Vec<(String, i64, i64)>);

#[derive(Default, Clone)]
struct RepoCounters {
    outcomes: [u64; 6],
    /// Cumulative counts per bucket are built when rendering.
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum_secs: f64,
    bytes: u64,
}

#[derive(Default, Clone, Copy)]
struct Upstream {
    errors: u64,
    last_ok: Option<i64>,
    last_error: Option<i64>,
}

/// Counters of repository requests since start.
pub struct RequestMetrics {
    repos: Mutex<BTreeMap<String, RepoCounters>>,
    upstream: Mutex<BTreeMap<String, Upstream>>,
    anonymous: AtomicBool,
    started: i64,
    usage: tokio::sync::Mutex<Option<Usage>>,
    /// The request duration histogram of the OTLP export, when it runs.
    otlp_duration: std::sync::OnceLock<opentelemetry::metrics::Histogram<f64>>,
}

impl Default for RequestMetrics {
    fn default() -> Self {
        Self {
            repos: Mutex::default(),
            upstream: Mutex::default(),
            anonymous: AtomicBool::new(false),
            started: now_unix(),
            usage: tokio::sync::Mutex::new(None),
            otlp_duration: std::sync::OnceLock::new(),
        }
    }
}

impl RequestMetrics {
    /// `metrics.anonymous` from the config.
    pub fn set_anonymous(&self, yes: bool) {
        self.anonymous.store(yes, Ordering::Relaxed);
    }

    /// Records request durations in `meter` as well (`crate::telemetry`).
    pub(crate) fn export_duration(&self, meter: &opentelemetry::metrics::Meter) {
        let h = meter
            .f64_histogram(DURATION)
            .with_unit("s")
            .with_description(DURATION_HELP)
            .with_boundaries(BUCKETS.to_vec())
            .build();
        let _ = self.otlp_duration.set(h);
    }

    pub(crate) fn record(&self, ev: &RequestEvent) {
        let secs = ev.ms as f64 / 1000.0;
        if let Some(h) = self.otlp_duration.get() {
            h.record(
                secs,
                &[opentelemetry::KeyValue::new("repo", ev.repo.clone())],
            );
        }
        {
            let mut m = self.repos.lock().unwrap();
            let c = m.entry(ev.repo.clone()).or_default();
            if let Some(i) = OUTCOMES.iter().position(|(o, _)| *o == ev.outcome) {
                c.outcomes[i] += 1;
            }
            if let Some(i) = BUCKETS.iter().position(|b| secs <= *b) {
                c.buckets[i] += 1;
            }
            c.count += 1;
            c.sum_secs += secs;
            c.bytes += ev.bytes;
        }
        // Upstream health belongs to the proxy that answered, also through a group.
        let target = ev.via.as_ref().unwrap_or(&ev.repo);
        let now = ev.at / 1000;
        if ev.outcome == Outcome::Fetch {
            let mut u = self.upstream.lock().unwrap();
            u.entry(target.clone()).or_default().last_ok = Some(now);
        } else if ev.status == StatusCode::BAD_GATEWAY.as_u16() {
            let mut u = self.upstream.lock().unwrap();
            let e = u.entry(target.clone()).or_default();
            e.errors += 1;
            e.last_error = Some(now);
        }
    }

    async fn usage(
        &self,
        db: &crate::db::Db,
    ) -> anyhow::Result<(Vec<RepoUsage>, Vec<(String, i64, i64)>)> {
        let mut cached = self.usage.lock().await;
        if let Some((at, rows, totals)) = cached.as_ref() {
            if at.elapsed() < USAGE_TTL {
                return Ok((rows.clone(), totals.clone()));
            }
        }
        let rows = db.repo_usage().await?;
        let totals = db.blob_totals_by_storage().await?;
        *cached = Some((Instant::now(), rows.clone(), totals.clone()));
        Ok((rows, totals))
    }
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/metrics", get(metrics))
}

async fn metrics(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if !st.svc.events.metrics.anonymous.load(Ordering::Relaxed) {
        match crate::http::principal(&st.svc, &headers).await {
            Err(resp) => return resp,
            Ok(None) => {
                let mut r = (StatusCode::UNAUTHORIZED, "authentication required\n").into_response();
                r.headers_mut().insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("Basic realm=\"goatgan\""),
                );
                return r;
            }
            // Any scope of an admin will do: metrics change nothing, but name
            // every repository. Others need to be allowed to read the system.
            // A token holding no scope at all has no rights.
            Ok(Some(p))
                if !(p.may(Permission::SystemRead)
                    || (p.role == "admin" && p.scopes.as_ref().is_none_or(|s| !s.is_empty()))) =>
            {
                return (StatusCode::FORBIDDEN, "admin or system:read only\n").into_response()
            }
            Ok(Some(_)) => {}
        }
    }
    match snapshot(&st).await {
        Ok(snap) => (
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            snap.prometheus(),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(err = %e, "rendering metrics");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error\n").into_response()
        }
    }
}

/// Every family with its samples at one moment. `GET /metrics` prints it in
/// the text format; the OTLP export (`crate::telemetry`) reads the same values.
#[derive(Default, Clone)]
pub struct Snapshot {
    pub families: Vec<Family>,
}

#[derive(Clone)]
pub struct Family {
    pub name: &'static str,
    /// `counter`, `gauge` or `histogram`.
    pub kind: &'static str,
    pub help: &'static str,
    pub samples: Vec<Sample>,
}

#[derive(Clone)]
pub struct Sample {
    /// The family's name, or for a histogram one of its `_bucket`, `_sum` and `_count` series.
    pub name: &'static str,
    pub labels: Vec<(&'static str, String)>,
    pub value: f64,
}

impl Snapshot {
    fn family(&mut self, name: &'static str, kind: &'static str, help: &'static str) {
        self.families.push(Family {
            name,
            kind,
            help,
            samples: Vec::new(),
        });
    }

    /// Adds to the family declared last.
    fn sample(
        &mut self,
        name: &'static str,
        labels: &[(&'static str, &str)],
        value: impl Into<f64>,
    ) {
        let f = self
            .families
            .last_mut()
            .expect("a family before its samples");
        f.samples.push(Sample {
            name,
            labels: labels.iter().map(|(k, v)| (*k, v.to_string())).collect(),
            value: value.into(),
        });
    }

    /// Text exposition: `# HELP`, `# TYPE`, then samples.
    pub fn prometheus(&self) -> String {
        let mut o = String::new();
        for f in &self.families {
            let _ = writeln!(o, "# HELP {} {}", f.name, f.help);
            let _ = writeln!(o, "# TYPE {} {}", f.name, f.kind);
            for s in &f.samples {
                o.push_str(s.name);
                if !s.labels.is_empty() {
                    o.push('{');
                    for (i, (k, v)) in s.labels.iter().enumerate() {
                        if i > 0 {
                            o.push(',');
                        }
                        let _ = write!(o, "{k}=\"{}\"", escape(v));
                    }
                    o.push('}');
                }
                let _ = writeln!(o, " {}", number(s.value));
            }
        }
        o
    }
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn number(v: f64) -> String {
    if v.is_infinite() {
        if v > 0.0 { "+Inf" } else { "-Inf" }.into()
    } else if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

pub async fn snapshot(st: &AppState) -> anyhow::Result<Snapshot> {
    let svc = &st.svc;
    let m = &svc.events.metrics;
    let mut o = Snapshot::default();

    o.family("goatgan_build_info", "gauge", "Goatgan Repo version.");
    o.sample(
        "goatgan_build_info",
        &[("version", env!("CARGO_PKG_VERSION"))],
        1,
    );
    o.family(
        "goatgan_start_time_seconds",
        "gauge",
        "When the server started (Unix time).",
    );
    o.sample("goatgan_start_time_seconds", &[], m.started as f64);

    o.family(
        "goatgan_http_requests_in_flight",
        "gauge",
        "HTTP requests being served (repository, API and console requests).",
    );
    o.sample(
        "goatgan_http_requests_in_flight",
        &[],
        st.console.inflight.load(Ordering::Relaxed) as f64,
    );

    // ---- repository requests ----
    let repos = m.repos.lock().unwrap().clone();
    o.family(
        "goatgan_requests_total",
        "counter",
        "Repository requests by result: hit, fetch, stale, miss, upload, error.",
    );
    for (repo, c) in &repos {
        for (i, (_, name)) in OUTCOMES.iter().enumerate() {
            o.sample(
                "goatgan_requests_total",
                &[("repo", repo), ("outcome", name)],
                c.outcomes[i] as f64,
            );
        }
    }
    o.family(DURATION, "histogram", DURATION_HELP);
    for (repo, c) in &repos {
        let mut cum = 0;
        for (i, b) in BUCKETS.iter().enumerate() {
            cum += c.buckets[i];
            let le = number(*b);
            o.sample(
                "goatgan_request_duration_seconds_bucket",
                &[("repo", repo), ("le", &le)],
                cum as f64,
            );
        }
        o.sample(
            "goatgan_request_duration_seconds_bucket",
            &[("repo", repo), ("le", "+Inf")],
            c.count as f64,
        );
        o.sample(
            "goatgan_request_duration_seconds_sum",
            &[("repo", repo)],
            c.sum_secs,
        );
        o.sample(
            "goatgan_request_duration_seconds_count",
            &[("repo", repo)],
            c.count as f64,
        );
    }
    o.family(
        "goatgan_response_bytes_total",
        "counter",
        "Bytes of repository responses.",
    );
    for (repo, c) in &repos {
        o.sample(
            "goatgan_response_bytes_total",
            &[("repo", repo)],
            c.bytes as f64,
        );
    }

    // ---- storage ----
    let (usage, totals) = m.usage(&svc.db).await?;
    let all = svc.repos();
    o.family(
        "goatgan_repository_info",
        "gauge",
        "Repositories with their format and kind.",
    );
    for r in &all {
        o.sample(
            "goatgan_repository_info",
            &[
                ("repo", &r.name),
                ("format", r.format.name()),
                ("kind", r.kind.as_str()),
            ],
            1,
        );
    }
    o.family(
        "goatgan_repository_files",
        "gauge",
        "Files stored in a repository (hosted files or proxy cache).",
    );
    let by_id: BTreeMap<i64, &RepoUsage> = usage.iter().map(|u| (u.repo_id, u)).collect();
    let stored = |id: i64| by_id.get(&id).map_or((0, 0), |u| (u.assets, u.bytes));
    for r in all.iter().filter(|r| r.kind != RepoKind::Group) {
        o.sample(
            "goatgan_repository_files",
            &[("repo", &r.name)],
            stored(r.id).0 as f64,
        );
    }
    o.family(
        "goatgan_repository_bytes",
        "gauge",
        "Size of a repository's files (content shared with other repositories counts in each).",
    );
    for r in all.iter().filter(|r| r.kind != RepoKind::Group) {
        o.sample(
            "goatgan_repository_bytes",
            &[("repo", &r.name)],
            stored(r.id).1 as f64,
        );
    }
    // Every configured storage, empty ones too.
    let by_storage: BTreeMap<&str, (i64, i64)> = totals
        .iter()
        .map(|(s, n, b)| (s.as_str(), (*n, *b)))
        .collect();
    let storages: Vec<(&str, (i64, i64))> = svc
        .stores
        .names()
        .map(|s| (s, by_storage.get(s).copied().unwrap_or_default()))
        .collect();
    o.family(
        "goatgan_blobs",
        "gauge",
        "Distinct contents in a blob storage.",
    );
    for (s, (n, _)) in &storages {
        o.sample("goatgan_blobs", &[("storage", s)], *n as f64);
    }
    o.family(
        "goatgan_blob_bytes",
        "gauge",
        "Bytes in a blob storage (each content once).",
    );
    for (s, (_, b)) in &storages {
        o.sample("goatgan_blob_bytes", &[("storage", s)], *b as f64);
    }

    // ---- network and upstreams ----
    let net = svc.net.status();
    o.family(
        "goatgan_network_mode",
        "gauge",
        "The configured network mode (1 for the current one).",
    );
    for mode in ["online", "offline", "auto"] {
        let on = net.mode.as_str() == mode;
        o.sample("goatgan_network_mode", &[("mode", mode)], u8::from(on));
    }
    o.family(
        "goatgan_network_offline",
        "gauge",
        "1 when proxies serve only their cache (offline mode, or auto mode after failed probes).",
    );
    o.sample("goatgan_network_offline", &[], u8::from(net.offline));
    if let Some(at) = net.last_probe {
        o.family(
            "goatgan_network_last_probe_timestamp_seconds",
            "gauge",
            "When auto mode last probed connectivity.",
        );
        o.sample(
            "goatgan_network_last_probe_timestamp_seconds",
            &[],
            at as f64,
        );
    }
    let upstream = m.upstream.lock().unwrap().clone();
    o.family(
        "goatgan_upstream_up",
        "gauge",
        "1 if the proxy's last upstream fetch succeeded, 0 if it failed (502). Proxies not yet asked are absent.",
    );
    for (repo, u) in &upstream {
        let up = u.last_ok.unwrap_or(i64::MIN) >= u.last_error.unwrap_or(i64::MIN);
        o.sample("goatgan_upstream_up", &[("repo", repo)], u8::from(up));
    }
    o.family(
        "goatgan_upstream_errors_total",
        "counter",
        "Requests a proxy answered with 502 because its upstream failed.",
    );
    for (repo, u) in &upstream {
        o.sample(
            "goatgan_upstream_errors_total",
            &[("repo", repo)],
            u.errors as f64,
        );
    }
    o.family(
        "goatgan_upstream_last_success_timestamp_seconds",
        "gauge",
        "When the proxy last fetched from its upstream.",
    );
    for (repo, u) in &upstream {
        if let Some(at) = u.last_ok {
            o.sample(
                "goatgan_upstream_last_success_timestamp_seconds",
                &[("repo", repo)],
                at as f64,
            );
        }
    }

    // ---- jobs and maintenance ----
    let mut jobs: BTreeMap<(String, &'static str), u64> = BTreeMap::new();
    for j in svc.jobs.list() {
        let state = match j.state {
            crate::jobs::State::Running => "running",
            crate::jobs::State::Done => "done",
            crate::jobs::State::Failed => "failed",
            crate::jobs::State::Cancelled => "cancelled",
        };
        *jobs.entry((j.name, state)).or_default() += 1;
    }
    o.family(
        "goatgan_jobs",
        "gauge",
        "Jobs the server remembers (running, and the last 100 finished) by name and state.",
    );
    for ((name, state), n) in &jobs {
        o.sample(
            "goatgan_jobs",
            &[("name", name), ("state", state)],
            *n as f64,
        );
    }
    o.family("goatgan_jobs_running", "gauge", "Jobs running now.");
    let running: u64 = jobs
        .iter()
        .filter(|((_, s), _)| *s == "running")
        .map(|(_, n)| n)
        .sum();
    o.sample("goatgan_jobs_running", &[], running as f64);

    let snap = svc.maintenance.snapshot();
    o.family(
        "goatgan_cleanup_last_run_timestamp_seconds",
        "gauge",
        "When a repository's last cleanup finished (since start).",
    );
    for (repo, last, _, _) in &snap.cleanup {
        if let Some(at) = last {
            o.sample(
                "goatgan_cleanup_last_run_timestamp_seconds",
                &[("repo", repo)],
                *at as f64,
            );
        }
    }
    o.family(
        "goatgan_cleanup_removed_files_total",
        "counter",
        "Files removed by cleanup policies since start.",
    );
    for (repo, _, files, _) in &snap.cleanup {
        o.sample(
            "goatgan_cleanup_removed_files_total",
            &[("repo", repo)],
            *files as f64,
        );
    }
    o.family(
        "goatgan_cleanup_removed_bytes_total",
        "counter",
        "Bytes of files removed by cleanup policies since start.",
    );
    for (repo, _, _, bytes) in &snap.cleanup {
        o.sample(
            "goatgan_cleanup_removed_bytes_total",
            &[("repo", repo)],
            *bytes as f64,
        );
    }
    o.family(
        "goatgan_gc_reclaimed_bytes_total",
        "counter",
        "Bytes blob GC freed since start (unreferenced and stray content, temporary files).",
    );
    o.sample(
        "goatgan_gc_reclaimed_bytes_total",
        &[],
        snap.gc_reclaimed as f64,
    );
    if let Some(at) = snap.gc_last {
        o.family(
            "goatgan_gc_last_run_timestamp_seconds",
            "gauge",
            "When the last blob GC (or dry run) finished.",
        );
        o.sample("goatgan_gc_last_run_timestamp_seconds", &[], at as f64);
    }
    if let Some(r) = &snap.gc_last_report {
        o.family(
            "goatgan_gc_missing_blobs",
            "gauge",
            "Known contents the last GC found missing from blob storage.",
        );
        o.sample("goatgan_gc_missing_blobs", &[], r.missing as f64);
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_format() {
        let mut o = Snapshot::default();
        o.family("x_total", "counter", "Things.");
        o.sample("x_total", &[("repo", "a\"b\\c\nd")], 3);
        o.sample("x_total", &[], 0.25);
        assert_eq!(
            o.prometheus(),
            "# HELP x_total Things.\n# TYPE x_total counter\nx_total{repo=\"a\\\"b\\\\c\\nd\"} 3\nx_total 0.25\n"
        );
        assert_eq!(number(f64::INFINITY), "+Inf");
        assert_eq!(number(5.0), "5");
    }

    #[test]
    fn counts_requests_and_upstream_health() {
        let m = RequestMetrics::default();
        let ev = |repo: &str, via: Option<&str>, outcome, status, ms| RequestEvent {
            at: 1_000_000,
            repo: repo.into(),
            via: via.map(Into::into),
            method: "GET".into(),
            path: "a".into(),
            outcome,
            status,
            ms,
            bytes: 10,
        };
        m.record(&ev("public", Some("central"), Outcome::Fetch, 200, 3));
        m.record(&ev("central", None, Outcome::Error, 502, 70_000));
        let repos = m.repos.lock().unwrap().clone();
        assert_eq!(repos["public"].outcomes[1], 1);
        assert_eq!(repos["public"].buckets[0], 1);
        // Slower than the last bucket: only in +Inf (the count).
        assert_eq!(repos["central"].buckets.iter().sum::<u64>(), 0);
        assert_eq!(repos["central"].count, 1);
        let up = m.upstream.lock().unwrap().clone();
        assert_eq!(up["central"].errors, 1);
        assert_eq!(up["central"].last_ok, Some(1000));
        assert!(!up.contains_key("public"));
    }
}
