//! Group members.

use std::sync::Arc;

use super::{Repo, Service};

impl Service {
    /// The members a group reads from, in order: those that exist and are
    /// enabled. Every path that reads through a group goes through here.
    pub fn active_members(&self, group: &Repo) -> Vec<Arc<Repo>> {
        group
            .settings
            .group
            .iter()
            .flat_map(|g| &g.members)
            .filter_map(|m| self.repo(m))
            .filter(|m| m.active)
            .collect()
    }
}
