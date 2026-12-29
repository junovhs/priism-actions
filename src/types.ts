export type Repo = { name: string; id: string; sha: string; private: boolean };

export type Trust =
  | { mode: "safe" | "owner" }
  | { mode: "selected"; repositories: Record<string, boolean> };

export type Preview = { identity: string; projects: Repo[] };

export type Selection = { session: string; repo: Repo; queued: number };

export type ResourceLimits = {
  cpu_cores: number;
  memory_mib: number;
  timeout_secs: number;
  tasks_max: number;
};

export type Item = {
  repo: Repo;
  queued: number;
  retry: number;
  workflow_path?: string | null;
};

export type StepStatus = "passed" | "failed" | "skipped" | "runner_error";
export type JobStatus = "passed" | "failed" | "skipped" | "runner_error";
export type FailureKind = "project" | "runner";

export type ResolvedToolSummary = {
  kind: string;
  requested: string;
  resolved_version: string;
};

export type StepRunResult = {
  index: number;
  id?: string | null;
  name?: string | null;
  kind: string;
  command?: string | null;
  working_directory?: string | null;
  status: StepStatus;
  exit_code?: number | null;
  failure_kind?: FailureKind | null;
  elapsed_ms: number;
  output: string;
  truncated: boolean;
};

export type JobRunResult = {
  job_id: string;
  job_name?: string | null;
  status: JobStatus;
  failure_kind?: FailureKind | null;
  elapsed_ms: number;
  resolved_tools: ResolvedToolSummary[];
  steps: StepRunResult[];
};

export type WorkflowRunResult = {
  schema_version: number;
  workflow_name?: string | null;
  workflow_path: string;
  workflow_sha256: string;
  revision: string;
  passed: boolean;
  failure_kind?: FailureKind | null;
  elapsed_ms: number;
  jobs: JobRunResult[];
};

export type Run = {
  name: string;
  sha: string;
  stage?:
    | "source"
    | "tests"
    | "script"
    | "workflow"
    | "adapter"
    | "setup"
    | "unknown"
    | "skipped"
    | "cancelled"
    | "interrupted";
  passed: boolean;
  log: string;
  time: number;
  platform: string;
  workflow?: WorkflowRunResult;
};

export type HostOs = "linux" | "windows" | "macos" | "unsupported";

export type ToolKind = "python" | "node" | "rust" | "go" | "uv" | "cli_tool";

export type JobSummary = {
  id: string;
  name: string | null;
  host_os: HostOs;
  launchable: boolean;
  needs: string[];
  routed_local: boolean;
};

export type WorkflowSummary = {
  path: string;
  name: string | null;
  launchable: boolean;
  triggers: string[];
  routed_local: string[];
  jobs: JobSummary[];
  error: string | null;
};

export type ToolCheckItem = {
  job_id: string;
  kind: ToolKind;
  requested: string;
  resolved_version: string | null;
  error: string | null;
};

export type ShellCheckItem = {
  job_id: string;
  shell: string;
  available: boolean;
  error: string | null;
};

export type PreflightReport = {
  host_os: HostOs;
  workflow_path: string;
  ready: boolean;
  host_runnable_jobs: string[];
  tools: ToolCheckItem[];
  shells: ShellCheckItem[];
  jail_unavailable_reason: string | null;
};

export type JobBackend = "git_hub_hosted" | "priism_local";

export type SwitchState = "previewed" | "active" | "rolled_back" | "failed";

export type MigrationWarningCode =
  | "required_status_check"
  | "downstream_needs_dependency"
  | "upstream_needs_dependency"
  | "deployment_or_write_job"
  | "dynamic_or_matrix_job"
  | "unsupported_job_condition"
  | "unowned_or_unsupported_trigger";

export type MigrationWarning = {
  code: MigrationWarningCode;
  blocking: boolean;
  job_id: string | null;
  message: string;
};

export type MovedJobEntry = {
  job_id: string;
  previous_backend: JobBackend;
  active_backend: JobBackend;
  original_condition: string | null;
};

export type SwitchRecord = {
  switch_id: string;
  workflow_path: string;
  state: SwitchState;
  original_yaml_sha256: string;
  patched_yaml_sha256: string;
  preview_digest: string;
  original_yaml: string;
  moved_jobs: MovedJobEntry[];
  created_at: number;
  updated_at: number;
};

export type RoutingTable = {
  schema_version: number;
  switches: SwitchRecord[];
};

export type MigrationPlan = {
  schema_version: number;
  workflow_path: string;
  original_yaml_sha256: string;
  patched_yaml_sha256: string;
  preview_digest: string;
  selected_jobs: string[];
  untouched_jobs: string[];
  warnings: MigrationWarning[];
  safe_to_apply: boolean;
  offline_policy: string;
  unified_diff: string;
  patched_yaml: string;
  moved_entries: MovedJobEntry[];
};

export type LiveStepState =
  | "pending"
  | "running"
  | "passed"
  | "failed"
  | "skipped"
  | "runner_error";

export type LiveJobState =
  | "pending"
  | "running"
  | "passed"
  | "failed"
  | "skipped"
  | "runner_error";

export type ActiveStepProgress = {
  index: number;
  id: string | null;
  name: string | null;
  kind: string;
  state: LiveStepState;
  exit_code: number | null;
  elapsed_ms: number;
  output_tail: string;
  truncated: boolean;
};

export type ActiveJobProgress = {
  job_id: string;
  job_name: string | null;
  state: LiveJobState;
  current_step: number | null;
  elapsed_ms: number;
  steps: ActiveStepProgress[];
};

export type LiveStepProgress = ActiveStepProgress;
export type LiveJobProgress = ActiveJobProgress;

export type ActiveRunProgress = {
  schema_version: number;
  run_id: string;
  repo: string;
  sha: string;
  workflow_path: string;
  workflow_name: string | null;
  started_at: number;
  updated_at: number;
  finished: boolean;
  passed: boolean | null;
  jobs: ActiveJobProgress[];
};

export type Status = {
  config: {
    scope: string;
    level: number;
    trust: Trust;
    identity: string;
    limits?: ResourceLimits | null;
  };
  host: "Linux" | "Windows" | "macOS";
  online: boolean;
  queued: number;
  windows: boolean;
  board: {
    session: string;
    items: Record<string, Item>;
    history: Run[];
    excluded?: Record<string, string>;
    last: number;
    error: string;
    approval_notice?: string;
    next: number;
    active: string;
    running?: Item;
  };
  progress?: ActiveRunProgress | null;
};
