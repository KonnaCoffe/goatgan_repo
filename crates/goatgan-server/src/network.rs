//! Network mode: `online` always uses upstream, `offline` never does, `auto`
//! probes connectivity and goes offline after consecutive failures.

use std::sync::RwLock;
use std::time::Duration;

use serde::Serialize;

use crate::config::{NetworkConfig, NetworkMode};
use crate::events::{Events, Topic};

const OFFLINE_AFTER: u32 = 2;

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
#[schema(as = NetworkStatus)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub mode: NetworkMode,
    pub offline: bool,
    pub last_probe: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

struct State {
    mode: NetworkMode,
    down: bool,
    failures: u32,
    last_probe: Option<i64>,
    last_error: Option<String>,
}

pub struct Network {
    state: RwLock<State>,
    probe_url: String,
    interval: Duration,
    client: reqwest::Client,
    events: std::sync::Arc<Events>,
}

impl Network {
    pub fn new(
        cfg: &NetworkConfig,
        client: reqwest::Client,
        events: std::sync::Arc<Events>,
    ) -> Self {
        Self {
            state: RwLock::new(State {
                mode: cfg.mode,
                down: false,
                failures: 0,
                last_probe: None,
                last_error: None,
            }),
            probe_url: cfg.probe_url.clone(),
            interval: cfg.probe_interval,
            client,
            events,
        }
    }

    pub fn offline(&self) -> bool {
        let s = self.state.read().unwrap();
        match s.mode {
            NetworkMode::Online => false,
            NetworkMode::Offline => true,
            NetworkMode::Auto => s.down,
        }
    }

    pub fn set_mode(&self, mode: NetworkMode) {
        {
            let mut s = self.state.write().unwrap();
            s.mode = mode;
            s.down = false;
            s.failures = 0;
        }
        self.events.publish(Topic::Network, self.status());
    }

    pub fn status(&self) -> Status {
        let s = self.state.read().unwrap();
        Status {
            mode: s.mode,
            offline: self.offline_locked(&s),
            last_probe: s.last_probe,
            last_error: s.last_error.clone(),
        }
    }

    fn offline_locked(&self, s: &State) -> bool {
        match s.mode {
            NetworkMode::Online => false,
            NetworkMode::Offline => true,
            NetworkMode::Auto => s.down,
        }
    }

    pub async fn probe(&self) {
        if self.state.read().unwrap().mode != NetworkMode::Auto || self.probe_url.is_empty() {
            return;
        }
        let res = self
            .client
            .head(&self.probe_url)
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        {
            let mut s = self.state.write().unwrap();
            s.last_probe = Some(crate::db::now_unix());
            match res {
                Ok(_) => {
                    s.failures = 0;
                    s.down = false;
                    s.last_error = None;
                }
                Err(e) => {
                    s.failures += 1;
                    s.down = s.failures >= OFFLINE_AFTER;
                    s.last_error = Some(e.to_string());
                }
            }
        }
        self.events.publish(Topic::Network, self.status());
    }

    pub async fn run(self: std::sync::Arc<Self>, stop: tokio_util::sync::CancellationToken) {
        let mut tick = tokio::time::interval(self.interval.max(Duration::from_secs(1)));
        loop {
            tokio::select! {
                _ = tick.tick() => self.probe().await,
                _ = stop.cancelled() => return,
            }
        }
    }
}
