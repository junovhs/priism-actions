//! Dual-backend routing simulator verifying zero duplicate runs and zero silent
//! hosted fallback across GitHub-hosted and Priism-local execution.
//!
//! This module is strictly OS-independent (zero OS `#[cfg]` gates).

use super::events::{match_workflow_event, EventKind, TriggerMatchOutcome, WorkflowEvent};
use super::exec::evaluate_event_job_decisions;
use super::migration::{JobBackend, MovedJobEntry, RoutingTable};
use super::{plan_workflow_yaml, JobPlan, WorkflowSource};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const ROUTING_SIM_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunnerAvailability {
    Online,
    Offline { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendAction {
    Run,
    SkipHostedGuard,
    SkipNotRouted,
    SkipFilter,
    SkipCondition,
    SkipDuplicate,
    QueuedOffline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRoutingOutcome {
    pub job_id: String,
    pub backend_owner: JobBackend,
    pub hosted: BackendAction,
    pub local: BackendAction,
    pub total_runs: u32,
    pub silent_hosted_fallback: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRoutingResult {
    pub delivery_id: String,
    pub event: EventKind,
    pub sha: String,
    pub jobs: Vec<JobRoutingOutcome>,
    pub duplicate_runs_detected: bool,
    pub silent_hosted_fallback_detected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingSimulationReport {
    pub schema_version: u32,
    pub workflow_path: String,
    pub availability: RunnerAvailability,
    pub events: Vec<EventRoutingResult>,
    pub total_hosted_runs: u32,
    pub total_local_runs: u32,
    pub total_offline_queued: u32,
    pub invariants_ok: bool,
}

/// Simulates dual-backend routing using an in-memory `seen_deliveries` set.
#[cfg_attr(not(test), allow(dead_code))]
pub fn simulate_routing(
    workflow_path: &str,
    yaml: &str,
    routing_table: &RoutingTable,
    events: &[WorkflowEvent],
    availability: RunnerAvailability,
    seen_deliveries: &mut BTreeSet<String>,
) -> Result<RoutingSimulationReport, String> {
    simulate_routing_with_dedup(
        workflow_path,
        yaml,
        routing_table,
        events,
        availability,
        |event| Ok(seen_deliveries.insert(event.delivery_id.clone())),
    )
}

/// Simulates dual-backend routing across GitHub Hosted (from the actual YAML on disk)
/// and Priism Actions (from `routing_table`, `availability`, and `check_new_delivery`).
///
/// Validates that every event has a non-empty `delivery_id` before invoking `check_new_delivery`.
pub fn simulate_routing_with_dedup(
    workflow_path: &str,
    yaml: &str,
    routing_table: &RoutingTable,
    events: &[WorkflowEvent],
    availability: RunnerAvailability,
    mut check_new_delivery: impl FnMut(&WorkflowEvent) -> Result<bool, String>,
) -> Result<RoutingSimulationReport, String> {
    for (idx, event) in events.iter().enumerate() {
        if event.delivery_id.trim().is_empty() {
            return Err(format!("Event at index {idx} has an empty delivery_id."));
        }
    }

    let source = WorkflowSource::File {
        path: workflow_path.to_string(),
    };
    let hosted_plan = plan_workflow_yaml(source, yaml);
    if let Some(err) = hosted_plan
        .diagnostics
        .iter()
        .find(|d| d.code == super::DiagnosticCode::YamlSyntax)
    {
        return Err(format!(
            "Failed to parse workflow YAML '{workflow_path}': {}",
            err.message
        ));
    }

    // Build a local view of the plan where routed-local jobs keep their original condition.
    let mut local_plan = hosted_plan.clone();
    for job in &mut local_plan.jobs {
        if let Some(entry) = lookup_active_moved_job(routing_table, workflow_path, job) {
            if entry.active_backend == JobBackend::PriismLocal {
                job.condition = entry.original_condition.clone();
            }
        }
    }

    let is_offline = matches!(availability, RunnerAvailability::Offline { .. });
    let mut event_results = Vec::with_capacity(events.len());
    let mut total_hosted_runs = 0u32;
    let mut total_local_runs = 0u32;
    let mut total_offline_queued = 0u32;

    for event in events {
        let is_new = check_new_delivery(event)?;
        let mut job_outcomes = Vec::with_capacity(hosted_plan.jobs.len());

        if !is_new {
            for job in &hosted_plan.jobs {
                let backend_owner = active_owner_for_job(routing_table, workflow_path, job);
                job_outcomes.push(JobRoutingOutcome {
                    job_id: job.id.clone(),
                    backend_owner,
                    hosted: BackendAction::SkipDuplicate,
                    local: BackendAction::SkipDuplicate,
                    total_runs: 0,
                    silent_hosted_fallback: false,
                });
            }
            event_results.push(EventRoutingResult {
                delivery_id: event.delivery_id.clone(),
                event: event.event,
                sha: event.sha.clone(),
                jobs: job_outcomes,
                duplicate_runs_detected: false,
                silent_hosted_fallback_detected: false,
            });
            continue;
        }

        let trigger_matched = matches!(
            match_workflow_event(&hosted_plan, event),
            TriggerMatchOutcome::Matched { .. }
        );
        if !trigger_matched {
            for job in &hosted_plan.jobs {
                let backend_owner = active_owner_for_job(routing_table, workflow_path, job);
                job_outcomes.push(JobRoutingOutcome {
                    job_id: job.id.clone(),
                    backend_owner,
                    hosted: BackendAction::SkipFilter,
                    local: BackendAction::SkipFilter,
                    total_runs: 0,
                    silent_hosted_fallback: false,
                });
            }
            event_results.push(EventRoutingResult {
                delivery_id: event.delivery_id.clone(),
                event: event.event,
                sha: event.sha.clone(),
                jobs: job_outcomes,
                duplicate_runs_detected: false,
                silent_hosted_fallback_detected: false,
            });
            continue;
        }

        let hosted_decisions: BTreeMap<String, bool> =
            evaluate_event_job_decisions(&hosted_plan, event)
                .into_iter()
                .map(|d| (d.job_id, d.will_run))
                .collect();
        let local_decisions: BTreeMap<String, bool> =
            evaluate_event_job_decisions(&local_plan, event)
                .into_iter()
                .map(|d| (d.job_id, d.will_run))
                .collect();

        for job in &hosted_plan.jobs {
            let backend_owner = active_owner_for_job(routing_table, workflow_path, job);
            let hosted_will_run = hosted_decisions.get(&job.id).copied().unwrap_or(false);
            let local_will_run = local_decisions.get(&job.id).copied().unwrap_or(false);

            let hosted = if is_hosted_guard_condition(job.condition.as_deref()) {
                BackendAction::SkipHostedGuard
            } else if hosted_will_run {
                BackendAction::Run
            } else {
                BackendAction::SkipCondition
            };

            let local = if backend_owner != JobBackend::PriismLocal {
                BackendAction::SkipNotRouted
            } else if is_offline {
                if local_will_run {
                    BackendAction::QueuedOffline
                } else {
                    BackendAction::SkipCondition
                }
            } else if local_will_run {
                BackendAction::Run
            } else {
                BackendAction::SkipCondition
            };

            let hosted_runs = u32::from(hosted == BackendAction::Run);
            let local_runs = u32::from(local == BackendAction::Run);
            let total_runs = hosted_runs + local_runs;
            let silent_hosted_fallback = backend_owner == JobBackend::PriismLocal
                && is_offline
                && hosted == BackendAction::Run;

            total_hosted_runs += hosted_runs;
            total_local_runs += local_runs;
            if local == BackendAction::QueuedOffline {
                total_offline_queued += 1;
            }

            job_outcomes.push(JobRoutingOutcome {
                job_id: job.id.clone(),
                backend_owner,
                hosted,
                local,
                total_runs,
                silent_hosted_fallback,
            });
        }

        let duplicate_runs_detected = job_outcomes.iter().any(|j| j.total_runs > 1);
        let silent_hosted_fallback_detected = job_outcomes.iter().any(|j| j.silent_hosted_fallback);

        event_results.push(EventRoutingResult {
            delivery_id: event.delivery_id.clone(),
            event: event.event,
            sha: event.sha.clone(),
            jobs: job_outcomes,
            duplicate_runs_detected,
            silent_hosted_fallback_detected,
        });
    }

    let invariants_ok = event_results
        .iter()
        .all(|e| !e.duplicate_runs_detected && !e.silent_hosted_fallback_detected);

    Ok(RoutingSimulationReport {
        schema_version: ROUTING_SIM_SCHEMA_VERSION,
        workflow_path: workflow_path.to_string(),
        availability,
        events: event_results,
        total_hosted_runs,
        total_local_runs,
        total_offline_queued,
        invariants_ok,
    })
}

fn lookup_active_moved_job<'a>(
    routing_table: &'a RoutingTable,
    workflow_path: &str,
    job: &JobPlan,
) -> Option<&'a MovedJobEntry> {
    routing_table
        .active_moved_job(workflow_path, &job.id)
        .or_else(|| {
            job.template_job_id
                .as_deref()
                .and_then(|tpl| routing_table.active_moved_job(workflow_path, tpl))
        })
}

fn active_owner_for_job(
    routing_table: &RoutingTable,
    workflow_path: &str,
    job: &JobPlan,
) -> JobBackend {
    lookup_active_moved_job(routing_table, workflow_path, job)
        .map(|entry| entry.active_backend)
        .unwrap_or(JobBackend::GitHubHosted)
}

fn is_hosted_guard_condition(cond: Option<&str>) -> bool {
    let Some(raw) = cond else {
        return false;
    };
    let t = raw.trim();
    let unwrapped = t
        .strip_prefix("${{")
        .and_then(|s| s.strip_suffix("}}"))
        .map(str::trim)
        .unwrap_or(t);
    unwrapped == "false" || unwrapped.starts_with("false &&")
}

/// Formats a `RoutingSimulationReport` as human-readable text.
pub fn format_routing_sim_text(report: &RoutingSimulationReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let avail = match &report.availability {
        RunnerAvailability::Online => "online".to_string(),
        RunnerAvailability::Offline { reason } => format!("offline ({reason})"),
    };
    let _ = writeln!(out, "Workflow: {}", report.workflow_path);
    let _ = writeln!(out, "Runner availability: {avail}");
    let _ = writeln!(
        out,
        "Totals: hosted_runs={}, local_runs={}, offline_queued={}",
        report.total_hosted_runs, report.total_local_runs, report.total_offline_queued
    );
    let _ = writeln!(
        out,
        "Invariants OK: {}",
        if report.invariants_ok { "yes" } else { "NO" }
    );
    for ev in &report.events {
        let _ = writeln!(
            out,
            "Event {} [{:?}] sha={} (duplicate={}, silent_fallback={}):",
            ev.delivery_id,
            ev.event,
            ev.sha,
            ev.duplicate_runs_detected,
            ev.silent_hosted_fallback_detected
        );
        for j in &ev.jobs {
            let _ = writeln!(
                out,
                "  job {}: owner={:?} hosted={:?} local={:?} total_runs={} silent_fallback={}",
                j.job_id,
                j.backend_owner,
                j.hosted,
                j.local,
                j.total_runs,
                j.silent_hosted_fallback
            );
        }
    }
    out
}

/// Formats a `RoutingSimulationReport` as pretty-printed JSON.
pub fn format_routing_sim_json(report: &RoutingSimulationReport) -> Result<String, String> {
    serde_json::to_string_pretty(report)
        .map_err(|e| format!("Failed to serialize routing simulation report: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::migration::{
        apply_migration_switch, load_routing_table, preview_migration, rollback_migration_switch,
    };
    use std::fs;

    fn sample_workflow() -> &'static str {
        const YAML: &str = r#"name: CI
on:
  push:
    branches: [main]
jobs:
  lint:
    runs-on: ubuntu-latest
    if: github.event_name == 'push'
    steps:
      - run: echo lint
  unit:
    runs-on: ubuntu-latest
    steps:
      - run: echo unit
"#;
        static LOCAL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        LOCAL.get_or_init(|| {
            let label = match std::env::consts::OS {
                "windows" => "windows-latest",
                "macos" => "macos-latest",
                _ => "ubuntu-latest",
            };
            YAML.replace("ubuntu-latest", label)
        })
    }

    fn push_event(delivery_id: &str) -> WorkflowEvent {
        WorkflowEvent {
            delivery_id: delivery_id.to_string(),
            event: EventKind::Push,
            repository: "example/demo".to_string(),
            sha: "0123456789abcdef0123456789abcdef01234567".to_string(),
            ref_name: "refs/heads/main".to_string(),
            base_ref: None,
            head_ref: None,
            action: None,
            changed_paths: Vec::new(),
            inputs: BTreeMap::new(),
            triggered_at: 1_700_000_000,
            actor: Some("tester".to_string()),
        }
    }

    #[test]
    fn simulates_before_switch_after_switch_duplicates_offline_and_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let wf_path = dir.path().join("ci.yml");
        let state_dir = dir.path().join("state");
        let wf_str = wf_path.to_string_lossy().to_string();
        fs::write(&wf_path, sample_workflow()).unwrap();

        // 1. Before switch: hosted=1, local=0 for every job.
        let mut seen = BTreeSet::new();
        let table = load_routing_table(&state_dir).unwrap();
        let before = simulate_routing(
            &wf_str,
            &fs::read_to_string(&wf_path).unwrap(),
            &table,
            &[push_event("d-before")],
            RunnerAvailability::Online,
            &mut seen,
        )
        .unwrap();
        assert!(before.invariants_ok);
        assert_eq!(before.total_hosted_runs, 2);
        assert_eq!(before.total_local_runs, 0);
        for j in &before.events[0].jobs {
            assert_eq!(j.backend_owner, JobBackend::GitHubHosted);
            assert_eq!(j.hosted, BackendAction::Run);
            assert_eq!(j.local, BackendAction::SkipNotRouted);
            assert_eq!(j.total_runs, 1);
        }

        // Apply switch moving `lint` to Priism Actions while keeping `unit` on GitHub.
        let plan =
            preview_migration(&wf_str, sample_workflow(), &["lint".to_string()], &[]).unwrap();
        assert!(plan.safe_to_apply);
        let record = apply_migration_switch(
            &wf_path,
            &state_dir,
            &plan,
            &plan.preview_digest,
            false,
            1_700_000_010,
        )
        .unwrap();

        // 2. After switch (online) + duplicate delivery in same batch.
        let table = load_routing_table(&state_dir).unwrap();
        let patched_yaml = fs::read_to_string(&wf_path).unwrap();
        let mut seen = BTreeSet::new();
        let after = simulate_routing(
            &wf_str,
            &patched_yaml,
            &table,
            &[push_event("d-1"), push_event("d-1")],
            RunnerAvailability::Online,
            &mut seen,
        )
        .unwrap();
        assert!(after.invariants_ok);
        assert_eq!(after.total_hosted_runs, 1);
        assert_eq!(after.total_local_runs, 1);

        let lint = after.events[0]
            .jobs
            .iter()
            .find(|j| j.job_id == "lint")
            .unwrap();
        assert_eq!(lint.backend_owner, JobBackend::PriismLocal);
        assert_eq!(lint.hosted, BackendAction::SkipHostedGuard);
        assert_eq!(lint.local, BackendAction::Run);
        assert_eq!(lint.total_runs, 1);

        let unit = after.events[0]
            .jobs
            .iter()
            .find(|j| j.job_id == "unit")
            .unwrap();
        assert_eq!(unit.backend_owner, JobBackend::GitHubHosted);
        assert_eq!(unit.hosted, BackendAction::Run);
        assert_eq!(unit.local, BackendAction::SkipNotRouted);
        assert_eq!(unit.total_runs, 1);

        // Duplicate delivery runs 0x on both backends.
        for j in &after.events[1].jobs {
            assert_eq!(j.hosted, BackendAction::SkipDuplicate);
            assert_eq!(j.local, BackendAction::SkipDuplicate);
            assert_eq!(j.total_runs, 0);
        }

        // 3. Offline runner: moved job QueuedOffline, 0x hosted, zero silent fallback.
        let mut seen = BTreeSet::new();
        let offline = simulate_routing(
            &wf_str,
            &patched_yaml,
            &table,
            &[push_event("d-off")],
            RunnerAvailability::Offline {
                reason: "daemon stopped".to_string(),
            },
            &mut seen,
        )
        .unwrap();
        assert!(offline.invariants_ok);
        assert_eq!(offline.total_hosted_runs, 1);
        assert_eq!(offline.total_local_runs, 0);
        assert_eq!(offline.total_offline_queued, 1);
        let lint_off = offline.events[0]
            .jobs
            .iter()
            .find(|j| j.job_id == "lint")
            .unwrap();
        assert_eq!(lint_off.hosted, BackendAction::SkipHostedGuard);
        assert_eq!(lint_off.local, BackendAction::QueuedOffline);
        assert_eq!(lint_off.total_runs, 0);
        assert!(!lint_off.silent_hosted_fallback);

        // 4. After rollback: hosted=1, local=0, zero local duplicate.
        rollback_migration_switch(&wf_path, &state_dir, &record.switch_id, 1_700_000_020).unwrap();
        let table = load_routing_table(&state_dir).unwrap();
        let restored_yaml = fs::read_to_string(&wf_path).unwrap();
        assert_eq!(restored_yaml, sample_workflow());
        let mut seen = BTreeSet::new();
        let rolled_back = simulate_routing(
            &wf_str,
            &restored_yaml,
            &table,
            &[push_event("d-rb")],
            RunnerAvailability::Online,
            &mut seen,
        )
        .unwrap();
        assert!(rolled_back.invariants_ok);
        assert_eq!(rolled_back.total_hosted_runs, 2);
        assert_eq!(rolled_back.total_local_runs, 0);
    }

    #[test]
    fn detects_unguarded_yaml_drift_for_online_and_offline() {
        let dir = tempfile::tempdir().unwrap();
        let wf_path = dir.path().join("ci.yml");
        let state_dir = dir.path().join("state");
        let wf_str = wf_path.to_string_lossy().to_string();
        fs::write(&wf_path, sample_workflow()).unwrap();

        let plan =
            preview_migration(&wf_str, sample_workflow(), &["lint".to_string()], &[]).unwrap();
        apply_migration_switch(
            &wf_path,
            &state_dir,
            &plan,
            &plan.preview_digest,
            false,
            1_700_000_010,
        )
        .unwrap();
        let table = load_routing_table(&state_dir).unwrap();

        // Simulate unguarded YAML drift: routing.json says `lint` is PriismLocal,
        // but YAML on disk no longer has `if: false`.
        let mut seen = BTreeSet::new();
        let online_drift = simulate_routing(
            &wf_str,
            sample_workflow(),
            &table,
            &[push_event("d-drift-on")],
            RunnerAvailability::Online,
            &mut seen,
        )
        .unwrap();
        assert!(!online_drift.invariants_ok);
        assert!(online_drift.events[0].duplicate_runs_detected);
        let lint_on = online_drift.events[0]
            .jobs
            .iter()
            .find(|j| j.job_id == "lint")
            .unwrap();
        assert_eq!(lint_on.total_runs, 2);

        let mut seen = BTreeSet::new();
        let offline_drift = simulate_routing(
            &wf_str,
            sample_workflow(),
            &table,
            &[push_event("d-drift-off")],
            RunnerAvailability::Offline {
                reason: "host asleep".to_string(),
            },
            &mut seen,
        )
        .unwrap();
        assert!(!offline_drift.invariants_ok);
        assert!(offline_drift.events[0].silent_hosted_fallback_detected);
        let lint_off = offline_drift.events[0]
            .jobs
            .iter()
            .find(|j| j.job_id == "lint")
            .unwrap();
        assert!(lint_off.silent_hosted_fallback);
        assert_eq!(lint_off.hosted, BackendAction::Run);
        assert_eq!(lint_off.local, BackendAction::QueuedOffline);
    }

    #[test]
    fn rejects_empty_delivery_id_before_mutating_state() {
        let table = RoutingTable::default();
        let mut calls = 0usize;
        let err = simulate_routing_with_dedup(
            "ci.yml",
            sample_workflow(),
            &table,
            &[push_event("ok-1"), push_event("   ")],
            RunnerAvailability::Online,
            |_| {
                calls += 1;
                Ok(true)
            },
        )
        .unwrap_err();
        assert!(err.contains("empty delivery_id"));
        assert_eq!(calls, 0);
    }
}
