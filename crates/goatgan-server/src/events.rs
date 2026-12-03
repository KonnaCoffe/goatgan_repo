//! Change notifications for the console: one ordered stream of `(topic, seq, data)`.
//!
//! Producers (HTTP handlers, the network prober, the shutdown path) publish here
//! whether or not anyone listens; a send without receivers costs one lock.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::broadcast;

use crate::db::now_unix;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Topic {
    Service,
    Network,
    Repos,
    Requests,
    Jobs,
    Users,
    Tokens,
    Audit,
}

impl Topic {
    pub const ALL: [Topic; 8] = [
        Topic::Service,
        Topic::Network,
        Topic::Repos,
        Topic::Requests,
        Topic::Jobs,
        Topic::Users,
        Topic::Tokens,
        Topic::Audit,
    ];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Topic::Service => "service",
            Topic::Network => "network",
            Topic::Repos => "repos",
            Topic::Requests => "requests",
            Topic::Jobs => "jobs",
            Topic::Users => "users",
            Topic::Tokens => "tokens",
            Topic::Audit => "audit",
        }
    }

    /// Topics whose events may be dropped under load (the client is told how many).
    pub fn lossy(self) -> bool {
        self == Topic::Requests
    }
}

#[derive(Debug, Clone)]
pub struct Event {
    pub topic: Topic,
    pub seq: u64,
    pub data: Arc<serde_json::Value>,
}

/// How a repository request ended, as the console colours it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// Served from the cache or hosted storage.
    Hit,
    /// Fetched from upstream (including a 304 revalidation).
    Fetch,
    /// An expired copy served because upstream was unreachable or offline.
    Stale,
    /// 404, including the negative cache.
    Miss,
    /// A successful PUT or DELETE.
    Upload,
    /// Any other failure (401, 403, 409, 502, 500, ...).
    Error,
}

impl Outcome {
    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestEvent {
    /// Unix time in milliseconds.
    pub at: i64,
    pub repo: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    pub method: String,
    pub path: String,
    pub outcome: Outcome,
    pub status: u16,
    pub ms: u64,
    pub bytes: u64,
}

const SLOT_SECS: i64 = 30;
/// The window key that counts every request; no repository has an empty name.
const ALL: &str = "";
const SLOTS: usize = 10;
const RECENT: usize = 200;

#[derive(Default, Clone, Copy)]
struct Slot {
    start: i64,
    counts: [u64; 6],
}

/// Per-repository counts over the last five minutes in 30-second slots.
#[derive(Default)]
struct Window {
    slots: HashMap<String, [Slot; SLOTS]>,
    recent: VecDeque<RequestEvent>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RepoStats {
    pub hit: u64,
    pub fetch: u64,
    pub stale: u64,
    pub miss: u64,
    pub upload: u64,
    pub error: u64,
    /// Requests per 30-second slot, oldest first; the last slot is the current one.
    pub series: Vec<u64>,
}

/// Credentials that stopped being valid; console connections made with them close (4401).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revoked {
    /// The user was deleted, or their role or password changed.
    User(i64),
    Token(i64),
    /// A console session ended (logout).
    Session(i64),
}

pub struct Events {
    tx: broadcast::Sender<Event>,
    revoked: broadcast::Sender<Revoked>,
    /// Seq assignment and sending happen under one lock so receivers see each
    /// topic's seq strictly increasing.
    seqs: Mutex<HashMap<Topic, u64>>,
    window: Mutex<Window>,
    /// Counters since start for `GET /metrics`.
    pub metrics: crate::metrics::RequestMetrics,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(4096);
        let (revoked, _) = broadcast::channel(64);
        Self {
            tx,
            revoked,
            seqs: Mutex::default(),
            window: Mutex::default(),
            metrics: Default::default(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    pub fn revoke(&self, r: Revoked) {
        let _ = self.revoked.send(r);
    }

    pub fn revocations(&self) -> broadcast::Receiver<Revoked> {
        self.revoked.subscribe()
    }

    pub fn has_listeners(&self) -> bool {
        self.tx.receiver_count() > 0
    }

    /// The last seq published on `topic`. Read it *before* building a snapshot:
    /// an event published in between then arrives twice, never zero times.
    pub fn seq(&self, topic: Topic) -> u64 {
        self.seqs.lock().unwrap().get(&topic).copied().unwrap_or(0)
    }

    pub fn publish(&self, topic: Topic, data: impl Serialize) {
        let data = match serde_json::to_value(data) {
            Ok(v) => Arc::new(v),
            Err(e) => {
                tracing::error!(topic = topic.as_str(), err = %e, "event not serializable");
                return;
            }
        };
        let mut seqs = self.seqs.lock().unwrap();
        let seq = seqs.entry(topic).or_insert(0);
        *seq += 1;
        let _ = self.tx.send(Event {
            topic,
            seq: *seq,
            data,
        });
    }

    /// Counts a finished repository request and publishes it.
    pub fn request(&self, ev: RequestEvent) {
        self.metrics.record(&ev);
        {
            let mut w = self.window.lock().unwrap();
            let slot = ev.at / 1000 / SLOT_SECS;
            w.count(&ev.repo, slot, ev.outcome);
            w.count(ALL, slot, ev.outcome);
            if let Some(via) = &ev.via {
                w.count(via, slot, ev.outcome);
            }
            if w.recent.len() == RECENT {
                w.recent.pop_front();
            }
            w.recent.push_back(ev.clone());
        }
        self.publish(Topic::Requests, ev);
    }

    pub fn recent_requests(&self) -> Vec<RequestEvent> {
        self.window.lock().unwrap().recent.iter().cloned().collect()
    }

    /// Every request once, however many repositories it went through.
    pub fn total_stats(&self) -> RepoStats {
        self.stats(ALL)
    }

    pub fn stats(&self, repo: &str) -> RepoStats {
        let now_slot = now_unix() / SLOT_SECS;
        let w = self.window.lock().unwrap();
        let mut out = RepoStats {
            series: vec![0; SLOTS],
            ..Default::default()
        };
        let Some(slots) = w.slots.get(repo) else {
            return out;
        };
        for s in slots {
            let age = now_slot - s.start;
            if !(0..SLOTS as i64).contains(&age) {
                continue;
            }
            let c = s.counts;
            out.hit += c[Outcome::Hit.index()];
            out.fetch += c[Outcome::Fetch.index()];
            out.stale += c[Outcome::Stale.index()];
            out.miss += c[Outcome::Miss.index()];
            out.upload += c[Outcome::Upload.index()];
            out.error += c[Outcome::Error.index()];
            out.series[SLOTS - 1 - age as usize] = c.iter().sum();
        }
        out
    }
}

impl Window {
    fn count(&mut self, repo: &str, slot: i64, o: Outcome) {
        let slots = self.slots.entry(repo.to_string()).or_default();
        let s = &mut slots[(slot.rem_euclid(SLOTS as i64)) as usize];
        if s.start > slot {
            return; // older than what this slot already holds
        }
        if s.start != slot {
            *s = Slot {
                start: slot,
                counts: [0; 6],
            };
        }
        s.counts[o.index()] += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(repo: &str, via: Option<&str>, at: i64, outcome: Outcome) -> RequestEvent {
        RequestEvent {
            at,
            repo: repo.into(),
            via: via.map(Into::into),
            method: "GET".into(),
            path: "a/b".into(),
            outcome,
            status: 200,
            ms: 1,
            bytes: 0,
        }
    }

    #[test]
    fn seq_is_per_topic() {
        let e = Events::new();
        let mut rx = e.subscribe();
        e.publish(Topic::Network, 1);
        e.publish(Topic::Audit, 2);
        e.publish(Topic::Network, 3);
        let got: Vec<_> = (0..3)
            .map(|_| {
                let ev = rx.try_recv().unwrap();
                (ev.topic, ev.seq)
            })
            .collect();
        assert_eq!(
            got,
            [(Topic::Network, 1), (Topic::Audit, 1), (Topic::Network, 2)]
        );
        assert_eq!(e.seq(Topic::Network), 2);
        assert_eq!(e.seq(Topic::Repos), 0);
    }

    #[test]
    fn stats_count_the_last_five_minutes_and_group_members() {
        let e = Events::new();
        let now = now_unix() * 1000;
        e.request(ev("public", Some("central"), now, Outcome::Fetch));
        e.request(ev("central", None, now, Outcome::Hit));
        e.request(ev("central", None, now - 120_000, Outcome::Miss));
        e.request(ev("central", None, now - 600_000, Outcome::Hit)); // too old
        let c = e.stats("central");
        assert_eq!((c.hit, c.fetch, c.miss), (1, 1, 1));
        assert_eq!(c.series.iter().sum::<u64>(), 3);
        assert_eq!(c.series[SLOTS - 1], 2);
        assert_eq!(e.stats("public").fetch, 1);
        assert_eq!(e.stats("nothing").series.len(), SLOTS);
        let all = e.total_stats();
        assert_eq!(
            (all.hit, all.fetch, all.miss),
            (1, 1, 1),
            "the group's request once"
        );
        assert_eq!(e.recent_requests().len(), 4);
    }
}
