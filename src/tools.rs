//! The MCP tools agents use. Every tool answers with structured JSON; a failure
//! the agent can act on (unknown torrent, bad folder) is a tool error, not a
//! protocol error.

use std::collections::HashSet;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};

use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ManagedTorrent};
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::metrics::Row;
use crate::seed::{Policy, Store};

pub struct Engine {
    pub api: Api,
    pub seed: Mutex<Store>,
}

impl Engine {
    pub fn row(&self, id: usize, t: &ManagedTorrent) -> Row {
        let s = t.stats();
        let hash = t.info_hash().as_string();
        let live = s.live.as_ref();
        let down = live.map(|l| l.download_speed.as_bytes()).unwrap_or(0);
        let left = s.total_bytes.saturating_sub(s.progress_bytes);
        Row {
            id,
            name: t.name().unwrap_or_default(),
            state: s.state.to_string(),
            finished: s.finished,
            total_bytes: s.total_bytes,
            progress_bytes: s.progress_bytes,
            uploaded_bytes: s.uploaded_bytes,
            download_bytes_per_sec: down,
            upload_bytes_per_sec: live.map(|l| l.upload_speed.as_bytes()).unwrap_or(0),
            peers_live: live.map(|l| l.snapshot.peer_stats.live).unwrap_or(0),
            peers_seen: live.map(|l| l.snapshot.peer_stats.seen).unwrap_or(0),
            eta_secs: (!s.finished && down > 0).then(|| left / down),
            error: s.error,
            seeding_done: self.seed.lock().unwrap().torrents.get(&hash).is_some_and(|e| e.done),
            info_hash: hash,
        }
    }

    pub fn rows(&self) -> Vec<Row> {
        let pairs: Vec<_> = self
            .api
            .session()
            .with_torrents(|it| it.map(|(id, t)| (id, t.clone())).collect());
        pairs.iter().map(|(id, t)| self.row(*id, t)).collect()
    }

    fn find(&self, id: &str) -> Result<(TorrentIdOrHash, Arc<ManagedTorrent>), String> {
        let idx = TorrentIdOrHash::parse(id.trim()).map_err(|_| format!("{id:?} is neither a torrent id nor an info hash"))?;
        let t = self.api.session().get(idx).ok_or_else(|| format!("no torrent {id}"))?;
        Ok((idx, t))
    }

    fn status(&self, id: &str) -> Result<Value, String> {
        let (idx, t) = self.find(id)?;
        let row = self.row(t.id(), &t);
        let progress = t.stats().file_progress;
        let details = self.api.api_torrent_details(idx).map_err(|e| e.to_string())?;
        let files: Vec<Value> = details
            .files
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, f)| {
                json!({"index": i, "name": f.name, "length": f.length, "included": f.included,
                       "downloaded": progress.get(i).copied().unwrap_or(0)})
            })
            .collect();
        let policy = self.seed.lock().unwrap().effective(&row.info_hash);
        let mut v = serde_json::to_value(row).unwrap();
        v["output_folder"] = json!(details.output_folder);
        v["seed_policy"] = json!(policy);
        v["files"] = json!(files);
        if files.is_empty() {
            v["note"] = json!("file list not known yet: the torrent's metadata is still being fetched from peers");
        }
        Ok(v)
    }
}

/// A folder under the download directory: relative, no `..`.
pub fn safe_folder(folder: &str) -> Result<String, String> {
    let p = Path::new(folder);
    if folder.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("folder {folder:?} must be a relative path inside the download directory, without '..'"));
    }
    Ok(folder.to_string())
}

/// What `add` accepts as a source.
pub fn check_source(source: &str) -> Result<(), String> {
    let s = source.trim();
    if s.starts_with("magnet:?") || s.starts_with("http://") || s.starts_with("https://") {
        Ok(())
    } else {
        Err("source must be a magnet link or an http(s) URL of a .torrent file".into())
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct AddArgs {
    /// A magnet link, or an http(s) URL of a .torrent file.
    pub source: String,
    /// Sub-folder of the download directory to put it in, e.g. "linux-isos".
    pub folder: Option<String>,
    /// Add without starting, e.g. to look at the files with `status` and pick
    /// some with `select_files` first.
    #[serde(default)]
    pub paused: bool,
    /// Download only these file indexes (from `status`). Default: all files.
    pub only_files: Option<Vec<usize>>,
    /// Seed limits for this torrent; unset fields use the default policy.
    pub seed_policy: Option<Policy>,
}

#[derive(Deserialize, JsonSchema)]
pub struct IdArgs {
    /// The torrent's id or info hash, as `list` shows them.
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct RemoveArgs {
    /// The torrent's id or info hash.
    pub id: String,
    /// Also delete the downloaded files. Default false: only stop and forget it.
    #[serde(default)]
    pub delete_files: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct SelectArgs {
    /// The torrent's id or info hash.
    pub id: String,
    /// The file indexes to download (from `status`); all others are skipped.
    pub files: Vec<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SeedArgs {
    /// A torrent's id or info hash; omit to change the default for all torrents.
    pub id: Option<String>,
    /// The new limits. For a torrent, unset fields fall back to the default;
    /// for the default, unset means no limit of that kind.
    pub policy: Policy,
}

fn ok(v: Value) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::structured(v))
}

fn fail(msg: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(msg.into())]))
}

#[derive(Clone)]
pub struct Tools {
    engine: Arc<Engine>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Tools {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self { engine, tool_router: Self::tool_router() }
    }

    #[tool(description = "Add a torrent from a magnet link or a .torrent URL and start downloading it (unless paused). Returns its id, info hash and, once known, its files.")]
    async fn add(&self, Parameters(a): Parameters<AddArgs>) -> Result<CallToolResult, ErrorData> {
        if let Err(e) = check_source(&a.source) {
            return fail(e);
        }
        let sub_folder = match a.folder.as_deref().map(safe_folder).transpose() {
            Ok(f) => f,
            Err(e) => return fail(e),
        };
        let opts = AddTorrentOptions {
            paused: a.paused,
            only_files: a.only_files,
            sub_folder,
            ..Default::default()
        };
        let (id, handle) = match self.engine.api.session().add_torrent(AddTorrent::from_url(a.source.trim()), Some(opts)).await {
            Ok(AddTorrentResponse::Added(id, h)) => (id, h),
            Ok(AddTorrentResponse::AlreadyManaged(id, _)) => {
                return fail(format!("already added as torrent {id}; use status, resume or select_files on it"));
            }
            Ok(AddTorrentResponse::ListOnly(_)) => return fail("unexpected list-only response"),
            Err(e) => return fail(format!("could not add: {e:#}")),
        };
        if let Some(p) = a.seed_policy {
            let mut s = self.engine.seed.lock().unwrap();
            s.entry(&handle.info_hash().as_string()).policy = p;
            s.save();
        }
        match self.engine.status(&id.to_string()) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        }
    }

    #[tool(description = "List all torrents with state, progress, speeds, peers, share ratio and ETA.")]
    async fn list(&self) -> Result<CallToolResult, ErrorData> {
        ok(json!({ "torrents": self.engine.rows() }))
    }

    #[tool(description = "One torrent in detail: everything `list` shows plus its files (index, name, size, included, downloaded bytes), output folder and effective seed policy.")]
    async fn status(&self, Parameters(a): Parameters<IdArgs>) -> Result<CallToolResult, ErrorData> {
        match self.engine.status(&a.id) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        }
    }

    #[tool(description = "Choose which files of a torrent to download, by index from `status`. Files left out are not downloaded.")]
    async fn select_files(&self, Parameters(a): Parameters<SelectArgs>) -> Result<CallToolResult, ErrorData> {
        let (idx, _) = match self.engine.find(&a.id) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        let files: HashSet<usize> = a.files.into_iter().collect();
        if let Err(e) = self.engine.api.api_torrent_action_update_only_files(idx, &files).await {
            return fail(format!("could not select files: {e}"));
        }
        match self.engine.status(&a.id) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        }
    }

    #[tool(description = "Pause a torrent: stop downloading and seeding it.")]
    async fn pause(&self, Parameters(a): Parameters<IdArgs>) -> Result<CallToolResult, ErrorData> {
        let (idx, _) = match self.engine.find(&a.id) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        match self.engine.api.api_torrent_action_pause(idx).await {
            Ok(_) => ok(json!({"paused": a.id})),
            Err(e) => fail(format!("could not pause: {e}")),
        }
    }

    #[tool(description = "Resume a paused torrent. One the seed policy paused is paused again at the next check unless its seed policy is raised first.")]
    async fn resume(&self, Parameters(a): Parameters<IdArgs>) -> Result<CallToolResult, ErrorData> {
        let (idx, t) = match self.engine.find(&a.id) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        if let Err(e) = self.engine.api.api_torrent_action_start(idx).await {
            return fail(format!("could not resume: {e}"));
        }
        let mut s = self.engine.seed.lock().unwrap();
        s.entry(&t.info_hash().as_string()).done = false;
        s.save();
        ok(json!({"resumed": a.id}))
    }

    #[tool(description = "Remove a torrent. Keeps the downloaded files unless delete_files is true.")]
    async fn remove(&self, Parameters(a): Parameters<RemoveArgs>) -> Result<CallToolResult, ErrorData> {
        let (idx, t) = match self.engine.find(&a.id) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        let res = if a.delete_files {
            self.engine.api.api_torrent_action_delete(idx).await
        } else {
            self.engine.api.api_torrent_action_forget(idx).await
        };
        if let Err(e) = res {
            return fail(format!("could not remove: {e}"));
        }
        let mut s = self.engine.seed.lock().unwrap();
        s.forget(&t.info_hash().as_string());
        s.save();
        ok(json!({"removed": a.id, "files_deleted": a.delete_files}))
    }

    #[tool(description = "Set when finished torrents stop seeding: a share ratio and/or hours, whichever comes first. With an id it applies to that torrent, without one it is the default for all.")]
    async fn set_seed_policy(&self, Parameters(a): Parameters<SeedArgs>) -> Result<CallToolResult, ErrorData> {
        if a.policy.ratio.is_some_and(|r| !(r > 0.0)) || a.policy.hours.is_some_and(|h| !(h > 0.0)) {
            return fail("ratio and hours must be positive; leave one out for no limit of that kind");
        }
        let hash = match a.id.as_deref().map(|id| self.engine.find(id)).transpose() {
            Ok(t) => t.map(|(_, t)| t.info_hash().as_string()),
            Err(e) => return fail(e),
        };
        let mut s = self.engine.seed.lock().unwrap();
        let effective = match &hash {
            Some(h) => {
                s.entry(h).policy = a.policy;
                s.effective(h)
            }
            None => {
                s.default = a.policy;
                s.default
            }
        };
        s.save();
        ok(json!({"torrent": hash, "seed_policy": effective}))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("torrent-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(
            "BitTorrent downloader. add a magnet link or .torrent URL, watch it with list/status, \
             pick files with select_files, and remove it when done. Finished torrents seed until \
             their seed policy (share ratio and/or hours) is reached, then pause.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_stay_inside() {
        assert_eq!(safe_folder("isos/debian").as_deref(), Ok("isos/debian"));
        for bad in ["", "/etc", "../x", "a/../../b", "./a"] {
            assert!(safe_folder(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sources() {
        assert!(check_source("magnet:?xt=urn:btih:abc").is_ok());
        assert!(check_source("https://example.org/x.torrent").is_ok());
        assert!(check_source("/etc/passwd").is_err());
        assert!(check_source("file:///etc/passwd").is_err());
    }
}
