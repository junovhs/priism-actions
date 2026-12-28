//! Linux per-step workflow executor using read-only pinned snapshots,
//! disposable job workspaces, ISS-16 isolated dependency caches, and
//! offline `systemd-run --user` + `/usr/bin/bwrap` sandboxes.

use super::{
    default_backend, ensure_private_dir, prepare_workflow_jobs, JobCacheLayout, JobPrepStatus,
    PrepPolicy,
};
use crate::workflow::artifacts::{ArtifactRecord, ArtifactStore};
use crate::workflow::browser::{resolve_browser_runtime, ResolvedBrowserRuntime};
use crate::workflow::exec::{
    truncate_output_tail, ExecOptions, FailureKind, JobSession, ResolvedToolSummary, StepOutcome,
    StepRunner, StepStatus, MAX_STEP_OUTPUT_BYTES,
};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::snapshot::{SnapshotRequest, MAX_ARCHIVE_EXPANDED_BYTES};
use crate::workflow::toolchain::{HostToolResolver, ResolvedTool, ToolKind, ToolResolver};
use crate::workflow::{JobPlan, StepKind, StepPlan, ToolSetupSpec, WorkflowPlan};
use flate2::read::GzDecoder;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tar::{Archive, EntryType};
use tempfile::TempDir;

const PYTHON_MOUNT: &str = "/opt/priism/python";
const NODE_MOUNT: &str = "/opt/priism/node";
const RUST_MOUNT: &str = "/opt/priism/rust";
const PLAYWRIGHT_MOUNT: &str = "/opt/priism/playwright";
const BROWSER_MIN_TASKS_MAX: u32 = 512;

static STEP_UNIT_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_step_unit_name() -> String {
    let seq = STEP_UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("priism-step-{}-{}", std::process::id(), seq)
}

const RESERVED_ENV_KEYS: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "RUNNER_TEMP",
    "GITHUB_WORKSPACE",
    "RUNNER_OS",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "PIP_CONFIG_FILE",
    "PIP_NO_INDEX",
    "PIP_FIND_LINKS",
    "PIP_CACHE_DIR",
    "PIP_NO_INPUT",
    "PIP_DISABLE_PIP_VERSION_CHECK",
    "PYTHONNOUSERSITE",
    "VIRTUAL_ENV",
    "npm_config_offline",
    "npm_config_cache",
    "npm_config_userconfig",
    "npm_config_globalconfig",
    "npm_config_audit",
    "npm_config_fund",
    "npm_config_update_notifier",
    "PLAYWRIGHT_BROWSERS_PATH",
    "PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD",
    "LD_LIBRARY_PATH",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_NET_OFFLINE",
    "RUSTUP_HOME",
];

pub struct LinuxStepRunner;

impl StepRunner for LinuxStepRunner {
    fn open_job(
        &self,
        plan: &WorkflowPlan,
        job: &JobPlan,
        req: &SnapshotRequest,
        scope: &str,
        effective_limits: &ResourceLimits,
        options: &ExecOptions,
    ) -> Result<Box<dyn JobSession>, String> {
        if job.runner.host_os != crate::workflow::HostOs::Linux {
            let os_name = match job.runner.host_os {
                crate::workflow::HostOs::Windows => "windows",
                crate::workflow::HostOs::Macos => "macos",
                crate::workflow::HostOs::Unsupported => "unsupported",
                crate::workflow::HostOs::Linux => unreachable!(),
            };
            return Err(format!(
                "LinuxStepRunner cannot execute '{os_name}' job '{}' locally; remote host-adapter execution for '{os_name}' is not implemented on this host.",
                job.id
            ));
        }

        let browser_runtime = if options.browser.enabled {
            Some(resolve_browser_runtime(&options.browser)?)
        } else {
            None
        };

        let job_tmp = tempfile::Builder::new()
            .prefix("priism-job-")
            .tempdir()
            .map_err(|e| format!("Failed to create disposable job temp dir: {e}"))?;
        let work_dir = job_tmp.path().join("work");
        let venv_dir = job_tmp.path().join("venv");
        let runner_temp_dir = job_tmp.path().join("runner-temp");
        let cargo_target_dir = job_tmp.path().join("cargo-target");
        let cargo_home_dir = job_tmp.path().join("cargo-home");
        let hosts_file = job_tmp.path().join("hosts");
        ensure_private_dir(&work_dir)?;
        ensure_private_dir(&venv_dir)?;
        ensure_private_dir(&runner_temp_dir)?;
        ensure_private_dir(&cargo_target_dir)?;
        ensure_private_dir(&cargo_home_dir)?;
        fs::write(&hosts_file, "127.0.0.1 localhost\n::1 localhost\n")
            .map_err(|e| format!("Failed to write synthetic /etc/hosts: {e}"))?;

        materialize_snapshot(req, &work_dir)?;

        let resolver = HostToolResolver::new();
        let backend = default_backend();
        let prep_policy = PrepPolicy {
            allow_network_fetch: options.allow_network_prep,
            limits: effective_limits.clone(),
            cache_root: options.cache_root.clone(),
        };

        let prep_report = prepare_workflow_jobs(
            plan,
            req,
            scope,
            Some(&job.id),
            &prep_policy,
            &resolver,
            backend.as_ref(),
        )?;

        let job_prep = prep_report.jobs.into_iter().find(|r| r.job_id == job.id);

        if let Some(ref report) = job_prep {
            if report.status == JobPrepStatus::Failed {
                return Err(format!(
                    "Dependency preparation failed for job '{}':\n{}",
                    job.id,
                    report.errors.join("\n")
                ));
            }
        }

        let cache = JobCacheLayout::for_job(&options.cache_root, scope, &job.id)?;

        let mut python_tool: Option<ResolvedTool> = None;
        let mut node_tool: Option<ResolvedTool> = None;
        let mut rust_tool: Option<ResolvedTool> = None;
        let mut resolved_tools = Vec::new();

        for setup in &job.tool_setups {
            match setup {
                ToolSetupSpec::Python(spec) if python_tool.is_none() => {
                    let tool = resolver.resolve(ToolKind::Python, &spec.python_version)?;
                    resolved_tools.push(ResolvedToolSummary {
                        kind: ToolKind::Python,
                        requested: tool.requested.clone(),
                        resolved_version: tool.resolved_version.clone(),
                    });
                    python_tool = Some(tool);
                }
                ToolSetupSpec::Node(spec) if node_tool.is_none() => {
                    let tool = resolver.resolve(ToolKind::Node, &spec.node_version)?;
                    resolved_tools.push(ResolvedToolSummary {
                        kind: ToolKind::Node,
                        requested: tool.requested.clone(),
                        resolved_version: tool.resolved_version.clone(),
                    });
                    node_tool = Some(tool);
                }
                ToolSetupSpec::Rust(spec) if rust_tool.is_none() => {
                    let tool = resolver.resolve(ToolKind::Rust, &spec.toolchain)?;
                    resolved_tools.push(ResolvedToolSummary {
                        kind: ToolKind::Rust,
                        requested: tool.requested.clone(),
                        resolved_version: tool.resolved_version.clone(),
                    });
                    rust_tool = Some(tool);
                }
                _ => {}
            }
        }

        let artifacts_store = match options.artifacts_dir.as_ref() {
            Some(dir) => Some(ArtifactStore::new(dir.clone())?),
            None => None,
        };

        Ok(Box::new(LinuxJobSession {
            _job_tmp: job_tmp,
            work_dir,
            venv_dir,
            runner_temp_dir,
            cargo_target_dir,
            cargo_home_dir,
            hosts_file,
            cache,
            limits: effective_limits.clone(),
            python_tool,
            node_tool,
            rust_tool,
            browser_runtime,
            artifacts_store,
            uploaded_artifacts: Vec::new(),
            resolved_tools,
            venv_ready: false,
        }))
    }
}

struct LinuxJobSession {
    _job_tmp: TempDir,
    work_dir: PathBuf,
    venv_dir: PathBuf,
    runner_temp_dir: PathBuf,
    cargo_target_dir: PathBuf,
    cargo_home_dir: PathBuf,
    hosts_file: PathBuf,
    cache: JobCacheLayout,
    limits: ResourceLimits,
    python_tool: Option<ResolvedTool>,
    node_tool: Option<ResolvedTool>,
    rust_tool: Option<ResolvedTool>,
    browser_runtime: Option<ResolvedBrowserRuntime>,
    artifacts_store: Option<ArtifactStore>,
    uploaded_artifacts: Vec<ArtifactRecord>,
    resolved_tools: Vec<ResolvedToolSummary>,
    venv_ready: bool,
}

impl JobSession for LinuxJobSession {
    fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
        self.resolved_tools.clone()
    }

    fn artifacts(&self) -> Vec<ArtifactRecord> {
        self.uploaded_artifacts.clone()
    }

    fn run_step(
        &mut self,
        job: &JobPlan,
        step: &StepPlan,
        remaining_timeout_secs: u64,
    ) -> StepOutcome {
        match &step.kind {
            StepKind::Checkout(_) => StepOutcome {
                status: StepStatus::Passed,
                exit_code: Some(0),
                failure_kind: None,
                elapsed_ms: 0,
                output: "Materialized pinned snapshot into disposable /work.".to_owned(),
                truncated: false,
            },
            StepKind::SetupPython(_) => self.run_setup_python(remaining_timeout_secs),
            StepKind::SetupNode(_) => self.run_setup_node(),
            StepKind::SetupRust(spec) => self.run_setup_rust(spec),
            StepKind::UploadArtifact(spec) => self.run_upload_artifact(job, spec),
            StepKind::DownloadArtifact(spec) => self.run_download_artifact(spec),
            StepKind::Run(run_spec) => {
                self.run_shell_step(job, step, run_spec, remaining_timeout_secs)
            }
            StepKind::UnsupportedAction { uses, .. } => StepOutcome {
                status: StepStatus::RunnerError,
                exit_code: None,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms: 0,
                output: format!("Unsupported action '{uses}'."),
                truncated: false,
            },
        }
    }
}

impl LinuxJobSession {
    fn run_setup_python(&mut self, remaining_timeout_secs: u64) -> StepOutcome {
        let Some(tool) = self.python_tool.clone() else {
            return runner_error("Python tool was not resolved for setup-python step.");
        };

        let start = Instant::now();
        let (tool_mount, tool_exe, tool_bin_dir) = sandbox_tool_paths(&tool, PYTHON_MOUNT);
        let path_env = format!("{tool_bin_dir}:/usr/bin:/bin");
        let step_limits = self.step_limits(remaining_timeout_secs);

        let mut cmd = build_offline_sandbox_cmd(
            &step_limits,
            &path_env,
            &self.hosts_file,
            &self.runner_temp_dir,
            None,
        );
        if !tool.is_system_usr {
            cmd.arg("--ro-bind").arg(&tool.root_dir).arg(tool_mount);
        }
        cmd.arg("--bind")
            .arg(&self.venv_dir)
            .arg("/venv")
            .args([
                "--setenv",
                "PYTHONNOUSERSITE",
                "1",
                "--chdir",
                "/tmp",
                "/bin/sh",
                "-ec",
                "mkdir -p /tmp/home /tmp/runner-temp /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data && exec \"$1\" -m venv /venv",
                "priism-setup-python",
                &tool_exe,
            ]);

        let res = run_step_command(cmd, step_limits.timeout_secs, start);
        if res.status == StepStatus::Passed {
            self.venv_ready = true;
            let version_line = format!(
                "Python {} virtual environment ready at /venv.",
                tool.resolved_version
            );
            let output = if res.output.trim().is_empty() {
                version_line
            } else {
                format!("{version_line}\n{}", res.output)
            };
            return StepOutcome { output, ..res };
        }
        StepOutcome {
            status: StepStatus::RunnerError,
            failure_kind: Some(FailureKind::Runner),
            ..res
        }
    }

    fn run_setup_node(&self) -> StepOutcome {
        let Some(tool) = &self.node_tool else {
            return runner_error("Node tool was not resolved for setup-node step.");
        };
        StepOutcome {
            status: StepStatus::Passed,
            exit_code: Some(0),
            failure_kind: None,
            elapsed_ms: 0,
            output: format!(
                "Node {} mounted read-only at {NODE_MOUNT} with offline npm cache.",
                tool.resolved_version
            ),
            truncated: false,
        }
    }

    fn run_setup_rust(&self, spec: &crate::workflow::SetupRustSpec) -> StepOutcome {
        let Some(tool) = &self.rust_tool else {
            return runner_error("Rust toolchain was not resolved for rust-toolchain step.");
        };
        let extra = if spec.targets.is_empty() && spec.components.is_empty() {
            String::new()
        } else {
            format!(
                " (requested targets={:?}, components={:?})",
                spec.targets, spec.components
            )
        };
        StepOutcome {
            status: StepStatus::Passed,
            exit_code: Some(0),
            failure_kind: None,
            elapsed_ms: 0,
            output: format!(
                "Rust {} mounted read-only at {RUST_MOUNT} with offline CARGO_TARGET_DIR=/tmp/cargo-target and CARGO_HOME=/tmp/cargo-home.{extra}",
                tool.resolved_version
            ),
            truncated: false,
        }
    }

    fn run_upload_artifact(
        &mut self,
        job: &JobPlan,
        spec: &crate::workflow::UploadArtifactSpec,
    ) -> StepOutcome {
        let start = Instant::now();
        let Some(store) = self.artifacts_store.as_ref() else {
            return runner_error("Artifact store is not configured for upload-artifact step.");
        };
        match store.upload_from_workspace(
            &self.work_dir,
            &spec.name,
            &spec.paths,
            &job.id,
            job.runner.host_os,
            spec.if_no_files_found,
        ) {
            Ok(Some(record)) => {
                let msg = format!(
                    "Uploaded artifact '{}' ({} files, {} bytes, manifest_sha256={}).",
                    record.name,
                    record.files.len(),
                    record.total_bytes,
                    record.manifest_sha256
                );
                self.uploaded_artifacts.push(record);
                StepOutcome {
                    status: StepStatus::Passed,
                    exit_code: Some(0),
                    failure_kind: None,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    output: msg,
                    truncated: false,
                }
            }
            Ok(None) => StepOutcome {
                status: StepStatus::Passed,
                exit_code: Some(0),
                failure_kind: None,
                elapsed_ms: start.elapsed().as_millis() as u64,
                output: format!(
                    "No files matched artifact '{}' (if-no-files-found={:?}).",
                    spec.name, spec.if_no_files_found
                ),
                truncated: false,
            },
            Err(err) => runner_error(err),
        }
    }

    fn run_download_artifact(&self, spec: &crate::workflow::DownloadArtifactSpec) -> StepOutcome {
        let start = Instant::now();
        let Some(store) = self.artifacts_store.as_ref() else {
            return runner_error("Artifact store is not configured for download-artifact step.");
        };
        match store.download_to_workspace(&spec.name, &self.work_dir, spec.path.as_deref()) {
            Ok(record) => {
                let dest = spec.path.as_deref().unwrap_or(".");
                StepOutcome {
                    status: StepStatus::Passed,
                    exit_code: Some(0),
                    failure_kind: None,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    output: format!(
                        "Downloaded and SHA-256 verified artifact '{}' ({} files, {} bytes, manifest_sha256={}) into '{dest}'.",
                        record.name,
                        record.files.len(),
                        record.total_bytes,
                        record.manifest_sha256
                    ),
                    truncated: false,
                }
            }
            Err(err) => runner_error(err),
        }
    }

    fn run_shell_step(
        &self,
        job: &JobPlan,
        step: &StepPlan,
        run_spec: &crate::workflow::RunSpec,
        remaining_timeout_secs: u64,
    ) -> StepOutcome {
        let start = Instant::now();
        let rel_wd = match validate_working_dir(&run_spec.working_directory) {
            Ok(w) => w,
            Err(err) => return runner_error(err),
        };
        let host_wd = if rel_wd == "." {
            self.work_dir.clone()
        } else {
            self.work_dir.join(&rel_wd)
        };
        if !host_wd.is_dir() {
            return runner_error(format!(
                "Working directory '{}' does not exist in checked-out snapshot.",
                run_spec.working_directory
            ));
        }

        let mut path_parts: Vec<String> = Vec::new();
        if self.venv_ready {
            path_parts.push("/venv/bin".to_owned());
        }
        if let Some(ref py) = self.python_tool {
            let (_, _, bin_dir) = sandbox_tool_paths(py, PYTHON_MOUNT);
            path_parts.push(bin_dir);
        }
        if let Some(ref node) = self.node_tool {
            let (_, _, bin_dir) = sandbox_tool_paths(node, NODE_MOUNT);
            path_parts.push(bin_dir);
        }
        if let Some(ref rust) = self.rust_tool {
            let (_, _, bin_dir) = sandbox_tool_paths(rust, RUST_MOUNT);
            path_parts.push(bin_dir);
        }
        path_parts.push("/usr/bin:/bin".to_owned());
        let path_env = path_parts.join(":");

        let step_limits = self.step_limits(remaining_timeout_secs);
        let mut cmd = build_offline_sandbox_cmd(
            &step_limits,
            &path_env,
            &self.hosts_file,
            &self.runner_temp_dir,
            self.browser_runtime.as_ref(),
        );

        // Apply job env then step env, refusing overrides of isolation-critical vars.
        for (k, v) in job.env.iter().chain(step.env.iter()) {
            if !RESERVED_ENV_KEYS.contains(&k.as_str()) {
                cmd.args(["--setenv", k, v]);
            }
        }

        cmd.args(["--setenv", "CI", "true"]);

        if let Some(ref py) = self.python_tool {
            if !py.is_system_usr {
                cmd.arg("--ro-bind").arg(&py.root_dir).arg(PYTHON_MOUNT);
            }
            cmd.arg("--ro-bind")
                .arg(&self.cache.pip_wheelhouse)
                .arg("/cache/wheelhouse");
            cmd.arg("--ro-bind")
                .arg(&self.cache.pip_http)
                .arg("/cache/http");
            cmd.args([
                "--setenv",
                "PYTHONNOUSERSITE",
                "1",
                "--setenv",
                "PIP_CONFIG_FILE",
                "/dev/null",
                "--setenv",
                "PIP_DISABLE_PIP_VERSION_CHECK",
                "1",
                "--setenv",
                "PIP_NO_INPUT",
                "1",
                "--setenv",
                "PIP_NO_INDEX",
                "1",
                "--setenv",
                "PIP_FIND_LINKS",
                "/cache/wheelhouse",
                "--setenv",
                "PIP_CACHE_DIR",
                "/tmp/pip-cache",
            ]);
            if self.venv_ready {
                cmd.args(["--setenv", "VIRTUAL_ENV", "/venv"]);
            }
        }

        if let Some(ref node) = self.node_tool {
            if !node.is_system_usr {
                cmd.arg("--ro-bind").arg(&node.root_dir).arg(NODE_MOUNT);
            }
            cmd.arg("--ro-bind")
                .arg(&self.cache.npm_cache)
                .arg("/cache/npm");
            cmd.args([
                "--setenv",
                "npm_config_offline",
                "true",
                "--setenv",
                "npm_config_cache",
                "/cache/npm",
                "--setenv",
                "npm_config_userconfig",
                "/tmp/home/.npmrc",
                "--setenv",
                "npm_config_globalconfig",
                "/tmp/npm-global-rc",
                "--setenv",
                "npm_config_audit",
                "false",
                "--setenv",
                "npm_config_fund",
                "false",
                "--setenv",
                "npm_config_update_notifier",
                "false",
            ]);
        }

        if let Some(ref rust) = self.rust_tool {
            if !rust.is_system_usr {
                cmd.arg("--ro-bind").arg(&rust.root_dir).arg(RUST_MOUNT);
            }
            cmd.arg("--bind")
                .arg(&self.cargo_target_dir)
                .arg("/tmp/cargo-target");
            cmd.arg("--bind")
                .arg(&self.cargo_home_dir)
                .arg("/tmp/cargo-home");
            cmd.args([
                "--setenv",
                "CARGO_TARGET_DIR",
                "/tmp/cargo-target",
                "--setenv",
                "CARGO_HOME",
                "/tmp/cargo-home",
                "--setenv",
                "CARGO_NET_OFFLINE",
                "true",
            ]);
        }

        cmd.arg("--bind").arg(&self.work_dir).arg("/work");
        if self.venv_ready {
            cmd.arg("--bind").arg(&self.venv_dir).arg("/venv");
        }

        let chdir = if rel_wd == "." {
            "/work".to_owned()
        } else {
            format!("/work/{rel_wd}")
        };
        cmd.args(["--chdir", &chdir]);

        let use_sh = run_spec.shell.trim() == "sh";
        if use_sh {
            cmd.args([
                "/bin/sh",
                "-ec",
                "mkdir -p /tmp/home /tmp/runner-temp /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data /tmp/pip-cache && exec /bin/sh -ec \"$1\"",
                "priism-step",
                &run_spec.command,
            ]);
        } else {
            cmd.args([
                "/bin/sh",
                "-ec",
                "mkdir -p /tmp/home /tmp/runner-temp /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data /tmp/pip-cache && exec /usr/bin/env bash -eo pipefail -c \"$1\"",
                "priism-step",
                &run_spec.command,
            ]);
        }

        run_step_command(cmd, step_limits.timeout_secs, start)
    }

    fn step_limits(&self, remaining_timeout_secs: u64) -> ResourceLimits {
        ResourceLimits {
            cpu_cores: self.limits.cpu_cores,
            memory_mib: self.limits.memory_mib,
            timeout_secs: remaining_timeout_secs.max(1).min(self.limits.timeout_secs),
            tasks_max: self.limits.tasks_max,
        }
    }
}

fn runner_error(message: impl Into<String>) -> StepOutcome {
    let msg = message.into();
    let (output, truncated) = truncate_output_tail(msg.as_bytes(), MAX_STEP_OUTPUT_BYTES);
    StepOutcome {
        status: StepStatus::RunnerError,
        exit_code: None,
        failure_kind: Some(FailureKind::Runner),
        elapsed_ms: 0,
        output,
        truncated,
    }
}

fn sandbox_tool_paths(
    tool: &ResolvedTool,
    mount_point: &'static str,
) -> (&'static str, String, String) {
    let base = if tool.is_system_usr {
        "/usr"
    } else {
        mount_point
    };
    let exe = Path::new(base).join(&tool.executable_rel);
    let bin_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/usr/bin".to_owned());
    (base, exe.to_string_lossy().into_owned(), bin_dir)
}

fn build_offline_sandbox_cmd(
    limits: &ResourceLimits,
    path_env: &str,
    hosts_file: &Path,
    runner_temp_dir: &Path,
    browser_runtime: Option<&ResolvedBrowserRuntime>,
) -> Command {
    let unit_name = next_step_unit_name();
    let tasks_max = if browser_runtime.is_some() {
        limits.tasks_max.max(BROWSER_MIN_TASKS_MAX)
    } else {
        limits.tasks_max
    };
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
        "--unit",
        &unit_name,
        "-p",
        "KillMode=control-group",
        "-p",
        "TimeoutStopSec=5",
        "-p",
        &format!("RuntimeMaxSec={}", limits.timeout_secs),
        "-p",
        &format!("TasksMax={tasks_max}"),
        "-p",
        "MemorySwapMax=0",
        "-p",
        &format!("CPUQuota={}00%", limits.cpu_cores),
        "-p",
        &format!("MemoryMax={}M", limits.memory_mib),
        "/usr/bin/bwrap",
        "--unshare-all",
        "--unshare-pid",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--setenv",
        "PATH",
        path_env,
        "--setenv",
        "HOME",
        "/tmp/home",
        "--setenv",
        "TMPDIR",
        "/tmp",
        "--setenv",
        "RUNNER_TEMP",
        "/tmp/runner-temp",
        "--setenv",
        "GITHUB_WORKSPACE",
        "/work",
        "--setenv",
        "RUNNER_OS",
        "Linux",
        "--setenv",
        "XDG_CACHE_HOME",
        "/tmp/xdg-cache",
        "--setenv",
        "XDG_CONFIG_HOME",
        "/tmp/xdg-config",
        "--setenv",
        "XDG_DATA_HOME",
        "/tmp/xdg-data",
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
    ]);
    cmd.arg("--bind")
        .arg(runner_temp_dir)
        .arg("/tmp/runner-temp");
    cmd.arg("--ro-bind").arg(hosts_file).arg("/etc/hosts");
    if let Some(rt) = browser_runtime {
        cmd.args(["--tmpfs", "/dev/shm"]);
        if let Some(ref pw_dir) = rt.playwright_browsers_dir {
            cmd.arg("--ro-bind").arg(pw_dir).arg(PLAYWRIGHT_MOUNT);
            cmd.args([
                "--setenv",
                "PLAYWRIGHT_BROWSERS_PATH",
                PLAYWRIGHT_MOUNT,
                "--setenv",
                "PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD",
                "1",
            ]);
        }
        if let Some(ref fonts_dir) = rt.system_fonts_dir {
            cmd.arg("--ro-bind").arg(fonts_dir).arg("/etc/fonts");
        }
        if let Some(ref ca_certs) = rt.system_ca_certs {
            cmd.arg("--ro-bind").arg(ca_certs).arg("/etc/ssl/certs");
        }
        if !rt.extra_lib_dirs.is_empty() {
            let ld_path = rt
                .extra_lib_dirs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(":");
            cmd.args(["--setenv", "LD_LIBRARY_PATH", &ld_path]);
        }
    }
    cmd
}

struct TailBuffer {
    cap: usize,
    data: VecDeque<u8>,
    omitted: usize,
}

impl TailBuffer {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            data: VecDeque::with_capacity(cap.min(MAX_STEP_OUTPUT_BYTES)),
            omitted: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.data.len() == self.cap {
                self.data.pop_front();
                self.omitted = self.omitted.saturating_add(1);
            }
            self.data.push_back(b);
        }
    }

    fn finish(self) -> (String, bool) {
        if self.omitted == 0 {
            let raw: Vec<u8> = self.data.into_iter().collect();
            return (String::from_utf8_lossy(&raw).into_owned(), false);
        }
        let raw: Vec<u8> = self.data.into_iter().collect();
        let marker_guess = format!(
            "[output truncated: omitted {} leading bytes]\n",
            self.omitted
        );
        let marker_len = marker_guess.len();
        if self.cap <= marker_len {
            let slice = &raw[raw.len().saturating_sub(self.cap)..];
            return (String::from_utf8_lossy(slice).into_owned(), true);
        }
        let keep = self.cap - marker_len;
        let mut start = raw.len().saturating_sub(keep);
        while start < raw.len() && (raw[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        let total_omitted = self.omitted.saturating_add(start);
        let marker = format!("[output truncated: omitted {total_omitted} leading bytes]\n");
        let mut out = String::with_capacity(marker.len() + (raw.len() - start));
        out.push_str(&marker);
        out.push_str(&String::from_utf8_lossy(&raw[start..]));
        (out, true)
    }
}

fn run_step_command(mut cmd: Command, timeout_secs: u64, start: Instant) -> StepOutcome {
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return runner_error(format!("Failed to launch sandbox step: {e}")),
    };

    let shared = Arc::new(Mutex::new(TailBuffer::new(MAX_STEP_OUTPUT_BYTES)));
    fn drain<R: Read + Send + 'static>(
        stream: Option<R>,
        buf: Arc<Mutex<TailBuffer>>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let Some(mut s) = stream else { return };
            let mut chunk = [0u8; 4096];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = buf.lock() {
                            guard.push(&chunk[..n]);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    }

    let out_handle = drain(child.stdout.take(), Arc::clone(&shared));
    let err_handle = drain(child.stderr.take(), Arc::clone(&shared));

    let wait_res = child.wait();
    let _ = out_handle.join();
    let _ = err_handle.join();
    let elapsed = start.elapsed();
    let elapsed_ms = elapsed.as_millis() as u64;

    let (output, truncated) = match Arc::try_unwrap(shared) {
        Ok(mutex) => mutex
            .into_inner()
            .map(TailBuffer::finish)
            .unwrap_or_default(),
        Err(_) => (String::new(), false),
    };

    let status = match wait_res {
        Ok(s) => s,
        Err(e) => {
            return StepOutcome {
                status: StepStatus::RunnerError,
                exit_code: None,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms,
                output: format!("Failed waiting for sandbox step: {e}\n{output}"),
                truncated,
            };
        }
    };

    if status.success() {
        return StepOutcome {
            status: StepStatus::Passed,
            exit_code: Some(0),
            failure_kind: None,
            elapsed_ms,
            output,
            truncated,
        };
    }

    let timed_out = elapsed >= Duration::from_secs(timeout_secs);
    match status.code() {
        Some(code) if !timed_out => StepOutcome {
            status: StepStatus::Failed,
            exit_code: Some(code),
            failure_kind: Some(FailureKind::Project),
            elapsed_ms,
            output,
            truncated,
        },
        code => {
            let reason = if timed_out {
                format!("Step exceeded timeout limit of {timeout_secs}s.")
            } else {
                "Step terminated unexpectedly by runner/signal (possible resource limit)."
                    .to_owned()
            };
            let combined = if output.is_empty() {
                reason
            } else {
                format!("{output}\n{reason}")
            };
            let (final_out, final_trunc) =
                truncate_output_tail(combined.as_bytes(), MAX_STEP_OUTPUT_BYTES);
            StepOutcome {
                status: StepStatus::RunnerError,
                exit_code: code,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms,
                output: final_out,
                truncated: truncated || final_trunc,
            }
        }
    }
}

fn validate_working_dir(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw == "." {
        return Ok(".".to_owned());
    }
    if raw.contains('\0') {
        return Err("Working directory must not contain NUL bytes.".to_owned());
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!(
            "Working directory must be relative to workspace: '{raw}'."
        ));
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Working directory must not escape workspace: '{raw}'."
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        Ok(".".to_owned())
    } else {
        Ok(clean.to_string_lossy().into_owned())
    }
}

fn materialize_snapshot(req: &SnapshotRequest, dest: &Path) -> Result<(), String> {
    match req {
        SnapshotRequest::GitCommit {
            repo_path,
            revision,
            ..
        } => materialize_git_archive(repo_path, revision, dest),
        SnapshotRequest::Archive { archive_path, .. } => {
            materialize_tar_gz(Path::new(archive_path), dest)
        }
        SnapshotRequest::File { .. } => Err(
            "Workflow execution requires a pinned git commit or .tar.gz archive snapshot."
                .to_owned(),
        ),
    }
}

fn materialize_git_archive(repo_path: &str, revision: &str, dest: &Path) -> Result<(), String> {
    let canonical_repo = fs::canonicalize(repo_path)
        .map_err(|e| format!("Failed to resolve git repository '{repo_path}': {e}"))?;

    let git_env = |cmd: &mut Command| {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
    };

    let run_git = |cwd: &Path, args: &[&str], label: &str| -> Result<Vec<u8>, String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(cwd)
            .arg("--no-optional-locks")
            .arg("-c")
            .arg("core.fsmonitor=false")
            .arg("-c")
            .arg("core.hooksPath=/dev/null")
            .args(args)
            .stdin(Stdio::null());
        git_env(&mut cmd);
        let output = cmd
            .output()
            .map_err(|e| format!("Failed to launch {label}: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(if detail.is_empty() {
                format!("{label} failed with status {}", output.status)
            } else {
                format!("{label} failed: {detail}")
            });
        }
        Ok(output.stdout)
    };

    let rev_spec = format!("{revision}^{{commit}}");
    let sha_bytes = run_git(
        &canonical_repo,
        &["rev-parse", "--verify", &rev_spec],
        "git rev-parse",
    )?;
    let sha = String::from_utf8_lossy(&sha_bytes).trim().to_owned();
    if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "Resolved git commit SHA '{sha}' for revision '{revision}' is invalid."
        ));
    }

    run_git(dest, &["init", "-q"], "git init")?;
    let hooks_dir = dest.join(".git/hooks");
    if hooks_dir.exists() {
        let _ = fs::remove_dir_all(&hooks_dir);
    }

    let repo_arg = canonical_repo.to_string_lossy().into_owned();
    run_git(
        dest,
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "--no-tags",
            "--depth=1",
            "--no-recurse-submodules",
            "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack",
            &repo_arg,
            &sha,
        ],
        "git fetch",
    )?;
    run_git(
        dest,
        &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
        "git checkout",
    )?;

    Ok(())
}

fn materialize_tar_gz(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed to open archive '{}': {e}", archive_path.display()))?;
    let decoder = GzDecoder::new(file);
    unpack_tar_bounded(decoder, dest, MAX_ARCHIVE_EXPANDED_BYTES)
}

fn sanitize_archive_rel_path(path: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Archive entry escapes workspace: '{}'.",
                    path.display()
                ));
            }
        }
    }
    Ok(clean)
}

fn validate_relative_link_target(entry_rel: &Path, target: &Path) -> Result<(), String> {
    if target.is_absolute() {
        return Err(format!(
            "Archive link '{}' points to absolute path '{}'.",
            entry_rel.display(),
            target.display()
        ));
    }
    let mut depth: isize = entry_rel
        .parent()
        .map(|p| {
            p.components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .count() as isize
        })
        .unwrap_or(0);
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!(
                        "Archive link '{}' escapes workspace via '{}'.",
                        entry_rel.display(),
                        target.display()
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Archive link '{}' has invalid target '{}'.",
                    entry_rel.display(),
                    target.display()
                ));
            }
        }
    }
    Ok(())
}

fn unpack_tar_bounded(reader: impl Read, dest: &Path, max_bytes: u64) -> Result<(), String> {
    let mut archive = Archive::new(reader);
    let mut total_bytes: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|e| format!("Failed to read tar archive entries: {e}"))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("Failed to read tar entry: {e}"))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("Invalid tar entry path: {e}"))?
            .into_owned();
        let rel_path = sanitize_archive_rel_path(&raw_path)?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }
        let entry_type = entry.header().entry_type();
        let target_path = dest.join(&rel_path);

        match entry_type {
            EntryType::Directory => {
                fs::create_dir_all(&target_path).map_err(|e| {
                    format!(
                        "Failed to create directory '{}' from archive: {e}",
                        rel_path.display()
                    )
                })?;
            }
            EntryType::Regular => {
                let declared = entry.header().size().unwrap_or(0);
                if total_bytes.saturating_add(declared) > max_bytes {
                    return Err(format!(
                        "Archive expanded size exceeds {max_bytes} byte limit."
                    ));
                }
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directory for '{}': {e}",
                            rel_path.display()
                        )
                    })?;
                }
                let remaining = max_bytes.saturating_sub(total_bytes);
                let mut out_file = File::create(&target_path).map_err(|e| {
                    format!(
                        "Failed to create file '{}' from archive: {e}",
                        rel_path.display()
                    )
                })?;
                let copied = io::copy(&mut entry.by_ref().take(remaining + 1), &mut out_file)
                    .map_err(|e| {
                        format!(
                            "Failed to extract file '{}' from archive: {e}",
                            rel_path.display()
                        )
                    })?;
                if copied > remaining {
                    return Err(format!(
                        "Archive expanded size exceeds {max_bytes} byte limit."
                    ));
                }
                total_bytes = total_bytes.saturating_add(copied);

                #[cfg(unix)]
                if let Ok(mode) = entry.header().mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let safe_mode = mode & 0o777;
                    let _ =
                        fs::set_permissions(&target_path, fs::Permissions::from_mode(safe_mode));
                }
            }
            EntryType::Symlink => {
                let link_target = entry
                    .link_name()
                    .map_err(|e| format!("Invalid symlink target: {e}"))?
                    .ok_or_else(|| format!("Symlink '{}' missing target.", rel_path.display()))?;
                validate_relative_link_target(&rel_path, link_target.as_ref())?;
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directory for symlink '{}': {e}",
                            rel_path.display()
                        )
                    })?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(link_target.as_ref(), &target_path).map_err(|e| {
                    format!("Failed to create symlink '{}': {e}", rel_path.display())
                })?;
            }
            EntryType::Link => {
                let link_target = entry
                    .link_name()
                    .map_err(|e| format!("Invalid hardlink target: {e}"))?
                    .ok_or_else(|| format!("Hardlink '{}' missing target.", rel_path.display()))?;
                let clean_target = sanitize_archive_rel_path(link_target.as_ref())?;
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directory for hardlink '{}': {e}",
                            rel_path.display()
                        )
                    })?;
                }
                fs::hard_link(dest.join(clean_target), &target_path).map_err(|e| {
                    format!("Failed to create hardlink '{}': {e}", rel_path.display())
                })?;
            }
            EntryType::GNULongName
            | EntryType::GNULongLink
            | EntryType::XHeader
            | EntryType::XGlobalHeader => {}
            other => {
                return Err(format!(
                    "Archive entry '{}' has disallowed type {:?}.",
                    rel_path.display(),
                    other
                ));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::exec::{execute_workflow_plan, JobStatus};
    use crate::workflow::parser::parse_workflow_yaml;
    use crate::workflow::WorkflowSource;

    fn create_temp_git_repo(files: &[(&str, &str)]) -> (TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        for (rel, content) in files {
            let path = dir.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init"]);
        let sha = run_git(&["rev-parse", "HEAD"]);
        (dir, sha)
    }

    #[test]
    fn multi_step_continuity_job_isolation_offline_and_repo_immutability() {
        let yaml = r#"
name: CI
on: [push]
jobs:
  job_a:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Write marker and check offline
        run: |
          test ! -e /home
          test ! -e /etc/resolv.conf
          test "$(wc -l < /proc/net/route)" -le 1
          test "$(cat hello.txt)" = "from-git"
          echo "job_a_state" > /work/state.txt
      - name: Read marker in next step
        run: |
          test "$(cat /work/state.txt)" = "job_a_state"
          echo "CONTINUITY_OK"
      - name: Intentional project failure
        run: |
          echo "FAIL_DETAIL"
          exit 9
      - name: Must be skipped
        run: echo "SHOULD_NOT_RUN"
  job_b:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Verify isolated workspace
        run: |
          test ! -e /work/state.txt
          test "$(cat hello.txt)" = "from-git"
          echo "ISOLATED_OK"
"#;
        let (repo, sha) = create_temp_git_repo(&[
            (".github/workflows/ci.yml", yaml),
            ("hello.txt", "from-git"),
        ]);
        let cache_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: false,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 60,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig::default(),
            artifacts_dir: None,
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result = execute_workflow_plan(&plan, &req, "test/linux", &opts, &LinuxStepRunner);
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Project));

        let job_a = &result.jobs[0];
        assert_eq!(job_a.status, JobStatus::Failed);
        assert_eq!(job_a.failure_kind, Some(FailureKind::Project));
        assert_eq!(job_a.steps[0].status, StepStatus::Passed);
        assert_eq!(job_a.steps[1].status, StepStatus::Passed);
        assert_eq!(job_a.steps[2].status, StepStatus::Passed);
        assert!(job_a.steps[2].output.contains("CONTINUITY_OK"));
        assert_eq!(job_a.steps[3].status, StepStatus::Failed);
        assert_eq!(job_a.steps[3].exit_code, Some(9));
        assert!(job_a.steps[3].output.contains("FAIL_DETAIL"));
        assert_eq!(job_a.steps[4].status, StepStatus::Skipped);
        assert_eq!(job_a.steps[4].elapsed_ms, 0);

        let job_b = &result.jobs[1];
        assert_eq!(job_b.status, JobStatus::Passed);
        assert!(job_b.steps[1].output.contains("ISOLATED_OK"));

        // Source repo must remain completely clean.
        let status = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(status.status.success());
        assert!(status.stdout.is_empty(), "source repo was mutated!");
    }

    #[test]
    fn python_venv_persists_across_steps_inside_job() {
        let resolver = HostToolResolver::new();
        if resolver.resolve(ToolKind::Python, "3.12").is_err() {
            return;
        }
        let yaml = r#"
name: PyTest
on: [push]
jobs:
  py:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - name: Check venv on PATH
        run: |
          command -v python3 | grep -q '^/venv/bin/python3$'
          python3 -c 'import sys; assert sys.prefix == "/venv", sys.prefix; print("VENV_OK")'
"#;
        let (repo, sha) = create_temp_git_repo(&[(".github/workflows/ci.yml", yaml)]);
        let cache_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: false,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 60,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig::default(),
            artifacts_dir: None,
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result = execute_workflow_plan(&plan, &req, "test/py-venv", &opts, &LinuxStepRunner);
        assert!(
            result.passed,
            "expected venv workflow pass, got:\n{}",
            crate::workflow::exec::format_run_text(&result)
        );
        assert!(result.jobs[0].steps[2].output.contains("VENV_OK"));
    }

    #[test]
    fn tar_unpack_rejects_parent_dir_and_escaping_symlink() {
        assert!(sanitize_archive_rel_path(Path::new("../escape")).is_err());
        assert!(sanitize_archive_rel_path(Path::new("/abs/path")).is_err());
        assert!(
            validate_relative_link_target(Path::new("a/b"), Path::new("../../etc/passwd")).is_err()
        );
        assert!(validate_relative_link_target(Path::new("a/b"), Path::new("../c")).is_ok());
    }

    #[test]
    fn tail_buffer_keeps_end_of_output() {
        let mut tb = TailBuffer::new(100);
        tb.push(&vec![b'x'; 250]);
        tb.push(b"END_MARKER");
        let (out, truncated) = tb.finish();
        assert!(truncated);
        assert!(out.len() <= 100);
        assert!(out.ends_with("END_MARKER"));
        assert!(out.starts_with("[output truncated:"));
    }

    fn count_proc_cmdline_marker(marker: &str) -> usize {
        let Ok(entries) = fs::read_dir("/proc") else {
            return 0;
        };
        let mut count = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let cmdline_path = entry.path().join("cmdline");
            let Ok(bytes) = fs::read(cmdline_path) else {
                continue;
            };
            let cmdline = String::from_utf8_lossy(&bytes);
            if cmdline.contains(marker) {
                count += 1;
            }
        }
        count
    }

    #[test]
    fn browser_sandbox_cmd_raises_tasks_max_and_sets_unit_cleanup_props() {
        let tmp = tempfile::tempdir().unwrap();
        let hosts = tmp.path().join("hosts");
        let runner_temp = tmp.path().join("runner-temp");
        fs::create_dir_all(&runner_temp).unwrap();
        fs::write(&hosts, "127.0.0.1 localhost\n::1 localhost\n").unwrap();
        let limits = ResourceLimits {
            cpu_cores: 1,
            memory_mib: 512,
            timeout_secs: 60,
            tasks_max: 64,
        };

        let base_cmd =
            build_offline_sandbox_cmd(&limits, "/usr/bin:/bin", &hosts, &runner_temp, None);
        let base_args: Vec<String> = base_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(base_args.contains(&"KillMode=control-group".to_owned()));
        assert!(base_args.contains(&"TimeoutStopSec=5".to_owned()));
        assert!(base_args.contains(&"TasksMax=64".to_owned()));
        assert!(base_args.contains(&"--unshare-pid".to_owned()));
        assert!(base_args.contains(&"RUNNER_TEMP".to_owned()));
        assert!(base_args.contains(&"RUNNER_OS".to_owned()));
        assert!(base_args.contains(&"GITHUB_WORKSPACE".to_owned()));
        assert!(!base_args.contains(&"/dev/shm".to_owned()));
        let tmpfs_tmp_idx = base_args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == "/tmp")
            .expect("missing --tmpfs /tmp");
        let bind_rt_idx = base_args
            .windows(3)
            .position(|w| {
                w[0] == "--bind"
                    && w[1] == runner_temp.to_string_lossy()
                    && w[2] == "/tmp/runner-temp"
            })
            .expect("missing --bind <runner-temp> /tmp/runner-temp");
        assert!(
            bind_rt_idx > tmpfs_tmp_idx,
            "--bind /tmp/runner-temp must come after --tmpfs /tmp"
        );
        let base_unit_idx = base_args.iter().position(|a| a == "--unit").unwrap();
        let base_unit = base_args[base_unit_idx + 1].clone();
        assert!(base_unit.starts_with("priism-step-"));

        let rt = ResolvedBrowserRuntime {
            playwright_browsers_dir: Some(tmp.path().join("pw")),
            chromium_executable: None,
            ffmpeg_path: None,
            ffmpeg_version: None,
            system_ca_certs: Some(tmp.path().join("certs")),
            system_fonts_dir: Some(tmp.path().join("fonts")),
            extra_lib_dirs: vec![
                PathBuf::from("/usr/lib/x86_64-linux-gnu/blas"),
                PathBuf::from("/usr/lib/x86_64-linux-gnu/lapack"),
            ],
        };
        let br_cmd =
            build_offline_sandbox_cmd(&limits, "/usr/bin:/bin", &hosts, &runner_temp, Some(&rt));
        let br_args: Vec<String> = br_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(br_args.contains(&"TasksMax=512".to_owned()));
        assert!(br_args.contains(&"/dev/shm".to_owned()));
        assert!(br_args.contains(&"PLAYWRIGHT_BROWSERS_PATH".to_owned()));
        assert!(br_args.contains(&"PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD".to_owned()));
        assert!(br_args.contains(&"LD_LIBRARY_PATH".to_owned()));
        let br_unit_idx = br_args.iter().position(|a| a == "--unit").unwrap();
        let br_unit = br_args[br_unit_idx + 1].clone();
        assert_ne!(base_unit, br_unit);
    }

    #[test]
    fn local_loopback_server_zero_orphans_on_pass_fail_and_timeout() {
        let resolver = HostToolResolver::new();
        if resolver.resolve(ToolKind::Python, "3.12").is_err() {
            return;
        }

        let cases = [
            ("pass", "echo DONE_PASS", 15u64),
            ("fail", "exit 7", 15u64),
            ("timeout", "sleep 30", 1u64),
        ];

        for (label, tail_cmd, timeout_secs) in cases {
            let marker = format!("priism_srv_marker_{}_{}", std::process::id(), label);
            let yaml = format!(
                r#"
name: Loopback-{label}
on: [push]
jobs:
  srv:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Start loopback server and check
        run: |
          /usr/bin/python3 -c '
          import http.server, socketserver, sys
          class H(http.server.BaseHTTPRequestHandler):
              def do_GET(self):
                  self.send_response(200)
                  self.end_headers()
                  self.wfile.write(b"LOOPBACK_OK")
              def log_message(self, *args):
                  pass
          httpd = socketserver.TCPServer(("127.0.0.1", 0), H)
          print(httpd.server_address[1], flush=True)
          httpd.serve_forever()
          ' {marker} > "$RUNNER_TEMP/port" &
          for _ in $(seq 1 50); do
            if [ -s "$RUNNER_TEMP/port" ]; then break; fi
            sleep 0.05
          done
          PORT="$(cat "$RUNNER_TEMP/port")"
          RESP="$(/usr/bin/python3 -c "import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:$PORT').read().decode())")"
          test "$RESP" = "LOOPBACK_OK"
          RESP_LH="$(/usr/bin/python3 -c "import urllib.request; print(urllib.request.urlopen('http://localhost:$PORT').read().decode())")"
          test "$RESP_LH" = "LOOPBACK_OK"
          echo "LOOPBACK_VERIFIED"
          {tail_cmd}
"#
            );

            let (repo, sha) = create_temp_git_repo(&[(".github/workflows/ci.yml", &yaml)]);
            let cache_dir = tempfile::tempdir().unwrap();
            let req = SnapshotRequest::GitCommit {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha.clone(),
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            };
            let plan = parse_workflow_yaml(
                WorkflowSource::GitSnapshot {
                    repo_path: repo.path().to_string_lossy().into_owned(),
                    revision: sha,
                    workflow_path: ".github/workflows/ci.yml".to_owned(),
                },
                &yaml,
            );
            let opts = ExecOptions {
                allow_network_prep: false,
                limits: ResourceLimits {
                    cpu_cores: 1,
                    memory_mib: 512,
                    timeout_secs,
                    tasks_max: 64,
                },
                cache_root: cache_dir.path().to_path_buf(),
                selected_jobs: None,
                browser: crate::workflow::browser::BrowserProfileConfig::default(),
                artifacts_dir: None,
                host_registry: crate::isolation::hosts::HostRegistry::default(),
            };

            let result = execute_workflow_plan(
                &plan,
                &req,
                &format!("test/loopback-{label}"),
                &opts,
                &LinuxStepRunner,
            );
            let step = &result.jobs[0].steps[1];
            match label {
                "pass" => {
                    assert!(
                        result.passed,
                        "expected loopback pass, got:\n{}",
                        crate::workflow::exec::format_run_text(&result)
                    );
                    assert!(step.output.contains("LOOPBACK_VERIFIED"));
                    assert!(step.output.contains("DONE_PASS"));
                }
                "fail" => {
                    assert!(!result.passed);
                    assert_eq!(result.failure_kind, Some(FailureKind::Project));
                    assert_eq!(step.status, StepStatus::Failed);
                    assert_eq!(step.exit_code, Some(7));
                    assert!(step.output.contains("LOOPBACK_VERIFIED"));
                }
                "timeout" => {
                    assert!(!result.passed);
                    assert_eq!(
                        result.failure_kind,
                        Some(FailureKind::Runner),
                        "expected Runner timeout classification, got:\n{}",
                        crate::workflow::exec::format_run_text(&result)
                    );
                    assert_eq!(step.status, StepStatus::RunnerError);
                }
                _ => unreachable!(),
            }

            // Guarantee zero orphan background server processes survive.
            assert_eq!(
                count_proc_cmdline_marker(&marker),
                0,
                "orphan server process survived {label} case for marker {marker}"
            );
        }
    }

    #[test]
    fn browser_profile_mounts_ffmpeg_runner_temp_and_privacy() {
        let tmp = tempfile::tempdir().unwrap();
        let pw_dir = tmp.path().join("pw");
        let chrome_exe = pw_dir.join("chromium_headless_shell-1260/chrome-linux/headless_shell");
        fs::create_dir_all(chrome_exe.parent().unwrap()).unwrap();
        fs::write(&chrome_exe, b"fake-chromium").unwrap();

        let shm_probe_name = format!("priism_shm_probe_{}", std::process::id());
        let host_shm_probe = PathBuf::from("/dev/shm").join(&shm_probe_name);
        let check_ffmpeg = if Path::new("/usr/bin/ffmpeg").is_file() {
            r#"
          ffmpeg -version | head -n 1 | grep -q "ffmpeg version"
          echo "FFMPEG_OK"
"#
        } else {
            ""
        };

        let yaml = format!(
            r#"
name: BrowserProfile
on: [push]
jobs:
  browser:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Verify browser sandbox contract
        run: |
          test ! -e /home
          test ! -e /etc/resolv.conf
          test "$(wc -l < /proc/net/route)" -le 1
          test "$RUNNER_OS" = "Linux"
          test "$GITHUB_WORKSPACE" = "/work"
          test "$RUNNER_TEMP" = "/tmp/runner-temp"
          test -d "$RUNNER_TEMP"
          echo "temp-ok" > "$RUNNER_TEMP/probe.txt"
          test "$(cat "$RUNNER_TEMP/probe.txt")" = "temp-ok"
          echo "shm-ok" > "/dev/shm/{shm_probe_name}"
          test "$(cat "/dev/shm/{shm_probe_name}")" = "shm-ok"
          test "$PLAYWRIGHT_BROWSERS_PATH" = "/opt/priism/playwright"
          test "$PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD" = "1"
          test -f /opt/priism/playwright/chromium_headless_shell-1260/chrome-linux/headless_shell
          ! touch /opt/priism/playwright/should-fail 2>/dev/null
          test "$(cat /etc/hosts)" = "$(printf '127.0.0.1 localhost\n::1 localhost')"
{check_ffmpeg}
          echo "BROWSER_SANDBOX_OK"
"#
        );

        let (repo, sha) = create_temp_git_repo(&[(".github/workflows/ci.yml", &yaml)]);
        let cache_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            &yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: false,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 30,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig {
                enabled: true,
                playwright_browsers_dir: Some(pw_dir),
                require_ffmpeg: false,
            },
            artifacts_dir: None,
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result =
            execute_workflow_plan(&plan, &req, "test/browser-profile", &opts, &LinuxStepRunner);
        assert!(
            result.passed,
            "expected browser profile workflow pass, got:\n{}",
            crate::workflow::exec::format_run_text(&result)
        );
        let out = &result.jobs[0].steps[1].output;
        assert!(out.contains("BROWSER_SANDBOX_OK"));
        if Path::new("/usr/bin/ffmpeg").is_file() {
            assert!(out.contains("FFMPEG_OK"));
        }
        assert!(
            !host_shm_probe.exists(),
            "sandbox /dev/shm leaked onto host at {}",
            host_shm_probe.display()
        );
    }

    #[test]
    fn browser_profile_missing_dir_fails_as_runner_error() {
        let yaml = r#"
name: MissingBrowser
on: [push]
jobs:
  browser:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - run: echo "SHOULD_NOT_RUN"
"#;
        let (repo, sha) = create_temp_git_repo(&[(".github/workflows/ci.yml", yaml)]);
        let cache_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: false,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 30,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig {
                enabled: true,
                playwright_browsers_dir: Some(PathBuf::from("/nonexistent/priism-pw-dir")),
                require_ffmpeg: false,
            },
            artifacts_dir: None,
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result =
            execute_workflow_plan(&plan, &req, "test/browser-missing", &opts, &LinuxStepRunner);
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Runner));
        assert!(result.jobs[0].steps[0]
            .output
            .contains("Playwright browsers directory"));
    }

    #[test]
    fn runner_temp_persists_across_steps_isolated_between_jobs_and_cleaned_up() {
        let marker_name = format!("handoff-{}.txt", std::process::id());
        let marker_value = format!("step1-payload-{}", std::process::id());
        let yaml = format!(
            r#"
name: RunnerTempPersistence
on: [push]
jobs:
  producer:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Write handoff
        run: |
          test "$RUNNER_TEMP" = "/tmp/runner-temp"
          printf '%s' "{marker_value}" > "$RUNNER_TEMP/{marker_name}"
      - name: Read handoff
        run: |
          test "$(cat "$RUNNER_TEMP/{marker_name}")" = "{marker_value}"
          echo "HANDOFF_READ_OK"
  sibling:
    runs-on: ubuntu-latest
    needs: [producer]
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Confirm isolated runner temp
        run: |
          test ! -e "$RUNNER_TEMP/{marker_name}"
          echo "SIBLING_ISOLATED_OK"
"#
        );

        let (repo, sha) = create_temp_git_repo(&[(".github/workflows/ci.yml", &yaml)]);
        let cache_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            &yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: false,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 30,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig::default(),
            artifacts_dir: None,
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result =
            execute_workflow_plan(&plan, &req, "test/runner-temp", &opts, &LinuxStepRunner);
        assert!(
            result.passed,
            "expected multi-step $RUNNER_TEMP workflow pass, got:\n{}",
            crate::workflow::exec::format_run_text(&result)
        );
        let producer = result.jobs.iter().find(|j| j.job_id == "producer").unwrap();
        assert!(producer.steps[2].output.contains("HANDOFF_READ_OK"));
        let sibling = result.jobs.iter().find(|j| j.job_id == "sibling").unwrap();
        assert!(sibling.steps[1].output.contains("SIBLING_ISOLATED_OK"));

        let leaked: Vec<PathBuf> = fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("priism-job-"))
                    && p.join("runner-temp").join(&marker_name).exists()
            })
            .collect();
        assert!(
            leaked.is_empty(),
            "runner-temp leaked after job completion: {leaked:?}"
        );
    }

    #[test]
    fn linux_rust_node_and_cross_job_artifact_sha256_handoff() {
        let resolver = HostToolResolver::new();
        if resolver.resolve(ToolKind::Rust, "stable").is_err()
            || resolver.resolve(ToolKind::Node, "22").is_err()
        {
            eprintln!("skipping test: host rust stable or node 22 not found");
            return;
        }
        let yaml = r#"
name: RustNodeArtifacts
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - uses: dtolnay/rust-toolchain@stable
      - uses: actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020
        with:
          node-version: "22"
      - name: Verify tools and emit artifact
        run: |
          rustc --version
          cargo --version
          node --version
          test "$CARGO_TARGET_DIR" = "/tmp/cargo-target"
          test "$CARGO_HOME" = "/tmp/cargo-home"
          mkdir -p dist
          printf 'linux-build-payload' > dist/output.txt
      - uses: actions/upload-artifact@ea165f8d65b6e75b540449e92b4886f43607fa02
        with:
          name: build-out
          path: dist/output.txt
          if-no-files-found: error
  verify:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - uses: actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c8093
        with:
          name: build-out
          path: downloaded
      - name: Verify downloaded payload
        run: |
          test "$(cat downloaded/dist/output.txt)" = "linux-build-payload"
          echo "ARTIFACT_HANDOFF_OK"
"#;
        let (repo, sha) = create_temp_git_repo(&[
            (".github/workflows/ci.yml", yaml),
            (
                "package.json",
                "{\"name\":\"rust-node-fixture\",\"version\":\"1.0.0\"}\n",
            ),
            (
                "package-lock.json",
                "{\"name\":\"rust-node-fixture\",\"version\":\"1.0.0\",\"lockfileVersion\":3,\"requires\":true,\"packages\":{\"\":{\"name\":\"rust-node-fixture\",\"version\":\"1.0.0\"}}}\n",
            ),
        ]);
        let cache_dir = tempfile::tempdir().unwrap();
        let artifacts_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: true,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 60,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig::default(),
            artifacts_dir: Some(artifacts_dir.path().to_path_buf()),
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result = execute_workflow_plan(
            &plan,
            &req,
            "test/rust-node-artifacts",
            &opts,
            &LinuxStepRunner,
        );
        assert!(
            result.passed,
            "expected rust+node+artifact workflow pass, got:\n{}",
            crate::workflow::exec::format_run_text(&result)
        );
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0].name, "build-out");
        assert_eq!(result.artifacts[0].total_bytes, 19);

        let build = result.jobs.iter().find(|j| j.job_id == "build").unwrap();
        assert_eq!(build.artifacts.len(), 1);
        assert!(build
            .resolved_tools
            .iter()
            .any(|t| t.kind == ToolKind::Rust));
        assert!(build
            .resolved_tools
            .iter()
            .any(|t| t.kind == ToolKind::Node));

        let verify = result.jobs.iter().find(|j| j.job_id == "verify").unwrap();
        assert!(verify.steps[2].output.contains("ARTIFACT_HANDOFF_OK"));
    }

    #[test]
    fn linux_download_artifact_rejects_tampered_file_as_runner_error() {
        let artifacts_dir = tempfile::tempdir().unwrap();
        let src_ws = tempfile::tempdir().unwrap();
        fs::write(src_ws.path().join("pkg.bin"), b"original").unwrap();

        let store = ArtifactStore::new(artifacts_dir.path().to_path_buf()).unwrap();
        store
            .upload_from_workspace(
                src_ws.path(),
                "tampered-pkg",
                &["pkg.bin".to_owned()],
                "upstream",
                crate::workflow::HostOs::Linux,
                crate::workflow::MissingFilePolicy::Error,
            )
            .unwrap();
        // Tamper with stored file after upload (same length to exercise SHA-256 check).
        fs::write(store.root().join("tampered-pkg/files/pkg.bin"), b"corrupt!").unwrap();

        let yaml = r#"
name: TamperedArtifact
on: push
jobs:
  consume:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - uses: actions/download-artifact@d3f86a106a0bac45b974a628896c90dbdf5c8093
        with:
          name: tampered-pkg
          path: out
"#;
        let (repo, sha) = create_temp_git_repo(&[(".github/workflows/ci.yml", yaml)]);
        let cache_dir = tempfile::tempdir().unwrap();
        let req = SnapshotRequest::GitCommit {
            repo_path: repo.path().to_string_lossy().into_owned(),
            revision: sha.clone(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: repo.path().to_string_lossy().into_owned(),
                revision: sha,
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let opts = ExecOptions {
            allow_network_prep: false,
            limits: ResourceLimits {
                cpu_cores: 1,
                memory_mib: 512,
                timeout_secs: 30,
                tasks_max: 64,
            },
            cache_root: cache_dir.path().to_path_buf(),
            selected_jobs: None,
            browser: crate::workflow::browser::BrowserProfileConfig::default(),
            artifacts_dir: Some(artifacts_dir.path().to_path_buf()),
            host_registry: crate::isolation::hosts::HostRegistry::default(),
        };

        let result = execute_workflow_plan(&plan, &req, "test/tampered", &opts, &LinuxStepRunner);
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Runner));
        assert_eq!(result.jobs[0].steps[1].status, StepStatus::RunnerError);
        assert!(result.jobs[0].steps[1]
            .output
            .contains("SHA-256 verification failed"));
    }

    #[test]
    fn rust_resolver_skips_unix_rustup_proxy_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let make_fake_rust = |root: &Path, rustc_out: &str| {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let rustc = bin.join("rustc");
            let cargo = bin.join("cargo");
            fs::write(&rustc, format!("#!/bin/sh\necho '{rustc_out}'\n")).unwrap();
            fs::write(&cargo, "#!/bin/sh\necho 'cargo 1.90.0'\n").unwrap();
            for exe in [&rustc, &cargo] {
                let status = Command::new("chmod")
                    .args(["755", exe.to_string_lossy().as_ref()])
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        };

        let proxy_dir = dir.path().join("proxy");
        fs::create_dir_all(&proxy_dir).unwrap();
        let rustup = proxy_dir.join("rustup");
        fs::write(&rustup, "#!/bin/sh\necho 'rustup 1.28.0'\n").unwrap();
        let status = Command::new("chmod")
            .args(["755", rustup.to_string_lossy().as_ref()])
            .status()
            .unwrap();
        assert!(status.success());
        std::os::unix::fs::symlink(&rustup, proxy_dir.join("rustc")).unwrap();

        let v190 = dir.path().join("1.90.0-x86_64-unknown-linux-gnu");
        make_fake_rust(&v190, "rustc 1.90.0 (1159e78c4 2025-09-14)");

        let resolver = HostToolResolver::new().with_rust_dirs(vec![proxy_dir, v190.clone()]);
        let resolved = resolver.resolve(ToolKind::Rust, "1.90").unwrap();
        assert_eq!(resolved.resolved_version, "1.90.0");
        assert_eq!(resolved.root_dir, fs::canonicalize(&v190).unwrap());
    }
}
