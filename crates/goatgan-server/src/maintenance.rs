//! Background upkeep: writing download times, scheduled cleanup and GC.
//! What ran last is kept here for the metrics and the scheduler.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::access::AccessLog;
use crate::config::{GcConfig, MaintenanceConfig};
use crate::db::now_unix;
use crate::service::{CleanupReport, GcReport, Service};

/// Who scheduled runs are audited as.
pub const SYSTEM: &str = "system";

#[derive(Default)]
pub struct Maintenance {
    pub access: AccessLog,
    config: Mutex<MaintenanceConfig>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Repository → when its cleanup last started (Unix seconds).
    cleanup_started: HashMap<String, i64>,
    cleanup_running: HashSet<String>,
    /// Repository → when the last cleanup finished and what it removed.
    cleanup_done: HashMap<String, (i64, CleanupReport)>,
    /// Totals since start, per repository: (files, bytes).
    cleanup_totals: HashMap<String, (u64, u64)>,
    gc_started: Option<i64>,
    gc_running: bool,
    gc_done: Option<(i64, GcReport)>,
    gc_reclaimed: u64,
    verify_running: bool,
}

/// Last runs, for `/metrics`.
pub struct Snapshot {
    pub cleanup: Vec<(String, Option<i64>, u64, u64)>,
    pub gc_last: Option<i64>,
    pub gc_last_report: Option<GcReport>,
    pub gc_reclaimed: u64,
    pub gc_running: bool,
}

impl Maintenance {
    pub fn configure(&self, cfg: MaintenanceConfig) {
        *self.config.lock().unwrap() = cfg;
    }

    pub fn gc_config(&self) -> GcConfig {
        self.config.lock().unwrap().gc.clone()
    }

    fn access_flush(&self) -> Duration {
        self.config
            .lock()
            .unwrap()
            .access_flush
            .max(Duration::from_secs(1))
    }

    /// Marks a repository's cleanup as running. `false` = one already is.
    pub fn begin_cleanup(&self, repo: &str) -> bool {
        let mut s = self.state.lock().unwrap();
        if !s.cleanup_running.insert(repo.to_string()) {
            return false;
        }
        s.cleanup_started.insert(repo.to_string(), now_unix());
        true
    }

    pub fn end_cleanup(&self, repo: &str, report: Option<CleanupReport>) {
        let mut s = self.state.lock().unwrap();
        s.cleanup_running.remove(repo);
        if let Some(r) = report {
            let t = s.cleanup_totals.entry(repo.to_string()).or_default();
            t.0 += r.removed;
            t.1 += r.bytes;
            s.cleanup_done.insert(repo.to_string(), (now_unix(), r));
        }
    }

    pub fn begin_gc(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        if s.gc_running {
            return false;
        }
        s.gc_running = true;
        s.gc_started = Some(now_unix());
        true
    }

    pub fn end_gc(&self, report: Option<GcReport>) {
        let mut s = self.state.lock().unwrap();
        s.gc_running = false;
        if let Some(r) = report {
            if !r.dry_run {
                s.gc_reclaimed += r.reclaimed_bytes;
            }
            s.gc_done = Some((now_unix(), r));
        }
    }

    /// Marks blob verification as running. `false` = it already is.
    pub fn begin_verify(&self) -> bool {
        !std::mem::replace(&mut self.state.lock().unwrap().verify_running, true)
    }

    pub fn end_verify(&self) {
        self.state.lock().unwrap().verify_running = false;
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = self.state.lock().unwrap();
        let mut repos: Vec<&String> = s
            .cleanup_done
            .keys()
            .chain(s.cleanup_totals.keys())
            .collect();
        repos.sort();
        repos.dedup();
        Snapshot {
            cleanup: repos
                .into_iter()
                .map(|r| {
                    let (files, bytes) = s.cleanup_totals.get(r).copied().unwrap_or_default();
                    (r.clone(), s.cleanup_done.get(r).map(|d| d.0), files, bytes)
                })
                .collect(),
            gc_last: s.gc_done.as_ref().map(|d| d.0),
            gc_last_report: s.gc_done.as_ref().map(|d| d.1.clone()),
            gc_reclaimed: s.gc_reclaimed,
            gc_running: s.gc_running,
        }
    }

    /// Start times of past runs, from the audit log (so a restart does not
    /// reset the schedule).
    async fn load_history(&self, svc: &Service) -> anyhow::Result<()> {
        let cleanup = svc.db.last_audit("cleanup.run").await?;
        let gc = svc.db.last_audit("gc.run").await?;
        let mut s = self.state.lock().unwrap();
        for (repo, at) in cleanup {
            s.cleanup_started.entry(repo).or_insert(at);
        }
        // Dry runs are audited as `gc.run` with target `dry-run`; they do not count.
        if let Some((_, at)) = gc.into_iter().find(|(t, _)| t.is_empty()) {
            s.gc_started.get_or_insert(at);
        }
        Ok(())
    }

    /// Repositories whose scheduled cleanup is due, and whether GC is.
    fn due(&self, svc: &Service, now: i64) -> (Vec<String>, bool) {
        let s = self.state.lock().unwrap();
        let repos = svc
            .repos()
            .into_iter()
            .filter(|r| r.active)
            .filter_map(|r| {
                let every = r.settings.cleanup.as_ref()?.interval().ok()??;
                let last = s.cleanup_started.get(&r.name).copied();
                let due = last.is_none_or(|l| now - l >= every.as_secs() as i64);
                (due && !s.cleanup_running.contains(&r.name)).then(|| r.name.clone())
            })
            .collect();
        let gc = self.config.lock().unwrap().gc.every.is_some_and(|every| {
            !s.gc_running
                && s.gc_started
                    .is_none_or(|l| now - l >= every.as_secs() as i64)
        });
        (repos, gc)
    }
}

/// Runs until `stop`: writes download times every `maintenance.accessFlush`
/// and starts scheduled cleanups and GC as jobs. The caller flushes once more
/// after the server has drained.
pub async fn run(svc: Arc<Service>, stop: CancellationToken) {
    let m = &svc.maintenance;
    if let Err(e) = m.load_history(&svc).await {
        tracing::warn!(err = %e, "reading past cleanup runs");
    }
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_flush = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tick.tick() => {}
        }
        if last_flush.elapsed() >= m.access_flush() {
            last_flush = tokio::time::Instant::now();
            svc.flush_access().await;
        }
        let (repos, gc) = m.due(&svc, now_unix());
        for repo in repos {
            match crate::ops::cleanup::run(&svc, SYSTEM, &repo, None).await {
                Ok(_) => {}
                Err(e) => {
                    // Do not retry every second: wait for the next interval.
                    m.state
                        .lock()
                        .unwrap()
                        .cleanup_started
                        .insert(repo.clone(), now_unix());
                    tracing::warn!(repo, err = %e.message, "scheduled cleanup not started");
                }
            }
        }
        if gc {
            if let Err(e) = crate::ops::cleanup::gc(&svc, SYSTEM, false).await {
                m.state.lock().unwrap().gc_started = Some(now_unix());
                tracing::warn!(err = %e.message, "scheduled gc not started");
            }
        }
    }
}
