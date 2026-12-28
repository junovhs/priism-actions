//! OS-independent workflow execution engine, structured step/job result schema,
//! and human/JSON formatters.

use crate::workflow::limits::ResourceLimits;
use crate::workflow::snapshot::SnapshotRequest;
use crate::workflow::toolchain::ToolKind;
use crate::workflow::{JobPlan, StepKind, StepPlan, WorkflowPlan, WorkflowSource};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Instant;

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub const WORKFLOW_RUN_SCHEMA_VERSION: u32 = 1;
#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub const MAX_STEP_OUTPUT_BYTES: usize = 32 * 1024;

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Failed,
    Skipped,
    RunnerError,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Passed,
    Failed,
    Skipped,
    RunnerError,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Project,
    Runner,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedToolSummary {
    pub kind: ToolKind,
    pub requested: String,
    pub resolved_version: String,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRunResult {
    pub job_id: String,
    pub job_name: Option<String>,
    pub status: JobStatus,
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    pub resolved_tools: Vec<ResolvedToolSummary>,
    pub steps: Vec<StepRunResult>,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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
    pub jobs: Vec<JobRunResult>,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOptions {
    pub allow_network_prep: bool,
    pub limits: ResourceLimits,
    pub cache_root: PathBuf,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepOutcome {
    pub status: StepStatus,
    pub exit_code: Option<i32>,
    pub failure_kind: Option<FailureKind>,
    pub elapsed_ms: u64,
    pub output: String,
    pub truncated: bool,
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub trait JobSession {
    fn resolved_tools(&self) -> Vec<ResolvedToolSummary>;

    fn run_step(
        &mut self,
        job: &JobPlan,
        step: &StepPlan,
        remaining_timeout_secs: u64,
    ) -> StepOutcome;
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub fn step_kind_label(kind: &StepKind) -> &'static str {
    match kind {
        StepKind::Checkout(_) => "checkout",
        StepKind::SetupPython(_) => "setup_python",
        StepKind::SetupNode(_) => "setup_node",
        StepKind::Run(_) => "run",
        StepKind::UnsupportedAction { .. } => "unsupported_action",
    }
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub fn step_command_value(kind: &StepKind) -> Option<String> {
    match kind {
        StepKind::Checkout(s) => Some(s.action.raw.clone()),
        StepKind::SetupPython(s) => Some(s.action.raw.clone()),
        StepKind::SetupNode(s) => Some(s.action.raw.clone()),
        StepKind::Run(s) => Some(s.command.clone()),
        StepKind::UnsupportedAction { uses, .. } => Some(uses.clone()),
    }
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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
        StepKind::UnsupportedAction { uses, .. } => format!("Run {uses}"),
    }
}

/// Truncates raw output to at most `max_bytes`, preserving the tail so compiler
/// and test failure messages at the end of a step remain visible.
#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
fn workflow_path_from_source(source: &WorkflowSource) -> String {
    match source {
        WorkflowSource::GitSnapshot { workflow_path, .. } => workflow_path.clone(),
        WorkflowSource::Archive { workflow_path, .. } => workflow_path.clone(),
        WorkflowSource::File { path } => path.clone(),
        WorkflowSource::Inline { workflow_path } => workflow_path.clone(),
    }
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
fn revision_from_plan(plan: &WorkflowPlan, req: &SnapshotRequest) -> String {
    match req {
        SnapshotRequest::GitCommit { revision, .. } => revision.clone(),
        _ => match &plan.source {
            WorkflowSource::GitSnapshot { revision, .. } => revision.clone(),
            _ => plan.sha256.clone(),
        },
    }
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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
        status: JobStatus::RunnerError,
        failure_kind: Some(FailureKind::Runner),
        elapsed_ms,
        resolved_tools,
        steps,
    }
}

/// Executes every job in `plan` independently through `runner`.
///
/// Semantics:
/// - Between jobs: each job gets its own disposable workspace and cache layout;
///   a failure in one job never skips or corrupts sibling jobs.
/// - Within one job: on the first failing step `k`, execution stops and steps
///   `k+1..N` are recorded as `StepStatus::Skipped` with `elapsed_ms: 0`.
/// - `FailureKind::Project` (step exited non-zero) is kept strictly distinct
///   from `FailureKind::Runner` (prep/checkout/sandbox/timeout/infra error).
#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub fn execute_workflow_plan(
    plan: &WorkflowPlan,
    req: &SnapshotRequest,
    scope: &str,
    options: &ExecOptions,
    runner: &dyn StepRunner,
) -> WorkflowRunResult {
    let workflow_start = Instant::now();
    let mut job_results = Vec::with_capacity(plan.jobs.len());

    for job in &plan.jobs {
        let job_result = execute_single_job(plan, job, req, scope, options, runner);
        job_results.push(job_result);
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

    WorkflowRunResult {
        schema_version: WORKFLOW_RUN_SCHEMA_VERSION,
        workflow_name: plan.name.clone(),
        workflow_path: workflow_path_from_source(&plan.source),
        workflow_sha256: plan.sha256.clone(),
        revision: revision_from_plan(plan, req),
        passed,
        failure_kind,
        elapsed_ms: workflow_start.elapsed().as_millis() as u64,
        jobs: job_results,
    }
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
fn execute_single_job(
    plan: &WorkflowPlan,
    job: &JobPlan,
    req: &SnapshotRequest,
    scope: &str,
    options: &ExecOptions,
    runner: &dyn StepRunner,
) -> JobRunResult {
    let job_start = Instant::now();

    let effective_limits = options.limits.effective_for_job(job.timeout_minutes);
    if let Err(err) = effective_limits.validate() {
        return make_job_runner_error(
            job,
            job_start.elapsed().as_millis() as u64,
            format!("Invalid resource limits for job '{}': {err}", job.id),
            Vec::new(),
        );
    }

    if !job.launchable {
        return make_job_runner_error(
            job,
            job_start.elapsed().as_millis() as u64,
            format!("Job '{}' is not launchable.", job.id),
            Vec::new(),
        );
    }

    let mut session = match runner.open_job(plan, job, req, scope, &effective_limits, options) {
        Ok(s) => s,
        Err(err) => {
            return make_job_runner_error(
                job,
                job_start.elapsed().as_millis() as u64,
                err,
                Vec::new(),
            );
        }
    };

    let mut steps = Vec::with_capacity(job.steps.len());
    let mut job_status = JobStatus::Passed;
    let mut job_failure_kind = None;
    let mut failed = false;

    for step in &job.steps {
        if failed {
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
                elapsed_ms: 0,
                output,
                truncated,
            });
            job_status = JobStatus::RunnerError;
            job_failure_kind = Some(FailureKind::Runner);
            failed = true;
            continue;
        }

        let remaining_timeout_secs = effective_limits.timeout_secs.saturating_sub(elapsed_secs);
        let outcome = session.run_step(job, step, remaining_timeout_secs);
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

        steps.push(StepRunResult {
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
        });

        match outcome.status {
            StepStatus::Passed | StepStatus::Skipped => {}
            StepStatus::Failed => {
                job_status = JobStatus::Failed;
                job_failure_kind = failure_kind;
                failed = true;
            }
            StepStatus::RunnerError => {
                job_status = JobStatus::RunnerError;
                job_failure_kind = Some(FailureKind::Runner);
                failed = true;
            }
        }
    }

    let resolved_tools = session.resolved_tools();
    JobRunResult {
        job_id: job.id.clone(),
        job_name: job.name.clone(),
        status: job_status,
        failure_kind: job_failure_kind,
        elapsed_ms: job_start.elapsed().as_millis() as u64,
        resolved_tools,
        steps,
    }
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
pub fn format_run_json(result: &WorkflowRunResult) -> Result<String, String> {
    serde_json::to_string_pretty(result)
        .map_err(|e| format!("Failed to serialize workflow run result: {e}"))
}

#[allow(dead_code)] // Deferred to ISS-17 Task 2/3.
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
            limits: ResourceLimits::workflow_default(),
            cache_root: PathBuf::from("/tmp/fake-cache"),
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
}
