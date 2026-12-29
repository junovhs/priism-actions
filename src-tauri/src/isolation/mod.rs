//! OS-independent isolation orchestration, per-job cache layout, and backend trait.

use crate::workflow::deps::{self, JobDependencyPlan, NpmManifests, NpmPrepSpec, PipPrepSpec};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::sha256_hex;
use crate::workflow::snapshot::SnapshotRequest;
use crate::workflow::toolchain::{ResolvedTool, ToolKind, ToolResolver};
use crate::workflow::WorkflowPlan;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(any(target_os = "linux", windows))]
mod exec_common;
#[cfg(target_os = "linux")]
mod exec_linux;
#[cfg(windows)]
mod exec_windows;
pub mod hosts;
#[cfg(windows)]
pub mod jail_windows;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "linux"))]
mod unsupported;

pub const PIP_MARKER_FILE: &str = "pip.ready.json";
pub const NPM_MARKER_FILE: &str = "npm.ready.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCacheLayout {
    pub root: PathBuf,
    pub pip_wheelhouse: PathBuf,
    pub pip_http: PathBuf,
    pub npm_cache: PathBuf,
}

impl JobCacheLayout {
    /// Creates strictly isolated `0700` writable cache directories for a single
    /// `(scope, job_id)` pair under `cache_root`.
    /// Appends a short SHA-256 suffix to each sanitized segment so distinct scopes
    /// or job IDs (e.g. `a-b` vs `a_b`) can never collide.
    pub fn for_job(cache_root: &Path, scope: &str, job_id: &str) -> Result<Self, String> {
        let scope_dir = sanitize_segment(scope, "scope");
        let job_dir = sanitize_segment(job_id, "job");

        ensure_private_dir(cache_root)?;
        let scope_root = cache_root.join(scope_dir);
        ensure_private_dir(&scope_root)?;
        let root = scope_root.join(job_dir);
        ensure_private_dir(&root)?;

        let pip_root = root.join("pip");
        let pip_wheelhouse = pip_root.join("wheelhouse");
        let pip_http = pip_root.join("http");
        let npm_cache = root.join("npm");

        ensure_private_dir(&pip_root)?;
        ensure_private_dir(&pip_wheelhouse)?;
        ensure_private_dir(&pip_http)?;
        ensure_private_dir(&npm_cache)?;

        Ok(Self {
            root,
            pip_wheelhouse,
            pip_http,
            npm_cache,
        })
    }
}

fn sanitize_segment(raw: &str, fallback: &str) -> String {
    let mut clean = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            clean.push(ch.to_ascii_lowercase());
        } else if !clean.ends_with('-') {
            clean.push('-');
        }
        if clean.len() >= 48 {
            break;
        }
    }
    let trimmed = clean.trim_matches('-');
    let base = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    let hash = sha256_hex(raw.as_bytes());
    format!("{base}-{}", &hash[..8])
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|e| format!("Failed to create cache directory '{}': {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        fs::set_permissions(path, perms).map_err(|e| {
            format!(
                "Failed to set 0700 permissions on '{}': {e}",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepPolicy {
    pub allow_network_fetch: bool,
    pub limits: ResourceLimits,
    pub cache_root: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    Hit,
    Populated,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepFailure {
    pub message: String,
    pub opt_in_required: bool,
    pub timed_out: bool,
}

impl PrepFailure {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            opt_in_required: false,
            timed_out: false,
        }
    }

    pub fn opt_in_required(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            opt_in_required: true,
            timed_out: false,
        }
    }

    pub fn timed_out(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            opt_in_required: false,
            timed_out: true,
        }
    }
}

impl fmt::Display for PrepFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PrepFailure {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPrepReport {
    pub tool: ToolKind,
    pub requested_version: String,
    pub resolved_version: String,
    pub cache_key: String,
    pub cache_dir: PathBuf,
    pub cache_state: CacheState,
    pub offline_verified: bool,
    pub log: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPrepStatus {
    Ready,
    Skipped,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobPrepReport {
    pub job_id: String,
    pub status: JobPrepStatus,
    pub effective_limits: ResourceLimits,
    pub cache_root: Option<PathBuf>,
    pub tools: Vec<ToolPrepReport>,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPrepReport {
    pub cache_root: PathBuf,
    pub allow_network_fetch: bool,
    pub limits: ResourceLimits,
    pub jobs: Vec<JobPrepReport>,
}

impl WorkflowPrepReport {
    pub fn all_ok(&self) -> bool {
        self.jobs.iter().all(|j| j.status != JobPrepStatus::Failed)
    }
}

pub trait IsolationBackend {
    fn prepare_pip(
        &self,
        tool: &ResolvedTool,
        spec: &PipPrepSpec,
        cache: &JobCacheLayout,
        policy: &PrepPolicy,
    ) -> Result<ToolPrepReport, PrepFailure>;

    fn prepare_npm(
        &self,
        tool: &ResolvedTool,
        spec: &NpmPrepSpec,
        manifests: &NpmManifests,
        cache: &JobCacheLayout,
        policy: &PrepPolicy,
    ) -> Result<ToolPrepReport, PrepFailure>;
}

pub fn default_backend() -> Box<dyn IsolationBackend> {
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxBackend)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(unsupported::UnsupportedBackend)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
struct UnsupportedStepRunner;

#[cfg(not(any(target_os = "linux", windows)))]
impl crate::workflow::exec::StepRunner for UnsupportedStepRunner {
    fn open_job(
        &self,
        _plan: &WorkflowPlan,
        _job: &crate::workflow::JobPlan,
        _req: &SnapshotRequest,
        _scope: &str,
        _effective_limits: &ResourceLimits,
        _options: &crate::workflow::exec::ExecOptions,
    ) -> Result<Box<dyn crate::workflow::exec::JobSession>, String> {
        Err("Isolated workflow execution is only supported on Linux and Windows hosts.".to_owned())
    }
}

pub fn default_step_runner() -> Box<dyn crate::workflow::exec::StepRunner> {
    #[cfg(target_os = "linux")]
    {
        Box::new(exec_linux::LinuxStepRunner)
    }
    #[cfg(windows)]
    {
        Box::new(exec_windows::WindowsStepRunner)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Box::new(UnsupportedStepRunner)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
struct UnsupportedHostCheck;

#[cfg(not(any(target_os = "linux", windows)))]
impl crate::workflow::toolchain::HostEnvironmentCheck for UnsupportedHostCheck {
    fn host_os(&self) -> crate::workflow::HostOs {
        if cfg!(target_os = "macos") {
            crate::workflow::HostOs::Macos
        } else {
            crate::workflow::HostOs::Unsupported
        }
    }

    fn check_shell(&self, shell: &str, _jailed: bool) -> Result<(), String> {
        Err(format!(
            "Workflow execution is unavailable on this OS; cannot run shell '{shell}'."
        ))
    }

    fn check_jail(&self) -> Option<String> {
        Some("Workflow execution is unavailable on macOS; only built-in source checks are supported.".to_owned())
    }
}

#[allow(dead_code)] // Wired by desktop_ipc workflow_preflight in Wave B.
pub fn default_host_check() -> Box<dyn crate::workflow::toolchain::HostEnvironmentCheck> {
    #[cfg(target_os = "linux")]
    {
        Box::new(exec_linux::LinuxHostCheck)
    }
    #[cfg(windows)]
    {
        Box::new(exec_windows::WindowsHostCheck)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Box::new(UnsupportedHostCheck)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct CacheMarker {
    tool: ToolKind,
    cache_key: String,
    resolved_version: String,
}

pub fn pip_marker_path(cache: &JobCacheLayout) -> PathBuf {
    cache.root.join(PIP_MARKER_FILE)
}

pub fn npm_marker_path(cache: &JobCacheLayout) -> PathBuf {
    cache.root.join(NPM_MARKER_FILE)
}

pub fn has_valid_marker(marker_path: &Path, cache_key: &str, resolved_version: &str) -> bool {
    let Ok(text) = fs::read_to_string(marker_path) else {
        return false;
    };
    let Ok(marker) = serde_json::from_str::<CacheMarker>(&text) else {
        return false;
    };
    marker.cache_key == cache_key && marker.resolved_version == resolved_version
}

pub(crate) fn write_marker_atomic(
    marker_path: &Path,
    tool: ToolKind,
    cache_key: &str,
    resolved_version: &str,
) -> Result<(), String> {
    let parent = marker_path
        .parent()
        .ok_or_else(|| format!("Invalid marker path '{}'.", marker_path.display()))?;
    ensure_private_dir(parent)?;

    let marker = CacheMarker {
        tool,
        cache_key: cache_key.to_owned(),
        resolved_version: resolved_version.to_owned(),
    };
    let bytes = serde_json::to_vec(&marker)
        .map_err(|e| format!("Failed to serialize cache marker: {e}"))?;

    let tmp_name = format!(
        ".{}.tmp-{}",
        marker_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("marker"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut file = File::create(&tmp_path)
            .map_err(|e| format!("Failed to create temp marker '{}': {e}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("Failed to write temp marker '{}': {e}", tmp_path.display()))?;
    }
    fs::rename(&tmp_path, marker_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "Failed to finalize cache marker '{}': {e}",
            marker_path.display()
        )
    })
}

/// Orchestrates offline-first, per-job isolated dependency preparation across
/// selected workflow jobs.
///
/// Guarantees:
/// - Offline-first: valid cache markers are verified offline with `allow_network_fetch: false`.
/// - Opt-in network: on a cache miss with `!policy.allow_network_fetch`, fails immediately
///   with an opt-in diagnostic and never calls the backend.
/// - Atomic marker: completion markers are written ONLY after `offline_verified == true`.
/// - Per-job failure isolation: an error in one job records `JobPrepStatus::Failed` and
///   never blocks or mutates sibling jobs.
pub fn prepare_workflow_jobs(
    plan: &WorkflowPlan,
    req: &SnapshotRequest,
    scope: &str,
    selected_job: Option<&str>,
    policy: &PrepPolicy,
    resolver: &dyn ToolResolver,
    backend: &dyn IsolationBackend,
) -> Result<WorkflowPrepReport, String> {
    policy.limits.validate()?;

    if let Some(target) = selected_job {
        if !plan.jobs.iter().any(|j| j.id == target) {
            return Err(format!("Job '{target}' was not found in workflow."));
        }
    }

    let mut reports = Vec::new();
    for job in &plan.jobs {
        if let Some(target) = selected_job {
            if job.id != target {
                continue;
            }
        }
        let report = prepare_single_job(job, req, scope, policy, resolver, backend);
        reports.push(report);
    }

    Ok(WorkflowPrepReport {
        cache_root: policy.cache_root.clone(),
        allow_network_fetch: policy.allow_network_fetch,
        limits: policy.limits.clone(),
        jobs: reports,
    })
}

fn prepare_single_job(
    job: &crate::workflow::JobPlan,
    req: &SnapshotRequest,
    scope: &str,
    policy: &PrepPolicy,
    resolver: &dyn ToolResolver,
    backend: &dyn IsolationBackend,
) -> JobPrepReport {
    let effective_limits = policy.limits.effective_for_job(job.timeout_minutes);
    if let Err(err) = effective_limits.validate() {
        return JobPrepReport {
            job_id: job.id.clone(),
            status: JobPrepStatus::Failed,
            effective_limits,
            cache_root: None,
            tools: Vec::new(),
            errors: vec![format!("Invalid effective resource limits: {err}")],
        };
    }

    let dep_plan: JobDependencyPlan = match deps::extract_job_dependencies(job, req) {
        Ok(p) => p,
        Err(err) => {
            return JobPrepReport {
                job_id: job.id.clone(),
                status: JobPrepStatus::Failed,
                effective_limits,
                cache_root: None,
                tools: Vec::new(),
                errors: vec![err],
            };
        }
    };

    if dep_plan.pip.is_none() && dep_plan.npm.is_none() {
        return JobPrepReport {
            job_id: job.id.clone(),
            status: JobPrepStatus::Skipped,
            effective_limits,
            cache_root: None,
            tools: Vec::new(),
            errors: Vec::new(),
        };
    }

    let cache = match JobCacheLayout::for_job(&policy.cache_root, scope, &job.id) {
        Ok(c) => c,
        Err(err) => {
            return JobPrepReport {
                job_id: job.id.clone(),
                status: JobPrepStatus::Failed,
                effective_limits,
                cache_root: None,
                tools: Vec::new(),
                errors: vec![err],
            };
        }
    };

    let job_policy = PrepPolicy {
        allow_network_fetch: policy.allow_network_fetch,
        limits: effective_limits.clone(),
        cache_root: policy.cache_root.clone(),
    };
    let offline_policy = PrepPolicy {
        allow_network_fetch: false,
        limits: effective_limits.clone(),
        cache_root: policy.cache_root.clone(),
    };

    let mut tools = Vec::new();
    let mut errors = Vec::new();

    if let Some(pip_spec) = &dep_plan.pip {
        match resolver.resolve(ToolKind::Python, &pip_spec.python_version) {
            Err(err) => errors.push(err),
            Ok(tool) => {
                let marker = pip_marker_path(&cache);
                let cache_hit =
                    has_valid_marker(&marker, &pip_spec.cache_key, &tool.resolved_version);
                if !cache_hit && !job_policy.allow_network_fetch {
                    errors.push(format!(
                        "Python dependency cache miss for job '{}' (cache key {}). Network fetch is disabled; re-run with --allow-network to populate the isolated cache.",
                        job.id,
                        &pip_spec.cache_key[..pip_spec.cache_key.len().min(12)]
                    ));
                } else {
                    let active_policy = if cache_hit {
                        &offline_policy
                    } else {
                        &job_policy
                    };
                    match backend.prepare_pip(&tool, pip_spec, &cache, active_policy) {
                        Ok(report) => {
                            if !report.offline_verified {
                                errors.push(format!(
                                    "Python prep for job '{}' did not complete offline verification.",
                                    job.id
                                ));
                            } else if !cache_hit {
                                if let Err(e) = write_marker_atomic(
                                    &marker,
                                    ToolKind::Python,
                                    &pip_spec.cache_key,
                                    &tool.resolved_version,
                                ) {
                                    errors.push(e);
                                } else {
                                    tools.push(report);
                                }
                            } else {
                                tools.push(report);
                            }
                        }
                        Err(fail) => errors.push(fail.message),
                    }
                }
            }
        }
    }

    if let Some(npm_spec) = &dep_plan.npm {
        match deps::load_npm_manifests(req, &npm_spec.manifest_dir) {
            Err(err) => errors.push(err),
            Ok(manifests) => match resolver.resolve(ToolKind::Node, &npm_spec.node_version) {
                Err(err) => errors.push(err),
                Ok(tool) => {
                    let marker = npm_marker_path(&cache);
                    let cache_hit =
                        has_valid_marker(&marker, &npm_spec.cache_key, &tool.resolved_version);
                    if !cache_hit && !job_policy.allow_network_fetch {
                        errors.push(format!(
                            "Node dependency cache miss for job '{}' (cache key {}). Network fetch is disabled; re-run with --allow-network to populate the isolated cache.",
                            job.id,
                            &npm_spec.cache_key[..npm_spec.cache_key.len().min(12)]
                        ));
                    } else {
                        let active_policy = if cache_hit {
                            &offline_policy
                        } else {
                            &job_policy
                        };
                        match backend.prepare_npm(
                            &tool,
                            npm_spec,
                            &manifests,
                            &cache,
                            active_policy,
                        ) {
                            Ok(report) => {
                                if !report.offline_verified {
                                    errors.push(format!(
                                        "Node prep for job '{}' did not complete offline verification.",
                                        job.id
                                    ));
                                } else if !cache_hit {
                                    if let Err(e) = write_marker_atomic(
                                        &marker,
                                        ToolKind::Node,
                                        &npm_spec.cache_key,
                                        &tool.resolved_version,
                                    ) {
                                        errors.push(e);
                                    } else {
                                        tools.push(report);
                                    }
                                } else {
                                    tools.push(report);
                                }
                            }
                            Err(fail) => errors.push(fail.message),
                        }
                    }
                }
            },
        }
    }

    let status = if errors.is_empty() {
        JobPrepStatus::Ready
    } else {
        JobPrepStatus::Failed
    };

    JobPrepReport {
        job_id: job.id.clone(),
        status,
        effective_limits,
        cache_root: Some(cache.root),
        tools,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::parser::parse_workflow_yaml;
    use crate::workflow::{WorkflowSource, WORKFLOW_SCHEMA_VERSION};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn make_req(dir: &Path, yaml: &str) -> SnapshotRequest {
        let path = dir.join("ci.yml");
        fs::write(&path, yaml).unwrap();
        SnapshotRequest::File {
            path: path.to_string_lossy().into_owned(),
        }
    }

    struct MockResolver {
        python_err: Option<String>,
        node_err: Option<String>,
    }

    impl ToolResolver for MockResolver {
        fn resolve(&self, kind: ToolKind, requested: &str) -> Result<ResolvedTool, String> {
            match kind {
                ToolKind::Python => {
                    if let Some(e) = &self.python_err {
                        return Err(e.clone());
                    }
                    Ok(ResolvedTool {
                        kind,
                        requested: requested.to_owned(),
                        resolved_version: "3.12.15".to_owned(),
                        root_dir: PathBuf::from("/opt/fake-python"),
                        executable_rel: PathBuf::from("bin/python3"),
                        package_manager_rel: Some(PathBuf::from("bin/pip3")),
                        is_system_usr: false,
                    })
                }
                ToolKind::Node => {
                    if let Some(e) = &self.node_err {
                        return Err(e.clone());
                    }
                    Ok(ResolvedTool {
                        kind,
                        requested: requested.to_owned(),
                        resolved_version: "24.22.0".to_owned(),
                        root_dir: PathBuf::from("/opt/fake-node"),
                        executable_rel: PathBuf::from("bin/node"),
                        package_manager_rel: Some(PathBuf::from(
                            "lib/node_modules/npm/bin/npm-cli.js",
                        )),
                        is_system_usr: false,
                    })
                }
                ToolKind::Rust => Ok(ResolvedTool {
                    kind,
                    requested: requested.to_owned(),
                    resolved_version: "1.90.0".to_owned(),
                    root_dir: PathBuf::from("/opt/fake-rust"),
                    executable_rel: PathBuf::from("bin/rustc"),
                    package_manager_rel: Some(PathBuf::from("bin/cargo")),
                    is_system_usr: false,
                }),
                ToolKind::Go => Ok(ResolvedTool {
                    kind,
                    requested: requested.to_owned(),
                    resolved_version: "1.22.5".to_owned(),
                    root_dir: PathBuf::from("/opt/fake-go"),
                    executable_rel: PathBuf::from("bin/go"),
                    package_manager_rel: None,
                    is_system_usr: false,
                }),
                ToolKind::Uv => Ok(ResolvedTool {
                    kind,
                    requested: requested.to_owned(),
                    resolved_version: "0.5.14".to_owned(),
                    root_dir: PathBuf::from("/opt/fake-uv"),
                    executable_rel: PathBuf::from("bin/uv"),
                    package_manager_rel: None,
                    is_system_usr: false,
                }),
                ToolKind::CliTool => Ok(ResolvedTool {
                    kind,
                    requested: requested.to_owned(),
                    resolved_version: "installed".to_owned(),
                    root_dir: PathBuf::from("/opt/fake-tools"),
                    executable_rel: PathBuf::from("bin/cargo-nextest"),
                    package_manager_rel: None,
                    is_system_usr: false,
                }),
            }
        }
    }

    #[derive(Default)]
    struct MockBackend {
        pip_fail: Option<PrepFailure>,
        npm_fail: Option<PrepFailure>,
        pip_unverified: bool,
        pip_calls: RefCell<Vec<(bool, u64, String)>>,
        npm_calls: RefCell<Vec<(bool, u64, String)>>,
    }

    impl IsolationBackend for MockBackend {
        fn prepare_pip(
            &self,
            tool: &ResolvedTool,
            spec: &PipPrepSpec,
            cache: &JobCacheLayout,
            policy: &PrepPolicy,
        ) -> Result<ToolPrepReport, PrepFailure> {
            self.pip_calls.borrow_mut().push((
                policy.allow_network_fetch,
                policy.limits.timeout_secs,
                spec.cache_key.clone(),
            ));
            if let Some(err) = &self.pip_fail {
                return Err(err.clone());
            }
            Ok(ToolPrepReport {
                tool: ToolKind::Python,
                requested_version: tool.requested.clone(),
                resolved_version: tool.resolved_version.clone(),
                cache_key: spec.cache_key.clone(),
                cache_dir: cache.pip_wheelhouse.clone(),
                cache_state: if policy.allow_network_fetch {
                    CacheState::Populated
                } else {
                    CacheState::Hit
                },
                offline_verified: !self.pip_unverified,
                log: "mock pip ok".to_owned(),
            })
        }

        fn prepare_npm(
            &self,
            tool: &ResolvedTool,
            spec: &NpmPrepSpec,
            _manifests: &NpmManifests,
            cache: &JobCacheLayout,
            policy: &PrepPolicy,
        ) -> Result<ToolPrepReport, PrepFailure> {
            self.npm_calls.borrow_mut().push((
                policy.allow_network_fetch,
                policy.limits.timeout_secs,
                spec.cache_key.clone(),
            ));
            if let Some(err) = &self.npm_fail {
                return Err(err.clone());
            }
            Ok(ToolPrepReport {
                tool: ToolKind::Node,
                requested_version: tool.requested.clone(),
                resolved_version: tool.resolved_version.clone(),
                cache_key: spec.cache_key.clone(),
                cache_dir: cache.npm_cache.clone(),
                cache_state: if policy.allow_network_fetch {
                    CacheState::Populated
                } else {
                    CacheState::Hit
                },
                offline_verified: true,
                log: "mock npm ok".to_owned(),
            })
        }
    }

    fn two_pip_jobs_yaml() -> &'static str {
        r#"
name: CI
on: [push]
jobs:
  verify:
    runs-on: ubuntu-latest
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install pytest==8.3.3
  other:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install ruff==0.6.9
"#
    }

    #[test]
    fn job_cache_layout_separates_scopes_and_jobs_with_private_perms() {
        let tmp = tempdir().unwrap();
        let a = JobCacheLayout::for_job(tmp.path(), "repo-a", "verify").unwrap();
        let b = JobCacheLayout::for_job(tmp.path(), "repo-a", "site").unwrap();
        let c = JobCacheLayout::for_job(tmp.path(), "repo-b", "verify").unwrap();
        let d = JobCacheLayout::for_job(tmp.path(), "repo/a", "verify").unwrap();

        assert_ne!(a.root, b.root);
        assert_ne!(a.root, c.root);
        assert_ne!(a.root, d.root);
        assert_ne!(a.pip_wheelhouse, b.pip_wheelhouse);
        assert_ne!(a.npm_cache, b.npm_cache);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [&a.root, &a.pip_wheelhouse, &a.pip_http, &a.npm_cache] {
                let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "expected 0700 on {}", p.display());
            }
        }
    }

    #[test]
    fn cold_cache_requires_opt_in_and_never_calls_backend() {
        let tmp = tempdir().unwrap();
        let yaml = two_pip_jobs_yaml();
        let plan = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        assert_eq!(plan.schema_version, WORKFLOW_SCHEMA_VERSION);
        let req = make_req(tmp.path(), yaml);
        let policy = PrepPolicy {
            allow_network_fetch: false,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().to_path_buf(),
        };
        let resolver = MockResolver {
            python_err: None,
            node_err: None,
        };
        let backend = MockBackend::default();

        let report =
            prepare_workflow_jobs(&plan, &req, "test/repo", None, &policy, &resolver, &backend)
                .unwrap();
        assert!(!report.all_ok());
        assert_eq!(backend.pip_calls.borrow().len(), 0);
        for job in &report.jobs {
            assert_eq!(job.status, JobPrepStatus::Failed);
            assert!(job.errors[0].contains("--allow-network"));
        }
    }

    #[test]
    fn populate_then_offline_hit_and_cache_key_invalidation() {
        let tmp = tempdir().unwrap();
        let yaml_v1 = r#"
name: CI
on: [push]
jobs:
  verify:
    runs-on: ubuntu-latest
    timeout-minutes: 5
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install pytest==8.3.3
"#;
        let plan_v1 = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml_v1,
        );
        let req_v1 = make_req(tmp.path(), yaml_v1);
        let resolver = MockResolver {
            python_err: None,
            node_err: None,
        };
        let backend = MockBackend::default();

        // 1. Cold populate with allow_network_fetch = true
        let online_policy = PrepPolicy {
            allow_network_fetch: true,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().to_path_buf(),
        };
        let report1 = prepare_workflow_jobs(
            &plan_v1,
            &req_v1,
            "test/repo",
            Some("verify"),
            &online_policy,
            &resolver,
            &backend,
        )
        .unwrap();
        assert!(report1.all_ok());
        assert_eq!(report1.jobs[0].effective_limits.timeout_secs, 300);
        assert_eq!(report1.jobs[0].tools[0].cache_state, CacheState::Populated);
        assert_eq!(backend.pip_calls.borrow()[0].0, true);
        assert_eq!(backend.pip_calls.borrow()[0].1, 300);

        // 2. Warm repeat with allow_network_fetch = false -> offline hit
        let offline_policy = PrepPolicy {
            allow_network_fetch: false,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().to_path_buf(),
        };
        let report2 = prepare_workflow_jobs(
            &plan_v1,
            &req_v1,
            "test/repo",
            Some("verify"),
            &offline_policy,
            &resolver,
            &backend,
        )
        .unwrap();
        assert!(report2.all_ok());
        assert_eq!(report2.jobs[0].tools[0].cache_state, CacheState::Hit);
        assert_eq!(backend.pip_calls.borrow()[1].0, false);

        // 3. Changing requirement invalidates cache key -> offline run fails with opt-in error
        let yaml_v2 = yaml_v1.replace("8.3.3", "8.3.4");
        let plan_v2 = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            &yaml_v2,
        );
        let req_v2 = make_req(tmp.path(), &yaml_v2);
        let report3 = prepare_workflow_jobs(
            &plan_v2,
            &req_v2,
            "test/repo",
            Some("verify"),
            &offline_policy,
            &resolver,
            &backend,
        )
        .unwrap();
        assert!(!report3.all_ok());
        assert_eq!(backend.pip_calls.borrow().len(), 2);
        assert!(report3.jobs[0].errors[0].contains("--allow-network"));
    }

    #[test]
    fn failed_or_unverified_prep_never_writes_cache_marker() {
        let tmp = tempdir().unwrap();
        let yaml = two_pip_jobs_yaml();
        let plan = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let req = make_req(tmp.path(), yaml);
        let resolver = MockResolver {
            python_err: None,
            node_err: None,
        };
        let policy = PrepPolicy {
            allow_network_fetch: true,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().to_path_buf(),
        };

        let failing_backend = MockBackend {
            pip_fail: Some(PrepFailure::new("boom")),
            ..Default::default()
        };
        let report = prepare_workflow_jobs(
            &plan,
            &req,
            "test/repo",
            Some("verify"),
            &policy,
            &resolver,
            &failing_backend,
        )
        .unwrap();
        assert!(!report.all_ok());
        let cache_root = report.jobs[0].cache_root.as_ref().unwrap();
        assert!(!cache_root.join(PIP_MARKER_FILE).exists());

        let unverified_backend = MockBackend {
            pip_unverified: true,
            ..Default::default()
        };
        let report2 = prepare_workflow_jobs(
            &plan,
            &req,
            "test/repo",
            Some("verify"),
            &policy,
            &resolver,
            &unverified_backend,
        )
        .unwrap();
        assert!(!report2.all_ok());
        assert!(!cache_root.join(PIP_MARKER_FILE).exists());

        // Subsequent offline retry still misses cache (no poisoning)
        let offline_policy = PrepPolicy {
            allow_network_fetch: false,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().to_path_buf(),
        };
        let ok_backend = MockBackend::default();
        let report3 = prepare_workflow_jobs(
            &plan,
            &req,
            "test/repo",
            Some("verify"),
            &offline_policy,
            &resolver,
            &ok_backend,
        )
        .unwrap();
        assert!(!report3.all_ok());
        assert_eq!(ok_backend.pip_calls.borrow().len(), 0);
    }

    #[test]
    fn per_job_failure_isolation_on_unavailable_tool_leaves_sibling_ready() {
        let tmp = tempdir().unwrap();
        let yaml = r#"
name: CI
on: [push]
jobs:
  py_job:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.99"
      - run: pip install pytest==8.3.3
  empty_job:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo ok
"#;
        let plan = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let req = make_req(tmp.path(), yaml);
        let resolver = MockResolver {
            python_err: Some(
                "Python '3.99' was not found (available versions: 3.12.15).".to_owned(),
            ),
            node_err: None,
        };
        let backend = MockBackend::default();
        let policy = PrepPolicy {
            allow_network_fetch: true,
            limits: ResourceLimits::workflow_default(),
            cache_root: tmp.path().to_path_buf(),
        };

        let report =
            prepare_workflow_jobs(&plan, &req, "test/repo", None, &policy, &resolver, &backend)
                .unwrap();
        assert!(!report.all_ok());
        let by_id: BTreeMap<_, _> = report.jobs.iter().map(|j| (j.job_id.as_str(), j)).collect();
        assert_eq!(by_id["py_job"].status, JobPrepStatus::Failed);
        assert!(by_id["py_job"].errors[0].contains("3.99"));
        assert_eq!(by_id["empty_job"].status, JobPrepStatus::Skipped);
    }
}
