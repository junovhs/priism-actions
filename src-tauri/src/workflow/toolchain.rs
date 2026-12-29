//! OS-independent toolchain version parsing and host tool discovery for Python, Node, Rust, Go, uv, and CLI tools.

use crate::workflow::deps;
use crate::workflow::snapshot::SnapshotRequest;
use crate::workflow::{HostOs, StepKind, ToolSetupSpec, WorkflowPlan, WorkflowSource};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    pub id: String,
    pub name: Option<String>,
    pub host_os: HostOs,
    pub launchable: bool,
    pub needs: Vec<String>,
    pub routed_local: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub path: String,
    pub name: Option<String>,
    pub launchable: bool,
    pub triggers: Vec<String>,
    pub routed_local: Vec<String>,
    pub jobs: Vec<JobSummary>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCheckItem {
    pub job_id: String,
    pub kind: ToolKind,
    pub requested: String,
    pub resolved_version: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCheckItem {
    pub job_id: String,
    pub shell: String,
    pub available: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub host_os: HostOs,
    pub workflow_path: String,
    pub ready: bool,
    pub host_runnable_jobs: Vec<String>,
    pub tools: Vec<ToolCheckItem>,
    pub shells: Vec<ShellCheckItem>,
    pub jail_unavailable_reason: Option<String>,
}

pub trait HostEnvironmentCheck {
    fn host_os(&self) -> HostOs;
    fn check_shell(&self, shell: &str, jailed: bool) -> Result<(), String>;
    fn check_jail(&self) -> Option<String>;
}

/// The jobs this computer can finish: target-OS jobs (respecting `default_job_selection`)
/// whose `needs` dependencies are all also runnable on this host.
pub fn host_runnable_jobs(plan: &WorkflowPlan, target_os: HostOs) -> Vec<String> {
    let mut jobs: Vec<&crate::workflow::JobPlan> = plan
        .jobs
        .iter()
        .filter(|job| job.runner.host_os == target_os)
        .collect();
    if let Some(moved) = plan.default_job_selection() {
        jobs.retain(|job| moved.contains(&job.id));
    }
    loop {
        let ids: Vec<String> = jobs.iter().map(|job| job.id.clone()).collect();
        jobs.retain(|job| job.needs.iter().all(|need| ids.contains(need)));
        if jobs.len() == ids.len() {
            return ids;
        }
    }
}

fn workflow_path_from_source(source: &WorkflowSource) -> String {
    match source {
        WorkflowSource::GitSnapshot { workflow_path, .. }
        | WorkflowSource::Archive { workflow_path, .. }
        | WorkflowSource::Inline { workflow_path } => workflow_path.clone(),
        WorkflowSource::File { path } => path.clone(),
    }
}

/// Checks tools, shells, and sandbox availability for target jobs in a workflow plan.
/// Executes zero workflow code; optional `go-version-file` reads use `deps::read_snapshot_file`.
pub fn preflight_workflow(
    plan: &WorkflowPlan,
    req: Option<&SnapshotRequest>,
    selected_jobs: Option<&[String]>,
    jailed: bool,
    resolver: &dyn ToolResolver,
    host: &dyn HostEnvironmentCheck,
) -> PreflightReport {
    let host_os = host.host_os();
    let runnable = host_runnable_jobs(plan, host_os);
    let jail_unavailable_reason = if jailed { host.check_jail() } else { None };

    let mut tools = Vec::new();
    let mut shells = Vec::new();
    let mut seen_tools: HashSet<(String, ToolKind, String)> = HashSet::new();
    let mut seen_shells: HashSet<(String, String)> = HashSet::new();

    for job in &plan.jobs {
        if !runnable.contains(&job.id) {
            continue;
        }
        if let Some(selected) = selected_jobs {
            if !selected.contains(&job.id) {
                continue;
            }
        }

        let has_setup_python = job
            .tool_setups
            .iter()
            .any(|spec| matches!(spec, ToolSetupSpec::Python(_)));

        let mut record_tool =
            |kind: ToolKind, requested: &str, outcome: Result<String, String>| {
                let key = (job.id.clone(), kind, requested.to_owned());
                if !seen_tools.insert(key) {
                    return;
                }
                match outcome {
                    Ok(ver) => tools.push(ToolCheckItem {
                        job_id: job.id.clone(),
                        kind,
                        requested: requested.to_owned(),
                        resolved_version: Some(ver),
                        error: None,
                    }),
                    Err(err) => tools.push(ToolCheckItem {
                        job_id: job.id.clone(),
                        kind,
                        requested: requested.to_owned(),
                        resolved_version: None,
                        error: Some(err),
                    }),
                }
            };

        for setup in &job.tool_setups {
            match setup {
                ToolSetupSpec::Python(s) => {
                    let res = resolver
                        .resolve(ToolKind::Python, &s.python_version)
                        .map(|r| r.resolved_version);
                    record_tool(ToolKind::Python, &s.python_version, res);
                }
                ToolSetupSpec::Node(s) => {
                    let res = resolver
                        .resolve(ToolKind::Node, &s.node_version)
                        .map(|r| r.resolved_version);
                    record_tool(ToolKind::Node, &s.node_version, res);
                }
                ToolSetupSpec::Rust(s) => {
                    let res = resolver
                        .resolve(ToolKind::Rust, &s.toolchain)
                        .map(|r| r.resolved_version);
                    record_tool(ToolKind::Rust, &s.toolchain, res);
                }
                ToolSetupSpec::Go(s) => {
                    if let Some(ver) = s
                        .go_version
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        let res = resolver
                            .resolve(ToolKind::Go, ver)
                            .map(|r| r.resolved_version);
                        record_tool(ToolKind::Go, ver, res);
                    } else if let Some(rel_file) = s
                        .go_version_file
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        let parsed = match req {
                            Some(snapshot_req) => deps::read_snapshot_file(snapshot_req, rel_file)
                                .and_then(|bytes| {
                                    String::from_utf8(bytes).map_err(|e| {
                                        format!(
                                            "go-version-file '{rel_file}' is not valid UTF-8: {e}"
                                        )
                                    })
                                })
                                .and_then(|content| {
                                    parse_go_version_file(&content).map_err(|e| {
                                        format!(
                                            "Failed to parse go-version-file '{rel_file}': {e}"
                                        )
                                    })
                                }),
                            None => Err(format!(
                                "Cannot read go-version-file '{rel_file}' without a workflow snapshot."
                            )),
                        };
                        match parsed {
                            Ok(ver) => {
                                let res = resolver
                                    .resolve(ToolKind::Go, &ver)
                                    .map(|r| r.resolved_version);
                                record_tool(ToolKind::Go, &ver, res);
                            }
                            Err(err) => {
                                record_tool(ToolKind::Go, rel_file, Err(err));
                            }
                        }
                    } else {
                        let res = resolver
                            .resolve(ToolKind::Go, "any")
                            .map(|r| r.resolved_version);
                        record_tool(ToolKind::Go, "any", res);
                    }
                }
                ToolSetupSpec::Uv(s) => {
                    let uv_ver = s
                        .version
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .unwrap_or("latest");
                    let res = resolver
                        .resolve(ToolKind::Uv, uv_ver)
                        .map(|r| r.resolved_version);
                    record_tool(ToolKind::Uv, uv_ver, res);
                    if !has_setup_python {
                        if let Some(py_ver) = s
                            .python_version
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            let py_res = resolver
                                .resolve(ToolKind::Python, py_ver)
                                .map(|r| r.resolved_version);
                            record_tool(ToolKind::Python, py_ver, py_res);
                        }
                    }
                }
                ToolSetupSpec::InstallTools(s) => {
                    for req_tool in &s.tools {
                        let requested = match req_tool
                            .version
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            Some(v) => format!("{}@{v}", req_tool.name),
                            None => req_tool.name.clone(),
                        };
                        let res = resolver
                            .resolve(ToolKind::CliTool, &requested)
                            .map(|r| r.resolved_version);
                        record_tool(ToolKind::CliTool, &requested, res);
                    }
                }
            }
        }

        for step in &job.steps {
            if let StepKind::Run(run) = &step.kind {
                let shell_key = (job.id.clone(), run.shell.clone());
                if !seen_shells.insert(shell_key) {
                    continue;
                }
                match host.check_shell(&run.shell, jailed) {
                    Ok(()) => shells.push(ShellCheckItem {
                        job_id: job.id.clone(),
                        shell: run.shell.clone(),
                        available: true,
                        error: None,
                    }),
                    Err(err) => shells.push(ShellCheckItem {
                        job_id: job.id.clone(),
                        shell: run.shell.clone(),
                        available: false,
                        error: Some(err),
                    }),
                }
            }
        }
    }

    let ready = jail_unavailable_reason.is_none()
        && !runnable.is_empty()
        && tools.iter().all(|t| t.error.is_none())
        && shells.iter().all(|s| s.available);

    PreflightReport {
        host_os,
        workflow_path: workflow_path_from_source(&plan.source),
        ready,
        host_runnable_jobs: runnable,
        tools,
        shells,
        jail_unavailable_reason,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Python,
    Node,
    Rust,
    Go,
    Uv,
    CliTool,
}

impl ToolKind {
    pub fn display_name(self) -> &'static str {
        match self {
            ToolKind::Python => "Python",
            ToolKind::Node => "Node",
            ToolKind::Rust => "Rust",
            ToolKind::Go => "Go",
            ToolKind::Uv => "uv",
            ToolKind::CliTool => "CLI tool",
        }
    }

    pub fn env_override_var(self) -> &'static str {
        match self {
            ToolKind::Python => "PRIISM_PYTHON_DIRS",
            ToolKind::Node => "PRIISM_NODE_DIRS",
            ToolKind::Rust => "PRIISM_RUST_DIRS",
            ToolKind::Go => "PRIISM_GO_DIRS",
            ToolKind::Uv => "PRIISM_UV_DIRS",
            ToolKind::CliTool => "PRIISM_TOOL_DIRS",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSpec {
    pub raw: String,
    pub major: u32,
    pub minor: Option<u32>,
    pub patch: Option<u32>,
}

impl VersionSpec {
    /// Parses version selectors such as `"3.12"`, `"3.12.15"`, `"24"`, `"v24"`, `"24.22"`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Version specification must not be empty.".to_owned());
        }
        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let parts: Vec<&str> = stripped.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return Err(format!(
                "Invalid version specification '{raw}' (expected major, major.minor, or major.minor.patch)."
            ));
        }

        let parse_part = |s: &str| -> Result<u32, String> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("Invalid numeric segment '{s}' in version '{raw}'."));
            }
            s.parse::<u32>()
                .map_err(|e| format!("Invalid numeric segment '{s}' in version '{raw}': {e}"))
        };

        let major = parse_part(parts[0])?;
        let minor = if parts.len() >= 2 {
            Some(parse_part(parts[1])?)
        } else {
            None
        };
        let patch = if parts.len() == 3 {
            Some(parse_part(parts[2])?)
        } else {
            None
        };

        Ok(Self {
            raw: trimmed.to_owned(),
            major,
            minor,
            patch,
        })
    }

    pub fn matches(&self, version: (u32, u32, u32)) -> bool {
        if self.major != version.0 {
            return false;
        }
        if let Some(m) = self.minor {
            if m != version.1 {
                return false;
            }
        }
        if let Some(p) = self.patch {
            if p != version.2 {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTool {
    pub kind: ToolKind,
    pub requested: String,
    pub resolved_version: String,
    pub root_dir: PathBuf,
    pub executable_rel: PathBuf,
    pub package_manager_rel: Option<PathBuf>,
    pub is_system_usr: bool,
}

pub trait ToolResolver {
    fn resolve(&self, kind: ToolKind, requested: &str) -> Result<ResolvedTool, String>;
}

#[derive(Clone, Debug, Default)]
pub struct HostToolResolver {
    extra_python_dirs: Vec<PathBuf>,
    extra_node_dirs: Vec<PathBuf>,
    extra_rust_dirs: Vec<PathBuf>,
    extra_go_dirs: Vec<PathBuf>,
    extra_uv_dirs: Vec<PathBuf>,
    extra_tool_dirs: Vec<PathBuf>,
}

impl HostToolResolver {
    #[allow(dead_code)] // Convenience constructor alongside Default; wired in ISS-17.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a resolver with explicit directory overrides (checked before env/host roots).
    #[allow(dead_code)] // Used by unit tests and deferred ISS-17 callers.
    pub fn with_overrides(extra_python_dirs: Vec<PathBuf>, extra_node_dirs: Vec<PathBuf>) -> Self {
        Self {
            extra_python_dirs,
            extra_node_dirs,
            extra_rust_dirs: Vec::new(),
            extra_go_dirs: Vec::new(),
            extra_uv_dirs: Vec::new(),
            extra_tool_dirs: Vec::new(),
        }
    }

    /// Attaches explicit Rust toolchain directories (checked before env/host roots).
    #[cfg(test)]
    pub fn with_rust_dirs(mut self, extra_rust_dirs: Vec<PathBuf>) -> Self {
        self.extra_rust_dirs = extra_rust_dirs;
        self
    }

    /// Attaches explicit Go toolchain directories (checked before env/host roots).
    #[allow(dead_code)]
    pub fn with_go_dirs(mut self, extra_go_dirs: Vec<PathBuf>) -> Self {
        self.extra_go_dirs = extra_go_dirs;
        self
    }

    /// Attaches explicit uv directories (checked before env/host roots).
    #[allow(dead_code)]
    pub fn with_uv_dirs(mut self, extra_uv_dirs: Vec<PathBuf>) -> Self {
        self.extra_uv_dirs = extra_uv_dirs;
        self
    }

    /// Attaches explicit CLI tool directories (checked before env/host roots).
    #[allow(dead_code)]
    pub fn with_tool_dirs(mut self, extra_tool_dirs: Vec<PathBuf>) -> Self {
        self.extra_tool_dirs = extra_tool_dirs;
        self
    }

    fn candidate_dirs(&self, kind: ToolKind) -> Vec<PathBuf> {
        let mut dirs = Vec::new();

        // 1. Explicit overrides passed programmatically
        match kind {
            ToolKind::Python => dirs.extend(self.extra_python_dirs.iter().cloned()),
            ToolKind::Node => dirs.extend(self.extra_node_dirs.iter().cloned()),
            ToolKind::Rust => dirs.extend(self.extra_rust_dirs.iter().cloned()),
            ToolKind::Go => dirs.extend(self.extra_go_dirs.iter().cloned()),
            ToolKind::Uv => dirs.extend(self.extra_uv_dirs.iter().cloned()),
            ToolKind::CliTool => dirs.extend(self.extra_tool_dirs.iter().cloned()),
        }

        // 2. PRIISM_*_DIRS env overrides
        if let Some(val) = std::env::var_os(kind.env_override_var()) {
            for entry in std::env::split_paths(&val) {
                if !entry.as_os_str().is_empty() {
                    dirs.push(entry);
                }
            }
        }

        // 3. Standard user version-manager roots (independent of interactive shell PATH)
        if let Some(home) = dirs::home_dir() {
            match kind {
                ToolKind::Python => {
                    push_child_dirs(&mut dirs, &home.join(".local/share/uv/python"));
                    push_child_dirs(&mut dirs, &home.join(".pyenv/versions"));
                    dirs.push(home.join(".local/bin"));
                }
                ToolKind::Node => {
                    push_child_dirs(&mut dirs, &home.join(".nvm/versions/node"));
                    push_nested_dirs(
                        &mut dirs,
                        &home.join(".local/share/fnm/node-versions"),
                        "installation",
                    );
                    push_nested_dirs(&mut dirs, &home.join(".fnm/node-versions"), "installation");
                    push_child_dirs(&mut dirs, &home.join(".volta/tools/image/node"));
                }
                ToolKind::Rust => {
                    push_child_dirs(&mut dirs, &home.join(".rustup/toolchains"));
                    dirs.push(home.join(".cargo/bin"));
                }
                ToolKind::Go => {
                    push_child_dirs(&mut dirs, &home.join("sdk"));
                    push_child_dirs(&mut dirs, &home.join(".goenv/versions"));
                    dirs.push(home.join(".g/go"));
                }
                ToolKind::Uv => {
                    dirs.push(home.join(".local/bin"));
                    dirs.push(home.join(".cargo/bin"));
                }
                ToolKind::CliTool => {
                    dirs.push(home.join(".cargo/bin"));
                    dirs.push(home.join(".local/bin"));
                }
            }
        }

        #[cfg(windows)]
        {
            if let Some(program_files) = std::env::var_os("ProgramFiles") {
                if kind == ToolKind::Go {
                    dirs.push(PathBuf::from(program_files).join("Go"));
                }
            }
            if kind == ToolKind::Go {
                dirs.push(PathBuf::from(r"C:\Go"));
            }
            if let Some(local) = dirs::data_local_dir() {
                match kind {
                    ToolKind::Python => push_child_dirs(&mut dirs, &local.join("Programs/Python")),
                    ToolKind::Node => {
                        push_child_dirs(&mut dirs, &local.join("Volta/tools/image/node"))
                    }
                    ToolKind::Go => dirs.push(local.join("Programs/Go")),
                    ToolKind::Uv => {
                        dirs.push(local.join("uv/bin"));
                        dirs.push(local.join("Programs/uv"));
                    }
                    ToolKind::Rust | ToolKind::CliTool => {}
                }
            }
            if let Some(roaming) = dirs::config_dir() {
                match kind {
                    ToolKind::Python => push_child_dirs(&mut dirs, &roaming.join("uv/python")),
                    ToolKind::Node => {
                        push_child_dirs(&mut dirs, &roaming.join("nvm"));
                        push_nested_dirs(
                            &mut dirs,
                            &roaming.join("fnm/node-versions"),
                            "installation",
                        );
                    }
                    ToolKind::Rust | ToolKind::Go | ToolKind::Uv | ToolKind::CliTool => {}
                }
            }
        }

        // 4. PATH entries
        if let Some(path_var) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path_var) {
                if !entry.as_os_str().is_empty() {
                    dirs.push(entry);
                }
            }
        }

        // Store apps start their children outside the caller's job limits.
        #[cfg(windows)]
        dirs.retain(|dir| !dir.components().any(|c| c.as_os_str() == "WindowsApps"));

        // 5. System prefixes
        match kind {
            ToolKind::Go => {
                dirs.push(PathBuf::from("/usr/local/go"));
                dirs.push(PathBuf::from("/usr/lib/go"));
                dirs.push(PathBuf::from("/usr/local"));
                dirs.push(PathBuf::from("/usr"));
            }
            ToolKind::CliTool => {
                dirs.push(PathBuf::from("/usr/local/bin"));
                dirs.push(PathBuf::from("/usr/bin"));
            }
            ToolKind::Python | ToolKind::Node | ToolKind::Rust | ToolKind::Uv => {
                dirs.push(PathBuf::from("/usr/local"));
                dirs.push(PathBuf::from("/usr"));
            }
        }

        dirs
    }
}

impl ToolResolver for HostToolResolver {
    fn resolve(&self, kind: ToolKind, requested: &str) -> Result<ResolvedTool, String> {
        let candidates = self.candidate_dirs(kind);
        match kind {
            ToolKind::Rust => resolve_rust_from_dirs(requested, &candidates),
            ToolKind::Go => {
                let selector =
                    parse_range_selector(requested, true, &["any", "stable", "oldstable"])?;
                resolve_range_from_dirs(ToolKind::Go, requested, &selector, &candidates)
            }
            ToolKind::Uv => {
                let selector = parse_range_selector(requested, false, &["latest", "any"])?;
                resolve_range_from_dirs(ToolKind::Uv, requested, &selector, &candidates)
            }
            ToolKind::CliTool => resolve_cli_tool_from_dirs(requested, &candidates),
            ToolKind::Python | ToolKind::Node => {
                let spec = VersionSpec::parse(requested)?;
                resolve_from_dirs(kind, &spec, &candidates)
            }
        }
    }
}

fn push_child_dirs(out: &mut Vec<PathBuf>, parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.push(path);
        }
    }
}

fn push_nested_dirs(out: &mut Vec<PathBuf>, parent: &Path, child: &str) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path().join(child);
        if path.is_dir() {
            out.push(path);
        }
    }
}

fn candidate_executable_names(kind: ToolKind) -> &'static [&'static str] {
    match kind {
        ToolKind::Python => &["python3", "python", "python.exe"],
        ToolKind::Node => &["node", "node.exe"],
        ToolKind::Rust => &["rustc", "rustc.exe"],
        ToolKind::Go => &["go", "go.exe"],
        ToolKind::Uv => &["uv", "uv.exe"],
        ToolKind::CliTool => &[],
    }
}

/// Parses a Go version from `go.mod`, `go.work`, or `.go-version` file contents.
///
/// Prefers a `toolchain goX.Y.Z` directive over a `go X.Y[.Z]` directive when both are present.
#[allow(dead_code)] // Called by Wave 2 Linux/Windows Go runners.
pub fn parse_go_version_file(content: &str) -> Result<String, String> {
    let mut toolchain_ver: Option<String> = None;
    let mut go_ver: Option<String> = None;
    let mut first_bare_token: Option<String> = None;

    for raw_line in content.lines() {
        let without_comment = raw_line.split("//").next().unwrap_or("").trim();
        if without_comment.is_empty() {
            continue;
        }
        let mut parts = without_comment.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if first == "toolchain" {
            if let Some(tok) = parts.next() {
                if parts.next().is_none() {
                    let normalized = strip_go_prefix(tok);
                    if !normalized.is_empty() {
                        toolchain_ver = Some(normalized.to_owned());
                    }
                }
            }
        } else if first == "go" {
            if let Some(tok) = parts.next() {
                if parts.next().is_none() {
                    let normalized = strip_go_prefix(tok);
                    if !normalized.is_empty() {
                        go_ver = Some(normalized.to_owned());
                    }
                }
            }
        } else if first_bare_token.is_none() && parts.next().is_none() {
            first_bare_token = Some(strip_go_prefix(first).to_owned());
        }
    }

    if let Some(ver) = toolchain_ver {
        return Ok(ver);
    }
    if let Some(ver) = go_ver {
        return Ok(ver);
    }
    if let Some(tok) = first_bare_token {
        if parse_range_selector(&tok, true, &["any", "stable", "oldstable"]).is_ok() {
            return Ok(tok);
        }
        return Err(format!("Invalid Go version '{tok}' in version file."));
    }
    Err("No Go version found in version file.".to_owned())
}

fn strip_go_prefix(raw: &str) -> &str {
    if raw.len() >= 2 && raw[..2].eq_ignore_ascii_case("go") {
        let rest = &raw[2..];
        if rest.starts_with(|c: char| c.is_ascii_digit()) {
            return rest;
        }
    }
    raw
}

/// Maps short `taiki-e/install-action` tool aliases to their canonical executable names.
#[allow(dead_code)] // Called by Wave 2 Linux/Windows install-action runners.
pub fn canonical_install_action_tool(name: &str) -> &str {
    match name {
        "nextest" => "cargo-nextest",
        "hack" => "cargo-hack",
        "llvm-cov" => "cargo-llvm-cov",
        "deny" => "cargo-deny",
        "audit" => "cargo-audit",
        "hakari" => "cargo-hakari",
        "machete" => "cargo-machete",
        "semver-checks" => "cargo-semver-checks",
        "binstall" => "cargo-binstall",
        "tarpaulin" => "cargo-tarpaulin",
        other => other,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RangeSelector {
    Any,
    Exact(VersionSpec),
    Caret { min: (u32, u32, u32) },
    Gte { min: (u32, u32, u32) },
}

impl RangeSelector {
    fn matches(&self, version: (u32, u32, u32)) -> bool {
        match self {
            RangeSelector::Any => true,
            RangeSelector::Exact(spec) => spec.matches(version),
            RangeSelector::Caret { min } => version.0 == min.0 && version >= *min,
            RangeSelector::Gte { min } => version >= *min,
        }
    }
}

fn parse_range_selector(
    raw: &str,
    allow_go_prefix: bool,
    any_keywords: &[&str],
) -> Result<RangeSelector, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(RangeSelector::Any);
    }
    let lower = trimmed.to_ascii_lowercase();
    if any_keywords.contains(&lower.as_str()) {
        return Ok(RangeSelector::Any);
    }

    fn strip_selector_prefix(s: &str, allow_go_prefix: bool) -> &str {
        let s = s.trim();
        let s = if allow_go_prefix {
            strip_go_prefix(s)
        } else {
            s
        };
        s.strip_prefix('v')
            .or_else(|| s.strip_prefix('V'))
            .unwrap_or(s)
    }

    if let Some(rest) = trimmed.strip_prefix('^') {
        let spec = VersionSpec::parse(strip_selector_prefix(rest, allow_go_prefix))?;
        return Ok(RangeSelector::Caret {
            min: (spec.major, spec.minor.unwrap_or(0), spec.patch.unwrap_or(0)),
        });
    }

    if let Some(rest) = trimmed.strip_prefix(">=") {
        let spec = VersionSpec::parse(strip_selector_prefix(rest, allow_go_prefix))?;
        return Ok(RangeSelector::Gte {
            min: (spec.major, spec.minor.unwrap_or(0), spec.patch.unwrap_or(0)),
        });
    }

    let core = strip_selector_prefix(trimmed, allow_go_prefix);
    let parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!(
            "Invalid version specification '{raw}' (expected major, major.minor, or major.minor.patch)."
        ));
    }

    let is_wild = |s: &str| s.eq_ignore_ascii_case("x") || s == "*";
    let parse_num = |s: &str| -> Result<u32, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid numeric segment '{s}' in version '{raw}'."));
        }
        s.parse::<u32>()
            .map_err(|e| format!("Invalid numeric segment '{s}' in version '{raw}': {e}"))
    };

    if is_wild(parts[0]) {
        return Ok(RangeSelector::Any);
    }
    let major = parse_num(parts[0])?;
    let minor = match parts.get(1) {
        None => None,
        Some(s) if is_wild(s) => None,
        Some(s) => Some(parse_num(s)?),
    };
    let patch = match (minor, parts.get(2)) {
        (None, _) => None,
        (_, None) => None,
        (_, Some(s)) if is_wild(s) => None,
        (_, Some(s)) => Some(parse_num(s)?),
    };

    Ok(RangeSelector::Exact(VersionSpec {
        raw: trimmed.to_owned(),
        major,
        minor,
        patch,
    }))
}

fn resolve_range_from_dirs(
    kind: ToolKind,
    requested: &str,
    selector: &RangeSelector,
    dirs: &[PathBuf],
) -> Result<ResolvedTool, String> {
    let trimmed = requested.trim();
    let mut seen_exes = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut best: Option<((u32, u32, u32), ResolvedTool)> = None;

    for dir in dirs {
        for exe_name in candidate_executable_names(kind) {
            let direct = dir.join(exe_name);
            let in_bin = dir.join("bin").join(exe_name);
            for path in [in_bin, direct] {
                if !path.is_file() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                if !seen_exes.insert(canonical.clone()) {
                    continue;
                }
                let Some(version) = probe_tool_version(kind, &canonical) else {
                    continue;
                };
                let ver_str = format!("{}.{}.{}", version.0, version.1, version.2);
                available.insert(ver_str.clone());

                if !selector.matches(version) {
                    continue;
                }

                let (root_dir, executable_rel) = split_root_and_exe(&canonical);
                let package_manager_rel = find_package_manager_rel(kind, &root_dir);
                let is_system_usr = root_dir == Path::new("/usr");
                let candidate = ResolvedTool {
                    kind,
                    requested: trimmed.to_owned(),
                    resolved_version: ver_str,
                    root_dir,
                    executable_rel,
                    package_manager_rel,
                    is_system_usr,
                };

                if best
                    .as_ref()
                    .is_none_or(|(best_ver, _)| version > *best_ver)
                {
                    best = Some((version, candidate));
                }
            }
        }
    }

    if let Some((_, tool)) = best {
        return Ok(tool);
    }

    if available.is_empty() {
        Err(format!(
            "{} '{}' was not found (no usable {} installations detected).",
            kind.display_name(),
            trimmed,
            kind.display_name()
        ))
    } else {
        let list: Vec<String> = available.into_iter().collect();
        Err(format!(
            "{} '{}' was not found (available versions: {}).",
            kind.display_name(),
            trimmed,
            list.join(", ")
        ))
    }
}

fn resolve_cli_tool_from_dirs(requested: &str, dirs: &[PathBuf]) -> Result<ResolvedTool, String> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return Err("CLI tool specification must not be empty.".to_owned());
    }

    let (raw_name, raw_version) = match trimmed.split_once('@') {
        Some((name, ver)) => (name.trim(), Some(ver.trim())),
        None => (trimmed, None),
    };
    if raw_name.is_empty() {
        return Err(format!("Invalid CLI tool specification '{trimmed}'."));
    }

    let canonical_name = canonical_install_action_tool(raw_name);
    let selector = match raw_version {
        None | Some("") => None,
        Some(v) if v.eq_ignore_ascii_case("latest") => None,
        Some(v) => Some(parse_range_selector(v, false, &["latest", "any"])?),
    };

    let exe_names = [canonical_name.to_owned(), format!("{canonical_name}.exe")];
    let mut seen_exes = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut best: Option<((u32, u32, u32), ResolvedTool)> = None;

    for dir in dirs {
        for exe_name in &exe_names {
            let direct = dir.join(exe_name);
            let in_bin = dir.join("bin").join(exe_name);
            for path in [in_bin, direct] {
                if !path.is_file() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                if is_rustup_proxy(&canonical) {
                    continue;
                }
                if !seen_exes.insert(canonical.clone()) {
                    continue;
                }

                let (root_dir, executable_rel) = split_root_and_exe(&canonical);
                let is_system_usr = root_dir == Path::new("/usr");

                let Some(ref sel) = selector else {
                    let resolved_version = probe_cli_tool_version(&canonical)
                        .map(|v| format!("{}.{}.{}", v.0, v.1, v.2))
                        .unwrap_or_else(|| "installed".to_owned());
                    return Ok(ResolvedTool {
                        kind: ToolKind::CliTool,
                        requested: trimmed.to_owned(),
                        resolved_version,
                        root_dir,
                        executable_rel,
                        package_manager_rel: None,
                        is_system_usr,
                    });
                };

                let Some(version) = probe_cli_tool_version(&canonical) else {
                    continue;
                };
                let ver_str = format!("{}.{}.{}", version.0, version.1, version.2);
                available.insert(ver_str.clone());

                if !sel.matches(version) {
                    continue;
                }

                let candidate = ResolvedTool {
                    kind: ToolKind::CliTool,
                    requested: trimmed.to_owned(),
                    resolved_version: ver_str,
                    root_dir,
                    executable_rel,
                    package_manager_rel: None,
                    is_system_usr,
                };
                if best
                    .as_ref()
                    .is_none_or(|(best_ver, _)| version > *best_ver)
                {
                    best = Some((version, candidate));
                }
            }
        }
    }

    if let Some((_, tool)) = best {
        return Ok(tool);
    }

    if available.is_empty() {
        Err(format!(
            "CLI tool '{trimmed}' (executable '{canonical_name}') was not found."
        ))
    } else {
        let list: Vec<String> = available.into_iter().collect();
        Err(format!(
            "CLI tool '{trimmed}' (executable '{canonical_name}') did not match requested version (available versions: {}).",
            list.join(", ")
        ))
    }
}

fn is_rustup_proxy(canonical: &Path) -> bool {
    matches!(
        canonical.file_name().and_then(|n| n.to_str()),
        Some("rustup" | "rustup.exe")
    ) || canonical.with_file_name("rustup.exe").is_file() // Windows proxies are copies, not links.
}

fn resolve_rust_from_dirs(requested: &str, dirs: &[PathBuf]) -> Result<ResolvedTool, String> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return Err("Rust toolchain specification must not be empty.".to_owned());
    }
    let semver = VersionSpec::parse(trimmed).ok();
    let lower_req = trimmed.to_ascii_lowercase();
    let is_channel = matches!(
        lower_req.as_str(),
        "stable" | "nightly" | "beta" | "default"
    );

    let mut seen_exes = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut exact_dir_match: Option<((u32, u32, u32), ResolvedTool)> = None;
    let mut best_match: Option<((u32, u32, u32), ResolvedTool)> = None;

    for dir in dirs {
        for exe_name in candidate_executable_names(ToolKind::Rust) {
            let direct = dir.join(exe_name);
            let in_bin = dir.join("bin").join(exe_name);
            for path in [in_bin, direct] {
                if !path.is_file() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                if is_rustup_proxy(&canonical) {
                    continue;
                }
                if !seen_exes.insert(canonical.clone()) {
                    continue;
                }
                let Some(version) = probe_tool_version(ToolKind::Rust, &canonical) else {
                    continue;
                };
                let ver_str = format!("{}.{}.{}", version.0, version.1, version.2);
                let (root_dir, executable_rel) = split_root_and_exe(&canonical);
                let dir_name = root_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !dir_name.is_empty() {
                    available.insert(format!("{ver_str} ({dir_name})"));
                } else {
                    available.insert(ver_str.clone());
                }

                // GitHub's Windows runners use the MSVC toolchain.
                if cfg!(windows) && dir_name.ends_with("-gnu") && !lower_req.contains("gnu") {
                    continue;
                }
                let package_manager_rel = find_package_manager_rel(ToolKind::Rust, &root_dir);
                let is_system_usr = root_dir == Path::new("/usr");
                let candidate = ResolvedTool {
                    kind: ToolKind::Rust,
                    requested: trimmed.to_owned(),
                    resolved_version: ver_str,
                    root_dir,
                    executable_rel,
                    package_manager_rel,
                    is_system_usr,
                };

                let matches_dir_prefix =
                    dir_name == lower_req || dir_name.starts_with(&format!("{lower_req}-"));
                if matches_dir_prefix {
                    if exact_dir_match
                        .as_ref()
                        .is_none_or(|(best_ver, _)| version > *best_ver)
                    {
                        exact_dir_match = Some((version, candidate));
                    }
                    continue;
                }

                if let Some(ref spec) = semver {
                    if spec.matches(version)
                        && best_match
                            .as_ref()
                            .is_none_or(|(best_ver, _)| version > *best_ver)
                    {
                        best_match = Some((version, candidate));
                    }
                } else if is_channel
                    && (lower_req == "default"
                        || (lower_req == "stable"
                            && !dir_name.starts_with("nightly")
                            && !dir_name.starts_with("beta")))
                    && best_match
                        .as_ref()
                        .is_none_or(|(best_ver, _)| version > *best_ver)
                {
                    best_match = Some((version, candidate));
                }
            }
        }
    }

    if let Some((_, tool)) = exact_dir_match.or(best_match) {
        return Ok(tool);
    }

    if available.is_empty() {
        Err(format!(
            "Rust '{trimmed}' was not found (no usable standalone rustc installations detected)."
        ))
    } else {
        let list: Vec<String> = available.into_iter().collect();
        Err(format!(
            "Rust '{trimmed}' was not found (available toolchains: {}).",
            list.join(", ")
        ))
    }
}

fn resolve_from_dirs(
    kind: ToolKind,
    spec: &VersionSpec,
    dirs: &[PathBuf],
) -> Result<ResolvedTool, String> {
    let mut seen_exes = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut best: Option<((u32, u32, u32), ResolvedTool)> = None;

    for dir in dirs {
        for exe_name in candidate_executable_names(kind) {
            let direct = dir.join(exe_name);
            let in_bin = dir.join("bin").join(exe_name);
            for path in [in_bin, direct] {
                if !path.is_file() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                if !seen_exes.insert(canonical.clone()) {
                    continue;
                }
                let Some(version) = probe_tool_version(kind, &canonical) else {
                    continue;
                };
                let ver_str = format!("{}.{}.{}", version.0, version.1, version.2);
                available.insert(ver_str.clone());

                if !spec.matches(version) {
                    continue;
                }

                let (root_dir, executable_rel) = split_root_and_exe(&canonical);
                let package_manager_rel = find_package_manager_rel(kind, &root_dir);
                let is_system_usr = root_dir == Path::new("/usr");
                let candidate = ResolvedTool {
                    kind,
                    requested: spec.raw.clone(),
                    resolved_version: ver_str,
                    root_dir,
                    executable_rel,
                    package_manager_rel,
                    is_system_usr,
                };

                if best
                    .as_ref()
                    .is_none_or(|(best_ver, _)| version > *best_ver)
                {
                    best = Some((version, candidate));
                }
            }
        }
    }

    if let Some((_, tool)) = best {
        return Ok(tool);
    }

    if available.is_empty() {
        Err(format!(
            "{} '{}' was not found (no usable {} installations detected).",
            kind.display_name(),
            spec.raw,
            kind.display_name()
        ))
    } else {
        let list: Vec<String> = available.into_iter().collect();
        Err(format!(
            "{} '{}' was not found (available versions: {}).",
            kind.display_name(),
            spec.raw,
            list.join(", ")
        ))
    }
}

fn split_root_and_exe(canonical_exe: &Path) -> (PathBuf, PathBuf) {
    if let Some(parent) = canonical_exe.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some("bin") {
            if let Some(root) = parent.parent() {
                if let Ok(rel) = canonical_exe.strip_prefix(root) {
                    return (root.to_path_buf(), rel.to_path_buf());
                }
            }
        }
        if let Ok(rel) = canonical_exe.strip_prefix(parent) {
            return (parent.to_path_buf(), rel.to_path_buf());
        }
    }
    (
        canonical_exe.to_path_buf(),
        PathBuf::from(canonical_exe.file_name().unwrap_or_default()),
    )
}

fn find_package_manager_rel(kind: ToolKind, root_dir: &Path) -> Option<PathBuf> {
    let candidates: &[&str] = match kind {
        ToolKind::Python => &["bin/pip3", "bin/pip", "Scripts/pip3.exe", "Scripts/pip.exe"],
        ToolKind::Node => &[
            "lib/node_modules/npm/bin/npm-cli.js",
            "bin/npm",
            "node_modules/npm/bin/npm-cli.js",
        ],
        ToolKind::Rust => &["bin/cargo", "bin/cargo.exe", "cargo", "cargo.exe"],
        ToolKind::Go | ToolKind::Uv | ToolKind::CliTool => &[],
    };
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|rel| root_dir.join(rel).is_file())
}

fn probe_tool_version(kind: ToolKind, exe: &Path) -> Option<(u32, u32, u32)> {
    let arg = match kind {
        ToolKind::Go => "version",
        _ => "--version",
    };
    let output = Command::new(exe)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = if stdout.trim().is_empty() {
        stderr.as_ref()
    } else {
        stdout.as_ref()
    };
    parse_version_output(kind, text)
}

fn probe_cli_tool_version(exe: &Path) -> Option<(u32, u32, u32)> {
    probe_tool_version(ToolKind::CliTool, exe)
}

fn parse_version_output(kind: ToolKind, text: &str) -> Option<(u32, u32, u32)> {
    let trimmed = text.trim();
    if kind == ToolKind::CliTool {
        return extract_first_semver(trimmed);
    }
    let version_token = match kind {
        ToolKind::Python => trimmed.strip_prefix("Python")?.trim(),
        ToolKind::Node => trimmed.strip_prefix('v').unwrap_or(trimmed).trim(),
        ToolKind::Rust => trimmed.strip_prefix("rustc")?.trim(),
        ToolKind::Go => {
            let after_prefix = trimmed.strip_prefix("go version")?.trim();
            let after_go = after_prefix
                .strip_prefix("go")
                .or_else(|| after_prefix.strip_prefix("GO"))?;
            after_go.trim()
        }
        ToolKind::Uv => trimmed.strip_prefix("uv")?.trim(),
        ToolKind::CliTool => unreachable!(),
    };
    let core = version_token.split_whitespace().next()?;
    parse_semver_prefix(core)
}

fn extract_first_semver(text: &str) -> Option<(u32, u32, u32)> {
    for token in text.split_whitespace() {
        let cleaned = token
            .trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"'))
            .strip_prefix('v')
            .or_else(|| {
                token
                    .trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"'))
                    .strip_prefix('V')
            })
            .unwrap_or_else(|| {
                token.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"'))
            });
        if let Some(ver) = parse_semver_prefix(cleaned) {
            return Some(ver);
        }
    }
    None
}

fn parse_semver_prefix(core: &str) -> Option<(u32, u32, u32)> {
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor_raw = parts.next()?;
    let minor_digits: String = minor_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if minor_digits.is_empty() {
        return None;
    }
    let minor = minor_digits.parse::<u32>().ok()?;
    let patch_raw = if minor_digits.len() < minor_raw.len() {
        "0"
    } else {
        parts.next().unwrap_or("0")
    };
    let patch_digits: String = patch_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = if patch_digits.is_empty() {
        0
    } else {
        patch_digits.parse::<u32>().ok()?
    };
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn version_spec_parses_and_matches_semver() {
        let v312 = VersionSpec::parse("3.12").unwrap();
        assert!(v312.matches((3, 12, 0)));
        assert!(v312.matches((3, 12, 15)));
        assert!(!v312.matches((3, 11, 9)));
        assert!(!v312.matches((3, 13, 0)));

        let v31215 = VersionSpec::parse("3.12.15").unwrap();
        assert!(v31215.matches((3, 12, 15)));
        assert!(!v31215.matches((3, 12, 14)));

        let v24 = VersionSpec::parse("24").unwrap();
        assert!(v24.matches((24, 22, 0)));
        assert!(!v24.matches((22, 17, 1)));

        let vv24 = VersionSpec::parse("v24").unwrap();
        assert_eq!(vv24.major, 24);
        assert!(vv24.matches((24, 0, 0)));

        let v2422 = VersionSpec::parse("24.22").unwrap();
        assert!(v2422.matches((24, 22, 0)));
        assert!(!v2422.matches((24, 21, 9)));

        assert!(VersionSpec::parse("").is_err());
        assert!(VersionSpec::parse("3.12.x").is_err());
        assert!(VersionSpec::parse("1.2.3.4").is_err());
        assert!(VersionSpec::parse("latest").is_err());
    }

    #[test]
    fn parses_real_tool_version_outputs() {
        assert_eq!(
            parse_version_output(ToolKind::Python, "Python 3.12.15\n"),
            Some((3, 12, 15))
        );
        assert_eq!(
            parse_version_output(ToolKind::Node, "v24.22.0\n"),
            Some((24, 22, 0))
        );
        assert_eq!(
            parse_version_output(ToolKind::Node, "22.17.1\n"),
            Some((22, 17, 1))
        );
        assert_eq!(parse_version_output(ToolKind::Python, "nope"), None);
    }

    #[test]
    #[cfg(unix)] // The fake tools are shell scripts.
    fn picks_highest_matching_version_and_reports_available_on_miss() {
        let dir = tempdir().unwrap();
        let make_fake_tool = |root: &Path, name: &str, output: &str| {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let exe = bin.join(name);
            let script = format!("#!/bin/sh\necho '{output}'\n");
            fs::write(&exe, script).unwrap();
            let status = Command::new("chmod")
                .args(["755", exe.to_string_lossy().as_ref()])
                .status()
                .unwrap();
            assert!(status.success());
        };

        let n22 = dir.path().join("node-22");
        let n24_old = dir.path().join("node-24-0");
        let n24_new = dir.path().join("node-24-22");
        make_fake_tool(&n22, "node", "v22.17.1");
        make_fake_tool(&n24_old, "node", "v24.0.1");
        make_fake_tool(&n24_new, "node", "v24.22.0");

        let spec24 = VersionSpec::parse("24").unwrap();
        let resolved = resolve_from_dirs(
            ToolKind::Node,
            &spec24,
            &[n22.clone(), n24_old.clone(), n24_new.clone()],
        )
        .unwrap();
        assert_eq!(resolved.resolved_version, "24.22.0");
        assert_eq!(resolved.executable_rel, PathBuf::from("bin/node"));
        assert!(!resolved.is_system_usr);

        let spec99 = VersionSpec::parse("99").unwrap();
        let err = resolve_from_dirs(ToolKind::Node, &spec99, &[n22, n24_old, n24_new]).unwrap_err();
        assert!(err.contains("22.17.1"));
        assert!(err.contains("24.22.0"));

        // Verify programmatic override helper routes PRIISM_PYTHON_DIRS / PRIISM_NODE_DIRS style dirs.
        let p312 = dir.path().join("py-312");
        make_fake_tool(&p312, "python3", "Python 3.12.15");
        let resolver = HostToolResolver::with_overrides(vec![p312], vec![]);
        let py = resolver.resolve(ToolKind::Python, "3.12").unwrap();
        assert_eq!(py.resolved_version, "3.12.15");
        assert_eq!(py.executable_rel, PathBuf::from("bin/python3"));
    }

    #[test]
    #[cfg(unix)] // The fake tools are shell scripts.
    fn resolves_rust_toolchain_by_channel_and_semver_and_skips_rustup_proxy() {
        let dir = tempdir().unwrap();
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

        let stable = dir.path().join("stable-x86_64-unknown-linux-gnu");
        let v190 = dir.path().join("1.90.0-x86_64-unknown-linux-gnu");
        let nightly = dir.path().join("nightly-x86_64-unknown-linux-gnu");
        make_fake_rust(&stable, "rustc 1.91.0 (aaaa 2025-10-01)");
        make_fake_rust(&v190, "rustc 1.90.0 (1159e78c4 2025-09-14)");
        make_fake_rust(&nightly, "rustc 1.93.0-nightly (bbbb 2025-11-01)");

        // Verify a direct rustup binary is skipped (unix symlink proxy test lives in isolation/).
        let proxy_dir = dir.path().join("proxy");
        fs::create_dir_all(&proxy_dir).unwrap();
        let rustup = proxy_dir.join("rustup");
        fs::write(&rustup, "#!/bin/sh\necho 'rustup 1.28.0'\n").unwrap();
        let _ = Command::new("chmod")
            .args(["755", rustup.to_string_lossy().as_ref()])
            .status()
            .unwrap();

        assert_eq!(
            parse_version_output(ToolKind::Rust, "rustc 1.90.0 (1159e78c4 2025-09-14)\n"),
            Some((1, 90, 0))
        );
        assert_eq!(
            parse_version_output(ToolKind::Rust, "rustc 1.93.0-nightly (bbbb 2025-11-01)\n"),
            Some((1, 93, 0))
        );

        let dirs = vec![proxy_dir, stable.clone(), v190.clone(), nightly.clone()];
        let res_stable = resolve_rust_from_dirs("stable", &dirs).unwrap();
        assert_eq!(res_stable.resolved_version, "1.91.0");
        assert_eq!(res_stable.root_dir, fs::canonicalize(&stable).unwrap());
        assert_eq!(
            res_stable.package_manager_rel,
            Some(PathBuf::from("bin/cargo"))
        );

        let res_190 = resolve_rust_from_dirs("1.90", &dirs).unwrap();
        assert_eq!(res_190.resolved_version, "1.90.0");
        assert_eq!(res_190.root_dir, fs::canonicalize(&v190).unwrap());

        let res_nightly = resolve_rust_from_dirs("nightly", &dirs).unwrap();
        assert_eq!(res_nightly.resolved_version, "1.93.0");
        assert_eq!(res_nightly.root_dir, fs::canonicalize(&nightly).unwrap());

        let resolver = HostToolResolver::new().with_rust_dirs(vec![v190]);
        let via_resolver = resolver.resolve(ToolKind::Rust, "1.90.0").unwrap();
        assert_eq!(via_resolver.resolved_version, "1.90.0");
    }

    #[test]
    fn parses_go_version_files() {
        assert_eq!(
            parse_go_version_file("module example.com/app\n\ngo 1.22\n").unwrap(),
            "1.22"
        );
        assert_eq!(
            parse_go_version_file("module example.com/app\n\ngo 1.22.1\n\ntoolchain go1.22.5\n")
                .unwrap(),
            "1.22.5"
        );
        assert_eq!(
            parse_go_version_file(
                "// workspace\ngo 1.23.0 // inline comment\n\nuse (\n    ./a\n)\n"
            )
            .unwrap(),
            "1.23.0"
        );
        assert_eq!(parse_go_version_file("1.22.7\n").unwrap(), "1.22.7");
        assert_eq!(parse_go_version_file("go1.22.7\n").unwrap(), "1.22.7");
        assert!(parse_go_version_file("").is_err());
        assert!(parse_go_version_file("// only comments\n").is_err());
        assert!(parse_go_version_file("not-a-version\n").is_err());
    }

    #[test]
    fn parses_go_and_uv_and_cli_version_outputs() {
        assert_eq!(
            parse_version_output(ToolKind::Go, "go version go1.22.5 linux/amd64\n"),
            Some((1, 22, 5))
        );
        assert_eq!(
            parse_version_output(ToolKind::Go, "go version go1.23 windows/amd64\n"),
            Some((1, 23, 0))
        );
        assert_eq!(
            parse_version_output(ToolKind::Go, "go version go1.24rc1 darwin/arm64\n"),
            Some((1, 24, 0))
        );
        assert_eq!(parse_version_output(ToolKind::Go, "1.22.5\n"), None);

        assert_eq!(
            parse_version_output(ToolKind::Uv, "uv 0.5.14 (abcdef123 2025-01-01)\n"),
            Some((0, 5, 14))
        );
        assert_eq!(
            parse_version_output(ToolKind::Uv, "uv 0.4.30\n"),
            Some((0, 4, 30))
        );
        assert_eq!(parse_version_output(ToolKind::Uv, "nope"), None);

        assert_eq!(
            parse_version_output(ToolKind::CliTool, "cargo-nextest 0.9.85 (abc 2024-12-01)"),
            Some((0, 9, 85))
        );
        assert_eq!(
            parse_version_output(ToolKind::CliTool, "libprotoc 28.3"),
            Some((28, 3, 0))
        );
        assert_eq!(
            parse_version_output(ToolKind::CliTool, "tool v2.1.0-beta.1"),
            Some((2, 1, 0))
        );
        assert_eq!(parse_version_output(ToolKind::CliTool, "no version here"), None);
    }

    #[test]
    fn canonical_install_action_aliases() {
        assert_eq!(canonical_install_action_tool("nextest"), "cargo-nextest");
        assert_eq!(canonical_install_action_tool("hack"), "cargo-hack");
        assert_eq!(canonical_install_action_tool("llvm-cov"), "cargo-llvm-cov");
        assert_eq!(canonical_install_action_tool("deny"), "cargo-deny");
        assert_eq!(canonical_install_action_tool("audit"), "cargo-audit");
        assert_eq!(canonical_install_action_tool("hakari"), "cargo-hakari");
        assert_eq!(canonical_install_action_tool("machete"), "cargo-machete");
        assert_eq!(
            canonical_install_action_tool("semver-checks"),
            "cargo-semver-checks"
        );
        assert_eq!(canonical_install_action_tool("binstall"), "cargo-binstall");
        assert_eq!(
            canonical_install_action_tool("tarpaulin"),
            "cargo-tarpaulin"
        );
        assert_eq!(canonical_install_action_tool("just"), "just");
        assert_eq!(canonical_install_action_tool("cargo-nextest"), "cargo-nextest");
    }

    #[test]
    #[cfg(unix)]
    fn resolves_go_versions_using_go_version_subcommand() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let make_fake_go = |root: &Path, output: &str| {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let exe = bin.join("go");
            // Explicitly require `go version` (reject `--version`).
            let script = format!(
                "#!/bin/sh\nif [ \"$1\" != \"version\" ]; then exit 2; fi\necho '{output}'\n"
            );
            fs::write(&exe, script).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        };

        let g121 = dir.path().join("go-1.21.13");
        let g122_old = dir.path().join("go-1.22.1");
        let g122_new = dir.path().join("go-1.22.5");
        let g123 = dir.path().join("go-1.23.2");
        make_fake_go(&g121, "go version go1.21.13 linux/amd64");
        make_fake_go(&g122_old, "go version go1.22.1 linux/amd64");
        make_fake_go(&g122_new, "go version go1.22.5 linux/amd64");
        make_fake_go(&g123, "go version go1.23.2 linux/amd64");

        let dirs = vec![g121, g122_old, g122_new, g123];
        let resolve_go = |req: &str| {
            let sel = parse_range_selector(req, true, &["any", "stable", "oldstable"]).unwrap();
            resolve_range_from_dirs(ToolKind::Go, req, &sel, &dirs)
        };

        assert_eq!(resolve_go("").unwrap().resolved_version, "1.23.2");
        assert_eq!(resolve_go("stable").unwrap().resolved_version, "1.23.2");
        assert_eq!(resolve_go("1.22").unwrap().resolved_version, "1.22.5");
        assert_eq!(resolve_go("1.22.x").unwrap().resolved_version, "1.22.5");
        assert_eq!(resolve_go("go1.22").unwrap().resolved_version, "1.22.5");
        assert_eq!(resolve_go("^1.22").unwrap().resolved_version, "1.23.2");
        assert_eq!(resolve_go(">=1.22.0").unwrap().resolved_version, "1.23.2");
        assert_eq!(resolve_go("1.22.1").unwrap().resolved_version, "1.22.1");

        let err = resolve_go("1.24").unwrap_err();
        assert!(err.contains("1.22.5"));
        assert!(err.contains("1.23.2"));

        // Verify programmatic override helper routes extra_go_dirs into HostToolResolver.
        let resolver = HostToolResolver::new().with_go_dirs(dirs);
        assert_eq!(
            resolver
                .resolve(ToolKind::Go, "1.22.1")
                .unwrap()
                .resolved_version,
            "1.22.1"
        );
    }

    #[test]
    #[cfg(unix)]
    fn resolves_uv_versions_and_selectors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let make_fake_uv = |root: &Path, output: &str| {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let exe = bin.join("uv");
            fs::write(&exe, format!("#!/bin/sh\necho '{output}'\n")).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        };

        let u04 = dir.path().join("uv-0.4.30");
        let u05_old = dir.path().join("uv-0.5.1");
        let u05_new = dir.path().join("uv-0.5.14");
        make_fake_uv(&u04, "uv 0.4.30");
        make_fake_uv(&u05_old, "uv 0.5.1 (111 2024-11-01)");
        make_fake_uv(&u05_new, "uv 0.5.14 (222 2025-01-01)");

        let dirs = vec![u04, u05_old, u05_new];
        let resolve_uv = |req: &str| {
            let sel = parse_range_selector(req, false, &["latest", "any"]).unwrap();
            resolve_range_from_dirs(ToolKind::Uv, req, &sel, &dirs)
        };

        assert_eq!(resolve_uv("").unwrap().resolved_version, "0.5.14");
        assert_eq!(resolve_uv("latest").unwrap().resolved_version, "0.5.14");
        assert_eq!(resolve_uv("0.5").unwrap().resolved_version, "0.5.14");
        assert_eq!(resolve_uv("0.5.x").unwrap().resolved_version, "0.5.14");
        assert_eq!(resolve_uv("^0.5").unwrap().resolved_version, "0.5.14");
        assert_eq!(resolve_uv(">=0.5.0").unwrap().resolved_version, "0.5.14");
        assert_eq!(resolve_uv("0.4.30").unwrap().resolved_version, "0.4.30");

        let err = resolve_uv("0.9").unwrap_err();
        assert!(err.contains("0.5.14"));
        assert!(err.contains("0.4.30"));

        // Verify programmatic override helper routes extra_uv_dirs into HostToolResolver.
        let resolver = HostToolResolver::new().with_uv_dirs(dirs);
        assert_eq!(
            resolver
                .resolve(ToolKind::Uv, "0.4.30")
                .unwrap()
                .resolved_version,
            "0.4.30"
        );
    }

    #[test]
    #[cfg(unix)]
    fn resolves_cli_tools_with_aliases_optional_version_and_skips_rustup_proxy() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempdir().unwrap();
        let proxy_dir = dir.path().join("proxy");
        let tools_dir = dir.path().join("tools");
        let bin_dir = tools_dir.join("bin");
        fs::create_dir_all(&proxy_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        // A symlink to rustup must be skipped.
        let rustup = proxy_dir.join("rustup");
        fs::write(&rustup, "#!/bin/sh\necho 'rustup 1.28.0'\n").unwrap();
        fs::set_permissions(&rustup, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&rustup, proxy_dir.join("cargo-nextest")).unwrap();

        // Real cargo-nextest binary.
        let nextest = bin_dir.join("cargo-nextest");
        fs::write(
            &nextest,
            "#!/bin/sh\necho 'cargo-nextest 0.9.85 (abc 2024-12-01)'\n",
        )
        .unwrap();
        fs::set_permissions(&nextest, fs::Permissions::from_mode(0o755)).unwrap();

        // Tool that fails --version still resolves when no version is requested.
        let silent = bin_dir.join("silent-tool");
        fs::write(&silent, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&silent, fs::Permissions::from_mode(0o755)).unwrap();

        let resolver = HostToolResolver::new().with_tool_dirs(vec![proxy_dir, tools_dir.clone()]);

        let via_alias = resolver.resolve(ToolKind::CliTool, "nextest").unwrap();
        assert_eq!(via_alias.resolved_version, "0.9.85");
        assert_eq!(via_alias.root_dir, fs::canonicalize(&tools_dir).unwrap());
        assert_eq!(via_alias.executable_rel, PathBuf::from("bin/cargo-nextest"));

        let with_ver = resolver
            .resolve(ToolKind::CliTool, "nextest@0.9")
            .unwrap();
        assert_eq!(with_ver.resolved_version, "0.9.85");

        let with_latest = resolver
            .resolve(ToolKind::CliTool, "cargo-nextest@latest")
            .unwrap();
        assert_eq!(with_latest.resolved_version, "0.9.85");

        let mismatch = resolver
            .resolve(ToolKind::CliTool, "nextest@1.0")
            .unwrap_err();
        assert!(mismatch.contains("0.9.85"));

        let silent_res = resolver.resolve(ToolKind::CliTool, "silent-tool").unwrap();
        assert_eq!(silent_res.resolved_version, "installed");
        assert!(resolver
            .resolve(ToolKind::CliTool, "silent-tool@1.0")
            .is_err());
    }

    struct FakePreflightResolver {
        missing: HashSet<ToolKind>,
    }

    impl ToolResolver for FakePreflightResolver {
        fn resolve(&self, kind: ToolKind, requested: &str) -> Result<ResolvedTool, String> {
            if self.missing.contains(&kind) {
                return Err(format!("missing {} {requested}", kind.display_name()));
            }
            let ver = match kind {
                ToolKind::Python => "3.12.7",
                ToolKind::Node => "22.11.0",
                ToolKind::Rust => "1.90.0",
                ToolKind::Go => "1.22.5",
                ToolKind::Uv => "0.5.14",
                ToolKind::CliTool => "0.9.85",
            };
            Ok(ResolvedTool {
                kind,
                requested: requested.to_owned(),
                resolved_version: ver.to_owned(),
                root_dir: PathBuf::from("/opt/fake"),
                executable_rel: PathBuf::from("bin/tool"),
                package_manager_rel: None,
                is_system_usr: false,
            })
        }
    }

    struct FakeHostEnv {
        os: HostOs,
        missing_shells: BTreeSet<String>,
        jail_err: Option<String>,
    }

    impl HostEnvironmentCheck for FakeHostEnv {
        fn host_os(&self) -> HostOs {
            self.os
        }

        fn check_shell(&self, shell: &str, _jailed: bool) -> Result<(), String> {
            if self.missing_shells.contains(shell) {
                Err(format!("shell '{shell}' unavailable"))
            } else {
                Ok(())
            }
        }

        fn check_jail(&self) -> Option<String> {
            self.jail_err.clone()
        }
    }

    #[test]
    fn preflight_checks_all_six_tools_go_mod_shells_and_jail() {
        use crate::workflow::parser::parse_workflow_yaml;

        let dir = tempdir().unwrap();
        let wf_dir = dir.path().join(".github/workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(dir.path().join("go.mod"), "module example.com/app\n\ngo 1.22.5\n").unwrap();
        let yaml = r#"
name: AllTools
on: push
jobs:
  linux_all:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - uses: actions/setup-node@v4
        with:
          node-version: "22"
      - uses: dtolnay/rust-toolchain@stable
        with:
          toolchain: stable
      - uses: actions/setup-go@v5
        with:
          go-version-file: go.mod
      - uses: astral-sh/setup-uv@v4
        with:
          version: "0.5"
          python-version: "3.12"
      - uses: taiki-e/install-action@v2
        with:
          tool: nextest@0.9
      - shell: bash
        run: echo ok
  win_only:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: pwsh
        run: echo hi
  blocked_by_win:
    runs-on: ubuntu-latest
    needs: [win_only]
    steps:
      - run: echo skipped
"#;
        let wf_path = wf_dir.join("ci.yml");
        fs::write(&wf_path, yaml).unwrap();
        let req = SnapshotRequest::File {
            path: wf_path.to_string_lossy().into_owned(),
        };
        let plan = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );

        // host_runnable_jobs drops win_only and blocked_by_win on Linux.
        assert_eq!(host_runnable_jobs(&plan, HostOs::Linux), vec!["linux_all"]);

        let ok_resolver = FakePreflightResolver {
            missing: HashSet::new(),
        };
        let ok_host = FakeHostEnv {
            os: HostOs::Linux,
            missing_shells: BTreeSet::new(),
            jail_err: None,
        };

        let report = preflight_workflow(&plan, Some(&req), None, true, &ok_resolver, &ok_host);
        assert!(report.ready, "expected ready report: {report:?}");
        assert_eq!(report.workflow_path, ".github/workflows/ci.yml");
        assert_eq!(report.host_runnable_jobs, vec!["linux_all"]);
        assert!(report.jail_unavailable_reason.is_none());
        // Go version came from go.mod without executing code.
        let go_item = report
            .tools
            .iter()
            .find(|t| t.kind == ToolKind::Go)
            .unwrap();
        assert_eq!(go_item.requested, "1.22.5");
        assert_eq!(go_item.resolved_version.as_deref(), Some("1.22.5"));
        // Deduplicated Python (setup-uv python-version suppressed because setup-python exists).
        let py_count = report
            .tools
            .iter()
            .filter(|t| t.kind == ToolKind::Python)
            .count();
        assert_eq!(py_count, 1);
        assert_eq!(report.tools.len(), 6);
        assert_eq!(report.shells.len(), 1);
        assert!(report.shells[0].available);

        // Missing every tool kind flags all 6 errors and marks ready=false.
        let all_missing = FakePreflightResolver {
            missing: [
                ToolKind::Python,
                ToolKind::Node,
                ToolKind::Rust,
                ToolKind::Go,
                ToolKind::Uv,
                ToolKind::CliTool,
            ]
            .into_iter()
            .collect(),
        };
        let miss_host = FakeHostEnv {
            os: HostOs::Linux,
            missing_shells: ["bash".to_owned()].into_iter().collect(),
            jail_err: Some("no bwrap".to_owned()),
        };
        let bad = preflight_workflow(&plan, Some(&req), None, true, &all_missing, &miss_host);
        assert!(!bad.ready);
        assert_eq!(bad.jail_unavailable_reason.as_deref(), Some("no bwrap"));
        assert!(bad.tools.iter().all(|t| t.error.is_some()));
        assert!(!bad.shells[0].available);

        // When jailed=false, check_jail is skipped.
        let unjailed = preflight_workflow(&plan, Some(&req), None, false, &ok_resolver, &miss_host);
        assert!(unjailed.jail_unavailable_reason.is_none());
        assert!(!unjailed.ready); // bash still unavailable

        // JSON round-trip check for preflight & summary types.
        let json = serde_json::to_string(&report).unwrap();
        let parsed: PreflightReport = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, report);

        let summary = WorkflowSummary {
            path: ".github/workflows/ci.yml".to_owned(),
            name: Some("AllTools".to_owned()),
            launchable: true,
            triggers: vec!["push".to_owned()],
            routed_local: vec![],
            jobs: vec![JobSummary {
                id: "linux_all".to_owned(),
                name: None,
                host_os: HostOs::Linux,
                launchable: true,
                needs: vec![],
                routed_local: false,
            }],
            error: None,
        };
        let sum_json = serde_json::to_string(&summary).unwrap();
        let sum_parsed: WorkflowSummary = serde_json::from_str(&sum_json).unwrap();
        assert_eq!(sum_parsed, summary);
    }

    #[test]
    fn preflight_uv_checks_python_when_no_setup_python() {
        use crate::workflow::parser::parse_workflow_yaml;

        let yaml = r#"
name: UvOnly
on: push
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - uses: astral-sh/setup-uv@v4
        with:
          python-version: "3.12"
      - run: uv run ruff check .
"#;
        let plan = parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/uv.yml".to_owned(),
            },
            yaml,
        );
        let resolver = FakePreflightResolver {
            missing: [ToolKind::Python].into_iter().collect(),
        };
        let host = FakeHostEnv {
            os: HostOs::Linux,
            missing_shells: BTreeSet::new(),
            jail_err: None,
        };
        let report = preflight_workflow(&plan, None, None, true, &resolver, &host);
        assert!(!report.ready);
        assert!(report
            .tools
            .iter()
            .any(|t| t.kind == ToolKind::Uv && t.error.is_none()));
        assert!(report
            .tools
            .iter()
            .any(|t| t.kind == ToolKind::Python && t.requested == "3.12" && t.error.is_some()));
    }
}
