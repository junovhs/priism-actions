//! Native Windows step runner.
//!
//! Each step runs in its own Job Object, which enforces the memory, CPU and
//! process limits and ends every process the step started. Steps get a cleared
//! environment, a temporary workspace and a temporary profile folder.
//!
//! Steps also run in a jail that keeps them away from the owner's files, this
//! computer's services and, unless the run allows it, the internet. See
//! `jail_windows`. With `allow_unsandboxed` they run without it, as the
//! signed-in account.

use super::exec_common::{
    download_artifact, drain_with_callback, materialize_snapshot, passed, plain_path,
    runner_error, upload_artifact, validate_working_dir, OutputCallback, TailBuffer,
};
use super::jail_windows::{self, JailSpec, JobDrive};
use super::{ensure_private_dir, JobCacheLayout};
use crate::workflow::artifacts::{ArtifactRecord, ArtifactStore};
use crate::workflow::exec::{
    ExecOptions, FailureKind, JobSession, ResolvedToolSummary, StepOutcome, StepRunner, StepStatus,
    MAX_STEP_OUTPUT_BYTES,
};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::snapshot::SnapshotRequest;
use crate::workflow::step_files::{StepFiles, StepUpdates, FILES};
use crate::workflow::toolchain::{
    canonical_install_action_tool, parse_go_version_file, HostToolResolver, ResolvedTool, ToolKind,
    ToolResolver,
};
use crate::workflow::{
    HostOs, InstallActionSpec, JobPlan, RunSpec, StepKind, StepPlan, ToolSetupSpec, WorkflowPlan,
};
use std::fs;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, CREATE_NO_WINDOW, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
};

/// The first Git for Windows whose `sh` and `bash` can start in the jail.
const JAIL_GIT: (u32, u32) = (2, 98);

/// Host variables a Windows program needs to start and to find installed SDKs.
/// Everything else, including tokens, stays out of the job.
const HOST_ENV: &[&str] = &[
    "ALLUSERSPROFILE",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "ComSpec",
    "DriverData",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PUBLIC",
    "SystemDrive",
    "SystemRoot",
    "USERNAME",
    "windir",
];

/// Set by the runner. Workflow `env:` cannot replace these.
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "RUNNER_TEMP",
    "RUNNER_OS",
    "GITHUB_WORKSPACE",
    "GITHUB_ACTIONS",
    "GITHUB_OUTPUT",
    "GITHUB_ENV",
    "GITHUB_PATH",
    "GITHUB_STEP_SUMMARY",
    "CI",
    "SystemRoot",
    "ComSpec",
    "VIRTUAL_ENV",
    "GOROOT",
    "GOPATH",
    "GOCACHE",
    "GOMODCACHE",
    "GOTOOLCHAIN",
    "GOTELEMETRY",
    "GOPROXY",
    "UV_CACHE_DIR",
    "UV_NO_CONFIG",
    "UV_PYTHON_INSTALL_DIR",
    "UV_OFFLINE",
    "UV_PYTHON_DOWNLOADS",
];

pub struct WindowsStepRunner;

#[allow(dead_code)] // Constructed via isolation::default_host_check in Wave B.
pub struct WindowsHostCheck;

impl crate::workflow::toolchain::HostEnvironmentCheck for WindowsHostCheck {
    fn host_os(&self) -> HostOs {
        HostOs::Windows
    }

    fn check_shell(&self, shell: &str, jailed: bool) -> Result<(), String> {
        find_shell(shell)?;
        if jailed && matches!(shell, "bash" | "sh") {
            git_works_in_jail()?;
        }
        Ok(())
    }

    fn check_jail(&self) -> Option<String> {
        jail_windows::unavailable()
    }
}

impl StepRunner for WindowsStepRunner {
    fn open_job(
        &self,
        _plan: &WorkflowPlan,
        job: &JobPlan,
        req: &SnapshotRequest,
        scope: &str,
        effective_limits: &ResourceLimits,
        options: &ExecOptions,
    ) -> Result<Box<dyn JobSession>, String> {
        if job.runner.host_os != HostOs::Windows {
            return Err(format!("Job '{}' does not run on Windows.", job.id));
        }
        let jailed = !options.allow_unsandboxed;
        if let Some(reason) = jailed.then(jail_windows::unavailable).flatten() {
            return Err(reason);
        }
        if options.browser.enabled {
            return Err("The browser profile is only available for Linux jobs.".to_owned());
        }

        let temp_root = plain_path(
            fs::canonicalize(jobs_root(jailed)?)
                .map_err(|e| format!("Failed to open the temporary folder: {e}"))?,
        );
        let job_tmp = tempfile::Builder::new()
            .prefix("priism-job-")
            .tempdir_in(temp_root)
            .map_err(|e| format!("Failed to create the job folder: {e}"))?;
        let box_dir = job_tmp.path().join("box");
        ensure_private_dir(&box_dir)?;
        for dir in [
            "work",
            "temp",
            "venv",
            "home/AppData/Roaming",
            "home/AppData/Local",
        ] {
            let path = dir.split('/').fold(box_dir.clone(), |p, part| p.join(part));
            ensure_private_dir(&path)?;
        }
        ensure_private_dir(&job_tmp.path().join("scripts"))?;
        let work_dir = box_dir.join("work");
        // Materialize before tool resolution so `go-version-file` can be read from the pinned commit.
        materialize_snapshot(req, &work_dir)?;

        // Find every tool and shell first, so a missing one stops the job
        // before any of it runs and all of them are listed together.
        let resolver = HostToolResolver::new();
        let mut missing = Vec::new();
        let mut tools: Vec<ResolvedTool> = Vec::new();
        let mut cli_tools: Vec<ResolvedTool> = Vec::new();
        for setup in &job.tool_setups {
            match setup {
                ToolSetupSpec::Python(s) => {
                    if tools.iter().any(|t| t.kind == ToolKind::Python) {
                        continue;
                    }
                    match resolver.resolve(ToolKind::Python, &s.python_version) {
                        Ok(tool) => tools.push(tool),
                        Err(err) => missing.push(err),
                    }
                }
                ToolSetupSpec::Node(s) => {
                    if tools.iter().any(|t| t.kind == ToolKind::Node) {
                        continue;
                    }
                    match resolver.resolve(ToolKind::Node, &s.node_version) {
                        Ok(tool) => tools.push(tool),
                        Err(err) => missing.push(err),
                    }
                }
                ToolSetupSpec::Rust(s) => {
                    if tools.iter().any(|t| t.kind == ToolKind::Rust) {
                        continue;
                    }
                    match resolver.resolve(ToolKind::Rust, &s.toolchain) {
                        Ok(tool) => tools.push(tool),
                        Err(err) => missing.push(err),
                    }
                }
                ToolSetupSpec::Go(s) => {
                    if tools.iter().any(|t| t.kind == ToolKind::Go) {
                        continue;
                    }
                    let version = if let Some(v) = s
                        .go_version
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        Ok(v.to_owned())
                    } else if let Some(rel) = s.go_version_file.as_deref() {
                        read_go_version_file(&work_dir, rel)
                    } else {
                        Ok(String::new())
                    };
                    match version.and_then(|v| resolver.resolve(ToolKind::Go, &v)) {
                        Ok(tool) => tools.push(tool),
                        Err(err) => missing.push(err),
                    }
                }
                ToolSetupSpec::Uv(s) => {
                    if !tools.iter().any(|t| t.kind == ToolKind::Uv) {
                        let version = s.version.as_deref().unwrap_or("");
                        match resolver.resolve(ToolKind::Uv, version) {
                            Ok(tool) => tools.push(tool),
                            Err(err) => missing.push(err),
                        }
                    }
                    if let Some(py_ver) = s
                        .python_version
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        if !tools.iter().any(|t| t.kind == ToolKind::Python) {
                            match resolver.resolve(ToolKind::Python, py_ver) {
                                Ok(tool) => tools.push(tool),
                                Err(err) => missing.push(err),
                            }
                        }
                    }
                }
                ToolSetupSpec::InstallTools(s) => {
                    for req_tool in &s.tools {
                        let req_str =
                            install_tool_requested(&req_tool.name, req_tool.version.as_deref());
                        if cli_tools.iter().any(|t| t.requested == req_str) {
                            continue;
                        }
                        match resolver.resolve(ToolKind::CliTool, &req_str) {
                            Ok(tool) => cli_tools.push(tool),
                            Err(err) => missing.push(err),
                        }
                    }
                }
            }
        }
        let mut pwsh = None;
        for step in &job.steps {
            if let StepKind::Run(run) = &step.kind {
                let found = find_shell(&run.shell).and_then(|path| match run.shell.as_str() {
                    "bash" | "sh" if jailed => git_works_in_jail().map(|()| path),
                    _ => Ok(path),
                });
                match found {
                    Ok(path) if run.shell == "pwsh" => pwsh = Some(path),
                    Ok(_) => {}
                    Err(err) if missing.contains(&err) => {}
                    Err(err) => missing.push(err),
                }
            }
        }
        // Hosted images come with Python. Lend the job a private environment
        // so `pip install` never changes this computer's own Python.
        if !tools.iter().any(|t| t.kind == ToolKind::Python) && uses_python(job) {
            match resolver.resolve(ToolKind::Python, "3") {
                Ok(tool) => tools.push(tool),
                Err(err) => missing.push(err),
            }
        }
        if !missing.is_empty() {
            return Err(missing.join("\n"));
        }
        let resolved_tools = tools
            .iter()
            .chain(cli_tools.iter())
            .map(|t| ResolvedToolSummary {
                kind: t.kind,
                requested: t.requested.clone(),
                resolved_version: t.resolved_version.clone(),
            })
            .collect();

        let pwsh = pwsh
            .map(|path| unpackaged_pwsh(path, &options.cache_root))
            .transpose()?;

        // Copy single-binary tools (`uv.exe`, optional sibling `uvx.exe`, `<tool>.exe`)
        // into a staging folder outside `box/` so `%USERPROFILE%\.cargo` and
        // `%USERPROFILE%\.local\bin` are never granted to the jail.
        let staging_dir = job_tmp.path().join("tools").join("bin");
        let mut staged_bin = None;
        for tool in tools
            .iter()
            .filter(|t| t.kind == ToolKind::Uv)
            .chain(cli_tools.iter())
        {
            stage_tool_bin(tool, &staging_dir)?;
            if staged_bin.is_none() {
                staged_bin = Some(plain_path(
                    fs::canonicalize(&staging_dir)
                        .map_err(|e| format!("Failed to prepare tool staging folder: {e}"))?,
                ));
            }
        }

        let jail = if jailed {
            let drive = JobDrive::new(&box_dir)
                .map_err(|e| format!("Failed to give the job a drive letter: {e}"))?;
            let mut readonly = Vec::new();
            for tool in &tools {
                if !matches!(tool.kind, ToolKind::Uv | ToolKind::CliTool) {
                    readonly.push(plain_path(tool.root_dir.clone()));
                }
            }
            readonly.extend(staged_bin.iter().cloned());
            readonly.extend(git_root());
            // Build tools look up installed Visual Studio versions here.
            readonly.extend(
                std::env::var_os("ProgramData")
                    .map(|dir| PathBuf::from(dir).join(r"Microsoft\VisualStudio"))
                    .filter(|dir| dir.is_dir()),
            );
            readonly.extend(
                pwsh.as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
            );
            for folder in &readonly {
                refuse_private_folder(folder)?;
            }
            Some(Jail {
                drive,
                readonly,
                internet: options.allow_network_prep,
            })
        } else {
            None
        };
        let session = WindowsJobSession {
            jail,
            cache: JobCacheLayout::for_job(&options.cache_root, scope, &job.id)?,
            limits: effective_limits.clone(),
            tools,
            cli_tools,
            staged_bin,
            allow_network_prep: options.allow_network_prep,
            pwsh,
            store: match &options.artifacts_dir {
                Some(dir) => Some(ArtifactStore::new(dir.clone())?),
                None => None,
            },
            uploaded: Vec::new(),
            resolved_tools,
            venv_ready: false,
            step_files: None,
            extra_path: Vec::new(),
            output_callback: None,
            job_tmp,
        };
        if session.tool(ToolKind::Go).is_some() {
            for dir in ["home/gopath/bin", "home/cache/go-build", "home/cache/go-mod"] {
                ensure_private_dir(&session.dir(dir))?;
            }
        }
        if session.tool(ToolKind::Uv).is_some() {
            for dir in ["home/cache/uv", "home/uv-python"] {
                ensure_private_dir(&session.dir(dir))?;
            }
        }
        Ok(Box::new(session))
    }
}

struct Jail {
    drive: JobDrive,
    readonly: Vec<PathBuf>,
    internet: bool,
}

struct WindowsJobSession {
    // Dropped before the folder it points to.
    jail: Option<Jail>,
    job_tmp: TempDir,
    cache: JobCacheLayout,
    limits: ResourceLimits,
    tools: Vec<ResolvedTool>,
    cli_tools: Vec<ResolvedTool>,
    /// Read-only staging folder outside `box/` for single-binary tools (`uv`, `uvx`, `install-action`).
    staged_bin: Option<PathBuf>,
    allow_network_prep: bool,
    pwsh: Option<PathBuf>,
    store: Option<ArtifactStore>,
    uploaded: Vec<ArtifactRecord>,
    resolved_tools: Vec<ResolvedToolSummary>,
    venv_ready: bool,
    step_files: Option<StepFiles>,
    /// Folders that steps added through `GITHUB_PATH`, newest first.
    extra_path: Vec<PathBuf>,
    output_callback: Option<OutputCallback>,
}

impl JobSession for WindowsJobSession {
    fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
        self.resolved_tools.clone()
    }

    fn set_step_output_callback(&mut self, cb: Option<OutputCallback>) {
        self.output_callback = cb;
    }

    fn artifacts(&self) -> Vec<ArtifactRecord> {
        self.uploaded.clone()
    }

    fn folders(&self) -> (String, String) {
        let text = |name| self.seen(name).to_string_lossy().into_owned();
        (text("work"), text("temp"))
    }

    fn step_updates(&mut self) -> Result<StepUpdates, String> {
        let updates = self
            .step_files
            .take()
            .map_or(Ok(Default::default()), StepFiles::read)?;
        for folder in &updates.path {
            self.extra_path.insert(0, PathBuf::from(folder));
        }
        Ok(updates)
    }

    fn run_step(
        &mut self,
        job: &JobPlan,
        step: &StepPlan,
        remaining_timeout_secs: u64,
    ) -> StepOutcome {
        let start = Instant::now();
        let timeout = remaining_timeout_secs.max(1).min(self.limits.timeout_secs);
        match &step.kind {
            StepKind::Checkout(_) => passed(
                "Checked out the pinned commit into a temporary workspace.".to_owned(),
                start,
            ),
            StepKind::SetupPython(_) => match self.ensure_venv(timeout) {
                Ok(()) => self.tool_ready(ToolKind::Python, start),
                Err(outcome) => outcome,
            },
            StepKind::SetupNode(_) => self.tool_ready(ToolKind::Node, start),
            StepKind::SetupRust(_) => self.tool_ready(ToolKind::Rust, start),
            StepKind::SetupGo(_) => self.tool_ready(ToolKind::Go, start),
            StepKind::SetupUv(_) => self.tool_ready(ToolKind::Uv, start),
            StepKind::InstallAction(spec) => self.cli_tools_ready(spec, start),
            StepKind::UploadArtifact(spec) => {
                let work = self.dir("work");
                upload_artifact(self.store.as_ref(), &work, job, spec, &mut self.uploaded)
            }
            StepKind::DownloadArtifact(spec) => {
                download_artifact(self.store.as_ref(), &self.dir("work"), spec)
            }
            StepKind::Run(run) => {
                if self.tool(ToolKind::Python).is_some() {
                    if let Err(outcome) = self.ensure_venv(timeout) {
                        return outcome;
                    }
                }
                let left = timeout.saturating_sub(start.elapsed().as_secs()).max(1);
                match StepFiles::create(&self.dir("")) {
                    Ok(files) => self.step_files = Some(files),
                    Err(err) => return runner_error(err),
                }
                self.run_shell(job, step, run, left)
            }
            StepKind::Cache(_) => passed("Nothing to restore.".to_owned(), start),
            StepKind::UnsupportedAction { uses, .. } => {
                runner_error(format!("Unsupported action '{uses}'."))
            }
        }
    }
}

impl WindowsJobSession {
    fn dir(&self, name: &str) -> PathBuf {
        name.split('/')
            .fold(self.job_tmp.path().join("box"), |p, part| p.join(part))
    }

    /// Outside the job's own folder, so a jailed step cannot change what a
    /// later one runs or redirect the runner's writes with a link.
    fn scripts(&self) -> PathBuf {
        self.job_tmp.path().join("scripts")
    }

    /// The same folder as the step sees it.
    fn seen(&self, name: &str) -> PathBuf {
        match &self.jail {
            Some(jail) => name
                .split('/')
                .fold(jail.drive.root(), |p, part| p.join(part)),
            None => self.dir(name),
        }
    }

    /// Runs `cmd` in the jail if the job has one. `cmd` must use `seen` paths.
    fn run(&self, cmd: Command, cwd: &Path, raw_args: bool, timeout_secs: u64) -> StepOutcome {
        let Some(jail) = &self.jail else {
            let mut cmd = cmd;
            cmd.current_dir(cwd);
            return run_limited_with_callback(
                cmd,
                &self.limits,
                timeout_secs,
                false,
                self.output_callback.clone(),
            );
        };
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let error_file = self.job_tmp.path().join("jail-error");
        let mut readonly = vec![text(&self.scripts())];
        readonly.extend(jail.readonly.iter().map(|p| text(p)));
        // Grant the real folder, never the drive: a grant on a drive's root does
        // not cover what is inside it, and it overrides the one that does.
        let readwrite = vec![text(&self.job_tmp.path().join("box"))];
        let spec = JailSpec {
            command_line: with_temp(&command_line(&cmd, raw_args), &self.seen("temp")),
            cwd: text(cwd),
            env: cmd
                .get_envs()
                .filter_map(|(k, v)| {
                    Some((
                        k.to_string_lossy().into_owned(),
                        v?.to_string_lossy().into_owned(),
                    ))
                })
                .collect(),
            readonly,
            readwrite,
            internet: jail.internet,
            error_file: error_file.clone(),
        };
        let spec_file = self.job_tmp.path().join("jail.json");
        let helper = jail_program().and_then(|exe| {
            fs::write(&spec_file, serde_json::to_vec(&spec)?)?;
            Ok(exe)
        });
        let mut helper = match helper {
            Ok(exe) => Command::new(exe),
            Err(e) => return runner_error(format!("Failed to prepare the jail: {e}")),
        };
        helper.arg(jail_windows::COMMAND).arg(&spec_file);
        let outcome = run_limited_with_callback(
            helper,
            &self.limits,
            timeout_secs,
            true,
            self.output_callback.clone(),
        );
        match fs::read_to_string(&error_file) {
            Ok(reason) => runner_error(format!(
                "The jail could not start, so the step did not run: {reason}"
            )),
            Err(_) => outcome,
        }
    }

    fn tool(&self, kind: ToolKind) -> Option<&ResolvedTool> {
        self.tools.iter().find(|t| t.kind == kind)
    }

    fn tool_ready(&self, kind: ToolKind, start: Instant) -> StepOutcome {
        match self.tool(kind) {
            Some(t) => passed(
                format!("{} {} is ready.", kind.display_name(), t.resolved_version),
                start,
            ),
            None => runner_error(format!("{} was not found.", kind.display_name())),
        }
    }

    fn cli_tools_ready(&self, spec: &InstallActionSpec, start: Instant) -> StepOutcome {
        let mut lines = Vec::with_capacity(spec.tools.len());
        for req_tool in &spec.tools {
            let req_str = install_tool_requested(&req_tool.name, req_tool.version.as_deref());
            match self.cli_tools.iter().find(|t| t.requested == req_str) {
                Some(t) => lines.push(format!(
                    "{} {} is ready.",
                    canonical_install_action_tool(&req_tool.name),
                    t.resolved_version
                )),
                None => {
                    return runner_error(format!("CLI tool '{req_str}' was not found."));
                }
            }
        }
        passed(lines.join("\n"), start)
    }

    fn ensure_venv(&mut self, timeout_secs: u64) -> Result<(), StepOutcome> {
        if self.venv_ready {
            return Ok(());
        }
        let Some(python) = self.tool(ToolKind::Python) else {
            return Err(runner_error("Python was not found."));
        };
        let mut cmd = Command::new(tool_exe(python));
        cmd.args(["-m", "venv"]).arg(self.seen("venv"));
        self.apply_env(&mut cmd);
        // This happens outside the jail, where Python cannot look up the real
        // folder behind the job's drive. It is safe there: it runs only this
        // computer's Python, before any step of the project has run.
        cmd.current_dir(self.dir("temp"));
        let outcome = run_limited_with_callback(
            cmd,
            &self.limits,
            timeout_secs,
            false,
            self.output_callback.clone(),
        );
        if outcome.status != StepStatus::Passed {
            return Err(StepOutcome {
                status: StepStatus::RunnerError,
                failure_kind: Some(FailureKind::Runner),
                ..outcome
            });
        }
        self.venv_ready = true;
        Ok(())
    }

    fn apply_env(&self, cmd: &mut Command) {
        cmd.env_clear();
        for key in HOST_ENV {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }

        // One bad entry must not lose the whole list.
        let usable = |p: &&PathBuf| std::env::join_paths([p]).is_ok();
        let mut path: Vec<PathBuf> = self.extra_path.iter().filter(usable).cloned().collect();
        if self.venv_ready {
            path.push(self.seen("venv/Scripts"));
        }
        if let Some(bin) = &self.staged_bin {
            path.push(bin.clone());
        }
        for tool in &self.tools {
            if matches!(tool.kind, ToolKind::Uv | ToolKind::CliTool) {
                continue;
            }
            if let Some(bin) = tool_exe(tool).parent() {
                path.push(bin.to_path_buf());
            }
            if tool.kind == ToolKind::Go {
                path.push(self.seen("home/gopath").join("bin"));
            }
        }
        if let Some(git) = git_root() {
            path.push(git.join("cmd"));
        }
        if let Some(pwsh) = &self.pwsh {
            path.extend(pwsh.parent().map(Path::to_path_buf));
        }
        let system = system32();
        path.push(system.clone());
        path.extend(system.parent().map(Path::to_path_buf));
        path.push(system.join("Wbem"));
        path.push(system.join("WindowsPowerShell").join("v1.0"));
        if let Ok(joined) = std::env::join_paths(path) {
            cmd.env("PATH", joined);
        }

        let home = self.seen("home");
        let home_text = home.to_string_lossy().into_owned();
        if let Some((drive, rest)) = home_text.split_once(':') {
            cmd.env("HOMEDRIVE", format!("{drive}:"))
                .env("HOMEPATH", rest);
        }
        // Downloads are kept per repository and job, away from your own caches.
        // A jailed job starts with none, so one job cannot leave a bad package
        // behind for the next.
        let caches = match &self.jail {
            Some(_) => ["npm", "pip", "cargo"].map(|name| self.seen("home/cache").join(name)),
            None => [
                self.cache.npm_cache.clone(),
                self.cache.pip_http.clone(),
                self.cache.root.join("cargo"),
            ],
        };
        let caches = caches.each_ref().map(PathBuf::as_path);
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("APPDATA", self.seen("home/AppData/Roaming"))
            .env("LOCALAPPDATA", self.seen("home/AppData/Local"))
            .env("TEMP", self.seen("temp"))
            .env("TMP", self.seen("temp"))
            .env("RUNNER_TEMP", self.seen("temp"))
            .env("RUNNER_OS", "Windows")
            .env("GITHUB_WORKSPACE", self.seen("work"))
            .env("GITHUB_ACTIONS", "true")
            .env("CI", "true")
            .env("npm_config_cache", caches[0])
            .env("npm_config_update_notifier", "false")
            .env("PIP_CACHE_DIR", caches[1])
            .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
            .env("PYTHONNOUSERSITE", "1")
            .env("CARGO_HOME", caches[2]);
        if self.venv_ready {
            cmd.env("VIRTUAL_ENV", self.seen("venv"));
        }
        if let Some(go) = self.tool(ToolKind::Go) {
            cmd.env("GOROOT", plain_path(go.root_dir.clone()))
                .env("GOPATH", self.seen("home/gopath"))
                .env("GOCACHE", self.seen("home/cache/go-build"))
                .env("GOMODCACHE", self.seen("home/cache/go-mod"))
                .env("GOTOOLCHAIN", "local")
                .env("GOTELEMETRY", "off");
            if !self.allow_network_prep {
                cmd.env("GOPROXY", "off");
            }
        }
        if self.tool(ToolKind::Uv).is_some() {
            cmd.env("UV_CACHE_DIR", self.seen("home/cache/uv"))
                .env("UV_NO_CONFIG", "1")
                .env("UV_PYTHON_INSTALL_DIR", self.seen("home/uv-python"));
            if !self.allow_network_prep {
                cmd.env("UV_OFFLINE", "1")
                    .env("UV_PYTHON_DOWNLOADS", "never");
            }
        }
    }

    fn run_shell(
        &self,
        job: &JobPlan,
        step: &StepPlan,
        run: &RunSpec,
        timeout_secs: u64,
    ) -> StepOutcome {
        let rel = match validate_working_dir(&run.working_directory) {
            Ok(rel) => rel,
            Err(err) => return runner_error(err),
        };
        let (mut on_disk, mut cwd) = (self.dir("work"), self.seen("work"));
        if rel != "." {
            on_disk.extend(Path::new(&rel).components());
            cwd.extend(Path::new(&rel).components());
        }
        if !on_disk.is_dir() {
            return runner_error(format!(
                "Working directory '{}' does not exist in checked-out snapshot.",
                run.working_directory
            ));
        }
        let script = self.scripts().join(format!("step-{}", step.index));
        let mut cmd = match shell_command(&run.shell, self.pwsh.as_deref(), &run.command, &script) {
            Ok(cmd) => cmd,
            Err(err) => return runner_error(err),
        };
        self.apply_env(&mut cmd);
        for (key, value) in job.env.iter().chain(step.env.iter()) {
            if !RESERVED_ENV.iter().any(|r| r.eq_ignore_ascii_case(key)) {
                cmd.env(key, value);
            }
        }
        if let Some(name) = self.step_files.as_ref().and_then(|f| f.path().file_name()) {
            let folder = self.seen(&name.to_string_lossy());
            for (variable, file) in FILES {
                cmd.env(variable, folder.join(file));
            }
        }
        self.run(cmd, &cwd, run.shell == "cmd", timeout_secs)
    }
}

/// This program, which starts the jail for a step.
fn jail_program() -> io::Result<PathBuf> {
    let this = std::env::current_exe()?;
    if cfg!(test) {
        // Unit tests are a different program. Cargo builds the real one beside them.
        let folder = this.parent().and_then(Path::parent).unwrap_or(&this);
        return Ok(folder.join("priism-actions.exe"));
    }
    Ok(this)
}

/// The command as Windows takes it. `raw` leaves the arguments as written,
/// which `cmd` needs. Nothing passed here contains a double quote otherwise.
fn command_line(cmd: &Command, raw: bool) -> String {
    let mut line = format!("\"{}\"", cmd.get_program().to_string_lossy());
    for arg in cmd.get_args().map(|a| a.to_string_lossy()) {
        line.push(' ');
        if raw || !arg.contains(' ') {
            line.push_str(&arg);
        } else {
            line.push_str(&format!("\"{arg}\""));
        }
    }
    line
}

/// A jail points TEMP at a folder that does not exist, whatever the settings
/// say, so it is set again inside. `cmd` passes the step's exit code on.
fn with_temp(line: &str, temp: &Path) -> String {
    format!(
        "\"{}\" /D /S /C \"set \"TEMP={temp}\"& set \"TMP={temp}\"& {line}\"",
        system32().join("cmd.exe").display(),
        temp = temp.display()
    )
}

/// Tool folders are readable in the jail, so they must not hold the owner's
/// files. `.cargo` holds registry logins beside its programs.
fn refuse_private_folder(folder: &Path) -> Result<(), String> {
    let folder = plain_path(fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf()));
    let home = dirs::home_dir().unwrap_or_default();
    let inside_cargo = folder.starts_with(home.join(".cargo"));
    if home.starts_with(&folder) || inside_cargo {
        return Err(format!(
            "A tool this job needs is in '{}', which also holds private files, so the jail cannot use it. Install the tool in its own folder.",
            folder.display()
        ));
    }
    Ok(())
}

fn git_works_in_jail() -> Result<(), String> {
    let git = git_root().ok_or("Git for Windows was not found.")?;
    let out = Command::new(git.join(r"cmd\git.exe"))
        .arg("--version")
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to check the Git version: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text.trim().trim_start_matches("git version ");
    let mut parts = version.split('.').map(|p| p.parse().unwrap_or(0));
    if (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= JAIL_GIT {
        return Ok(());
    }
    Err(format!(
        "This job uses bash, which needs Git for Windows {}.{} or newer to run in the jail. This computer has {version}. Update Git. If you trust this project, you can run it without the jail by adding --unsandboxed.",
        JAIL_GIT.0, JAIL_GIT.1
    ))
}

/// Where job folders are made. Windows refuses to rename files in a jail when
/// they are under its Temp folder, so jailed jobs use the app's own.
fn jobs_root(jailed: bool) -> Result<PathBuf, String> {
    if !jailed {
        return Ok(std::env::temp_dir());
    }
    let root = dirs::data_local_dir()
        .ok_or("Your local app data folder was not found.")?
        .join("dev.strangesystems.priism-actions")
        .join("jobs");
    ensure_private_dir(&root)?;
    Ok(root)
}

fn uses_python(job: &JobPlan) -> bool {
    job.steps.iter().any(|step| match &step.kind {
        StepKind::Run(run) => run
            .command
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
            .any(|word| {
                matches!(
                    word.trim_end_matches(".exe"),
                    "python" | "python3" | "pip" | "pip3"
                )
            }),
        _ => false,
    })
}

fn tool_exe(tool: &ResolvedTool) -> PathBuf {
    plain_path(tool.root_dir.join(&tool.executable_rel))
}

fn install_tool_requested(name: &str, version: Option<&str>) -> String {
    match version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => format!("{name}@{v}"),
        None => name.to_owned(),
    }
}

/// Safely reads a Go version file (`go.mod`, `go.work`, `.go-version`) inside
/// the materialized workspace, rejecting absolute paths, `..`, and symlink escapes.
fn read_go_version_file(work_dir: &Path, rel: &str) -> Result<String, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return Err(format!("Invalid go-version-file path '{rel}'."));
    }
    let rel_path = Path::new(trimmed);
    for comp in rel_path.components() {
        if !matches!(comp, Component::Normal(_) | Component::CurDir) {
            return Err(format!(
                "go-version-file path '{rel}' must stay inside the workspace."
            ));
        }
    }
    let canonical_work = fs::canonicalize(work_dir)
        .map_err(|e| format!("Failed to inspect workspace for go-version-file '{rel}': {e}"))?;
    let target = fs::canonicalize(work_dir.join(rel_path))
        .map_err(|e| format!("Failed to open go-version-file '{rel}': {e}"))?;
    if !target.starts_with(&canonical_work) {
        return Err(format!(
            "go-version-file path '{rel}' escapes the workspace."
        ));
    }
    let content = fs::read_to_string(&target)
        .map_err(|e| format!("Failed to read go-version-file '{rel}': {e}"))?;
    parse_go_version_file(&content)
        .map_err(|e| format!("Failed to parse go-version-file '{rel}': {e}"))
}

/// Copies a resolved single-binary tool (`uv.exe`, optional sibling `uvx.exe`,
/// or a `taiki-e/install-action` binary) into `staging_dir` outside `box/`.
/// Only that single binary is copied, so sibling files in private folders like
/// `%USERPROFILE%\.cargo` or `%USERPROFILE%\.local\bin` are never exposed.
fn stage_tool_bin(tool: &ResolvedTool, staging_dir: &Path) -> Result<PathBuf, String> {
    let exe = tool_exe(tool);
    if !exe.is_file() {
        return Err(format!(
            "Resolved {} executable '{}' was not found.",
            tool.kind.display_name(),
            exe.display()
        ));
    }
    let name = exe
        .file_name()
        .ok_or_else(|| format!("Resolved executable '{}' has no file name.", exe.display()))?;
    ensure_private_dir(staging_dir)?;
    let dest = staging_dir.join(name);
    fs::copy(&exe, &dest).map_err(|e| {
        format!(
            "Failed to stage {} executable '{}': {e}",
            tool.kind.display_name(),
            exe.display()
        )
    })?;
    if tool.kind == ToolKind::Uv {
        if let Some(parent) = exe.parent() {
            let sibling_name = if exe
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            {
                "uvx.exe"
            } else {
                "uvx"
            };
            let uvx = parent.join(sibling_name);
            if uvx.is_file() {
                fs::copy(&uvx, staging_dir.join(sibling_name))
                    .map_err(|e| format!("Failed to stage uvx executable '{}': {e}", uvx.display()))?;
            }
        }
    }
    Ok(dest)
}

fn system32() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
        .join("System32")
}

fn on_path(exe: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(exe))
        .find(|path| path.is_file())
}

/// Git for Windows' folder. Its `bash` is used by name because the `bash.exe`
/// in System32 and WindowsApps starts WSL instead.
fn git_root() -> Option<PathBuf> {
    let from_path = on_path("git.exe").and_then(|git| {
        git.ancestors()
            .find(|dir| dir.join(r"bin\bash.exe").is_file())
            .map(Path::to_path_buf)
    });
    from_path.or_else(|| {
        let installed = PathBuf::from(std::env::var_os("ProgramFiles")?).join("Git");
        installed
            .join(r"bin\bash.exe")
            .is_file()
            .then_some(installed)
    })
}

fn find_shell(shell: &str) -> Result<PathBuf, String> {
    match shell {
        "pwsh" => on_path("pwsh.exe")
            .or_else(|| {
                let path = PathBuf::from(std::env::var_os("ProgramFiles")?)
                    .join(r"PowerShell\7\pwsh.exe");
                path.is_file().then_some(path)
            })
            .ok_or_else(|| {
                "PowerShell 7 was not found. GitHub runs Windows steps in it unless the workflow names another shell. Install it with: winget install Microsoft.PowerShell"
                    .to_owned()
            }),
        "powershell" => Ok(system32().join(r"WindowsPowerShell\v1.0\powershell.exe")),
        "cmd" => Ok(system32().join("cmd.exe")),
        "bash" | "sh" => git_root()
            .map(|root| root.join("bin").join(format!("{shell}.exe")))
            .ok_or_else(|| {
                "Git for Windows was not found. It provides the bash shell this workflow uses."
                    .to_owned()
            }),
        other => Err(format!("Unsupported shell '{other}'.")),
    }
}

/// PowerShell from the Store or winget is a packaged app. Windows starts a
/// packaged app's children outside the job it runs in, so they would escape the
/// limits and outlive the step. The same files outside the package behave.
fn unpackaged_pwsh(found: PathBuf, cache_root: &Path) -> Result<PathBuf, String> {
    if !found.components().any(|c| c.as_os_str() == "WindowsApps") {
        return Ok(found);
    }
    let fail = |e: io::Error| format!("Failed to prepare PowerShell 7: {e}");
    let asked = Command::new(&found)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$PSHOME",
        ])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(fail)?;
    let source = PathBuf::from(String::from_utf8_lossy(&asked.stdout).trim());
    let Some(version) = source
        .file_name()
        .filter(|_| source.join("pwsh.exe").is_file())
    else {
        return Err("Failed to prepare PowerShell 7: its files were not found.".to_owned());
    };
    let tools = cache_root.join("tools");
    let ready = tools.join(version);
    if !ready.join("pwsh.exe").is_file() {
        ensure_private_dir(&tools)?;
        // Copy aside first, so an interrupted copy is never used.
        let staged = tempfile::tempdir_in(&tools).map_err(fail)?;
        copy_tree(&source, &staged.path().join("pwsh")).map_err(fail)?;
        fs::rename(staged.path().join("pwsh"), &ready).map_err(fail)?;
    }
    let ready = fs::canonicalize(ready.join("pwsh.exe")).map_err(fail)?;
    Ok(plain_path(ready))
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Writes the step to a script file and starts it the way GitHub's runner does.
fn shell_command(
    shell: &str,
    pwsh: Option<&Path>,
    command: &str,
    script: &Path,
) -> Result<Command, String> {
    let exe = match (shell, pwsh) {
        ("pwsh", Some(path)) => path.to_path_buf(),
        _ => find_shell(shell)?,
    };
    let mut cmd = Command::new(exe);
    let (path, text) = match shell {
        "pwsh" | "powershell" => {
            let path = script.with_extension("ps1");
            let quoted = path.to_string_lossy().replace('\'', "''");
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive"])
                .args(["-ExecutionPolicy", "Bypass", "-Command"])
                .arg(format!(". '{quoted}'"));
            // The byte order mark makes Windows PowerShell read the file as UTF-8.
            let text = format!(
                "\u{feff}$ErrorActionPreference = 'stop'\r\n{command}\r\nif ((Test-Path -LiteralPath variable:\\LASTEXITCODE)) {{ exit $LASTEXITCODE }}\r\n"
            );
            (path, text)
        }
        "cmd" => {
            let path = script.with_extension("cmd");
            cmd.raw_arg(format!(
                "/D /E:ON /V:OFF /S /C \"CALL \"{}\"\"",
                path.display()
            ));
            let lines: Vec<&str> = command.lines().collect();
            (path, format!("@echo off\r\n{}\r\n", lines.join("\r\n")))
        }
        _ => {
            let path = script.with_extension("sh");
            if shell == "bash" {
                cmd.args(["--noprofile", "--norc", "-eo", "pipefail"]);
            } else {
                cmd.arg("-e");
            }
            cmd.arg(path.to_string_lossy().replace('\\', "/"));
            (path, command.replace("\r\n", "\n"))
        }
    };
    fs::write(&path, text).map_err(|e| format!("Failed to write the step script: {e}"))?;
    Ok(cmd)
}

/// A Job Object. Closing it ends every process still inside it, so nothing
/// outlives the step even if Priism Actions itself is killed.
struct ProcessJob(OwnedHandle);

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl ProcessJob {
    fn new(limits: &ResourceLimits, jailed: bool) -> io::Result<Self> {
        // SAFETY: plain Win32 calls; every struct is zeroed, correctly sized and
        // outlives the call, and the new handle is owned right away.
        unsafe {
            let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(OwnedHandle::from_raw_handle(raw));

            let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            ext.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_JOB_MEMORY
                | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
            ext.BasicLimitInformation.ActiveProcessLimit = limits.tasks_max;
            ext.JobMemoryLimit = limits.memory_mib as usize * 1024 * 1024;
            job.set(JobObjectExtendedLimitInformation, &ext)?;

            let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
            if limits.cpu_cores < cores {
                let mut cpu: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = zeroed();
                cpu.ControlFlags =
                    JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
                // Hundredths of a percent of the whole machine.
                cpu.Anonymous.CpuRate = (limits.cpu_cores * 10_000 / cores).max(1);
                job.set(JobObjectCpuRateControlInformation, &cpu)?;
            }

            // Windows cannot start a jail inside a job that has these. The jail
            // sets its own, which are stricter.
            if jailed {
                return Ok(job);
            }
            let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: JOB_OBJECT_UILIMIT_EXITWINDOWS
                    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
            };
            job.set(JobObjectBasicUIRestrictions, &ui)?;
            Ok(job)
        }
    }

    fn raw(&self) -> HANDLE {
        self.0.as_raw_handle()
    }

    unsafe fn set<T>(&self, class: JOBOBJECTINFOCLASS, info: &T) -> io::Result<()> {
        check(SetInformationJobObject(
            self.raw(),
            class,
            (info as *const T).cast(),
            size_of::<T>() as u32,
        ))
    }

    /// Starts `cmd` already inside the job, so it cannot start anything first.
    fn spawn(&self, cmd: &mut Command) -> io::Result<Child> {
        let mut child = cmd
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        // SAFETY: the child's handle is valid while `child` lives.
        let started = check(unsafe { AssignProcessToJobObject(self.raw(), child.as_raw_handle()) })
            .and_then(|()| resume(child.id()));
        if let Err(err) = started {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        Ok(child)
    }

    fn kill(&self) {
        // SAFETY: the handle is owned and valid.
        unsafe { TerminateJobObject(self.raw(), 1) };
    }

    fn peak_memory(&self) -> usize {
        // SAFETY: the struct is zeroed and its size is passed.
        unsafe {
            let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
            QueryInformationJobObject(
                self.raw(),
                JobObjectExtendedLimitInformation,
                (&mut ext as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            );
            ext.PeakJobMemoryUsed
        }
    }
}

/// Resumes the only thread of a process created suspended.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: both handles are owned as soon as they are known to be valid, and
    // the entry's size field is set as the API requires.
    unsafe {
        let raw = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = OwnedHandle::from_raw_handle(raw);
        let mut entry: THREADENTRY32 = zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                if ResumeThread(thread.as_raw_handle()) == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            more = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
    }
    Err(io::Error::other("The new process has no thread."))
}

#[cfg(test)]
fn run_in_job(cmd: Command, limits: &ResourceLimits, timeout_secs: u64) -> StepOutcome {
    run_limited_with_callback(cmd, limits, timeout_secs, false, None)
}

fn run_limited_with_callback(
    mut cmd: Command,
    limits: &ResourceLimits,
    timeout_secs: u64,
    jailed: bool,
    on_chunk: Option<OutputCallback>,
) -> StepOutcome {
    let start = Instant::now();
    let deadline = Duration::from_secs(timeout_secs);
    // If a limit cannot be set, the step does not run.
    let job = match ProcessJob::new(limits, jailed) {
        Ok(job) => job,
        Err(e) => return runner_error(format!("Failed to set resource limits: {e}")),
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match job.spawn(&mut cmd) {
        Ok(child) => child,
        Err(e) => return runner_error(format!("Failed to start the step: {e}")),
    };
    // Close our copies of the pipe ends, or the readers would never finish.
    drop(cmd);

    let buffer = Arc::new(Mutex::new(TailBuffer::new(MAX_STEP_OUTPUT_BYTES)));
    let readers = [
        drain_with_callback(child.stdout.take(), Arc::clone(&buffer), on_chunk.clone()),
        drain_with_callback(child.stderr.take(), Arc::clone(&buffer), on_chunk),
    ];

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if start.elapsed() >= deadline => {
                timed_out = true;
                job.kill();
                break child.wait();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => break Err(e),
        }
    };
    let peak = job.peak_memory();
    // Ends servers and other processes the step left running.
    job.kill();
    for reader in readers {
        let _ = reader.join();
    }
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let (mut output, truncated) = Arc::try_unwrap(buffer)
        .ok()
        .and_then(|m| m.into_inner().ok())
        .map(TailBuffer::finish)
        .unwrap_or_default();

    let mut note = |text: String| {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&text);
    };
    let (status, exit_code, failure_kind) = match status {
        _ if timed_out => {
            note(format!("Step exceeded timeout limit of {timeout_secs}s."));
            (StepStatus::RunnerError, None, Some(FailureKind::Runner))
        }
        Err(e) => {
            note(format!("Failed waiting for the step: {e}"));
            (StepStatus::RunnerError, None, Some(FailureKind::Runner))
        }
        Ok(s) if s.success() => (StepStatus::Passed, Some(0), None),
        Ok(s) => {
            // Windows refuses memory at the limit instead of ending the process.
            let limit = limits.memory_mib as usize * 1024 * 1024;
            if peak >= limit / 100 * 95 {
                note(format!(
                    "The step used up its {} MiB memory limit. Raise it with --memory-mib.",
                    limits.memory_mib
                ));
            }
            (StepStatus::Failed, s.code(), Some(FailureKind::Project))
        }
    };
    StepOutcome {
        status,
        exit_code,
        failure_kind,
        elapsed_ms,
        output,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isolation::hosts::HostRegistry;
    use crate::workflow::browser::BrowserProfileConfig;
    use crate::workflow::exec::{execute_workflow_plan, WorkflowRunResult};
    use crate::workflow::plan_from_snapshot;

    fn run(yaml: &str, limits: ResourceLimits) -> WorkflowRunResult {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".github/workflows")).unwrap();
        fs::create_dir_all(repo.join("sub dir")).unwrap();
        fs::write(repo.join(".github/workflows/ci.yml"), yaml).unwrap();
        fs::write(repo.join("sub dir/in.txt"), "from the commit\n").unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: "HEAD".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
        };
        let plan = plan_from_snapshot(&req).unwrap();
        assert!(plan.launchable, "{:?}", plan.diagnostics);
        let options = ExecOptions {
            allow_network_prep: false,
            // The jail needs the real program, so tests/windows_jail.rs covers it.
            allow_unsandboxed: true,
            limits,
            cache_root: tmp.path().join("cache"),
            selected_jobs: None,
            browser: BrowserProfileConfig::default(),
            artifacts_dir: Some(tmp.path().join("artifacts")),
            host_registry: HostRegistry::default(),
        };
        execute_workflow_plan(&plan, &req, "test", &options, &WindowsStepRunner)
    }

    fn outputs(result: &WorkflowRunResult) -> String {
        result.jobs[0]
            .steps
            .iter()
            .map(|s| {
                format!(
                    "[{} {:?} {:?}] {}\n",
                    s.index, s.status, s.exit_code, s.output
                )
            })
            .collect()
    }

    #[test]
    fn steps_and_jobs_pass_values_on() {
        let yaml = r#"
on: push
env:
  SHARED: ${{ github.event_name }}
jobs:
  first:
    runs-on: ${{ matrix.os }}
    strategy:
      matrix:
        os: [windows-latest]
        lenient: [true]
    outputs:
      tag: ${{ steps.make.outputs.tag }}
    defaults:
      run:
        shell: pwsh
    steps:
      - uses: actions/checkout@v4
      - uses: actions/cache@v4
        id: cache
        with:
          path: x
          key: ${{ hashFiles('**/x') }}
      - id: make
        if: steps.cache.outputs.cache-hit != 'true' && matrix.lenient
        run: |
          mkdir tools | Out-Null
          "@echo from-added-path" | Set-Content tools/my-tool.cmd
          "tag=v1.2" >> $env:GITHUB_OUTPUT
          "LATER=set by a step" >> $env:GITHUB_ENV
          "SHARED=changed" >> $env:GITHUB_ENV
          "$env:GITHUB_WORKSPACE/tools" >> $env:GITHUB_PATH
          "summary text" >> $env:GITHUB_STEP_SUMMARY
          "root=$('${{ github.workspace }}' -eq $env:GITHUB_WORKSPACE)"
      - id: fails
        continue-on-error: true
        run: exit 3
      - env:
          OWN: ${{ env.LATER }}!
        run: |
          my-tool
          "[$env:SHARED] [$env:OWN] [${{ steps.fails.outcome }}] [${{ steps.fails.conclusion }}]"
          "[$env:GITHUB_REPOSITORY_OWNER] [$env:GITHUB_ACTIONS]"
  second:
    needs: first
    if: needs.first.outputs.tag == 'v1.2'
    runs-on: windows-latest
    steps:
      - shell: cmd
        run: echo got ${{ needs.first.outputs.tag }} and %SHARED%
  never:
    needs: first
    if: needs.first.outputs.tag == 'other'
    runs-on: windows-latest
    steps:
      - run: exit 1
"#;
        let result = run(yaml, ResourceLimits::default());
        let log = outputs(&result);
        assert!(result.passed, "{log}");
        assert!(log.contains("summary text"), "{log}");
        assert!(log.contains("root=True"), "{log}");
        assert!(log.contains("from-added-path"), "{log}");
        assert!(
            log.contains("[changed] [set by a step!] [failure] [success]"),
            "{log}"
        );
        let second = &result.jobs[1].steps[0].output;
        assert!(second.contains("got v1.2 and push"), "{second}");
        assert_eq!(result.jobs[2].steps[0].status, StepStatus::Skipped);
    }

    const SHELLS: &str = r#"
on: push
jobs:
  win:
    runs-on: windows-latest
    env:
      GREETING: hello
      USERPROFILE: C:\elsewhere
    steps:
      - uses: actions/checkout@v4
      - shell: powershell
        working-directory: sub dir
        run: |
          Get-Content in.txt
          Set-Content -Encoding utf8 ../out.txt "naïve $env:GREETING"
          "profile=$env:USERPROFILE leaked=[$env:CARGO_MANIFEST_DIR]"
      - shell: cmd
        run: |
          echo "quoted & kept" %GREETING%
          if not exist out.txt exit /b 9
      - shell: bash
        run: |
          grep -c naïve out.txt
          node_path=$(command -v git) && echo "git at $node_path"
      - uses: actions/upload-artifact@v4
        with:
          name: out
          path: out.txt
      - shell: bash
        run: |
          false | true
          echo unreachable
"#;

    #[test]
    fn runs_every_shell_in_one_workspace_with_a_clean_environment() {
        let result = run(SHELLS, ResourceLimits::workflow_default());
        let log = outputs(&result);
        let steps = &result.jobs[0].steps;
        for step in &steps[..5] {
            assert_eq!(step.status, StepStatus::Passed, "{log}");
        }
        assert!(steps[1].output.contains("from the commit"), "{log}");
        assert!(steps[1].output.contains("leaked=[]"), "{log}");
        assert!(steps[1].output.contains("priism-job-"), "{log}");
        assert!(steps[2].output.contains("\"quoted & kept\" hello"), "{log}");
        assert!(steps[3].output.starts_with('1'), "{log}");
        assert_eq!(result.artifacts.len(), 1, "{log}");
        // `pipefail` is on, as on GitHub, and a project failure is not a runner failure.
        assert_eq!(steps[5].status, StepStatus::Failed, "{log}");
        assert_eq!(steps[5].failure_kind, Some(FailureKind::Project));
        assert!(!steps[5].output.contains("unreachable"), "{log}");
    }

    fn powershell(script: &str) -> Command {
        let mut cmd = Command::new(find_shell("powershell").unwrap());
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        cmd
    }

    fn is_running(pid: &str) -> bool {
        let out = Command::new(system32().join("tasklist.exe"))
            .args(["/NH", "/FI", &format!("PID eq {pid}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(pid)
    }

    #[test]
    fn a_step_leaves_no_processes_behind() {
        let limits = ResourceLimits::workflow_default();
        let start_child = "$p = Start-Process ping -ArgumentList '-n','60','127.0.0.1' -PassThru -WindowStyle Hidden; Write-Output \"pid=$($p.Id)\"";
        let pid = |o: &StepOutcome| {
            let rest = o
                .output
                .split("pid=")
                .nth(1)
                .unwrap_or_else(|| panic!("{o:?}"));
            rest.split_whitespace().next().unwrap().to_owned()
        };

        let finished = run_in_job(powershell(start_child), &limits, 60);
        assert_eq!(finished.status, StepStatus::Passed, "{finished:?}");
        assert!(!is_running(&pid(&finished)));

        let script = format!("{start_child}; Start-Sleep 60");
        let stopped = run_in_job(powershell(&script), &limits, 6);
        assert_eq!(stopped.status, StepStatus::RunnerError, "{stopped:?}");
        assert!(stopped.output.contains("exceeded timeout"), "{stopped:?}");
        assert!(stopped.elapsed_ms < 20_000, "{stopped:?}");
        assert!(!is_running(&pid(&stopped)));
    }

    /// Only proves something where PowerShell 7 is the packaged kind.
    #[test]
    fn packaged_powershell_leaves_no_processes_behind() {
        let Ok(found) = find_shell("pwsh") else {
            eprintln!("skipped: PowerShell 7 is not installed");
            return;
        };
        let cache = tempfile::tempdir().unwrap();
        let pwsh = unpackaged_pwsh(found, cache.path()).unwrap();
        let mut cmd = Command::new(&pwsh);
        cmd.args(["-NoProfile", "-NonInteractive", "-Command"]).arg("$p = Start-Process ping -ArgumentList '-n','60','127.0.0.1' -PassThru -WindowStyle Hidden; \"pid=$($p.Id)\"");
        let outcome = run_in_job(cmd, &ResourceLimits::workflow_default(), 60);
        assert_eq!(outcome.status, StepStatus::Passed, "{outcome:?}");
        let pid = outcome.output.split("pid=").nth(1).unwrap().trim();
        assert!(!is_running(pid), "{outcome:?}");
    }

    #[test]
    fn enforces_memory_and_process_limits() {
        let limits = ResourceLimits {
            cpu_cores: 1,
            memory_mib: 256,
            timeout_secs: 60,
            tasks_max: 16,
        };
        let hungry = "$ErrorActionPreference='stop'; $a = New-Object byte[] 400MB; 'got it'";
        let outcome = run_in_job(powershell(hungry), &limits, 60);
        assert_eq!(outcome.status, StepStatus::Failed, "{outcome:?}");
        assert!(
            outcome.output.contains("256 MiB memory limit"),
            "{outcome:?}"
        );

        let many = "$n = 0; 1..30 | % { try { Start-Process ping -ArgumentList '-n','30','127.0.0.1' -WindowStyle Hidden -ErrorAction Stop; $n++ } catch {} }; \"started=$n\"";
        let outcome = run_in_job(powershell(many), &limits, 60);
        let started: u32 = outcome
            .output
            .split("started=")
            .nth(1)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or_else(|| panic!("{outcome:?}"));
        assert!((1..16).contains(&started), "{outcome:?}");
    }

    struct EnvGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set_path(key: &'static str, value: &Path) -> Self {
            let prev = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn compile_fake_exe(out_exe: &Path, line: &str) {
        if let Some(parent) = out_exe.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let src = out_exe.with_extension("rs");
        fs::write(&src, format!("fn main() {{ println!({line:?}); }}\n")).unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let out = Command::new(rustc)
            .arg(&src)
            .arg("-o")
            .arg(out_exe)
            .output()
            .unwrap();
        let _ = fs::remove_file(&src);
        assert!(
            out.status.success(),
            "rustc failed for {}: {}",
            out_exe.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_with_repo_files(
        yaml: &str,
        files: &[(&str, &str)],
        allow_network_prep: bool,
    ) -> WorkflowRunResult {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".github/workflows")).unwrap();
        fs::write(repo.join(".github/workflows/ci.yml"), yaml).unwrap();
        for (rel, content) in files {
            let path = repo.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: "HEAD".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
        };
        let plan = plan_from_snapshot(&req).unwrap();
        assert!(plan.launchable, "{:?}", plan.diagnostics);
        let options = ExecOptions {
            allow_network_prep,
            allow_unsandboxed: true,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().join("cache"),
            selected_jobs: None,
            browser: BrowserProfileConfig::default(),
            artifacts_dir: None,
            host_registry: HostRegistry::default(),
        };
        execute_workflow_plan(&plan, &req, "test", &options, &WindowsStepRunner)
    }

    #[test]
    fn setup_go_resolves_version_file_and_sets_env() {
        let fake = tempfile::tempdir().unwrap();
        let go_root = fake.path().join("go-1.23.4");
        compile_fake_exe(
            &go_root.join("bin/go.exe"),
            "go version go1.23.4 windows/amd64",
        );
        let _guard = EnvGuard::set_path("PRIISM_GO_DIRS", &go_root);

        let yaml = r#"
on: push
jobs:
  go-job:
    runs-on: windows-latest
    env:
      GOPROXY: https://example.invalid
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-go@v5
        with:
          go-version-file: go.mod
      - shell: pwsh
        run: |
          go version
          "GOROOT=$env:GOROOT"
          "GOPATH=$env:GOPATH"
          "GOCACHE=$env:GOCACHE"
          "GOMODCACHE=$env:GOMODCACHE"
          "GOTOOLCHAIN=$env:GOTOOLCHAIN"
          "GOTELEMETRY=$env:GOTELEMETRY"
          "GOPROXY=$env:GOPROXY"
"#;
        let result = run_with_repo_files(yaml, &[("go.mod", "module example.com/app\n\ngo 1.23\n")], false);
        let log = outputs(&result);
        assert!(result.passed, "{log}");
        assert!(log.contains("Go 1.23.4 is ready."), "{log}");
        assert!(log.contains("go version go1.23.4 windows/amd64"), "{log}");
        assert!(log.contains("GOTOOLCHAIN=local"), "{log}");
        assert!(log.contains("GOTELEMETRY=off"), "{log}");
        assert!(log.contains("GOPROXY=off"), "{log}");
        assert!(log.contains("home\\gopath"), "{log}");
        assert!(log.contains("home\\cache\\go-build"), "{log}");
        assert!(log.contains("home\\cache\\go-mod"), "{log}");
    }

    #[test]
    fn setup_uv_stages_binaries_and_sets_offline_env() {
        let fake = tempfile::tempdir().unwrap();
        let private_dir = fake.path().join("private-bin");
        compile_fake_exe(&private_dir.join("uv.exe"), "uv 0.5.14");
        compile_fake_exe(&private_dir.join("uvx.exe"), "uvx 0.5.14");
        fs::write(private_dir.join("credentials.toml"), "secret-token").unwrap();
        let _guard = EnvGuard::set_path("PRIISM_UV_DIRS", &private_dir);

        let yaml = r#"
on: push
jobs:
  uv-job:
    runs-on: windows-latest
    env:
      UV_OFFLINE: "0"
    steps:
      - uses: actions/checkout@v4
      - uses: astral-sh/setup-uv@v5
        with:
          version: "0.5.14"
      - shell: pwsh
        run: |
          uv --version
          uvx --version
          $uvDir = Split-Path (Get-Command uv.exe).Source
          "UV_DIR=$uvDir"
          "HAS_SECRET=$(Test-Path (Join-Path $uvDir 'credentials.toml'))"
          "UV_NO_CONFIG=$env:UV_NO_CONFIG"
          "UV_OFFLINE=$env:UV_OFFLINE"
          "UV_PYTHON_DOWNLOADS=$env:UV_PYTHON_DOWNLOADS"
          "UV_CACHE_DIR=$env:UV_CACHE_DIR"
          "UV_PYTHON_INSTALL_DIR=$env:UV_PYTHON_INSTALL_DIR"
"#;
        let result = run_with_repo_files(yaml, &[], false);
        let log = outputs(&result);
        assert!(result.passed, "{log}");
        assert!(log.contains("uv 0.5.14 is ready."), "{log}");
        assert!(log.contains("uvx 0.5.14"), "{log}");
        assert!(log.contains("tools\\bin"), "{log}");
        assert!(log.contains("HAS_SECRET=False"), "{log}");
        assert!(log.contains("UV_NO_CONFIG=1"), "{log}");
        assert!(log.contains("UV_OFFLINE=1"), "{log}");
        assert!(log.contains("UV_PYTHON_DOWNLOADS=never"), "{log}");
        assert!(log.contains("home\\cache\\uv"), "{log}");
        assert!(log.contains("home\\uv-python"), "{log}");
    }

    #[test]
    fn install_action_stages_binary_without_exposing_sibling_secret() {
        let fake = tempfile::tempdir().unwrap();
        let private_dir = fake.path().join("simulated-cargo-bin");
        compile_fake_exe(&private_dir.join("cargo-nextest.exe"), "cargo-nextest 0.9.72");
        fs::write(private_dir.join("credentials.toml"), "do-not-expose").unwrap();
        let _guard = EnvGuard::set_path("PRIISM_TOOL_DIRS", &private_dir);

        let yaml = r#"
on: push
jobs:
  tool-job:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - uses: taiki-e/install-action@v2
        with:
          tool: nextest@0.9.72
      - shell: pwsh
        run: |
          cargo-nextest --version
          $toolDir = Split-Path (Get-Command cargo-nextest.exe).Source
          "TOOL_DIR=$toolDir"
          "HAS_SECRET=$(Test-Path (Join-Path $toolDir 'credentials.toml'))"
"#;
        let result = run_with_repo_files(yaml, &[], false);
        let log = outputs(&result);
        assert!(result.passed, "{log}");
        assert!(log.contains("cargo-nextest 0.9.72 is ready."), "{log}");
        assert!(log.contains("tools\\bin"), "{log}");
        assert!(log.contains("HAS_SECRET=False"), "{log}");

        // Direct unit check on staging helper: only the binary is copied into staging.
        let staging = tempfile::tempdir().unwrap();
        let resolved = ResolvedTool {
            kind: ToolKind::CliTool,
            requested: "nextest@0.9.72".to_owned(),
            resolved_version: "0.9.72".to_owned(),
            root_dir: private_dir.clone(),
            executable_rel: PathBuf::from("cargo-nextest.exe"),
            package_manager_rel: None,
            is_system_usr: false,
        };
        let staged = stage_tool_bin(&resolved, staging.path()).unwrap();
        assert!(staged.is_file());
        assert!(!staging.path().join("credentials.toml").exists());
    }

    #[test]
    fn read_go_version_file_rejects_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("go.mod"), "module x\n\ngo 1.22.5\n").unwrap();
        assert_eq!(
            read_go_version_file(tmp.path(), "go.mod").unwrap(),
            "1.22.5"
        );
        assert!(read_go_version_file(tmp.path(), "../go.mod").is_err());
        assert!(read_go_version_file(tmp.path(), "/etc/passwd").is_err());
        assert!(read_go_version_file(tmp.path(), r"\windows\win.ini").is_err());
    }
}
