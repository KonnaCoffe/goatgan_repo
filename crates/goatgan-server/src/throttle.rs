//! Failed password logins are slowed down per client and user name.
//! The console login and Basic
//! authentication on every other route share one [`Limiter`], so a client
//! cannot dodge the delay by switching between them.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Failures per (client, user) before any delay.
const FREE_ATTEMPTS: u32 = 5;
const MAX_DELAY: Duration = Duration::from_secs(5 * 60);
/// A quiet client starts over.
const FORGET_AFTER: Duration = Duration::from_secs(15 * 60);
const IP_WINDOW: Duration = Duration::from_secs(60);
/// Failures per client address per window, across all user names.
const IP_MAX_FAILURES: u32 = 40;
const MAX_TRACKED: usize = 20_000;

#[derive(Clone, Copy)]
struct Attempts {
    fails: u32,
    /// Last failure; for per-client entries, the start of the window.
    last: Instant,
    blocked_until: Option<Instant>,
}

impl Attempts {
    fn new(now: Instant) -> Self {
        Self {
            fails: 0,
            last: now,
            blocked_until: None,
        }
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        self.blocked_until.filter(|&b| b > now).map(|b| b - now)
    }
}

/// Slows down clients that keep presenting wrong passwords. After five
/// failures for one user name the client waits 1 s, then 2 s, 4 s … up to five
/// minutes; more than 40 failures a minute from one address block it for the
/// rest of that minute. Refused attempts cost no Argon2 run.
#[derive(Default)]
pub struct Limiter {
    inner: Mutex<LimiterState>,
}

#[derive(Default)]
struct LimiterState {
    per_user: HashMap<(String, String), Attempts>,
    per_ip: HashMap<String, Attempts>,
}

impl Limiter {
    pub fn check(&self, client: &str, user: &str) -> Option<Duration> {
        self.check_at(Instant::now(), client, user)
    }

    pub fn failure(&self, client: &str, user: &str) {
        self.failure_at(Instant::now(), client, user)
    }

    pub fn success(&self, client: &str, user: &str) {
        self.inner
            .lock()
            .unwrap()
            .per_user
            .remove(&(client.to_string(), user.to_string()));
    }

    fn check_at(&self, now: Instant, client: &str, user: &str) -> Option<Duration> {
        let s = self.inner.lock().unwrap();
        let u = s
            .per_user
            .get(&(client.to_string(), user.to_string()))
            .and_then(|a| a.wait(now));
        let ip = s.per_ip.get(client).and_then(|a| a.wait(now));
        u.max(ip)
    }

    fn failure_at(&self, now: Instant, client: &str, user: &str) {
        let mut s = self.inner.lock().unwrap();
        if s.per_user.len() > MAX_TRACKED || s.per_ip.len() > MAX_TRACKED {
            s.prune(now);
        }
        let u = s
            .per_user
            .entry((client.to_string(), user.to_string()))
            .or_insert_with(|| Attempts::new(now));
        if now.duration_since(u.last) > FORGET_AFTER {
            *u = Attempts::new(now);
        }
        u.fails += 1;
        u.last = now;
        if u.fails > FREE_ATTEMPTS {
            let d = Duration::from_secs(1u64 << (u.fails - FREE_ATTEMPTS - 1).min(20));
            u.blocked_until = Some(now + d.min(MAX_DELAY));
        }

        let ip = s
            .per_ip
            .entry(client.to_string())
            .or_insert_with(|| Attempts::new(now));
        if ip.fails > 0 && now.duration_since(ip.last) > IP_WINDOW {
            *ip = Attempts::new(now);
        }
        if ip.fails == 0 {
            ip.last = now; // start of the window
        }
        ip.fails += 1;
        if ip.fails > IP_MAX_FAILURES && ip.wait(now).is_none() {
            ip.blocked_until = Some(ip.last + IP_WINDOW);
        }
    }
}

impl LimiterState {
    fn prune(&mut self, now: Instant) {
        self.per_user
            .retain(|_, a| now.duration_since(a.last) <= FORGET_AFTER || a.wait(now).is_some());
        self.per_ip
            .retain(|_, a| now.duration_since(a.last) <= IP_WINDOW || a.wait(now).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_after_free_attempts() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for _ in 0..FREE_ATTEMPTS {
            l.failure_at(t0, "10.0.0.1", "admin");
        }
        assert_eq!(l.check_at(t0, "10.0.0.1", "admin"), None);
        l.failure_at(t0, "10.0.0.1", "admin");
        assert_eq!(
            l.check_at(t0, "10.0.0.1", "admin"),
            Some(Duration::from_secs(1))
        );
        l.failure_at(t0, "10.0.0.1", "admin");
        assert_eq!(
            l.check_at(t0, "10.0.0.1", "admin"),
            Some(Duration::from_secs(2))
        );
        // Other users and other clients are not affected.
        assert_eq!(l.check_at(t0, "10.0.0.1", "ci"), None);
        assert_eq!(l.check_at(t0, "10.0.0.2", "admin"), None);
        // The delay runs out, and a success forgets the failures.
        assert_eq!(
            l.check_at(t0 + Duration::from_secs(3), "10.0.0.1", "admin"),
            None
        );
        l.success("10.0.0.1", "admin");
        l.failure_at(t0, "10.0.0.1", "admin");
        assert_eq!(l.check_at(t0, "10.0.0.1", "admin"), None);
    }

    #[test]
    fn delay_is_capped_and_forgotten() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for _ in 0..40 {
            l.failure_at(t0, "c", "u");
        }
        assert_eq!(l.check_at(t0, "c", "u"), Some(MAX_DELAY));
        let later = t0 + FORGET_AFTER + Duration::from_secs(1);
        l.failure_at(later, "c", "u");
        assert_eq!(l.check_at(later, "c", "u"), None);
    }

    #[test]
    fn many_users_from_one_address() {
        let l = Limiter::default();
        let t0 = Instant::now();
        for i in 0..=IP_MAX_FAILURES {
            l.failure_at(t0, "c", &format!("user{i}"));
        }
        assert_eq!(l.check_at(t0, "c", "fresh"), Some(IP_WINDOW));
        assert_eq!(l.check_at(t0, "other", "fresh"), None);
        assert_eq!(l.check_at(t0 + IP_WINDOW, "c", "fresh"), None);
    }
}
