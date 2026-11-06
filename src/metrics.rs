//! Prometheus text for the torrents, one series per torrent labelled by
//! info_hash, name and queue. librqbit's session-wide counters are appended by
//! main.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde::Serialize;

/// What we know about one torrent at one moment; also what `list` returns.
#[derive(Clone, Debug, Default, Serialize, schemars::JsonSchema)]
pub struct Row {
    pub id: usize,
    pub info_hash: String,
    pub name: String,
    /// The queue its files go to once finished (see `queues`).
    pub queue: Option<String>,
    /// initializing, live, paused or error.
    pub state: String,
    pub finished: bool,
    /// Bytes of the selected files, rounded to whole pieces.
    pub total_bytes: u64,
    pub progress_bytes: u64,
    pub uploaded_bytes: u64,
    pub download_bytes_per_sec: u64,
    pub upload_bytes_per_sec: u64,
    pub peers_live: u32,
    pub peers_seen: u32,
    /// Seconds until done at the current speed; None when finished or stalled.
    pub eta_secs: Option<u64>,
    pub error: Option<String>,
    /// True when the seed policy paused it (torrents without a queue only;
    /// queued torrents are removed instead and show up under `completed`).
    pub seeding_done: bool,
    /// Its files are in the queue's folder now; if it is still listed, it is
    /// seeding (from the incomplete folder) until its seed limit.
    pub moved: bool,
}

impl Row {
    pub fn progress(&self) -> f64 {
        if self.total_bytes == 0 { 0.0 } else { self.progress_bytes as f64 / self.total_bytes as f64 }
    }

    pub fn ratio(&self) -> f64 {
        if self.total_bytes == 0 { 0.0 } else { self.uploaded_bytes as f64 / self.total_bytes as f64 }
    }
}

pub const STATES: [&str; 4] = ["initializing", "live", "paused", "error"];

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

pub fn render(rows: &[Row]) -> String {
    let mut out = String::new();
    let labels: Vec<String> = rows
        .iter()
        .map(|r| {
            let q = r.queue.as_deref().unwrap_or("");
            format!("info_hash=\"{}\",name=\"{}\",queue=\"{}\"", escape(&r.info_hash), escape(&r.name), escape(q))
        })
        .collect();

    let mut gauge = |name: &str, help: &str, value: &dyn Fn(&Row) -> Option<f64>| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} gauge");
        for (r, l) in rows.iter().zip(&labels) {
            if let Some(v) = value(r) {
                let _ = writeln!(out, "{name}{{{l}}} {v}");
            }
        }
    };
    gauge("torrent_mcp_torrent_size_bytes", "Bytes selected for download (whole pieces).", &|r| Some(r.total_bytes as f64));
    gauge("torrent_mcp_torrent_downloaded_bytes", "Bytes downloaded and verified.", &|r| Some(r.progress_bytes as f64));
    gauge("torrent_mcp_torrent_uploaded_bytes", "Bytes uploaded since the torrent started.", &|r| Some(r.uploaded_bytes as f64));
    gauge("torrent_mcp_torrent_progress_ratio", "Downloaded / size, 0..1.", &|r| Some(r.progress()));
    gauge("torrent_mcp_torrent_share_ratio", "Uploaded / size.", &|r| Some(r.ratio()));
    gauge("torrent_mcp_torrent_download_speed_bytes", "Download speed in bytes per second.", &|r| Some(r.download_bytes_per_sec as f64));
    gauge("torrent_mcp_torrent_upload_speed_bytes", "Upload speed in bytes per second.", &|r| Some(r.upload_bytes_per_sec as f64));
    gauge("torrent_mcp_torrent_peers", "Connected peers.", &|r| Some(r.peers_live as f64));
    gauge("torrent_mcp_torrent_peers_seen", "Peers known for this torrent.", &|r| Some(r.peers_seen as f64));
    gauge("torrent_mcp_torrent_eta_seconds", "Seconds left at the current speed.", &|r| r.eta_secs.map(|s| s as f64));
    gauge("torrent_mcp_torrent_finished", "1 once every selected byte is downloaded.", &|r| Some(r.finished as u8 as f64));
    gauge("torrent_mcp_torrent_seeding_done", "1 once the seed policy has paused it.", &|r| Some(r.seeding_done as u8 as f64));

    let _ = writeln!(out, "# HELP torrent_mcp_torrent_state 1 for the torrent's current state.\n# TYPE torrent_mcp_torrent_state gauge");
    for (r, l) in rows.iter().zip(&labels) {
        for s in STATES {
            let _ = writeln!(out, "torrent_mcp_torrent_state{{{l},state=\"{s}\"}} {}", (r.state == s) as u8);
        }
    }
    let _ = writeln!(out, "# HELP torrent_mcp_torrents Torrents by state.\n# TYPE torrent_mcp_torrents gauge");
    for s in STATES {
        let _ = writeln!(out, "torrent_mcp_torrents{{state=\"{s}\"}} {}", rows.iter().filter(|r| r.state == s).count());
    }
    out
}

/// Torrents whose files reached each queue, ever.
pub fn render_moved(moved: &BTreeMap<String, u64>) -> String {
    let mut out = String::from(
        "# HELP torrent_mcp_moved_total Finished torrents moved to each queue's folder.\n# TYPE torrent_mcp_moved_total counter\n",
    );
    for (q, n) in moved {
        let _ = writeln!(out, "torrent_mcp_moved_total{{queue=\"{}\"}} {n}", escape(q));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Row {
        Row {
            info_hash: "abc".into(),
            name: "Debian \"12\"".into(),
            queue: Some("files".into()),
            state: "live".into(),
            total_bytes: 1000,
            progress_bytes: 250,
            uploaded_bytes: 500,
            download_bytes_per_sec: 75,
            peers_live: 3,
            eta_secs: Some(10),
            ..Default::default()
        }
    }

    #[test]
    fn one_series_per_torrent() {
        let m = render(&[row()]);
        let l = r#"info_hash="abc",name="Debian \"12\"",queue="files""#;
        assert!(m.contains(&format!("torrent_mcp_torrent_progress_ratio{{{l}}} 0.25\n")), "{m}");
        assert!(m.contains(&format!("torrent_mcp_torrent_share_ratio{{{l}}} 0.5\n")));
        assert!(m.contains(&format!("torrent_mcp_torrent_peers{{{l}}} 3\n")));
        assert!(m.contains(&format!("torrent_mcp_torrent_eta_seconds{{{l}}} 10\n")));
        assert!(m.contains(&format!("torrent_mcp_torrent_state{{{l},state=\"live\"}} 1\n")));
        assert!(m.contains(&format!("torrent_mcp_torrent_state{{{l},state=\"paused\"}} 0\n")));
        assert!(m.contains("torrent_mcp_torrents{state=\"live\"} 1\n"));
    }

    #[test]
    fn moved_counter() {
        let m = render_moved(&BTreeMap::from([("movies".to_string(), 3)]));
        assert!(m.contains("# TYPE torrent_mcp_moved_total counter\n"));
        assert!(m.ends_with("torrent_mcp_moved_total{queue=\"movies\"} 3\n"));
    }

    #[test]
    fn no_eta_no_series() {
        let m = render(&[Row { eta_secs: None, ..row() }]);
        assert!(!m.contains("torrent_mcp_torrent_eta_seconds{"));
    }

    #[test]
    fn empty_is_still_valid() {
        let m = render(&[]);
        assert!(m.contains("torrent_mcp_torrents{state=\"error\"} 0\n"));
        assert!(m.lines().all(|l| l.starts_with('#') || l.starts_with("torrent_mcp_torrents{")));
    }

    #[test]
    fn unknown_size_is_zero_not_nan() {
        let r = Row { total_bytes: 0, ..row() };
        assert_eq!((r.progress(), r.ratio()), (0.0, 0.0));
    }
}
