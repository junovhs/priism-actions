use super::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[cfg(target_os = "linux")]
#[path = "linux_service.rs"]
mod service;
#[cfg(not(target_os = "linux"))]
#[path = "session_service.rs"]
mod service;
const HOST: &str = if cfg!(windows) {
    "Windows"
} else if cfg!(target_os = "macos") {
    "macOS"
} else {
    "Linux"
};
pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn home() -> PathBuf {
    dirs::home_dir().expect("User directory required")
}
pub(super) fn root() -> PathBuf {
    if let Some(dir) = std::env::var_os("PRIISM_STATE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    #[cfg(target_os = "linux")]
    return home().join(".local/state/priism-actions");
    #[cfg(not(target_os = "linux"))]
    return dirs::data_local_dir()
        .expect("Application data directory required")
        .join("dev.strangesystems.priism-actions");
}
fn windows() -> PathBuf {
    home().join(".config/priism-actions/windows")
}
pub(super) fn project_names(scope: &str) -> Result<Vec<String>> {
    Ok(discover(scope)?
        .projects
        .into_iter()
        .map(|r| r.name)
        .collect())
}
pub(super) fn job_slot() -> Result<Option<fs::File>> {
    init()?;
    let file = fs::File::create(root().join("job.lock")).map_err(err)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(err(e)),
    }
}

#[cfg(test)]
pub(super) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn save<T: Serialize>(name: &str, obj: &T) -> Result<()> {
    replace_file(&root(), name, |file| {
        serde_json::to_writer(file, obj).map_err(|e| e.to_string())
    })
    .map_err(|e| format!("Cannot save {name}: {e}"))
}
fn replace_file(
    dir: &std::path::Path,
    name: &str,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(dir).map_err(err)?;
    write(f.as_file_mut())?;
    f.as_file().sync_all().map_err(err)?;
    f.persist(dir.join(name)).map_err(|e| e.to_string())?;
    #[cfg(target_os = "linux")]
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(err)?;
    Ok(())
}
pub(super) fn load<T: serde::de::DeserializeOwned + Default>(name: &str) -> Result<T> {
    load_from(&root(), name)
}
fn load_from<T: serde::de::DeserializeOwned + Default>(
    dir: &std::path::Path,
    name: &str,
) -> Result<T> {
    match fs::read(dir.join(name)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("Cannot read {name}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(err(e)),
    }
}
#[derive(Default, Serialize, Deserialize, Clone, Debug)]
pub struct Config {
    pub scope: String,
    pub level: usize,
    #[serde(default)]
    pub trust: Trust,
    #[serde(default)]
    pub limits: Option<crate::workflow::limits::ResourceLimits>,
    identity: String,
}
#[derive(Default, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(super) struct Repo {
    pub id: String,
    pub name: String,
    pub sha: String,
    pub private: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LocalSnapshotRef {
    pub repo_path: String,
    pub revision: String,
    pub workflow_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    #[serde(default)]
    pub allow_network_prep: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_unsandboxed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::workflow::limits::ResourceLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_jobs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<crate::workflow::browser::BrowserProfileConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts_dir: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_adapters: BTreeMap<String, String>,
}
#[derive(Default, Serialize, Deserialize, Clone)]
pub(super) struct Item {
    repo: Repo,
    done: String,
    queued: u64,
    retry: u64,
    attempt: u32,
    manual: String,
    #[serde(default)]
    approved_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_snapshot: Option<LocalSnapshotRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) workflow_path: Option<String>,
}
#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Record {
    pub name: String,
    pub platform: String,
    pub sha: String,
    #[serde(default)]
    pub stage: Stage,
    pub passed: bool,
    pub log: String,
    pub time: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<crate::workflow::exec::WorkflowRunResult>,
}
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Board {
    identity: String,
    scope: String,
    #[serde(default)]
    pub session: String,
    #[serde(default)]
    approval_notice: String,
    items: BTreeMap<String, Item>,
    history: Vec<Record>,
    #[serde(default)]
    excluded: BTreeMap<String, String>,
    last: u64,
    error: String,
    active: String,
    #[serde(default)]
    running: Option<Item>,
    next: u64,
    #[serde(default)]
    seen_deliveries: BTreeMap<String, u64>,
}
const APPROVAL_LIFETIME: u64 = 15 * 60;
const MAX_SEEN_DELIVERIES: usize = 256;

#[derive(Serialize, Deserialize)]
struct Request {
    session: String,
    repo: Repo,
    platform: String,
    approved_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workflow_path: Option<String>,
}

fn current_approval(approved_at: u64, time: u64) -> bool {
    approved_at != 0 && time >= approved_at && time - approved_at < APPROVAL_LIFETIME
}

impl Board {
    /// Records `delivery_id` at `time` and returns `true` on first sight, `false` on duplicate.
    /// Keeps at most `MAX_SEEN_DELIVERIES` most-recent entries by timestamp.
    pub(super) fn record_delivery(&mut self, delivery_id: &str, time: u64) -> bool {
        if delivery_id.is_empty() || self.seen_deliveries.contains_key(delivery_id) {
            return false;
        }
        self.seen_deliveries.insert(delivery_id.to_owned(), time);
        while self.seen_deliveries.len() > MAX_SEEN_DELIVERIES {
            let Some(oldest_key) = self
                .seen_deliveries
                .iter()
                .min_by_key(|(id, ts)| (**ts, id.as_str()))
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            self.seen_deliveries.remove(&oldest_key);
        }
        true
    }

    fn is_running(&self, repo: &Repo) -> bool {
        self.running
            .as_ref()
            .is_some_and(|job| job.repo.id == repo.id && job.repo.sha == repo.sha)
    }

    fn record_incomplete(&mut self, item: &Item, stage: Stage, reason: String, time: u64) {
        self.history.insert(
            0,
            Record {
                name: item.repo.name.clone(),
                sha: item.repo.sha.clone(),
                platform: if item.manual == "windows" {
                    "Windows"
                } else {
                    HOST
                }
                .into(),
                stage,
                passed: false,
                log: reason,
                time,
                workflow: None,
            },
        );
        self.history.truncate(12);
    }

    pub(super) fn enqueue_local_snapshot(
        &mut self,
        snapshot: LocalSnapshotRef,
        time: u64,
    ) -> Result<Repo> {
        if snapshot.repo_path.trim().is_empty()
            || snapshot.revision.trim().is_empty()
            || snapshot.workflow_path.trim().is_empty()
        {
            return Err(
                "Local snapshot requires non-empty repo_path, revision, and workflow_path.".into(),
            );
        }
        if let Some(limits) = &snapshot.limits {
            limits.validate()?;
        }
        let id = format!(
            "local-{}",
            &crate::workflow::sha256_hex(
                format!("{}\0{}", snapshot.repo_path, snapshot.workflow_path).as_bytes()
            )[..16]
        );
        let label = std::path::Path::new(&snapshot.repo_path)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("snapshot");
        let repo = Repo {
            id: id.clone(),
            name: format!("local:{label}"),
            sha: snapshot.revision.clone(),
            private: true,
        };
        if let Some(existing) = self.items.get(&id) {
            if self.is_running(&existing.repo) {
                return Err("This local snapshot already has a running job.".into());
            }
        }
        let mut item = self.items.remove(&id).unwrap_or_default();
        if item.repo != repo || item.local_snapshot.as_ref() != Some(&snapshot) {
            // Approvals are strictly bound to the reviewed revision and snapshot settings.
            item.manual.clear();
            item.approved_at = 0;
            item.retry = 0;
            item.attempt = 0;
        }
        item.repo = repo.clone();
        item.queued = time.max(1);
        item.local_snapshot = Some(snapshot);
        self.items.insert(id, item);
        Ok(repo)
    }

    pub(super) fn approve_local_snapshot(
        &mut self,
        session: &str,
        repo: &Repo,
        approved_at: u64,
        time: u64,
    ) -> Result<()> {
        if self.session.is_empty()
            || self.session != session
            || !current_approval(approved_at, time)
        {
            return Err("Approval expired. Review the revision again.".into());
        }
        if self.is_running(repo) {
            return Err("This local snapshot already has a running job.".into());
        }
        let item = self
            .items
            .get_mut(&repo.id)
            .filter(|item| item.repo == *repo && item.local_snapshot.is_some())
            .ok_or("Snapshot changed. Review the revision again.")?;
        if !item.manual.is_empty() {
            return Err("This project already has an approved queued job.".into());
        }
        item.manual = "linux".into();
        item.approved_at = approved_at;
        item.retry = 0;
        item.attempt = 0;
        if item.queued == 0 {
            item.queued = time.max(1);
        }
        self.approval_notice.clear();
        self.next = 0;
        Ok(())
    }

    fn cancel(&mut self, request: Request, time: u64) -> Result<()> {
        if request.session != self.session || self.is_running(&request.repo) {
            return Err("The job has already started or the session changed.".into());
        }
        let item = self
            .items
            .get_mut(&request.repo.id)
            .filter(|i| i.repo == request.repo && i.queued != 0 && i.queued == request.approved_at)
            .ok_or("Queue entry changed. Refresh and try again.")?;
        let cancelled = item.clone();
        item.queued = 0;
        item.done = item.repo.sha.clone();
        item.manual.clear();
        item.workflow_path = None;
        item.retry = 0;
        item.attempt = 0;
        self.record_incomplete(
            &cancelled,
            Stage::Cancelled,
            "Cancelled before launch.".into(),
            time,
        );
        Ok(())
    }

    fn approve(&mut self, request: Request, time: u64) -> Result<()> {
        if request.platform == "cancel" {
            return self.cancel(request, time);
        }
        if self.session.is_empty()
            || self.session != request.session
            || !current_approval(request.approved_at, time)
            || !matches!(request.platform.as_str(), "source" | "linux" | "windows" | "workflow")
        {
            return Err("Approval expired. Review the revision again.".into());
        }
        if let Some(ref wf) = request.workflow_path {
            crate::workflow::snapshot::validate_direct_workflow_path(wf)?;
        }
        let item = self
            .items
            .get_mut(&request.repo.id)
            .filter(|item| item.repo == request.repo)
            .ok_or("Repository changed. Review the revision again.")?;
        if item.queued != 0 {
            return Err("This project already has a queued job.".into());
        }
        item.manual = request.platform;
        item.workflow_path = request.workflow_path;
        item.approved_at = request.approved_at;
        item.retry = 0;
        item.attempt = 0;
        item.queued = time;
        self.approval_notice.clear();
        self.next = 0;
        Ok(())
    }

    fn expire_approvals(&mut self, time: u64) -> bool {
        let mut expired = Vec::new();
        for item in self.items.values_mut() {
            if item.manual.is_empty() || current_approval(item.approved_at, time) {
                continue;
            }
            if self
                .running
                .as_ref()
                .is_some_and(|job| job.repo.id == item.repo.id)
            {
                continue;
            }
            expired.push(item.clone());
            item.manual.clear();
            item.workflow_path = None;
            item.queued = 0;
            item.retry = 0;
            item.attempt = 0;
            self.approval_notice = format!(
                "Approval expired for {}. Review the revision again.",
                item.repo.name
            );
        }
        for item in &expired {
            self.record_incomplete(
                item,
                Stage::Skipped,
                "Approval expired before launch.".into(),
                time,
            );
        }
        !expired.is_empty()
    }

    fn apply_scan(&mut self, scan: discovery::Scan, time: u64) {
        self.excluded = scan.excluded;
        self.reconcile(scan.projects, time);
    }

    fn reconcile(&mut self, projects: Vec<Repo>, time: u64) {
        let first = self.last == 0;
        let mut old = std::mem::take(&mut self.items);
        for repo in projects {
            let mut item = old.remove(&repo.id).unwrap_or_default();
            if first {
                item.done = repo.sha.clone()
            }
            if item.repo != repo {
                if item.queued != 0 && !self.is_running(&item.repo) {
                    let reason = if item.repo.sha != repo.sha {
                        format!("Superseded by {} before launch.", repo.sha)
                    } else if item.repo.name != repo.name {
                        "Repository renamed before launch.".into()
                    } else {
                        "Repository visibility changed before launch.".into()
                    };
                    self.record_incomplete(&item, Stage::Skipped, reason, time);
                }
                // A revision approval only applies to the reviewed repository details.
                item.manual.clear();
                item.workflow_path = None;
                item.attempt = 0;
                item.retry = 0;
                if item.done == repo.sha {
                    item.queued = 0
                } else if item.queued == 0 {
                    item.queued = time
                }
            }
            item.repo = repo;
            self.items.insert(item.repo.id.clone(), item);
        }
        for removed in old.values() {
            if removed.queued != 0 && !self.is_running(&removed.repo) {
                self.record_incomplete(
                    removed,
                    Stage::Skipped,
                    "No longer eligible for this scan.".into(),
                    time,
                );
            }
        }
        self.last = time;
        self.error.clear();
    }
    fn start(&mut self, item: Item) {
        self.active = item.repo.name.clone();
        self.running = Some(item);
        self.error.clear();
    }

    fn recover(&mut self, time: u64) {
        // Older boards only recorded the active repository name.
        let interrupted = self.running.take().or_else(|| {
            self.items
                .values()
                .find(|item| item.repo.name == self.active)
                .cloned()
        });
        if let Some(item) = interrupted {
            let reason = match item.manual.as_str() {
                "windows" => "Interrupted. Check the guest before running again.",
                "" => "Automatic job interrupted by worker restart.",
                _ => "Interrupted. Review the revision again.",
            };
            self.finish_attempt(item, Err(reason.into()), time, true);
        }
        self.active.clear();
        self.session.clear();
        for item in self.items.values_mut() {
            item.approved_at = 0;
        }
        self.expire_approvals(time);
        let _ = worker::clear_active_progress(&root());
        self.next = 0;
    }

    fn ready(&self, t: u64) -> Option<Item> {
        if self.running.is_some() {
            return None;
        }
        self.items
            .values()
            .filter(|i| i.queued != 0 && i.retry <= t)
            .min_by_key(|i| (i.manual.is_empty(), i.queued))
            .cloned()
    }
    fn finish(&mut self, item: Item, result: Result<Run>, t: u64) {
        self.finish_attempt(item, result, t, false);
    }
    fn finish_attempt(&mut self, item: Item, result: Result<Run>, t: u64, interrupted: bool) {
        self.active.clear();
        self.running = None;
        let platform = if item.manual == "windows" {
            "Windows"
        } else {
            HOST
        };
        // Discovery may have removed the project or queued a newer revision.
        if let Some(row) = self
            .items
            .get_mut(&item.repo.id)
            .filter(|row| row.repo == item.repo && row.manual == item.manual)
        {
            if let Err(e) = &result {
                if item.attempt < 3
                    && item.manual != "windows"
                    && (!interrupted || item.manual.is_empty())
                {
                    row.attempt += 1;
                    row.retry = t + 30 * 2u64.pow(item.attempt);
                    if self.error.is_empty() {
                        self.error = format!("{} · {e} Retrying shortly.", item.repo.name);
                    }
                    if interrupted {
                        self.record_incomplete(
                            &item,
                            Stage::Interrupted,
                            format!("{e} Retry scheduled."),
                            t,
                        );
                    }
                    return;
                }
            }
            row.done = item.repo.sha.clone();
            row.queued = 0;
            row.retry = 0;
            row.attempt = 0;
            row.manual.clear();
            row.workflow_path = None;
        }
        let (stage, passed, log, workflow) = match result {
            Ok(r) => (r.stage, r.passed, r.log, r.workflow),
            Err(e) if interrupted => (Stage::Interrupted, false, e, None),
            Err(e) => (Stage::Setup, false, e, None),
        };
        self.history.insert(
            0,
            Record {
                name: item.repo.name,
                sha: item.repo.sha,
                stage,
                passed,
                log,
                time: t,
                platform: platform.into(),
                workflow,
            },
        );
        self.history.truncate(12);
    }
}
#[path = "discovery.rs"]
mod discovery;
use discovery::discover;
#[path = "trust.rs"]
mod trust;
pub use trust::Trust;

#[tauri::command]
pub async fn preview(scope: String) -> Result<Value> {
    tauri::async_runtime::spawn_blocking(move || {
        let scan = discover(&scope)?;
        Ok(serde_json::json!({"identity": scan.identity, "projects": scan.projects}))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn init() -> Result<()> {
    fs::create_dir_all(root()).map_err(err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root(), fs::Permissions::from_mode(0o700)).map_err(err)?;
    }
    Ok(())
}
fn enable(
    scope: String,
    level: usize,
    trust: Trust,
    identity: String,
    limits: Option<crate::workflow::limits::ResourceLimits>,
) -> Result<()> {
    if level > 2 {
        return Err("Invalid budget".into());
    }
    init()?;
    let scan = discover(&scope)?;
    if scope.contains('/') && scan.projects.is_empty() {
        return Err(scan
            .excluded
            .values()
            .next()
            .cloned()
            .unwrap_or_else(|| "Repository not found or inaccessible.".into()));
    }
    if cfg!(target_os = "macos") && !matches!(trust, Trust::Safe) {
        return Err("Only built-in source checks are available on this host.".into());
    }
    if !cfg!(any(target_os = "linux", windows)) && (level != 0 || limits.is_some()) {
        return Err("Resource limits are only available on Linux and Windows.".into());
    }
    if let Some(ref custom) = limits {
        custom.validate()?;
    }
    trust.validate(&scope, &identity, &scan)?;
    let config = Config {
        scope,
        identity: scan.identity.clone(),
        level,
        trust,
        limits,
    };
    let registration = service::prepare()?;
    let mut board = read_board(&config)?;
    board.recover(now());
    board.apply_scan(scan, now());
    save("board.json", &board)?;
    save("config.json", &config)?;
    service::start(registration)
}
pub(super) fn read_board(config: &Config) -> Result<Board> {
    let mut board: Board = load("board.json")?;
    if board.identity != config.identity || board.scope != config.scope {
        board = Board {
            scope: config.scope.clone(),
            identity: config.identity.clone(),
            ..Board::default()
        }
    }
    board.validate_queue()?;
    Ok(board)
}

/// Atomically records `delivery_id` in `<state_dir>/board.json` for replay deduplication
/// across process restarts. Returns `true` on first sight, `false` on duplicate.
pub(crate) fn record_delivery_in_board(
    state_dir: &std::path::Path,
    delivery_id: &str,
    time: u64,
) -> Result<bool> {
    fs::create_dir_all(state_dir).map_err(err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700)).map_err(err)?;
    }
    let mut board: Board = load_from(state_dir, "board.json")?;
    let is_new = board.record_delivery(delivery_id, time);
    if is_new {
        replace_file(state_dir, "board.json", |file| {
            serde_json::to_writer(file, &board).map_err(|e| e.to_string())
        })
        .map_err(|e| format!("Cannot save board.json: {e}"))?;
    }
    Ok(is_new)
}
impl Board {
    fn validate_queue(&self) -> Result<()> {
        let valid_item = |item: &Item| {
            item.attempt <= 3 && matches!(item.manual.as_str(), "" | "source" | "linux" | "windows" | "workflow")
        };
        if self
            .items
            .iter()
            .any(|(id, item)| id != &item.repo.id || !valid_item(item))
            || self.running.as_ref().is_some_and(|item| !valid_item(item))
        {
            return Err("Invalid queue in board.json. Worker stopped before dispatch.".into());
        }
        Ok(())
    }
}
#[derive(Deserialize)]
pub struct Selection {
    session: String,
    repo: Repo,
    queued: u64,
}
impl Selection {
    fn validate<'a>(&self, board: &'a Board) -> Result<&'a Item> {
        board
            .items
            .get(&self.repo.id)
            .filter(|item| {
                !self.session.is_empty()
                    && board.session == self.session
                    && item.repo == self.repo
                    && item.queued == self.queued
            })
            .ok_or_else(|| "The worker or project changed. Review the revision again.".into())
    }
}
fn request(
    target: Option<Selection>,
    platform: &str,
    workflow_path: Option<String>,
) -> Result<()> {
    if !matches!(
        platform,
        "source" | "linux" | "windows" | "workflow" | "refresh" | "cancel"
    ) {
        return Err("Invalid platform".into());
    }
    if platform == "linux" && !cfg!(target_os = "linux") {
        return Err("Use a source check on this host.".into());
    }
    if platform == "workflow" && !cfg!(windows) {
        return Err("Workflow approval is only available on Windows.".into());
    }
    if platform == "windows" && (!cfg!(target_os = "linux") || !windows().is_file()) {
        return Err("Windows adapter missing".into());
    }
    let normalized_wf = match workflow_path.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
        Some(wf) => {
            crate::workflow::snapshot::validate_direct_workflow_path(&wf)?;
            Some(wf)
        }
        None => None,
    };
    if !service::active() {
        return Err("Go online first.".into());
    }
    if platform == "refresh" {
        return save("request-all-refresh", &());
    }
    let selection = target.ok_or("Select a revision first.")?;
    let board: Board = load("board.json")?;
    let item = selection.validate(&board)?;
    let id = &item.repo.id;
    let cancelling = platform == "cancel";
    if cancelling && (item.queued == 0 || board.is_running(&item.repo)) {
        return Err("Only a waiting job can be cancelled.".into());
    }
    let request = Request {
        session: board.session.clone(),
        repo: item.repo.clone(),
        platform: platform.into(),
        approved_at: if cancelling { item.queued } else { now() },
        workflow_path: if cancelling { None } else { normalized_wf },
    };
    if board.session.is_empty() || (!cancelling && item.queued != 0) {
        return Err("Wait for the worker to be ready and the project queue to clear.".into());
    }
    save(&format!("request-{id}-{platform}"), &request)
}
#[path = "worker.rs"]
pub(super) mod worker;

pub(super) fn read_active_progress(
    state_dir: &std::path::Path,
) -> Option<crate::workflow::exec::ActiveRunProgress> {
    let bytes = fs::read(state_dir.join(crate::workflow::exec::ACTIVE_PROGRESS_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[tauri::command]
pub async fn status() -> Result<Value> {
    let c: Config = load("config.json")?;
    let b = read_board(&c)?;
    let queued = b
        .items
        .values()
        .filter(|item| item.queued != 0 && !b.is_running(&item.repo))
        .count();
    let progress = read_active_progress(&root());
    Ok(serde_json::json!({
        "config": c, "board": b, "queued": queued,
        "online": service::active(),
        "host": HOST, "windows": cfg!(target_os="linux") && windows().is_file(),
        "progress": progress
    }))
}
#[tauri::command]
pub async fn control(
    action: String,
    selection: Option<Selection>,
    scope: String,
    level: usize,
    trust: Trust,
    identity: String,
    limits: Option<crate::workflow::limits::ResourceLimits>,
    workflow_path: Option<String>,
) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || match action.as_str() {
        "start" => enable(scope, level, trust, identity, limits),
        "stop" => service::pause(),
        p => request(selection, p, workflow_path),
    })
    .await
    .map_err(|e| e.to_string())?
}
fn enable_cli(args: &[String]) -> Result<()> {
    let scope = args
        .first()
        .ok_or("Specify an owner or owner/repository.")?
        .clone();
    if args.len() == 1 {
        return enable(scope, 0, Trust::Safe, String::new(), None);
    }
    let scan = discover(&scope)?;
    let trust = match args[1].as_str() {
        "--trust-owner" if args.len() == 2 => Trust::Owner,
        "--trust-repos" if args.len() > 2 => {
            let mut repositories = BTreeMap::new();
            for name in &args[2..] {
                let repo = scan
                    .projects
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| format!("Repository unavailable: {name}"))?;
                repositories.insert(repo.id.clone(), repo.private);
            }
            Trust::Selected { repositories }
        }
        _ => {
            return Err("Use --enable OWNER [--trust-owner | --trust-repos OWNER/REPO ...]".into())
        }
    };
    enable(scope, 0, trust, scan.identity, None)
}

pub fn cli(args: &[String]) -> Option<Result<()>> {
    match args.first()?.as_str() {
        "--worker" => Some(worker::run()),
        "--enable" => Some(enable_cli(&args[1..])),
        "--pause" => Some(service::pause()),
        #[cfg(windows)]
        "--stop-worker" => Some(service::stop()),
        "--queue" | "--cancel" => Some((|| {
            let b: Board = load("board.json")?;
            let item = b
                .items
                .values()
                .find(|i| Some(&i.repo.name) == args.get(1))
                .ok_or("Unknown project")?;
            request(
                Some(Selection {
                    session: b.session.clone(),
                    repo: item.repo.clone(),
                    queued: item.queued,
                }),
                if args[0] == "--cancel" {
                    "cancel"
                } else {
                    args.get(2)
                        .map(String::as_str)
                        .unwrap_or(if cfg!(target_os = "linux") {
                            "linux"
                        } else {
                            "source"
                        })
                },
                None,
            )
        })()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn repo(id: &str, sha: &str) -> Repo {
        Repo {
            id: id.into(),
            name: format!("owner/{id}"),
            sha: sha.into(),
            private: true,
        }
    }
    #[test]
    fn cancellation_cannot_remove_a_newer_or_running_job() {
        let mut board = Board::default();
        board.reconcile(vec![repo("a", "1")], 1);
        board.reconcile(vec![repo("a", "2")], 2);
        let cancel = |sha| Request {
            platform: "cancel".into(),
            repo: repo("a", sha),
            session: String::new(),
            approved_at: 2,
            workflow_path: None,
        };
        board.reconcile(vec![repo("a", "3")], 3);
        assert_eq!(board.history[0].stage, Stage::Skipped);
        assert!(board.approve(cancel("2"), 4).is_err());
        board.approve(cancel("3"), 4).unwrap();
        assert_eq!(board.history[0].stage, Stage::Cancelled);
        board.reconcile(vec![repo("a", "3")], 5);
        assert!(board.ready(5).is_none());
        board.reconcile(vec![repo("a", "4")], 6);
        board.start(board.ready(6).unwrap());
        assert!(board
            .approve(
                Request {
                    approved_at: 6,
                    ..cancel("4")
                },
                7
            )
            .is_err());
    }

    #[test]
    fn baseline_then_latest_only() {
        let mut b = Board::default();
        b.reconcile((0..250).map(|i| repo(&i.to_string(), "old")).collect(), 1);
        assert!(b.ready(2).is_none());
        b.reconcile(vec![repo("4", "next"), repo("2", "old")], 3);
        b.reconcile(vec![repo("4", "latest"), repo("2", "old")], 4);
        assert_eq!(b.items.len(), 2);
        let queued = b.ready(5).unwrap();
        assert_eq!(queued.repo.sha, "latest");
        assert_eq!(queued.queued, 3);
        b.finish(
            queued,
            Ok(Run {
                stage: Stage::Tests,
                passed: false,
                log: "test failed".into(),
                sha: "latest".into(),
                workflow: None,
            }),
            6,
        );
        b.reconcile(vec![repo("4", "latest")], 7);
        assert!(b.ready(7).is_none());
        assert_eq!(b.history[0].stage, Stage::Tests);
        assert!(!b.history[0].passed);
        let mut legacy = serde_json::to_value(&b.history[0]).unwrap();
        legacy.as_object_mut().unwrap().remove("stage");
        let restored: Record = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.stage, Stage::Unknown);
    }
    #[test]
    fn newer_work_survives_an_older_result() {
        let mut board = Board::default();
        board.reconcile(vec![repo("a", "1")], 1);
        board.reconcile(vec![repo("a", "2")], 2);
        let job = board.ready(2).unwrap();
        board.start(job.clone());
        board.reconcile(vec![repo("a", "3")], 3);
        assert!(board.ready(3).is_none());
        board.finish(job, Err("download failed".into()), 4);
        let next = board.ready(4).unwrap();
        assert_eq!(next.repo.sha, "3");
        assert_eq!(next.attempt, 0);
        assert_eq!(board.history[0].sha, "2");
        board.start(next.clone());
        board.reconcile(vec![], 5);
        board.finish(next, Err("removed".into()), 6);
        assert!(board.items.is_empty());
        assert_eq!(board.history[0].sha, "3");
    }

    #[test]
    fn recovering_guest_job_does_not_erase_new_revision() {
        let mut board = Board::default();
        board.reconcile(vec![repo("a", "1")], 1);
        board.reconcile(vec![repo("a", "2")], 2);
        board.items.get_mut("a").unwrap().manual = "windows".into();
        board.start(board.ready(2).unwrap());
        board.reconcile(vec![repo("a", "3")], 3);
        let mut restored: Board =
            serde_json::from_slice(&serde_json::to_vec(&board).unwrap()).unwrap();
        restored.recover(4);
        assert_eq!(restored.history[0].sha, "2");
        assert_eq!(restored.history[0].platform, "Windows");
        assert_eq!(restored.ready(4).unwrap().repo.sha, "3");
        assert!(restored.ready(4).unwrap().manual.is_empty());
        restored.recover(5);
        assert_eq!(restored.history.len(), 1);
    }

    #[test]
    fn partial_save_preserves_queue_and_malformed_state_is_rejected() {
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let name = "board.json";
        let mut board = Board::default();
        board.reconcile(vec![repo("a", "1")], 1);
        board.reconcile(vec![repo("a", "2")], 2);
        replace_file(dir, name, |f| {
            serde_json::to_writer(f, &board).map_err(|e| e.to_string())
        })
        .unwrap();
        let result = replace_file(dir, name, |f| {
            f.write_all(b"{").unwrap();
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull).to_string())
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        let mut restored: Board = load_from(dir, name).unwrap();
        assert_eq!(restored.ready(3).unwrap().repo.sha, "2");
        restored.items.get_mut("a").unwrap().attempt = u32::MAX;
        assert!(restored.validate_queue().is_err());
        fs::write(dir.join(name), b"{").unwrap();
        assert!(load_from::<Board>(dir, name).is_err());
        assert_eq!(fs::read(dir.join(name)).unwrap(), b"{");
    }

    #[test]
    fn restart_limits_automatic_retries_and_never_replays_manual_jobs() {
        for manual in ["", "linux", "source", "windows"] {
            let mut b = Board::default();
            b.reconcile(vec![repo("a", "1")], 1);
            b.reconcile(vec![repo("a", "2")], 2);
            b.items.get_mut("a").unwrap().manual = manual.into();
            let mut t = 3;
            for attempt in 0..=3 {
                b.start(b.ready(t).unwrap());
                b.recover(t);
                assert_eq!(b.history.len(), attempt + 1);
                assert_eq!(b.history[0].stage, Stage::Interrupted);
                assert!(!b.history[0].passed);
                if !manual.is_empty() || attempt == 3 {
                    break;
                }
                t += 30 << attempt;
                assert!(b.ready(t - 1).is_none());
            }
            assert!(b.ready(t + 1000).is_none());
        }
    }

    #[test]
    fn restart_retries_then_recovers() {
        let mut b = Board::default();
        b.reconcile(vec![repo("a", "1")], 1);
        b.reconcile(vec![repo("b", "1")], 2);
        b.finish(b.ready(2).unwrap(), Err("offline".into()), 2);
        let mut b: Board = serde_json::from_slice(&serde_json::to_vec(&b).unwrap()).unwrap();
        assert!(b.ready(20).is_none());
        assert!(b.ready(32).is_some());
        b.reconcile(vec![repo("b", "2")], 22);
        assert_eq!(b.ready(22).unwrap().attempt, 0)
    }
    #[test]
    fn stale_selection_cannot_approve_or_cancel_a_different_job() {
        let mut b = Board {
            session: "first".into(),
            ..Board::default()
        };
        b.reconcile(vec![repo("a", "1")], 1);
        let selection = Selection {
            session: b.session.clone(),
            repo: repo("a", "1"),
            queued: 0,
        };
        assert!(selection.validate(&b).is_ok());
        b.session = "second".into();
        assert!(selection.validate(&b).is_err());
        b.session = "first".into();
        b.items.get_mut("a").unwrap().repo.private = false;
        assert!(selection.validate(&b).is_err());
        b.items.get_mut("a").unwrap().repo.private = true;
        b.approve(
            Request {
                repo: repo("a", "1"),
                session: b.session.clone(),
                platform: "linux".into(),
                approved_at: 2,
                workflow_path: None,
            },
            2,
        )
        .unwrap();
        assert!(selection.validate(&b).is_err());
        let mut renamed = repo("a", "1");
        renamed.name = "owner/new".into();
        b.reconcile(vec![renamed], 3);
        assert!(selection.validate(&b).is_err());
        assert!(b.ready(3).is_none());
        assert_eq!(b.history[0].stage, Stage::Skipped);
        assert!(b.items["a"].manual.is_empty());
    }

    #[test]
    fn manual_approval_is_bound_to_session_revision_and_visibility() {
        let mut board = Board {
            session: "current".into(),
            ..Board::default()
        };
        board.reconcile(vec![repo("a", "1")], 1);
        let request = || Request {
            session: "current".into(),
            repo: repo("a", "1"),
            platform: "linux".into(),
            approved_at: 5,
            workflow_path: None,
        };
        let mut changed = request();
        changed.repo.private = false;
        assert!(board.approve(changed, 6).is_err());
        let mut moved = request();
        moved.repo.name = "other/a".into();
        assert!(board.approve(moved, 6).is_err());
        let mut stale = request();
        stale.repo.sha = "2".into();
        assert!(board.approve(stale, 6).is_err());
        assert!(board.approve(request(), 4).is_err());
        assert!(board.approve(request(), 905).is_err());
        board.approve(request(), 6).unwrap();
        assert!(board.approve(request(), 7).is_err());
        assert!(!board.expire_approvals(904));
        assert!(board.expire_approvals(905));
        assert_eq!(board.history[0].stage, Stage::Skipped);
        assert!(board.ready(905).is_none());
        board
            .approve(
                Request {
                    approved_at: 906,
                    ..request()
                },
                906,
            )
            .unwrap();
        board.recover(907);
        assert!(board.ready(907).is_none());
        board.session = "new".into();
        assert!(board
            .approve(
                Request {
                    approved_at: 906,
                    ..request()
                },
                907
            )
            .is_err());
    }

    #[test]
    fn trust_is_revision_specific() {
        let mut b = Board::default();
        b.reconcile(vec![repo("a", "1")], 1);
        let i = b.items.get_mut("a").unwrap();
        i.queued = 2;
        i.manual = "windows".into();
        b.reconcile(vec![repo("a", "2")], 3);
        assert!(b.ready(3).unwrap().manual.is_empty());
        b.reconcile(vec![repo("a", "1")], 4);
        assert!(b.ready(4).is_none());
    }

    #[test]
    fn legacy_config_without_limits_defaults_safely_and_round_trips() {
        let legacy_json = r#"{"scope":"octo","level":0,"identity":"12345"}"#;
        let legacy: Config = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.scope, "octo");
        assert_eq!(legacy.level, 0);
        assert!(matches!(legacy.trust, Trust::Safe));
        assert!(legacy.limits.is_none());

        let legacy_with_trust =
            r#"{"scope":"octo","level":1,"trust":{"mode":"safe"},"identity":"12345"}"#;
        let parsed: Config = serde_json::from_str(legacy_with_trust).unwrap();
        assert!(matches!(parsed.trust, Trust::Safe));
        assert!(parsed.limits.is_none());

        let custom_limits = crate::workflow::limits::ResourceLimits {
            cpu_cores: 4,
            memory_mib: 8192,
            timeout_secs: 1800,
            tasks_max: 512,
        };
        let with_limits = Config {
            scope: "octo".into(),
            level: 2,
            trust: Trust::Safe,
            limits: Some(custom_limits.clone()),
            identity: "12345".into(),
        };
        let encoded = serde_json::to_string(&with_limits).unwrap();
        let decoded: Config = serde_json::from_str(&encoded).unwrap();
        assert!(matches!(decoded.trust, Trust::Safe));
        assert_eq!(decoded.limits, Some(custom_limits));
    }

    #[test]
    fn state_dir_env_override_honored_and_empty_falls_back() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("PRIISM_STATE_DIR");

        std::env::remove_var("PRIISM_STATE_DIR");
        let default_root = root();

        std::env::set_var("PRIISM_STATE_DIR", "");
        assert_eq!(root(), default_root);

        let override_dir = tempfile::tempdir().unwrap();
        std::env::set_var("PRIISM_STATE_DIR", override_dir.path());
        assert_eq!(root(), override_dir.path());

        match prev {
            Some(v) => std::env::set_var("PRIISM_STATE_DIR", v),
            None => std::env::remove_var("PRIISM_STATE_DIR"),
        }
    }

    #[test]
    fn legacy_board_without_local_snapshot_or_workflow_deserializes() {
        let legacy_json = r#"{
            "identity": "123",
            "scope": "octo",
            "items": {
                "a": {
                    "repo": {"id": "a", "name": "octo/a", "sha": "abc", "private": false},
                    "done": "abc",
                    "queued": 0,
                    "retry": 0,
                    "attempt": 0,
                    "manual": ""
                }
            },
            "history": [{
                "name": "octo/a",
                "platform": "Linux",
                "sha": "abc",
                "passed": true,
                "log": "ok",
                "time": 10
            }],
            "last": 10,
            "error": "",
            "active": "",
            "next": 0
        }"#;
        let board: Board = serde_json::from_str(legacy_json).unwrap();
        assert!(board.items["a"].local_snapshot.is_none());
        assert!(board.history[0].workflow.is_none());
        assert_eq!(board.history[0].stage, Stage::Unknown);

        // Optional fields are omitted when None for backwards compatibility.
        let encoded = serde_json::to_value(&board).unwrap();
        assert!(encoded["items"]["a"].get("local_snapshot").is_none());
        assert!(encoded["history"][0].get("workflow").is_none());

        // Stage::Workflow serializes as "workflow".
        let stage_val = serde_json::to_value(Stage::Workflow).unwrap();
        assert_eq!(stage_val, serde_json::json!("workflow"));
        assert_eq!(
            serde_json::from_value::<Stage>(stage_val).unwrap(),
            Stage::Workflow
        );
    }

    #[test]
    fn local_snapshot_enqueue_and_approval_honor_session_revision_and_expiry() {
        let mut board = Board {
            session: "s1".into(),
            ..Board::default()
        };
        let snap = |rev: &str, allow_network_prep: bool| LocalSnapshotRef {
            repo_path: "/tmp/example-repo".into(),
            revision: rev.into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            cache_dir: None,
            allow_network_prep,
            allow_unsandboxed: false,
            limits: None,
            selected_jobs: None,
            browser: None,
            artifacts_dir: None,
            host_adapters: BTreeMap::new(),
        };

        let r1 = board
            .enqueue_local_snapshot(snap("aaa", false), 100)
            .unwrap();
        assert!(board.items[&r1.id].manual.is_empty());
        assert_eq!(board.items[&r1.id].approved_at, 0);

        // Wrong session, future timestamp, expired timestamp, wrong revision rejected.
        assert!(board
            .approve_local_snapshot("wrong", &r1, 100, 101)
            .is_err());
        assert!(board.approve_local_snapshot("s1", &r1, 200, 101).is_err());
        assert!(board
            .approve_local_snapshot("s1", &r1, 100, 100 + APPROVAL_LIFETIME)
            .is_err());
        let mut wrong_sha = r1.clone();
        wrong_sha.sha = "bbb".into();
        assert!(board
            .approve_local_snapshot("s1", &wrong_sha, 100, 101)
            .is_err());

        // Valid approval succeeds and duplicate approval is rejected.
        board.approve_local_snapshot("s1", &r1, 100, 101).unwrap();
        assert_eq!(board.items[&r1.id].manual, "linux");
        assert!(board.approve_local_snapshot("s1", &r1, 102, 103).is_err());

        // Re-enqueueing with a different revision or network setting clears prior approval.
        let r2 = board
            .enqueue_local_snapshot(snap("aaa", true), 110)
            .unwrap();
        assert!(board.items[&r2.id].manual.is_empty());
        assert_eq!(board.items[&r2.id].approved_at, 0);

        let r3 = board
            .enqueue_local_snapshot(snap("bbb", true), 120)
            .unwrap();
        board.approve_local_snapshot("s1", &r3, 120, 121).unwrap();
        assert!(board.expire_approvals(120 + APPROVAL_LIFETIME));
        assert_eq!(board.history[0].stage, Stage::Skipped);
        assert!(board.items[&r3.id].manual.is_empty());
    }

    #[test]
    fn board_record_delivery_deduplicates_persists_and_survives_recover() {
        let mut board = Board::default();
        assert!(!board.record_delivery("", 10));
        assert!(board.record_delivery("del-1", 100));
        assert!(!board.record_delivery("del-1", 101));
        assert!(board.record_delivery("del-2", 102));

        let mut restored: Board =
            serde_json::from_slice(&serde_json::to_vec(&board).unwrap()).unwrap();
        restored.recover(200);
        assert!(!restored.record_delivery("del-1", 201));
        assert!(!restored.record_delivery("del-2", 202));
        assert!(restored.record_delivery("del-3", 203));

        let dir = tempfile::tempdir().unwrap();
        assert!(record_delivery_in_board(dir.path(), "evt-a", 1000).unwrap());
        assert!(!record_delivery_in_board(dir.path(), "evt-a", 1001).unwrap());
        assert!(record_delivery_in_board(dir.path(), "evt-b", 1002).unwrap());
    }

    #[test]
    fn board_record_delivery_caps_at_256_most_recent() {
        let mut board = Board::default();
        for i in 1..=260u64 {
            assert!(board.record_delivery(&format!("del-{i}"), i));
        }
        assert_eq!(board.seen_deliveries.len(), MAX_SEEN_DELIVERIES);
        for evicted in 1..=4 {
            assert!(!board
                .seen_deliveries
                .contains_key(&format!("del-{evicted}")));
        }
        for retained in 5..=260 {
            assert!(board
                .seen_deliveries
                .contains_key(&format!("del-{retained}")));
        }
        // Existing entry stays rejected; evicted entry is treated as new again.
        assert!(!board.record_delivery("del-260", 999));
        assert!(board.record_delivery("del-1", 1000));
        assert_eq!(board.seen_deliveries.len(), MAX_SEEN_DELIVERIES);
        assert!(!board.seen_deliveries.contains_key("del-5"));
    }

    #[test]
    fn legacy_board_without_seen_deliveries_deserializes() {
        let legacy_json = r#"{
            "identity": "123",
            "scope": "octo",
            "items": {},
            "history": [],
            "last": 10,
            "error": "",
            "active": "",
            "next": 0
        }"#;
        let mut board: Board = serde_json::from_str(legacy_json).unwrap();
        assert!(board.seen_deliveries.is_empty());
        assert!(board.record_delivery("legacy-del-1", 50));
        assert!(!board.record_delivery("legacy-del-1", 51));
    }

    #[test]
    fn request_workflow_path_validates_and_clears_on_finish_cancel_expire_reconcile() {
        let mut board = Board {
            session: "sess-1".into(),
            ..Board::default()
        };
        board.reconcile(vec![repo("a", "sha1")], 1);

        // Traversal path is rejected.
        let bad_req = Request {
            session: "sess-1".into(),
            repo: repo("a", "sha1"),
            platform: "linux".into(),
            approved_at: 10,
            workflow_path: Some("../evil.yml".into()),
        };
        assert!(board.approve(bad_req, 10).is_err());

        // Valid path is stored on item and cleared on finish.
        let ok_req = Request {
            session: "sess-1".into(),
            repo: repo("a", "sha1"),
            platform: "linux".into(),
            approved_at: 10,
            workflow_path: Some(".github/workflows/ci.yml".into()),
        };
        board.approve(ok_req, 10).unwrap();
        assert_eq!(
            board.items["a"].workflow_path.as_deref(),
            Some(".github/workflows/ci.yml")
        );
        let item = board.ready(10).unwrap();
        board.start(item.clone());
        board.finish(
            item,
            Ok(Run {
                sha: "sha1".into(),
                stage: Stage::Workflow,
                passed: true,
                log: "ok".into(),
                workflow: None,
            }),
            15,
        );
        assert!(board.items["a"].workflow_path.is_none());

        // Reconcile clears workflow_path when sha changes.
        let req2 = Request {
            session: "sess-1".into(),
            repo: repo("a", "sha1"),
            platform: "linux".into(),
            approved_at: 20,
            workflow_path: Some(".github/workflows/lint.yml".into()),
        };
        board.approve(req2, 20).unwrap();
        board.reconcile(vec![repo("a", "sha2")], 25);
        assert!(board.items["a"].workflow_path.is_none());

        // Expire clears workflow_path.
        board.items.get_mut("a").unwrap().queued = 0;
        let req3 = Request {
            session: "sess-1".into(),
            repo: repo("a", "sha2"),
            platform: "linux".into(),
            approved_at: 30,
            workflow_path: Some(".github/workflows/build.yml".into()),
        };
        board.approve(req3, 30).unwrap();
        assert!(board.expire_approvals(30 + APPROVAL_LIFETIME));
        assert!(board.items["a"].workflow_path.is_none());

        // Cancel clears workflow_path.
        board.reconcile(vec![repo("a", "sha3")], 2000);
        board.items.get_mut("a").unwrap().queued = 0;
        let req4 = Request {
            session: "sess-1".into(),
            repo: repo("a", "sha3"),
            platform: "linux".into(),
            approved_at: 2000,
            workflow_path: Some(".github/workflows/deploy.yml".into()),
        };
        board.approve(req4, 2000).unwrap();
        board
            .approve(
                Request {
                    session: "sess-1".into(),
                    repo: repo("a", "sha3"),
                    platform: "cancel".into(),
                    approved_at: 2000,
                    workflow_path: None,
                },
                2001,
            )
            .unwrap();
        assert!(board.items["a"].workflow_path.is_none());
    }
}
