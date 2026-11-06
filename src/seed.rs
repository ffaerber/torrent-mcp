//! Per-torrent state that librqbit doesn't keep: queue, seed policy, when it
//! finished, where its files went. Plus the history of torrents that left the
//! client. It lives in a JSON file, so it survives restarts.
//!
//! Seed policy: a limit is a share ratio (uploaded / size) and/or a seeding
//! time; whichever is reached first stops the torrent. `None` means no limit of
//! that kind. Per-torrent policies override the queue's, and the queue's
//! override the default, field by field.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Policy {
    /// Stop after uploading this many times the torrent's size (e.g. 2.0).
    pub ratio: Option<f64>,
    /// Stop after seeding this many hours.
    pub hours: Option<f64>,
}

impl Policy {
    /// `self` with every unset field taken from `fallback`.
    pub fn or(self, fallback: Policy) -> Policy {
        Policy {
            ratio: self.ratio.or(fallback.ratio),
            hours: self.hours.or(fallback.hours),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default)]
    pub policy: Policy,
    /// Unix seconds when the torrent was first seen finished.
    pub finished_at: Option<u64>,
    /// Paused by the policy; cleared when an agent resumes it.
    #[serde(default)]
    pub done: bool,
    /// The queue it belongs to. Torrents from before queues existed have none:
    /// they stay where they downloaded and pause at their seed limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<String>,
    /// Sub-folder inside the queue's folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Where its files were moved once it finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<PathBuf>,
    /// Why moving failed; it is retried after `resume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_error: Option<String>,
}

/// A torrent that left the client, its files in place.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Completed {
    pub name: String,
    pub info_hash: String,
    pub queue: String,
    pub path: PathBuf,
    /// Unix seconds.
    pub at: u64,
    pub reason: String,
}

/// How many completed torrents the history keeps.
pub const HISTORY: usize = 100;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    pub default: Policy,
    #[serde(default)]
    pub torrents: HashMap<String, Entry>,
    /// Newest last.
    #[serde(default)]
    pub completed: VecDeque<Completed>,
    /// Torrents whose files reached each queue, ever (a Prometheus counter).
    #[serde(default)]
    pub moved_total: BTreeMap<String, u64>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

/// Why a torrent should stop seeding, or None to keep going.
pub fn reached(policy: Policy, uploaded: u64, total: u64, seeded_secs: u64) -> Option<String> {
    if let Some(r) = policy.ratio {
        if total > 0 && uploaded as f64 / total as f64 >= r {
            return Some(format!("share ratio {r} reached"));
        }
    }
    if let Some(h) = policy.hours {
        if seeded_secs as f64 >= h * 3600.0 {
            return Some(format!("seeded {h} hours"));
        }
    }
    None
}

impl Store {
    /// Reads the saved policies; `default` applies only when nothing was saved
    /// yet, since an agent may have changed the default since.
    pub fn load(path: PathBuf, default: Policy) -> Store {
        let mut s: Store = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Store { default, ..Default::default() });
        s.path = Some(path);
        s
    }

    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("tmp");
        let ok = serde_json::to_vec_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|b| std::fs::write(&tmp, b))
            .and_then(|_| std::fs::rename(&tmp, path));
        if let Err(e) = ok {
            tracing::warn!("saving seed policies to {}: {e}", path.display());
        }
    }

    /// The torrent's own limits, then `queue`'s, then the default.
    pub fn effective(&self, hash: &str, queue: Policy) -> Policy {
        self.torrents.get(hash).map(|e| e.policy).unwrap_or_default().or(queue).or(self.default)
    }

    pub fn complete(&mut self, c: Completed) {
        self.torrents.remove(&c.info_hash);
        self.completed.push_back(c);
        while self.completed.len() > HISTORY {
            self.completed.pop_front();
        }
    }

    pub fn entry(&mut self, hash: &str) -> &mut Entry {
        self.torrents.entry(hash.to_string()).or_default()
    }

    /// Called every check for every torrent. Returns the reason to pause it now.
    pub fn check(&mut self, hash: &str, policy: Policy, finished: bool, live: bool, uploaded: u64, total: u64, now: u64) -> Option<String> {
        if !finished {
            return None;
        }
        let e = self.entry(hash);
        let since = *e.finished_at.get_or_insert(now);
        if e.done || !live {
            return None;
        }
        let why = reached(policy, uploaded, total, now.saturating_sub(since))?;
        e.done = true;
        Some(why)
    }

    pub fn forget(&mut self, hash: &str) {
        self.torrents.remove(hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn store(ratio: Option<f64>, hours: Option<f64>) -> Store {
        Store { default: Policy { ratio, hours }, ..Default::default() }
    }

    #[test]
    fn unfinished_torrents_keep_going() {
        let mut s = store(Some(1.0), Some(1.0));
        assert_eq!(s.check("a", s.effective("a", Policy::default()), false, true, 10 * GB, GB, 1_000_000), None);
        assert!(s.torrents.is_empty());
    }

    #[test]
    fn ratio_stops_it() {
        let mut s = store(Some(2.0), None);
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, GB, GB, 0), None);
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, 2 * GB, GB, 10).as_deref(), Some("share ratio 2 reached"));
        // Only once: it is paused now.
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, 3 * GB, GB, 20), None);
    }

    #[test]
    fn time_counts_from_finishing() {
        let mut s = store(None, Some(1.0));
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, 0, GB, 1000), None);
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, 0, GB, 1000 + 3599), None);
        assert!(s.check("a", s.effective("a", Policy::default()), true, true, 0, GB, 1000 + 3600).is_some());
    }

    #[test]
    fn no_limits_seed_forever() {
        let mut s = store(None, None);
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, 100 * GB, GB, u64::MAX / 2), None);
    }

    #[test]
    fn per_torrent_overrides_field_by_field() {
        let mut s = store(Some(1.0), Some(24.0));
        s.entry("a").policy = Policy { ratio: Some(5.0), hours: None };
        assert_eq!(s.effective("a", Policy::default()), Policy { ratio: Some(5.0), hours: Some(24.0) });
        let queue = Policy { ratio: Some(3.0), hours: Some(2.0) };
        assert_eq!(s.effective("a", queue), Policy { ratio: Some(5.0), hours: Some(2.0) });
        assert_eq!(s.effective("b", queue), queue);
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, true, 2 * GB, GB, 0), None);
    }

    #[test]
    fn paused_torrents_are_not_stopped_again_but_clock_runs() {
        let mut s = store(None, Some(1.0));
        assert_eq!(s.check("a", s.effective("a", Policy::default()), true, false, 0, GB, 0), None);
        assert_eq!(s.torrents["a"].finished_at, Some(0));
        assert!(s.check("a", s.effective("a", Policy::default()), true, true, 0, GB, 3600).is_some());
    }

    #[test]
    fn history_is_bounded_and_forgets_the_entry() {
        let mut s = store(None, None);
        for i in 0..HISTORY + 5 {
            s.entry(&i.to_string()).queue = Some("q".into());
            s.complete(Completed {
                name: format!("t{i}"), info_hash: i.to_string(), queue: "q".into(),
                path: "/x".into(), at: i as u64, reason: "done".into(),
            });
        }
        assert_eq!(s.completed.len(), HISTORY);
        assert_eq!(s.completed.front().unwrap().name, "t5");
        assert!(s.torrents.is_empty());
    }

    #[test]
    fn survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("seed-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("seed.json");
        let mut s = Store::load(path.clone(), Policy { ratio: Some(1.0), hours: None });
        s.entry("a").policy.hours = Some(3.0);
        s.check("a", s.effective("a", Policy::default()), true, false, 0, GB, 42);
        s.save();
        let s = Store::load(path, Policy::default());
        assert_eq!(s.torrents["a"].finished_at, Some(42));
        assert_eq!(s.effective("a", Policy::default()), Policy { ratio: Some(1.0), hours: Some(3.0) });
        std::fs::remove_dir_all(dir).unwrap();
    }
}
