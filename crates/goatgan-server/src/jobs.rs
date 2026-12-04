//! Long-running admin work (cache invalidation, imports) with progress the
//! console shows live on the `jobs` topic.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::db::now_unix;
use crate::events::{Events, Topic};

/// Finished jobs kept for the snapshot.
const KEEP: usize = 100;
/// Progress events per job at most this often.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[schema(as = JobState)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub repo: String,
    pub detail: String,
    pub state: State,
    pub done: u64,
    pub total: u64,
    pub by: String,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// What the job produced (counts), once finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct Entry {
    job: Job,
    cancel: CancellationToken,
}

pub struct Jobs {
    events: Arc<Events>,
    next: AtomicU64,
    list: Mutex<VecDeque<Entry>>,
}

impl Jobs {
    pub fn new(events: Arc<Events>) -> Self {
        Self {
            events,
            next: AtomicU64::new(1),
            list: Mutex::default(),
        }
    }

    /// Registers a running job and publishes it before returning, so a
    /// command's reply follows the job's first event.
    pub fn start(
        self: &Arc<Self>,
        name: &str,
        repo: &str,
        detail: &str,
        by: &str,
        total: u64,
    ) -> Handle {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let job = Job {
            id,
            name: name.into(),
            repo: repo.into(),
            detail: detail.into(),
            state: State::Running,
            done: 0,
            total,
            by: by.into(),
            started_at: now_unix(),
            finished_at: None,
            result: None,
            error: None,
        };
        {
            let mut l = self.list.lock().unwrap();
            while l.len() >= KEEP {
                match l.iter().position(|e| e.job.state != State::Running) {
                    Some(i) => {
                        l.remove(i);
                    }
                    None => break,
                }
            }
            self.events.publish(Topic::Jobs, &job);
            l.push_back(Entry {
                job,
                cancel: cancel.clone(),
            });
        }
        Handle {
            jobs: self.clone(),
            id,
            cancel,
            last: Mutex::new(Instant::now()),
            span: tracing::info_span!(
                "job",
                otel.name = %format!("job {name}"),
                otel.status_code = tracing::field::Empty,
                job.id = id,
                job.name = name,
                goatgan.repo = repo,
            ),
        }
    }

    pub fn list(&self) -> Vec<Job> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.job.clone())
            .collect()
    }

    pub fn get(&self, id: u64) -> Option<Job> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.job.id == id)
            .map(|e| e.job.clone())
    }

    /// Stops a running job. Its state turns `cancelled` at once; work already
    /// done stays. `None` = no such job; `Some(false)` = it had already ended.
    pub fn cancel(&self, id: u64) -> Option<(Job, bool)> {
        let mut l = self.list.lock().unwrap();
        let e = l.iter_mut().find(|e| e.job.id == id)?;
        if e.job.state != State::Running {
            return Some((e.job.clone(), false));
        }
        e.cancel.cancel();
        e.job.state = State::Cancelled;
        e.job.finished_at = Some(now_unix());
        self.events.publish(Topic::Jobs, &e.job);
        Some((e.job.clone(), true))
    }

    /// Asks every running job to stop (server shutdown).
    pub fn cancel_all(&self) {
        for e in self.list.lock().unwrap().iter() {
            e.cancel.cancel();
        }
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Job)) {
        let mut l = self.list.lock().unwrap();
        if let Some(e) = l.iter_mut().find(|e| e.job.id == id) {
            f(&mut e.job);
            self.events.publish(Topic::Jobs, &e.job);
        }
    }
}

/// The running side of a job.
pub struct Handle {
    jobs: Arc<Jobs>,
    pub id: u64,
    cancel: CancellationToken,
    last: Mutex<Instant>,
    /// Open from start to finish: the job's span in a trace.
    span: tracing::Span,
}

impl Handle {
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Reports progress; events go out at most four times a second, and
    /// at once when the total changes.
    pub fn progress(&self, done: u64, total: u64) {
        {
            let mut last = self.last.lock().unwrap();
            let total_changed = self.jobs.get(self.id).is_some_and(|j| j.total != total);
            if !total_changed && last.elapsed() < PROGRESS_EVERY {
                return;
            }
            *last = Instant::now();
        }
        self.jobs.update(self.id, |j| {
            if j.state == State::Running {
                j.done = done;
                j.total = total.max(done);
            }
        });
    }

    /// Ends the job. A cancelled job stays cancelled but still gets its result.
    pub fn finish(self, done: u64, outcome: Result<serde_json::Value, String>) {
        if outcome.is_err() {
            self.span.record("otel.status_code", "error");
        }
        self.jobs.update(self.id, |j| {
            j.done = done;
            j.total = j.total.max(done);
            j.finished_at.get_or_insert(now_unix());
            match outcome {
                Ok(v) => {
                    j.result = Some(v);
                    if j.state == State::Running {
                        j.state = State::Done;
                    }
                }
                Err(e) => {
                    j.error = Some(e);
                    if j.state == State::Running {
                        j.state = State::Failed;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_and_events() {
        let ev = Arc::new(Events::new());
        let mut rx = ev.subscribe();
        let jobs = Arc::new(Jobs::new(ev.clone()));
        let h = jobs.start("import.dir", "files", "/x", "admin", 3);
        assert_eq!(rx.try_recv().unwrap().data["state"], "running");
        h.finish(3, Ok(serde_json::json!({ "imported": 3 })));
        let done = rx.try_recv().unwrap();
        assert_eq!(done.data["state"], "done");
        assert_eq!(done.data["result"]["imported"], 3);

        let h = jobs.start("cache.invalidate", "c", "", "admin", 10);
        let (j, stopped) = jobs.cancel(h.id).unwrap();
        assert!(stopped && h.cancelled());
        assert_eq!(j.state, State::Cancelled);
        h.finish(4, Ok(serde_json::json!({})));
        assert_eq!(jobs.list()[1].state, State::Cancelled);
        assert_eq!(jobs.list()[1].done, 4);
        assert!(!jobs.cancel(1).unwrap().1);
        assert!(jobs.cancel(99).is_none());
    }
}
