//! OS-independent workflow parity comparison engine, recorded GitHub Actions
//! run schema, and reviewer-friendly text/JSON formatters.

use crate::workflow::exec::{
    FailureKind, JobRunResult, JobStatus, StepRunResult, StepStatus, WorkflowRunResult,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;

#[allow(dead_code)] // Wired in Task 2 CLI (--workflow-compare).
pub const PARITY_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedGhRun {
    pub database_id: u64,
    pub workflow_name: Option<String>,
    pub event: Option<String>,
    pub head_sha: String,
    pub head_branch: Option<String>,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<String>,
    pub updated_at: Option<String>,
    pub url: Option<String>,
    pub jobs: Vec<RecordedGhJob>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedGhJob {
    pub database_id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub url: Option<String>,
    pub steps: Vec<RecordedGhStep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedGhStep {
    pub number: u32,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceKind {
    RevisionMismatch,
    MissingLocalJob,
    MissingRecordedJob,
    MissingLocalStep,
    MissingRecordedStep,
    CommandMismatch,
    OutcomeMismatch,
    RunnerFailure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityDifference {
    pub kind: DifferenceKind,
    pub job_id: Option<String>,
    pub step_index: Option<usize>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepParity {
    pub step_index: Option<usize>,
    pub expected_label: String,
    pub local_status: Option<StepStatus>,
    pub local_exit_code: Option<i32>,
    pub local_failure_kind: Option<FailureKind>,
    pub local_elapsed_ms: Option<u64>,
    pub recorded_step_number: Option<u32>,
    pub recorded_step_name: Option<String>,
    pub recorded_conclusion: Option<String>,
    pub recorded_elapsed_ms: Option<u64>,
    pub outcome_matches: bool,
    pub label_matches: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobParity {
    pub job_id: String,
    pub job_name: String,
    pub local_status: Option<JobStatus>,
    pub local_failure_kind: Option<FailureKind>,
    pub local_elapsed_ms: Option<u64>,
    pub recorded_conclusion: Option<String>,
    pub recorded_elapsed_ms: Option<u64>,
    pub recorded_lifecycle_steps: Vec<String>,
    pub outcome_matches: bool,
    pub steps: Vec<StepParity>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParityReport {
    pub schema_version: u32,
    pub workflow_name: Option<String>,
    pub local_revision: String,
    pub recorded_revision: String,
    pub revision_matches: bool,
    pub recorded_run_id: u64,
    pub recorded_url: Option<String>,
    pub local_elapsed_ms: u64,
    pub recorded_elapsed_ms: Option<u64>,
    pub parity_passed: bool,
    pub jobs: Vec<JobParity>,
    pub differences: Vec<ParityDifference>,
}

#[allow(dead_code)] // Wired in Task 2 CLI (--workflow-compare).
pub fn parse_recorded_gh_run(bytes: &[u8]) -> Result<RecordedGhRun, String> {
    serde_json::from_slice(bytes)
        .map_err(|err| format!("Failed to parse recorded GitHub run JSON: {err}"))
}

/// Parses an RFC-3339 timestamp (UTC `Z` or `±HH:MM` offset, optional fractional
/// seconds) into Unix epoch milliseconds without external date crates.
#[allow(dead_code)] // Wired via compare_workflow_run in Task 2 CLI.
pub fn parse_rfc3339_ms(ts: &str) -> Option<u64> {
    let s = ts.trim();
    let bytes = s.as_bytes();
    // Minimum: "YYYY-MM-DDTHH:MM:SSZ" (20 bytes).
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year = parse_digits(&s[0..4])? as i64;
    let month = parse_digits(&s[5..7])? as u32;
    let day = parse_digits(&s[8..10])? as u32;
    let hour = parse_digits(&s[11..13])? as i64;
    let minute = parse_digits(&s[14..16])? as i64;
    let second = parse_digits(&s[17..19])? as i64;

    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &s[19..];
    let mut millis: i64 = 0;

    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if frac_end == 0 {
            return None;
        }
        let frac = &after_dot[..frac_end];
        let mut scale = 100i64;
        for b in frac.bytes().take(3) {
            millis += i64::from(b - b'0') * scale;
            scale /= 10;
        }
        rest = &after_dot[frac_end..];
    }

    let offset_secs: i64 = if rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1i64 } else { 1i64 };
        if rest.as_bytes()[3] != b':' {
            return None;
        }
        let off_h = parse_digits(&rest[1..3])? as i64;
        let off_m = parse_digits(&rest[4..6])? as i64;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    let total_ms = total_secs.checked_mul(1000)?.checked_add(millis)?;
    u64::try_from(total_ms).ok()
}

fn parse_digits(slice: &str) -> Option<u32> {
    if slice.is_empty() || !slice.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    slice.parse::<u32>().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days conversion (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

#[allow(dead_code)] // Wired via compare_workflow_run in Task 2 CLI.
pub fn elapsed_ms_between(started_at: Option<&str>, completed_at: Option<&str>) -> Option<u64> {
    let start = parse_rfc3339_ms(started_at?)?;
    let end = parse_rfc3339_ms(completed_at?)?;
    end.checked_sub(start)
}

/// Identifies GitHub Actions internal lifecycle bookend steps so they are
/// recorded separately rather than flagged as missing workflow YAML steps.
#[allow(dead_code)] // Wired via compare_workflow_run in Task 2 CLI.
pub fn is_github_lifecycle_step(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed == "Set up job"
        || trimmed == "Complete job"
        || trimmed.starts_with("Post Run ")
        || trimmed.starts_with("Post ")
}

/// Returns the canonical GitHub Actions step label for a recorded `StepRunResult`,
/// matching `workflow::exec::canonical_step_label`.
#[allow(dead_code)] // Wired via compare_workflow_run in Task 2 CLI.
pub fn canonical_step_run_label(step: &StepRunResult) -> String {
    if let Some(name) = step
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return name.to_owned();
    }
    if step.kind == "run" {
        let first_line = step
            .command
            .as_deref()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .trim();
        format!("Run {first_line}")
    } else {
        let target = step.command.as_deref().unwrap_or("").trim();
        format!("Run {target}")
    }
}

fn normalized_conclusion(conclusion: Option<&str>) -> Option<String> {
    conclusion
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
}

fn step_outcome_matches(local: StepStatus, recorded_conclusion: Option<&str>) -> bool {
    let rec = normalized_conclusion(recorded_conclusion);
    match (local, rec.as_deref()) {
        (StepStatus::Passed, Some("success")) => true,
        (StepStatus::Failed, Some("failure")) => true,
        (StepStatus::Skipped, Some("skipped")) => true,
        // Runner errors NEVER match a recorded GitHub outcome.
        (StepStatus::RunnerError, _) => false,
        _ => false,
    }
}

fn job_outcome_matches(local: JobStatus, recorded_conclusion: Option<&str>) -> bool {
    let rec = normalized_conclusion(recorded_conclusion);
    match (local, rec.as_deref()) {
        (JobStatus::Passed, Some("success")) => true,
        (JobStatus::Failed, Some("failure")) => true,
        (JobStatus::Skipped, Some("skipped")) => true,
        // Runner errors NEVER match a recorded GitHub outcome.
        (JobStatus::RunnerError, _) => false,
        _ => false,
    }
}

fn is_runner_failure_step(step: &StepRunResult) -> bool {
    step.status == StepStatus::RunnerError || step.failure_kind == Some(FailureKind::Runner)
}

fn is_runner_failure_job(job: &JobRunResult) -> bool {
    job.status == JobStatus::RunnerError || job.failure_kind == Some(FailureKind::Runner)
}

fn recorded_run_elapsed_ms(recorded: &RecordedGhRun) -> Option<u64> {
    if let Some(ms) = elapsed_ms_between(
        recorded.started_at.as_deref(),
        recorded.updated_at.as_deref(),
    ) {
        return Some(ms);
    }
    let min_start = recorded
        .jobs
        .iter()
        .filter_map(|j| parse_rfc3339_ms(j.started_at.as_deref()?))
        .min()?;
    let max_end = recorded
        .jobs
        .iter()
        .filter_map(|j| parse_rfc3339_ms(j.completed_at.as_deref()?))
        .max()?;
    max_end.checked_sub(min_start)
}

#[allow(dead_code)] // Wired in Task 2 CLI (--workflow-compare).
pub fn compare_workflow_run(local: &WorkflowRunResult, recorded: &RecordedGhRun) -> ParityReport {
    let mut differences = Vec::new();
    let revision_matches = local.revision == recorded.head_sha;
    if !revision_matches {
        differences.push(ParityDifference {
            kind: DifferenceKind::RevisionMismatch,
            job_id: None,
            step_index: None,
            message: format!(
                "Local revision '{}' does not match recorded head SHA '{}'.",
                local.revision, recorded.head_sha
            ),
        });
    }

    let mut matched_recorded_jobs = HashSet::new();
    let mut jobs_report = Vec::with_capacity(local.jobs.len());

    for local_job in &local.jobs {
        let local_job_name = local_job
            .job_name
            .as_deref()
            .unwrap_or(&local_job.job_id)
            .to_owned();

        let rec_match =
            recorded.jobs.iter().enumerate().find(|(idx, rj)| {
                !matched_recorded_jobs.contains(idx) && rj.name == local_job_name
            });

        let Some((rec_idx, rec_job)) = rec_match else {
            differences.push(ParityDifference {
                kind: DifferenceKind::MissingRecordedJob,
                job_id: Some(local_job.job_id.clone()),
                step_index: None,
                message: format!("Local job '{local_job_name}' has no matching recorded job."),
            });

            let mut step_runner_reported = false;
            let mut steps = Vec::with_capacity(local_job.steps.len());
            for local_step in &local_job.steps {
                if is_runner_failure_step(local_step) {
                    step_runner_reported = true;
                    differences.push(ParityDifference {
                        kind: DifferenceKind::RunnerFailure,
                        job_id: Some(local_job.job_id.clone()),
                        step_index: Some(local_step.index),
                        message: format!(
                            "Step {} ('{}') failed due to runner error.",
                            local_step.index + 1,
                            canonical_step_run_label(local_step)
                        ),
                    });
                }
                steps.push(StepParity {
                    step_index: Some(local_step.index),
                    expected_label: canonical_step_run_label(local_step),
                    local_status: Some(local_step.status),
                    local_exit_code: local_step.exit_code,
                    local_failure_kind: local_step.failure_kind,
                    local_elapsed_ms: Some(local_step.elapsed_ms),
                    recorded_step_number: None,
                    recorded_step_name: None,
                    recorded_conclusion: None,
                    recorded_elapsed_ms: None,
                    outcome_matches: false,
                    label_matches: false,
                });
            }
            if is_runner_failure_job(local_job) && !step_runner_reported {
                differences.push(ParityDifference {
                    kind: DifferenceKind::RunnerFailure,
                    job_id: Some(local_job.job_id.clone()),
                    step_index: None,
                    message: format!("Job '{local_job_name}' failed due to runner error."),
                });
            }

            jobs_report.push(JobParity {
                job_id: local_job.job_id.clone(),
                job_name: local_job_name,
                local_status: Some(local_job.status),
                local_failure_kind: local_job.failure_kind,
                local_elapsed_ms: Some(local_job.elapsed_ms),
                recorded_conclusion: None,
                recorded_elapsed_ms: None,
                recorded_lifecycle_steps: Vec::new(),
                outcome_matches: false,
                steps,
            });
            continue;
        };

        matched_recorded_jobs.insert(rec_idx);

        let mut recorded_lifecycle_steps = Vec::new();
        let mut recorded_user_steps = Vec::new();
        for rec_step in &rec_job.steps {
            if is_github_lifecycle_step(&rec_step.name) {
                recorded_lifecycle_steps.push(rec_step.name.clone());
            } else {
                recorded_user_steps.push(rec_step);
            }
        }

        let job_is_runner_error = is_runner_failure_job(local_job);
        let outcome_matches = if job_is_runner_error {
            false
        } else {
            job_outcome_matches(local_job.status, rec_job.conclusion.as_deref())
        };

        if !job_is_runner_error && !outcome_matches {
            differences.push(ParityDifference {
                kind: DifferenceKind::OutcomeMismatch,
                job_id: Some(local_job.job_id.clone()),
                step_index: None,
                message: format!(
                    "Job '{local_job_name}' outcome mismatch: local={:?}, recorded={}.",
                    local_job.status,
                    rec_job.conclusion.as_deref().unwrap_or("none")
                ),
            });
        }

        let max_steps = local_job.steps.len().max(recorded_user_steps.len());
        let mut step_parities = Vec::with_capacity(max_steps);
        let mut step_runner_reported = false;

        for idx in 0..max_steps {
            match (local_job.steps.get(idx), recorded_user_steps.get(idx)) {
                (Some(local_step), Some(rec_step)) => {
                    let expected_label = canonical_step_run_label(local_step);
                    let label_matches = expected_label == rec_step.name.trim();
                    if !label_matches {
                        differences.push(ParityDifference {
                            kind: DifferenceKind::CommandMismatch,
                            job_id: Some(local_job.job_id.clone()),
                            step_index: Some(local_step.index),
                            message: format!(
                                "Step {} label mismatch: local='{}', recorded='{}'.",
                                local_step.index + 1,
                                expected_label,
                                rec_step.name
                            ),
                        });
                    }

                    let step_is_runner_error = is_runner_failure_step(local_step);
                    let step_matches = if step_is_runner_error {
                        step_runner_reported = true;
                        differences.push(ParityDifference {
                            kind: DifferenceKind::RunnerFailure,
                            job_id: Some(local_job.job_id.clone()),
                            step_index: Some(local_step.index),
                            message: format!(
                                "Step {} ('{}') failed due to runner error (never matches recorded conclusion '{}').",
                                local_step.index + 1,
                                expected_label,
                                rec_step.conclusion.as_deref().unwrap_or("none")
                            ),
                        });
                        false
                    } else {
                        let matched =
                            step_outcome_matches(local_step.status, rec_step.conclusion.as_deref());
                        if !matched {
                            differences.push(ParityDifference {
                                kind: DifferenceKind::OutcomeMismatch,
                                job_id: Some(local_job.job_id.clone()),
                                step_index: Some(local_step.index),
                                message: format!(
                                    "Step {} ('{}') outcome mismatch: local={:?}, recorded={}.",
                                    local_step.index + 1,
                                    expected_label,
                                    local_step.status,
                                    rec_step.conclusion.as_deref().unwrap_or("none")
                                ),
                            });
                        }
                        matched
                    };

                    step_parities.push(StepParity {
                        step_index: Some(local_step.index),
                        expected_label,
                        local_status: Some(local_step.status),
                        local_exit_code: local_step.exit_code,
                        local_failure_kind: local_step.failure_kind,
                        local_elapsed_ms: Some(local_step.elapsed_ms),
                        recorded_step_number: Some(rec_step.number),
                        recorded_step_name: Some(rec_step.name.clone()),
                        recorded_conclusion: rec_step.conclusion.clone(),
                        recorded_elapsed_ms: elapsed_ms_between(
                            rec_step.started_at.as_deref(),
                            rec_step.completed_at.as_deref(),
                        ),
                        outcome_matches: step_matches,
                        label_matches,
                    });
                }
                (Some(local_step), None) => {
                    let expected_label = canonical_step_run_label(local_step);
                    differences.push(ParityDifference {
                        kind: DifferenceKind::MissingRecordedStep,
                        job_id: Some(local_job.job_id.clone()),
                        step_index: Some(local_step.index),
                        message: format!(
                            "Local step {} ('{}') has no matching recorded step in job '{local_job_name}'.",
                            local_step.index + 1,
                            expected_label
                        ),
                    });
                    if is_runner_failure_step(local_step) {
                        step_runner_reported = true;
                        differences.push(ParityDifference {
                            kind: DifferenceKind::RunnerFailure,
                            job_id: Some(local_job.job_id.clone()),
                            step_index: Some(local_step.index),
                            message: format!(
                                "Step {} ('{}') failed due to runner error.",
                                local_step.index + 1,
                                expected_label
                            ),
                        });
                    }
                    step_parities.push(StepParity {
                        step_index: Some(local_step.index),
                        expected_label,
                        local_status: Some(local_step.status),
                        local_exit_code: local_step.exit_code,
                        local_failure_kind: local_step.failure_kind,
                        local_elapsed_ms: Some(local_step.elapsed_ms),
                        recorded_step_number: None,
                        recorded_step_name: None,
                        recorded_conclusion: None,
                        recorded_elapsed_ms: None,
                        outcome_matches: false,
                        label_matches: false,
                    });
                }
                (None, Some(rec_step)) => {
                    differences.push(ParityDifference {
                        kind: DifferenceKind::MissingLocalStep,
                        job_id: Some(local_job.job_id.clone()),
                        step_index: None,
                        message: format!(
                            "Recorded step {} ('{}') in job '{local_job_name}' has no matching local step.",
                            rec_step.number, rec_step.name
                        ),
                    });
                    step_parities.push(StepParity {
                        step_index: None,
                        expected_label: rec_step.name.clone(),
                        local_status: None,
                        local_exit_code: None,
                        local_failure_kind: None,
                        local_elapsed_ms: None,
                        recorded_step_number: Some(rec_step.number),
                        recorded_step_name: Some(rec_step.name.clone()),
                        recorded_conclusion: rec_step.conclusion.clone(),
                        recorded_elapsed_ms: elapsed_ms_between(
                            rec_step.started_at.as_deref(),
                            rec_step.completed_at.as_deref(),
                        ),
                        outcome_matches: false,
                        label_matches: false,
                    });
                }
                (None, None) => unreachable!(),
            }
        }

        if job_is_runner_error && !step_runner_reported {
            differences.push(ParityDifference {
                kind: DifferenceKind::RunnerFailure,
                job_id: Some(local_job.job_id.clone()),
                step_index: None,
                message: format!(
                    "Job '{local_job_name}' failed due to runner error (never matches recorded conclusion '{}').",
                    rec_job.conclusion.as_deref().unwrap_or("none")
                ),
            });
        }

        jobs_report.push(JobParity {
            job_id: local_job.job_id.clone(),
            job_name: local_job_name,
            local_status: Some(local_job.status),
            local_failure_kind: local_job.failure_kind,
            local_elapsed_ms: Some(local_job.elapsed_ms),
            recorded_conclusion: rec_job.conclusion.clone(),
            recorded_elapsed_ms: elapsed_ms_between(
                rec_job.started_at.as_deref(),
                rec_job.completed_at.as_deref(),
            ),
            recorded_lifecycle_steps,
            outcome_matches,
            steps: step_parities,
        });
    }

    for (idx, rec_job) in recorded.jobs.iter().enumerate() {
        if matched_recorded_jobs.contains(&idx) {
            continue;
        }
        differences.push(ParityDifference {
            kind: DifferenceKind::MissingLocalJob,
            job_id: Some(rec_job.name.clone()),
            step_index: None,
            message: format!("Recorded job '{}' has no matching local job.", rec_job.name),
        });

        let mut recorded_lifecycle_steps = Vec::new();
        let mut steps = Vec::new();
        for rec_step in &rec_job.steps {
            if is_github_lifecycle_step(&rec_step.name) {
                recorded_lifecycle_steps.push(rec_step.name.clone());
            } else {
                steps.push(StepParity {
                    step_index: None,
                    expected_label: rec_step.name.clone(),
                    local_status: None,
                    local_exit_code: None,
                    local_failure_kind: None,
                    local_elapsed_ms: None,
                    recorded_step_number: Some(rec_step.number),
                    recorded_step_name: Some(rec_step.name.clone()),
                    recorded_conclusion: rec_step.conclusion.clone(),
                    recorded_elapsed_ms: elapsed_ms_between(
                        rec_step.started_at.as_deref(),
                        rec_step.completed_at.as_deref(),
                    ),
                    outcome_matches: false,
                    label_matches: false,
                });
            }
        }

        jobs_report.push(JobParity {
            job_id: rec_job.name.clone(),
            job_name: rec_job.name.clone(),
            local_status: None,
            local_failure_kind: None,
            local_elapsed_ms: None,
            recorded_conclusion: rec_job.conclusion.clone(),
            recorded_elapsed_ms: elapsed_ms_between(
                rec_job.started_at.as_deref(),
                rec_job.completed_at.as_deref(),
            ),
            recorded_lifecycle_steps,
            outcome_matches: false,
            steps,
        });
    }

    let parity_passed = differences.is_empty();
    let recorded_elapsed_ms = recorded_run_elapsed_ms(recorded);

    ParityReport {
        schema_version: PARITY_SCHEMA_VERSION,
        workflow_name: local
            .workflow_name
            .clone()
            .or_else(|| recorded.workflow_name.clone()),
        local_revision: local.revision.clone(),
        recorded_revision: recorded.head_sha.clone(),
        revision_matches,
        recorded_run_id: recorded.database_id,
        recorded_url: recorded.url.clone(),
        local_elapsed_ms: local.elapsed_ms,
        recorded_elapsed_ms,
        parity_passed,
        jobs: jobs_report,
        differences,
    }
}

fn fmt_opt_ms(ms: Option<u64>) -> String {
    match ms {
        Some(v) => format!("{v}ms"),
        None => "-".to_owned(),
    }
}

fn fmt_step_status(status: Option<StepStatus>) -> &'static str {
    match status {
        Some(StepStatus::Passed) => "passed",
        Some(StepStatus::Failed) => "failed",
        Some(StepStatus::Skipped) => "skipped",
        Some(StepStatus::RunnerError) => "runner_error",
        None => "missing",
    }
}

fn fmt_job_status(status: Option<JobStatus>) -> &'static str {
    match status {
        Some(JobStatus::Passed) => "passed",
        Some(JobStatus::Failed) => "failed",
        Some(JobStatus::Skipped) => "skipped",
        Some(JobStatus::RunnerError) => "runner_error",
        None => "missing",
    }
}

fn fmt_failure_kind(kind: Option<FailureKind>) -> &'static str {
    match kind {
        Some(FailureKind::Project) => "project",
        Some(FailureKind::Runner) => "runner",
        None => "-",
    }
}

#[allow(dead_code)] // Wired in Task 2 CLI (--workflow-compare).
pub fn format_parity_text(report: &ParityReport) -> String {
    let mut out = String::new();
    let verdict = if report.parity_passed { "PASS" } else { "DIFF" };
    let wf = report.workflow_name.as_deref().unwrap_or("(unnamed)");
    let _ = writeln!(out, "Parity Report: {verdict} — {wf}");
    let _ = writeln!(
        out,
        "Revision: local={} recorded={} ({})",
        report.local_revision,
        report.recorded_revision,
        if report.revision_matches {
            "match"
        } else {
            "MISMATCH"
        }
    );
    let _ = write!(out, "Recorded Run: {}", report.recorded_run_id);
    if let Some(url) = &report.recorded_url {
        let _ = write!(out, " ({url})");
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Elapsed: local={}ms recorded={}",
        report.local_elapsed_ms,
        fmt_opt_ms(report.recorded_elapsed_ms)
    );

    for job in &report.jobs {
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "Job '{}' [id={}]: local={} (kind={}, {}) | recorded={} ({}) | {}",
            job.job_name,
            job.job_id,
            fmt_job_status(job.local_status),
            fmt_failure_kind(job.local_failure_kind),
            fmt_opt_ms(job.local_elapsed_ms),
            job.recorded_conclusion.as_deref().unwrap_or("missing"),
            fmt_opt_ms(job.recorded_elapsed_ms),
            if job.outcome_matches { "OK" } else { "DIFF" }
        );
        if !job.recorded_lifecycle_steps.is_empty() {
            let _ = writeln!(
                out,
                "  Lifecycle steps: {}",
                job.recorded_lifecycle_steps.join(", ")
            );
        }
        for step in &job.steps {
            let idx = step
                .step_index
                .map(|i| format!("#{}", i + 1))
                .unwrap_or_else(|| "#-".to_owned());
            let rec_num = step
                .recorded_step_number
                .map(|n| format!("gh#{n}"))
                .unwrap_or_else(|| "gh#-".to_owned());
            let exit = step
                .local_exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "-".to_owned());
            let flag = if step.outcome_matches && step.label_matches {
                "OK"
            } else {
                "DIFF"
            };
            let _ = writeln!(
                out,
                "  {idx} <-> {rec_num} [{flag}] {} | local={} (exit={exit}, kind={}, {}) | recorded={} ({})",
                step.expected_label,
                fmt_step_status(step.local_status),
                fmt_failure_kind(step.local_failure_kind),
                fmt_opt_ms(step.local_elapsed_ms),
                step.recorded_conclusion.as_deref().unwrap_or("missing"),
                fmt_opt_ms(step.recorded_elapsed_ms)
            );
        }
    }

    if !report.differences.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "Differences ({}):", report.differences.len());
        for diff in &report.differences {
            let scope = match (&diff.job_id, diff.step_index) {
                (Some(job), Some(idx)) => format!(" [{job} step #{}]", idx + 1),
                (Some(job), None) => format!(" [{job}]"),
                (None, _) => String::new(),
            };
            let _ = writeln!(out, "  - {:?}{scope}: {}", diff.kind, diff.message);
        }
    }

    out
}

#[allow(dead_code)] // Wired in Task 2 CLI (--workflow-compare).
pub fn format_parity_json(report: &ParityReport) -> Result<String, String> {
    serde_json::to_string_pretty(report)
        .map_err(|err| format!("Failed to serialize parity report JSON: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::exec::WORKFLOW_RUN_SCHEMA_VERSION;

    fn make_step(
        index: usize,
        name: Option<&str>,
        kind: &str,
        command: Option<&str>,
        status: StepStatus,
        exit_code: Option<i32>,
        failure_kind: Option<FailureKind>,
        elapsed_ms: u64,
    ) -> StepRunResult {
        StepRunResult {
            index,
            id: None,
            name: name.map(str::to_owned),
            kind: kind.to_owned(),
            command: command.map(str::to_owned),
            working_directory: None,
            status,
            exit_code,
            failure_kind,
            elapsed_ms,
            output: String::new(),
            truncated: false,
        }
    }

    fn make_job(
        job_id: &str,
        job_name: Option<&str>,
        status: JobStatus,
        failure_kind: Option<FailureKind>,
        elapsed_ms: u64,
        steps: Vec<StepRunResult>,
    ) -> JobRunResult {
        JobRunResult {
            job_id: job_id.to_owned(),
            job_name: job_name.map(str::to_owned),
            status,
            failure_kind,
            elapsed_ms,
            resolved_tools: Vec::new(),
            steps,
        }
    }

    fn make_local_run(revision: &str, jobs: Vec<JobRunResult>) -> WorkflowRunResult {
        let failure_kind = if jobs
            .iter()
            .any(|j| j.failure_kind == Some(FailureKind::Runner))
        {
            Some(FailureKind::Runner)
        } else if jobs
            .iter()
            .any(|j| j.failure_kind == Some(FailureKind::Project))
        {
            Some(FailureKind::Project)
        } else {
            None
        };
        let passed = failure_kind.is_none()
            && jobs
                .iter()
                .all(|j| matches!(j.status, JobStatus::Passed | JobStatus::Skipped));
        let elapsed_ms = jobs.iter().map(|j| j.elapsed_ms).sum();
        WorkflowRunResult {
            schema_version: WORKFLOW_RUN_SCHEMA_VERSION,
            workflow_name: Some("CI".to_owned()),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
            workflow_sha256: "deadbeef".to_owned(),
            revision: revision.to_owned(),
            passed,
            failure_kind,
            elapsed_ms,
            jobs,
        }
    }

    fn make_rec_step(
        number: u32,
        name: &str,
        conclusion: Option<&str>,
        started_at: Option<&str>,
        completed_at: Option<&str>,
    ) -> RecordedGhStep {
        RecordedGhStep {
            number,
            name: name.to_owned(),
            status: "completed".to_owned(),
            conclusion: conclusion.map(str::to_owned),
            started_at: started_at.map(str::to_owned),
            completed_at: completed_at.map(str::to_owned),
        }
    }

    #[test]
    fn parse_rfc3339_ms_handles_utc_fractional_and_offsets() {
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_ms("1970-01-01T00:00:01.250Z"), Some(1250));
        assert_eq!(
            parse_rfc3339_ms("2026-12-19T05:37:06Z"),
            Some(1797658626000)
        );
        // Offset +02:00 is 2 hours ahead of UTC, so UTC is 2 hours earlier.
        assert_eq!(
            parse_rfc3339_ms("1970-01-01T02:00:00+02:00"),
            parse_rfc3339_ms("1970-01-01T00:00:00Z")
        );
        // Leap day valid in 2024, invalid in 2025.
        assert!(parse_rfc3339_ms("2024-02-29T12:00:00Z").is_some());
        assert!(parse_rfc3339_ms("2025-02-29T12:00:00Z").is_none());
        assert!(parse_rfc3339_ms("not-a-timestamp").is_none());
        assert_eq!(
            elapsed_ms_between(Some("2026-12-19T05:37:06Z"), Some("2026-12-19T05:37:19Z")),
            Some(13_000)
        );
        assert_eq!(
            elapsed_ms_between(Some("2026-12-19T05:37:19Z"), Some("2026-12-19T05:37:06Z")),
            None
        );
    }

    #[test]
    fn lifecycle_step_detection_separates_bookends() {
        assert!(is_github_lifecycle_step("Set up job"));
        assert!(is_github_lifecycle_step("Complete job"));
        assert!(is_github_lifecycle_step("Post Run actions/checkout@abc123"));
        assert!(is_github_lifecycle_step("Post Checkout"));
        assert!(!is_github_lifecycle_step("Run actions/checkout@abc123"));
        assert!(!is_github_lifecycle_step("Run pytest -q"));
        assert!(!is_github_lifecycle_step("Post-process artifacts"));
    }

    #[test]
    fn parse_recorded_gh_run_deserializes_camel_case_json() {
        let json = br#"{
            "databaseId": 1001,
            "workflowName": "CI",
            "event": "push",
            "headSha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "headBranch": "main",
            "status": "completed",
            "conclusion": "success",
            "startedAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:30Z",
            "url": "https://example.invalid/runs/1001",
            "jobs": [
                {
                    "databaseId": 2001,
                    "name": "build",
                    "status": "completed",
                    "conclusion": "success",
                    "startedAt": "2026-01-01T00:00:02Z",
                    "completedAt": "2026-01-01T00:00:25Z",
                    "url": "https://example.invalid/jobs/2001",
                    "steps": [
                        {
                            "number": 1,
                            "name": "Set up job",
                            "status": "completed",
                            "conclusion": "success",
                            "startedAt": "2026-01-01T00:00:02Z",
                            "completedAt": "2026-01-01T00:00:03Z"
                        }
                    ]
                }
            ]
        }"#;
        let run = parse_recorded_gh_run(json).expect("valid recorded run json");
        assert_eq!(run.database_id, 1001);
        assert_eq!(run.head_sha, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(run.jobs.len(), 1);
        assert_eq!(run.jobs[0].database_id, 2001);
        assert_eq!(run.jobs[0].steps[0].name, "Set up job");
    }

    #[test]
    fn compare_matches_out_of_order_jobs_and_separates_lifecycle_steps() {
        let sha = "1111111111111111111111111111111111111111";
        let local = make_local_run(
            sha,
            vec![
                make_job(
                    "verify",
                    Some("verify"),
                    JobStatus::Passed,
                    None,
                    1200,
                    vec![
                        make_step(
                            0,
                            None,
                            "checkout",
                            Some("actions/checkout@v4"),
                            StepStatus::Passed,
                            Some(0),
                            None,
                            100,
                        ),
                        make_step(
                            1,
                            None,
                            "run",
                            Some("pytest -q\necho done"),
                            StepStatus::Passed,
                            Some(0),
                            None,
                            1100,
                        ),
                    ],
                ),
                make_job(
                    "site",
                    Some("site"),
                    JobStatus::Passed,
                    None,
                    800,
                    vec![make_step(
                        0,
                        Some("Build site"),
                        "run",
                        Some("npm run build"),
                        StepStatus::Passed,
                        Some(0),
                        None,
                        800,
                    )],
                ),
            ],
        );

        // Recorded GH jobs are intentionally reversed: [site, verify].
        let recorded = RecordedGhRun {
            database_id: 42,
            workflow_name: Some("CI".to_owned()),
            event: Some("push".to_owned()),
            head_sha: sha.to_owned(),
            head_branch: Some("main".to_owned()),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: Some("2026-02-01T10:00:00Z".to_owned()),
            updated_at: Some("2026-02-01T10:00:20Z".to_owned()),
            url: Some("https://example.invalid/runs/42".to_owned()),
            jobs: vec![
                RecordedGhJob {
                    database_id: 102,
                    name: "site".to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("success".to_owned()),
                    started_at: Some("2026-02-01T10:00:01Z".to_owned()),
                    completed_at: Some("2026-02-01T10:00:09Z".to_owned()),
                    url: None,
                    steps: vec![
                        make_rec_step(
                            1,
                            "Set up job",
                            Some("success"),
                            Some("2026-02-01T10:00:01Z"),
                            Some("2026-02-01T10:00:02Z"),
                        ),
                        make_rec_step(
                            2,
                            "Build site",
                            Some("success"),
                            Some("2026-02-01T10:00:02Z"),
                            Some("2026-02-01T10:00:08Z"),
                        ),
                        make_rec_step(
                            3,
                            "Complete job",
                            Some("success"),
                            Some("2026-02-01T10:00:08Z"),
                            Some("2026-02-01T10:00:09Z"),
                        ),
                    ],
                },
                RecordedGhJob {
                    database_id: 101,
                    name: "verify".to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("success".to_owned()),
                    started_at: Some("2026-02-01T10:00:01Z".to_owned()),
                    completed_at: Some("2026-02-01T10:00:20Z".to_owned()),
                    url: None,
                    steps: vec![
                        make_rec_step(1, "Set up job", Some("success"), None, None),
                        make_rec_step(2, "Run actions/checkout@v4", Some("success"), None, None),
                        make_rec_step(
                            3,
                            "Run pytest -q",
                            Some("success"),
                            Some("2026-02-01T10:00:05Z"),
                            Some("2026-02-01T10:00:18Z"),
                        ),
                        make_rec_step(
                            4,
                            "Post Run actions/checkout@v4",
                            Some("success"),
                            None,
                            None,
                        ),
                        make_rec_step(5, "Complete job", Some("success"), None, None),
                    ],
                },
            ],
        };

        let report = compare_workflow_run(&local, &recorded);
        assert!(report.parity_passed, "diffs: {:?}", report.differences);
        assert!(report.revision_matches);
        assert_eq!(report.recorded_elapsed_ms, Some(20_000));
        // Local YAML order preserved: verify then site.
        assert_eq!(report.jobs[0].job_id, "verify");
        assert_eq!(report.jobs[1].job_id, "site");
        assert_eq!(
            report.jobs[0].recorded_lifecycle_steps,
            vec!["Set up job", "Post Run actions/checkout@v4", "Complete job"]
        );
        assert_eq!(
            report.jobs[1].recorded_lifecycle_steps,
            vec!["Set up job", "Complete job"]
        );
        assert_eq!(report.jobs[0].steps[1].recorded_elapsed_ms, Some(13_000));
        assert_eq!(report.jobs[0].steps[1].local_elapsed_ms, Some(1100));

        let text = format_parity_text(&report);
        assert!(text.contains("Parity Report: PASS"));
        assert!(text
            .contains("Lifecycle steps: Set up job, Post Run actions/checkout@v4, Complete job"));
        let json = format_parity_json(&report).expect("json format");
        let roundtrip: ParityReport = serde_json::from_str(&json).expect("json roundtrip");
        assert_eq!(roundtrip, report);
    }

    #[test]
    fn compare_matches_mid_job_project_failure_with_skipped_steps_and_passing_sibling() {
        let sha = "2222222222222222222222222222222222222222";
        let local = make_local_run(
            sha,
            vec![
                make_job(
                    "job_a",
                    Some("job-a"),
                    JobStatus::Failed,
                    Some(FailureKind::Project),
                    500,
                    vec![
                        make_step(
                            0,
                            Some("Install"),
                            "run",
                            Some("echo install"),
                            StepStatus::Passed,
                            Some(0),
                            None,
                            100,
                        ),
                        make_step(
                            1,
                            Some("Test"),
                            "run",
                            Some("false"),
                            StepStatus::Failed,
                            Some(1),
                            Some(FailureKind::Project),
                            400,
                        ),
                        make_step(
                            2,
                            Some("Package"),
                            "run",
                            Some("echo pkg"),
                            StepStatus::Skipped,
                            None,
                            None,
                            0,
                        ),
                    ],
                ),
                make_job(
                    "job_b",
                    Some("job-b"),
                    JobStatus::Passed,
                    None,
                    300,
                    vec![make_step(
                        0,
                        Some("Lint"),
                        "run",
                        Some("echo lint"),
                        StepStatus::Passed,
                        Some(0),
                        None,
                        300,
                    )],
                ),
            ],
        );

        let recorded = RecordedGhRun {
            database_id: 99,
            workflow_name: Some("CI".to_owned()),
            event: None,
            head_sha: sha.to_owned(),
            head_branch: None,
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
            started_at: None,
            updated_at: None,
            url: None,
            jobs: vec![
                RecordedGhJob {
                    database_id: 2,
                    name: "job-b".to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("success".to_owned()),
                    started_at: None,
                    completed_at: None,
                    url: None,
                    steps: vec![make_rec_step(1, "Lint", Some("success"), None, None)],
                },
                RecordedGhJob {
                    database_id: 1,
                    name: "job-a".to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("failure".to_owned()),
                    started_at: None,
                    completed_at: None,
                    url: None,
                    steps: vec![
                        make_rec_step(1, "Install", Some("success"), None, None),
                        make_rec_step(2, "Test", Some("failure"), None, None),
                        make_rec_step(3, "Package", Some("skipped"), None, None),
                    ],
                },
            ],
        };

        let report = compare_workflow_run(&local, &recorded);
        assert!(report.parity_passed, "diffs: {:?}", report.differences);
        assert_eq!(report.jobs[0].local_status, Some(JobStatus::Failed));
        assert_eq!(
            report.jobs[0].local_failure_kind,
            Some(FailureKind::Project)
        );
        assert_eq!(report.jobs[1].local_status, Some(JobStatus::Passed));
        assert!(report.jobs[1].outcome_matches);
    }

    #[test]
    fn runner_error_always_emits_runner_failure_even_when_recorded_run_failed() {
        let sha = "3333333333333333333333333333333333333333";
        let local = make_local_run(
            sha,
            vec![make_job(
                "verify",
                Some("verify"),
                JobStatus::RunnerError,
                Some(FailureKind::Runner),
                100,
                vec![make_step(
                    0,
                    Some("Run tests"),
                    "run",
                    Some("cargo test"),
                    StepStatus::RunnerError,
                    None,
                    Some(FailureKind::Runner),
                    100,
                )],
            )],
        );
        let recorded = RecordedGhRun {
            database_id: 77,
            workflow_name: Some("CI".to_owned()),
            event: None,
            head_sha: sha.to_owned(),
            head_branch: None,
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
            started_at: None,
            updated_at: None,
            url: None,
            jobs: vec![RecordedGhJob {
                database_id: 1,
                name: "verify".to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("failure".to_owned()),
                started_at: None,
                completed_at: None,
                url: None,
                steps: vec![make_rec_step(1, "Run tests", Some("failure"), None, None)],
            }],
        };

        let report = compare_workflow_run(&local, &recorded);
        assert!(!report.parity_passed);
        assert!(!report.jobs[0].outcome_matches);
        assert!(!report.jobs[0].steps[0].outcome_matches);
        assert!(report
            .differences
            .iter()
            .any(|d| d.kind == DifferenceKind::RunnerFailure));
    }

    #[test]
    fn detects_revision_job_step_command_and_outcome_mismatches() {
        let local = make_local_run(
            "aaaa",
            vec![
                make_job(
                    "j1",
                    Some("job-1"),
                    JobStatus::Passed,
                    None,
                    100,
                    vec![
                        make_step(
                            0,
                            Some("Step A"),
                            "run",
                            Some("echo a"),
                            StepStatus::Passed,
                            Some(0),
                            None,
                            50,
                        ),
                        make_step(
                            1,
                            Some("Extra local"),
                            "run",
                            Some("echo extra"),
                            StepStatus::Failed,
                            Some(1),
                            Some(FailureKind::Project),
                            50,
                        ),
                    ],
                ),
                make_job(
                    "j2",
                    Some("local-only"),
                    JobStatus::Passed,
                    None,
                    10,
                    vec![],
                ),
            ],
        );

        let recorded = RecordedGhRun {
            database_id: 88,
            workflow_name: Some("CI".to_owned()),
            event: None,
            head_sha: "bbbb".to_owned(),
            head_branch: None,
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
            started_at: None,
            updated_at: None,
            url: None,
            jobs: vec![
                RecordedGhJob {
                    database_id: 1,
                    name: "job-1".to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("failure".to_owned()),
                    started_at: None,
                    completed_at: None,
                    url: None,
                    steps: vec![make_rec_step(1, "Step B", Some("failure"), None, None)],
                },
                RecordedGhJob {
                    database_id: 2,
                    name: "recorded-only".to_owned(),
                    status: "completed".to_owned(),
                    conclusion: Some("success".to_owned()),
                    started_at: None,
                    completed_at: None,
                    url: None,
                    steps: vec![make_rec_step(1, "Only GH", Some("success"), None, None)],
                },
            ],
        };

        let report = compare_workflow_run(&local, &recorded);
        assert!(!report.parity_passed);
        let kinds: HashSet<DifferenceKind> = report.differences.iter().map(|d| d.kind).collect();
        assert!(kinds.contains(&DifferenceKind::RevisionMismatch));
        assert!(kinds.contains(&DifferenceKind::MissingRecordedJob));
        assert!(kinds.contains(&DifferenceKind::MissingLocalJob));
        assert!(kinds.contains(&DifferenceKind::CommandMismatch));
        assert!(kinds.contains(&DifferenceKind::OutcomeMismatch));
        assert!(kinds.contains(&DifferenceKind::MissingRecordedStep));

        // Check MissingLocalStep case as well.
        let local_short = make_local_run(
            "same",
            vec![make_job(
                "j1",
                Some("job-1"),
                JobStatus::Passed,
                None,
                10,
                vec![],
            )],
        );
        let rec_long = RecordedGhRun {
            database_id: 89,
            workflow_name: None,
            event: None,
            head_sha: "same".to_owned(),
            head_branch: None,
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            started_at: None,
            updated_at: None,
            url: None,
            jobs: vec![RecordedGhJob {
                database_id: 1,
                name: "job-1".to_owned(),
                status: "completed".to_owned(),
                conclusion: Some("success".to_owned()),
                started_at: None,
                completed_at: None,
                url: None,
                steps: vec![make_rec_step(
                    1,
                    "Step Missing Locally",
                    Some("success"),
                    None,
                    None,
                )],
            }],
        };
        let report_short = compare_workflow_run(&local_short, &rec_long);
        assert!(!report_short.parity_passed);
        assert!(report_short
            .differences
            .iter()
            .any(|d| d.kind == DifferenceKind::MissingLocalStep));
    }
}
