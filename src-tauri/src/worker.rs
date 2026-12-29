use super::*;
use crate::workflow::events::WorkflowEvent;
use crate::workflow::exec::{
    execute_workflow_plan_for_event_with_progress, format_run_text, ActiveRunProgress,
    ExecOptions, ProgressSink, StepRunner, ACTIVE_PROGRESS_FILE,
};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::snapshot::SnapshotRequest;
#[cfg(test)]
use crate::workflow::snapshot::DEFAULT_WORKFLOW_PATH;
use std::thread::{self, JoinHandle};

pub(super) struct FileProgressSink {
    dir: PathBuf,
}

impl FileProgressSink {
    pub(super) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> PathBuf {
        self.dir.join(ACTIVE_PROGRESS_FILE)
    }

    pub(super) fn clear(&self) {
        let _ = clear_active_progress(&self.dir);
    }
}

impl ProgressSink for FileProgressSink {
    fn on_update(&self, snapshot: &ActiveRunProgress) {
        let _ = replace_file(&self.dir, ACTIVE_PROGRESS_FILE, |file| {
            serde_json::to_writer(file, snapshot).map_err(|e| e.to_string())
        });
    }
}

pub(super) fn clear_active_progress(state_dir: &std::path::Path) -> std::io::Result<()> {
    match fs::remove_file(state_dir.join(ACTIVE_PROGRESS_FILE)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

struct ClearProgressGuard<'a>(&'a FileProgressSink);

impl Drop for ClearProgressGuard<'_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

fn runs_project_code(item: &Item, config: &Config) -> bool {
    matches!(item.manual.as_str(), "linux" | "workflow")
        || (item.manual.is_empty() && config.trust.allows(&item.repo))
}

fn execute_workflow_request(
    req: &SnapshotRequest,
    scope: &str,
    sha: &str,
    cache_root: PathBuf,
    limits: ResourceLimits,
    allow_network_prep: bool,
    allow_unsandboxed: bool,
    selected_jobs: Option<Vec<String>>,
    browser: crate::workflow::browser::BrowserProfileConfig,
    artifacts_dir: Option<PathBuf>,
    host_registry: crate::isolation::hosts::HostRegistry,
    event: Option<&WorkflowEvent>,
    step_runner: &dyn StepRunner,
    progress: Option<&dyn ProgressSink>,
) -> Result<Run> {
    if let Err(e) = limits.validate() {
        return Ok(Run {
            sha: sha.into(),
            stage: Stage::Setup,
            passed: false,
            log: e,
            workflow: None,
        });
    }
    let plan = match crate::workflow::plan_from_snapshot(req) {
        Ok(plan) => plan,
        Err(e) => {
            return Ok(Run {
                sha: sha.into(),
                stage: Stage::Setup,
                passed: false,
                log: e,
                workflow: None,
            });
        }
    };
    let selected_jobs = selected_jobs.or_else(|| plan.default_job_selection());
    if let Some(selected) = selected_jobs.as_deref() {
        let mut errors = Vec::new();
        if selected.is_empty() {
            errors.push("No jobs selected for execution.".to_owned());
        } else {
            for id in selected {
                match plan.jobs.iter().find(|j| j.id == *id) {
                    Some(job) if job.launchable => {}
                    Some(job) => {
                        errors.push(format!("Selected job '{}' is not launchable.", job.id))
                    }
                    None => errors.push(format!("Unknown selected job '{id}'.")),
                }
            }
        }
        if !errors.is_empty() {
            let diag = crate::workflow::render::format_plan_text(&plan);
            return Ok(Run {
                sha: sha.into(),
                stage: Stage::Setup,
                passed: false,
                log: format!("{}\n{diag}", errors.join("\n")),
                workflow: None,
            });
        }
    } else if !plan.launchable {
        let diag = crate::workflow::render::format_plan_text(&plan);
        return Ok(Run {
            sha: sha.into(),
            stage: Stage::Setup,
            passed: false,
            log: format!("Workflow is not launchable.\n{diag}"),
            workflow: None,
        });
    }
    let options = ExecOptions {
        allow_network_prep,
        allow_unsandboxed,
        limits,
        cache_root,
        selected_jobs,
        browser,
        artifacts_dir,
        host_registry,
    };
    let owned_default;
    let effective_event = match event {
        Some(ev) => ev,
        None => {
            owned_default = WorkflowEvent {
                event: crate::workflow::events::EventKind::Push,
                sha: sha.to_owned(),
                ..WorkflowEvent::default()
            };
            &owned_default
        }
    };
    let result = execute_workflow_plan_for_event_with_progress(
        &plan,
        req,
        scope,
        effective_event,
        &options,
        step_runner,
        progress,
    );
    let log = format_run_text(&result);
    let passed = result.passed;
    let revision = result.revision.clone();
    Ok(Run {
        sha: revision,
        stage: Stage::Workflow,
        passed,
        log,
        workflow: Some(result),
    })
}

/// The jobs this computer can finish: target-OS jobs that wait for nothing else.
fn host_runnable_jobs(
    plan: &crate::workflow::WorkflowPlan,
    target_os: crate::workflow::HostOs,
) -> Vec<String> {
    crate::workflow::toolchain::host_runnable_jobs(plan, target_os)
}

/// Whether a push of `event` starts this workflow. The files a push changed are not
/// known here, so path filters are ignored: running too often is safer than not at all.
fn starts_on_push(plan: &crate::workflow::WorkflowPlan, event: &WorkflowEvent) -> bool {
    use crate::workflow::{events, TriggerSpec};
    let mut plan = plan.clone();
    for trigger in &mut plan.triggers {
        if let TriggerSpec::Push(filters) = trigger {
            filters.paths.clear();
            filters.paths_ignore.clear();
        }
    }
    matches!(
        events::match_workflow_event(&plan, event),
        events::TriggerMatchOutcome::Matched { .. }
    )
}

struct ArchiveAutoRunPolicy {
    target_os: crate::workflow::HostOs,
    host_label: &'static str, // "Linux" | "Windows"
    allow_network_prep: bool, // false on Linux (offline-first), true on Windows (jailed internet)
    allow_unsandboxed: bool,  // false for automatic runs
}

/// Runs the target-OS jobs of every workflow that a push to `branch` starts. A
/// repository without any gets the fallback source check, and the result says why.
fn run_trusted_archive_workflows(
    item: &Item,
    config: &Config,
    archive: &std::path::Path,
    branch: &str,
    workflow_paths: &[String],
    policy: ArchiveAutoRunPolicy,
    step_runner: &dyn StepRunner,
    fallback_source_check: impl FnOnce(&std::path::Path) -> Result<(Stage, bool, String)>,
) -> Result<Run> {
    let event = WorkflowEvent {
        repository: item.repo.name.clone(),
        sha: item.repo.sha.clone(),
        ref_name: format!("refs/heads/{branch}"),
        ..WorkflowEvent::default()
    };
    let explicit_pick = item
        .workflow_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let target_paths: Vec<String> = if let Some(picked) = explicit_pick {
        crate::workflow::snapshot::validate_direct_workflow_path(picked)?;
        if !workflow_paths.iter().any(|p| p == picked) {
            return Err(format!("Workflow '{picked}' was not found in this commit."));
        }
        vec![picked.to_owned()]
    } else {
        workflow_paths.to_vec()
    };
    let mut notes = Vec::new();
    let mut runs = Vec::new();
    for path in &target_paths {
        let req = SnapshotRequest::Archive {
            archive_path: archive.to_string_lossy().into_owned(),
            workflow_path: path.clone(),
        };
        let plan = crate::workflow::plan_from_snapshot(&req)?;
        // A file that could not be read at all has no jobs. Running it reports why.
        let unreadable = plan.jobs.is_empty() && !plan.launchable;
        if explicit_pick.is_none() && !unreadable && !starts_on_push(&plan, &event) {
            notes.push(format!("{path}: a push to {branch} does not start it."));
            continue;
        }
        let jobs = host_runnable_jobs(&plan, policy.target_os);
        if !unreadable && jobs.is_empty() {
            if explicit_pick.is_some() {
                return Err(format!(
                    "Workflow '{path}' has no job that can run on {} by itself.",
                    policy.host_label
                ));
            }
            notes.push(format!(
                "{path}: no job can run on {} by itself.",
                policy.host_label
            ));
            continue;
        }
        let sink = FileProgressSink::new(root());
        let _clear = ClearProgressGuard(&sink);
        let run = execute_workflow_request(
            &req,
            &item.repo.name,
            &item.repo.sha,
            root().join("workflow-cache"),
            config
                .limits
                .clone()
                .unwrap_or_else(|| ResourceLimits::from_workflow_level(config.level)),
            policy.allow_network_prep,
            policy.allow_unsandboxed,
            Some(jobs),
            crate::workflow::browser::BrowserProfileConfig::default(),
            None,
            crate::isolation::hosts::HostRegistry::default(),
            Some(&event),
            step_runner,
            Some(&sink),
        )?;
        runs.push((path.clone(), run));
    }
    if runs.is_empty() {
        if notes.is_empty() {
            notes.push("No workflows in this commit.".to_owned());
        }
        let (stage, passed, log) = fallback_source_check(archive)?;
        return Ok(Run {
            sha: item.repo.sha.clone(),
            stage,
            passed,
            log: format!("{}\n{log}", notes.join("\n")),
            workflow: None,
        });
    }
    let mut run = join_runs(runs);
    if !notes.is_empty() {
        run.log = format!(
            "{}\n\nNot run here:\n{}\n",
            run.log.trim_end(),
            notes.join("\n")
        );
    }
    Ok(run)
}

/// Runs the Windows jobs of every workflow that a push to `branch` starts. A
/// repository without any gets the source check, and the result says why.
#[cfg(windows)]
fn run_trusted_windows_archive(
    item: &Item,
    config: &Config,
    archive: &std::path::Path,
    branch: &str,
    step_runner: &dyn StepRunner,
) -> Result<Run> {
    let workflow_paths = crate::workflow::snapshot::archive_workflow_paths(archive)?;
    run_trusted_archive_workflows(
        item,
        config,
        archive,
        branch,
        &workflow_paths,
        ArchiveAutoRunPolicy {
            target_os: crate::workflow::HostOs::Windows,
            host_label: "Windows",
            // Nobody is watching these jobs, so they always run in the jail. They get
            // the internet because most of them download their packages.
            allow_network_prep: true,
            allow_unsandboxed: false,
        },
        step_runner,
        |archive| {
            let checked = crate::source::check(fs::File::open(archive).map_err(err)?);
            let (passed, log) = match checked {
                Ok(log) => (true, log),
                Err(log) => (false, log),
            };
            Ok((Stage::Source, passed, log))
        },
    )
}

/// Several workflows of one commit as one result. It passes only if all of them did.
fn join_runs(mut runs: Vec<(String, Run)>) -> Run {
    if runs.len() == 1 {
        return runs.remove(0).1;
    }
    // Problems first, because long logs are cut at the end.
    runs.sort_by_key(|(_, run)| run.passed);
    let mut whole: Option<Run> = None;
    for (path, mut run) in runs {
        run.log = format!("== {path} ==\n{}", run.log);
        let file = path.rsplit('/').next().unwrap_or(&path);
        for job in run.workflow.iter_mut().flat_map(|w| &mut w.jobs) {
            job.job_id = format!("{file}: {}", job.job_id);
        }
        let Some(all) = &mut whole else {
            whole = Some(run);
            continue;
        };
        all.passed &= run.passed;
        all.log = format!("{}\n\n{}", all.log.trim_end(), run.log);
        match (&mut all.workflow, run.workflow) {
            (Some(shown), Some(next)) => {
                shown.workflow_name = None;
                shown.workflow_path = format!("{}, {}", shown.workflow_path, next.workflow_path);
                shown.passed &= next.passed;
                shown.failure_kind = shown.failure_kind.or(next.failure_kind);
                shown.elapsed_ms += next.elapsed_ms;
                shown.artifacts.extend(next.artifacts);
                shown.jobs.extend(next.jobs);
            }
            (None, Some(next)) => {
                all.stage = run.stage;
                all.workflow = Some(next);
            }
            _ => {}
        }
        if let Some(shown) = &mut all.workflow {
            shown.passed &= all.passed;
        }
    }
    whole.expect("at least one workflow ran")
}

#[cfg(any(target_os = "linux", windows))]
fn download_repo_archive(repo: &str, sha: &str, dest: &std::path::Path) -> Result<()> {
    let file = fs::File::create(dest).map_err(err)?;
    github::download(
        &[&format!("repos/{repo}/tarball/{sha}")],
        90,
        128 << 20,
        file,
    )?;
    Ok(())
}

#[cfg(any(target_os = "linux", windows))]
fn fetch_default_branch(repo: &str) -> Result<String> {
    let about = github::api(&[&format!("repos/{repo}")], 30)?;
    let about: serde_json::Value = serde_json::from_slice(&about).map_err(|e| e.to_string())?;
    about["default_branch"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "GitHub did not name the default branch".into())
}

#[cfg(target_os = "linux")]
fn run_trusted_linux_archive_with(
    item: &Item,
    config: &Config,
    archive: &std::path::Path,
    default_branch: impl FnOnce(&str) -> Result<String>,
    sandbox_fn: impl FnOnce(&std::path::Path, usize, bool) -> Result<(Stage, bool, String)>,
    step_runner: &dyn StepRunner,
) -> Result<Run> {
    let inspection = crate::workflow::snapshot::inspect_archive(archive)?;
    let explicit_pick = item
        .workflow_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if explicit_pick.is_none() && inspection.has_priism_script {
        let (stage, passed, log) = sandbox_fn(archive, config.level, true)?;
        return Ok(Run {
            sha: item.repo.sha.clone(),
            stage,
            passed,
            log,
            workflow: None,
        });
    }
    if explicit_pick.is_none() && inspection.workflow_paths.is_empty() {
        let (stage, passed, log) = sandbox_fn(archive, config.level, false)?;
        return Ok(Run {
            sha: item.repo.sha.clone(),
            stage,
            passed,
            log: format!("No workflows in this commit.\n{log}"),
            workflow: None,
        });
    }
    let branch = default_branch(&item.repo.name)?;
    run_trusted_archive_workflows(
        item,
        config,
        archive,
        &branch,
        &inspection.workflow_paths,
        ArchiveAutoRunPolicy {
            target_os: crate::workflow::HostOs::Linux,
            host_label: "Linux",
            allow_network_prep: false,
            allow_unsandboxed: false,
        },
        step_runner,
        |a| sandbox_fn(a, config.level, false),
    )
}

#[cfg(target_os = "linux")]
fn run_trusted_linux_archive(
    item: &Item,
    config: &Config,
    step_runner: &dyn StepRunner,
) -> Result<Run> {
    if !valid(&item.repo.name)
        || config.level > 2
        || item.repo.sha.len() != 40
        || !item.repo.sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Invalid job".into());
    }
    let tmp = tempfile::tempdir().map_err(err)?;
    let archive = tmp.path().join("source.tar.gz");
    download_repo_archive(&item.repo.name, &item.repo.sha, &archive)?;
    run_trusted_linux_archive_with(
        item,
        config,
        &archive,
        fetch_default_branch,
        sandbox,
        step_runner,
    )
}

fn execute_item_with_runner(
    item: Item,
    config: Config,
    step_runner: &dyn StepRunner,
) -> Result<Run> {
    if let Some(snapshot) = &item.local_snapshot {
        if item.manual == "windows" {
            return Err("Windows adapter is not supported for local workflow snapshots.".into());
        }
        if !runs_project_code(&item, &config) {
            return Ok(Run {
                sha: item.repo.sha,
                stage: Stage::Skipped,
                passed: false,
                log: "Refusing to execute local workflow under safe trust mode. Explicit revision approval (--approve) is required.".into(),
                workflow: None,
            });
        }
        let req = SnapshotRequest::GitCommit {
            repo_path: snapshot.repo_path.clone(),
            revision: snapshot.revision.clone(),
            workflow_path: snapshot.workflow_path.clone(),
        };
        let cache_root = snapshot
            .cache_dir
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root().join("workflow-cache"));
        let limits = snapshot
            .limits
            .clone()
            .or_else(|| config.limits.clone())
            .unwrap_or_else(|| ResourceLimits::from_workflow_level(config.level));
        let artifacts_dir = snapshot
            .artifacts_dir
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let remote_adapters = snapshot
            .host_adapters
            .iter()
            .map(|(os, path)| (os.clone(), PathBuf::from(path)))
            .collect();
        let host_registry = crate::isolation::hosts::HostRegistry::with_local_os(
            crate::isolation::hosts::HostRegistry::local_os(),
            remote_adapters,
        );
        let sink = FileProgressSink::new(root());
        let _clear = ClearProgressGuard(&sink);
        return execute_workflow_request(
            &req,
            &item.repo.name,
            &snapshot.revision,
            cache_root,
            limits,
            snapshot.allow_network_prep,
            snapshot.allow_unsandboxed,
            snapshot.selected_jobs.clone(),
            snapshot.browser.clone().unwrap_or_default(),
            artifacts_dir,
            host_registry,
            None,
            step_runner,
            Some(&sink),
        );
    }

    let script = runs_project_code(&item, &config);
    let guest = (item.manual == "windows").then(windows);
    #[cfg(target_os = "linux")]
    if script && guest.is_none() {
        return run_trusted_linux_archive(&item, &config, step_runner);
    }
    #[cfg(windows)]
    if script {
        let tmp = tempfile::tempdir().map_err(err)?;
        let archive = tmp.path().join("source.tar.gz");
        download_repo_archive(&item.repo.name, &item.repo.sha, &archive)?;
        let branch = fetch_default_branch(&item.repo.name)?;
        return run_trusted_windows_archive(&item, &config, &archive, &branch, step_runner);
    }
    let _ = step_runner;
    run_at(&item.repo.name, &item.repo.sha, config.level, script, guest)
}

fn execute_item(item: Item, config: Config) -> Result<Run> {
    let runner = crate::isolation::default_step_runner();
    execute_item_with_runner(item, config, runner.as_ref())
}

pub fn run_one_ready_job(config: &Config) -> Result<Option<Record>> {
    let runner = crate::isolation::default_step_runner();
    run_one_ready_job_with_runner(config, runner.as_ref())
}

fn run_one_ready_job_with_runner(
    config: &Config,
    step_runner: &dyn StepRunner,
) -> Result<Option<Record>> {
    let mut board = read_board(config)?;
    let timestamp = now();
    if board.expire_approvals(timestamp) {
        save("board.json", &board)?;
    }
    let Some(item) = board.ready(timestamp) else {
        return Ok(None);
    };
    let Some(slot) = job_slot()? else {
        return Err("Another job is running. Wait for it to finish.".into());
    };
    board.start(item.clone());
    save("board.json", &board)?;
    let result = {
        let _slot = slot;
        execute_item_with_runner(item, config.clone(), step_runner)
    };
    let active = board.running.take().ok_or("Missing active job")?;
    board.finish(active, result, now());
    save("board.json", &board)?;
    Ok(board.history.first().cloned())
}

pub(super) fn run() -> Result<()> {
    let lock = fs::File::create(root().join("worker.lock")).map_err(err)?;
    lock.try_lock()
        .map_err(|e| format!("Cannot acquire worker lock: {e}"))?;
    let mut c: Config = load("config.json")?;
    let mut b = read_board(&c)?;
    b.recover(now());
    // A new session invalidates request files left by an earlier worker.
    let marker = tempfile::NamedTempFile::new_in(root()).map_err(err)?;
    b.session = marker
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    save("board.json", &b)?;
    let mut failures = 0u32;
    let mut job: Option<JoinHandle<Result<Run>>> = None;
    loop {
        #[cfg(not(target_os = "linux"))]
        if service::stop_requested() && job.is_none() {
            return Ok(());
        }
        if job.as_ref().is_some_and(JoinHandle::is_finished) {
            let result = job
                .take()
                .unwrap()
                .join()
                .map_err(|_| "Job thread stopped")?;
            let item = b.running.take().ok_or("Missing active job")?;
            b.finish(item, result, now());
            save("board.json", &b)?;
        }
        let mut requests = vec![];
        for f in fs::read_dir(root()).map_err(err)?.flatten() {
            let file = f.file_name().to_string_lossy().into_owned();
            if !file.starts_with("request-") {
                continue;
            }
            if file == "request-all-refresh" {
                b.next = 0;
            } else {
                let bytes = fs::read(f.path()).map_err(err)?;
                let approval = serde_json::from_slice::<Request>(&bytes)
                    .map_err(|_| "Outdated request. Review the revision again.".to_string())
                    .and_then(|request| b.approve(request, now()));
                if let Err(message) = approval {
                    b.approval_notice = message;
                }
            }
            requests.push(f.path());
        }
        if !requests.is_empty() {
            save("board.json", &b)?;
            for path in requests {
                fs::remove_file(path).map_err(err)?
            }
        }
        if now() >= b.next {
            match discover(&c.scope) {
                Ok(scan) if scan.identity == c.identity => {
                    if c.trust.revoke_missing(&scan) {
                        save("config.json", &c)?;
                        b.approval_notice =
                            "Repository access changed. Review trusted repositories.".into();
                    }
                    b.apply_scan(scan, now());
                    failures = 0;
                    b.next = now() + 60
                }
                e => {
                    failures = (failures + 1).min(5);
                    b.error = e
                        .err()
                        .unwrap_or_else(|| "Account changed. Reconnect to continue.".into());
                    b.next = now() + 15 * 2u64.pow(failures)
                }
            }
            save("board.json", &b)?;
        }
        if b.expire_approvals(now()) {
            save("board.json", &b)?;
        }
        #[cfg(not(target_os = "linux"))]
        if service::stop_requested() {
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        if failures == 0 {
            if let Some(item) = b.ready(now()) {
                let Some(slot) = job_slot()? else {
                    thread::sleep(Duration::from_secs(2));
                    continue;
                };
                b.start(item.clone());
                save("board.json", &b)?;
                let config = c.clone();
                job = Some(thread::spawn(move || {
                    let _slot = slot;
                    execute_item(item, config)
                }));
            }
        }
        thread::sleep(Duration::from_secs(2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::exec::{JobSession, ResolvedToolSummary, StepOutcome, StepStatus};
    use crate::workflow::{JobPlan, StepPlan, WorkflowPlan};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingSession {
        step_calls: Arc<AtomicUsize>,
    }

    impl JobSession for CountingSession {
        fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
            Vec::new()
        }

        fn run_step(
            &mut self,
            _job: &JobPlan,
            _step: &StepPlan,
            _remaining_timeout_secs: u64,
        ) -> StepOutcome {
            self.step_calls.fetch_add(1, Ordering::SeqCst);
            StepOutcome {
                status: StepStatus::Passed,
                exit_code: Some(0),
                failure_kind: None,
                elapsed_ms: 1,
                output: "mock ok".into(),
                truncated: false,
            }
        }
    }

    const HOST_LABEL: &str = if cfg!(windows) {
        "windows-latest"
    } else if cfg!(target_os = "macos") {
        "macos-latest"
    } else {
        "ubuntu-latest"
    };

    struct CountingRunner {
        open_calls: Arc<AtomicUsize>,
        step_calls: Arc<AtomicUsize>,
    }

    impl StepRunner for CountingRunner {
        fn open_job(
            &self,
            _plan: &WorkflowPlan,
            _job: &JobPlan,
            _req: &SnapshotRequest,
            _scope: &str,
            _effective_limits: &ResourceLimits,
            _options: &ExecOptions,
        ) -> std::result::Result<Box<dyn JobSession>, String> {
            self.open_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(CountingSession {
                step_calls: Arc::clone(&self.step_calls),
            }))
        }
    }

    struct EnvGuard {
        prev: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(path: &std::path::Path) -> Self {
            let prev = std::env::var_os("PRIISM_STATE_DIR");
            std::env::set_var("PRIISM_STATE_DIR", path);
            Self { prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(prev) = &self.prev {
                std::env::set_var("PRIISM_STATE_DIR", prev);
            } else {
                std::env::remove_var("PRIISM_STATE_DIR");
            }
        }
    }

    fn init_temp_workflow_repo() -> (tempfile::TempDir, String) {
        workflow_repo("name: CI\non: [push]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n")
    }

    fn workflow_repo(yaml: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let wf_dir = dir.path().join(".github/workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(
            wf_dir.join("ci.yml"),
            yaml.replace("ubuntu-latest", HOST_LABEL),
        )
        .unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        git(&["add", ".github/workflows/ci.yml"]);
        git(&["commit", "-m", "init"]);
        let sha = git(&["rev-parse", "HEAD"]);
        (dir, sha)
    }

    #[test]
    fn queue_trust_gate_job_slot_and_approved_workflow_execution() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let state_dir = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(state_dir.path());
        let (repo_dir, sha) = init_temp_workflow_repo();

        let config = Config {
            scope: "local".into(),
            level: 0,
            trust: Trust::Safe,
            limits: None,
            identity: "local-id".into(),
        };
        let snapshot = LocalSnapshotRef {
            repo_path: repo_dir.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: DEFAULT_WORKFLOW_PATH.into(),
            cache_dir: None,
            allow_network_prep: false,
            allow_unsandboxed: false,
            limits: None,
            selected_jobs: None,
            browser: None,
            artifacts_dir: None,
            host_adapters: BTreeMap::new(),
        };

        let open_calls = Arc::new(AtomicUsize::new(0));
        let step_calls = Arc::new(AtomicUsize::new(0));
        let runner = CountingRunner {
            open_calls: Arc::clone(&open_calls),
            step_calls: Arc::clone(&step_calls),
        };

        // 1. Unapproved under Trust::Safe: zero execution, recorded as Skipped.
        let mut board = Board {
            scope: config.scope.clone(),
            identity: config.identity.clone(),
            session: "sess-1".into(),
            ..Board::default()
        };
        let t = now();
        let repo = board.enqueue_local_snapshot(snapshot.clone(), t).unwrap();
        save("board.json", &board).unwrap();

        let rec = run_one_ready_job_with_runner(&config, &runner)
            .unwrap()
            .unwrap();
        assert_eq!(rec.stage, Stage::Skipped);
        assert!(!rec.passed);
        assert!(rec.workflow.is_none());
        assert!(rec.log.contains("safe trust mode"));
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        assert_eq!(step_calls.load(Ordering::SeqCst), 0);
        assert!(run_one_ready_job_with_runner(&config, &runner)
            .unwrap()
            .is_none());

        // 2. Expired approval rejected before dispatch.
        let mut board = read_board(&config).unwrap();
        board.enqueue_local_snapshot(snapshot.clone(), t).unwrap();
        let item = board.items.get_mut(&repo.id).unwrap();
        item.manual = "linux".into();
        item.approved_at = t.saturating_sub(APPROVAL_LIFETIME + 5);
        save("board.json", &board).unwrap();

        assert!(run_one_ready_job_with_runner(&config, &runner)
            .unwrap()
            .is_none());
        let after_expire = read_board(&config).unwrap();
        assert_eq!(after_expire.history[0].stage, Stage::Skipped);
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);

        // 3. Holding job.lock blocks concurrent dispatch.
        let mut board = read_board(&config).unwrap();
        board.session = "sess-2".into();
        let repo = board.enqueue_local_snapshot(snapshot, t).unwrap();
        board.approve_local_snapshot("sess-2", &repo, t, t).unwrap();
        save("board.json", &board).unwrap();

        let held_lock = job_slot().unwrap().unwrap();
        assert!(run_one_ready_job_with_runner(&config, &runner).is_err());
        assert_eq!(open_calls.load(Ordering::SeqCst), 0);
        drop(held_lock);

        // 4. Approved run executes through Board::ready -> start -> finish -> board.json.
        let rec = run_one_ready_job_with_runner(&config, &runner)
            .unwrap()
            .unwrap();
        assert_eq!(rec.stage, Stage::Workflow);
        assert!(rec.passed);
        assert_eq!(rec.sha, sha);
        assert_eq!(open_calls.load(Ordering::SeqCst), 1);
        assert_eq!(step_calls.load(Ordering::SeqCst), 1);

        let persisted: Board = load("board.json").unwrap();
        assert_eq!(persisted.history[0].stage, Stage::Workflow);
        assert!(persisted.history[0].passed);
        let wf = persisted.history[0].workflow.as_ref().unwrap();
        assert_eq!(wf.revision, sha);
        assert_eq!(wf.jobs.len(), 1);
        assert!(persisted.running.is_none());
        assert!(
            !state_dir.path().join(ACTIVE_PROGRESS_FILE).exists(),
            "active-progress.json must be removed once the run finishes"
        );
    }

    #[test]
    fn file_progress_sink_writes_valid_json_and_clears_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let sink = FileProgressSink::new(dir.path().to_path_buf());
        let (repo, sha) = workflow_repo(&format!(
            "name: Live\non: push\njobs:\n  check:\n    runs-on: {HOST_LABEL}\n    steps:\n      - name: Echo\n        run: echo ok\n"
        ));
        let cache = tempfile::tempdir().unwrap();
        let saw_running_file = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_clone = Arc::clone(&saw_running_file);
        let progress_path = sink.path();

        struct InspectingSession {
            progress_path: PathBuf,
            saw_running_file: Arc<std::sync::atomic::AtomicBool>,
        }
        impl JobSession for InspectingSession {
            fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
                Vec::new()
            }
            fn run_step(
                &mut self,
                _job: &JobPlan,
                _step: &StepPlan,
                _remaining_timeout_secs: u64,
            ) -> StepOutcome {
                let raw = fs::read_to_string(&self.progress_path).unwrap();
                let parsed: ActiveRunProgress = serde_json::from_str(&raw).unwrap();
                assert!(!parsed.finished);
                assert_eq!(
                    parsed.jobs[0].state,
                    crate::workflow::exec::LiveJobState::Running
                );
                assert_eq!(
                    parsed.jobs[0].steps[0].state,
                    crate::workflow::exec::LiveStepState::Running
                );
                self.saw_running_file.store(true, Ordering::SeqCst);
                StepOutcome {
                    status: StepStatus::Passed,
                    exit_code: Some(0),
                    failure_kind: None,
                    elapsed_ms: 2,
                    output: "ok".into(),
                    truncated: false,
                }
            }
        }
        struct InspectingRunner {
            progress_path: PathBuf,
            saw_running_file: Arc<std::sync::atomic::AtomicBool>,
        }
        impl StepRunner for InspectingRunner {
            fn open_job(
                &self,
                _plan: &WorkflowPlan,
                _job: &JobPlan,
                _req: &SnapshotRequest,
                _scope: &str,
                _effective_limits: &ResourceLimits,
                _options: &ExecOptions,
            ) -> std::result::Result<Box<dyn JobSession>, String> {
                Ok(Box::new(InspectingSession {
                    progress_path: self.progress_path.clone(),
                    saw_running_file: Arc::clone(&self.saw_running_file),
                }))
            }
        }

        let runner = InspectingRunner {
            progress_path: progress_path.clone(),
            saw_running_file: saw_clone,
        };
        {
            let _guard = ClearProgressGuard(&sink);
            let run = execute_workflow_request(
                &SnapshotRequest::GitCommit {
                    repo_path: repo.path().to_string_lossy().into_owned(),
                    revision: sha.clone(),
                    workflow_path: DEFAULT_WORKFLOW_PATH.into(),
                },
                "o/r",
                &sha,
                cache.path().to_path_buf(),
                ResourceLimits::workflow_default(),
                false,
                false,
                None,
                Default::default(),
                None,
                Default::default(),
                None,
                &runner,
                Some(&sink),
            )
            .unwrap();
            assert!(run.passed);
            assert!(saw_running_file.load(Ordering::SeqCst));

            let raw = fs::read_to_string(&progress_path).unwrap();
            let final_snapshot: ActiveRunProgress = serde_json::from_str(&raw).unwrap();
            assert!(final_snapshot.finished);
            assert_eq!(final_snapshot.passed, Some(true));
            assert_eq!(
                final_snapshot.jobs[0].steps[0].state,
                crate::workflow::exec::LiveStepState::Passed
            );
        }
        assert!(
            !progress_path.exists(),
            "active-progress.json must be deleted when ClearProgressGuard drops"
        );
    }

    /// GitHub skips the guarded job, so if this machine skipped it too, or ran the
    /// other one, a check would silently vanish or run twice.
    #[test]
    fn a_moved_job_runs_here_and_the_others_do_not() {
        let yaml = format!(
            "on: push\njobs:\n  moved:\n    if: github.event_name == 'push'\n    runs-on: {HOST_LABEL}\n    steps:\n      - run: echo moved\n  hosted:\n    runs-on: {HOST_LABEL}\n    steps:\n      - run: echo hosted\n"
        );
        let run = |yaml: &str| {
            let (repo, sha) = workflow_repo(yaml);
            let cache = tempfile::tempdir().unwrap();
            let runner = CountingRunner {
                open_calls: Arc::default(),
                step_calls: Arc::default(),
            };
            let run = execute_workflow_request(
                &SnapshotRequest::GitCommit {
                    repo_path: repo.path().to_string_lossy().into_owned(),
                    revision: sha.clone(),
                    workflow_path: DEFAULT_WORKFLOW_PATH.into(),
                },
                "o/r",
                &sha,
                cache.path().to_path_buf(),
                ResourceLimits::workflow_default(),
                false,
                false,
                None,
                Default::default(),
                None,
                Default::default(),
                None,
                &runner,
                None,
            )
            .unwrap();
            run.workflow
                .unwrap()
                .jobs
                .into_iter()
                .map(|j| (j.job_id, j.status))
                .collect::<Vec<_>>()
        };
        use crate::workflow::exec::JobStatus::{Passed, Skipped};
        let plan =
            crate::workflow::migration::preview_migration("ci.yml", &yaml, &["moved".into()], &[])
                .unwrap();
        assert_eq!(
            run(&plan.patched_yaml),
            [("moved".to_owned(), Passed), ("hosted".to_owned(), Skipped)]
        );
        assert_eq!(
            run(&yaml),
            [("moved".to_owned(), Passed), ("hosted".to_owned(), Passed)]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_archive_auto_run_parity_and_precedence() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let state_dir = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(state_dir.path());
        let archive = state_dir.path().join("source.tar.gz");

        let pack = |entries: &[(&str, &str)]| {
            let gz = flate2::write::GzEncoder::new(
                fs::File::create(&archive).unwrap(),
                flate2::Compression::fast(),
            );
            let mut tar = tar::Builder::new(gz);
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, data.as_bytes()).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        };

        struct RecordingRunner {
            steps: Arc<std::sync::Mutex<Vec<(String, String, String, bool, bool)>>>,
            fail_job: Option<&'static str>,
        }
        struct RecordingSession {
            job_id: String,
            ref_name: String,
            ref_short: String,
            allow_network_prep: bool,
            allow_unsandboxed: bool,
            steps: Arc<std::sync::Mutex<Vec<(String, String, String, bool, bool)>>>,
            should_fail: bool,
        }
        impl JobSession for RecordingSession {
            fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
                Vec::new()
            }
            fn run_step(
                &mut self,
                _job: &JobPlan,
                _step: &StepPlan,
                _remaining_timeout_secs: u64,
            ) -> StepOutcome {
                self.steps.lock().unwrap().push((
                    self.job_id.clone(),
                    self.ref_name.clone(),
                    self.ref_short.clone(),
                    self.allow_network_prep,
                    self.allow_unsandboxed,
                ));
                if self.should_fail {
                    StepOutcome {
                        status: StepStatus::Failed,
                        exit_code: Some(1),
                        failure_kind: Some(crate::workflow::exec::FailureKind::Project),
                        elapsed_ms: 1,
                        output: "boom".into(),
                        truncated: false,
                    }
                } else {
                    StepOutcome {
                        status: StepStatus::Passed,
                        exit_code: Some(0),
                        failure_kind: None,
                        elapsed_ms: 1,
                        output: "ok".into(),
                        truncated: false,
                    }
                }
            }
        }
        impl StepRunner for RecordingRunner {
            fn open_job(
                &self,
                _plan: &WorkflowPlan,
                job: &JobPlan,
                _req: &SnapshotRequest,
                _scope: &str,
                _effective_limits: &ResourceLimits,
                options: &ExecOptions,
            ) -> std::result::Result<Box<dyn JobSession>, String> {
                let ref_name = job
                    .env
                    .get("PRIISM_TEST_REF")
                    .cloned()
                    .unwrap_or_default();
                let ref_short = job
                    .env
                    .get("PRIISM_TEST_REF_NAME")
                    .cloned()
                    .unwrap_or_default();
                Ok(Box::new(RecordingSession {
                    job_id: job.id.clone(),
                    ref_name,
                    ref_short,
                    allow_network_prep: options.allow_network_prep,
                    allow_unsandboxed: options.allow_unsandboxed,
                    steps: Arc::clone(&self.steps),
                    should_fail: self.fail_job == Some(job.id.as_str()),
                }))
            }
        }

        let item = Item {
            repo: Repo {
                name: "o/r".into(),
                sha: "a".repeat(40),
                ..Repo::default()
            },
            ..Item::default()
        };
        let config = Config::default();

        // 1. priism-actions.sh takes precedence over .github/workflows/* and skips default_branch lookup.
        pack(&[
            ("o-r-abc/priism-actions.sh", "#!/bin/sh\necho hi\n"),
            (
                "o-r-abc/.github/workflows/ci.yml",
                "on: push\njobs:\n  lin:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo no\n",
            ),
        ]);
        let branch_called = std::cell::Cell::new(false);
        let script_called = std::cell::Cell::new(None);
        let runner = RecordingRunner {
            steps: Arc::default(),
            fail_job: None,
        };
        let run = run_trusted_linux_archive_with(
            &item,
            &config,
            &archive,
            |_repo| {
                branch_called.set(true);
                Ok("main".into())
            },
            |_arch, _level, use_script| {
                script_called.set(Some(use_script));
                Ok((Stage::Script, true, "script ran".into()))
            },
            &runner,
        )
        .unwrap();
        assert!(run.passed);
        assert_eq!(run.stage, Stage::Script);
        assert!(!branch_called.get(), "default_branch must not be called when priism-actions.sh exists");
        assert_eq!(script_called.get(), Some(true));
        assert!(runner.steps.lock().unwrap().is_empty());

        // 2. Multi-workflow archive: push-matching check.yml (Linux + Windows + needs:win Linux job),
        //    non-push manual.yml, Windows-only win.yml, and a second passing workflow extra.yaml.
        let check_yml = "on:\n  push:\n    branches: [trunk]\n    paths: [src/**]\njobs:\n  lin:\n    runs-on: ubuntu-latest\n    env:\n      PRIISM_TEST_REF: ${{ github.ref }}\n      PRIISM_TEST_REF_NAME: ${{ github.ref_name }}\n    steps:\n      - run: echo lin\n  win:\n    runs-on: windows-latest\n    steps:\n      - run: echo win\n  after:\n    needs: win\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo after\n";
        let extra_yaml = "on:\n  push:\n    branches: [trunk]\njobs:\n  lint:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo lint\n";
        let manual_yml = "on: workflow_dispatch\njobs:\n  lin:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo manual\n";
        let win_yml = "on: push\njobs:\n  win:\n    runs-on: windows-latest\n    steps:\n      - run: echo win-only\n";
        pack(&[
            ("o-r-abc/.github/workflows/check.yml", check_yml),
            ("o-r-abc/.github/workflows/extra.yaml", extra_yaml),
            ("o-r-abc/.github/workflows/manual.yml", manual_yml),
            ("o-r-abc/.github/workflows/win.yml", win_yml),
        ]);
        let steps = Arc::default();
        let runner = RecordingRunner {
            steps: Arc::clone(&steps),
            fail_job: Some("lint"),
        };
        let run = run_trusted_linux_archive_with(
            &item,
            &config,
            &archive,
            |_repo| Ok("trunk".into()),
            |_arch, _level, _use_script| unreachable!("should run workflows"),
            &runner,
        )
        .unwrap();
        assert!(!run.passed, "failing extra.yaml must fail merged run");
        assert_eq!(run.stage, Stage::Workflow);
        assert!(run.log.contains("manual.yml: a push to trunk does not start it."), "{}", run.log);
        assert!(run.log.contains("win.yml: no job can run on Linux by itself."), "{}", run.log);
        assert!(run.log.contains("Not run here:"), "{}", run.log);
        let recorded = steps.lock().unwrap();
        assert_eq!(recorded.len(), 2, "only lin and lint should execute: {recorded:?}");
        let lin = recorded.iter().find(|r| r.0 == "lin").unwrap();
        assert_eq!(lin.1, "refs/heads/trunk");
        assert_eq!(lin.2, "trunk");
        assert!(!lin.3, "Linux auto-run must have allow_network_prep=false");
        assert!(!lin.4, "Linux auto-run must have allow_unsandboxed=false");
        use crate::workflow::exec::JobStatus::{Failed, Passed, Skipped};
        let jobs = &run.workflow.as_ref().unwrap().jobs;
        let status = |id: &str| jobs.iter().find(|j| j.job_id == id).unwrap().status;
        assert_eq!(status("check.yml: lin"), Passed);
        assert_eq!(status("check.yml: win"), Skipped);
        assert_eq!(status("check.yml: after"), Skipped);
        assert_eq!(status("extra.yaml: lint"), Failed);

        // 3. Archive with only non-Linux and non-push workflows falls back to Stage::Source with skip notes.
        pack(&[
            ("o-r-abc/.github/workflows/manual.yml", manual_yml),
            ("o-r-abc/.github/workflows/win.yml", win_yml),
        ]);
        let runner = RecordingRunner {
            steps: Arc::default(),
            fail_job: None,
        };
        let fallback_script_flag = std::cell::Cell::new(None);
        let run = run_trusted_linux_archive_with(
            &item,
            &config,
            &archive,
            |_repo| Ok("main".into()),
            |_arch, _level, use_script| {
                fallback_script_flag.set(Some(use_script));
                Ok((Stage::Source, true, "source ok".into()))
            },
            &runner,
        )
        .unwrap();
        assert!(run.passed);
        assert_eq!(run.stage, Stage::Source);
        assert_eq!(fallback_script_flag.get(), Some(false));
        assert!(run.log.contains("manual.yml: a push to main does not start it."), "{}", run.log);
        assert!(run.log.contains("win.yml: no job can run on Linux by itself."), "{}", run.log);
        assert!(run.log.contains("source ok"), "{}", run.log);
    }

    #[cfg(windows)]
    #[test]
    fn a_trusted_commit_runs_its_windows_jobs_from_the_project_folder() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let state_dir = tempfile::tempdir().unwrap();
        let _env = EnvGuard::set(state_dir.path());
        let archive = state_dir.path().join("source.tar.gz");
        let manual = "on: workflow_dispatch\njobs:\n  win:\n    runs-on: windows-latest\n    steps:\n      - run: echo by-hand\n";
        let pack = |workflow: &str| {
            let gz = flate2::write::GzEncoder::new(
                fs::File::create(&archive).unwrap(),
                flate2::Compression::fast(),
            );
            let mut tar = tar::Builder::new(gz);
            for (path, data) in [
                ("o-r-abc/.github/workflows/check.yml", workflow),
                ("o-r-abc/.github/workflows/by-hand.yml", manual),
                ("o-r-abc/hello.txt", "from the project"),
                // A folder with the same name as the one GitHub adds.
                ("o-r-abc/o-r-abc/deep.txt", "still here"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, data.as_bytes()).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        };
        let item = Item {
            repo: Repo {
                name: "o/r".into(),
                sha: "a".repeat(40),
                ..Repo::default()
            },
            ..Item::default()
        };
        let runner = crate::isolation::default_step_runner();
        let run = || {
            run_trusted_windows_archive(
                &item,
                &Config::default(),
                &archive,
                "main",
                runner.as_ref(),
            )
            .unwrap()
        };

        let secret = state_dir.path().join("secret.txt");
        fs::write(&secret, "owner-secret").unwrap();
        let read_secret = format!("type \"{}\"", secret.display());
        pack(&"on:\n  push:\n    branches: [main]\n    paths: [src/**]\njobs:\n  lin:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo no\n  win:\n    runs-on: windows-latest\n    steps:\n      - uses: actions/checkout@v4\n      - shell: cmd\n        run: |\n          type hello.txt\n          type o-r-abc\\deep.txt\n          SECRET\n          exit /b 0\n  after:\n    needs: lin\n    runs-on: windows-latest\n    steps:\n      - run: echo no\n".replace("SECRET", &read_secret));
        let result = run();
        assert!(result.passed, "{}", result.log);
        assert_eq!(result.stage, Stage::Workflow);
        assert!(result
            .log
            .contains("by-hand.yml: a push to main does not start it"));
        assert!(result.log.contains("from the project"), "{}", result.log);
        assert!(result.log.contains("still here"), "{}", result.log);
        // Nobody watches these runs, so they must be in the jail.
        assert!(!result.log.contains("owner-secret"), "{}", result.log);
        use crate::workflow::exec::JobStatus::{Passed, Skipped};
        let status = |id: &str| {
            let jobs = &result.workflow.as_ref().unwrap().jobs;
            jobs.iter().find(|j| j.job_id == id).unwrap().status
        };
        assert_eq!(
            [status("lin"), status("win"), status("after")],
            [Skipped, Passed, Skipped]
        );

        // A commit passes only if every workflow does.
        let named = |file: &str, passed| {
            let mut run = result.clone();
            run.passed = passed;
            run.workflow.as_mut().unwrap().passed = passed;
            (format!(".github/workflows/{file}"), run)
        };
        let both = join_runs(vec![named("a.yml", true), named("b.yml", false)]);
        let shown = both.workflow.unwrap();
        assert!(!both.passed && !shown.passed);
        assert!(shown.jobs.iter().any(|job| job.job_id == "a.yml: win"));
        assert!(shown.jobs.iter().any(|job| job.job_id == "b.yml: win"));

        // Nothing here can run on Windows, so it must not read as a passed workflow.
        pack("on: push\njobs:\n  lin:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo no\n");
        let result = run();
        assert_eq!(result.stage, Stage::Source);
        assert!(
            result.log.contains("check.yml: no job can run"),
            "{}",
            result.log
        );
    }
}
