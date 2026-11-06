//! Queues: where a finished torrent's files go, and whether it keeps seeding.
//!
//! Torrents download into the incomplete folder. Once a torrent is finished,
//! its selected files are placed in its queue's folder (e.g. a Jellyfin
//! library): hard-linked on the same filesystem (instant, no extra space),
//! copied across filesystems. Then either it seeds from the incomplete folder
//! until its seed policy is reached, or it leaves the client at once. When it
//! leaves, its incomplete copy is deleted; the queue's folder keeps the files.
//!
//! Seeding from the incomplete folder, rather than from the queue's folder,
//! keeps the library clean: with only some files selected, librqbit also
//! writes the edges of the files next to them (shared pieces), and would
//! create the unselected files as empty ones.
//!
//! Queues come from a JSON file that the operator writes; agents can only pick
//! one by name, never give a path of their own.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::seed::Policy;

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Queue {
    /// Where finished downloads go: an absolute path.
    pub path: PathBuf,
    /// What belongs in this queue, for agents choosing one.
    #[serde(default)]
    pub description: String,
    /// true: keep seeding from `path` until the seed policy is reached.
    /// false: remove the torrent as soon as its files are moved.
    #[serde(default = "yes")]
    pub seed: bool,
    /// Seed limits for this queue; unset fields use the default policy.
    #[serde(default)]
    pub seed_policy: Policy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Queues {
    /// The queue `add` uses when the agent names none.
    pub default: String,
    pub queues: BTreeMap<String, Queue>,
}

impl Queues {
    /// Without a queues file: one queue that collects everything in the download folder.
    pub fn builtin(download_dir: &Path) -> Queues {
        let q = Queue {
            path: download_dir.to_path_buf(),
            description: "Everything".into(),
            seed: true,
            seed_policy: Policy::default(),
        };
        Queues { default: "downloads".into(), queues: BTreeMap::from([("downloads".into(), q)]) }
    }

    pub fn parse(json: &[u8]) -> anyhow::Result<Queues> {
        let q: Queues = serde_json::from_slice(json)?;
        if q.queues.is_empty() {
            bail!("no queues");
        }
        for (name, queue) in &q.queues {
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                bail!("queue name {name:?}: use letters, digits, - and _");
            }
            if !queue.path.is_absolute() {
                bail!("queue {name}: path {} must be absolute", queue.path.display());
            }
        }
        if !q.queues.contains_key(&q.default) {
            bail!("default queue {:?} is not one of the queues", q.default);
        }
        Ok(q)
    }

    pub fn load(path: &Path) -> anyhow::Result<Queues> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Queues::parse(&bytes).with_context(|| format!("in {}", path.display()))
    }

    pub fn get(&self, name: &str) -> Result<&Queue, String> {
        self.queues.get(name).ok_or_else(|| {
            let names: Vec<_> = self.queues.keys().map(String::as_str).collect();
            format!("no queue {name:?}; the queues are: {}", names.join(", "))
        })
    }
}

/// Places one file: a hard link when it can, a copy across filesystems.
/// Never overwrites: an existing destination is an error.
fn place_one(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.symlink_metadata().is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{} already exists", dst.display())));
    }
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::hard_link(src, dst) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            // A half-copied file must never look like the finished one.
            let part = dst.with_file_name(format!(
                ".{}.part",
                dst.file_name().unwrap_or_default().to_string_lossy()
            ));
            std::fs::copy(src, &part).and_then(|_| std::fs::rename(&part, dst)).inspect_err(|_| {
                let _ = std::fs::remove_file(&part);
            })?;
            Ok(())
        }
        r => r,
    }
}

/// Places the files `rel` (relative paths) from under `from` at the same place
/// under `to`. The originals stay. On a failure the files already placed are
/// removed again, so nothing half-done shows up in the queue's folder.
pub fn place_files(from: &Path, to: &Path, rel: &[PathBuf]) -> io::Result<()> {
    for (i, r) in rel.iter().enumerate() {
        if let Err(e) = place_one(&from.join(r), &to.join(r)) {
            for done in &rel[..i] {
                let _ = std::fs::remove_file(to.join(done));
            }
            return Err(io::Error::new(e.kind(), format!("{}: {e}", r.display())));
        }
    }
    Ok(())
}

/// Clears what a torrent that left the client leaves behind in the incomplete
/// folder: the given files, and its own sub-folder. Never touches `root` itself.
pub fn clean_up(from: &Path, root: &Path, skipped: &[PathBuf]) {
    for r in skipped {
        let _ = std::fs::remove_file(from.join(r));
    }
    if from != root && from.starts_with(root) {
        let _ = std::fs::remove_dir_all(from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("queue-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn parses_and_checks() {
        let ok = br#"{"default":"files","queues":{
            "files":{"path":"/srv/files/downloads","seed":false},
            "movies":{"path":"/srv/media/video/movie","description":"Films","seed_policy":{"ratio":2.0}}}}"#;
        let q = Queues::parse(ok).unwrap();
        assert!(!q.queues["files"].seed);
        assert!(q.queues["movies"].seed);
        assert_eq!(q.queues["movies"].seed_policy.ratio, Some(2.0));
        assert!(q.get("nope").unwrap_err().contains("files, movies"));

        for bad in [
            &br#"{"default":"x","queues":{"files":{"path":"/a"}}}"#[..],
            br#"{"default":"a","queues":{"a":{"path":"rel/path"}}}"#,
            br#"{"default":"a b","queues":{"a b":{"path":"/a"}}}"#,
            br#"{"default":"a","queues":{"a":{"path":"/a","sede":true}}}"#,
            br#"{"default":"a","queues":{}}"#,
        ] {
            assert!(Queues::parse(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn places_and_cleans_up() {
        let root = tmp("move");
        let from = root.join("incomplete/Show");
        let to = root.join("library/Show");
        std::fs::create_dir_all(from.join("s01")).unwrap();
        std::fs::write(from.join("s01/e1.mkv"), "1").unwrap();
        std::fs::write(from.join("s01/e2.mkv"), "2").unwrap();
        std::fs::write(from.join("sample.mkv"), "x").unwrap();

        place_files(&from, &to, &["s01/e1.mkv".into(), "s01/e2.mkv".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("s01/e2.mkv")).unwrap(), "2");
        assert!(!to.join("sample.mkv").exists());
        // Hard links: the torrent keeps seeding the same bytes.
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(to.join("s01/e1.mkv")).unwrap().ino(), std::fs::metadata(from.join("s01/e1.mkv")).unwrap().ino());
        clean_up(&from, &root.join("incomplete"), &[]);
        assert_eq!(std::fs::read_to_string(to.join("s01/e1.mkv")).unwrap(), "1");
        assert!(!from.exists());
        assert!(root.join("incomplete").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_placement_leaves_nothing_behind() {
        let root = tmp("rollback");
        let (from, to) = (root.join("in"), root.join("out"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("a"), "a").unwrap();
        std::fs::write(from.join("b"), "b").unwrap();
        std::fs::write(to.join("b"), "already there").unwrap();

        let err = place_files(&from, &to, &["a".into(), "b".into()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(from.join("a")).unwrap(), "a");
        assert!(!to.join("a").exists());
        assert_eq!(std::fs::read_to_string(to.join("b")).unwrap(), "already there");
        std::fs::remove_dir_all(root).unwrap();
    }
}
