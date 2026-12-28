//! Safe, reversible migration planning and atomic switching between GitHub-hosted
//! and Priism-local execution for selected workflow jobs.
//!
//! This module is strictly OS-independent (zero OS `#[cfg]` gates).

use super::{
    plan_workflow_yaml, sha256_hex, HostOs, JobPlan, Severity, TriggerSpec, WorkflowPlan,
    WorkflowSource,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

pub const MIGRATION_SCHEMA_VERSION: u32 = 1;
pub const ROUTING_TABLE_FILE: &str = "routing.json";
pub const ROUTED_LOCAL_MARKER: &str = "priism-actions:routed=local";
pub const OFFLINE_POLICY: &str = "queue_offline_no_hosted_fallback";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobBackend {
    GitHubHosted,
    PriismLocal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchState {
    Previewed,
    Active,
    RolledBack,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationWarningCode {
    RequiredStatusCheck,
    DownstreamNeedsDependency,
    UpstreamNeedsDependency,
    DeploymentOrWriteJob,
    DynamicOrMatrixJob,
    UnsupportedJobCondition,
    UnownedOrUnsupportedTrigger,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationWarning {
    pub code: MigrationWarningCode,
    pub blocking: bool,
    pub job_id: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedJobEntry {
    pub job_id: String,
    pub previous_backend: JobBackend,
    pub active_backend: JobBackend,
    pub original_condition: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchRecord {
    pub switch_id: String,
    pub workflow_path: String,
    pub state: SwitchState,
    pub original_yaml_sha256: String,
    pub patched_yaml_sha256: String,
    pub preview_digest: String,
    pub original_yaml: String,
    pub moved_jobs: Vec<MovedJobEntry>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingTable {
    pub schema_version: u32,
    pub switches: Vec<SwitchRecord>,
}

impl Default for RoutingTable {
    fn default() -> Self {
        Self {
            schema_version: MIGRATION_SCHEMA_VERSION,
            switches: Vec::new(),
        }
    }
}

impl RoutingTable {
    /// Returns the active backend owner for `(workflow_path, job_id)`.
    #[allow(dead_code)]
    pub fn active_backend_for(&self, workflow_path: &str, job_id: &str) -> JobBackend {
        self.active_moved_job(workflow_path, job_id)
            .map(|entry| entry.active_backend)
            .unwrap_or(JobBackend::GitHubHosted)
    }

    /// Returns the active `MovedJobEntry` for `(workflow_path, job_id)`, if routed locally.
    pub fn active_moved_job(&self, workflow_path: &str, job_id: &str) -> Option<&MovedJobEntry> {
        self.switches.iter().rev().find_map(|record| {
            if record.state == SwitchState::Active && record.workflow_path == workflow_path {
                record
                    .moved_jobs
                    .iter()
                    .find(|entry| entry.job_id == job_id)
            } else {
                None
            }
        })
    }

    /// Finds a switch record by `switch_id`.
    #[allow(dead_code)]
    pub fn find_switch(&self, switch_id: &str) -> Option<&SwitchRecord> {
        self.switches.iter().find(|r| r.switch_id == switch_id)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationPlan {
    pub schema_version: u32,
    pub workflow_path: String,
    pub original_yaml_sha256: String,
    pub patched_yaml_sha256: String,
    pub preview_digest: String,
    pub selected_jobs: Vec<String>,
    pub untouched_jobs: Vec<String>,
    pub warnings: Vec<MigrationWarning>,
    pub safe_to_apply: bool,
    pub offline_policy: String,
    pub unified_diff: String,
    pub patched_yaml: String,
    pub moved_entries: Vec<MovedJobEntry>,
}

/// Generates a surgical, read-only migration plan for moving `selected_jobs` to Priism Actions.
///
/// Re-parses the patched YAML to verify syntax validity before returning.
pub fn preview_migration(
    workflow_path: &str,
    yaml: &str,
    selected_jobs: &[String],
    required_checks: &[String],
) -> Result<MigrationPlan, String> {
    if selected_jobs.is_empty() {
        return Err("Select at least one job to migrate.".to_string());
    }

    let source = WorkflowSource::File {
        path: workflow_path.to_string(),
    };
    let parsed = plan_workflow_yaml(source.clone(), yaml);

    // Deduplicate selected jobs while preserving deterministic order.
    let mut selected_unique = Vec::new();
    let mut selected_set = BTreeSet::new();
    for raw in selected_jobs {
        let id = raw.trim();
        if id.is_empty() {
            continue;
        }
        if selected_set.insert(id.to_string()) {
            selected_unique.push(id.to_string());
        }
    }
    if selected_unique.is_empty() {
        return Err("Select at least one non-empty job id to migrate.".to_string());
    }

    let known_jobs: BTreeSet<&str> = parsed
        .jobs
        .iter()
        .flat_map(|j| std::iter::once(j.id.as_str()).chain(j.template_job_id.as_deref()))
        .collect();
    for job_id in &selected_unique {
        if !known_jobs.contains(job_id.as_str()) {
            return Err(format!(
                "Job '{job_id}' was not found in workflow '{workflow_path}'."
            ));
        }
    }

    let untouched_jobs: Vec<String> = parsed
        .jobs
        .iter()
        .filter(|j| !is_job_selected(j, &selected_set))
        .map(|j| j.id.clone())
        .collect();

    let (patched_yaml, moved_entries) = patch_workflow_yaml(yaml, &selected_unique)?;

    // Verify patched YAML still parses without syntax errors.
    let reparsed = plan_workflow_yaml(source, &patched_yaml);
    if let Some(err) = reparsed
        .diagnostics
        .iter()
        .find(|d| d.code == super::DiagnosticCode::YamlSyntax)
    {
        return Err(format!(
            "Patched workflow YAML failed syntax verification: {}",
            err.message
        ));
    }

    let warnings = analyze_migration_safety(
        &parsed,
        yaml,
        &selected_unique,
        &selected_set,
        required_checks,
    );
    let safe_to_apply = !warnings.iter().any(|w| w.blocking);

    let original_yaml_sha256 = sha256_hex(yaml.as_bytes());
    let patched_yaml_sha256 = sha256_hex(patched_yaml.as_bytes());
    let preview_digest = compute_preview_digest(
        workflow_path,
        &original_yaml_sha256,
        &patched_yaml_sha256,
        &selected_unique,
        &warnings,
    );
    let unified_diff = build_unified_diff(workflow_path, yaml, &patched_yaml);

    Ok(MigrationPlan {
        schema_version: MIGRATION_SCHEMA_VERSION,
        workflow_path: workflow_path.to_string(),
        original_yaml_sha256,
        patched_yaml_sha256,
        preview_digest,
        selected_jobs: selected_unique,
        untouched_jobs,
        warnings,
        safe_to_apply,
        offline_policy: OFFLINE_POLICY.to_string(),
        unified_diff,
        patched_yaml,
        moved_entries,
    })
}

/// Applies an approved `MigrationPlan` atomically.
///
/// Order of operations:
/// 1. Verify `approval_digest == plan.preview_digest`.
/// 2. Reject blocking warnings unconditionally; reject non-blocking warnings unless `allow_warnings`.
/// 3. Re-read `workflow_path` and verify SHA-256 matches `plan.original_yaml_sha256` (drift check).
/// 4. Load `RoutingTable` from `state_dir`.
/// 5. Atomically write `plan.patched_yaml` to `workflow_path`.
/// 6. Atomically write updated `RoutingTable` to `<state_dir>/routing.json`.
///    If step 6 fails, automatically restore exact `original_yaml` bytes so zero partial state remains.
pub fn apply_migration_switch(
    workflow_path: &Path,
    state_dir: &Path,
    plan: &MigrationPlan,
    approval_digest: &str,
    allow_warnings: bool,
    now_secs: u64,
) -> Result<SwitchRecord, String> {
    apply_migration_switch_with_saver(
        workflow_path,
        state_dir,
        plan,
        approval_digest,
        allow_warnings,
        now_secs,
        save_routing_table,
    )
}

fn apply_migration_switch_with_saver(
    workflow_path: &Path,
    state_dir: &Path,
    plan: &MigrationPlan,
    approval_digest: &str,
    allow_warnings: bool,
    now_secs: u64,
    save_fn: impl FnOnce(&Path, &RoutingTable) -> Result<(), String>,
) -> Result<SwitchRecord, String> {
    if approval_digest != plan.preview_digest {
        return Err(format!(
            "Approval digest mismatch: expected '{}', got '{}'. Re-run preview to confirm.",
            plan.preview_digest, approval_digest
        ));
    }

    let blocking: Vec<&MigrationWarning> = plan.warnings.iter().filter(|w| w.blocking).collect();
    if !blocking.is_empty() {
        let msgs: Vec<String> = blocking.iter().map(|w| w.message.clone()).collect();
        return Err(format!(
            "Migration blocked by {} safety error(s): {}",
            blocking.len(),
            msgs.join("; ")
        ));
    }

    if !plan.warnings.is_empty() && !allow_warnings {
        return Err(format!(
            "Migration has {} warning(s); pass allow_warnings=true to acknowledge and proceed.",
            plan.warnings.len()
        ));
    }

    let original_bytes = fs::read(workflow_path)
        .map_err(|e| format!("Failed to read workflow '{}': {e}", workflow_path.display()))?;
    let current_sha = sha256_hex(&original_bytes);
    if current_sha != plan.original_yaml_sha256 {
        return Err(format!(
            "Workflow file drifted since preview: expected sha256 {}, found {}.",
            plan.original_yaml_sha256, current_sha
        ));
    }
    let original_yaml = String::from_utf8(original_bytes.clone()).map_err(|e| {
        format!(
            "Workflow '{}' is not valid UTF-8: {e}",
            workflow_path.display()
        )
    })?;

    let mut table = load_routing_table(state_dir)?;

    let short_digest: String = plan.preview_digest.chars().take(12).collect();
    let switch_id = format!("sw-{short_digest}-{now_secs}");
    let record = SwitchRecord {
        switch_id,
        workflow_path: plan.workflow_path.clone(),
        state: SwitchState::Active,
        original_yaml_sha256: plan.original_yaml_sha256.clone(),
        patched_yaml_sha256: plan.patched_yaml_sha256.clone(),
        preview_digest: plan.preview_digest.clone(),
        original_yaml,
        moved_jobs: plan.moved_entries.clone(),
        created_at: now_secs,
        updated_at: now_secs,
    };

    write_file_atomic(workflow_path, plan.patched_yaml.as_bytes()).map_err(|e| {
        format!(
            "Failed to write patched workflow '{}': {e}",
            workflow_path.display()
        )
    })?;

    table.switches.push(record.clone());
    if let Err(state_err) = save_fn(state_dir, &table) {
        // Restore exact original YAML bytes to eliminate partial state or duplicate runs.
        match write_file_atomic(workflow_path, &original_bytes) {
            Ok(()) => {
                return Err(format!(
                    "Switch failed while saving routing state ({state_err}); restored original workflow YAML (state: failed)."
                ));
            }
            Err(restore_err) => {
                return Err(format!(
                    "Switch failed while saving routing state ({state_err}) AND automatic YAML restore failed ({restore_err}); manual recovery required."
                ));
            }
        }
    }

    Ok(record)
}

/// Rolls back an active switch, restoring exact byte-for-byte `original_yaml`
/// and atomically marking the switch `SwitchState::RolledBack` with
/// `active_backend = JobBackend::GitHubHosted`.
pub fn rollback_migration_switch(
    workflow_path: &Path,
    state_dir: &Path,
    switch_id: &str,
    now_secs: u64,
) -> Result<SwitchRecord, String> {
    let mut table = load_routing_table(state_dir)?;
    let idx = table
        .switches
        .iter()
        .position(|r| r.switch_id == switch_id)
        .ok_or_else(|| format!("Switch '{switch_id}' not found in routing table."))?;

    if table.switches[idx].state != SwitchState::Active {
        return Err(format!(
            "Switch '{switch_id}' is not active (current state: {:?}).",
            table.switches[idx].state
        ));
    }

    let current_bytes = fs::read(workflow_path)
        .map_err(|e| format!("Failed to read workflow '{}': {e}", workflow_path.display()))?;
    let current_sha = sha256_hex(&current_bytes);
    let expected_sha = &table.switches[idx].patched_yaml_sha256;
    if &current_sha != expected_sha {
        return Err(format!(
            "Refusing rollback: workflow '{}' was modified after switch (expected sha256 {}, found {}).",
            workflow_path.display(),
            expected_sha,
            current_sha
        ));
    }

    let original_bytes = table.switches[idx].original_yaml.clone().into_bytes();
    write_file_atomic(workflow_path, &original_bytes).map_err(|e| {
        format!(
            "Failed to restore original workflow '{}': {e}",
            workflow_path.display()
        )
    })?;

    table.switches[idx].state = SwitchState::RolledBack;
    table.switches[idx].updated_at = now_secs;
    for moved in &mut table.switches[idx].moved_jobs {
        moved.active_backend = JobBackend::GitHubHosted;
    }

    if let Err(state_err) = save_routing_table(state_dir, &table) {
        // Attempt to revert workflow back to patched bytes so state and YAML stay aligned.
        let _ = write_file_atomic(workflow_path, &current_bytes);
        return Err(format!(
            "Rollback failed while updating routing state ({state_err}); workflow reverted to patched YAML."
        ));
    }

    Ok(table.switches[idx].clone())
}

/// Loads `<state_dir>/routing.json`, returning an empty table if the file does not exist yet.
pub fn load_routing_table(state_dir: &Path) -> Result<RoutingTable, String> {
    let path = state_dir.join(ROUTING_TABLE_FILE);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("Failed to parse '{}': {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RoutingTable::default()),
        Err(e) => Err(format!("Failed to read '{}': {e}", path.display())),
    }
}

fn save_routing_table(state_dir: &Path, table: &RoutingTable) -> Result<(), String> {
    fs::create_dir_all(state_dir)
        .map_err(|e| format!("Failed to create state dir '{}': {e}", state_dir.display()))?;
    let bytes = serde_json::to_vec_pretty(table)
        .map_err(|e| format!("Failed to serialize routing table: {e}"))?;
    let path = state_dir.join(ROUTING_TABLE_FILE);
    write_file_atomic(&path, &bytes)
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("Failed to create temp file in '{}': {e}", parent.display()))?;
    temp.as_file_mut()
        .write_all(bytes)
        .map_err(|e| format!("Failed to write temp file: {e}"))?;
    temp.as_file()
        .sync_all()
        .map_err(|e| format!("Failed to sync temp file: {e}"))?;
    temp.persist(target)
        .map_err(|e| format!("Failed to replace '{}': {e}", target.display()))?;
    Ok(())
}

/// Formats a `MigrationPlan` as human-readable text for CLI output.
pub fn format_migration_plan_text(plan: &MigrationPlan) -> String {
    let mut out = String::new();
    out.push_str(&format!("Workflow: {}\n", plan.workflow_path));
    out.push_str(&format!("Preview digest: {}\n", plan.preview_digest));
    out.push_str(&format!(
        "Safe to apply: {}\n",
        if plan.safe_to_apply {
            "yes"
        } else {
            "no (blocked)"
        }
    ));
    out.push_str(&format!("Offline policy: {}\n", plan.offline_policy));
    out.push_str(&format!(
        "Selected jobs ({}): {}\n",
        plan.selected_jobs.len(),
        plan.selected_jobs.join(", ")
    ));
    out.push_str(&format!(
        "Untouched jobs ({}): {}\n",
        plan.untouched_jobs.len(),
        if plan.untouched_jobs.is_empty() {
            "none".to_string()
        } else {
            plan.untouched_jobs.join(", ")
        }
    ));
    if plan.warnings.is_empty() {
        out.push_str("Warnings: none\n");
    } else {
        out.push_str(&format!("Warnings ({}):\n", plan.warnings.len()));
        for w in &plan.warnings {
            let level = if w.blocking { "BLOCK" } else { "WARN" };
            let target = w.job_id.as_deref().unwrap_or("workflow");
            out.push_str(&format!(
                "  [{level}] {:?} ({target}): {}\n",
                w.code, w.message
            ));
        }
    }
    if !plan.unified_diff.is_empty() {
        out.push_str("\nDiff:\n");
        out.push_str(&plan.unified_diff);
        if !plan.unified_diff.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn compute_preview_digest(
    workflow_path: &str,
    original_sha: &str,
    patched_sha: &str,
    selected_jobs: &[String],
    warnings: &[MigrationWarning],
) -> String {
    let mut sorted = selected_jobs.to_vec();
    sorted.sort();
    let payload = format!(
        "{workflow_path}\n{original_sha}\n{patched_sha}\n{}\n{warnings:?}",
        sorted.join(",")
    );
    sha256_hex(payload.as_bytes())
}

fn is_job_selected(job: &JobPlan, selected_set: &BTreeSet<String>) -> bool {
    selected_set.contains(&job.id)
        || job
            .template_job_id
            .as_deref()
            .is_some_and(|tpl| selected_set.contains(tpl))
}

fn current_host_os() -> HostOs {
    match std::env::consts::OS {
        "linux" => HostOs::Linux,
        "windows" => HostOs::Windows,
        "macos" => HostOs::Macos,
        _ => HostOs::Unsupported,
    }
}

fn analyze_migration_safety(
    plan: &WorkflowPlan,
    yaml: &str,
    selected_jobs: &[String],
    selected_set: &BTreeSet<String>,
    required_checks: &[String],
) -> Vec<MigrationWarning> {
    let mut warnings = Vec::new();
    let required_lower: BTreeSet<String> = required_checks
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    // 1. Unowned or unsupported triggers.
    for trigger in &plan.triggers {
        if let TriggerSpec::Unsupported { event_name } = trigger {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::UnownedOrUnsupportedTrigger,
                blocking: false,
                job_id: None,
                message: format!(
                    "Workflow uses unsupported trigger '{event_name}' that Priism Actions does not handle."
                ),
            });
        }
    }

    // Parse raw YAML job blocks once to inspect environment:/secrets.* per job.
    let raw_lines = split_lines_preserving_endings(yaml);
    let blocks = find_job_blocks(&raw_lines);

    let local_os = current_host_os();

    for job_id in selected_jobs {
        let matching_jobs: Vec<&JobPlan> = plan
            .jobs
            .iter()
            .filter(|j| j.id == *job_id || j.template_job_id.as_deref() == Some(job_id.as_str()))
            .collect();
        let Some(&first_job) = matching_jobs.first() else {
            continue;
        };

        // 2. Required status checks.
        let id_matches = required_lower.contains(&job_id.to_ascii_lowercase())
            || matching_jobs
                .iter()
                .any(|j| required_lower.contains(&j.id.to_ascii_lowercase()));
        let name_matches = matching_jobs.iter().any(|j| {
            j.name
                .as_deref()
                .is_some_and(|n| required_lower.contains(&n.trim().to_ascii_lowercase()))
        });
        if id_matches || name_matches {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::RequiredStatusCheck,
                blocking: true,
                job_id: Some(job_id.clone()),
                message: format!(
                    "Job '{job_id}' is a required status check. GitHub reports a skipped job as successful, so moving it would let pull requests merge untested."
                ),
            });
        }

        // 3. Deployment or write-scoped job (BLOCKING).
        if let Some(reason) =
            detect_deployment_or_write_reason(plan, job_id, first_job, &raw_lines, &blocks)
        {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::DeploymentOrWriteJob,
                blocking: true,
                job_id: Some(job_id.clone()),
                message: format!("Job '{job_id}' must stay on GitHub-hosted runners: {reason}."),
            });
        }

        // 4. Dynamic/matrix or non-local OS job.
        if matching_jobs
            .iter()
            .any(|j| j.strategy.is_some() || j.template_job_id.is_some())
        {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::DynamicOrMatrixJob,
                blocking: false,
                job_id: Some(job_id.clone()),
                message: format!("Job '{job_id}' uses strategy.matrix expansion."),
            });
        }
        if let Some(non_local) = matching_jobs.iter().find(|j| j.runner.host_os != local_os) {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::DynamicOrMatrixJob,
                blocking: false,
                job_id: Some(job_id.clone()),
                message: format!(
                    "Job '{job_id}' targets {:?}, which does not match this host OS ({:?}).",
                    non_local.runner.host_os, local_os
                ),
            });
        }

        // Priism Actions cannot see the results of jobs that stay on GitHub.
        let unmoved: BTreeSet<&str> = matching_jobs
            .iter()
            .flat_map(|j| j.needs.iter())
            .filter(|dep| {
                !plan
                    .jobs
                    .iter()
                    .any(|j| j.id == **dep && is_job_selected(j, selected_set))
            })
            .map(String::as_str)
            .collect();
        if !unmoved.is_empty() {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::UpstreamNeedsDependency,
                blocking: true,
                job_id: Some(job_id.clone()),
                message: format!(
                    "Job '{job_id}' needs job(s) that stay on GitHub: {}. Priism Actions cannot see their results, so it would never run. Move both or leave both.",
                    unmoved.into_iter().collect::<Vec<_>>().join(", ")
                ),
            });
        }

        // 5. Unsupported job condition / non-launchable job (BLOCKING).
        if let Some(blocked_job) = matching_jobs.iter().find(|j| !j.launchable) {
            let detail = plan
                .diagnostics
                .iter()
                .find(|d| {
                    d.severity == Severity::Error
                        && (d.job_id.as_deref() == Some(&blocked_job.id)
                            || d.job_id.as_deref() == Some(job_id.as_str()))
                })
                .map(|d| d.message.as_str())
                .unwrap_or("job is marked not launchable by the workflow planner");
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::UnsupportedJobCondition,
                blocking: true,
                job_id: Some(job_id.clone()),
                message: format!("Job '{job_id}' cannot run locally: {detail}."),
            });
        }
    }

    // 6. Downstream unmoved jobs depending on any selected job (or its matrix expansions) via `needs`.
    let selected_dep_ids: BTreeSet<&str> = selected_set
        .iter()
        .map(String::as_str)
        .chain(
            plan.jobs
                .iter()
                .filter(|j| is_job_selected(j, selected_set))
                .map(|j| j.id.as_str()),
        )
        .collect();
    for job in &plan.jobs {
        if is_job_selected(job, selected_set) {
            continue;
        }
        let dep_hits: Vec<&str> = job
            .needs
            .iter()
            .filter(|dep| selected_dep_ids.contains(dep.as_str()))
            .map(String::as_str)
            .collect();
        if !dep_hits.is_empty() {
            warnings.push(MigrationWarning {
                code: MigrationWarningCode::DownstreamNeedsDependency,
                blocking: true,
                job_id: Some(job.id.clone()),
                message: format!(
                    "Unmoved downstream job '{}' depends on selected job(s): {}. GitHub would skip it too. Move both or leave both.",
                    job.id,
                    dep_hits.join(", ")
                ),
            });
        }
    }

    warnings
}

fn detect_deployment_or_write_reason(
    plan: &WorkflowPlan,
    job_id: &str,
    job: &JobPlan,
    raw_lines: &[LineSlice<'_>],
    blocks: &[JobBlock],
) -> Option<String> {
    // Check job-level permissions first; fall back to workflow-level permissions if unset.
    let perms = if !job.permissions.is_empty() {
        &job.permissions
    } else {
        &plan.permissions
    };
    for (scope, access) in perms {
        if access.trim().eq_ignore_ascii_case("write")
            || access.trim().eq_ignore_ascii_case("write-all")
        {
            return Some(format!("grants write permission '{scope}: {access}'"));
        }
    }

    if let Some(block) = blocks.iter().find(|b| b.id == job_id) {
        let mut prop_indent: Option<usize> = None;
        for line in &raw_lines[block.body_start..block.body_end] {
            let trimmed = line.text.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = leading_spaces(line.text);
            let p_indent = *prop_indent.get_or_insert(indent);
            if indent == p_indent {
                if let Some((key, _)) = split_yaml_mapping_key(trimmed) {
                    if unquote_yaml_key(key) == "environment" {
                        return Some("declares a deployment environment".to_string());
                    }
                }
            }
            if contains_secrets_reference(line.text) {
                return Some("references secrets.*".to_string());
            }
        }
    }

    None
}

fn contains_secrets_reference(line: &str) -> bool {
    let code = strip_inline_comment(line);
    let code = code.to_ascii_lowercase();
    if code.contains("secrets.") {
        return true;
    }
    // Also catch secrets['NAME'] and toJSON(secrets) inside expressions.
    code.split("${{").skip(1).any(|part| {
        let expr = part.split("}}").next().unwrap_or(part);
        expr.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|word| word == "secrets")
    })
}

// ---------------------------------------------------------------------------
// Surgical, line-preserving YAML patcher
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct LineSlice<'a> {
    text: &'a str,
    eol: &'a str,
}

struct JobBlock {
    id: String,
    header_line: usize,
    body_start: usize,
    body_end: usize,
}

fn split_lines_preserving_endings(input: &str) -> Vec<LineSlice<'_>> {
    let mut lines = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if i > start && bytes[i - 1] == b'\r' {
                lines.push(LineSlice {
                    text: &input[start..i - 1],
                    eol: "\r\n",
                });
            } else {
                lines.push(LineSlice {
                    text: &input[start..i],
                    eol: "\n",
                });
            }
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        lines.push(LineSlice {
            text: &input[start..],
            eol: "",
        });
    }
    lines
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn unquote_yaml_key(key: &str) -> &str {
    let t = key.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// Splits `<key>: <rest>` from a trimmed YAML line (respecting quoted keys).
fn split_yaml_mapping_key(trimmed: &str) -> Option<(&str, &str)> {
    let bytes = trimmed.as_bytes();
    let mut quote: Option<u8> = None;
    for (idx, &b) in bytes.iter().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b':' && (idx + 1 == bytes.len() || bytes[idx + 1].is_ascii_whitespace()) {
            let key = trimmed[..idx].trim();
            let rest = trimmed[idx + 1..].trim();
            return Some((key, rest));
        }
    }
    None
}

/// Strips a trailing `# comment` outside quotes.
fn strip_inline_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return s[..i].trim_end();
        }
        i += 1;
    }
    s.trim_end()
}

fn find_job_blocks(lines: &[LineSlice<'_>]) -> Vec<JobBlock> {
    let mut jobs_line = None;
    let mut jobs_indent = 0;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.text.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = leading_spaces(line.text);
        if indent == 0 {
            if let Some((key, _)) = split_yaml_mapping_key(trimmed) {
                if unquote_yaml_key(key) == "jobs" {
                    jobs_line = Some(idx);
                    jobs_indent = indent;
                    break;
                }
            }
        }
    }
    let Some(jobs_idx) = jobs_line else {
        return Vec::new();
    };

    // Determine end of `jobs:` section.
    let mut jobs_end = lines.len();
    for (idx, line) in lines.iter().enumerate().skip(jobs_idx + 1) {
        let trimmed = line.text.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if leading_spaces(line.text) <= jobs_indent {
            jobs_end = idx;
            break;
        }
    }

    // Find job key indent from first mapping line inside `jobs:`.
    let mut job_key_indent = None;
    for line in &lines[jobs_idx + 1..jobs_end] {
        let trimmed = line.text.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        job_key_indent = Some(leading_spaces(line.text));
        break;
    }
    let Some(j_indent) = job_key_indent else {
        return Vec::new();
    };

    let mut headers: Vec<(usize, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate().take(jobs_end).skip(jobs_idx + 1) {
        let trimmed = line.text.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if leading_spaces(line.text) == j_indent {
            if let Some((key, _)) = split_yaml_mapping_key(trimmed) {
                headers.push((idx, unquote_yaml_key(key).to_string()));
            }
        }
    }

    let mut blocks = Vec::with_capacity(headers.len());
    for i in 0..headers.len() {
        let (header_line, ref id) = headers[i];
        let body_start = header_line + 1;
        let raw_end = if i + 1 < headers.len() {
            headers[i + 1].0
        } else {
            jobs_end
        };
        // Trim trailing blank/comment lines so they stay attached to the next job.
        let mut body_end = raw_end;
        while body_end > body_start {
            let t = lines[body_end - 1].text.trim();
            if t.is_empty() || t.starts_with('#') {
                body_end -= 1;
            } else {
                break;
            }
        }
        blocks.push(JobBlock {
            id: id.clone(),
            header_line,
            body_start,
            body_end,
        });
    }
    blocks
}

/// Strips a single outer `${{ ... }}` wrapper if it spans the entire expression.
fn strip_outer_expression(expr: &str) -> String {
    let t = expr.trim();
    if let Some(inner) = t.strip_prefix("${{").and_then(|s| s.strip_suffix("}}")) {
        // Only strip when there is no closing `}}` earlier in the expression.
        if !inner.contains("}}") {
            return inner.trim().to_string();
        }
    }
    t.to_string()
}

const GUARD_PREFIX: &str = "false && (";

fn decode_yaml_scalar(raw: &str) -> Option<String> {
    let docs = yaml_rust2::YamlLoader::load_from_str(raw).ok()?;
    match docs.first()? {
        yaml_rust2::Yaml::String(s) => Some(s.clone()),
        yaml_rust2::Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Quotes only when a plain scalar would be misread as a mapping or a comment.
fn encode_yaml_scalar(value: &str) -> String {
    if value.contains(": ") || value.contains(" #") || value.ends_with(':') {
        format!("'{}'", value.replace('\'', "''"))
    } else {
        value.to_string()
    }
}

/// What the local runner should execute for a committed workflow.
///
/// The guard comment in the YAML is the routing record. It travels with the commit, so
/// GitHub and every Priism Actions machine agree on who owns a job without sharing any state.
/// Returns the YAML with each guarded job's original condition restored, plus the ids of
/// those jobs. A guard that no longer starts with `false` runs on GitHub, so it is not local.
pub fn local_view(yaml: &str) -> (String, Vec<String>) {
    let lines = split_lines_preserving_endings(yaml);
    let mut routed = Vec::new();
    let mut replacements: Vec<(usize, Option<String>)> = Vec::new();
    for block in find_job_blocks(&lines) {
        let mut prop_indent = None;
        for idx in block.body_start..block.body_end {
            let text = lines[idx].text;
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = leading_spaces(text);
            if indent != *prop_indent.get_or_insert(indent) {
                continue;
            }
            let Some((key, rest)) = split_yaml_mapping_key(trimmed) else {
                continue;
            };
            let value = strip_inline_comment(rest);
            if unquote_yaml_key(key) != "if" || !rest[value.len()..].contains(ROUTED_LOCAL_MARKER) {
                continue;
            }
            let Some(guard) = decode_yaml_scalar(value) else {
                continue;
            };
            if guard == "false" {
                replacements.push((idx, None));
            } else if let Some(inner) = guard
                .strip_prefix(GUARD_PREFIX)
                .and_then(|s| s.strip_suffix(')'))
            {
                let quoted = inner.replace('\'', "''");
                replacements.push((idx, Some(format!("{}if: '{quoted}'", " ".repeat(indent)))));
            } else {
                continue;
            }
            routed.push(block.id.clone());
        }
    }
    if routed.is_empty() {
        return (yaml.to_string(), routed);
    }
    let mut out = String::with_capacity(yaml.len());
    for (idx, line) in lines.iter().enumerate() {
        match replacements.iter().find(|(i, _)| *i == idx) {
            Some((_, None)) => continue,
            Some((_, Some(text))) => out.push_str(text),
            None => out.push_str(line.text),
        }
        out.push_str(line.eol);
    }
    (out, routed)
}

fn patch_workflow_yaml(
    yaml: &str,
    selected_jobs: &[String],
) -> Result<(String, Vec<MovedJobEntry>), String> {
    let lines = split_lines_preserving_endings(yaml);
    let blocks = find_job_blocks(&lines);
    let selected_set: BTreeSet<&str> = selected_jobs.iter().map(String::as_str).collect();

    // Pre-validate every selected job exists in raw YAML and is not already routed.
    let mut actions: Vec<(usize, Option<usize>, String, String, Option<String>)> = Vec::new();
    // tuple: (header_line, replace_line_idx, job_id, replacement_text, original_condition)
    for job_id in selected_jobs {
        let block = blocks
            .iter()
            .find(|b| b.id == *job_id)
            .ok_or_else(|| format!("Job '{job_id}' block not found in YAML."))?;

        let mut prop_indent: Option<usize> = None;
        let mut existing_if: Option<(usize, String, Option<String>)> = None;

        for (line_idx, line) in lines
            .iter()
            .enumerate()
            .take(block.body_end)
            .skip(block.body_start)
        {
            let trimmed = line.text.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = leading_spaces(line.text);
            let p_indent = *prop_indent.get_or_insert(indent);
            if indent == p_indent {
                if let Some((key, rest)) = split_yaml_mapping_key(trimmed) {
                    if unquote_yaml_key(key) == "if" {
                        if line.text.contains(ROUTED_LOCAL_MARKER) {
                            return Err(format!(
                                "Job '{job_id}' is already routed to Priism Actions ({ROUTED_LOCAL_MARKER}); refusing to double-patch."
                            ));
                        }
                        let raw_cond = strip_inline_comment(rest).trim();
                        if raw_cond.is_empty()
                            || raw_cond.starts_with('|')
                            || raw_cond.starts_with('>')
                        {
                            return Err(format!(
                                "Job '{job_id}' uses a multiline block scalar for 'if:'; refusing unsafe patch."
                            ));
                        }
                        let indent_str = " ".repeat(p_indent);
                        let condition = decode_yaml_scalar(raw_cond).ok_or_else(|| {
                            format!("Job '{job_id}' has an 'if:' that is not a single-line value; refusing unsafe patch.")
                        })?;
                        let inner = strip_outer_expression(&condition);
                        let guard = encode_yaml_scalar(&format!("{GUARD_PREFIX}{inner})"));
                        let patched = format!(
                            "{indent_str}if: {guard} # {ROUTED_LOCAL_MARKER} job={job_id}"
                        );
                        existing_if = Some((line_idx, patched, Some(condition)));
                    }
                }
            }
        }

        if let Some((line_idx, replacement, orig_cond)) = existing_if {
            actions.push((
                block.header_line,
                Some(line_idx),
                job_id.clone(),
                replacement,
                orig_cond,
            ));
        } else {
            let p_indent = prop_indent.unwrap_or(leading_spaces(lines[block.header_line].text) + 2);
            let indent_str = " ".repeat(p_indent);
            let inserted = format!("{indent_str}if: false # {ROUTED_LOCAL_MARKER} job={job_id}");
            actions.push((block.header_line, None, job_id.clone(), inserted, None));
        }
    }

    // Build patched YAML line-by-line preserving every untouched line byte-for-byte.
    let mut out = String::with_capacity(yaml.len() + selected_jobs.len() * 64);
    for (idx, line) in lines.iter().enumerate() {
        if let Some((_, Some(_), _, replacement, _)) = actions.iter().find(|a| a.1 == Some(idx)) {
            out.push_str(replacement);
            out.push_str(line.eol);
            continue;
        }
        out.push_str(line.text);
        out.push_str(line.eol);

        if let Some((_, None, _, inserted, _)) =
            actions.iter().find(|a| a.1.is_none() && a.0 == idx)
        {
            let eol = if line.eol.is_empty() { "\n" } else { line.eol };
            out.push_str(inserted);
            out.push_str(eol);
        }
    }

    let moved_entries = actions
        .into_iter()
        .filter(|a| selected_set.contains(a.2.as_str()))
        .map(|(_, _, job_id, _, original_condition)| MovedJobEntry {
            job_id,
            previous_backend: JobBackend::GitHubHosted,
            active_backend: JobBackend::PriismLocal,
            original_condition,
        })
        .collect();

    Ok((out, moved_entries))
}

/// Builds a concise, human-readable unified diff between `before` and `after`.
fn build_unified_diff(workflow_path: &str, before: &str, after: &str) -> String {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    // Minimal Myers-like diff using common prefix/suffix per hunk works cleanly for
    // our surgical line replacements and insertions.
    let mut ops: Vec<(char, String)> = Vec::new();
    let mut oi = 0;
    let mut ni = 0;
    while oi < old_lines.len() || ni < new_lines.len() {
        if oi < old_lines.len() && ni < new_lines.len() && old_lines[oi] == new_lines[ni] {
            ops.push((' ', old_lines[oi].to_string()));
            oi += 1;
            ni += 1;
        } else if ni + 1 < new_lines.len()
            && oi < old_lines.len()
            && old_lines[oi] == new_lines[ni + 1]
        {
            // Single-line insertion.
            ops.push(('+', new_lines[ni].to_string()));
            ni += 1;
        } else if oi < old_lines.len() && ni < new_lines.len() {
            // Single-line replacement.
            ops.push(('-', old_lines[oi].to_string()));
            ops.push(('+', new_lines[ni].to_string()));
            oi += 1;
            ni += 1;
        } else if oi < old_lines.len() {
            ops.push(('-', old_lines[oi].to_string()));
            oi += 1;
        } else {
            ops.push(('+', new_lines[ni].to_string()));
            ni += 1;
        }
    }

    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, (tag, _))| *tag != ' ')
        .map(|(i, _)| i)
        .collect();
    if changed_indices.is_empty() {
        return String::new();
    }

    let context = 3usize;
    let mut out = String::new();
    out.push_str(&format!("--- a/{workflow_path}\n"));
    out.push_str(&format!("+++ b/{workflow_path}\n"));

    let mut group_start = 0;
    while group_start < changed_indices.len() {
        let first = changed_indices[group_start];
        let mut last = first;
        let mut group_end = group_start + 1;
        while group_end < changed_indices.len()
            && changed_indices[group_end] <= last + context * 2 + 1
        {
            last = changed_indices[group_end];
            group_end += 1;
        }

        let hunk_start = first.saturating_sub(context);
        let hunk_end = (last + context + 1).min(ops.len());

        let old_start = ops[..hunk_start].iter().filter(|(t, _)| *t != '+').count() + 1;
        let old_count = ops[hunk_start..hunk_end]
            .iter()
            .filter(|(t, _)| *t != '+')
            .count();
        let new_start = ops[..hunk_start].iter().filter(|(t, _)| *t != '-').count() + 1;
        let new_count = ops[hunk_start..hunk_end]
            .iter()
            .filter(|(t, _)| *t != '-')
            .count();

        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for (tag, text) in &ops[hunk_start..hunk_end] {
            out.push(*tag);
            out.push_str(text);
            out.push('\n');
        }
        group_start = group_end;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `runs-on` label for this machine, so warnings do not depend on the test host.
    fn on_this_host(yaml: &str) -> String {
        let label = match current_host_os() {
            HostOs::Windows => "windows-latest",
            HostOs::Macos => "macos-latest",
            _ => "ubuntu-latest",
        };
        yaml.replace("ubuntu-latest", label)
    }

    const BASIC_WORKFLOW_TEMPLATE: &str = r#"# Top-level comment preserved verbatim
name: CI
on:
  push:
    branches: [main]

jobs:
  # Check job comment
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo "checking"

  # Unrelated job stays byte-for-byte identical
  lint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo "linting"
"#;

    #[test]
    fn surgical_patch_preserves_comments_and_unrelated_jobs() {
        let basic_workflow = on_this_host(BASIC_WORKFLOW_TEMPLATE);
        let basic_workflow = basic_workflow.as_str();
        let plan = preview_migration(
            ".github/workflows/ci.yml",
            basic_workflow,
            &["check".to_string()],
            &[],
        )
        .expect("preview should succeed");

        assert!(plan.safe_to_apply);
        assert_eq!(plan.selected_jobs, vec!["check"]);
        assert_eq!(plan.untouched_jobs, vec!["lint"]);
        assert_eq!(plan.offline_policy, OFFLINE_POLICY);

        // Comments and untouched job remain verbatim.
        assert!(plan
            .patched_yaml
            .contains("# Top-level comment preserved verbatim\n"));
        assert!(plan.patched_yaml.contains("  # Check job comment\n"));
        assert!(plan
            .patched_yaml
            .contains("  # Unrelated job stays byte-for-byte identical\n"));
        assert!(plan
            .patched_yaml
            .contains("    if: false # priism-actions:routed=local job=check\n"));
        assert!(plan.unified_diff.contains("--- a/.github/workflows/ci.yml"));
        assert!(plan.unified_diff.contains("+++ b/.github/workflows/ci.yml"));
        assert!(plan
            .unified_diff
            .contains("+    if: false # priism-actions:routed=local job=check"));

        // Double-patching an already-routed job is refused cleanly.
        let err = preview_migration(
            ".github/workflows/ci.yml",
            &plan.patched_yaml,
            &["check".to_string()],
            &[],
        )
        .expect_err("double-patch must fail");
        assert!(err.contains("already routed"));
    }

    #[test]
    fn surgical_patch_wraps_existing_if_and_strips_outer_expr() {
        let yaml = r#"name: CI
on: [push]
jobs:
  build:
    if: ${{ github.event_name == 'push' }}
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo ok
"#;
        let plan = preview_migration(
            ".github/workflows/ci.yml",
            yaml,
            &["build".to_string()],
            &[],
        )
        .expect("preview should succeed");

        assert!(plan.patched_yaml.contains(
            "    if: false && (github.event_name == 'push') # priism-actions:routed=local job=build\n"
        ));
        assert_eq!(plan.moved_entries.len(), 1);
        assert_eq!(
            plan.moved_entries[0].original_condition.as_deref(),
            Some("${{ github.event_name == 'push' }}")
        );
    }

    #[test]
    fn safety_analyzer_emits_all_six_warning_codes() {
        let yaml = r#"name: CI
on:
  push:
    branches: [main]
  release:
    types: [published]
jobs:
  check:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        os: [ubuntu-latest]
    steps:
      - uses: actions/checkout@v4
      - run: echo ok

  deploy:
    needs: check
    runs-on: ubuntu-latest
    permissions:
      contents: write
    environment: production
    steps:
      - uses: actions/checkout@v4
      - run: echo "${{ secrets.DEPLOY_TOKEN }}"

  unsupported:
    runs-on: ubuntu-latest
    steps:
      - uses: some-third-party/custom-action@v1
"#;
        let plan = preview_migration(
            ".github/workflows/ci.yml",
            yaml,
            &[
                "check".to_string(),
                "deploy".to_string(),
                "unsupported".to_string(),
            ],
            &["check".to_string()],
        )
        .expect("preview should succeed");

        let codes: BTreeSet<String> = plan
            .warnings
            .iter()
            .map(|w| format!("{:?}", w.code))
            .collect();

        assert!(codes.contains("UnownedOrUnsupportedTrigger"));
        assert!(codes.contains("RequiredStatusCheck"));
        assert!(codes.contains("DynamicOrMatrixJob"));
        assert!(codes.contains("DeploymentOrWriteJob"));
        assert!(codes.contains("UnsupportedJobCondition"));

        // Verify blocking flags on DeploymentOrWriteJob and UnsupportedJobCondition.
        assert!(!plan.safe_to_apply);
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.code == MigrationWarningCode::DeploymentOrWriteJob && w.blocking));
        assert!(plan
            .warnings
            .iter()
            .any(|w| w.code == MigrationWarningCode::UnsupportedJobCondition && w.blocking));

        // DownstreamNeedsDependency fires when downstream `deploy` is NOT selected.
        let plan_with_downstream = preview_migration(
            ".github/workflows/ci.yml",
            yaml,
            &["check".to_string()],
            &["check".to_string()],
        )
        .expect("preview should succeed");
        assert!(plan_with_downstream.warnings.iter().any(|w| w.code
            == MigrationWarningCode::DownstreamNeedsDependency
            && w.job_id.as_deref() == Some("deploy")));
    }

    #[test]
    fn apply_rejects_bad_digest_drift_and_blocking_warnings() {
        let basic_workflow = on_this_host(BASIC_WORKFLOW_TEMPLATE);
        let basic_workflow = basic_workflow.as_str();
        let dir = tempfile::tempdir().expect("tempdir");
        let wf = dir.path().join("ci.yml");
        let state = dir.path().join("state");
        fs::write(&wf, basic_workflow).expect("write workflow");

        let plan = preview_migration(
            wf.to_str().unwrap(),
            basic_workflow,
            &["check".to_string()],
            &[],
        )
        .expect("preview");

        // Wrong digest rejected.
        let err = apply_migration_switch(&wf, &state, &plan, "wrong-digest", false, 100)
            .expect_err("wrong digest must fail");
        assert!(err.contains("Approval digest mismatch"));

        // Drift rejected.
        let drifted = format!("{basic_workflow}\n# drifted\n");
        fs::write(&wf, &drifted).expect("drift workflow");
        let err = apply_migration_switch(&wf, &state, &plan, &plan.preview_digest, false, 100)
            .expect_err("drift must fail");
        assert!(err.contains("drifted"));

        // Restore original content, test blocking warning rejection.
        fs::write(&wf, basic_workflow).expect("restore");
        let mut blocked_plan = plan.clone();
        blocked_plan.warnings.push(MigrationWarning {
            code: MigrationWarningCode::DeploymentOrWriteJob,
            blocking: true,
            job_id: Some("check".to_string()),
            message: "writes secrets".to_string(),
        });
        let err = apply_migration_switch(
            &wf,
            &state,
            &blocked_plan,
            &blocked_plan.preview_digest,
            true,
            100,
        )
        .expect_err("blocking warning must fail even with allow_warnings=true");
        assert!(err.contains("blocked"));
    }

    #[test]
    fn apply_and_rollback_restore_exact_bytes_and_flip_routing_state() {
        let basic_workflow = on_this_host(BASIC_WORKFLOW_TEMPLATE);
        let basic_workflow = basic_workflow.as_str();
        let dir = tempfile::tempdir().expect("tempdir");
        let wf = dir.path().join("ci.yml");
        let state = dir.path().join("state");
        fs::write(&wf, basic_workflow).expect("write workflow");

        let wf_key = wf.to_str().unwrap();
        let plan = preview_migration(wf_key, basic_workflow, &["check".to_string()], &[])
            .expect("preview");

        let record = apply_migration_switch(&wf, &state, &plan, &plan.preview_digest, false, 1000)
            .expect("apply should succeed");
        assert_eq!(record.state, SwitchState::Active);
        assert_eq!(fs::read_to_string(&wf).unwrap(), plan.patched_yaml);

        let table = load_routing_table(&state).expect("load routing");
        assert_eq!(
            table.active_backend_for(wf_key, "check"),
            JobBackend::PriismLocal
        );
        assert_eq!(
            table.active_backend_for(wf_key, "lint"),
            JobBackend::GitHubHosted
        );

        // Manual edit must block rollback to avoid clobbering changes.
        let edited = format!("{}\n# manual edit\n", plan.patched_yaml);
        fs::write(&wf, &edited).expect("edit workflow");
        let err = rollback_migration_switch(&wf, &state, &record.switch_id, 1005)
            .expect_err("rollback must refuse clobbering manual edit");
        assert!(err.contains("modified after switch"));

        // Restore patched YAML and perform clean rollback.
        fs::write(&wf, &plan.patched_yaml).expect("restore patched");
        let rolled = rollback_migration_switch(&wf, &state, &record.switch_id, 1010)
            .expect("rollback should succeed");
        assert_eq!(rolled.state, SwitchState::RolledBack);
        assert_eq!(fs::read_to_string(&wf).unwrap(), basic_workflow);

        let table_after = load_routing_table(&state).expect("load routing after rollback");
        assert_eq!(
            table_after.active_backend_for(wf_key, "check"),
            JobBackend::GitHubHosted
        );
        assert!(table_after.active_moved_job(wf_key, "check").is_none());
    }

    #[test]
    fn failed_switch_on_unwritable_state_dir_restores_exact_original_yaml() {
        let basic_workflow = on_this_host(BASIC_WORKFLOW_TEMPLATE);
        let basic_workflow = basic_workflow.as_str();
        let dir = tempfile::tempdir().expect("tempdir");
        let wf = dir.path().join("ci.yml");
        let state = dir.path().join("state");
        fs::write(&wf, basic_workflow).expect("write workflow");

        let plan = preview_migration(
            wf.to_str().unwrap(),
            basic_workflow,
            &["check".to_string()],
            &[],
        )
        .expect("preview");

        // Injected fault right when routing.json is written, proving the workflow
        // WAS patched on disk before failure and is automatically restored byte-for-byte.
        let mut saw_patched_before_failure = false;
        let err = apply_migration_switch_with_saver(
            &wf,
            &state,
            &plan,
            &plan.preview_digest,
            false,
            2000,
            |_dir, _table| {
                let on_disk = fs::read_to_string(&wf).expect("read patched workflow");
                saw_patched_before_failure = on_disk.contains(ROUTED_LOCAL_MARKER);
                Err("injected routing.json write failure".to_string())
            },
        )
        .expect_err("apply must fail when routing state write fails");

        assert!(
            saw_patched_before_failure,
            "expected patched YAML on disk before injected save failure"
        );
        assert!(err.contains("restored original workflow YAML (state: failed)"));

        // Verify original workflow YAML was restored byte-for-byte with zero partial state.
        let after = fs::read_to_string(&wf).expect("read workflow after failure");
        assert_eq!(after, basic_workflow);
        assert!(!after.contains(ROUTED_LOCAL_MARKER));
        assert!(!state.join(ROUTING_TABLE_FILE).exists());
    }

    #[test]
    fn format_migration_plan_text_includes_key_fields() {
        let basic_workflow = on_this_host(BASIC_WORKFLOW_TEMPLATE);
        let basic_workflow = basic_workflow.as_str();
        let plan = preview_migration(
            ".github/workflows/ci.yml",
            basic_workflow,
            &["check".to_string()],
            &[],
        )
        .expect("preview");
        let text = format_migration_plan_text(&plan);
        assert!(text.contains(".github/workflows/ci.yml"));
        assert!(text.contains(&plan.preview_digest));
        assert!(text.contains(OFFLINE_POLICY));
        assert!(text.contains("check"));
        assert!(text.contains("lint"));
    }

    #[test]
    fn quoted_conditions_round_trip_between_github_and_local() {
        for condition in [
            r#""github.ref == 'refs/heads/main'""#,
            "${{ github.event_name == 'push' }}",
            "\"contains(github.ref, 'a: b # c')\"",
        ] {
            let yaml = format!(
                "on: push\njobs:\n  build:\n    if: {condition}\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n"
            );
            let source = || WorkflowSource::File { path: "ci.yml".into() };
            let before = plan_workflow_yaml(source(), &yaml).jobs[0].condition.clone().unwrap();
            let plan = preview_migration("ci.yml", &yaml, &["build".into()], &[]).unwrap();

            // A quote left inside the guard would make GitHub reject the whole workflow.
            let hosted = plan_workflow_yaml(source(), &plan.patched_yaml);
            assert_eq!(
                hosted.jobs[0].condition.as_deref(),
                Some(format!("false && ({})", strip_outer_expression(&before)).as_str())
            );
            let (local, routed) = local_view(&plan.patched_yaml);
            assert_eq!(routed, ["build"]);
            assert_eq!(
                plan_workflow_yaml(source(), &local).jobs[0].condition.as_deref(),
                Some(strip_outer_expression(&before).as_str())
            );
        }
    }

    #[test]
    fn approval_does_not_carry_over_when_required_checks_are_dropped() {
        let jobs = ["check".to_string()];
        let gated =
            preview_migration("ci.yml", BASIC_WORKFLOW_TEMPLATE, &jobs, &["check".into()]).unwrap();
        let ungated = preview_migration("ci.yml", BASIC_WORKFLOW_TEMPLATE, &jobs, &[]).unwrap();
        assert!(!gated.safe_to_apply);
        assert_ne!(gated.preview_digest, ungated.preview_digest);
    }

    #[test]
    fn refuses_a_job_whose_upstream_stays_on_github() {
        let yaml = "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n  test:\n    needs: build\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n";
        let blocked = preview_migration("ci.yml", yaml, &["test".into()], &[]).unwrap();
        assert!(!blocked.safe_to_apply);
        let both =
            preview_migration("ci.yml", yaml, &["build".into(), "test".into()], &[]).unwrap();
        assert!(both.safe_to_apply);
    }
}
