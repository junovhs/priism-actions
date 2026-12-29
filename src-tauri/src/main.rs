// The installed app must not open a console window beside its own.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod desktop_ipc;
mod github;
mod isolation;
mod runner;
#[cfg(any(test, not(target_os = "linux")))]
mod source;
mod usage;
mod workflow;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::{
    io::{Read, Write},
    process::Stdio,
};
type Result<T> = std::result::Result<T, String>;

fn err(e: std::io::Error) -> String {
    e.to_string()
}
fn api(path: &str, filter: &str) -> Result<String> {
    let data = github::api(&[path, "--jq", filter], 30)?;
    Ok(String::from_utf8_lossy(&data).trim().into())
}
#[tauri::command]
async fn account() -> Result<String> {
    api("user", ".login")
}
#[tauri::command]
fn login() -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut terminal = {
        let mut cmd = Command::new("x-terminal-emulator");
        cmd.args(["-e", "gh"]);
        cmd
    };
    #[cfg(windows)]
    let mut terminal = {
        use std::os::windows::process::CommandExt;
        let mut cmd = github::command();
        cmd.creation_flags(0x00000010); // CREATE_NEW_CONSOLE
        cmd
    };
    #[cfg(target_os="macos")]
    Command::new("osascript")
        .args(["-e", r#"tell application "Terminal" to do script "gh auth login --hostname github.com --web --git-protocol https --skip-ssh-key""#])
        .spawn().map_err(err)?;
    #[cfg(not(target_os = "macos"))]
    terminal
        .args([
            "auth",
            "login",
            "--hostname",
            "github.com",
            "--web",
            "--git-protocol",
            "https",
            "--skip-ssh-key",
        ])
        .spawn()
        .map_err(err)?;
    Ok(())
}
/// Opens the official GitHub CLI installer in its own window.
#[tauri::command]
fn install_github_cli() -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("winget")
            .args(["install", "--exact", "--id", "GitHub.cli", "--source", "winget"])
            .creation_flags(0x00000010) // CREATE_NEW_CONSOLE
            .spawn()
            .map_err(|_| "Windows Package Manager was not found. Install GitHub CLI from https://cli.github.com, then try again.".to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    Err("Install GitHub CLI from https://cli.github.com, then try again.".into())
}
fn valid(repo: &str) -> bool {
    let parts: Vec<_> = repo.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|s| {
            !s.is_empty()
                && s.len() <= 100
                && !s.starts_with('-')
                && *s != "."
                && *s != ".."
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}
#[derive(Default, Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Stage {
    #[default]
    Unknown,
    Source,
    Tests,
    Script,
    Workflow,
    Adapter,
    Setup,
    Interrupted,
    Skipped,
    Cancelled,
}

#[derive(Clone, serde::Serialize, Debug)]
struct Run {
    sha: String,
    stage: Stage,
    passed: bool,
    log: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workflow: Option<workflow::exec::WorkflowRunResult>,
}
fn execute(repo: String, level: usize) -> Result<Run> {
    if !valid(&repo) || level > 2 {
        return Err("Use owner/repository and a valid resource limit.".into());
    }
    let _slot =
        runner::job_slot()?.ok_or("Another job is running. Wait for it or queue this check.")?;
    let sha = api(&format!("repos/{repo}/commits/HEAD"), ".sha")?;
    if sha.len() != 40 || !sha.bytes().all(|x| x.is_ascii_hexdigit()) {
        return Err("Missing commit".into());
    }
    run_at(&repo, &sha, level, cfg!(target_os = "linux"), None)
}
fn run_at(
    repo: &str,
    sha: &str,
    level: usize,
    script: bool,
    windows: Option<std::path::PathBuf>,
) -> Result<Run> {
    if !valid(repo) || level > 2 || sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid job".into());
    }
    let tmp = tempfile::tempdir().map_err(err)?;
    let archive = tmp.path().join("source.tar.gz");
    let file = std::fs::File::create(&archive).map_err(err)?;
    github::download(
        &[&format!("repos/{repo}/tarball/{sha}")],
        90,
        128 << 20,
        file,
    )?;
    #[cfg(not(target_os = "linux"))]
    let (stage, passed, log) = {
        if script || windows.is_some() {
            return Err("Project script isolation is unavailable on this host.".into());
        }
        match source::check(std::fs::File::open(&archive).map_err(err)?) {
            Ok(log) => (Stage::Source, true, log),
            Err(log) => (Stage::Source, false, log),
        }
    };
    #[cfg(target_os = "linux")]
    let (stage, passed, log) = if let Some(adapter) = windows {
        let mut cmd = Command::new("timeout");
        cmd.args(["--kill-after=10", "900"])
            .arg(adapter)
            .arg(&archive);
        let (passed, log) = collect(cmd)?;
        (Stage::Adapter, passed, log)
    } else {
        sandbox(&archive, level, script)?
    };
    Ok(Run {
        sha: sha.into(),
        stage,
        passed,
        log,
        workflow: None,
    })
}
#[cfg(target_os = "linux")]
fn sandbox(archive: &std::path::Path, level: usize, script: bool) -> Result<(Stage, bool, String)> {
    let n = [1, 2, 4][level];
    let mut cmd = Command::new("systemd-run");
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        cmd.args(["-p", "PartOf=priism-actions.service"]);
    }
    cmd.args([
        "--user",
        "--pipe",
        "--wait",
        "--quiet",
        "--collect",
        "-p",
        "RuntimeMaxSec=300",
        "-p",
        "TasksMax=128",
        "-p",
        "MemorySwapMax=0",
        "-p",
        &format!("CPUQuota={n}00%"),
        "-p",
        &format!("MemoryMax={n}G"),
        "/usr/bin/bwrap",
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/work",
        "--ro-bind",
    ])
    .arg(archive)
    .args([
        "/input.tgz",
        "--chdir",
        "/work",
        "/bin/sh",
        "-ec",
        include_str!("job.sh"),
        "check",
        if script { "trusted" } else { "builtin" },
    ]);
    let (passed, log) = collect(cmd)?;
    // Only the launcher’s first line identifies the stage. Ignore project output.
    let stage = match log.lines().next() {
        Some("Running priism-actions.sh (tests)") => Stage::Tests,
        Some("Running priism-actions.sh") => Stage::Script,
        Some("Built-in checks only. No project script executed.") => Stage::Source,
        _ if !passed => Stage::Setup,
        _ => Stage::Unknown,
    };
    Ok((stage, passed, log))
}
#[cfg(target_os = "linux")]
fn collect(mut cmd: Command) -> Result<(bool, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(err)?;
    fn drain(stream: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut s = stream;
            let mut b = Vec::new();
            let _ = s.by_ref().take(32768).read_to_end(&mut b);
            let mut rest = std::io::sink();
            if std::io::copy(&mut s, &mut rest).unwrap_or(0) > 0 {
                let _ = writeln!(b, "\n[output truncated]");
            }
            String::from_utf8_lossy(&b).into_owned()
        })
    }
    let out = drain(child.stdout.take().unwrap());
    let errors = drain(child.stderr.take().unwrap());
    let ok = child.wait().map_err(err)?.success();
    Ok((
        ok,
        format!(
            "{}{}",
            out.join().unwrap_or_default(),
            errors.join().unwrap_or_default()
        ),
    ))
}
fn build_snapshot_request(
    source_kind: String,
    path: String,
    revision: Option<String>,
    workflow_path: Option<String>,
) -> Result<workflow::snapshot::SnapshotRequest> {
    let default_wf = || workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned();
    match source_kind.as_str() {
        "git" | "git_snapshot" | "git_commit" => {
            let revision = revision
                .filter(|r| !r.is_empty())
                .ok_or("Missing git revision.")?;
            Ok(workflow::snapshot::SnapshotRequest::GitCommit {
                repo_path: path,
                revision,
                workflow_path: workflow_path.unwrap_or_else(default_wf),
            })
        }
        "archive" => {
            if revision.is_some() {
                return Err("Revision is only supported for git workflow sources.".into());
            }
            Ok(workflow::snapshot::SnapshotRequest::Archive {
                archive_path: path,
                workflow_path: workflow_path.unwrap_or_else(default_wf),
            })
        }
        "file" => {
            if revision.is_some() || workflow_path.is_some() {
                return Err(
                    "Revision and workflow path are not supported for file workflow sources."
                        .into(),
                );
            }
            Ok(workflow::snapshot::SnapshotRequest::File { path })
        }
        _ => Err(format!(
            "Unsupported workflow source kind '{source_kind}'. Use git, archive, or file."
        )),
    }
}

#[tauri::command]
async fn workflow_plan(
    source_kind: String,
    path: String,
    revision: Option<String>,
    workflow_path: Option<String>,
) -> Result<workflow::WorkflowPlan> {
    tauri::async_runtime::spawn_blocking(move || {
        let req = build_snapshot_request(source_kind, path, revision, workflow_path)?;
        workflow::plan_from_snapshot(&req)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn workflow_plan_usage() -> &'static str {
    "Usage: priism-actions --workflow-plan (--git <REPO> <REV> [--workflow <PATH>] | --archive <TGZ> [--workflow <PATH>] | --file <YAML>) [--json]"
}

enum WorkflowCliSource {
    Git { repo: String, rev: String },
    Archive { archive: String },
    File { file: String },
}

fn parse_workflow_plan_args(
    args: &[String],
) -> Result<(workflow::snapshot::SnapshotRequest, bool)> {
    let mut source: Option<WorkflowCliSource> = None;
    let mut workflow_path: Option<String> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--git" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_plan_usage()
                    ));
                }
                let repo = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <REPO> after --git.\n{}", workflow_plan_usage())
                })?;
                let rev = args.get(i + 2).ok_or_else(|| {
                    format!(
                        "Missing <REV> after --git <REPO>.\n{}",
                        workflow_plan_usage()
                    )
                })?;
                source = Some(WorkflowCliSource::Git {
                    repo: repo.clone(),
                    rev: rev.clone(),
                });
                i += 3;
            }
            "--archive" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_plan_usage()
                    ));
                }
                let archive = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <TGZ> after --archive.\n{}", workflow_plan_usage())
                })?;
                source = Some(WorkflowCliSource::Archive {
                    archive: archive.clone(),
                });
                i += 2;
            }
            "--file" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_plan_usage()
                    ));
                }
                let file = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <YAML> after --file.\n{}", workflow_plan_usage())
                })?;
                source = Some(WorkflowCliSource::File { file: file.clone() });
                i += 2;
            }
            "--workflow" => {
                if workflow_path.is_some() {
                    return Err(format!(
                        "Duplicate --workflow flag.\n{}",
                        workflow_plan_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <PATH> after --workflow.\n{}",
                        workflow_plan_usage()
                    )
                })?;
                workflow_path = Some(path.clone());
                i += 2;
            }
            "--json" => {
                if json {
                    return Err(format!("Duplicate --json flag.\n{}", workflow_plan_usage()));
                }
                json = true;
                i += 1;
            }
            other => {
                return Err(format!(
                    "Unknown argument '{other}' for --workflow-plan.\n{}",
                    workflow_plan_usage()
                ));
            }
        }
    }

    let source = source.ok_or_else(|| {
        format!(
            "Missing workflow source flag (--git, --archive, or --file).\n{}",
            workflow_plan_usage()
        )
    })?;

    let req = match source {
        WorkflowCliSource::Git { repo, rev } => workflow::snapshot::SnapshotRequest::GitCommit {
            repo_path: repo,
            revision: rev,
            workflow_path: workflow_path
                .unwrap_or_else(|| workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned()),
        },
        WorkflowCliSource::Archive { archive } => workflow::snapshot::SnapshotRequest::Archive {
            archive_path: archive,
            workflow_path: workflow_path
                .unwrap_or_else(|| workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned()),
        },
        WorkflowCliSource::File { file } => {
            if workflow_path.is_some() {
                return Err(format!(
                    "--workflow cannot be combined with --file.\n{}",
                    workflow_plan_usage()
                ));
            }
            workflow::snapshot::SnapshotRequest::File { path: file }
        }
    };

    Ok((req, json))
}

fn run_workflow_plan_cli(args: &[String]) -> i32 {
    let (req, json) = match parse_workflow_plan_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let plan = match workflow::plan_from_snapshot(&req) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let rendered = if json {
        match workflow::render::format_plan_json(&plan) {
            Ok(out) => out,
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        }
    } else {
        workflow::render::format_plan_text(&plan)
    };

    if json {
        println!("{rendered}");
    } else {
        print!("{rendered}");
    }

    if plan.launchable {
        0
    } else {
        2
    }
}

fn workflow_prep_usage() -> &'static str {
    "Usage: priism-actions --workflow-prep (--git <REPO> <REV> [--workflow <PATH>] | --archive <TGZ> [--workflow <PATH>] | --file <YAML>) [--job <ID>] [--cache-dir <DIR>] [--cpu <N>] [--memory-mib <M>] [--timeout-secs <S>] [--allow-network] [--json]"
}

struct WorkflowPrepArgs {
    request: workflow::snapshot::SnapshotRequest,
    scope: String,
    job: Option<String>,
    cache_dir: Option<std::path::PathBuf>,
    limits: workflow::limits::ResourceLimits,
    allow_network: bool,
    json: bool,
}

fn parse_workflow_prep_args(args: &[String]) -> Result<WorkflowPrepArgs> {
    let mut source: Option<WorkflowCliSource> = None;
    let mut workflow_path: Option<String> = None;
    let mut job: Option<String> = None;
    let mut cache_dir: Option<std::path::PathBuf> = None;
    let mut limits = workflow::limits::ResourceLimits::workflow_default();
    let mut seen_cpu = false;
    let mut seen_mem = false;
    let mut seen_timeout = false;
    let mut allow_network = false;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--git" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let repo = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <REPO> after --git.\n{}", workflow_prep_usage())
                })?;
                let rev = args.get(i + 2).ok_or_else(|| {
                    format!(
                        "Missing <REV> after --git <REPO>.\n{}",
                        workflow_prep_usage()
                    )
                })?;
                source = Some(WorkflowCliSource::Git {
                    repo: repo.clone(),
                    rev: rev.clone(),
                });
                i += 3;
            }
            "--archive" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let archive = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <TGZ> after --archive.\n{}", workflow_prep_usage())
                })?;
                source = Some(WorkflowCliSource::Archive {
                    archive: archive.clone(),
                });
                i += 2;
            }
            "--file" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let file = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <YAML> after --file.\n{}", workflow_prep_usage())
                })?;
                source = Some(WorkflowCliSource::File { file: file.clone() });
                i += 2;
            }
            "--workflow" => {
                if workflow_path.is_some() {
                    return Err(format!(
                        "Duplicate --workflow flag.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <PATH> after --workflow.\n{}",
                        workflow_prep_usage()
                    )
                })?;
                workflow_path = Some(path.clone());
                i += 2;
            }
            "--job" => {
                if job.is_some() {
                    return Err(format!("Duplicate --job flag.\n{}", workflow_prep_usage()));
                }
                let id = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <ID> after --job.\n{}", workflow_prep_usage())
                })?;
                job = Some(id.clone());
                i += 2;
            }
            "--cache-dir" => {
                if cache_dir.is_some() {
                    return Err(format!(
                        "Duplicate --cache-dir flag.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <DIR> after --cache-dir.\n{}",
                        workflow_prep_usage()
                    )
                })?;
                cache_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--cpu" => {
                if seen_cpu {
                    return Err(format!("Duplicate --cpu flag.\n{}", workflow_prep_usage()));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <N> after --cpu.\n{}", workflow_prep_usage())
                })?;
                limits.cpu_cores = raw.parse::<u32>().map_err(|_| {
                    format!("Invalid --cpu value '{raw}'.\n{}", workflow_prep_usage())
                })?;
                seen_cpu = true;
                i += 2;
            }
            "--memory-mib" => {
                if seen_mem {
                    return Err(format!(
                        "Duplicate --memory-mib flag.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <M> after --memory-mib.\n{}", workflow_prep_usage())
                })?;
                limits.memory_mib = raw.parse::<u32>().map_err(|_| {
                    format!(
                        "Invalid --memory-mib value '{raw}'.\n{}",
                        workflow_prep_usage()
                    )
                })?;
                seen_mem = true;
                i += 2;
            }
            "--timeout-secs" => {
                if seen_timeout {
                    return Err(format!(
                        "Duplicate --timeout-secs flag.\n{}",
                        workflow_prep_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <S> after --timeout-secs.\n{}",
                        workflow_prep_usage()
                    )
                })?;
                limits.timeout_secs = raw.parse::<u64>().map_err(|_| {
                    format!(
                        "Invalid --timeout-secs value '{raw}'.\n{}",
                        workflow_prep_usage()
                    )
                })?;
                seen_timeout = true;
                i += 2;
            }
            "--allow-network" => {
                if allow_network {
                    return Err(format!(
                        "Duplicate --allow-network flag.\n{}",
                        workflow_prep_usage()
                    ));
                }
                allow_network = true;
                i += 1;
            }
            "--json" => {
                if json {
                    return Err(format!("Duplicate --json flag.\n{}", workflow_prep_usage()));
                }
                json = true;
                i += 1;
            }
            other => {
                return Err(format!(
                    "Unknown argument '{other}' for --workflow-prep.\n{}",
                    workflow_prep_usage()
                ));
            }
        }
    }

    limits.validate()?;

    let source = source.ok_or_else(|| {
        format!(
            "Missing workflow source flag (--git, --archive, or --file).\n{}",
            workflow_prep_usage()
        )
    })?;

    let (request, scope) = match source {
        WorkflowCliSource::Git { repo, rev } => {
            let scope = repo.clone();
            let req = workflow::snapshot::SnapshotRequest::GitCommit {
                repo_path: repo,
                revision: rev,
                workflow_path: workflow_path
                    .unwrap_or_else(|| workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned()),
            };
            (req, scope)
        }
        WorkflowCliSource::Archive { archive } => {
            let scope = archive.clone();
            let req = workflow::snapshot::SnapshotRequest::Archive {
                archive_path: archive,
                workflow_path: workflow_path
                    .unwrap_or_else(|| workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned()),
            };
            (req, scope)
        }
        WorkflowCliSource::File { file } => {
            if workflow_path.is_some() {
                return Err(format!(
                    "--workflow cannot be combined with --file.\n{}",
                    workflow_prep_usage()
                ));
            }
            let scope = file.clone();
            let req = workflow::snapshot::SnapshotRequest::File { path: file };
            (req, scope)
        }
    };

    Ok(WorkflowPrepArgs {
        request,
        scope,
        job,
        cache_dir,
        limits,
        allow_network,
        json,
    })
}

fn default_workflow_cache_dir() -> Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let home = dirs::home_dir().ok_or("User directory required")?;
        Ok(home.join(".local/state/priism-actions/workflow-cache"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let base = dirs::data_local_dir().ok_or("Application data directory required")?;
        Ok(base
            .join("dev.strangesystems.priism-actions")
            .join("workflow-cache"))
    }
}

fn acquire_prep_lock(
    cache_dir: Option<&std::path::Path>,
) -> Result<(std::path::PathBuf, Option<std::fs::File>)> {
    if let Some(dir) = cache_dir {
        isolation::ensure_private_dir(dir)?;
        let lock_path = dir.join("prep.lock");
        let file = std::fs::File::create(&lock_path)
            .map_err(|e| format!("Failed to open prep lock '{}': {e}", lock_path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok((dir.to_path_buf(), Some(file))),
            Err(std::fs::TryLockError::WouldBlock) => Err(format!(
                "Another prep operation is holding '{}'.",
                lock_path.display()
            )),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(format!("Failed to lock '{}': {e}", lock_path.display()))
            }
        }
    } else {
        let dir = default_workflow_cache_dir()?;
        let slot = runner::job_slot()?
            .ok_or("Another job is running. Wait for it or use an isolated --cache-dir.")?;
        Ok((dir, Some(slot)))
    }
}

fn format_prep_report_text(report: &isolation::WorkflowPrepReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "Cache root: {}", report.cache_root.display());
    let _ = writeln!(
        out,
        "Network fetch: {}",
        if report.allow_network_fetch {
            "enabled"
        } else {
            "disabled (offline-first)"
        }
    );
    let _ = writeln!(
        out,
        "Limits: {} CPU, {} MiB, {}s timeout, {} tasks",
        report.limits.cpu_cores,
        report.limits.memory_mib,
        report.limits.timeout_secs,
        report.limits.tasks_max
    );
    for job in &report.jobs {
        let status = match job.status {
            isolation::JobPrepStatus::Ready => "ready",
            isolation::JobPrepStatus::Skipped => "skipped",
            isolation::JobPrepStatus::Failed => "failed",
        };
        let _ = writeln!(
            out,
            "Job {}: {} (limits: {} CPU, {} MiB, {}s timeout)",
            job.job_id,
            status,
            job.effective_limits.cpu_cores,
            job.effective_limits.memory_mib,
            job.effective_limits.timeout_secs
        );
        if let Some(root) = &job.cache_root {
            let _ = writeln!(out, "  cache: {}", root.display());
        }
        for tool in &job.tools {
            let state = match tool.cache_state {
                isolation::CacheState::Hit => "hit",
                isolation::CacheState::Populated => "populated",
            };
            let _ = writeln!(
                out,
                "  {}: {} -> {} (cache: {}, offline_verified: {}, key: {})",
                tool.tool.display_name(),
                tool.requested_version,
                tool.resolved_version,
                state,
                tool.offline_verified,
                &tool.cache_key[..tool.cache_key.len().min(12)]
            );
        }
        for err in &job.errors {
            let _ = writeln!(out, "  error: {err}");
        }
    }
    out
}

fn run_workflow_prep_cli(args: &[String]) -> i32 {
    let parsed = match parse_workflow_prep_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let plan = match workflow::plan_from_snapshot(&parsed.request) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if !plan.launchable {
        let rendered = if parsed.json {
            match workflow::render::format_plan_json(&plan) {
                Ok(out) => out,
                Err(msg) => {
                    eprintln!("{msg}");
                    return 1;
                }
            }
        } else {
            workflow::render::format_plan_text(&plan)
        };
        if parsed.json {
            println!("{rendered}");
        } else {
            print!("{rendered}");
        }
        return 2;
    }

    let (cache_root, _lock) = match acquire_prep_lock(parsed.cache_dir.as_deref()) {
        Ok(res) => res,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let policy = isolation::PrepPolicy {
        allow_network_fetch: parsed.allow_network,
        limits: parsed.limits,
        cache_root,
    };
    let resolver = workflow::toolchain::HostToolResolver::default();
    let backend = isolation::default_backend();

    let report = match isolation::prepare_workflow_jobs(
        &plan,
        &parsed.request,
        &parsed.scope,
        parsed.job.as_deref(),
        &policy,
        &resolver,
        backend.as_ref(),
    ) {
        Ok(report) => report,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if parsed.json {
        match serde_json::to_string_pretty(&report) {
            Ok(rendered) => println!("{rendered}"),
            Err(e) => {
                eprintln!("Failed to serialize prep report: {e}");
                return 1;
            }
        }
    } else {
        print!("{}", format_prep_report_text(&report));
    }

    if report.all_ok() {
        0
    } else {
        2
    }
}

fn workflow_run_usage() -> &'static str {
    "Usage: priism-actions --workflow-run --git <REPO> <REV> [--workflow <PATH>] [--job <ID>]... [--browser-profile] [--playwright-dir <DIR>] [--artifacts-dir <DIR>] [--host-adapter <os>=<path>]... [--approve] [--allow-network] [--unsandboxed] [--state-dir <DIR>] [--cache-dir <DIR>] [--cpu <N>] [--memory-mib <M>] [--timeout-secs <S>] [--json]"
}

struct WorkflowRunArgs {
    request: workflow::snapshot::SnapshotRequest,
    repo_path: String,
    revision: String,
    workflow_path: String,
    selected_jobs: Option<Vec<String>>,
    browser: workflow::browser::BrowserProfileConfig,
    artifacts_dir: Option<std::path::PathBuf>,
    host_adapters: std::collections::BTreeMap<String, String>,
    approve: bool,
    allow_network: bool,
    allow_unsandboxed: bool,
    state_dir: Option<std::path::PathBuf>,
    cache_dir: Option<std::path::PathBuf>,
    limits: workflow::limits::ResourceLimits,
    json: bool,
}

fn parse_workflow_run_args(args: &[String]) -> Result<WorkflowRunArgs> {
    let mut repo_rev: Option<(String, String)> = None;
    let mut workflow_path: Option<String> = None;
    let mut selected_jobs: Vec<String> = Vec::new();
    let mut browser_profile = false;
    let mut playwright_dir: Option<std::path::PathBuf> = None;
    let mut artifacts_dir: Option<std::path::PathBuf> = None;
    let mut host_adapters: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut approve = false;
    let mut allow_network = false;
    let mut allow_unsandboxed = false;
    let mut state_dir: Option<std::path::PathBuf> = None;
    let mut cache_dir: Option<std::path::PathBuf> = None;
    let mut limits = workflow::limits::ResourceLimits::workflow_default();
    let mut seen_cpu = false;
    let mut seen_mem = false;
    let mut seen_timeout = false;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--git" => {
                if repo_rev.is_some() {
                    return Err(format!("Duplicate --git flag.\n{}", workflow_run_usage()));
                }
                let repo = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <REPO> after --git.\n{}", workflow_run_usage())
                })?;
                let rev = args.get(i + 2).ok_or_else(|| {
                    format!(
                        "Missing <REV> after --git <REPO>.\n{}",
                        workflow_run_usage()
                    )
                })?;
                repo_rev = Some((repo.clone(), rev.clone()));
                i += 3;
            }
            "--workflow" => {
                if workflow_path.is_some() {
                    return Err(format!(
                        "Duplicate --workflow flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <PATH> after --workflow.\n{}", workflow_run_usage())
                })?;
                workflow_path = Some(path.clone());
                i += 2;
            }
            "--job" => {
                let id = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <ID> after --job.\n{}", workflow_run_usage())
                })?;
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    return Err(format!("Empty <ID> after --job.\n{}", workflow_run_usage()));
                }
                if !selected_jobs.iter().any(|existing| existing == trimmed) {
                    selected_jobs.push(trimmed.to_owned());
                }
                i += 2;
            }
            "--browser-profile" => {
                if browser_profile {
                    return Err(format!(
                        "Duplicate --browser-profile flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                browser_profile = true;
                i += 1;
            }
            "--playwright-dir" => {
                if playwright_dir.is_some() {
                    return Err(format!(
                        "Duplicate --playwright-dir flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <DIR> after --playwright-dir.\n{}",
                        workflow_run_usage()
                    )
                })?;
                playwright_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--artifacts-dir" => {
                if artifacts_dir.is_some() {
                    return Err(format!(
                        "Duplicate --artifacts-dir flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <DIR> after --artifacts-dir.\n{}",
                        workflow_run_usage()
                    )
                })?;
                if dir.trim().is_empty() {
                    return Err(format!(
                        "Empty <DIR> after --artifacts-dir.\n{}",
                        workflow_run_usage()
                    ));
                }
                artifacts_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--host-adapter" => {
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <os>=<path> after --host-adapter.\n{}",
                        workflow_run_usage()
                    )
                })?;
                let (os, path) = raw.split_once('=').ok_or_else(|| {
                    format!(
                        "Invalid --host-adapter value '{raw}'. Expected <os>=<path>.\n{}",
                        workflow_run_usage()
                    )
                })?;
                if !matches!(os, "linux" | "windows" | "macos") {
                    return Err(format!(
                        "Invalid host OS '{os}' for --host-adapter. Expected linux, windows, or macos.\n{}",
                        workflow_run_usage()
                    ));
                }
                if path.trim().is_empty() {
                    return Err(format!(
                        "Empty adapter path in --host-adapter '{raw}'.\n{}",
                        workflow_run_usage()
                    ));
                }
                if host_adapters.contains_key(os) {
                    return Err(format!(
                        "Duplicate --host-adapter for host OS '{os}'.\n{}",
                        workflow_run_usage()
                    ));
                }
                host_adapters.insert(os.to_owned(), path.to_owned());
                i += 2;
            }
            "--approve" => {
                if approve {
                    return Err(format!(
                        "Duplicate --approve flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                approve = true;
                i += 1;
            }
            "--unsandboxed" => {
                allow_unsandboxed = true;
                i += 1;
            }
            "--allow-network" => {
                if allow_network {
                    return Err(format!(
                        "Duplicate --allow-network flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                allow_network = true;
                i += 1;
            }
            "--state-dir" => {
                if state_dir.is_some() {
                    return Err(format!(
                        "Duplicate --state-dir flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <DIR> after --state-dir.\n{}", workflow_run_usage())
                })?;
                state_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--cache-dir" => {
                if cache_dir.is_some() {
                    return Err(format!(
                        "Duplicate --cache-dir flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <DIR> after --cache-dir.\n{}", workflow_run_usage())
                })?;
                cache_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--cpu" => {
                if seen_cpu {
                    return Err(format!("Duplicate --cpu flag.\n{}", workflow_run_usage()));
                }
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| format!("Missing <N> after --cpu.\n{}", workflow_run_usage()))?;
                limits.cpu_cores = raw.parse::<u32>().map_err(|_| {
                    format!("Invalid --cpu value '{raw}'.\n{}", workflow_run_usage())
                })?;
                seen_cpu = true;
                i += 2;
            }
            "--memory-mib" => {
                if seen_mem {
                    return Err(format!(
                        "Duplicate --memory-mib flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <M> after --memory-mib.\n{}", workflow_run_usage())
                })?;
                limits.memory_mib = raw.parse::<u32>().map_err(|_| {
                    format!(
                        "Invalid --memory-mib value '{raw}'.\n{}",
                        workflow_run_usage()
                    )
                })?;
                seen_mem = true;
                i += 2;
            }
            "--timeout-secs" => {
                if seen_timeout {
                    return Err(format!(
                        "Duplicate --timeout-secs flag.\n{}",
                        workflow_run_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <S> after --timeout-secs.\n{}",
                        workflow_run_usage()
                    )
                })?;
                limits.timeout_secs = raw.parse::<u64>().map_err(|_| {
                    format!(
                        "Invalid --timeout-secs value '{raw}'.\n{}",
                        workflow_run_usage()
                    )
                })?;
                seen_timeout = true;
                i += 2;
            }
            "--json" => {
                if json {
                    return Err(format!("Duplicate --json flag.\n{}", workflow_run_usage()));
                }
                json = true;
                i += 1;
            }
            other => {
                return Err(format!(
                    "Unknown argument '{other}' for --workflow-run.\n{}",
                    workflow_run_usage()
                ));
            }
        }
    }

    limits.validate()?;

    let (repo_path, revision) = repo_rev
        .ok_or_else(|| format!("Missing --git <REPO> <REV> flag.\n{}", workflow_run_usage()))?;
    let workflow_path =
        workflow_path.unwrap_or_else(|| workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned());
    let request = workflow::snapshot::SnapshotRequest::GitCommit {
        repo_path: repo_path.clone(),
        revision: revision.clone(),
        workflow_path: workflow_path.clone(),
    };

    let browser = workflow::browser::BrowserProfileConfig {
        enabled: browser_profile || playwright_dir.is_some(),
        playwright_browsers_dir: playwright_dir,
        require_ffmpeg: false,
    };
    let selected_jobs = if selected_jobs.is_empty() {
        None
    } else {
        Some(selected_jobs)
    };

    Ok(WorkflowRunArgs {
        request,
        repo_path,
        revision,
        workflow_path,
        selected_jobs,
        browser,
        artifacts_dir,
        host_adapters,
        approve,
        allow_network,
        allow_unsandboxed,
        state_dir,
        cache_dir,
        limits,
        json,
    })
}

fn run_workflow_run_cli(args: &[String]) -> i32 {
    let mut parsed = match parse_workflow_run_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let plan = match workflow::plan_from_snapshot(&parsed.request) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if parsed.selected_jobs.is_none() {
        parsed.selected_jobs = plan.default_job_selection();
    }

    let selection_errors: Vec<String> = match parsed.selected_jobs.as_deref() {
        Some(selected) => {
            let mut errs = Vec::new();
            for id in selected {
                match plan.jobs.iter().find(|j| j.id == *id) {
                    Some(job) if job.launchable => {}
                    Some(job) => errs.push(format!("Selected job '{}' is not launchable.", job.id)),
                    None => errs.push(format!("Unknown selected job '{id}'.")),
                }
            }
            errs
        }
        None => {
            if !plan.launchable {
                vec!["Workflow is not launchable.".to_owned()]
            } else {
                Vec::new()
            }
        }
    };

    if !selection_errors.is_empty() {
        if parsed.selected_jobs.is_some() {
            for msg in &selection_errors {
                eprintln!("{msg}");
            }
        }
        let rendered = if parsed.json {
            match workflow::render::format_plan_json(&plan) {
                Ok(out) => out,
                Err(msg) => {
                    eprintln!("{msg}");
                    return 1;
                }
            }
        } else {
            workflow::render::format_plan_text(&plan)
        };
        if parsed.json {
            println!("{rendered}");
        } else {
            print!("{rendered}");
        }
        return 2;
    }

    if let Some(dir) = &parsed.state_dir {
        std::env::set_var("PRIISM_STATE_DIR", dir);
    }

    let slot = match runner::job_slot() {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            eprintln!("Another job is running. Wait for it to finish.");
            return 2;
        }
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let mut config: runner::Config = match runner::load("config.json") {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    config.limits = Some(parsed.limits.clone());

    let mut board = match runner::read_board(&config) {
        Ok(b) => b,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let resolved_revision = match &plan.source {
        workflow::WorkflowSource::GitSnapshot { revision, .. } => revision.clone(),
        _ => parsed.revision.clone(),
    };
    let timestamp = runner::now();
    let snapshot = runner::LocalSnapshotRef {
        repo_path: parsed.repo_path,
        revision: resolved_revision,
        workflow_path: parsed.workflow_path,
        cache_dir: parsed
            .cache_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        allow_network_prep: parsed.allow_network,
        allow_unsandboxed: parsed.allow_unsandboxed,
        limits: Some(parsed.limits),
        selected_jobs: parsed.selected_jobs,
        browser: parsed.browser.enabled.then_some(parsed.browser),
        artifacts_dir: parsed
            .artifacts_dir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        host_adapters: parsed.host_adapters,
    };

    let repo = match board.enqueue_local_snapshot(snapshot, timestamp) {
        Ok(r) => r,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if parsed.approve {
        if board.session.is_empty() {
            board.session = format!("cli-{}-{timestamp}", std::process::id());
        }
        let session = board.session.clone();
        if let Err(msg) = board.approve_local_snapshot(&session, &repo, timestamp, timestamp) {
            eprintln!("{msg}");
            return 2;
        }
    }

    if let Err(msg) = runner::save("board.json", &board) {
        eprintln!("{msg}");
        return 1;
    }
    drop(slot);

    let record = match runner::worker::run_one_ready_job(&config) {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            eprintln!("No ready workflow job found after enqueue.");
            return 1;
        }
        Err(msg) => {
            eprintln!("{msg}");
            return if msg.contains("Another job is running") {
                2
            } else {
                1
            };
        }
    };

    if parsed.json {
        let rendered = if let Some(wf) = &record.workflow {
            workflow::exec::format_run_json(wf)
        } else {
            serde_json::to_string_pretty(&record)
                .map_err(|e| format!("Failed to serialize run record: {e}"))
        };
        match rendered {
            Ok(out) => println!("{out}"),
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        }
    } else if let Some(wf) = &record.workflow {
        print!("{}", workflow::exec::format_run_text(wf));
    } else {
        println!("{}", record.log);
    }

    if record.passed {
        0
    } else {
        2
    }
}

fn workflow_compare_usage() -> &'static str {
    "Usage: priism-actions --workflow-compare (--local-result <RUN_JSON> | --from-board <STATE_DIR>) (--recorded <GH_JSON> | --gh-run <OWNER/REPO> <RUN_ID>) [--json]"
}

enum CompareLocalSource {
    ResultFile(std::path::PathBuf),
    BoardStateDir(std::path::PathBuf),
}

enum CompareRecordedSource {
    File(std::path::PathBuf),
    GhRun { repo: String, run_id: u64 },
}

struct WorkflowCompareArgs {
    local: CompareLocalSource,
    recorded: CompareRecordedSource,
    json: bool,
}

fn parse_workflow_compare_args(args: &[String]) -> Result<WorkflowCompareArgs> {
    let mut local: Option<CompareLocalSource> = None;
    let mut recorded: Option<CompareRecordedSource> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--local-result" => {
                if local.is_some() {
                    return Err(format!(
                        "Only one local source flag (--local-result or --from-board) may be specified.\n{}",
                        workflow_compare_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <RUN_JSON> after --local-result.\n{}",
                        workflow_compare_usage()
                    )
                })?;
                local = Some(CompareLocalSource::ResultFile(std::path::PathBuf::from(
                    path,
                )));
                i += 2;
            }
            "--from-board" => {
                if local.is_some() {
                    return Err(format!(
                        "Only one local source flag (--local-result or --from-board) may be specified.\n{}",
                        workflow_compare_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <STATE_DIR> after --from-board.\n{}",
                        workflow_compare_usage()
                    )
                })?;
                local = Some(CompareLocalSource::BoardStateDir(std::path::PathBuf::from(
                    dir,
                )));
                i += 2;
            }
            "--recorded" => {
                if recorded.is_some() {
                    return Err(format!(
                        "Only one recorded source flag (--recorded or --gh-run) may be specified.\n{}",
                        workflow_compare_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <GH_JSON> after --recorded.\n{}",
                        workflow_compare_usage()
                    )
                })?;
                recorded = Some(CompareRecordedSource::File(std::path::PathBuf::from(path)));
                i += 2;
            }
            "--gh-run" => {
                if recorded.is_some() {
                    return Err(format!(
                        "Only one recorded source flag (--recorded or --gh-run) may be specified.\n{}",
                        workflow_compare_usage()
                    ));
                }
                let repo = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <OWNER/REPO> after --gh-run.\n{}",
                        workflow_compare_usage()
                    )
                })?;
                let run_id_raw = args.get(i + 2).ok_or_else(|| {
                    format!(
                        "Missing <RUN_ID> after --gh-run <OWNER/REPO>.\n{}",
                        workflow_compare_usage()
                    )
                })?;
                let run_id = run_id_raw.parse::<u64>().map_err(|_| {
                    format!(
                        "Invalid <RUN_ID> '{run_id_raw}' for --gh-run.\n{}",
                        workflow_compare_usage()
                    )
                })?;
                recorded = Some(CompareRecordedSource::GhRun {
                    repo: repo.clone(),
                    run_id,
                });
                i += 3;
            }
            "--json" => {
                if json {
                    return Err(format!(
                        "Duplicate --json flag.\n{}",
                        workflow_compare_usage()
                    ));
                }
                json = true;
                i += 1;
            }
            other => {
                return Err(format!(
                    "Unknown argument '{other}' for --workflow-compare.\n{}",
                    workflow_compare_usage()
                ));
            }
        }
    }

    let local = local.ok_or_else(|| {
        format!(
            "Missing local source flag (--local-result or --from-board).\n{}",
            workflow_compare_usage()
        )
    })?;
    let recorded = recorded.ok_or_else(|| {
        format!(
            "Missing recorded source flag (--recorded or --gh-run).\n{}",
            workflow_compare_usage()
        )
    })?;

    Ok(WorkflowCompareArgs {
        local,
        recorded,
        json,
    })
}

#[derive(serde::Deserialize)]
struct BoardHistoryView {
    #[serde(default)]
    history: Vec<RecordWorkflowView>,
}

#[derive(serde::Deserialize)]
struct RecordWorkflowView {
    #[serde(default)]
    time: u64,
    #[serde(default)]
    workflow: Option<workflow::exec::WorkflowRunResult>,
}

fn load_local_workflow_result(
    source: &CompareLocalSource,
) -> Result<workflow::exec::WorkflowRunResult> {
    match source {
        CompareLocalSource::ResultFile(path) => {
            let bytes = std::fs::read(path).map_err(|e| {
                format!(
                    "Failed to read local workflow result '{}': {e}",
                    path.display()
                )
            })?;
            serde_json::from_slice(&bytes).map_err(|e| {
                format!(
                    "Failed to parse local workflow result '{}': {e}",
                    path.display()
                )
            })
        }
        CompareLocalSource::BoardStateDir(dir) => {
            let board_path = dir.join("board.json");
            let bytes = std::fs::read(&board_path)
                .map_err(|e| format!("Failed to read board '{}': {e}", board_path.display()))?;
            let board: BoardHistoryView = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Failed to parse board '{}': {e}", board_path.display()))?;
            let mut best: Option<(u64, workflow::exec::WorkflowRunResult)> = None;
            for record in board.history {
                let Some(wf) = record.workflow else {
                    continue;
                };
                if best.as_ref().is_none_or(|(t, _)| record.time > *t) {
                    best = Some((record.time, wf));
                }
            }
            best.map(|(_, wf)| wf).ok_or_else(|| {
                format!(
                    "No workflow run result found in '{}'.",
                    board_path.display()
                )
            })
        }
    }
}

fn load_recorded_gh_run(source: &CompareRecordedSource) -> Result<workflow::parity::RecordedGhRun> {
    let bytes = match source {
        CompareRecordedSource::File(path) => std::fs::read(path)
            .map_err(|e| format!("Failed to read recorded run '{}': {e}", path.display()))?,
        CompareRecordedSource::GhRun { repo, run_id } => github::view_actions_run(repo, *run_id)?,
    };
    workflow::parity::parse_recorded_gh_run(&bytes)
}

fn run_workflow_compare_cli(args: &[String]) -> i32 {
    let parsed = match parse_workflow_compare_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let local = match load_local_workflow_result(&parsed.local) {
        Ok(local) => local,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let recorded = match load_recorded_gh_run(&parsed.recorded) {
        Ok(recorded) => recorded,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let report = workflow::parity::compare_workflow_run(&local, &recorded);

    if parsed.json {
        match workflow::parity::format_parity_json(&report) {
            Ok(rendered) => println!("{rendered}"),
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        }
    } else {
        print!("{}", workflow::parity::format_parity_text(&report));
    }

    if report.parity_passed {
        0
    } else {
        2
    }
}

fn workflow_replay_usage() -> &'static str {
    "Usage: priism-actions --workflow-replay (--git <REPO> <REV> [--workflow <PATH>] | --file <YAML>) --events <EVENTS_JSON> [--state-dir <DIR>] [--execute] [--approve] [--allow-network] [--unsandboxed] [--cache-dir <DIR>] [--cpu <N>] [--memory-mib <M>] [--timeout-secs <S>] [--json]"
}

struct WorkflowReplayArgs {
    request: workflow::snapshot::SnapshotRequest,
    scope: String,
    events_path: std::path::PathBuf,
    state_dir: Option<std::path::PathBuf>,
    execute: bool,
    approve: bool,
    allow_network: bool,
    allow_unsandboxed: bool,
    cache_dir: Option<std::path::PathBuf>,
    limits: workflow::limits::ResourceLimits,
    json: bool,
}

fn parse_workflow_replay_args(args: &[String]) -> Result<WorkflowReplayArgs> {
    let mut source: Option<WorkflowCliSource> = None;
    let mut workflow_path: Option<String> = None;
    let mut events_path: Option<std::path::PathBuf> = None;
    let mut state_dir: Option<std::path::PathBuf> = None;
    let mut execute = false;
    let mut approve = false;
    let mut allow_network = false;
    let mut allow_unsandboxed = false;
    let mut cache_dir: Option<std::path::PathBuf> = None;
    let mut limits = workflow::limits::ResourceLimits::workflow_default();
    let mut seen_cpu = false;
    let mut seen_mem = false;
    let mut seen_timeout = false;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--git" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let repo = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <REPO> after --git.\n{}", workflow_replay_usage())
                })?;
                let rev = args.get(i + 2).ok_or_else(|| {
                    format!(
                        "Missing <REV> after --git <REPO>.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                source = Some(WorkflowCliSource::Git {
                    repo: repo.clone(),
                    rev: rev.clone(),
                });
                i += 3;
            }
            "--file" => {
                if source.is_some() {
                    return Err(format!(
                        "Only one source flag may be specified.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let file = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <YAML> after --file.\n{}", workflow_replay_usage())
                })?;
                source = Some(WorkflowCliSource::File { file: file.clone() });
                i += 2;
            }
            "--workflow" => {
                if workflow_path.is_some() {
                    return Err(format!(
                        "Duplicate --workflow flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <PATH> after --workflow.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                workflow_path = Some(path.clone());
                i += 2;
            }
            "--events" => {
                if events_path.is_some() {
                    return Err(format!(
                        "Duplicate --events flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let path = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <EVENTS_JSON> after --events.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                events_path = Some(std::path::PathBuf::from(path));
                i += 2;
            }
            "--state-dir" => {
                if state_dir.is_some() {
                    return Err(format!(
                        "Duplicate --state-dir flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <DIR> after --state-dir.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                state_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--execute" => {
                if execute {
                    return Err(format!(
                        "Duplicate --execute flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                execute = true;
                i += 1;
            }
            "--approve" => {
                if approve {
                    return Err(format!(
                        "Duplicate --approve flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                approve = true;
                i += 1;
            }
            "--unsandboxed" => {
                allow_unsandboxed = true;
                i += 1;
            }
            "--allow-network" => {
                if allow_network {
                    return Err(format!(
                        "Duplicate --allow-network flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                allow_network = true;
                i += 1;
            }
            "--cache-dir" => {
                if cache_dir.is_some() {
                    return Err(format!(
                        "Duplicate --cache-dir flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let dir = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <DIR> after --cache-dir.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                cache_dir = Some(std::path::PathBuf::from(dir));
                i += 2;
            }
            "--cpu" => {
                if seen_cpu {
                    return Err(format!(
                        "Duplicate --cpu flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!("Missing <N> after --cpu.\n{}", workflow_replay_usage())
                })?;
                limits.cpu_cores = raw.parse::<u32>().map_err(|_| {
                    format!("Invalid --cpu value '{raw}'.\n{}", workflow_replay_usage())
                })?;
                seen_cpu = true;
                i += 2;
            }
            "--memory-mib" => {
                if seen_mem {
                    return Err(format!(
                        "Duplicate --memory-mib flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <M> after --memory-mib.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                limits.memory_mib = raw.parse::<u32>().map_err(|_| {
                    format!(
                        "Invalid --memory-mib value '{raw}'.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                seen_mem = true;
                i += 2;
            }
            "--timeout-secs" => {
                if seen_timeout {
                    return Err(format!(
                        "Duplicate --timeout-secs flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                let raw = args.get(i + 1).ok_or_else(|| {
                    format!(
                        "Missing <S> after --timeout-secs.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                limits.timeout_secs = raw.parse::<u64>().map_err(|_| {
                    format!(
                        "Invalid --timeout-secs value '{raw}'.\n{}",
                        workflow_replay_usage()
                    )
                })?;
                seen_timeout = true;
                i += 2;
            }
            "--json" => {
                if json {
                    return Err(format!(
                        "Duplicate --json flag.\n{}",
                        workflow_replay_usage()
                    ));
                }
                json = true;
                i += 1;
            }
            other => {
                return Err(format!(
                    "Unknown argument '{other}' for --workflow-replay.\n{}",
                    workflow_replay_usage()
                ));
            }
        }
    }

    if execute {
        limits.validate()?;
    }

    let source = source.ok_or_else(|| {
        format!(
            "Missing workflow source flag (--git or --file).\n{}",
            workflow_replay_usage()
        )
    })?;
    let events_path = events_path.ok_or_else(|| {
        format!(
            "Missing --events <EVENTS_JSON> flag.\n{}",
            workflow_replay_usage()
        )
    })?;

    let (request, scope) = match source {
        WorkflowCliSource::Git { repo, rev } => {
            let scope = repo.clone();
            let req = workflow::snapshot::SnapshotRequest::GitCommit {
                repo_path: repo,
                revision: rev,
                workflow_path: workflow_path
                    .unwrap_or_else(|| workflow::snapshot::DEFAULT_WORKFLOW_PATH.to_owned()),
            };
            (req, scope)
        }
        WorkflowCliSource::File { file } => {
            if workflow_path.is_some() {
                return Err(format!(
                    "--workflow cannot be combined with --file.\n{}",
                    workflow_replay_usage()
                ));
            }
            let scope = file.clone();
            let req = workflow::snapshot::SnapshotRequest::File { path: file };
            (req, scope)
        }
        WorkflowCliSource::Archive { .. } => {
            return Err(format!(
                "--archive is not supported for --workflow-replay.\n{}",
                workflow_replay_usage()
            ));
        }
    };

    Ok(WorkflowReplayArgs {
        request,
        scope,
        events_path,
        state_dir,
        execute,
        approve,
        allow_network,
        allow_unsandboxed,
        cache_dir,
        limits,
        json,
    })
}

fn workflow_source_path(source: &workflow::WorkflowSource) -> String {
    match source {
        workflow::WorkflowSource::GitSnapshot { workflow_path, .. }
        | workflow::WorkflowSource::Archive { workflow_path, .. }
        | workflow::WorkflowSource::Inline { workflow_path } => workflow_path.clone(),
        workflow::WorkflowSource::File { path } => path.clone(),
    }
}

fn format_replay_report_text(report: &workflow::events::EventReplayReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    match &report.workflow_name {
        Some(name) => {
            let _ = writeln!(out, "Workflow: {name} ({})", report.workflow_path);
        }
        None => {
            let _ = writeln!(out, "Workflow: {}", report.workflow_path);
        }
    }
    let _ = writeln!(out, "Events: {}", report.entries.len());
    for entry in &report.entries {
        let decision = match entry.decision {
            workflow::events::EventReplayDecision::Triggered => "triggered",
            workflow::events::EventReplayDecision::SkippedFilter => "skipped_filter",
            workflow::events::EventReplayDecision::Duplicate => "duplicate",
        };
        let event_label = match entry.event {
            workflow::events::EventKind::Push => "push",
            workflow::events::EventKind::PullRequest => "pull_request",
            workflow::events::EventKind::Schedule => "schedule",
            workflow::events::EventKind::WorkflowDispatch => "workflow_dispatch",
        };
        let _ = writeln!(
            out,
            "Event {} [{event_label}] ref={} sha={}: {decision} ({})",
            entry.delivery_id, entry.ref_name, entry.sha, entry.reason
        );
        for job in &entry.jobs {
            let action = if job.will_run { "run" } else { "skip" };
            let _ = writeln!(out, "  job {}: {action} ({})", job.job_id, job.reason);
        }
        if let Some(run) = &entry.run {
            let run_text = workflow::exec::format_run_text(run);
            for line in run_text.lines() {
                let _ = writeln!(out, "  {line}");
            }
        }
    }
    out
}

fn run_workflow_replay_cli(args: &[String]) -> i32 {
    let parsed = match parse_workflow_replay_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if parsed.execute && !parsed.approve {
        eprintln!(
            "Refusing to execute workflow events under Trust::Safe. Re-run with --approve to allow execution."
        );
        return 2;
    }

    let plan = match workflow::plan_from_snapshot(&parsed.request) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let selected_jobs = plan.default_job_selection();
    let launchable = match &selected_jobs {
        Some(ids) => plan
            .jobs
            .iter()
            .filter(|j| ids.contains(&j.id))
            .all(|j| j.launchable),
        None => plan.launchable,
    };
    if !launchable {
        let rendered = if parsed.json {
            match workflow::render::format_plan_json(&plan) {
                Ok(out) => out,
                Err(msg) => {
                    eprintln!("{msg}");
                    return 1;
                }
            }
        } else {
            workflow::render::format_plan_text(&plan)
        };
        if parsed.json {
            println!("{rendered}");
        } else {
            print!("{rendered}");
        }
        return 2;
    }

    let events_bytes = match std::fs::read(&parsed.events_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!(
                "Failed to read events file '{}': {e}",
                parsed.events_path.display()
            );
            return 1;
        }
    };
    let events: Vec<workflow::events::WorkflowEvent> = match serde_json::from_slice(&events_bytes) {
        Ok(events) => events,
        Err(e) => {
            eprintln!(
                "Failed to parse events file '{}': {e}",
                parsed.events_path.display()
            );
            return 1;
        }
    };

    for (idx, event) in events.iter().enumerate() {
        if event.delivery_id.trim().is_empty() {
            eprintln!("Event at index {idx} has an empty delivery_id.");
            return 1;
        }
    }

    let pinned_request = match &parsed.request {
        workflow::snapshot::SnapshotRequest::GitCommit {
            repo_path,
            workflow_path,
            ..
        } => match &plan.source {
            workflow::WorkflowSource::GitSnapshot { revision, .. } => {
                workflow::snapshot::SnapshotRequest::GitCommit {
                    repo_path: repo_path.clone(),
                    revision: revision.clone(),
                    workflow_path: workflow_path.clone(),
                }
            }
            _ => parsed.request.clone(),
        },
        other => other.clone(),
    };

    let exec_ctx = if parsed.execute {
        let (cache_root, lock) = match acquire_prep_lock(parsed.cache_dir.as_deref()) {
            Ok(res) => res,
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        };
        let options = workflow::exec::ExecOptions {
            allow_network_prep: parsed.allow_network,
            allow_unsandboxed: parsed.allow_unsandboxed,
            limits: parsed.limits.clone(),
            cache_root,
            selected_jobs: selected_jobs.clone(),
            browser: workflow::browser::BrowserProfileConfig::default(),
            artifacts_dir: None,
            host_registry: isolation::hosts::HostRegistry::default(),
        };
        let step_runner = isolation::default_step_runner();
        Some((options, step_runner, lock))
    } else {
        None
    };

    let mut seen_in_memory = std::collections::BTreeSet::new();
    let mut entries = Vec::with_capacity(events.len());
    let mut any_run_failed = false;

    for event in &events {
        let is_new = if let Some(state_dir) = parsed.state_dir.as_deref() {
            let ts = if event.triggered_at > 0 {
                event.triggered_at
            } else {
                runner::now()
            };
            match runner::record_delivery_in_board(state_dir, &event.delivery_id, ts) {
                Ok(is_new) => is_new,
                Err(msg) => {
                    eprintln!("{msg}");
                    return 1;
                }
            }
        } else {
            seen_in_memory.insert(event.delivery_id.clone())
        };

        if !is_new {
            entries.push(workflow::events::EventReplayEntry {
                delivery_id: event.delivery_id.clone(),
                event: event.event,
                sha: event.sha.clone(),
                ref_name: event.ref_name.clone(),
                decision: workflow::events::EventReplayDecision::Duplicate,
                reason: format!("Duplicate delivery_id '{}'.", event.delivery_id),
                jobs: Vec::new(),
                run: None,
            });
            continue;
        }

        match workflow::events::match_workflow_event(&plan, event) {
            workflow::events::TriggerMatchOutcome::Skipped { reason } => {
                entries.push(workflow::events::EventReplayEntry {
                    delivery_id: event.delivery_id.clone(),
                    event: event.event,
                    sha: event.sha.clone(),
                    ref_name: event.ref_name.clone(),
                    decision: workflow::events::EventReplayDecision::SkippedFilter,
                    reason,
                    jobs: Vec::new(),
                    run: None,
                });
            }
            workflow::events::TriggerMatchOutcome::Matched { detail, .. } => {
                let mut jobs = workflow::exec::evaluate_event_job_decisions(&plan, event);
                if let Some(ids) = &selected_jobs {
                    for job in jobs.iter_mut().filter(|j| !ids.contains(&j.job_id)) {
                        job.will_run = false;
                        job.reason = "stays on GitHub".to_owned();
                    }
                }
                let run = exec_ctx.as_ref().map(|(options, step_runner, _lock)| {
                    workflow::exec::execute_workflow_plan_for_event(
                        &plan,
                        &pinned_request,
                        &parsed.scope,
                        event,
                        options,
                        step_runner.as_ref(),
                    )
                });
                if run.as_ref().is_some_and(|r| !r.passed) {
                    any_run_failed = true;
                }
                entries.push(workflow::events::EventReplayEntry {
                    delivery_id: event.delivery_id.clone(),
                    event: event.event,
                    sha: event.sha.clone(),
                    ref_name: event.ref_name.clone(),
                    decision: workflow::events::EventReplayDecision::Triggered,
                    reason: detail,
                    jobs,
                    run,
                });
            }
        }
    }

    let report = workflow::events::EventReplayReport {
        schema_version: workflow::events::EVENT_REPLAY_SCHEMA_VERSION,
        workflow_name: plan.name.clone(),
        workflow_path: workflow_source_path(&plan.source),
        entries,
    };

    if parsed.json {
        match serde_json::to_string_pretty(&report) {
            Ok(rendered) => println!("{rendered}"),
            Err(e) => {
                eprintln!("Failed to serialize replay report: {e}");
                return 1;
            }
        }
    } else {
        print!("{}", format_replay_report_text(&report));
    }

    if any_run_failed {
        2
    } else {
        0
    }
}

fn workflow_migrate_usage() -> &'static str {
    "Usage:\n  \
     priism-actions --workflow-migrate preview --workflow-file <PATH> --jobs <ID1,ID2> [--required-check <NAME> ...] [--json]\n  \
     priism-actions --workflow-migrate apply --workflow-file <PATH> --jobs <ID1,ID2> --approve <PREVIEW_DIGEST> [--allow-warnings] [--required-check <NAME> ...] [--state-dir <DIR>] [--json]\n  \
     priism-actions --workflow-migrate rollback --workflow-file <PATH> --switch-id <ID> --approve [--state-dir <DIR>] [--json]\n  \
     priism-actions --workflow-migrate simulate --workflow-file <PATH> --events <EVENTS_JSON> [--runner-status online|offline] [--state-dir <DIR>] [--json]"
}

fn split_jobs_csv(raw: &str) -> Result<Vec<String>> {
    let jobs: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if jobs.is_empty() {
        return Err(format!(
            "Invalid --jobs value '{raw}': provide at least one job id.\n{}",
            workflow_migrate_usage()
        ));
    }
    Ok(jobs)
}

fn run_workflow_migrate_cli(args: &[String]) -> i32 {
    let Some(subcmd) = args.first().map(String::as_str) else {
        eprintln!(
            "Missing subcommand for --workflow-migrate.\n{}",
            workflow_migrate_usage()
        );
        return 1;
    };
    let rest = &args[1..];
    match subcmd {
        "preview" => run_workflow_migrate_preview(rest),
        "apply" => run_workflow_migrate_apply(rest),
        "rollback" => run_workflow_migrate_rollback(rest),
        "simulate" => run_workflow_migrate_simulate(rest),
        other => {
            eprintln!(
                "Unknown --workflow-migrate subcommand '{other}'.\n{}",
                workflow_migrate_usage()
            );
            1
        }
    }
}

fn run_workflow_migrate_preview(args: &[String]) -> i32 {
    let mut workflow_file: Option<std::path::PathBuf> = None;
    let mut jobs: Option<Vec<String>> = None;
    let mut required_checks: Vec<String> = Vec::new();
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--workflow-file" => {
                if workflow_file.is_some() {
                    eprintln!("Duplicate --workflow-file flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <PATH> after --workflow-file.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                workflow_file = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--jobs" => {
                if jobs.is_some() {
                    eprintln!("Duplicate --jobs flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <ID1,ID2> after --jobs.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                match split_jobs_csv(val) {
                    Ok(list) => jobs = Some(list),
                    Err(msg) => {
                        eprintln!("{msg}");
                        return 1;
                    }
                }
                i += 2;
            }
            "--required-check" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <NAME> after --required-check.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                required_checks.push(val.clone());
                i += 2;
            }
            "--json" => {
                if json {
                    eprintln!("Duplicate --json flag.");
                    return 1;
                }
                json = true;
                i += 1;
            }
            other => {
                eprintln!(
                    "Unknown argument '{other}' for --workflow-migrate preview.\n{}",
                    workflow_migrate_usage()
                );
                return 1;
            }
        }
    }

    let Some(workflow_file) = workflow_file else {
        eprintln!(
            "Missing --workflow-file <PATH>.\n{}",
            workflow_migrate_usage()
        );
        return 1;
    };
    let Some(jobs) = jobs else {
        eprintln!("Missing --jobs <ID1,ID2>.\n{}", workflow_migrate_usage());
        return 1;
    };

    let yaml = match std::fs::read_to_string(&workflow_file) {
        Ok(content) => content,
        Err(e) => {
            eprintln!(
                "Failed to read workflow file '{}': {e}",
                workflow_file.display()
            );
            return 1;
        }
    };

    let wf_str = workflow_file.to_string_lossy().to_string();
    let plan = match workflow::migration::preview_migration(&wf_str, &yaml, &jobs, &required_checks)
    {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if json {
        match serde_json::to_string_pretty(&plan) {
            Ok(rendered) => println!("{rendered}"),
            Err(e) => {
                eprintln!("Failed to serialize migration plan: {e}");
                return 1;
            }
        }
    } else {
        print!("{}", workflow::migration::format_migration_plan_text(&plan));
    }

    if plan.safe_to_apply {
        0
    } else {
        2
    }
}

fn run_workflow_migrate_apply(args: &[String]) -> i32 {
    let mut workflow_file: Option<std::path::PathBuf> = None;
    let mut jobs: Option<Vec<String>> = None;
    let mut approve_digest: Option<String> = None;
    let mut allow_warnings = false;
    let mut required_checks: Vec<String> = Vec::new();
    let mut state_dir: Option<std::path::PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--workflow-file" => {
                if workflow_file.is_some() {
                    eprintln!("Duplicate --workflow-file flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <PATH> after --workflow-file.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                workflow_file = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--jobs" => {
                if jobs.is_some() {
                    eprintln!("Duplicate --jobs flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <ID1,ID2> after --jobs.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                match split_jobs_csv(val) {
                    Ok(list) => jobs = Some(list),
                    Err(msg) => {
                        eprintln!("{msg}");
                        return 1;
                    }
                }
                i += 2;
            }
            "--approve" => {
                if approve_digest.is_some() {
                    eprintln!("Duplicate --approve flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <PREVIEW_DIGEST> after --approve.\n{}",
                        workflow_migrate_usage()
                    );
                    return 2;
                };
                approve_digest = Some(val.clone());
                i += 2;
            }
            "--allow-warnings" => {
                allow_warnings = true;
                i += 1;
            }
            "--required-check" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <NAME> after --required-check.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                required_checks.push(val.clone());
                i += 2;
            }
            "--state-dir" => {
                if state_dir.is_some() {
                    eprintln!("Duplicate --state-dir flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <DIR> after --state-dir.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                state_dir = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--json" => {
                if json {
                    eprintln!("Duplicate --json flag.");
                    return 1;
                }
                json = true;
                i += 1;
            }
            other => {
                eprintln!(
                    "Unknown argument '{other}' for --workflow-migrate apply.\n{}",
                    workflow_migrate_usage()
                );
                return 1;
            }
        }
    }

    let Some(workflow_file) = workflow_file else {
        eprintln!(
            "Missing --workflow-file <PATH>.\n{}",
            workflow_migrate_usage()
        );
        return 1;
    };
    let Some(jobs) = jobs else {
        eprintln!("Missing --jobs <ID1,ID2>.\n{}", workflow_migrate_usage());
        return 1;
    };
    let Some(approve_digest) = approve_digest.filter(|s| !s.trim().is_empty()) else {
        eprintln!("Refusing migration apply without --approve <PREVIEW_DIGEST>.");
        return 2;
    };

    let yaml = match std::fs::read_to_string(&workflow_file) {
        Ok(content) => content,
        Err(e) => {
            eprintln!(
                "Failed to read workflow file '{}': {e}",
                workflow_file.display()
            );
            return 1;
        }
    };

    let wf_str = workflow_file.to_string_lossy().to_string();
    let plan = match workflow::migration::preview_migration(&wf_str, &yaml, &jobs, &required_checks)
    {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let state_dir = state_dir.unwrap_or_else(runner::root);
    let record = match workflow::migration::apply_migration_switch(
        &workflow_file,
        &state_dir,
        &plan,
        &approve_digest,
        allow_warnings,
        runner::now(),
    ) {
        Ok(record) => record,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    if json {
        match serde_json::to_string_pretty(&record) {
            Ok(rendered) => println!("{rendered}"),
            Err(e) => {
                eprintln!("Failed to serialize switch record: {e}");
                return 1;
            }
        }
    } else {
        println!(
            "Switch applied: {} (state: {:?})\nWorkflow: {}\nMoved jobs: {}",
            record.switch_id,
            record.state,
            record.workflow_path,
            record
                .moved_jobs
                .iter()
                .map(|j| j.job_id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    0
}

fn run_workflow_migrate_rollback(args: &[String]) -> i32 {
    let mut workflow_file: Option<std::path::PathBuf> = None;
    let mut switch_id: Option<String> = None;
    let mut approve = false;
    let mut state_dir: Option<std::path::PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--workflow-file" => {
                if workflow_file.is_some() {
                    eprintln!("Duplicate --workflow-file flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <PATH> after --workflow-file.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                workflow_file = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--switch-id" => {
                if switch_id.is_some() {
                    eprintln!("Duplicate --switch-id flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <ID> after --switch-id.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                switch_id = Some(val.clone());
                i += 2;
            }
            "--approve" => {
                approve = true;
                i += 1;
            }
            "--state-dir" => {
                if state_dir.is_some() {
                    eprintln!("Duplicate --state-dir flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <DIR> after --state-dir.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                state_dir = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--json" => {
                if json {
                    eprintln!("Duplicate --json flag.");
                    return 1;
                }
                json = true;
                i += 1;
            }
            other => {
                eprintln!(
                    "Unknown argument '{other}' for --workflow-migrate rollback.\n{}",
                    workflow_migrate_usage()
                );
                return 1;
            }
        }
    }

    let Some(workflow_file) = workflow_file else {
        eprintln!(
            "Missing --workflow-file <PATH>.\n{}",
            workflow_migrate_usage()
        );
        return 1;
    };
    let Some(switch_id) = switch_id.filter(|s| !s.trim().is_empty()) else {
        eprintln!("Missing --switch-id <ID>.\n{}", workflow_migrate_usage());
        return 1;
    };
    if !approve {
        eprintln!("Refusing migration rollback without --approve.");
        return 2;
    }

    let state_dir = state_dir.unwrap_or_else(runner::root);
    let record = match workflow::migration::rollback_migration_switch(
        &workflow_file,
        &state_dir,
        &switch_id,
        runner::now(),
    ) {
        Ok(record) => record,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    if json {
        match serde_json::to_string_pretty(&record) {
            Ok(rendered) => println!("{rendered}"),
            Err(e) => {
                eprintln!("Failed to serialize rollback record: {e}");
                return 1;
            }
        }
    } else {
        println!(
            "Rollback complete: {} (state: {:?})\nWorkflow: {}",
            record.switch_id, record.state, record.workflow_path
        );
    }

    0
}

fn run_workflow_migrate_simulate(args: &[String]) -> i32 {
    let mut workflow_file: Option<std::path::PathBuf> = None;
    let mut events_path: Option<std::path::PathBuf> = None;
    let mut availability = workflow::routing_sim::RunnerAvailability::Online;
    let mut seen_status = false;
    let mut state_dir: Option<std::path::PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--workflow-file" => {
                if workflow_file.is_some() {
                    eprintln!("Duplicate --workflow-file flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <PATH> after --workflow-file.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                workflow_file = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--events" => {
                if events_path.is_some() {
                    eprintln!("Duplicate --events flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <EVENTS_JSON> after --events.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                events_path = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--runner-status" => {
                if seen_status {
                    eprintln!("Duplicate --runner-status flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing online|offline after --runner-status.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                availability = match val.as_str() {
                    "online" => workflow::routing_sim::RunnerAvailability::Online,
                    "offline" => workflow::routing_sim::RunnerAvailability::Offline {
                        reason: "simulated offline runner".to_string(),
                    },
                    other => {
                        eprintln!(
                            "Invalid --runner-status '{other}' (expected 'online' or 'offline').\n{}",
                            workflow_migrate_usage()
                        );
                        return 1;
                    }
                };
                seen_status = true;
                i += 2;
            }
            "--state-dir" => {
                if state_dir.is_some() {
                    eprintln!("Duplicate --state-dir flag.");
                    return 1;
                }
                let Some(val) = args.get(i + 1) else {
                    eprintln!(
                        "Missing <DIR> after --state-dir.\n{}",
                        workflow_migrate_usage()
                    );
                    return 1;
                };
                state_dir = Some(std::path::PathBuf::from(val));
                i += 2;
            }
            "--json" => {
                if json {
                    eprintln!("Duplicate --json flag.");
                    return 1;
                }
                json = true;
                i += 1;
            }
            other => {
                eprintln!(
                    "Unknown argument '{other}' for --workflow-migrate simulate.\n{}",
                    workflow_migrate_usage()
                );
                return 1;
            }
        }
    }

    let Some(workflow_file) = workflow_file else {
        eprintln!(
            "Missing --workflow-file <PATH>.\n{}",
            workflow_migrate_usage()
        );
        return 1;
    };
    let Some(events_path) = events_path else {
        eprintln!(
            "Missing --events <EVENTS_JSON>.\n{}",
            workflow_migrate_usage()
        );
        return 1;
    };

    let yaml = match std::fs::read_to_string(&workflow_file) {
        Ok(content) => content,
        Err(e) => {
            eprintln!(
                "Failed to read workflow file '{}': {e}",
                workflow_file.display()
            );
            return 1;
        }
    };

    let events_bytes = match std::fs::read(&events_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!(
                "Failed to read events file '{}': {e}",
                events_path.display()
            );
            return 1;
        }
    };
    let events: Vec<workflow::events::WorkflowEvent> = match serde_json::from_slice(&events_bytes) {
        Ok(events) => events,
        Err(e) => {
            eprintln!(
                "Failed to parse events file '{}': {e}",
                events_path.display()
            );
            return 1;
        }
    };

    let routing_table = if let Some(dir) = state_dir.as_deref() {
        match workflow::migration::load_routing_table(dir) {
            Ok(table) => table,
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        }
    } else {
        workflow::migration::RoutingTable::default()
    };

    let wf_str = workflow_file.to_string_lossy().to_string();
    let mut seen_in_memory = std::collections::BTreeSet::new();
    let report = match workflow::routing_sim::simulate_routing_with_dedup(
        &wf_str,
        &yaml,
        &routing_table,
        &events,
        availability,
        |event| {
            if let Some(dir) = state_dir.as_deref() {
                let ts = if event.triggered_at > 0 {
                    event.triggered_at
                } else {
                    runner::now()
                };
                runner::record_delivery_in_board(dir, &event.delivery_id, ts)
            } else {
                Ok(seen_in_memory.insert(event.delivery_id.clone()))
            }
        },
    ) {
        Ok(report) => report,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    if json {
        match workflow::routing_sim::format_routing_sim_json(&report) {
            Ok(rendered) => println!("{rendered}"),
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        }
    } else {
        print!(
            "{}",
            workflow::routing_sim::format_routing_sim_text(&report)
        );
    }

    if report.invariants_ok {
        0
    } else {
        2
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    if !args.is_empty() {
        // Lets command-line output reach the terminal that started the app.
        // SAFETY: takes no pointers. It fails harmlessly without a parent console.
        unsafe {
            use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    #[cfg(windows)]
    if args.first().map(String::as_str) == Some(isolation::jail_windows::COMMAND) {
        std::process::exit(isolation::jail_windows::run_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--workflow-plan") {
        std::process::exit(run_workflow_plan_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--workflow-prep") {
        std::process::exit(run_workflow_prep_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--workflow-run") {
        std::process::exit(run_workflow_run_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--workflow-compare") {
        std::process::exit(run_workflow_compare_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--workflow-replay") {
        std::process::exit(run_workflow_replay_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--usage-review") {
        std::process::exit(usage::run_cli(&args[1..]));
    }
    if args.first().map(String::as_str) == Some("--workflow-migrate") {
        std::process::exit(run_workflow_migrate_cli(&args[1..]));
    }
    if let Some(r) = runner::cli(&args) {
        if let Err(e) = r {
            eprintln!("{e}");
            std::process::exit(1)
        }
        return;
    }
    if let Some(repo) = args.first().filter(|a| a.starts_with("--check=")) {
        match execute(repo[8..].into(), 0) {
            Ok(run) => {
                println!("{}\n{}", run.sha, run.log);
                if !run.passed {
                    std::process::exit(1)
                }
            }
            Err(e) => {
                eprintln!("Could not run check: {e}");
                std::process::exit(2)
            }
        }
        return;
    }
    // Opening the window here would leave a script with a typo waiting forever.
    if let Some(option) = args.first() {
        eprintln!("Unknown option '{option}'. Run without options to open the app.");
        std::process::exit(1)
    }
    tauri::Builder::default()
        .setup(|app| {
            desktop_ipc::spawn_progress_watcher(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            account,
            login,
            install_github_cli,
            runner::status,
            runner::preview,
            runner::control,
            workflow_plan,
            usage::usage_review,
            desktop_ipc::workflow_list,
            desktop_ipc::workflow_preflight,
            desktop_ipc::migration_status,
            desktop_ipc::migration_preview,
            desktop_ipc::migration_apply,
            desktop_ipc::migration_rollback
        ])
        .run(tauri::generate_context!())
        .expect("desktop runtime");
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        assert!(valid("octo/demo-app"));
        for s in ["../repo", "a/b/c", "a/b?ref", "a/", "/a", "a/.."] {
            assert!(!valid(s))
        }
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn limits_and_failure() {
        let isolated =
            r#"test ! -e /home && test -z "$GH_TOKEN" && test ! -e /etc/passwd && echo isolated"#;
        for (script, ok, expected) in [
            (isolated, true, Stage::Script),
            ("# priism-stage: tests\ntest 1 = 2", false, Stage::Tests),
            (
                "echo 'Running priism-actions.sh (tests)'\nexit 7",
                false,
                Stage::Script,
            ),
        ] {
            let d = tempfile::tempdir().unwrap();
            let a = d.path().join("input.tgz");
            std::fs::write(d.path().join("priism-actions.sh"), script).unwrap();
            assert!(Command::new("tar")
                .arg("czf")
                .arg(&a)
                .arg("-C")
                .arg(d.path())
                .args(["./priism-actions.sh"])
                .status()
                .unwrap()
                .success());
            let (stage, success, log) = sandbox(&a, 0, true).unwrap();
            assert_eq!(stage, expected);
            assert_eq!(success, ok, "{log}");
            assert!(log.contains("priism-actions.sh"), "{log}");
            if !ok {
                let (stage, passed, log) = sandbox(&a, 0, false).unwrap();
                assert_eq!(stage, Stage::Source);
                assert!(passed && log.contains("Built-in checks only"), "{log}");
            } else {
                assert!(log.contains("isolated"))
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn jobs_do_not_share_state_or_host_access() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("input.tgz");
        let secret = dir.path().join("fixture-token");
        std::fs::write(&secret, "inert-test-value").unwrap();
        std::fs::write(
            dir.path().join("priism-actions.sh"),
            r#"set -eu
test ! -e 'HOST_FIXTURE'
test ! -e /tmp/previous-job
test ! -e /work/previous-job
touch /tmp/previous-job /work/previous-job
test -z "${GH_TOKEN:-}${GITHUB_TOKEN:-}${SSH_AUTH_SOCK:-}"
test -z "$(awk 'NR>1 {print $1}' /proc/net/route)"
if touch /input.tgz 2>/dev/null; then exit 1; fi
if touch /usr/priism-write-probe 2>/dev/null; then exit 1; fi
head -c 40000 /dev/zero | tr '\000' x
echo tail-marker
"#
            .replace(
                "HOST_FIXTURE",
                &secret.to_string_lossy().replace('\'', "'\\''"),
            ),
        )
        .unwrap();
        assert!(Command::new("tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.path())
            .arg("./priism-actions.sh")
            .status()
            .unwrap()
            .success());
        for _ in 0..2 {
            let (stage, passed, log) = sandbox(&archive, 0, true).unwrap();
            assert_eq!(stage, Stage::Script);
            assert!(passed, "{log}");
            assert!(log.contains("[output truncated]"));
            assert!(!log.contains("tail-marker"));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn project_check() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("input.tgz");
        assert!(Command::new("tar")
            .arg("czf")
            .arg(&a)
            .arg("-C")
            .arg("..")
            .args([
                "./src",
                "./src-tauri/src",
                "./package.json",
                "./priism-actions.sh"
            ])
            .status()
            .unwrap()
            .success());
        let (_, ok, log) = sandbox(&a, 1, true).unwrap();
        assert!(ok && log.contains("Desktop sources"), "{log}");
    }
}
