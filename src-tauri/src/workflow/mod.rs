pub mod actions;
pub mod artifacts;
pub mod browser;
pub mod deps;
pub mod events;
pub mod exec;
pub mod expr;
pub mod limits;
pub mod matrix;
pub mod migration;
pub mod parity;
pub mod parser;
pub mod render;
pub mod routing_sim;
pub mod snapshot;
pub mod step_files;
pub mod toolchain;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const WORKFLOW_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowSource {
    GitSnapshot {
        repo_path: String,
        revision: String,
        workflow_path: String,
    },
    Archive {
        archive_path: String,
        workflow_path: String,
    },
    File {
        path: String,
    },
    Inline {
        workflow_path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencySpec {
    pub group: String,
    pub cancel_in_progress: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPlan {
    pub schema_version: u32,
    pub source: WorkflowSource,
    pub sha256: String,
    pub name: Option<String>,
    pub triggers: Vec<TriggerSpec>,
    pub permissions: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub defaults: RunDefaults,
    #[serde(default)]
    pub concurrency: Option<ConcurrencySpec>,
    pub jobs: Vec<JobPlan>,
    pub diagnostics: Vec<Diagnostic>,
    pub launchable: bool,
    /// Jobs the committed workflow has moved off GitHub. Empty means nothing was moved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_local: Vec<String>,
}

impl WorkflowPlan {
    /// Once a workflow has moved jobs, only those run here. GitHub still runs the rest.
    pub fn default_job_selection(&self) -> Option<Vec<String>> {
        if self.routed_local.is_empty() {
            return None;
        }
        Some(
            self.jobs
                .iter()
                .filter(|j| {
                    self.routed_local.contains(&j.id)
                        || j.template_job_id
                            .as_ref()
                            .is_some_and(|t| self.routed_local.contains(t))
                })
                .map(|j| j.id.clone())
                .collect(),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerFilters {
    pub branches: Vec<String>,
    pub branches_ignore: Vec<String>,
    pub tags: Vec<String>,
    pub tags_ignore: Vec<String>,
    pub paths: Vec<String>,
    pub paths_ignore: Vec<String>,
    pub types: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TriggerSpec {
    Push(TriggerFilters),
    PullRequest(TriggerFilters),
    WorkflowDispatch { inputs: BTreeMap<String, String> },
    Schedule { crons: Vec<String> },
    Unsupported { event_name: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDefaults {
    pub shell: Option<String>,
    pub working_directory: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Linux,
    Windows,
    Macos,
    Unsupported,
}

impl HostOs {
    /// Returns the GitHub Actions `runner.os` string representation.
    pub fn runner_os_str(self) -> &'static str {
        match self {
            HostOs::Linux => "Linux",
            HostOs::Windows => "Windows",
            HostOs::Macos => "macOS",
            HostOs::Unsupported => "",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixStrategy {
    #[serde(default = "default_true")]
    pub fail_fast: bool,
    #[serde(default)]
    pub max_parallel: Option<u32>,
    #[serde(default)]
    pub axes: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub include: Vec<BTreeMap<String, String>>,
    #[serde(default)]
    pub exclude: Vec<BTreeMap<String, String>>,
}

fn default_true() -> bool {
    true
}

impl Default for MatrixStrategy {
    fn default() -> Self {
        Self {
            fail_fast: true,
            max_parallel: None,
            axes: BTreeMap::new(),
            include: Vec::new(),
            exclude: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerSpec {
    pub labels: Vec<String>,
    pub host_os: HostOs,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobPlan {
    pub id: String,
    pub name: Option<String>,
    pub runner: RunnerSpec,
    pub needs: Vec<String>,
    pub condition: Option<String>,
    pub permissions: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
    pub defaults: RunDefaults,
    pub timeout_minutes: Option<u32>,
    #[serde(default)]
    pub strategy: Option<MatrixStrategy>,
    #[serde(default)]
    pub matrix_values: BTreeMap<String, String>,
    #[serde(default)]
    pub template_job_id: Option<String>,
    pub checkout: Option<CheckoutSpec>,
    pub tool_setups: Vec<ToolSetupSpec>,
    pub steps: Vec<StepPlan>,
    /// Values this job passes on, as written. They are worked out when it ends.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
    pub launchable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepPlan {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub condition: Option<String>,
    pub continue_on_error: bool,
    pub timeout_minutes: Option<u32>,
    /// The job's variables with this step's own on top.
    pub env: BTreeMap<String, String>,
    /// The names in `env` that this step sets itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_env: Vec<String>,
    pub kind: StepKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    Checkout(CheckoutSpec),
    SetupPython(SetupPythonSpec),
    SetupNode(SetupNodeSpec),
    SetupRust(SetupRustSpec),
    SetupGo(SetupGoSpec),
    SetupUv(SetupUvSpec),
    InstallAction(InstallActionSpec),
    UploadArtifact(UploadArtifactSpec),
    DownloadArtifact(DownloadArtifactSpec),
    Run(RunSpec),
    /// Restores and saves nothing, because nothing is kept from one job to the next.
    Cache(ActionRef),
    UnsupportedAction {
        uses: String,
        action: Option<ActionRef>,
        with: BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRef {
    pub raw: String,
    pub repository: String,
    pub reference: String,
    pub pinned_sha: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutSpec {
    pub action: ActionRef,
    pub ref_name: Option<String>,
    pub path: Option<String>,
    pub fetch_depth: Option<u32>,
    pub submodules: Option<String>,
    pub persist_credentials: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupPythonSpec {
    pub action: ActionRef,
    pub python_version: String,
    pub cache: Option<String>,
    pub cache_dependency_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupNodeSpec {
    pub action: ActionRef,
    pub node_version: String,
    pub cache: Option<String>,
    pub cache_dependency_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupRustSpec {
    pub action: ActionRef,
    pub toolchain: String,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default)]
    pub components: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupGoSpec {
    pub action: ActionRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub go_version_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dependency_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupUvSpec {
    pub action: ActionRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_cache: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_dependency_glob: Option<String>,
    #[serde(default)]
    pub activate_environment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallToolRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallActionSpec {
    pub action: ActionRef,
    pub tools: Vec<InstallToolRequest>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingFilePolicy {
    #[default]
    Warn,
    Error,
    Ignore,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadArtifactSpec {
    pub action: ActionRef,
    pub name: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub if_no_files_found: MissingFilePolicy,
    #[serde(default)]
    pub retention_days: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadArtifactSpec {
    pub action: ActionRef,
    pub name: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub merge_multiple: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum ToolSetupSpec {
    Python(SetupPythonSpec),
    Node(SetupNodeSpec),
    Rust(SetupRustSpec),
    Go(SetupGoSpec),
    Uv(SetupUvSpec),
    InstallTools(InstallActionSpec),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSpec {
    pub command: String,
    pub working_directory: String,
    pub explicit_working_directory: Option<String>,
    pub shell: String,
    pub explicit_shell: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCode {
    YamlSyntax,
    InvalidStructure,
    MissingRequiredField,
    InvalidValue,
    UnsupportedTrigger,
    DeferredTrigger,
    UnsupportedRunner,
    UnsupportedAction,
    UnsupportedActionInput,
    UnsupportedFeature,
    UnsupportedExpression,
    UnsupportedPermission,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: DiagnosticCode,
    pub path: String,
    pub job_id: Option<String>,
    pub step_index: Option<usize>,
    pub message: String,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub fn plan_workflow_yaml(source: WorkflowSource, yaml: &str) -> WorkflowPlan {
    parser::parse_workflow_yaml(source, yaml)
}

pub fn plan_from_snapshot(req: &snapshot::SnapshotRequest) -> Result<WorkflowPlan, String> {
    let loaded = snapshot::load_workflow(req)?;
    let (yaml, routed_local) = migration::local_view(&loaded.content);
    let mut plan = plan_workflow_yaml(loaded.source, &yaml);
    plan.sha256 = loaded.sha256;
    plan.routed_local = routed_local;
    Ok(plan)
}
