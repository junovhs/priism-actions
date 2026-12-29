//! Desktop Tauri IPC commands for workflow discovery, pre-flight tool checks,
//! digest-verified migration switching, and live step progress streaming.

use crate::workflow::exec::{ActiveRunProgress, ACTIVE_PROGRESS_FILE, PROGRESS_EVENT_NAME};
use crate::workflow::migration::{
    apply_migration_switch, load_routing_table, local_view, preview_migration,
    rollback_migration_switch, MigrationPlan, RoutingTable, SwitchRecord,
};
use crate::workflow::snapshot::{
    archive_workflow_paths, dir_workflow_paths, git_workflow_paths, validate_direct_workflow_path,
    SnapshotRequest, DEFAULT_WORKFLOW_PATH, MAX_WORKFLOW_BYTES,
};
use crate::workflow::toolchain::{
    preflight_workflow, HostToolResolver, JobSummary, PreflightReport, WorkflowSummary,
};
use crate::workflow::{plan_from_snapshot, plan_workflow_yaml, TriggerSpec, WorkflowPlan, WorkflowSource};
use crate::{github, isolation, runner, valid};
use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;
use tauri::Emitter;

fn trigger_labels(triggers: &[TriggerSpec]) -> Vec<String> {
    triggers
        .iter()
        .map(|t| match t {
            TriggerSpec::Push(_) => "push".to_owned(),
            TriggerSpec::PullRequest(_) => "pull_request".to_owned(),
            TriggerSpec::WorkflowDispatch { .. } => "workflow_dispatch".to_owned(),
            TriggerSpec::Schedule { .. } => "schedule".to_owned(),
            TriggerSpec::Unsupported { event_name } => event_name.clone(),
        })
        .collect()
}

pub(crate) fn summarize_plan(path: &str, plan: &WorkflowPlan) -> WorkflowSummary {
    let routed_local = plan.default_job_selection().unwrap_or_default();
    let jobs = plan
        .jobs
        .iter()
        .map(|j| JobSummary {
            id: j.id.clone(),
            name: j.name.clone(),
            host_os: j.runner.host_os,
            launchable: j.launchable,
            needs: j.needs.clone(),
            routed_local: routed_local.contains(&j.id),
        })
        .collect();
    let error = if !plan.launchable && plan.jobs.is_empty() {
        plan.diagnostics.first().map(|d| d.message.clone())
    } else {
        None
    };
    WorkflowSummary {
        path: path.to_owned(),
        name: plan.name.clone(),
        launchable: plan.launchable,
        triggers: trigger_labels(&plan.triggers),
        routed_local,
        jobs,
        error,
    }
}

fn error_summary(path: &str, error: String) -> WorkflowSummary {
    WorkflowSummary {
        path: path.to_owned(),
        name: None,
        launchable: false,
        triggers: Vec::new(),
        routed_local: Vec::new(),
        jobs: Vec::new(),
        error: Some(error),
    }
}

fn fetch_github_workflow_yaml(repo: &str, revision: Option<&str>, workflow_path: &str) -> Result<String, String> {
    if !valid(repo) {
        return Err("Use owner/repository.".to_owned());
    }
    let workflow_path = validate_direct_workflow_path(workflow_path)?;
    let query = match revision.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => {
            if !r.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b)) {
                return Err("Invalid git revision.".to_owned());
            }
            format!("repos/{repo}/contents/{workflow_path}?ref={r}")
        }
        None => format!("repos/{repo}/contents/{workflow_path}"),
    };
    let bytes = github::api(&[&query, "-H", "Accept: application/vnd.github.raw+json"], 30)?;
    if bytes.len() as u64 > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{workflow_path}' exceeds the {MAX_WORKFLOW_BYTES} byte limit."
        ));
    }
    String::from_utf8(bytes)
        .map_err(|e| format!("Workflow file '{workflow_path}' is not valid UTF-8: {e}"))
}

fn list_github_workflow_paths(repo: &str, revision: Option<&str>) -> Result<Vec<String>, String> {
    if !valid(repo) {
        return Err("Use owner/repository.".to_owned());
    }
    let query = match revision.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => {
            if !r.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b)) {
                return Err("Invalid git revision.".to_owned());
            }
            format!("repos/{repo}/contents/.github/workflows?ref={r}")
        }
        None => format!("repos/{repo}/contents/.github/workflows"),
    };
    let bytes = match github::api(&[&query], 30) {
        Ok(b) => b,
        Err(msg) if msg.contains("404") || msg.contains("Not Found") => return Ok(Vec::new()),
        Err(msg) => return Err(msg),
    };
    let entries: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid GitHub contents response: {e}"))?;
    let Some(arr) = entries.as_array() else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for entry in arr {
        if entry.get("type").and_then(|v| v.as_str()) != Some("file") {
            continue;
        }
        let Some(p) = entry.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        if !(p.ends_with(".yml") || p.ends_with(".yaml")) {
            continue;
        }
        if validate_direct_workflow_path(p).is_ok() {
            paths.push(p.to_owned());
        }
    }
    paths.sort();
    Ok(paths)
}

pub(crate) fn workflow_list_from_dir(dir: &str) -> Result<Vec<WorkflowSummary>, String> {
    let paths = dir_workflow_paths(dir)?;
    let root = Path::new(dir);
    let mut out = Vec::with_capacity(paths.len());
    for wf_path in paths {
        let full = root.join(&wf_path);
        let req = SnapshotRequest::File {
            path: full.to_string_lossy().into_owned(),
        };
        match plan_from_snapshot(&req) {
            Ok(plan) => out.push(summarize_plan(&wf_path, &plan)),
            Err(e) => out.push(error_summary(&wf_path, e)),
        }
    }
    Ok(out)
}

fn workflow_list_inner(
    source_kind: &str,
    path: &str,
    revision: Option<&str>,
) -> Result<Vec<WorkflowSummary>, String> {
    match source_kind {
        "git" | "git_snapshot" | "git_commit" => {
            let rev = revision
                .filter(|r| !r.trim().is_empty())
                .ok_or("Missing git revision.")?;
            let paths = git_workflow_paths(path, rev)?;
            let mut out = Vec::with_capacity(paths.len());
            for wf_path in paths {
                let req = SnapshotRequest::GitCommit {
                    repo_path: path.to_owned(),
                    revision: rev.to_owned(),
                    workflow_path: wf_path.clone(),
                };
                match plan_from_snapshot(&req) {
                    Ok(plan) => out.push(summarize_plan(&wf_path, &plan)),
                    Err(e) => out.push(error_summary(&wf_path, e)),
                }
            }
            Ok(out)
        }
        "archive" => {
            let paths = archive_workflow_paths(Path::new(path))?;
            let mut out = Vec::with_capacity(paths.len());
            for wf_path in paths {
                let req = SnapshotRequest::Archive {
                    archive_path: path.to_owned(),
                    workflow_path: wf_path.clone(),
                };
                match plan_from_snapshot(&req) {
                    Ok(plan) => out.push(summarize_plan(&wf_path, &plan)),
                    Err(e) => out.push(error_summary(&wf_path, e)),
                }
            }
            Ok(out)
        }
        "dir" => workflow_list_from_dir(path),
        "github" => {
            let paths = list_github_workflow_paths(path, revision)?;
            let mut out = Vec::with_capacity(paths.len());
            for wf_path in paths {
                match fetch_github_workflow_yaml(path, revision, &wf_path) {
                    Ok(raw_yaml) => {
                        let (yaml, routed_local) = local_view(&raw_yaml);
                        let mut plan = plan_workflow_yaml(
                            WorkflowSource::Inline {
                                workflow_path: wf_path.clone(),
                            },
                            &yaml,
                        );
                        plan.routed_local = routed_local;
                        out.push(summarize_plan(&wf_path, &plan));
                    }
                    Err(e) => out.push(error_summary(&wf_path, e)),
                }
            }
            Ok(out)
        }
        other => Err(format!(
            "Unsupported source_kind '{other}'. Use git, archive, dir, or github."
        )),
    }
}

#[tauri::command]
pub async fn workflow_list(
    source_kind: String,
    path: String,
    revision: Option<String>,
) -> Result<Vec<WorkflowSummary>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        workflow_list_inner(&source_kind, &path, revision.as_deref())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn workflow_preflight_inner(
    source_kind: &str,
    path: &str,
    revision: Option<&str>,
    workflow_path: Option<&str>,
    selected_jobs: Option<&[String]>,
    allow_unsandboxed: bool,
) -> Result<PreflightReport, String> {
    let resolver = HostToolResolver::default();
    let host = isolation::default_host_check();
    let jailed = !allow_unsandboxed;

    if source_kind == "github" {
        let wf_path = workflow_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_WORKFLOW_PATH);
        let raw_yaml = fetch_github_workflow_yaml(path, revision, wf_path)?;
        let (yaml, routed_local) = local_view(&raw_yaml);
        let mut plan = plan_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: wf_path.to_owned(),
            },
            &yaml,
        );
        plan.routed_local = routed_local;
        return Ok(preflight_workflow(
            &plan,
            None,
            selected_jobs,
            jailed,
            &resolver,
            host.as_ref(),
        ));
    }

    let req = crate::build_snapshot_request(
        source_kind.to_owned(),
        path.to_owned(),
        revision.map(str::to_owned),
        workflow_path.map(str::to_owned),
    )?;
    let plan = plan_from_snapshot(&req)?;
    Ok(preflight_workflow(
        &plan,
        Some(&req),
        selected_jobs,
        jailed,
        &resolver,
        host.as_ref(),
    ))
}

#[tauri::command]
pub async fn workflow_preflight(
    source_kind: String,
    path: String,
    revision: Option<String>,
    workflow_path: Option<String>,
    selected_jobs: Option<Vec<String>>,
    allow_unsandboxed: Option<bool>,
) -> Result<PreflightReport, String> {
    tauri::async_runtime::spawn_blocking(move || {
        workflow_preflight_inner(
            &source_kind,
            &path,
            revision.as_deref(),
            workflow_path.as_deref(),
            selected_jobs.as_deref(),
            allow_unsandboxed.unwrap_or(false),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

fn validate_local_workflow_location(workflow_path: &str) -> Result<String, String> {
    let trimmed = workflow_path.trim();
    if trimmed.is_empty() {
        return Err("Workflow file path must not be empty.".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("Workflow file path must not contain NUL bytes.".to_owned());
    }
    let p = Path::new(trimmed);
    let file_name = p
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("Invalid workflow file path '{trimmed}'."))?;
    if !(file_name.ends_with(".yml") || file_name.ends_with(".yaml")) {
        return Err(format!(
            "Workflow file '{trimmed}' must end with .yml or .yaml."
        ));
    }
    let workflows_dir = p.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str());
    let github_dir = p
        .parent()
        .and_then(|d| d.parent())
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str());
    if workflows_dir != Some("workflows") || github_dir != Some(".github") {
        return Err(format!(
            "Workflow file '{trimmed}' must be directly inside .github/workflows/."
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_local_workflow_file(workflow_path: &str) -> Result<String, String> {
    let trimmed = validate_local_workflow_location(workflow_path)?;
    let p = Path::new(&trimmed);
    let meta = fs::metadata(p).map_err(|e| format!("Cannot access '{trimmed}': {e}"))?;
    if !meta.is_file() {
        return Err(format!("'{trimmed}' is not a regular file."));
    }
    if meta.len() > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{trimmed}' exceeds the {MAX_WORKFLOW_BYTES} byte limit."
        ));
    }
    fs::read_to_string(p).map_err(|e| format!("Failed to read workflow '{trimmed}': {e}"))
}

#[tauri::command]
pub async fn migration_status() -> Result<RoutingTable, String> {
    tauri::async_runtime::spawn_blocking(|| load_routing_table(&runner::root()))
        .await
        .map_err(|e| e.to_string())?
}

pub(crate) fn migration_preview_inner(
    workflow_path: &str,
    selected_jobs: &[String],
    required_checks: &[String],
) -> Result<MigrationPlan, String> {
    let yaml = validate_local_workflow_file(workflow_path)?;
    preview_migration(workflow_path.trim(), &yaml, selected_jobs, required_checks)
}

#[tauri::command]
pub async fn migration_preview(
    workflow_path: String,
    selected_jobs: Vec<String>,
    required_checks: Vec<String>,
) -> Result<MigrationPlan, String> {
    tauri::async_runtime::spawn_blocking(move || {
        migration_preview_inner(&workflow_path, &selected_jobs, &required_checks)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Security invariant: recomputes `preview_migration` from disk server-side and verifies
/// `approval_digest` against the recomputed digest. Never trusts a `MigrationPlan` from the UI.
pub(crate) fn migration_apply_inner(
    workflow_path: &str,
    state_dir: &Path,
    selected_jobs: &[String],
    required_checks: &[String],
    approval_digest: &str,
    allow_warnings: bool,
    now_secs: u64,
) -> Result<SwitchRecord, String> {
    let trimmed = workflow_path.trim();
    let yaml = validate_local_workflow_file(trimmed)?;
    let plan = preview_migration(trimmed, &yaml, selected_jobs, required_checks)?;
    apply_migration_switch(
        Path::new(trimmed),
        state_dir,
        &plan,
        approval_digest,
        allow_warnings,
        now_secs,
    )
}

#[tauri::command]
pub async fn migration_apply(
    workflow_path: String,
    selected_jobs: Vec<String>,
    required_checks: Vec<String>,
    approval_digest: String,
    allow_warnings: bool,
) -> Result<SwitchRecord, String> {
    tauri::async_runtime::spawn_blocking(move || {
        migration_apply_inner(
            &workflow_path,
            &runner::root(),
            &selected_jobs,
            &required_checks,
            &approval_digest,
            allow_warnings,
            runner::now(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) fn migration_rollback_inner(
    workflow_path: &str,
    state_dir: &Path,
    switch_id: &str,
    now_secs: u64,
) -> Result<SwitchRecord, String> {
    let trimmed = validate_local_workflow_location(workflow_path)?;
    rollback_migration_switch(Path::new(&trimmed), state_dir, switch_id, now_secs)
}

#[tauri::command]
pub async fn migration_rollback(
    workflow_path: String,
    switch_id: String,
) -> Result<SwitchRecord, String> {
    tauri::async_runtime::spawn_blocking(move || {
        migration_rollback_inner(&workflow_path, &runner::root(), &switch_id, runner::now())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Polls `<state_dir>/active-progress.json` every 250ms, comparing raw bytes so fast
/// same-length rewrites are never missed, and emits `workflow-progress` Tauri events.
pub fn spawn_progress_watcher(app: tauri::AppHandle) {
    thread::Builder::new()
        .name("priism-progress-watcher".to_owned())
        .spawn(move || {
            let mut last_bytes: Option<Vec<u8>> = None;
            loop {
                let state_dir = runner::root();
                let path = state_dir.join(ACTIVE_PROGRESS_FILE);
                let current_bytes = fs::read(&path).ok();
                if current_bytes != last_bytes {
                    match &current_bytes {
                        Some(bytes) => {
                            if let Ok(progress) =
                                serde_json::from_slice::<ActiveRunProgress>(bytes)
                            {
                                let _ = app.emit(PROGRESS_EVENT_NAME, Some(&progress));
                            }
                        }
                        None => {
                            let _ = app.emit(
                                PROGRESS_EVENT_NAME,
                                Option::<ActiveRunProgress>::None,
                            );
                        }
                    }
                    last_bytes = current_bytes;
                }
                thread::sleep(Duration::from_millis(250));
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_WF: &str = r#"name: CI
on: [push]
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: echo lint
  test:
    runs-on: ubuntu-latest
    steps:
      - run: echo test
"#;

    #[test]
    fn workflow_list_from_dir_discovers_and_summarizes_workflows() {
        let tmp = tempfile::tempdir().unwrap();
        let wf_dir = tmp.path().join(".github/workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        fs::write(wf_dir.join("ci.yml"), SAMPLE_WF).unwrap();
        fs::write(wf_dir.join("extra.yaml"), "name: Extra\non: workflow_dispatch\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo hi\n").unwrap();
        fs::write(wf_dir.join("README.md"), "ignored").unwrap();

        let summaries = workflow_list_from_dir(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].path, ".github/workflows/ci.yml");
        assert_eq!(summaries[0].name.as_deref(), Some("CI"));
        assert_eq!(summaries[0].triggers, vec!["push"]);
        assert_eq!(summaries[0].jobs.len(), 2);
        assert_eq!(summaries[1].path, ".github/workflows/extra.yaml");
        assert_eq!(summaries[1].name.as_deref(), Some("Extra"));
        assert_eq!(summaries[1].triggers, vec!["workflow_dispatch"]);
    }

    #[test]
    fn migration_apply_rejects_forged_digest_and_drifted_yaml() {
        let tmp = tempfile::tempdir().unwrap();
        let wf_dir = tmp.path().join(".github/workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        let wf_file = wf_dir.join("ci.yml");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(&wf_file, SAMPLE_WF).unwrap();
        let wf_str = wf_file.to_str().unwrap();

        let plan = migration_preview_inner(wf_str, &["lint".to_owned()], &[]).unwrap();
        assert!(plan.safe_to_apply);

        // Forged/mismatched digest must fail.
        let bad = migration_apply_inner(
            wf_str,
            &state_dir,
            &["lint".to_owned()],
            &[],
            "0000000000000000",
            true,
            100,
        );
        assert!(bad.is_err());
        assert_eq!(fs::read_to_string(&wf_file).unwrap(), SAMPLE_WF);

        // Drifted YAML invalidates the original preview digest.
        let drifted = format!("{SAMPLE_WF}# drift\n");
        fs::write(&wf_file, &drifted).unwrap();
        let drift_res = migration_apply_inner(
            wf_str,
            &state_dir,
            &["lint".to_owned()],
            &[],
            &plan.preview_digest,
            true,
            101,
        );
        assert!(drift_res.is_err());
        assert_eq!(fs::read_to_string(&wf_file).unwrap(), drifted);
    }

    #[test]
    fn migration_rejects_files_outside_github_workflows() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("ci.yml");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(&outside, SAMPLE_WF).unwrap();
        let outside_str = outside.to_str().unwrap();

        assert!(migration_preview_inner(outside_str, &["lint".to_owned()], &[]).is_err());
        assert!(migration_rollback_inner(outside_str, &state_dir, "sw-1", 100).is_err());
        assert!(validate_direct_workflow_path(".env").is_err());
        assert!(validate_direct_workflow_path("README.md").is_err());
        assert!(validate_direct_workflow_path(".github/workflows/sub/ci.yml").is_err());
        assert!(validate_direct_workflow_path(".github/workflows/ci.yml").is_ok());
    }

    #[test]
    fn migration_apply_and_rollback_restore_exact_original_bytes_and_list_marks_routed() {
        let tmp = tempfile::tempdir().unwrap();
        let wf_dir = tmp.path().join(".github/workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        let wf_file = wf_dir.join("ci.yml");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(&wf_file, SAMPLE_WF).unwrap();
        let wf_str = wf_file.to_str().unwrap();

        let plan = migration_preview_inner(wf_str, &["lint".to_owned()], &[]).unwrap();
        let record = migration_apply_inner(
            wf_str,
            &state_dir,
            &["lint".to_owned()],
            &[],
            &plan.preview_digest,
            true,
            100,
        )
        .unwrap();
        let patched = fs::read_to_string(&wf_file).unwrap();
        assert_ne!(patched, SAMPLE_WF);
        assert!(patched.contains("priism-actions:routed=local"));

        // workflow_list_from_dir must report migrated jobs as routed_local.
        let summaries = workflow_list_from_dir(tmp.path().to_str().unwrap()).unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].routed_local, vec!["lint"]);
        assert!(summaries[0].jobs.iter().find(|j| j.id == "lint").unwrap().routed_local);
        assert!(!summaries[0].jobs.iter().find(|j| j.id == "test").unwrap().routed_local);

        let rolled =
            migration_rollback_inner(wf_str, &state_dir, &record.switch_id, 200).unwrap();
        assert_eq!(rolled.switch_id, record.switch_id);
        assert_eq!(fs::read_to_string(&wf_file).unwrap(), SAMPLE_WF);
    }
}
