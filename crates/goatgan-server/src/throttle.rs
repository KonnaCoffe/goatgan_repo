//! Failed password logins are slowed down per client and user name.
//! The console login and Basic
//! authentication on every other route share one [`Limiter`], so a client
//! cannot dodge the delay by switching between them.
//!
//! Checks still running count as failures that may yet happen: a check that
//! could pass the limit if the ones before it fail waits for them, so guesses
//! sent at once see each other while correct passwords sent at once only
//! queue. A client is its address, or its /64 for IPv6. A user name is
//! counted the way the databases compare it: trailing spaces do not make
//! another name.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::client_addr::network;

/// Failures per (client, user) before any delay.
const FREE_ATTEMPTS: u32 = 5;
const MAX_DELAY: Duration = Duration::from_secs(5 * 60);
/// A quiet client starts over.
const FORGET_AFTER: Duration = Duration::from_secs(15 * 60);
const IP_WINDOW: Duration = Duration::from_secs(60);
/// Failures per client address per window, across all user names.
const IP_MAX_FAILURES: u32 = 40;
const MAX_TRACKED: usize = 20_000;
/// No user name is longer, so longer ones are counted by this prefix.
const MAX_NAME: usize = 64;

#[derive(Clone, Copy)]
struct Attempts {
    fails: u32,
    /// Last failure; for per-client entries, the start of the window.
    last: Instant,
    blocked_until: Option<Instant>,
    /// Checks let through and not finished.
    pending: u32,
}

impl Attempts {
    fn new(now: Instant) -> Self {
        Self {
            fails: 0,
            last: now,
            blocked_until: None,
            pending: 0,
        }
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        self.blocked_until.filter(|&b| b > now).map(|b| b - now)
    }

    /// Whether one more check may start: none is running, or all running
    /// ones and this one failing would stay within `max` failures.
    fn room(&self, now: Instant, forget: Duration, max: u32) -> bool {
        let fails = if now.duration_since(self.last) > forget {
            0
        } else {
            self.fails
        };
        self.pending == 0 || fails + self.pending <= max
    }

    fn idle(&self) -> bool {
        self.pending == 0 && self.fails == 0 && self.blocked_until.is_none()
    }
}

/// Slows down clients that keep presenting wrong passwords. After five
/// failures for one user name the client waits 1 s, then 2 s, 4 s … up to five
/// minutes; more than 40 failures a minute from one address block it for the
/// rest of that minute. Refused attempts cost no Argon2 run.
#[derive(Default)]
pub struct Limiter {
    inner: Mutex<LimiterState>,
    /// Woken whenever a check finishes.
    done: Notify,
}

/// (client network, user name) as counted.
type Key = (String, String);

#[derive(Default)]
struct LimiterState {
    per_user: HashMap<Key, Attempts>,
    per_ip: HashMap<String, Attempts>,
}

/// A password check that was let through. Unless it [`succeeded`](Self::succeeded),
/// it counts as a failure when dropped.
#[must_use = "an attempt counts as a failure unless it succeeded"]
pub struct Attempt<'a> {
    limiter: &'a Limiter,
    key: Key,
    at: Instant,
    ok: bool,
}

impl Attempt<'_> {
    pub fn succeeded(mut self) {
        self.ok = true;
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.limiter
            .inner
            .lock()
            .unwrap()
            .end(self.at, &self.key, self.ok);
        self.limiter.done.notify_waiters();
    }
}

enum Turn<'a> {
    Go(Attempt<'a>),
    Wait(Duration),
    Queue,
}

impl Limiter {
    /// Lets one password check through, or says how long the client waits.
    /// A check that could take the client over the limit waits for the
    /// checks already running.
    pub async fn begin(&self, client: &str, user: &str) -> Result<Attempt<'_>, Duration> {
        let key = key(client, user);
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.turn(Instant::now(), &key) {
                Turn::Go(a) => return Ok(a),
                Turn::Wait(d) => return Err(d),
                Turn::Queue => notified.await,
            }
        }
    }

    fn turn(&self, now: Instant, key: &Key) -> Turn<'_> {
        let mut s = self.inner.lock().unwrap();
        if let Some(wait) = s.wait(now, key) {
            return Turn::Wait(wait);
        }
        let user_room = s
            .per_user
            .get(key)
            .is_none_or(|a| a.room(now, FORGET_AFTER, FREE_ATTEMPTS));
        let ip_room = s
            .per_ip
            .get(&key.0)
            .is_none_or(|a| a.room(now, IP_WINDOW, IP_MAX_FAILURES));
        if !(user_room && ip_room) {
            return Turn::Queue;
        }
        s.per_user
            .entry(key.clone())
            .or_insert_with(|| Attempts::new(now))
            .pending += 1;
        s.per_ip
            .entry(key.0.clone())
            .or_insert_with(|| Attempts::new(now))
            .pending += 1;
        Turn::Go(Attempt {
            limiter: self,
            key: key.clone(),
            at: now,
            ok: false,
        })
    }

    /// Drops the client's failures for `user`, as a successful login does.
    pub fn forget(&self, client: &str, user: &str) {
        let key = key(client, user);
        let mut s = self.inner.lock().unwrap();
        if let Some(u) = s.per_user.get_mut(&key) {
            u.fails = 0;
            u.blocked_until = None;
            if u.idle() {
                s.per_user.remove(&key);
            }
        }
    }
}

fn key(client: &str, user: &str) -> Key {
    let user = user.trim_end();
    let mut end = user.len().min(MAX_NAME);
    while !user.is_char_boundary(end) {
        end -= 1;
    }
    (network(client), user[..end].to_string())
}

impl LimiterState {
    fn wait(&self, now: Instant, key: &Key) -> Option<Duration> {
        let u = self.per_user.get(key).and_then(|a| a.wait(now));
        let ip = self.per_ip.get(&key.0).and_then(|a| a.wait(now));
        u.max(ip)
    }

    fn end(&mut self, now: Instant, key: &Key, ok: bool) {
        if let Some(u) = self.per_user.get_mut(key) {
            u.pending = u.pending.saturating_sub(1);
        }
        if let Some(ip) = self.per_ip.get_mut(&key.0) {
            ip.pending = ip.pending.saturating_sub(1);
        }
        if ok {
            if let Some(u) = self.per_user.get_mut(key) {
                u.fails = 0;
                u.blocked_until = None;
            }
        } else {
            self.fail(now, key);
        }
        if self.per_user.get(key).is_some_and(Attempts::idle) {
            self.per_user.remove(key);
        }
        if self.per_ip.get(&key.0).is_some_and(Attempts::idle) {
            self.per_ip.remove(&key.0);
        }
    }

    fn fail(&mut self, now: Instant, key: &Key) {
        if self.per_user.len() > MAX_TRACKED || self.per_ip.len() > MAX_TRACKED {
            self.prune(now);
        }
        let u = self
            .per_user
            .entry(key.clone())
            .or_insert_with(|| Attempts::new(now));
        if now.duration_since(u.last) > FORGET_AFTER {
            *u = Attempts {
                pending: u.pending,
                ..Attempts::new(now)
            };
        }
        u.fails += 1;
        u.last = now;
        if u.fails > FREE_ATTEMPTS {
            let d = Duration::from_secs(1u64 << (u.fails - FREE_ATTEMPTS - 1).min(20));
            u.blocked_until = Some(now + d.min(MAX_DELAY));
        }

        let ip = self
            .per_ip
            .entry(key.0.clone())
            .or_insert_with(|| Attempts::new(now));
        if ip.fails > 0 && now.duration_since(ip.last) > IP_WINDOW {
            *ip = Attempts {
                pending: ip.pending,
                ..Attempts::new(now)
            };
        }
        if ip.fails == 0 {
            ip.last = now; // start of the window
        }
        ip.fails += 1;
        if ip.fails > IP_MAX_FAILURES && ip.wait(now).is_none() {
            ip.blocked_until = Some(ip.last + IP_WINDOW);
        }
    }

    fn prune(&mut self, now: Instant) {
        self.per_user.retain(|_, a| {
            a.pending > 0 || now.duration_since(a.last) <= FORGET_AFTER || a.wait(now).is_some()
        });
        self.per_ip.retain(|_, a| {
            a.pending > 0 || now.duration_since(a.last) <= IP_WINDOW || a.wait(now).is_some()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go<'a>(l: &'a Limiter, now: Instant, client: &str, user: &str) -> Attempt<'a> {
        match l.turn(now, &key(client, user)) {
            Turn::Go(a) => a,
            Turn::Wait(d) => panic!("waits {d:?}"),
            Turn::Queue => panic!("queued"),
        }
    }

    fn fail(l: &Limiter, now: Instant, client: &str, user: &str) {
        drop(go(l, now, client, user));
    }

    fn wait(l: &Limiter, now: Instant, client: &str, user: &str) -> Option<Duration> {
        l.inner.lock().unwrap().wait(now, &key(client, user))
    }

    #[test]
    fn delays_grow_after_free_attempts() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for _ in 0..FREE_ATTEMPTS {
            fail(&l, t0, "10.0.0.1", "admin");
        }
        assert_eq!(wait(&l, t0, "10.0.0.1", "admin"), None);
        fail(&l, t0, "10.0.0.1", "admin");
        assert!(matches!(
            l.turn(t0, &key("10.0.0.1", "admin")),
            Turn::Wait(d) if d == Duration::from_secs(1)
        ));
        let t1 = t0 + Duration::from_secs(1);
        fail(&l, t1, "10.0.0.1", "admin");
        assert_eq!(
            wait(&l, t1, "10.0.0.1", "admin"),
            Some(Duration::from_secs(2))
        );
        // Other users and other clients are not affected.
        assert_eq!(wait(&l, t1, "10.0.0.1", "ci"), None);
        assert_eq!(wait(&l, t1, "10.0.0.2", "admin"), None);
        // The delay runs out, and a success forgets the failures.
        let t3 = t1 + Duration::from_secs(2);
        go(&l, t3, "10.0.0.1", "admin").succeeded();
        fail(&l, t3, "10.0.0.1", "admin");
        assert_eq!(wait(&l, t3, "10.0.0.1", "admin"), None);
    }

    #[test]
    fn delay_is_capped_and_forgotten() {
        let l = Limiter::default();
        let t0 = Instant::now();
        let k = key("c", "u");
        for _ in 0..40 {
            l.inner.lock().unwrap().fail(t0, &k);
        }
        assert_eq!(wait(&l, t0, "c", "u"), Some(MAX_DELAY));
        let later = t0 + FORGET_AFTER + Duration::from_secs(1);
        fail(&l, later, "c", "u");
        assert_eq!(wait(&l, later, "c", "u"), None);
    }

    #[test]
    fn many_users_from_one_address() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..=IP_MAX_FAILURES {
            fail(&l, t0, "c", &format!("user{i}"));
        }
        assert_eq!(wait(&l, t0, "c", "fresh"), Some(IP_WINDOW));
        assert_eq!(wait(&l, t0, "other", "fresh"), None);
        assert_eq!(wait(&l, t0 + IP_WINDOW, "c", "fresh"), None);
    }

    #[test]
    fn attempts_in_flight_count() {
        let l = Limiter::default();
        let t0 = Instant::now();
        let held: Vec<_> = (0..=FREE_ATTEMPTS)
            .map(|_| go(&l, t0, "c", "admin"))
            .collect();
        assert!(matches!(l.turn(t0, &key("c", "admin")), Turn::Queue));
        drop(held);
        assert!(matches!(
            l.turn(t0, &key("c", "admin")),
            Turn::Wait(d) if d == Duration::from_secs(1)
        ));
    }

    #[test]
    fn a_success_is_not_a_failure() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..IP_MAX_FAILURES {
            fail(&l, t0, "c", &format!("user{i}"));
        }
        for _ in 0..10 {
            go(&l, t0, "c", "ci").succeeded();
        }
        assert_eq!(wait(&l, t0, "c", "ci"), None);
    }

    #[test]
    fn an_ipv6_network_is_one_client() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..=IP_MAX_FAILURES {
            fail(&l, t0, &format!("2001:db8:1:2::{i:x}"), &format!("user{i}"));
        }
        assert_eq!(
            wait(&l, t0, "2001:db8:1:2:ffff::1", "other"),
            Some(IP_WINDOW)
        );
        assert_eq!(wait(&l, t0, "2001:db8:1:3::1", "other"), None);
    }

    #[test]
    fn names_count_as_the_database_compares_them() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..=FREE_ATTEMPTS {
            fail(&l, t0, "c", &format!("admin{}", " ".repeat(i as usize)));
        }
        assert_eq!(wait(&l, t0, "c", "admin"), Some(Duration::from_secs(1)));

        let long = "x".repeat(MAX_NAME);
        for i in 0..=FREE_ATTEMPTS {
            fail(&l, t0, "d", &format!("{long}{i}"));
        }
        assert_eq!(wait(&l, t0, "d", &long), Some(Duration::from_secs(1)));
        assert!(l
            .inner
            .lock()
            .unwrap()
            .per_user
            .keys()
            .all(|(_, u)| u.len() <= MAX_NAME));
        assert_eq!(key("c", &"가".repeat(30)).1.len(), 63);
    }
}
