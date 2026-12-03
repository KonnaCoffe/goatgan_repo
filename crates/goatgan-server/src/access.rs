//! Download times, collected in memory and written in batches.
//!
//! Every served file would otherwise cost a database write. Instead each read
//! notes `(asset id, now)` here and the maintenance loop writes them all in one
//! transaction every `maintenance.accessFlush` (30 s), and once more on
//! shutdown. A crash loses at most that
//! window, which only makes files look a little older to cleanup policies.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::db::now_unix;

#[derive(Default)]
pub struct AccessLog {
    pending: Mutex<HashMap<i64, i64>>,
}

impl AccessLog {
    pub fn touch(&self, asset_id: i64) {
        self.pending.lock().unwrap().insert(asset_id, now_unix());
    }

    /// Whether the asset was served since the last flush.
    pub fn pending(&self, asset_id: i64) -> bool {
        self.pending.lock().unwrap().contains_key(&asset_id)
    }

    /// Hands over everything collected so far.
    pub fn take(&self) -> HashMap<i64, i64> {
        std::mem::take(&mut *self.pending.lock().unwrap())
    }

    /// Puts back times a failed flush could not write (newer ones win).
    pub fn restore(&self, times: HashMap<i64, i64>) {
        let mut p = self.pending.lock().unwrap();
        for (id, at) in times {
            let e = p.entry(id).or_insert(at);
            *e = (*e).max(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_and_hands_over() {
        let a = AccessLog::default();
        a.touch(1);
        a.touch(1);
        a.touch(2);
        assert!(a.pending(1) && !a.pending(3));
        let t = a.take();
        assert_eq!(t.len(), 2);
        assert!(!a.pending(1));
        a.restore(t);
        assert!(a.pending(2));
    }
}
