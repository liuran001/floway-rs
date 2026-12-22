//! Readings of an account that requests have made on the side.

use std::collections::HashSet;

use floway_upstream_shared::record::UpstreamSnapshot;
use parking_lot::Mutex;

type Key = (String, i64, &'static str);

/// The readings under way, by upstream, its version and what is read. TS lets
/// requests that end meanwhile ask once more.
#[derive(Default)]
pub struct RunningProbes(Mutex<HashSet<Key>>);

impl RunningProbes {
    /// `None` if `what` is being read already.
    pub fn start(&self, upstream: &UpstreamSnapshot, what: &'static str) -> Option<RunningProbe<'_>> {
        let key = (upstream.id.clone(), upstream.version, what);
        let is_new = self.0.lock().insert(key.clone());
        is_new.then_some(RunningProbe { probes: self, key })
    }
}

/// Over when it is dropped.
pub struct RunningProbe<'p> {
    probes: &'p RunningProbes,
    key: Key,
}

impl Drop for RunningProbe<'_> {
    fn drop(&mut self) {
        self.probes.0.lock().remove(&self.key);
    }
}
