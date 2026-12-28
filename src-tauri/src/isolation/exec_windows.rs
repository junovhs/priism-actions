//! Native Windows step runner.
//!
//! Each step runs in its own Job Object, which enforces the memory, CPU and
//! process limits and ends every process the step started. Steps get a cleared
//! environment, a temporary workspace and a temporary profile folder.
//!
//! This is not a sandbox. Steps run as the signed-in account and can reach its
//! files and the network, so a run needs `allow_unsandboxed`.

use super::exec_common::{
    download_artifact, drain, materialize_snapshot, passed, plain_path, runner_error,
    upload_artifact, validate_working_dir, TailBuffer,
};
use super::{ensure_private_dir, JobCacheLayout};
use crate::workflow::artifacts::{ArtifactRecord, ArtifactStore};
use crate::workflow::exec::{
    ExecOptions, FailureKind, JobSession, ResolvedToolSummary, StepOutcome, StepRunner, StepStatus,
    MAX_STEP_OUTPUT_BYTES,
};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::snapshot::SnapshotRequest;
use crate::workflow::toolchain::{HostToolResolver, ResolvedTool, ToolKind, ToolResolver};
use crate::workflow::{HostOs, JobPlan, RunSpec, StepKind, StepPlan, ToolSetupSpec, WorkflowPlan};
use std::fs;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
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

const NEEDS_CONSENT: &str = "Windows jobs run as your Windows account. They can reach your files and the network, unlike Linux jobs, which run in a sandbox. If you trust this project, run it again with --unsandboxed.";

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
    "CI",
    "SystemRoot",
    "ComSpec",
    "VIRTUAL_ENV",
];

pub struct WindowsStepRunner;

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
        if !options.allow_unsandboxed {
            return Err(NEEDS_CONSENT.to_owned());
        }
        if options.browser.enabled {
            return Err("The browser profile is only available for Linux jobs.".to_owned());
        }

        // Find every tool and shell first, so a missing one stops the job
        // before any of it runs and all of them are listed together.
        let resolver = HostToolResolver::new();
        let mut missing = Vec::new();
        let mut tools: Vec<ResolvedTool> = Vec::new();
        for setup in &job.tool_setups {
            let (kind, version) = match setup {
                ToolSetupSpec::Python(s) => (ToolKind::Python, &s.python_version),
                ToolSetupSpec::Node(s) => (ToolKind::Node, &s.node_version),
                ToolSetupSpec::Rust(s) => (ToolKind::Rust, &s.toolchain),
            };
            if tools.iter().any(|t| t.kind == kind) {
                continue;
            }
            match resolver.resolve(kind, version) {
                Ok(tool) => tools.push(tool),
                Err(err) => missing.push(err),
            }
        }
        let resolved_tools = tools
            .iter()
            .map(|t| ResolvedToolSummary {
                kind: t.kind,
                requested: t.requested.clone(),
                resolved_version: t.resolved_version.clone(),
            })
            .collect();
        let mut pwsh = None;
        for step in &job.steps {
            if let StepKind::Run(run) = &step.kind {
                match find_shell(&run.shell) {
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

        let pwsh = pwsh
            .map(|path| unpackaged_pwsh(path, &options.cache_root))
            .transpose()?;

        let temp_root = plain_path(
            fs::canonicalize(std::env::temp_dir())
                .map_err(|e| format!("Failed to open the temporary folder: {e}"))?,
        );
        let job_tmp = tempfile::Builder::new()
            .prefix("priism-job-")
            .tempdir_in(temp_root)
            .map_err(|e| format!("Failed to create the job folder: {e}"))?;
        let session = WindowsJobSession {
            cache: JobCacheLayout::for_job(&options.cache_root, scope, &job.id)?,
            limits: effective_limits.clone(),
            tools,
            pwsh,
            store: match &options.artifacts_dir {
                Some(dir) => Some(ArtifactStore::new(dir.clone())?),
                None => None,
            },
            uploaded: Vec::new(),
            resolved_tools,
            venv_ready: false,
            job_tmp,
        };
        for dir in [
            "work",
            "temp",
            "scripts",
            "home/AppData/Roaming",
            "home/AppData/Local",
        ] {
            ensure_private_dir(&session.dir(dir))?;
        }
        materialize_snapshot(req, &session.dir("work"))?;
        Ok(Box::new(session))
    }
}

struct WindowsJobSession {
    job_tmp: TempDir,
    cache: JobCacheLayout,
    limits: ResourceLimits,
    tools: Vec<ResolvedTool>,
    pwsh: Option<PathBuf>,
    store: Option<ArtifactStore>,
    uploaded: Vec<ArtifactRecord>,
    resolved_tools: Vec<ResolvedToolSummary>,
    venv_ready: bool,
}

impl JobSession for WindowsJobSession {
    fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
        self.resolved_tools.clone()
    }

    fn artifacts(&self) -> Vec<ArtifactRecord> {
        self.uploaded.clone()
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
                self.run_shell(job, step, run, left)
            }
            StepKind::UnsupportedAction { uses, .. } => {
                runner_error(format!("Unsupported action '{uses}'."))
            }
        }
    }
}

impl WindowsJobSession {
    fn dir(&self, name: &str) -> PathBuf {
        name.split('/')
            .fold(self.job_tmp.path().to_path_buf(), |p, part| p.join(part))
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

    fn ensure_venv(&mut self, timeout_secs: u64) -> Result<(), StepOutcome> {
        if self.venv_ready {
            return Ok(());
        }
        let Some(python) = self.tool(ToolKind::Python) else {
            return Err(runner_error("Python was not found."));
        };
        let mut cmd = Command::new(tool_exe(python));
        cmd.args(["-m", "venv"]).arg(self.dir("venv"));
        self.apply_env(&mut cmd);
        cmd.current_dir(self.dir("temp"));
        let outcome = run_in_job(cmd, &self.limits, timeout_secs);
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

        let mut path = Vec::new();
        if self.venv_ready {
            path.push(self.dir("venv/Scripts"));
        }
        for tool in &self.tools {
            if let Some(bin) = tool_exe(tool).parent() {
                path.push(bin.to_path_buf());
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

        let home = self.dir("home");
        let home_text = home.to_string_lossy().into_owned();
        if let Some((drive, rest)) = home_text.split_once(':') {
            cmd.env("HOMEDRIVE", format!("{drive}:"))
                .env("HOMEPATH", rest);
        }
        cmd.env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("APPDATA", self.dir("home/AppData/Roaming"))
            .env("LOCALAPPDATA", self.dir("home/AppData/Local"))
            .env("TEMP", self.dir("temp"))
            .env("TMP", self.dir("temp"))
            .env("RUNNER_TEMP", self.dir("temp"))
            .env("RUNNER_OS", "Windows")
            .env("GITHUB_WORKSPACE", self.dir("work"))
            .env("GITHUB_ACTIONS", "true")
            .env("CI", "true")
            // Downloads are kept per repository and job, away from your own caches.
            .env("npm_config_cache", &self.cache.npm_cache)
            .env("npm_config_update_notifier", "false")
            .env("PIP_CACHE_DIR", &self.cache.pip_http)
            .env("PIP_DISABLE_PIP_VERSION_CHECK", "1")
            .env("PYTHONNOUSERSITE", "1")
            .env("CARGO_HOME", self.cache.root.join("cargo"));
        if self.venv_ready {
            cmd.env("VIRTUAL_ENV", self.dir("venv"));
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
        let mut cwd = self.dir("work");
        if rel != "." {
            cwd.extend(Path::new(&rel).components());
        }
        if !cwd.is_dir() {
            return runner_error(format!(
                "Working directory '{}' does not exist in checked-out snapshot.",
                run.working_directory
            ));
        }
        let script = self.dir("scripts").join(format!("step-{}", step.index));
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
        cmd.current_dir(cwd);
        run_in_job(cmd, &self.limits, timeout_secs)
    }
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
    fn new(limits: &ResourceLimits) -> io::Result<Self> {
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

fn run_in_job(mut cmd: Command, limits: &ResourceLimits, timeout_secs: u64) -> StepOutcome {
    let start = Instant::now();
    let deadline = Duration::from_secs(timeout_secs);
    // If a limit cannot be set, the step does not run.
    let job = match ProcessJob::new(limits) {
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
        drain(child.stdout.take(), Arc::clone(&buffer)),
        drain(child.stderr.take(), Arc::clone(&buffer)),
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

    fn run(yaml: &str, allow_unsandboxed: bool, limits: ResourceLimits) -> WorkflowRunResult {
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
            allow_unsandboxed,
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
        let result = run(SHELLS, true, ResourceLimits::workflow_default());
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

    #[test]
    fn refuses_to_run_without_consent() {
        let result = run(SHELLS, false, ResourceLimits::workflow_default());
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Runner));
        let text = crate::workflow::exec::format_run_text(&result);
        assert!(text.contains("--unsandboxed"), "{text}");
        assert!(!text.contains("from the commit"), "{text}");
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
}
