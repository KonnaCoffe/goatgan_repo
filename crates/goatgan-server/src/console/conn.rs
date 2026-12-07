//! One console connection: subscriptions, event forwarding, commands, heartbeat.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{close_code, CloseFrame, Message, Utf8Bytes, WebSocket};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::{
    self,
    error::{RecvError, TryRecvError},
};

use super::{commands, views, Console};
use crate::auth::Principal;
use crate::events::{Event, Revoked, Topic};

const PING_EVERY: Duration = Duration::from_secs(20);
const PONG_WITHIN: Duration = Duration::from_secs(45);
/// The user's role or password changed, the user was deleted, the token was
/// revoked or the session logged out.
const CLOSE_REVOKED: u16 = 4401;
/// Command ids remembered per connection, so a resend after a reconnect race
/// is answered from memory instead of running twice.
const REMEMBERED_REPLIES: usize = 64;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ClientMsg {
    Subscribe {
        topics: Vec<String>,
    },
    Unsubscribe {
        topics: Vec<String>,
    },
    Command {
        id: String,
        name: String,
        #[serde(default)]
        args: Value,
    },
}

struct Conn {
    console: Arc<Console>,
    who: Principal,
    /// The client address, for commands that throttle failed passwords.
    from: String,
    /// Subscribed topics and the seq of the snapshot sent for each: events at
    /// or below it are already part of the snapshot.
    subs: HashMap<Topic, u64>,
    replies: VecDeque<(String, Value)>,
}

/// `revoked` was subscribed before `who`'s credentials were checked, so it
/// holds every revocation since.
pub(super) async fn run(
    console: Arc<Console>,
    who: Principal,
    mut revoked: broadcast::Receiver<Revoked>,
    from: String,
    socket: WebSocket,
) {
    let (mut tx, mut rx) = socket.split();
    let mut events = console.svc.events.subscribe();
    let mut c = Conn {
        console: console.clone(),
        who,
        from: from.clone(),
        subs: HashMap::new(),
        replies: VecDeque::new(),
    };
    let close = |code: u16, reason: &'static str| {
        Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from_static(reason),
        }))
    };
    let revoked_already = loop {
        match revoked.try_recv() {
            Ok(r) if c.revoked_by(r) => break true,
            Ok(_) => {}
            Err(TryRecvError::Lagged(_)) => break true,
            Err(_) => break false,
        }
    };
    let row = user_row(&console, &c.who).await;
    if revoked_already || row.is_none() {
        let _ = tx.send(close(CLOSE_REVOKED, "credentials revoked")).await;
        return;
    }
    tracing::info!(user = %c.who.username, client = %from, "console connected");
    let hello = json!({
        "type": "hello",
        "v": 1,
        "server": { "name": server_name(), "version": env!("CARGO_PKG_VERSION") },
        "user": { "name": c.who.username, "role": c.who.role },
        "formats": console.svc.format_names(),
        "heartbeatSec": PING_EVERY.as_secs(),
    });
    if send(&mut tx, &hello).await.is_err() {
        return;
    }

    let mut ping = tokio::time::interval(PING_EVERY);
    ping.tick().await;
    let mut last_pong = Instant::now();

    loop {
        tokio::select! {
            _ = console.close.cancelled() => {
                let _ = tx.send(close(close_code::AWAY, "server stopping")).await;
                break;
            }
            msg = rx.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    let (replies, was_command) = c.handle(&text).await;
                    // Events a command caused go out before its reply, so a
                    // client that sees the reply already has the new state.
                    let mut out = Vec::new();
                    if was_command {
                        loop {
                            match events.try_recv() {
                                Ok(ev) => out.extend(c.forward(&ev)),
                                Err(TryRecvError::Lagged(n)) => out.extend(c.lagged(n)),
                                Err(_) => break,
                            }
                        }
                    }
                    out.extend(replies);
                    for m in out {
                        if send(&mut tx, &m).await.is_err() {
                            return;
                        }
                    }
                }
                Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            ev = events.recv() => {
                let out = match ev {
                    Ok(ev) => c.forward(&ev),
                    Err(RecvError::Lagged(n)) => c.lagged(n),
                    Err(RecvError::Closed) => break,
                };
                for m in out {
                    if send(&mut tx, &m).await.is_err() {
                        return;
                    }
                }
            }
            r = revoked.recv() => {
                // Missing a revocation is worse than an extra reconnect.
                let hit = match r {
                    Ok(r) => c.revoked_by(r),
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => false,
                };
                if hit {
                    let _ = tx.send(close(CLOSE_REVOKED, "credentials revoked")).await;
                    break;
                }
            }
            _ = ping.tick() => {
                if last_pong.elapsed() > PONG_WITHIN {
                    let _ = tx.send(close(close_code::POLICY, "no pong")).await;
                    break;
                }
                if user_row(&console, &c.who).await != row {
                    let _ = tx.send(close(CLOSE_REVOKED, "credentials revoked")).await;
                    break;
                }
                if tx.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
        }
    }
    tracing::info!(user = %c.who.username, client = %from, "console disconnected");
}

/// The user's role and password hash. `goatgan reset-password` runs in
/// another process, whose revocations never reach this one, so a connection
/// compares the row with the one it started with at every ping.
async fn user_row(console: &Console, who: &Principal) -> Option<(String, String)> {
    match console.svc.db.user_by_name(&who.username).await {
        Ok(u) => u
            .filter(|u| u.id == who.user_id)
            .map(|u| (u.role, u.password_hash)),
        Err(e) => {
            tracing::warn!(err = %e, "console: reading the user");
            None
        }
    }
}

async fn send<S>(tx: &mut S, v: &Value) -> Result<(), axum::Error>
where
    S: SinkExt<Message, Error = axum::Error> + Unpin,
{
    tx.send(Message::Text(v.to_string().into())).await
}

/// Shown in the console's corner: `GOATGAN_SERVER_NAME`, else the host name.
fn server_name() -> String {
    ["GOATGAN_SERVER_NAME", "HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "goatgan".into())
}

impl Conn {
    fn revoked_by(&self, r: Revoked) -> bool {
        match r {
            Revoked::User(id) => self.who.user_id == id,
            Revoked::Token(id) => self.who.token_id == Some(id),
            Revoked::Session(id) => self.who.session_id == Some(id),
        }
    }

    /// Returns the messages to send and whether the message was a command.
    async fn handle(&mut self, text: &str) -> (Vec<Value>, bool) {
        let msg: ClientMsg = match serde_json::from_str(text) {
            Ok(m) => m,
            Err(e) => {
                // Answer a malformed command if it at least carries an id.
                let id = serde_json::from_str::<Value>(text)
                    .ok()
                    .and_then(|v| v.get("id")?.as_str().map(String::from));
                let out = id
                    .map(|id| {
                        vec![reply_err(
                            &id,
                            "bad_request",
                            &format!("malformed message: {e}"),
                        )]
                    })
                    .unwrap_or_default();
                return (out, false);
            }
        };
        match msg {
            ClientMsg::Subscribe { topics } => {
                let mut out = Vec::new();
                for name in topics {
                    let Some(topic) = Topic::parse(&name) else {
                        tracing::debug!(topic = %name, "unknown console topic");
                        continue;
                    };
                    // Seq first, then the data (see Events::seq).
                    let seq = self.console.svc.events.seq(topic);
                    match views::snapshot(&self.console, topic).await {
                        Ok(data) => {
                            self.subs.insert(topic, seq);
                            out.push(json!({ "type": "snapshot", "topic": topic, "seq": seq, "data": data }));
                        }
                        Err(e) => {
                            tracing::error!(topic = topic.as_str(), err = %e, "console snapshot");
                            out.push(json!({ "type": "resync", "topics": [topic] }));
                        }
                    }
                }
                (out, false)
            }
            ClientMsg::Unsubscribe { topics } => {
                for t in topics.iter().filter_map(|t| Topic::parse(t)) {
                    self.subs.remove(&t);
                }
                (Vec::new(), false)
            }
            ClientMsg::Command { id, name, args } => {
                if let Some((_, r)) = self.replies.iter().find(|(i, _)| *i == id) {
                    return (vec![r.clone()], true);
                }
                let run = commands::run(&self.console, &self.who, &name, args);
                let r = match crate::client_addr::scope(self.from.clone(), run).await {
                    Ok(data) => json!({ "type": "reply", "id": id, "ok": true, "data": data }),
                    Err(e) => reply_err(&id, e.code.as_str(), &e.message),
                };
                if self.replies.len() == REMEMBERED_REPLIES {
                    self.replies.pop_front();
                }
                self.replies.push_back((id, r.clone()));
                (vec![r], true)
            }
        }
    }

    fn forward(&self, ev: &Event) -> Vec<Value> {
        match self.subs.get(&ev.topic) {
            Some(&floor) if ev.seq > floor => vec![json!({
                "type": "event", "topic": ev.topic, "seq": ev.seq, "data": &*ev.data,
            })],
            _ => Vec::new(),
        }
    }

    /// This connection fell `n` events behind. Request topics may lose events
    /// (the client is told how many); every other topic must be re-fetched.
    fn lagged(&mut self, n: u64) -> Vec<Value> {
        tracing::warn!(user = %self.who.username, skipped = n, "console connection lagged");
        let mut out = Vec::new();
        if self.subs.contains_key(&Topic::Requests) {
            let seq = self.console.svc.events.seq(Topic::Requests);
            self.subs.insert(Topic::Requests, seq);
            out.push(json!({ "type": "event", "topic": "requests", "seq": seq, "data": { "dropped": n } }));
        }
        let resync: Vec<Topic> = self.subs.keys().copied().filter(|t| !t.lossy()).collect();
        if !resync.is_empty() {
            out.push(json!({ "type": "resync", "topics": resync }));
        }
        out
    }
}

fn reply_err(id: &str, code: &str, message: &str) -> Value {
    json!({ "type": "reply", "id": id, "ok": false, "error": { "code": code, "message": message } })
}
