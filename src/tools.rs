//! The MCP tools agents use. Every tool answers with structured JSON; a failure
//! the agent can act on (unknown torrent, bad folder) is a tool error, not a
//! protocol error.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use librqbit::api::TorrentIdOrHash;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ManagedTorrent};
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::metrics::Row;
use crate::queue::{Queue, Queues, clean_up, place_files};
use crate::search::Search;
use crate::seed::{Completed, Policy, Store};

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Where a finished torrent's files go: the queue's folder, the agent's
/// sub-folder, then whatever sub-folder librqbit gave the torrent inside the
/// incomplete folder (its name, for a torrent of several files).
pub fn destination(queue: &Path, folder: Option<&str>, from: &Path, incomplete: &Path) -> PathBuf {
    let mut to = queue.to_path_buf();
    if let Some(f) = folder {
        to.push(f);
    }
    if let Ok(rest) = from.strip_prefix(incomplete) {
        to.push(rest);
    }
    to
}

/// What a check decided for one torrent.
enum Step {
    /// Finished: move its files to the queue's folder.
    Move,
    /// No queue, seed limit reached: pause it.
    Pause(String),
    /// Queued, moved, seed limit reached: drop it from the client.
    Done(String),
}

pub struct Engine {
    pub api: Api,
    pub seed: Mutex<Store>,
    pub queues: Queues,
    /// Where torrents download until they are finished and moved.
    pub incomplete: PathBuf,
    pub search: Search,
}

impl Engine {
    pub fn row(&self, id: usize, t: &ManagedTorrent) -> Row {
        let s = t.stats();
        let hash = t.info_hash().as_string();
        let entry = self.seed.lock().unwrap().torrents.get(&hash).cloned().unwrap_or_default();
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
            seeding_done: entry.done,
            queue: entry.queue,
            moved: entry.moved_to.is_some(),
            info_hash: hash,
        }
    }

    fn queue_of(&self, hash: &str) -> Option<(String, Queue)> {
        let st = self.seed.lock().unwrap();
        let name = st.torrents.get(hash)?.queue.clone()?;
        let q = self.queues.queues.get(&name)?.clone();
        Some((name, q))
    }

    /// The seed limits that apply to a torrent: its own, its queue's, the default.
    pub fn policy(&self, hash: &str) -> Policy {
        let queue = self.queue_of(hash).map(|(_, q)| q.seed_policy).unwrap_or_default();
        self.seed.lock().unwrap().effective(hash, queue)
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
        let policy = self.policy(&row.info_hash);
        let entry = self.seed.lock().unwrap().torrents.get(&row.info_hash).cloned().unwrap_or_default();
        let mut v = serde_json::to_value(row).unwrap();
        v["output_folder"] = json!(details.output_folder);
        if let Some((_, q)) = self.queue_of(&v["info_hash"].as_str().unwrap_or_default().to_string()) {
            if entry.moved_to.is_none() {
                v["destination"] =
                    json!(destination(&q.path, entry.folder.as_deref(), t.output_folder(), &self.incomplete));
            }
            v["seeds_after_move"] = json!(q.seed);
        }
        if let Some(to) = &entry.moved_to {
            v["placed_in"] = json!(to);
        }
        if let Some(e) = &entry.move_error {
            v["move_error"] = json!(format!("{e} (fix the cause, then resume to retry)"));
        }
        v["seed_policy"] = json!(policy);
        v["files"] = json!(files);
        if files.is_empty() {
            v["note"] = json!("file list not known yet: the torrent's metadata is still being fetched from peers");
        }
        Ok(v)
    }

    /// Places a finished torrent's selected files in its queue's folder. If
    /// the queue doesn't seed, the torrent then leaves the client and its
    /// incomplete copy is deleted. Returns where the files are.
    async fn settle(&self, t: &Arc<ManagedTorrent>, queue: &Queue, folder: Option<&str>) -> Result<PathBuf, String> {
        let files = t
            .with_metadata(|m| m.file_infos.iter().map(|f| (f.relative_filename.clone(), f.attrs.padding)).collect::<Vec<_>>())
            .map_err(|e| e.to_string())?;
        let selected: HashSet<usize> = t.only_files().map(|v| v.into_iter().collect()).unwrap_or_else(|| (0..files.len()).collect());
        let keep: Vec<PathBuf> = files
            .into_iter()
            .enumerate()
            .filter(|(i, (_, padding))| !padding && selected.contains(i))
            .map(|(_, (rel, _))| rel)
            .collect();
        let from = t.output_folder().to_path_buf();
        let to = destination(&queue.path, folder, &from, &self.incomplete);
        let (f, d) = (from.clone(), to.clone());
        tokio::task::spawn_blocking(move || place_files(&f, &d, &keep))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("placing the files in {}: {e}", to.display()))?;
        if !queue.seed {
            self.leave(t).await;
        }
        Ok(to)
    }

    /// Drops a queued torrent whose files are placed: from the client, and its
    /// incomplete copy from disk.
    async fn leave(&self, t: &Arc<ManagedTorrent>) -> bool {
        let id = t.id();
        let from = t.output_folder().to_path_buf();
        if let Err(e) = self.api.api_torrent_action_delete(id.into()).await {
            tracing::warn!("removing torrent {id}: {e}");
            return false;
        }
        let root = self.incomplete.clone();
        let _ = tokio::task::spawn_blocking(move || clean_up(&from, &root, &[])).await;
        true
    }

    /// One pass over all torrents: move finished ones to their queue, and stop
    /// seeding the ones that reached their seed limit.
    pub async fn tick(&self) {
        let now = now();
        let torrents: Vec<_> = self.api.session().with_torrents(|it| it.map(|(_, t)| t.clone()).collect());
        let mut steps = Vec::new();
        {
            let mut st = self.seed.lock().unwrap();
            for t in torrents {
                let s = t.stats();
                let state = s.state.to_string();
                let hash = t.info_hash().as_string();
                let e = st.torrents.get(&hash).cloned().unwrap_or_default();
                let queue = e.queue.as_deref().and_then(|q| self.queues.queues.get(q));
                if queue.is_some() && e.moved_to.is_none() {
                    if s.finished && e.move_error.is_none() && (state == "live" || state == "paused") {
                        steps.push((t, Step::Move));
                    }
                    continue;
                }
                let policy = st.effective(&hash, queue.map(|q| q.seed_policy).unwrap_or_default());
                if let Some(why) = st.check(&hash, policy, s.finished, state == "live", s.uploaded_bytes, s.total_bytes, now) {
                    steps.push((t, if queue.is_some() { Step::Done(why) } else { Step::Pause(why) }));
                }
            }
            st.save();
        }

        for (t, step) in steps {
            let (id, hash, name) = (t.id(), t.info_hash().as_string(), t.name().unwrap_or_default());
            match step {
                Step::Pause(why) => {
                    tracing::info!("torrent {id} ({name}): {why}, pausing");
                    if let Err(e) = self.api.api_torrent_action_pause(id.into()).await {
                        tracing::warn!("pausing torrent {id}: {e}");
                    }
                }
                Step::Done(why) => {
                    tracing::info!("torrent {id} ({name}): {why}, removing it (the queue's folder keeps the files)");
                    if !self.leave(&t).await {
                        continue;
                    }
                    let mut st = self.seed.lock().unwrap();
                    let e = st.torrents.get(&hash).cloned().unwrap_or_default();
                    st.complete(Completed {
                        name,
                        info_hash: hash,
                        queue: e.queue.unwrap_or_default(),
                        path: e.moved_to.unwrap_or_default(),
                        at: now,
                        reason: format!("seed limit reached: {why}"),
                    });
                    st.save();
                }
                Step::Move => {
                    let Some((qname, queue)) = self.queue_of(&hash) else { continue };
                    let folder = self.seed.lock().unwrap().torrents.get(&hash).and_then(|e| e.folder.clone());
                    let res = self.settle(&t, &queue, folder.as_deref()).await;
                    let mut st = self.seed.lock().unwrap();
                    match res {
                        Err(e) => {
                            tracing::warn!("torrent {id} ({name}): {e}");
                            st.entry(&hash).move_error = Some(e);
                        }
                        Ok(to) => {
                            tracing::info!("torrent {id} ({name}): files placed in {}", to.display());
                            *st.moved_total.entry(qname.clone()).or_default() += 1;
                            let e = st.entry(&hash);
                            e.moved_to = Some(to.clone());
                            e.finished_at = Some(now);
                            if !queue.seed {
                                let reason = "downloaded; this queue does not seed".to_string();
                                st.complete(Completed { name, info_hash: hash, queue: qname, path: to, at: now, reason });
                            }
                        }
                    }
                    st.save();
                }
            }
        }
    }
}

/// A folder under the download directory: relative, no `..`.
pub fn safe_folder(folder: &str) -> Result<String, String> {
    let p = Path::new(folder);
    if folder.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(format!("folder {folder:?} must be a relative path inside the queue's folder, without '..'"));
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
    /// The queue: where the files go once finished, and whether it seeds from
    /// there (see `queues`). Default: the default queue.
    pub queue: Option<String>,
    /// Sub-folder inside the queue's folder, e.g. "Bluey/Season 1".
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
pub struct SearchArgs {
    /// What to look for, e.g. "Sintel 2010" or "debian 13 netinst".
    pub query: String,
    /// Which indexers to ask: "apibay" (everything), "yts" (movies only)
    /// and/or "huggingbay" (AI models and datasets with an open licence). Default: all that are enabled here.
    pub providers: Option<Vec<String>>,
    /// Most results to return, best-seeded first. Default 20, at most 100.
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SetQueueArgs {
    /// The torrent's id or info hash.
    pub id: String,
    /// The new queue (see `queues`).
    pub queue: String,
    /// Sub-folder inside the queue's folder; unset for none.
    pub folder: Option<String>,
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
    /// Files already placed in a queue's folder stay either way.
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
        let mut tool_router = Self::tool_router();
        if engine.search.providers.is_empty() {
            tool_router.remove_route("search");
        }
        Self { engine, tool_router }
    }

    #[tool(description = "Search torrent indexers. The search goes out through the VPN. Returns names, sizes, seeders and what to pass to `add`: the torrent_url if there is one, else the magnet link; best-seeded first.")]
    async fn search(&self, Parameters(a): Parameters<SearchArgs>) -> Result<CallToolResult, ErrorData> {
        let query = a.query.trim();
        if query.is_empty() {
            return fail("query is empty");
        }
        let providers = a.providers.unwrap_or_else(|| self.engine.search.providers.clone());
        let limit = a.limit.unwrap_or(20).clamp(1, 100);
        let (hits, errors) = self.engine.search.run(query, &providers, limit).await;
        if hits.is_empty() && !errors.is_empty() {
            return fail(format!("search failed: {}", errors.join("; ")));
        }
        ok(json!({"results": hits, "errors": errors}))
    }

    #[tool(description = "The queues a torrent can go to: each has a folder that finished downloads are moved to (e.g. a Jellyfin library, or the File Browser downloads), whether it keeps seeding from there, and its seed limits.")]
    async fn queues(&self) -> Result<CallToolResult, ErrorData> {
        let default = self.engine.seed.lock().unwrap().default;
        let queues: serde_json::Map<String, Value> = self
            .engine
            .queues
            .queues
            .iter()
            .map(|(name, q)| {
                let mut v = json!({"description": q.description, "path": q.path, "seeds": q.seed});
                if q.seed {
                    v["seed_policy"] = json!(q.seed_policy.or(default));
                }
                (name.clone(), v)
            })
            .collect();
        ok(json!({"default": self.engine.queues.default, "queues": queues}))
    }

    #[tool(description = "Add a torrent from a magnet link or a .torrent URL and start downloading it (unless paused). Pick a queue (see `queues`) for where the files go when finished. Returns its id, info hash and, once known, its files.")]
    async fn add(&self, Parameters(a): Parameters<AddArgs>) -> Result<CallToolResult, ErrorData> {
        if let Err(e) = check_source(&a.source) {
            return fail(e);
        }
        let queue = a.queue.unwrap_or_else(|| self.engine.queues.default.clone());
        if let Err(e) = self.engine.queues.get(&queue) {
            return fail(e);
        }
        let folder = match a.folder.as_deref().map(safe_folder).transpose() {
            Ok(f) => f,
            Err(e) => return fail(e),
        };
        let opts = AddTorrentOptions {
            paused: a.paused,
            only_files: a.only_files,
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
        {
            let mut s = self.engine.seed.lock().unwrap();
            let e = s.entry(&handle.info_hash().as_string());
            e.queue = Some(queue);
            e.folder = folder;
            if let Some(p) = a.seed_policy {
                e.policy = p;
            }
            s.save();
        }
        match self.engine.status(&id.to_string()) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        }
    }

    #[tool(description = "List all torrents with queue, state, progress, speeds, peers, share ratio and ETA; plus `completed`: the latest torrents that left the client after finishing, with where their files are.")]
    async fn list(&self) -> Result<CallToolResult, ErrorData> {
        let completed: Vec<Completed> = self.engine.seed.lock().unwrap().completed.iter().rev().take(20).cloned().collect();
        ok(json!({ "torrents": self.engine.rows(), "completed": completed }))
    }

    #[tool(description = "Move a torrent to another queue (and sub-folder) before it finishes.")]
    async fn set_queue(&self, Parameters(a): Parameters<SetQueueArgs>) -> Result<CallToolResult, ErrorData> {
        let (_, t) = match self.engine.find(&a.id) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        if let Err(e) = self.engine.queues.get(&a.queue) {
            return fail(e);
        }
        let folder = match a.folder.as_deref().map(safe_folder).transpose() {
            Ok(f) => f,
            Err(e) => return fail(e),
        };
        {
            let mut s = self.engine.seed.lock().unwrap();
            let e = s.entry(&t.info_hash().as_string());
            if let Some(to) = &e.moved_to {
                return fail(format!("already finished and moved to {}", to.display()));
            }
            e.queue = Some(a.queue);
            e.folder = folder;
            e.move_error = None;
            s.save();
        }
        match self.engine.status(&a.id) {
            Ok(v) => ok(v),
            Err(e) => fail(e),
        }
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

    #[tool(description = "Resume a paused torrent. One the seed policy paused is paused again at the next check unless its seed policy is raised first. Also retries a failed move to the queue's folder.")]
    async fn resume(&self, Parameters(a): Parameters<IdArgs>) -> Result<CallToolResult, ErrorData> {
        let (idx, t) = match self.engine.find(&a.id) {
            Ok(t) => t,
            Err(e) => return fail(e),
        };
        let retry = {
            let mut s = self.engine.seed.lock().unwrap();
            let e = s.entry(&t.info_hash().as_string());
            e.done = false;
            let retry = e.move_error.take().is_some();
            s.save();
            retry
        };
        if t.is_paused() {
            if let Err(e) = self.engine.api.api_torrent_action_start(idx).await {
                return fail(format!("could not resume: {e}"));
            }
        }
        ok(json!({"resumed": a.id, "retrying_placement": retry}))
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

    #[tool(description = "Set when finished torrents stop seeding: a share ratio and/or hours, whichever comes first. With an id it applies to that torrent, without one it is the default for all (a queue's own limits still win).")]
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
                drop(s);
                let p = self.engine.policy(h);
                s = self.engine.seed.lock().unwrap();
                p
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
            .with_instructions(format!(
                "BitTorrent downloader. {} to a queue (see queues: e.g. a Jellyfin library for movies \
                 or shows, or plain files for File Browser). Watch it with list/status and pick files \
                 with select_files. Once finished, its files move to the queue's folder; depending on \
                 the queue it then seeds from there until its seed limit (share ratio and/or hours) \
                 or leaves the client at once. Either way the files stay, and list shows it under \
                 completed.",
                if self.engine.search.providers.is_empty() {
                    "Add a magnet link or .torrent URL"
                } else {
                    "Find torrents with search (it runs through the VPN), then add a magnet link or .torrent URL"
                }
            ))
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
    fn destinations() {
        let inc = Path::new("/dl/incomplete");
        let q = Path::new("/media/shows");
        // A torrent of several files sits in a folder named after it.
        assert_eq!(
            destination(q, Some("Bluey/Season 1"), &inc.join("Bluey S01"), inc),
            PathBuf::from("/media/shows/Bluey/Season 1/Bluey S01")
        );
        // A single file sits right in the incomplete folder.
        assert_eq!(destination(q, None, inc, inc), PathBuf::from("/media/shows"));
    }

    #[test]
    fn sources() {
        assert!(check_source("magnet:?xt=urn:btih:abc").is_ok());
        assert!(check_source("https://example.org/x.torrent").is_ok());
        assert!(check_source("/etc/passwd").is_err());
        assert!(check_source("file:///etc/passwd").is_err());
    }
}
