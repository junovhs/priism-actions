//! OS-independent workflow execution engine, structured step/job result schema,
//! and human/JSON formatters.

use crate::isolation::hosts::{HostDispatch, HostRegistry};
use crate::workflow::artifacts::ArtifactRecord;
use crate::workflow::browser::BrowserProfileConfig;
use crate::workflow::events::{topo_sort_jobs, EventKind, JobDecision, WorkflowEvent};
use crate::workflow::expr::{parse_condition_expr, ExprContext, StepState, Template};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::matrix::{each_text, tool_setups};
use crate::workflow::snapshot::SnapshotRequest;
use crate::workflow::step_files::StepUpdates;
use crate::workflow::toolchain::ToolKind;
use crate::workflow::{HostOs, JobPlan, StepKind, StepPlan, WorkflowPlan, WorkflowSource};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const WORKFLOW_RUN_SCHEMA_VERSION: u32 = 1;
pub const MAX_STEP_OUTPUT_BYTES: usize = 32 * 1024;
pub const ACTIVE_PROGRESS_FILE: &str = "active-progress.json";
#[allow(dead_code)] // Consumed by the desktop progress watcher in Wave B.
pub const PROGRESS_EVENT_NAME: &str = "workflow-progress";
pub const PROGRESS_FLUSH_MIN_INTERVAL_MS: u64 = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveStepState {
    Pending,
    Running,
    Passed,
    Failed,
    Skipped,
    RunnerError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveJobState {
    Pending,
    Running,
    Passed,
    Failed,
    Skipped,
    RunnerError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStepProgress {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub kind: String,
    pub state: LiveStepState,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub output_tail: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveJobProgress {
    pub job_id: String,
    pub job_name: Option<String>,
    pub state: LiveJobState,
    pub current_step: Option<usize>,
    pub elapsed_ms: u64,
    pub steps: Vec<LiveStepProgress>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRunProgress {
    pub schema_version: u32,
    pub run_id: String,
    pub repo: String,
    pub sha: String,
    pub workflow_path: String,
    pub workflow_name: Option<String>,
    pub started_at: u64,
    pub updated_at: u64,
    pub finished: bool,
    pub passed: Option<bool>,
    pub jobs: Vec<LiveJobProgress>,
}

pub trait ProgressSink: Send + Sync {
    fn on_update(&self, snapshot: &ActiveRunProgress);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Failed,
    Skipped,
    RunnerError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Passed,
    Failed,
    Skipped,
    RunnerError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Project,
    Runner,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedToolSummary {
    pub kind: ToolKind,
    pub requested: String,
    pub resolved_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRunResult {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub kind: String,
    pub command: Option<String>,
    pub working_directory: Option<String>,
    pub status: StepStatus,
    pub exit_code: Option<i32>,
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    pub output: String,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRunResult {
    pub job_id: String,
    pub job_name: Option<String>,
    pub status: JobStatus,
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    pub resolved_tools: Vec<ResolvedToolSummary>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactRecord>,
    pub steps: Vec<StepRunResult>,
    /// Values the job passed on to the jobs that need it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRunResult {
    pub schema_version: u32,
    pub workflow_name: Option<String>,
    pub workflow_path: String,
    pub workflow_sha256: String,
    pub revision: String,
    pub passed: bool,
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub artifacts: Vec<ArtifactRecord>,
    pub jobs: Vec<JobRunResult>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOptions {
    pub allow_network_prep: bool,
    /// Lets Windows jobs run natively, without a network or file sandbox.
    pub allow_unsandboxed: bool,
    pub limits: ResourceLimits,
    pub cache_root: PathBuf,
    pub selected_jobs: Option<Vec<String>>,
    pub browser: BrowserProfileConfig,
    pub artifacts_dir: Option<PathBuf>,
    pub host_registry: HostRegistry,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOutcome {
    pub status: StepStatus,
    pub exit_code: Option<i32>,
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    pub output: String,
    pub truncated: bool,
}

pub trait JobSession {
    fn resolved_tools(&self) -> Vec<ResolvedToolSummary>;

    fn artifacts(&self) -> Vec<ArtifactRecord> {
        Vec::new()
    }

    /// The checked-out project and the job's temporary folder, as its steps see them.
    fn folders(&self) -> (String, String) {
        Default::default()
    }

    fn run_step(
        &mut self,
        job: &JobPlan,
        step: &StepPlan,
        remaining_timeout_secs: u64,
    ) -> StepOutcome;

    /// What the last step handed on. An error is a mistake in the step's own files.
    fn step_updates(&mut self) -> Result<StepUpdates, String> {
        Ok(StepUpdates::default())
    }

    /// Optional callback invoked with throttled live `(output_tail, truncated)` snapshots
    /// while a step is executing.
    fn set_step_output_callback(&mut self, _cb: Option<Arc<dyn Fn(&str, bool) + Send + Sync>>) {}
}

pub trait StepRunner {
    fn open_job(
        &self,
        plan: &WorkflowPlan,
        job: &JobPlan,
        req: &SnapshotRequest,
        scope: &str,
        effective_limits: &ResourceLimits,
        options: &ExecOptions,
    ) -> Result<Box<dyn JobSession>, String>;
}

pub fn step_kind_label(kind: &StepKind) -> &'static str {
    match kind {
        StepKind::Checkout(_) => "checkout",
        StepKind::SetupPython(_) => "setup_python",
        StepKind::SetupNode(_) => "setup_node",
        StepKind::SetupRust(_) => "setup_rust",
        StepKind::SetupGo(_) => "setup_go",
        StepKind::SetupUv(_) => "setup_uv",
        StepKind::InstallAction(_) => "install_action",
        StepKind::UploadArtifact(_) => "upload_artifact",
        StepKind::DownloadArtifact(_) => "download_artifact",
        StepKind::Run(_) => "run",
        StepKind::Cache(_) => "cache",
        StepKind::UnsupportedAction { .. } => "unsupported_action",
    }
}

pub fn step_command_value(kind: &StepKind) -> Option<String> {
    match kind {
        StepKind::Checkout(s) => Some(s.action.raw.clone()),
        StepKind::SetupPython(s) => Some(s.action.raw.clone()),
        StepKind::SetupNode(s) => Some(s.action.raw.clone()),
        StepKind::SetupRust(s) => Some(s.action.raw.clone()),
        StepKind::SetupGo(s) => Some(s.action.raw.clone()),
        StepKind::SetupUv(s) => Some(s.action.raw.clone()),
        StepKind::InstallAction(s) => Some(s.action.raw.clone()),
        StepKind::UploadArtifact(s) => Some(s.action.raw.clone()),
        StepKind::DownloadArtifact(s) => Some(s.action.raw.clone()),
        StepKind::Run(s) => Some(s.command.clone()),
        StepKind::Cache(action) => Some(action.raw.clone()),
        StepKind::UnsupportedAction { uses, .. } => Some(uses.clone()),
    }
}

pub fn step_working_directory(kind: &StepKind) -> Option<String> {
    match kind {
        StepKind::Run(s) => Some(s.working_directory.clone()),
        _ => None,
    }
}

/// Returns the canonical GitHub Actions step label for parity comparison.
#[allow(dead_code)] // Deferred to ISS-18 parity.
pub fn canonical_step_label(step: &StepPlan) -> String {
    if let Some(name) = step
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_owned();
    }
    match &step.kind {
        StepKind::Run(r) => format!("Run {}", r.command.lines().next().unwrap_or("").trim()),
        StepKind::Checkout(c) => format!("Run {}", c.action.raw),
        StepKind::SetupPython(p) => format!("Run {}", p.action.raw),
        StepKind::SetupNode(n) => format!("Run {}", n.action.raw),
        StepKind::SetupRust(r) => format!("Run {}", r.action.raw),
        StepKind::SetupGo(g) => format!("Run {}", g.action.raw),
        StepKind::SetupUv(u) => format!("Run {}", u.action.raw),
        StepKind::InstallAction(i) => format!("Run {}", i.action.raw),
        StepKind::UploadArtifact(u) => format!("Run {}", u.action.raw),
        StepKind::DownloadArtifact(d) => format!("Run {}", d.action.raw),
        StepKind::Cache(action) => format!("Run {}", action.raw),
        StepKind::UnsupportedAction { uses, .. } => format!("Run {uses}"),
    }
}

/// Truncates raw output to at most `max_bytes`, preserving the tail so compiler
/// and test failure messages at the end of a step remain visible.
pub fn truncate_output_tail(raw: &[u8], max_bytes: usize) -> (String, bool) {
    if raw.len() <= max_bytes {
        return (String::from_utf8_lossy(raw).into_owned(), false);
    }
    let omitted_guess = raw.len() - max_bytes;
    let marker_len = format!("[output truncated: omitted {omitted_guess} leading bytes]\n").len();
    if max_bytes <= marker_len {
        let slice = &raw[raw.len() - max_bytes..];
        return (String::from_utf8_lossy(slice).into_owned(), true);
    }
    let keep = max_bytes - marker_len;
    let mut start = raw.len() - keep;
    while start < raw.len() && (raw[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    let omitted = start;
    let marker = format!("[output truncated: omitted {omitted} leading bytes]\n");
    let mut out = String::with_capacity(marker.len() + (raw.len() - start));
    out.push_str(&marker);
    out.push_str(&String::from_utf8_lossy(&raw[start..]));
    (out, true)
}

fn workflow_path_from_source(source: &WorkflowSource) -> String {
    match source {
        WorkflowSource::GitSnapshot { workflow_path, .. } => workflow_path.clone(),
        WorkflowSource::Archive { workflow_path, .. } => workflow_path.clone(),
        WorkflowSource::File { path } => path.clone(),
        WorkflowSource::Inline { workflow_path } => workflow_path.clone(),
    }
}

fn revision_from_plan(plan: &WorkflowPlan, req: &SnapshotRequest) -> String {
    match &plan.source {
        WorkflowSource::GitSnapshot { revision, .. } => revision.clone(),
        _ => match req {
            SnapshotRequest::GitCommit { revision, .. } => revision.clone(),
            _ => plan.sha256.clone(),
        },
    }
}

fn make_skipped_step(step: &StepPlan) -> StepRunResult {
    StepRunResult {
        index: step.index,
        id: step.id.clone(),
        name: step.name.clone(),
        kind: step_kind_label(&step.kind).to_owned(),
        command: step_command_value(&step.kind),
        working_directory: step_working_directory(&step.kind),
        status: StepStatus::Skipped,
        exit_code: None,
        failure_kind: None,
        elapsed_ms: 0,
        output: String::new(),
        truncated: false,
    }
}

fn make_skipped_job(job: &JobPlan) -> JobRunResult {
    JobRunResult {
        job_id: job.id.clone(),
        job_name: job.name.clone(),
        outputs: BTreeMap::new(),
        status: JobStatus::Skipped,
        failure_kind: None,
        elapsed_ms: 0,
        resolved_tools: Vec::new(),
        artifacts: Vec::new(),
        steps: job.steps.iter().map(make_skipped_step).collect(),
    }
}

fn event_name_str(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Push => "push",
        EventKind::PullRequest => "pull_request",
        EventKind::Schedule => "schedule",
        EventKind::WorkflowDispatch => "workflow_dispatch",
    }
}

fn runner_os_str(host_os: HostOs) -> &'static str {
    match host_os {
        HostOs::Linux => "Linux",
        HostOs::Windows => "Windows",
        HostOs::Macos => "macOS",
        HostOs::Unsupported => "",
    }
}

fn job_status_to_result(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Passed => "success",
        JobStatus::Failed | JobStatus::RunnerError => "failure",
        JobStatus::Skipped => "skipped",
    }
}

#[cfg(test)]
fn default_event_for_plan(plan: &WorkflowPlan, req: &SnapshotRequest) -> WorkflowEvent {
    WorkflowEvent {
        event: EventKind::Push,
        sha: revision_from_plan(plan, req),
        ..WorkflowEvent::default()
    }
}

fn build_expr_context(
    plan: &WorkflowPlan,
    job: &JobPlan,
    event: &WorkflowEvent,
    needs: &Needs,
    job_status: &str,
) -> ExprContext {
    let mut ctx = ExprContext::new();
    ctx.runner_os = runner_os_str(job.runner.host_os).to_owned();
    ctx.job_status = job_status.to_owned();

    let (full_ref, short_ref, ref_type) =
        if let Some(tag) = event.ref_name.strip_prefix("refs/tags/") {
            (event.ref_name.clone(), tag.to_owned(), "tag")
        } else if let Some(branch) = event.ref_name.strip_prefix("refs/heads/") {
            (event.ref_name.clone(), branch.to_owned(), "branch")
        } else if let Some(pr_ref) = event.ref_name.strip_prefix("refs/pull/") {
            (event.ref_name.clone(), pr_ref.to_owned(), "branch")
        } else if event.ref_name.starts_with("refs/") {
            (event.ref_name.clone(), event.ref_name.clone(), "branch")
        } else if !event.ref_name.is_empty() {
            (
                format!("refs/heads/{}", event.ref_name),
                event.ref_name.clone(),
                "branch",
            )
        } else {
            (String::new(), String::new(), "branch")
        };

    ctx.set_github("event_name", event_name_str(event.event));
    ctx.set_github("ref", full_ref);
    ctx.set_github("ref_name", short_ref);
    ctx.set_github("ref_type", ref_type);
    ctx.set_github("sha", &event.sha);
    ctx.set_github("base_ref", event.base_ref.as_deref().unwrap_or(""));
    ctx.set_github("head_ref", event.head_ref.as_deref().unwrap_or(""));
    ctx.set_github("actor", event.actor.as_deref().unwrap_or(""));
    ctx.set_github("repository", &event.repository);
    ctx.set_github("workflow", plan.name.as_deref().unwrap_or(""));

    for (k, v) in &event.inputs {
        ctx.set_input(k, v);
    }
    ctx.set_github(
        "repository_owner",
        event.repository.split('/').next().unwrap_or(""),
    );
    ctx.set_github("triggering_actor", event.actor.as_deref().unwrap_or(""));
    ctx.set_github("job", job.template_job_id.as_deref().unwrap_or(&job.id));
    ctx.set_github("server_url", "https://github.com");
    ctx.set_github("api_url", "https://api.github.com");
    ctx.set_github("graphql_url", "https://api.github.com/graphql");
    // There is no shared counter here, so the time gives numbers that only go up.
    ctx.set_github("run_id", needs.run_id.to_string());
    ctx.set_github("run_number", needs.run_id.to_string());
    ctx.set_github("run_attempt", "1");
    ctx.matrix = job.matrix_values.clone();
    ctx.runner_arch = match std::env::consts::ARCH {
        "x86_64" => "X64",
        "aarch64" => "ARM64",
        "x86" => "X86",
        other => other,
    }
    .to_owned();

    for dep_id in &job.needs {
        let Some(result) = needs.results.get(dep_id) else {
            continue;
        };
        // A workflow names a matrix job once, so its runs share one entry. The worst
        // result counts, and a later run's outputs replace an earlier one's.
        let name = plan
            .jobs
            .iter()
            .find(|j| j.id == *dep_id)
            .and_then(|j| j.template_job_id.as_ref())
            .unwrap_or(dep_id)
            .to_ascii_lowercase();
        let rank = |r: &str| {
            ["success", "skipped", "cancelled", "failure"]
                .iter()
                .position(|x| *x == r)
        };
        let worse = ctx
            .needs_results
            .get(&name)
            .is_none_or(|r| rank(r) < rank(result));
        if worse {
            ctx.set_need_result(&name, result);
        }
        if let Some(outputs) = needs.outputs.get(dep_id) {
            let filled = outputs.iter().filter(|(_, v)| !v.is_empty());
            ctx.needs_outputs
                .entry(name)
                .or_default()
                .extend(filled.map(|(k, v)| (k.clone(), v.clone())));
        }
    }
    let env = render_env(&plan.env, &ctx);
    set_env(&mut ctx, &env);
    let env = render_env(&job.env, &ctx);
    set_env(&mut ctx, &env);
    ctx
}

/// What the jobs before this one ended with.
#[derive(Default)]
struct Needs {
    run_id: u64,
    results: BTreeMap<String, String>,
    outputs: BTreeMap<String, BTreeMap<String, String>>,
}

fn set_env(ctx: &mut ExprContext, env: &BTreeMap<String, String>) {
    for (k, v) in env {
        ctx.set_env(k, v);
    }
}

/// Planning refused anything that cannot be read, so what is left always fills in.
fn render(text: &str, ctx: &ExprContext) -> String {
    if !text.contains("${{") {
        return text.to_owned();
    }
    Template::parse(text).map_or_else(|_| text.to_owned(), |t| t.render(ctx))
}

fn render_env(env: &BTreeMap<String, String>, ctx: &ExprContext) -> BTreeMap<String, String> {
    env.iter()
        .map(|(k, v)| (k.clone(), render(v, ctx)))
        .collect()
}

fn render_step(step: &StepPlan, ctx: &ExprContext) -> Result<StepPlan, String> {
    let mut step = step.clone();
    step.name = step.name.map(|name| render(&name, ctx));
    let mut problem = None;
    each_text(&mut step.kind, &mut |text, is_command| {
        if is_command && text.contains("${{") {
            match Template::parse(text).and_then(|t| t.render_command(ctx)) {
                Ok(command) => *text = command,
                Err(err) => problem = Some(err),
            }
        } else {
            *text = render(text, ctx);
        }
    });
    problem.map_or(Ok(step), Err)
}

/// Fills in what must be known before the job's first step: its tools and variables.
fn render_job(job: &JobPlan, ctx: &ExprContext) -> JobPlan {
    let mut job = job.clone();
    job.name = job.name.map(|name| render(&name, ctx));
    job.env = render_env(&job.env, ctx);
    for step in &mut job.steps {
        if matches!(
            step.kind,
            StepKind::SetupPython(_)
                | StepKind::SetupNode(_)
                | StepKind::SetupRust(_)
                | StepKind::SetupGo(_)
                | StepKind::SetupUv(_)
                | StepKind::InstallAction(_)
        ) {
            each_text(&mut step.kind, &mut |text, _| *text = render(text, ctx));
        }
    }
    job.tool_setups = tool_setups(&job.steps);
    job
}

/// The variables GitHub gives every step. The session adds the folders.
fn github_env(ctx: &ExprContext) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = ctx
        .github
        .iter()
        .filter(|(k, _)| *k != "workspace")
        .map(|(k, v)| (format!("GITHUB_{}", k.to_ascii_uppercase()), v.clone()))
        .collect();
    env.insert("GITHUB_ACTIONS".to_owned(), "true".to_owned());
    env.insert("RUNNER_ARCH".to_owned(), ctx.runner_arch.clone());
    env
}

fn job_implicit_status(job: &JobPlan, needs_results: &BTreeMap<String, String>) -> &'static str {
    let mut saw_cancelled = false;
    let mut saw_skipped = false;
    for dep_id in &job.needs {
        match needs_results.get(dep_id).map(String::as_str) {
            Some("failure") => return "failure",
            Some("cancelled") => saw_cancelled = true,
            Some("skipped") => saw_skipped = true,
            Some("success") => {}
            _ => saw_skipped = true,
        }
    }
    if saw_cancelled {
        "cancelled"
    } else if saw_skipped {
        "skipped"
    } else {
        "success"
    }
}

fn evaluate_job_condition(
    plan: &WorkflowPlan,
    job: &JobPlan,
    event: &WorkflowEvent,
    needs: &Needs,
) -> (bool, String) {
    let status = job_implicit_status(job, &needs.results);
    let ctx = build_expr_context(plan, job, event, needs, status);

    if let Some(cond_raw) = job.condition.as_deref() {
        match parse_condition_expr(cond_raw) {
            Ok(expr) => {
                let will_run = expr.evaluate(&ctx);
                let reason = if will_run {
                    format!("condition '{cond_raw}' evaluated true")
                } else {
                    format!("condition '{cond_raw}' evaluated false (status={status})")
                };
                (will_run, reason)
            }
            Err(err) => (false, format!("invalid job condition '{cond_raw}': {err}")),
        }
    } else {
        let will_run = ctx.is_success();
        let reason = if will_run {
            if job.needs.is_empty() {
                "no dependencies or condition".to_owned()
            } else {
                "all direct needs succeeded".to_owned()
            }
        } else {
            format!("upstream need did not succeed (status={status})")
        };
        (will_run, reason)
    }
}

/// Evaluates job run/skip decisions for a workflow event in topological order without
/// executing any job (assuming each scheduled job succeeds unless its condition is false).
pub fn evaluate_event_job_decisions(
    plan: &WorkflowPlan,
    event: &WorkflowEvent,
) -> Vec<JobDecision> {
    let order = match topo_sort_jobs(&plan.jobs) {
        Ok(order) => order,
        Err(err) => {
            return plan
                .jobs
                .iter()
                .map(|j| JobDecision {
                    job_id: j.id.clone(),
                    will_run: false,
                    reason: err.clone(),
                })
                .collect();
        }
    };

    let mut needs = Needs::default();
    let mut decisions = Vec::with_capacity(plan.jobs.len());
    for idx in order {
        let job = &plan.jobs[idx];
        let (mut will_run, mut reason) = evaluate_job_condition(plan, job, event, &needs);
        let depends_on_outputs = job
            .condition
            .as_deref()
            .and_then(|c| parse_condition_expr(c).ok())
            .is_some_and(|c| c.uses_job_outputs());
        if !will_run && depends_on_outputs {
            will_run = true;
            reason = "decided by an earlier job as the workflow runs".to_owned();
        }
        needs.results.insert(
            job.id.clone(),
            if will_run { "success" } else { "skipped" }.to_owned(),
        );
        decisions.push(JobDecision {
            job_id: job.id.clone(),
            will_run,
            reason,
        });
    }
    decisions
}

fn make_job_runner_error(
    job: &JobPlan,
    elapsed_ms: u64,
    message: String,
    resolved_tools: Vec<ResolvedToolSummary>,
) -> JobRunResult {
    let (output, truncated) = truncate_output_tail(message.as_bytes(), MAX_STEP_OUTPUT_BYTES);
    let mut steps = Vec::with_capacity(job.steps.len());
    for (idx, step) in job.steps.iter().enumerate() {
        if idx == 0 {
            steps.push(StepRunResult {
                index: step.index,
                id: step.id.clone(),
                name: step.name.clone(),
                kind: step_kind_label(&step.kind).to_owned(),
                command: step_command_value(&step.kind),
                working_directory: step_working_directory(&step.kind),
                status: StepStatus::RunnerError,
                exit_code: None,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms,
                output: output.clone(),
                truncated,
            });
        } else {
            steps.push(make_skipped_step(step));
        }
    }
    JobRunResult {
        job_id: job.id.clone(),
        job_name: job.name.clone(),
        outputs: BTreeMap::new(),
        status: JobStatus::RunnerError,
        failure_kind: Some(FailureKind::Runner),
        elapsed_ms,
        resolved_tools,
        artifacts: Vec::new(),
        steps,
    }
}

/// Executes every job in `plan` in topological `needs:` order using a default push event.
#[cfg(test)]
pub fn execute_workflow_plan(
    plan: &WorkflowPlan,
    req: &SnapshotRequest,
    scope: &str,
    options: &ExecOptions,
    runner: &dyn StepRunner,
) -> WorkflowRunResult {
    let event = default_event_for_plan(plan, req);
    execute_workflow_plan_for_event(plan, req, scope, &event, options, runner)
}

/// Executes jobs in `plan` in Kahn topological `needs:` order for a specific `WorkflowEvent`.
///
/// Semantics:
/// - Jobs are ordered with `topo_sort_jobs(&plan.jobs)`.
/// - Each job evaluates its `if:` condition (or implicit `success()` requiring all direct
///   `needs` to be `JobStatus::Passed`) against `github.*`, `inputs.*`, `env.*`, `runner.os`,
///   and `needs.<id>.result`.
/// - Condition-false jobs are recorded as `JobStatus::Skipped` with all steps
///   `StepStatus::Skipped` (`exit_code: None`, `elapsed_ms: 0`) and zero sandbox launches.
/// - Within an executing job, step `if:` conditions (`success()`, `failure()`, `always()`,
///   `cancelled()`, etc.) determine whether each step runs after a prior failure.
/// - `FailureKind::Project` (step exited non-zero) is kept strictly distinct
///   from `FailureKind::Runner` (prep/checkout/sandbox/timeout/infra error).
fn validate_selected_jobs<'a>(
    plan: &'a WorkflowPlan,
    selected: &'a [String],
) -> Result<BTreeSet<&'a str>, Vec<JobRunResult>> {
    if selected.is_empty() {
        let mut results = Vec::with_capacity(plan.jobs.len());
        for (idx, job) in plan.jobs.iter().enumerate() {
            if idx == 0 {
                results.push(make_job_runner_error(
                    job,
                    0,
                    "No jobs selected for execution.".to_owned(),
                    Vec::new(),
                ));
            } else {
                results.push(make_skipped_job(job));
            }
        }
        return Err(results);
    }

    let mut selected_set = BTreeSet::new();
    let mut unknown_ids = Vec::new();
    let mut blocked_ids = BTreeSet::new();

    for id in selected {
        match plan.jobs.iter().find(|j| j.id == *id) {
            Some(job) => {
                if !job.launchable {
                    blocked_ids.insert(job.id.as_str());
                } else {
                    selected_set.insert(job.id.as_str());
                }
            }
            None => {
                if !unknown_ids.contains(&id.as_str()) {
                    unknown_ids.push(id.as_str());
                }
            }
        }
    }

    if unknown_ids.is_empty() && blocked_ids.is_empty() {
        return Ok(selected_set);
    }

    let mut results = Vec::with_capacity(plan.jobs.len() + unknown_ids.len());
    for job in &plan.jobs {
        if blocked_ids.contains(job.id.as_str()) {
            results.push(make_job_runner_error(
                job,
                0,
                format!("Selected job '{}' is not launchable.", job.id),
                Vec::new(),
            ));
        } else {
            results.push(make_skipped_job(job));
        }
    }
    for unknown_id in unknown_ids {
        let message = format!("Unknown selected job '{unknown_id}'.");
        let (output, truncated) = truncate_output_tail(message.as_bytes(), MAX_STEP_OUTPUT_BYTES);
        results.push(JobRunResult {
            job_id: unknown_id.to_owned(),
            job_name: None,
            outputs: BTreeMap::new(),
            status: JobStatus::RunnerError,
            failure_kind: Some(FailureKind::Runner),
            elapsed_ms: 0,
            resolved_tools: Vec::new(),
            artifacts: Vec::new(),
            steps: vec![StepRunResult {
                index: 0,
                id: None,
                name: None,
                kind: "selection".to_owned(),
                command: None,
                working_directory: None,
                status: StepStatus::RunnerError,
                exit_code: None,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms: 0,
                output,
                truncated,
            }],
        });
    }
    Err(results)
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn live_step_state(status: StepStatus) -> LiveStepState {
    match status {
        StepStatus::Passed => LiveStepState::Passed,
        StepStatus::Failed => LiveStepState::Failed,
        StepStatus::Skipped => LiveStepState::Skipped,
        StepStatus::RunnerError => LiveStepState::RunnerError,
    }
}

fn live_job_state(status: JobStatus) -> LiveJobState {
    match status {
        JobStatus::Passed => LiveJobState::Passed,
        JobStatus::Failed => LiveJobState::Failed,
        JobStatus::Skipped => LiveJobState::Skipped,
        JobStatus::RunnerError => LiveJobState::RunnerError,
    }
}

struct ProgressTracker<'a> {
    sink: Option<&'a dyn ProgressSink>,
    state: Mutex<ActiveRunProgress>,
}

impl<'a> ProgressTracker<'a> {
    fn new(
        plan: &WorkflowPlan,
        req: &SnapshotRequest,
        scope: &str,
        sink: Option<&'a dyn ProgressSink>,
    ) -> Self {
        let now = unix_secs_now();
        let sha = revision_from_plan(plan, req);
        let short_sha = &sha[..sha.len().min(12)];
        let jobs = plan
            .jobs
            .iter()
            .map(|job| LiveJobProgress {
                job_id: job.id.clone(),
                job_name: job.name.clone(),
                state: LiveJobState::Pending,
                current_step: None,
                elapsed_ms: 0,
                steps: job
                    .steps
                    .iter()
                    .map(|step| LiveStepProgress {
                        index: step.index,
                        id: step.id.clone(),
                        name: step.name.clone(),
                        kind: step_kind_label(&step.kind).to_owned(),
                        state: LiveStepState::Pending,
                        exit_code: None,
                        elapsed_ms: 0,
                        output_tail: String::new(),
                        truncated: false,
                    })
                    .collect(),
            })
            .collect();
        let tracker = Self {
            sink,
            state: Mutex::new(ActiveRunProgress {
                schema_version: WORKFLOW_RUN_SCHEMA_VERSION,
                run_id: format!("{scope}-{short_sha}-{now}"),
                repo: scope.to_owned(),
                sha,
                workflow_path: workflow_path_from_source(&plan.source),
                workflow_name: plan.name.clone(),
                started_at: now,
                updated_at: now,
                finished: false,
                passed: None,
                jobs,
            }),
        };
        tracker.emit();
        tracker
    }

    fn update(&self, f: impl FnOnce(&mut ActiveRunProgress)) {
        let Some(sink) = self.sink else { return };
        let snapshot = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            f(&mut guard);
            guard.updated_at = unix_secs_now();
            guard.clone()
        };
        sink.on_update(&snapshot);
    }

    fn emit(&self) {
        let Some(sink) = self.sink else { return };
        if let Ok(guard) = self.state.lock() {
            sink.on_update(&guard);
        }
    }

    fn apply_job_result(&self, result: &JobRunResult) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == result.job_id) {
                job.state = live_job_state(result.status);
                job.current_step = None;
                job.elapsed_ms = result.elapsed_ms;
                for sr in &result.steps {
                    if let Some(st) = job.steps.iter_mut().find(|s| s.index == sr.index) {
                        st.state = live_step_state(sr.status);
                        st.exit_code = sr.exit_code;
                        st.elapsed_ms = sr.elapsed_ms;
                        st.output_tail = sr.output.clone();
                        st.truncated = sr.truncated;
                    }
                }
            }
        });
    }

    fn mark_job_running(&self, job_id: &str) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == job_id) {
                job.state = LiveJobState::Running;
                job.current_step = None;
            }
        });
    }

    fn mark_job_finished(&self, job_id: &str, status: JobStatus, elapsed_ms: u64) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == job_id) {
                job.state = live_job_state(status);
                job.current_step = None;
                job.elapsed_ms = elapsed_ms;
            }
        });
    }

    fn mark_step_skipped(&self, job_id: &str, step_index: usize) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == job_id) {
                if let Some(step) = job.steps.iter_mut().find(|s| s.index == step_index) {
                    step.state = LiveStepState::Skipped;
                }
            }
        });
    }

    fn mark_step_running(&self, job_id: &str, step_index: usize) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == job_id) {
                job.current_step = Some(step_index);
                if let Some(step) = job.steps.iter_mut().find(|s| s.index == step_index) {
                    step.state = LiveStepState::Running;
                }
            }
        });
    }

    fn mark_step_output(&self, job_id: &str, step_index: usize, tail: &str, truncated: bool) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == job_id) {
                if let Some(step) = job.steps.iter_mut().find(|s| s.index == step_index) {
                    step.output_tail = tail.to_owned();
                    step.truncated = truncated;
                }
            }
        });
    }

    fn mark_step_finished(&self, job_id: &str, step: &StepRunResult) {
        self.update(|p| {
            if let Some(job) = p.jobs.iter_mut().find(|j| j.job_id == job_id) {
                if let Some(st) = job.steps.iter_mut().find(|s| s.index == step.index) {
                    st.state = live_step_state(step.status);
                    st.exit_code = step.exit_code;
                    st.elapsed_ms = step.elapsed_ms;
                    st.output_tail = step.output.clone();
                    st.truncated = step.truncated;
                }
            }
        });
    }

    fn mark_run_finished(&self, passed: bool) {
        self.update(|p| {
            p.finished = true;
            p.passed = Some(passed);
        });
    }

    fn run_step_with_progress(
        &self,
        session: &mut dyn JobSession,
        job: &JobPlan,
        step: &StepPlan,
        remaining_timeout_secs: u64,
    ) -> StepOutcome {
        if self.sink.is_none() {
            return session.run_step(job, step, remaining_timeout_secs);
        }

        #[derive(Default)]
        struct RelayState {
            pending: Option<(String, bool)>,
            done: bool,
        }

        let relay = Arc::new((Mutex::new(RelayState::default()), Condvar::new()));
        let relay_cb = Arc::clone(&relay);
        session.set_step_output_callback(Some(Arc::new(move |tail, truncated| {
            let (lock, cvar) = &*relay_cb;
            if let Ok(mut guard) = lock.lock() {
                guard.pending = Some((tail.to_owned(), truncated));
                cvar.notify_one();
            }
        })));

        let outcome = std::thread::scope(|scope| {
            let relay_thread = Arc::clone(&relay);
            let job_id = job.id.as_str();
            let step_index = step.index;
            scope.spawn(move || {
                let (lock, cvar) = &*relay_thread;
                loop {
                    let next = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.pending.is_none() && !guard.done {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if let Some(chunk) = guard.pending.take() {
                            Some(chunk)
                        } else if guard.done {
                            None
                        } else {
                            continue;
                        }
                    };
                    match next {
                        Some((tail, truncated)) => {
                            self.mark_step_output(job_id, step_index, &tail, truncated);
                        }
                        None => break,
                    }
                }
            });

            let result = session.run_step(job, step, remaining_timeout_secs);
            session.set_step_output_callback(None);
            let (lock, cvar) = &*relay;
            if let Ok(mut guard) = lock.lock() {
                guard.done = true;
                cvar.notify_one();
            }
            result
        });

        outcome
    }
}

pub fn execute_workflow_plan_for_event(
    plan: &WorkflowPlan,
    req: &SnapshotRequest,
    scope: &str,
    event: &WorkflowEvent,
    options: &ExecOptions,
    runner: &dyn StepRunner,
) -> WorkflowRunResult {
    execute_workflow_plan_for_event_with_progress(plan, req, scope, event, options, runner, None)
}

pub fn execute_workflow_plan_for_event_with_progress(
    plan: &WorkflowPlan,
    req: &SnapshotRequest,
    scope: &str,
    event: &WorkflowEvent,
    options: &ExecOptions,
    runner: &dyn StepRunner,
    progress: Option<&dyn ProgressSink>,
) -> WorkflowRunResult {
    let workflow_start = Instant::now();
    let tracker = ProgressTracker::new(plan, req, scope, progress);
    let mut job_results = Vec::with_capacity(plan.jobs.len());

    let selected_set = match options.selected_jobs.as_deref() {
        Some(selected) => match validate_selected_jobs(plan, selected) {
            Ok(set) => Some(set),
            Err(refused_results) => {
                for jr in &refused_results {
                    tracker.apply_job_result(jr);
                }
                tracker.mark_run_finished(false);
                return WorkflowRunResult {
                    schema_version: WORKFLOW_RUN_SCHEMA_VERSION,
                    workflow_name: plan.name.clone(),
                    workflow_path: workflow_path_from_source(&plan.source),
                    workflow_sha256: plan.sha256.clone(),
                    revision: revision_from_plan(plan, req),
                    passed: false,
                    failure_kind: Some(FailureKind::Runner),
                    elapsed_ms: workflow_start.elapsed().as_millis() as u64,
                    artifacts: Vec::new(),
                    jobs: refused_results,
                };
            }
        },
        None => None,
    };

    // Provision a run-scoped temp artifact store if the caller did not pass --artifacts-dir,
    // so cross-job upload-artifact -> needs: -> download-artifact works out of the box.
    let _ephemeral_artifacts = if options.artifacts_dir.is_none() {
        tempfile::Builder::new()
            .prefix("priism-artifacts-")
            .tempdir()
            .ok()
    } else {
        None
    };
    let effective_options = if options.artifacts_dir.is_some() {
        options.clone()
    } else if let Some(ref tmp) = _ephemeral_artifacts {
        let mut opts = options.clone();
        opts.artifacts_dir = Some(tmp.path().to_path_buf());
        opts
    } else {
        options.clone()
    };

    let mut workflow_artifacts = Vec::new();

    match topo_sort_jobs(&plan.jobs) {
        Ok(order) => {
            let mut needs = Needs {
                run_id: unix_secs_now(),
                ..Needs::default()
            };
            let mut failed_matrix_groups: BTreeSet<String> = BTreeSet::new();
            for idx in order {
                let job = &plan.jobs[idx];
                if let Some(selected) = selected_set.as_ref() {
                    if !selected.contains(job.id.as_str()) {
                        needs.results.insert(job.id.clone(), "skipped".to_owned());
                        let skipped = make_skipped_job(job);
                        tracker.apply_job_result(&skipped);
                        job_results.push(skipped);
                        continue;
                    }
                }
                let fail_fast = job.strategy.as_ref().map_or(true, |s| s.fail_fast);
                if fail_fast {
                    if let Some(ref template_id) = job.template_job_id {
                        if failed_matrix_groups.contains(template_id) {
                            needs.results.insert(job.id.clone(), "skipped".to_owned());
                            let skipped = make_skipped_job(job);
                            tracker.apply_job_result(&skipped);
                            job_results.push(skipped);
                            continue;
                        }
                    }
                }
                let (will_run, _reason) = evaluate_job_condition(plan, job, event, &needs);
                let job_result = if will_run {
                    execute_single_job(
                        plan,
                        job,
                        req,
                        scope,
                        event,
                        &needs,
                        &effective_options,
                        runner,
                        &tracker,
                    )
                } else {
                    let skipped = make_skipped_job(job);
                    tracker.apply_job_result(&skipped);
                    skipped
                };
                if fail_fast
                    && matches!(
                        job_result.status,
                        JobStatus::Failed | JobStatus::RunnerError
                    )
                {
                    if let Some(ref template_id) = job.template_job_id {
                        failed_matrix_groups.insert(template_id.clone());
                    }
                }
                workflow_artifacts.extend(job_result.artifacts.iter().cloned());
                needs.results.insert(
                    job.id.clone(),
                    job_status_to_result(job_result.status).to_owned(),
                );
                needs
                    .outputs
                    .insert(job.id.clone(), job_result.outputs.clone());
                job_results.push(job_result);
            }
        }
        Err(err) => {
            for job in &plan.jobs {
                let err_job = make_job_runner_error(job, 0, err.clone(), Vec::new());
                tracker.apply_job_result(&err_job);
                job_results.push(err_job);
            }
        }
    }

    let failure_kind = if job_results
        .iter()
        .any(|j| j.failure_kind == Some(FailureKind::Runner))
    {
        Some(FailureKind::Runner)
    } else if job_results
        .iter()
        .any(|j| j.failure_kind == Some(FailureKind::Project))
    {
        Some(FailureKind::Project)
    } else {
        None
    };

    let passed = !job_results.is_empty()
        && failure_kind.is_none()
        && job_results
            .iter()
            .all(|j| matches!(j.status, JobStatus::Passed | JobStatus::Skipped));

    tracker.mark_run_finished(passed);

    WorkflowRunResult {
        schema_version: WORKFLOW_RUN_SCHEMA_VERSION,
        workflow_name: plan.name.clone(),
        workflow_path: workflow_path_from_source(&plan.source),
        workflow_sha256: plan.sha256.clone(),
        revision: revision_from_plan(plan, req),
        passed,
        failure_kind,
        elapsed_ms: workflow_start.elapsed().as_millis() as u64,
        artifacts: workflow_artifacts,
        jobs: job_results,
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_single_job(
    plan: &WorkflowPlan,
    job: &JobPlan,
    req: &SnapshotRequest,
    scope: &str,
    event: &WorkflowEvent,
    needs: &Needs,
    options: &ExecOptions,
    runner: &dyn StepRunner,
    tracker: &ProgressTracker<'_>,
) -> JobRunResult {
    let job_start = Instant::now();
    tracker.mark_job_running(&job.id);

    let effective_limits = options.limits.effective_for_job(job.timeout_minutes);
    if let Err(err) = effective_limits.validate() {
        let res = make_job_runner_error(
            job,
            job_start.elapsed().as_millis() as u64,
            format!("Invalid resource limits for job '{}': {err}", job.id),
            Vec::new(),
        );
        tracker.apply_job_result(&res);
        return res;
    }

    if !job.launchable {
        let res = make_job_runner_error(
            job,
            job_start.elapsed().as_millis() as u64,
            format!("Job '{}' is not launchable.", job.id),
            Vec::new(),
        );
        tracker.apply_job_result(&res);
        return res;
    }

    match options.host_registry.dispatch(job.runner.host_os) {
        HostDispatch::LocalNative => {}
        HostDispatch::RemoteAdapter(adapter_path) => {
            if !adapter_path.is_file() {
                let res = make_job_runner_error(
                    job,
                    job_start.elapsed().as_millis() as u64,
                    format!(
                        "Configured host adapter for '{}' was not found at '{}'.",
                        HostRegistry::os_key(job.runner.host_os),
                        adapter_path.display()
                    ),
                    Vec::new(),
                );
                tracker.apply_job_result(&res);
                return res;
            }
        }
        HostDispatch::MissingHost { required, local } => {
            let res = make_job_runner_error(
                job,
                job_start.elapsed().as_millis() as u64,
                format!(
                    "Required host OS '{}' is unavailable on this machine (local: '{}').",
                    HostRegistry::os_key(required),
                    HostRegistry::os_key(local),
                ),
                Vec::new(),
            );
            tracker.apply_job_result(&res);
            return res;
        }
    }

    let written = job;
    let mut ctx = build_expr_context(plan, job, event, needs, "success");
    let ready = render_job(job, &ctx);
    let mut plan = plan.clone();
    if let Some(slot) = plan.jobs.iter_mut().find(|j| j.id == ready.id) {
        *slot = ready.clone();
    }
    let mut job = ready;

    let mut session = match runner.open_job(&plan, &job, req, scope, &effective_limits, options) {
        Ok(s) => s,
        Err(err) => {
            let res = make_job_runner_error(
                &job,
                job_start.elapsed().as_millis() as u64,
                err,
                Vec::new(),
            );
            tracker.apply_job_result(&res);
            return res;
        }
    };

    let mut steps = Vec::with_capacity(job.steps.len());
    let mut job_status = JobStatus::Passed;
    let mut job_failure_kind = None;
    let mut failed = false;
    let mut timed_out = false;

    let (workspace, temp) = session.folders();
    ctx.set_github("workspace", workspace);
    ctx.runner_temp = temp;
    // Again, now that the job's folders are known.
    job.env = render_env(&written.env, &ctx);
    let github_env = github_env(&ctx);
    let plain_steps = job.steps.clone();

    for step in &plain_steps {
        if timed_out {
            tracker.mark_step_skipped(&job.id, step.index);
            steps.push(make_skipped_step(step));
            continue;
        }

        let current_status = if failed { "failure" } else { "success" };
        ctx.job_status = current_status.to_owned();
        ctx.env.clear();
        set_env(&mut ctx, &job.env);
        let mut env = job.env.clone();
        for name in &step.own_env {
            if let Some(value) = step.env.get(name) {
                env.insert(name.clone(), render(value, &ctx));
            }
        }
        set_env(&mut ctx, &env);
        let should_run = if let Some(cond_raw) = step.condition.as_deref() {
            match parse_condition_expr(cond_raw) {
                Ok(expr) => expr.evaluate(&ctx),
                Err(_) => false,
            }
        } else {
            !failed
        };

        if !should_run {
            remember_step(&mut ctx, step, "skipped", "skipped", BTreeMap::new());
            tracker.mark_step_skipped(&job.id, step.index);
            steps.push(make_skipped_step(step));
            continue;
        }

        let elapsed_secs = job_start.elapsed().as_secs();
        if elapsed_secs >= effective_limits.timeout_secs {
            let msg = format!(
                "Job '{}' exceeded its {}s timeout budget before starting step {}.",
                job.id,
                effective_limits.timeout_secs,
                step.index + 1
            );
            let (output, truncated) = truncate_output_tail(msg.as_bytes(), MAX_STEP_OUTPUT_BYTES);
            let step_result = StepRunResult {
                index: step.index,
                id: step.id.clone(),
                name: step.name.clone(),
                kind: step_kind_label(&step.kind).to_owned(),
                command: step_command_value(&step.kind),
                working_directory: step_working_directory(&step.kind),
                status: StepStatus::RunnerError,
                exit_code: None,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms: 0,
                output,
                truncated,
            };
            tracker.mark_step_finished(&job.id, &step_result);
            steps.push(step_result);
            job_status = JobStatus::RunnerError;
            job_failure_kind = Some(FailureKind::Runner);
            failed = true;
            timed_out = true;
            continue;
        }

        tracker.mark_step_running(&job.id, step.index);
        let remaining_timeout_secs = effective_limits.timeout_secs.saturating_sub(elapsed_secs);
        let rendered = render_step(step, &ctx);
        let mut ready = rendered.as_ref().unwrap_or(step).clone();
        ready.env = env;
        ready.env.extend(github_env.clone());
        let step = &ready;
        let mut updates = StepUpdates::default();
        let mut outcome = match (&rendered, &step.kind) {
            (Err(problem), _) => StepOutcome {
                status: StepStatus::RunnerError,
                exit_code: None,
                failure_kind: Some(FailureKind::Runner),
                elapsed_ms: 0,
                output: problem.clone(),
                truncated: false,
            },
            (_, StepKind::Cache(_)) => StepOutcome {
                status: StepStatus::Passed,
                exit_code: Some(0),
                failure_kind: None,
                elapsed_ms: 0,
                output: "Nothing was restored or saved. Priism Actions keeps no caches between jobs, so one job cannot leave something bad for the next.".to_owned(),
                truncated: false,
            },
            _ => tracker.run_step_with_progress(
                session.as_mut(),
                &job,
                step,
                remaining_timeout_secs,
            ),
        };
        if matches!(step.kind, StepKind::Run(_)) && outcome.status != StepStatus::RunnerError {
            match session.step_updates() {
                Ok(found) => updates = found,
                Err(problem) => {
                    outcome.status = StepStatus::Failed;
                    outcome.failure_kind = Some(FailureKind::Project);
                    outcome.output.push_str(&format!("\n{problem}\n"));
                }
            }
        }
        if !updates.summary.trim().is_empty() {
            outcome.output.push_str("\n--- Step summary ---\n");
            outcome.output.push_str(&updates.summary);
        }
        let forgiven = step.continue_on_error && outcome.status == StepStatus::Failed;
        if forgiven {
            outcome.output.push_str(
                "\nThis step failed, but the job carries on because of continue-on-error.\n",
            );
        }
        job.env.extend(updates.env);
        let ended = |passed| if passed { "success" } else { "failure" };
        let ok = outcome.status == StepStatus::Passed;
        remember_step(
            &mut ctx,
            step,
            ended(ok),
            ended(ok || forgiven),
            updates.outputs,
        );
        let (output, truncated) = if outcome.output.len() > MAX_STEP_OUTPUT_BYTES {
            let (t, _) = truncate_output_tail(outcome.output.as_bytes(), MAX_STEP_OUTPUT_BYTES);
            (t, true)
        } else {
            (outcome.output, outcome.truncated)
        };

        let failure_kind = match outcome.status {
            StepStatus::RunnerError => Some(FailureKind::Runner),
            StepStatus::Failed => Some(outcome.failure_kind.unwrap_or(FailureKind::Project)),
            StepStatus::Passed | StepStatus::Skipped => None,
        };

        let step_result = StepRunResult {
            index: step.index,
            id: step.id.clone(),
            name: step.name.clone(),
            kind: step_kind_label(&step.kind).to_owned(),
            command: step_command_value(&step.kind),
            working_directory: step_working_directory(&step.kind),
            status: outcome.status,
            exit_code: outcome.exit_code,
            failure_kind,
            elapsed_ms: outcome.elapsed_ms,
            output,
            truncated,
        };
        tracker.mark_step_finished(&job.id, &step_result);
        steps.push(step_result);

        match outcome.status {
            StepStatus::Passed | StepStatus::Skipped => {}
            StepStatus::Failed if forgiven => {}
            StepStatus::Failed => {
                if job_status != JobStatus::RunnerError {
                    job_status = JobStatus::Failed;
                    job_failure_kind = failure_kind;
                }
                failed = true;
            }
            StepStatus::RunnerError => {
                job_status = JobStatus::RunnerError;
                job_failure_kind = Some(FailureKind::Runner);
                failed = true;
            }
        }
    }

    ctx.env.clear();
    set_env(&mut ctx, &job.env);
    ctx.job_status = if failed { "failure" } else { "success" }.to_owned();
    let outputs = render_env(&job.outputs, &ctx);
    let resolved_tools = session.resolved_tools();
    let artifacts = session.artifacts();
    let elapsed_ms = job_start.elapsed().as_millis() as u64;
    tracker.mark_job_finished(&job.id, job_status, elapsed_ms);
    JobRunResult {
        job_id: job.id.clone(),
        job_name: job.name.clone(),
        outputs,
        status: job_status,
        failure_kind: job_failure_kind,
        elapsed_ms,
        resolved_tools,
        artifacts,
        steps,
    }
}

fn remember_step(
    ctx: &mut ExprContext,
    step: &StepPlan,
    outcome: &'static str,
    conclusion: &'static str,
    outputs: BTreeMap<String, String>,
) {
    if let Some(id) = &step.id {
        let state = StepState {
            outputs,
            outcome,
            conclusion,
        };
        ctx.steps.insert(id.to_ascii_lowercase(), state);
    }
}

pub fn format_run_json(result: &WorkflowRunResult) -> Result<String, String> {
    serde_json::to_string_pretty(result)
        .map_err(|e| format!("Failed to serialize workflow run result: {e}"))
}

pub fn format_run_text(result: &WorkflowRunResult) -> String {
    let mut out = String::new();
    let title = result
        .workflow_name
        .as_deref()
        .unwrap_or(&result.workflow_path);
    let outcome = if result.passed { "PASSED" } else { "FAILED" };
    out.push_str(&format!("Workflow: {title} ({outcome})\n"));
    out.push_str(&format!("Path: {}\n", result.workflow_path));
    out.push_str(&format!("Revision: {}\n", result.revision));
    if let Some(kind) = result.failure_kind {
        out.push_str(&format!("Failure kind: {:?}\n", kind));
    }
    out.push_str(&format!("Elapsed: {} ms\n", result.elapsed_ms));

    for job in &result.jobs {
        out.push('\n');
        let label = match &job.job_name {
            Some(name) if name != &job.job_id => format!("{} ({name})", job.job_id),
            _ => job.job_id.clone(),
        };
        out.push_str(&format!(
            "Job: {label} [{:?}] ({} ms)\n",
            job.status, job.elapsed_ms
        ));
        if let Some(kind) = job.failure_kind {
            out.push_str(&format!("  Failure kind: {:?}\n", kind));
        }
        if !job.resolved_tools.is_empty() {
            let tools: Vec<String> = job
                .resolved_tools
                .iter()
                .map(|t| format!("{:?} {} ({})", t.kind, t.resolved_version, t.requested))
                .collect();
            out.push_str(&format!("  Tools: {}\n", tools.join(", ")));
        }
        for artifact in &job.artifacts {
            let short_sha = &artifact.manifest_sha256[..artifact.manifest_sha256.len().min(12)];
            out.push_str(&format!(
                "  Artifact: {} ({} files, {} bytes, sha256={short_sha})\n",
                artifact.name,
                artifact.files.len(),
                artifact.total_bytes,
            ));
        }
        for step in &job.steps {
            let step_label = step
                .name
                .as_deref()
                .or(step.command.as_deref())
                .map(|s| s.lines().next().unwrap_or("").trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(&step.kind);
            let exit = step
                .exit_code
                .map(|c| format!("exit={c}"))
                .unwrap_or_else(|| "exit=-".to_owned());
            let trunc = if step.truncated { " [truncated]" } else { "" };
            out.push_str(&format!(
                "  Step {}: [{:?}] {step_label} ({}, {exit}, {} ms){trunc}\n",
                step.index + 1,
                step.status,
                step.kind,
                step.elapsed_ms
            ));
            if !step.output.is_empty() {
                for line in step.output.lines() {
                    out.push_str("    | ");
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::parser::parse_workflow_yaml;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;

    fn parse_fixture(yaml: &str) -> WorkflowPlan {
        parse_workflow_yaml(
            WorkflowSource::GitSnapshot {
                repo_path: "/tmp/fake-repo".to_owned(),
                revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        )
    }

    fn fake_req() -> SnapshotRequest {
        SnapshotRequest::GitCommit {
            repo_path: "/tmp/fake-repo".to_owned(),
            revision: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        }
    }

    fn default_opts() -> ExecOptions {
        ExecOptions {
            allow_network_prep: false,
            allow_unsandboxed: false,
            limits: ResourceLimits::workflow_default(),
            cache_root: PathBuf::from("/tmp/fake-cache"),
            selected_jobs: None,
            browser: BrowserProfileConfig::default(),
            artifacts_dir: None,
            host_registry: HostRegistry::with_local_os(HostOs::Linux, BTreeMap::new()),
        }
    }

    struct MockSession {
        outcomes: BTreeMap<usize, StepOutcome>,
        ran_steps: Rc<RefCell<Vec<(String, usize)>>>,
        job_id: String,
    }

    impl JobSession for MockSession {
        fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
            vec![ResolvedToolSummary {
                kind: ToolKind::Python,
                requested: "3.12".to_owned(),
                resolved_version: "3.12.15".to_owned(),
            }]
        }

        fn run_step(
            &mut self,
            _job: &JobPlan,
            step: &StepPlan,
            _remaining_timeout_secs: u64,
        ) -> StepOutcome {
            self.ran_steps
                .borrow_mut()
                .push((self.job_id.clone(), step.index));
            self.outcomes
                .get(&step.index)
                .cloned()
                .unwrap_or(StepOutcome {
                    status: StepStatus::Passed,
                    exit_code: Some(0),
                    failure_kind: None,
                    elapsed_ms: 5,
                    output: format!("ok step {}", step.index),
                    truncated: false,
                })
        }
    }

    struct MockRunner {
        open_errors: BTreeMap<String, String>,
        step_outcomes: BTreeMap<String, BTreeMap<usize, StepOutcome>>,
        ran_steps: Rc<RefCell<Vec<(String, usize)>>>,
    }

    impl StepRunner for MockRunner {
        fn open_job(
            &self,
            _plan: &WorkflowPlan,
            job: &JobPlan,
            _req: &SnapshotRequest,
            _scope: &str,
            _effective_limits: &ResourceLimits,
            _options: &ExecOptions,
        ) -> Result<Box<dyn JobSession>, String> {
            if let Some(err) = self.open_errors.get(&job.id) {
                return Err(err.clone());
            }
            Ok(Box::new(MockSession {
                outcomes: self.step_outcomes.get(&job.id).cloned().unwrap_or_default(),
                ran_steps: Rc::clone(&self.ran_steps),
                job_id: job.id.clone(),
            }))
        }
    }

    fn two_job_yaml() -> &'static str {
        r#"
name: CI
on: [push]
jobs:
  job_a:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - name: Step one
        run: echo one
      - name: Step two
        run: exit 7
      - name: Step three
        run: echo never
  job_b:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - run: echo ok
"#
    }

    #[test]
    fn mid_job_project_failure_skips_remaining_steps_and_keeps_sibling_job_passing() {
        let plan = parse_fixture(two_job_yaml());
        assert!(plan.launchable);

        let ran = Rc::new(RefCell::new(Vec::new()));
        let mut outcomes_a = BTreeMap::new();
        outcomes_a.insert(
            2,
            StepOutcome {
                status: StepStatus::Failed,
                exit_code: Some(7),
                failure_kind: Some(FailureKind::Project),
                elapsed_ms: 12,
                output: "boom".to_owned(),
                truncated: false,
            },
        );
        let mut step_outcomes = BTreeMap::new();
        step_outcomes.insert("job_a".to_owned(), outcomes_a);

        let runner = MockRunner {
            open_errors: BTreeMap::new(),
            step_outcomes,
            ran_steps: Rc::clone(&ran),
        };

        let result =
            execute_workflow_plan(&plan, &fake_req(), "test/repo", &default_opts(), &runner);
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Project));
        assert_eq!(result.jobs.len(), 2);

        let job_a = &result.jobs[0];
        assert_eq!(job_a.job_id, "job_a");
        assert_eq!(job_a.status, JobStatus::Failed);
        assert_eq!(job_a.failure_kind, Some(FailureKind::Project));
        assert_eq!(job_a.steps.len(), plan.jobs[0].steps.len());
        assert_eq!(job_a.steps[0].status, StepStatus::Passed);
        assert_eq!(job_a.steps[1].status, StepStatus::Passed);
        assert_eq!(job_a.steps[2].status, StepStatus::Failed);
        assert_eq!(job_a.steps[2].exit_code, Some(7));
        assert_eq!(job_a.steps[2].failure_kind, Some(FailureKind::Project));
        assert_eq!(job_a.steps[3].status, StepStatus::Skipped);
        assert_eq!(job_a.steps[3].exit_code, None);
        assert_eq!(job_a.steps[3].elapsed_ms, 0);

        let job_b = &result.jobs[1];
        assert_eq!(job_b.job_id, "job_b");
        assert_eq!(job_b.status, JobStatus::Passed);
        assert_eq!(job_b.failure_kind, None);
        assert!(job_b.steps.iter().all(|s| s.status == StepStatus::Passed));

        assert!(!ran.borrow().contains(&("job_a".to_owned(), 3)));
        assert!(ran.borrow().contains(&("job_b".to_owned(), 1)));

        let json = format_run_json(&result).unwrap();
        let roundtrip: WorkflowRunResult = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, result);

        let text = format_run_text(&result);
        assert!(text.contains("FAILED"));
        assert!(text.contains("job_a"));
        assert!(text.contains("job_b"));
        assert!(text.contains("exit=7"));
    }

    #[test]
    fn runner_error_is_never_conflated_with_project_failure() {
        let plan = parse_fixture(two_job_yaml());
        let ran = Rc::new(RefCell::new(Vec::new()));

        let mut open_errors = BTreeMap::new();
        open_errors.insert("job_a".to_owned(), "sandbox setup failed".to_owned());

        let mut outcomes_b = BTreeMap::new();
        outcomes_b.insert(
            1,
            StepOutcome {
                status: StepStatus::Failed,
                exit_code: Some(1),
                failure_kind: Some(FailureKind::Project),
                elapsed_ms: 9,
                output: "test failed".to_owned(),
                truncated: false,
            },
        );
        let mut step_outcomes = BTreeMap::new();
        step_outcomes.insert("job_b".to_owned(), outcomes_b);

        let runner = MockRunner {
            open_errors,
            step_outcomes,
            ran_steps: ran,
        };

        let result =
            execute_workflow_plan(&plan, &fake_req(), "test/repo", &default_opts(), &runner);
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Runner));

        assert_eq!(result.jobs[0].status, JobStatus::RunnerError);
        assert_eq!(result.jobs[0].failure_kind, Some(FailureKind::Runner));
        assert_eq!(result.jobs[0].steps.len(), plan.jobs[0].steps.len());
        assert_eq!(result.jobs[0].steps[0].status, StepStatus::RunnerError);
        assert_eq!(result.jobs[0].steps[1].status, StepStatus::Skipped);
        assert_eq!(result.jobs[0].steps[1].elapsed_ms, 0);

        assert_eq!(result.jobs[1].status, JobStatus::Failed);
        assert_eq!(result.jobs[1].failure_kind, Some(FailureKind::Project));
    }

    #[test]
    fn truncate_output_tail_preserves_end_errors() {
        let mut data = vec![b'a'; 40_000];
        let marker = b"\nFINAL_ERROR: line 42\n";
        data.extend_from_slice(marker);

        let (out, truncated) = truncate_output_tail(&data, MAX_STEP_OUTPUT_BYTES);
        assert!(truncated);
        assert!(out.len() <= MAX_STEP_OUTPUT_BYTES);
        assert!(out.starts_with("[output truncated:"));
        assert!(out.ends_with("FINAL_ERROR: line 42\n"));
    }

    #[test]
    fn canonical_step_label_matches_github_actions_format() {
        let plan = parse_fixture(two_job_yaml());
        assert_eq!(
            canonical_step_label(&plan.jobs[0].steps[0]),
            "Run actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81"
        );
        assert_eq!(canonical_step_label(&plan.jobs[0].steps[1]), "Step one");
        assert_eq!(canonical_step_label(&plan.jobs[1].steps[1]), "Run echo ok");
    }

    struct TrackingMockRunner {
        opened_jobs: Rc<RefCell<Vec<String>>>,
        ran_steps: Rc<RefCell<Vec<(String, usize)>>>,
        step_outcomes: BTreeMap<String, BTreeMap<usize, StepOutcome>>,
    }

    impl StepRunner for TrackingMockRunner {
        fn open_job(
            &self,
            _plan: &WorkflowPlan,
            job: &JobPlan,
            _req: &SnapshotRequest,
            _scope: &str,
            _effective_limits: &ResourceLimits,
            _options: &ExecOptions,
        ) -> Result<Box<dyn JobSession>, String> {
            self.opened_jobs.borrow_mut().push(job.id.clone());
            Ok(Box::new(MockSession {
                outcomes: self.step_outcomes.get(&job.id).cloned().unwrap_or_default(),
                ran_steps: Rc::clone(&self.ran_steps),
                job_id: job.id.clone(),
            }))
        }
    }

    #[test]
    fn dag_executes_in_topo_order_and_propagates_needs_results() {
        let yaml = r#"
name: DAG
on: [push]
jobs:
  deploy:
    runs-on: ubuntu-latest
    needs: [build]
    steps:
      - run: echo deploy
  report:
    runs-on: ubuntu-latest
    needs: [build, deploy]
    if: always()
    steps:
      - run: echo report
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo build
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes: BTreeMap::new(),
        };

        let result =
            execute_workflow_plan(&plan, &fake_req(), "test/repo", &default_opts(), &runner);
        assert!(result.passed);
        assert_eq!(result.failure_kind, None);
        assert_eq!(
            *opened.borrow(),
            vec!["build".to_owned(), "deploy".to_owned(), "report".to_owned()]
        );
        let ids: Vec<&str> = result.jobs.iter().map(|j| j.job_id.as_str()).collect();
        assert_eq!(ids, vec!["build", "deploy", "report"]);
        assert!(result.jobs.iter().all(|j| j.status == JobStatus::Passed));
    }

    #[test]
    fn skipped_upstream_skips_downstream_without_launching_sandbox() {
        let yaml = r#"
name: Recovery
on: [push]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: exit 1
  deploy:
    runs-on: ubuntu-latest
    needs: [build]
    steps:
      - run: echo deploy
  after_skip:
    runs-on: ubuntu-latest
    needs: [deploy]
    steps:
      - run: echo after_skip
  on_fail:
    runs-on: ubuntu-latest
    needs: [build]
    if: failure() && needs.build.result == 'failure'
    steps:
      - run: echo notify_failure
  cleanup:
    runs-on: ubuntu-latest
    needs: [build, deploy]
    if: always() && needs.deploy.result == 'skipped'
    steps:
      - run: echo cleanup
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let mut build_outcomes = BTreeMap::new();
        build_outcomes.insert(
            0,
            StepOutcome {
                status: StepStatus::Failed,
                exit_code: Some(1),
                failure_kind: Some(FailureKind::Project),
                elapsed_ms: 4,
                output: "compile failed".to_owned(),
                truncated: false,
            },
        );
        let mut step_outcomes = BTreeMap::new();
        step_outcomes.insert("build".to_owned(), build_outcomes);

        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes,
        };

        let result =
            execute_workflow_plan(&plan, &fake_req(), "test/repo", &default_opts(), &runner);
        assert!(!result.passed);
        assert_eq!(result.failure_kind, Some(FailureKind::Project));

        let by_id: BTreeMap<&str, &JobRunResult> =
            result.jobs.iter().map(|j| (j.job_id.as_str(), j)).collect();
        assert_eq!(by_id["build"].status, JobStatus::Failed);
        assert_eq!(by_id["deploy"].status, JobStatus::Skipped);
        assert_eq!(by_id["deploy"].steps[0].status, StepStatus::Skipped);
        assert_eq!(by_id["deploy"].steps[0].exit_code, None);
        assert_eq!(by_id["deploy"].steps[0].elapsed_ms, 0);
        assert_eq!(by_id["after_skip"].status, JobStatus::Skipped);
        assert_eq!(by_id["on_fail"].status, JobStatus::Passed);
        assert_eq!(by_id["cleanup"].status, JobStatus::Passed);

        assert!(!opened.borrow().contains(&"deploy".to_owned()));
        assert!(!opened.borrow().contains(&"after_skip".to_owned()));
        assert!(opened.borrow().contains(&"on_fail".to_owned()));
        assert!(opened.borrow().contains(&"cleanup".to_owned()));
    }

    #[test]
    fn step_conditions_run_failure_and_always_after_step_error() {
        let yaml = r#"
name: StepIf
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - name: prep
        run: echo prep
      - name: fail_here
        run: exit 3
      - name: ordinary
        run: echo skipped
      - name: explicit_success
        if: success()
        run: echo skipped2
      - name: on_failure
        if: failure()
        run: echo recovered
      - name: always_step
        if: always()
        run: echo cleanup
      - name: only_cancelled
        if: cancelled()
        run: echo never
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let mut outcomes = BTreeMap::new();
        outcomes.insert(
            1,
            StepOutcome {
                status: StepStatus::Failed,
                exit_code: Some(3),
                failure_kind: Some(FailureKind::Project),
                elapsed_ms: 8,
                output: "boom".to_owned(),
                truncated: false,
            },
        );
        let mut step_outcomes = BTreeMap::new();
        step_outcomes.insert("check".to_owned(), outcomes);

        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes,
        };

        let result =
            execute_workflow_plan(&plan, &fake_req(), "test/repo", &default_opts(), &runner);
        assert!(!result.passed);
        let job = &result.jobs[0];
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(job.failure_kind, Some(FailureKind::Project));
        let statuses: Vec<StepStatus> = job.steps.iter().map(|s| s.status).collect();
        assert_eq!(
            statuses,
            vec![
                StepStatus::Passed,
                StepStatus::Failed,
                StepStatus::Skipped,
                StepStatus::Skipped,
                StepStatus::Passed,
                StepStatus::Passed,
                StepStatus::Skipped,
            ]
        );
    }

    #[test]
    fn event_context_filters_jobs_by_event_name_and_inputs() {
        let yaml = r#"
name: Events
on:
  push:
  workflow_dispatch:
    inputs:
      target:
        description: target env
jobs:
  dispatch_prod:
    runs-on: ubuntu-latest
    if: github.event_name == 'workflow_dispatch' && inputs.target == 'prod'
    steps:
      - run: echo prod
  push_main:
    runs-on: ubuntu-latest
    if: github.event_name == 'push' && github.ref_name == 'main'
    steps:
      - run: echo main
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let mut dispatch_inputs = BTreeMap::new();
        dispatch_inputs.insert("target".to_owned(), "prod".to_owned());
        let dispatch_event = WorkflowEvent {
            delivery_id: "d1".to_owned(),
            event: EventKind::WorkflowDispatch,
            repository: "owner/repo".to_owned(),
            sha: "abc".to_owned(),
            ref_name: "refs/heads/release".to_owned(),
            inputs: dispatch_inputs,
            ..WorkflowEvent::default()
        };

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes: BTreeMap::new(),
        };

        let res1 = execute_workflow_plan_for_event(
            &plan,
            &fake_req(),
            "test/repo",
            &dispatch_event,
            &default_opts(),
            &runner,
        );
        assert!(res1.passed);
        assert_eq!(res1.jobs[0].status, JobStatus::Passed);
        assert_eq!(res1.jobs[1].status, JobStatus::Skipped);
        assert_eq!(*opened.borrow(), vec!["dispatch_prod".to_owned()]);

        let push_event = WorkflowEvent {
            delivery_id: "d2".to_owned(),
            event: EventKind::Push,
            repository: "owner/repo".to_owned(),
            sha: "def".to_owned(),
            ref_name: "refs/heads/main".to_owned(),
            ..WorkflowEvent::default()
        };
        opened.borrow_mut().clear();
        let res2 = execute_workflow_plan_for_event(
            &plan,
            &fake_req(),
            "test/repo",
            &push_event,
            &default_opts(),
            &runner,
        );
        assert!(res2.passed);
        assert_eq!(res2.jobs[0].status, JobStatus::Skipped);
        assert_eq!(res2.jobs[1].status, JobStatus::Passed);
        assert_eq!(*opened.borrow(), vec!["push_main".to_owned()]);
    }

    #[test]
    fn evaluate_event_job_decisions_propagates_skipped_needs() {
        let yaml = r#"
name: DryRun
on: [push]
jobs:
  gate:
    runs-on: ubuntu-latest
    if: github.ref_name == 'main'
    steps:
      - run: echo gate
  downstream:
    runs-on: ubuntu-latest
    needs: [gate]
    steps:
      - run: echo downstream
  always_job:
    runs-on: ubuntu-latest
    needs: [downstream]
    if: always()
    steps:
      - run: echo always
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let event = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/heads/feature".to_owned(),
            ..WorkflowEvent::default()
        };
        let decisions = evaluate_event_job_decisions(&plan, &event);
        assert_eq!(decisions.len(), 3);
        assert_eq!(decisions[0].job_id, "gate");
        assert!(!decisions[0].will_run);
        assert_eq!(decisions[1].job_id, "downstream");
        assert!(!decisions[1].will_run);
        assert_eq!(decisions[2].job_id, "always_job");
        assert!(decisions[2].will_run);
    }

    #[test]
    fn build_expr_context_preserves_pull_request_refs_and_other_full_refs() {
        let yaml = r#"
name: PrRef
on: [pull_request]
jobs:
  check_pr:
    runs-on: ubuntu-latest
    if: github.ref == 'refs/pull/7/merge' && startsWith(github.ref, 'refs/pull/') && github.ref_name == '7/merge'
    steps:
      - run: echo pr
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let pr_event = WorkflowEvent {
            event: EventKind::PullRequest,
            ref_name: "refs/pull/7/merge".to_owned(),
            ..WorkflowEvent::default()
        };
        let decisions = evaluate_event_job_decisions(&plan, &pr_event);
        assert_eq!(decisions.len(), 1);
        assert!(decisions[0].will_run, "reason: {}", decisions[0].reason);

        let ctx = build_expr_context(
            &plan,
            &plan.jobs[0],
            &pr_event,
            &Needs::default(),
            "success",
        );
        assert_eq!(
            ctx.github.get("ref").map(String::as_str),
            Some("refs/pull/7/merge")
        );
        assert_eq!(
            ctx.github.get("ref_name").map(String::as_str),
            Some("7/merge")
        );

        let other_ref_event = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/remotes/origin/main".to_owned(),
            ..WorkflowEvent::default()
        };
        let other_ctx = build_expr_context(
            &plan,
            &plan.jobs[0],
            &other_ref_event,
            &Needs::default(),
            "success",
        );
        assert_eq!(
            other_ctx.github.get("ref").map(String::as_str),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(
            other_ctx.github.get("ref_name").map(String::as_str),
            Some("refs/remotes/origin/main")
        );
    }

    #[test]
    fn independent_job_cannot_observe_unrelated_sibling_needs_result() {
        let yaml = r#"
name: NeedsIsolation
on: [push]
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: echo a
  b_no_needs:
    runs-on: ubuntu-latest
    if: needs.a.result == 'success'
    steps:
      - run: echo should not run
  c_with_needs:
    runs-on: ubuntu-latest
    needs: [a]
    if: needs.a.result == 'success'
    steps:
      - run: echo should run
"#;
        let plan = parse_fixture(yaml);
        assert!(plan.launchable, "{:?}", plan.diagnostics);

        let event = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/heads/main".to_owned(),
            ..WorkflowEvent::default()
        };
        let decisions = evaluate_event_job_decisions(&plan, &event);
        assert_eq!(decisions.len(), 3);
        assert_eq!(decisions[0].job_id, "a");
        assert!(decisions[0].will_run);
        assert_eq!(decisions[1].job_id, "b_no_needs");
        assert!(!decisions[1].will_run);
        assert_eq!(decisions[2].job_id, "c_with_needs");
        assert!(decisions[2].will_run);
    }

    #[test]
    fn selective_job_execution_runs_launchable_app_and_skips_blocked_deploy() {
        let yaml = r#"
name: MultiJob
on: push
concurrency:
  group: ci-${{ github.ref }}
  cancel-in-progress: true
jobs:
  app:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - run: echo check
  deploy:
    runs-on: ubuntu-latest
    needs: [app]
    env:
      TOKEN: ${{ secrets.DEPLOY_TOKEN }}
    steps:
      - run: echo publish
"#;
        let plan = parse_fixture(yaml);
        assert!(!plan.launchable);
        assert!(plan.jobs.iter().find(|j| j.id == "app").unwrap().launchable);
        assert!(
            !plan
                .jobs
                .iter()
                .find(|j| j.id == "deploy")
                .unwrap()
                .launchable
        );

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes: BTreeMap::new(),
        };

        let mut opts = default_opts();
        opts.selected_jobs = Some(vec!["app".to_owned()]);
        let res = execute_workflow_plan(&plan, &fake_req(), "test/repo", &opts, &runner);
        assert!(res.passed);
        assert_eq!(res.failure_kind, None);
        assert_eq!(*opened.borrow(), vec!["app".to_owned()]);

        let by_id: BTreeMap<&str, &JobRunResult> =
            res.jobs.iter().map(|j| (j.job_id.as_str(), j)).collect();
        assert_eq!(by_id["app"].status, JobStatus::Passed);
        assert_eq!(by_id["deploy"].status, JobStatus::Skipped);
        assert!(by_id["deploy"]
            .steps
            .iter()
            .all(|s| s.status == StepStatus::Skipped));
    }

    #[test]
    fn selective_job_execution_refuses_non_launchable_or_unknown_job_before_launch() {
        let yaml = r#"
name: MultiJob
on: push
jobs:
  app:
    runs-on: ubuntu-latest
    steps:
      - run: echo check
  deploy:
    runs-on: ubuntu-latest
    env:
      TOKEN: ${{ secrets.DEPLOY_TOKEN }}
    steps:
      - run: echo publish
"#;
        let plan = parse_fixture(yaml);

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes: BTreeMap::new(),
        };

        let mut opts = default_opts();
        opts.selected_jobs = Some(vec!["app".to_owned(), "deploy".to_owned()]);
        let blocked_res = execute_workflow_plan(&plan, &fake_req(), "test/repo", &opts, &runner);
        assert!(!blocked_res.passed);
        assert_eq!(blocked_res.failure_kind, Some(FailureKind::Runner));
        assert!(opened.borrow().is_empty(), "must refuse before launch");
        let by_id: BTreeMap<&str, &JobRunResult> = blocked_res
            .jobs
            .iter()
            .map(|j| (j.job_id.as_str(), j))
            .collect();
        assert_eq!(by_id["app"].status, JobStatus::Skipped);
        assert_eq!(by_id["deploy"].status, JobStatus::RunnerError);

        opts.selected_jobs = Some(vec!["app".to_owned(), "no_such_job".to_owned()]);
        let unknown_res = execute_workflow_plan(&plan, &fake_req(), "test/repo", &opts, &runner);
        assert!(!unknown_res.passed);
        assert_eq!(unknown_res.failure_kind, Some(FailureKind::Runner));
        assert!(opened.borrow().is_empty(), "must refuse before launch");
        assert!(unknown_res
            .jobs
            .iter()
            .any(|j| j.job_id == "no_such_job" && j.status == JobStatus::RunnerError));
    }

    #[test]
    fn three_os_matrix_all_pass_with_configured_adapters() {
        let dir = tempfile::tempdir().unwrap();
        let win_adapter = dir.path().join("win-adapter");
        let mac_adapter = dir.path().join("mac-adapter");
        std::fs::write(&win_adapter, "fake").unwrap();
        std::fs::write(&mac_adapter, "fake").unwrap();

        let yaml = r#"
name: CrossOsMatrix
on: push
jobs:
  build:
    strategy:
      fail-fast: false
      matrix:
        os: [ubuntu-latest, windows-latest, macos-latest]
    runs-on: ${{ matrix.os }}
    steps:
      - run: echo ok
"#;
        let plan = parse_fixture(yaml);
        assert_eq!(plan.jobs.len(), 3);

        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes: BTreeMap::new(),
        };

        let mut adapters = BTreeMap::new();
        adapters.insert("windows".to_owned(), win_adapter);
        adapters.insert("macos".to_owned(), mac_adapter);

        let mut opts = default_opts();
        opts.host_registry = HostRegistry::with_local_os(HostOs::Linux, adapters);

        let res = execute_workflow_plan(&plan, &fake_req(), "test/3os", &opts, &runner);
        assert!(
            res.passed,
            "expected 3-OS pass, got:\n{}",
            format_run_text(&res)
        );
        assert_eq!(opened.borrow().len(), 3);
        assert!(res.jobs.iter().all(|j| j.status == JobStatus::Passed));
    }

    #[test]
    fn three_os_matrix_missing_windows_and_macos_reports_honest_runner_error_while_linux_passes() {
        let yaml = r#"
name: CrossOsMissing
on: push
jobs:
  build:
    strategy:
      fail-fast: false
      matrix:
        os: [ubuntu-latest, windows-latest, macos-latest]
    runs-on: ${{ matrix.os }}
    steps:
      - run: echo step1
      - run: echo step2
"#;
        let plan = parse_fixture(yaml);
        let opened = Rc::new(RefCell::new(Vec::new()));
        let ran = Rc::new(RefCell::new(Vec::new()));
        let runner = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened),
            ran_steps: Rc::clone(&ran),
            step_outcomes: BTreeMap::new(),
        };

        let mut opts = default_opts();
        opts.host_registry = HostRegistry::with_local_os(HostOs::Linux, BTreeMap::new());

        let res = execute_workflow_plan(&plan, &fake_req(), "test/missing-host", &opts, &runner);
        assert!(!res.passed);
        assert_eq!(res.failure_kind, Some(FailureKind::Runner));
        assert_eq!(opened.borrow().len(), 1, "only Linux job should launch");

        let linux_job = res
            .jobs
            .iter()
            .find(|j| j.job_id.contains("ubuntu"))
            .unwrap();
        let win_job = res
            .jobs
            .iter()
            .find(|j| j.job_id.contains("windows"))
            .unwrap();
        let mac_job = res
            .jobs
            .iter()
            .find(|j| j.job_id.contains("macos"))
            .unwrap();

        assert_eq!(linux_job.status, JobStatus::Passed);
        for (label, job) in [("windows", win_job), ("macos", mac_job)] {
            assert_eq!(job.status, JobStatus::RunnerError);
            assert_eq!(job.failure_kind, Some(FailureKind::Runner));
            assert_eq!(job.steps[0].status, StepStatus::RunnerError);
            assert_eq!(
                job.steps[0].output,
                format!(
                    "Required host OS '{label}' is unavailable on this machine (local: 'linux')."
                )
            );
            assert_eq!(job.steps[1].status, StepStatus::Skipped);
        }
    }

    #[test]
    fn matrix_fail_fast_true_skips_remaining_siblings_and_false_runs_all() {
        let make_yaml = |fail_fast: bool| {
            format!(
                r#"
name: FailFast
on: push
jobs:
  check:
    strategy:
      fail-fast: {fail_fast}
      matrix:
        os: [ubuntu-latest, windows-latest, macos-latest]
    runs-on: ${{{{ matrix.os }}}}
    steps:
      - run: echo ok
"#
            )
        };

        let opened_ff = Rc::new(RefCell::new(Vec::new()));
        let ran_ff = Rc::new(RefCell::new(Vec::new()));
        let runner_ff = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened_ff),
            ran_steps: Rc::clone(&ran_ff),
            step_outcomes: BTreeMap::new(),
        };
        let mut opts = default_opts();
        opts.host_registry = HostRegistry::with_local_os(HostOs::Linux, BTreeMap::new());

        let plan_ff = parse_fixture(&make_yaml(true));
        let res_ff = execute_workflow_plan(&plan_ff, &fake_req(), "test/ff", &opts, &runner_ff);
        assert!(!res_ff.passed);
        assert_eq!(res_ff.failure_kind, Some(FailureKind::Runner));
        // Order from matrix is deterministic; once the first missing host fails, remaining unstarted sibling is Skipped.
        assert_eq!(
            res_ff
                .jobs
                .iter()
                .filter(|j| j.status == JobStatus::Skipped)
                .count(),
            1,
            "fail-fast: true must skip remaining unstarted sibling: {:?}",
            res_ff
                .jobs
                .iter()
                .map(|j| (&j.job_id, j.status))
                .collect::<Vec<_>>()
        );

        let opened_no_ff = Rc::new(RefCell::new(Vec::new()));
        let ran_no_ff = Rc::new(RefCell::new(Vec::new()));
        let runner_no_ff = TrackingMockRunner {
            opened_jobs: Rc::clone(&opened_no_ff),
            ran_steps: Rc::clone(&ran_no_ff),
            step_outcomes: BTreeMap::new(),
        };
        let plan_no_ff = parse_fixture(&make_yaml(false));
        let res_no_ff =
            execute_workflow_plan(&plan_no_ff, &fake_req(), "test/no-ff", &opts, &runner_no_ff);
        assert!(!res_no_ff.passed);
        assert_eq!(
            res_no_ff
                .jobs
                .iter()
                .filter(|j| j.status == JobStatus::Skipped)
                .count(),
            0,
            "fail-fast: false must run every sibling independently"
        );
        assert_eq!(
            res_no_ff
                .jobs
                .iter()
                .filter(|j| j.status == JobStatus::RunnerError)
                .count(),
            2
        );
        assert_eq!(
            res_no_ff
                .jobs
                .iter()
                .filter(|j| j.status == JobStatus::Passed)
                .count(),
            1
        );
    }

    #[test]
    fn format_run_text_includes_artifact_summary() {
        use crate::workflow::artifacts::ArtifactFileDigest;

        let record = ArtifactRecord {
            name: "dist-linux".to_owned(),
            job_id: "build".to_owned(),
            host_os: HostOs::Linux,
            files: vec![ArtifactFileDigest {
                relative_path: "dist/app".to_owned(),
                size_bytes: 42,
                sha256: "abcdef0123456789".to_owned(),
            }],
            total_bytes: 42,
            manifest_sha256: "1234567890abcdef1234567890abcdef".to_owned(),
        };
        let result = WorkflowRunResult {
            schema_version: WORKFLOW_RUN_SCHEMA_VERSION,
            workflow_name: Some("CI".to_owned()),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
            workflow_sha256: "0000".to_owned(),
            revision: "abcd".to_owned(),
            passed: true,
            failure_kind: None,
            elapsed_ms: 10,
            artifacts: vec![record.clone()],
            jobs: vec![JobRunResult {
                job_id: "build".to_owned(),
                job_name: Some("Build".to_owned()),
                outputs: BTreeMap::new(),
                status: JobStatus::Passed,
                failure_kind: None,
                elapsed_ms: 10,
                resolved_tools: Vec::new(),
                artifacts: vec![record],
                steps: Vec::new(),
            }],
        };

        let text = format_run_text(&result);
        assert!(text.contains("Artifact: dist-linux (1 files, 42 bytes, sha256=1234567890ab)"));
    }

    #[test]
    fn execute_with_progress_emits_ordered_states_and_live_output() {
        struct RecordingSink {
            snapshots: Mutex<Vec<ActiveRunProgress>>,
        }
        impl ProgressSink for RecordingSink {
            fn on_update(&self, snapshot: &ActiveRunProgress) {
                self.snapshots.lock().unwrap().push(snapshot.clone());
            }
        }
        struct LiveSession {
            cb: Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
        }
        impl JobSession for LiveSession {
            fn resolved_tools(&self) -> Vec<ResolvedToolSummary> {
                Vec::new()
            }
            fn set_step_output_callback(
                &mut self,
                cb: Option<Arc<dyn Fn(&str, bool) + Send + Sync>>,
            ) {
                self.cb = cb;
            }
            fn run_step(
                &mut self,
                _job: &JobPlan,
                step: &StepPlan,
                _remaining_timeout_secs: u64,
            ) -> StepOutcome {
                if let Some(cb) = &self.cb {
                    cb("streaming line\n", false);
                }
                if step.index == 1 {
                    StepOutcome {
                        status: StepStatus::Failed,
                        exit_code: Some(1),
                        failure_kind: Some(FailureKind::Project),
                        elapsed_ms: 5,
                        output: "streaming line\nboom".to_owned(),
                        truncated: false,
                    }
                } else {
                    StepOutcome {
                        status: StepStatus::Passed,
                        exit_code: Some(0),
                        failure_kind: None,
                        elapsed_ms: 3,
                        output: "streaming line\nok".to_owned(),
                        truncated: false,
                    }
                }
            }
        }
        struct LiveRunner;
        impl StepRunner for LiveRunner {
            fn open_job(
                &self,
                _plan: &WorkflowPlan,
                _job: &JobPlan,
                _req: &SnapshotRequest,
                _scope: &str,
                _effective_limits: &ResourceLimits,
                _options: &ExecOptions,
            ) -> Result<Box<dyn JobSession>, String> {
                Ok(Box::new(LiveSession { cb: None }))
            }
        }

        let yaml = "name: Progress CI\non: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - name: First\n        run: echo one\n      - name: Second\n        run: exit 1\n";
        let plan = parse_fixture(yaml);
        let sink = RecordingSink {
            snapshots: Mutex::new(Vec::new()),
        };
        let opts = default_opts();
        let event = WorkflowEvent {
            event: EventKind::Push,
            sha: "abc123".to_owned(),
            ..WorkflowEvent::default()
        };

        let result = execute_workflow_plan_for_event_with_progress(
            &plan,
            &fake_req(),
            "owner/repo",
            &event,
            &opts,
            &LiveRunner,
            Some(&sink),
        );
        assert!(!result.passed);

        let snapshots = sink.snapshots.lock().unwrap();
        assert!(!snapshots.is_empty());
        assert_eq!(snapshots[0].jobs[0].state, LiveJobState::Pending);
        assert_eq!(snapshots[0].jobs[0].steps[0].state, LiveStepState::Pending);

        let step0_states: Vec<LiveStepState> = snapshots
            .iter()
            .map(|s| s.jobs[0].steps[0].state)
            .collect();
        let mut step0_dedup = step0_states.clone();
        step0_dedup.dedup();
        assert_eq!(
            step0_dedup,
            vec![
                LiveStepState::Pending,
                LiveStepState::Running,
                LiveStepState::Passed
            ]
        );

        let step1_states: Vec<LiveStepState> = snapshots
            .iter()
            .map(|s| s.jobs[0].steps[1].state)
            .collect();
        let mut step1_dedup = step1_states;
        step1_dedup.dedup();
        assert_eq!(
            step1_dedup,
            vec![
                LiveStepState::Pending,
                LiveStepState::Running,
                LiveStepState::Failed
            ]
        );

        let last = snapshots.last().unwrap();
        assert!(last.finished);
        assert_eq!(last.passed, Some(false));
        assert_eq!(last.jobs[0].state, LiveJobState::Failed);

        // Round-trip JSON serialization matches schema expectations.
        let json = serde_json::to_string(last).unwrap();
        let decoded: ActiveRunProgress = serde_json::from_str(&json).unwrap();
        assert_eq!(&decoded, last);
    }
}
