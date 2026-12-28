use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn priism_bin() -> &'static str {
    env!("CARGO_BIN_EXE_priism-actions")
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(priism_bin())
        .args(args)
        .output()
        .expect("run priism-actions CLI")
}

/// Warnings about a job targeting another OS would block an unattended apply.
const HOST_LABEL: &str = if cfg!(windows) {
    "windows-latest"
} else if cfg!(target_os = "macos") {
    "macos-latest"
} else {
    "ubuntu-latest"
};

fn write_events(path: &Path, delivery_ids: &[&str]) {
    let events: Vec<Value> = delivery_ids
        .iter()
        .map(|id| {
            serde_json::json!({
                "delivery_id": id,
                "event": "push",
                "repository": "example/fixture",
                "sha": "0123456789abcdef0123456789abcdef01234567",
                "ref_name": "refs/heads/main",
                "base_ref": null,
                "head_ref": null,
                "action": null,
                "changed_paths": [],
                "inputs": {},
                "triggered_at": 1700000000,
                "actor": "tester"
            })
        })
        .collect();
    fs::write(path, serde_json::to_vec_pretty(&events).unwrap()).unwrap();
}

#[test]
fn workflow_migrate_full_lifecycle_on_disposable_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let wf_path = dir.path().join("ci.yml");
    let state_dir = dir.path().join("state");
    let wf_str = wf_path.to_str().unwrap();
    let state_str = state_dir.to_str().unwrap();

    let original_yaml = r#"name: Fixture CI
on:
  push:
    branches: [main]
jobs:
  # Keep lint comment intact
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: echo lint
  unit:
    runs-on: ubuntu-latest
    steps:
      - run: echo unit
  deploy:
    runs-on: ubuntu-latest
    needs: [lint]
    permissions:
      contents: write
    steps:
      - run: echo deploy
"#.replace("ubuntu-latest", HOST_LABEL);
    fs::write(&wf_path, &original_yaml).unwrap();

    // (1) Before switch: simulate -> hosted=1, local=0 for every job.
    let ev_before = dir.path().join("ev-before.json");
    write_events(&ev_before, &["d-before-1"]);
    let out = run_cli(&[
        "--workflow-migrate",
        "simulate",
        "--workflow-file",
        wf_str,
        "--events",
        ev_before.to_str().unwrap(),
        "--state-dir",
        state_str,
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["invariants_ok"], true);
    assert_eq!(report["total_hosted_runs"], 3);
    assert_eq!(report["total_local_runs"], 0);
    for j in report["events"][0]["jobs"].as_array().unwrap() {
        assert_eq!(j["hosted"], "run");
        assert_eq!(j["local"], "skip_not_routed");
        assert_eq!(j["total_runs"], 1);
    }

    // (2a) Preview blocking warning on deployment/write job -> exit 2.
    let out = run_cli(&[
        "--workflow-migrate",
        "preview",
        "--workflow-file",
        wf_str,
        "--jobs",
        "deploy",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deploy_plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(deploy_plan["safe_to_apply"], false);
    assert!(deploy_plan["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["code"] == "deployment_or_write_job" && w["blocking"] == true));

    // (2b) Preview warnings on `lint` with `--required-check lint` -> RequiredStatusCheck + DownstreamNeedsDependency block, exit 2.
    let out = run_cli(&[
        "--workflow-migrate",
        "preview",
        "--workflow-file",
        wf_str,
        "--jobs",
        "lint",
        "--required-check",
        "lint",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let warn_plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(warn_plan["safe_to_apply"], false);
    let warn_codes: Vec<&str> = warn_plan["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["code"].as_str().unwrap())
        .collect();
    assert!(
        warn_codes.contains(&"required_status_check"),
        "{warn_codes:?}"
    );
    assert!(
        warn_codes.contains(&"downstream_needs_dependency"),
        "{warn_codes:?}"
    );
    // Preview must never modify the workflow YAML.
    assert_eq!(fs::read_to_string(&wf_path).unwrap(), original_yaml);

    // (2c) Unapproved and wrong-digest `apply` rejected (exit 2), YAML untouched.
    let out = run_cli(&[
        "--workflow-migrate",
        "apply",
        "--workflow-file",
        wf_str,
        "--jobs",
        "lint",
        "--state-dir",
        state_str,
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(fs::read_to_string(&wf_path).unwrap(), original_yaml);

    let out = run_cli(&[
        "--workflow-migrate",
        "apply",
        "--workflow-file",
        wf_str,
        "--jobs",
        "lint",
        "--approve",
        "wrong-digest",
        "--state-dir",
        state_str,
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(fs::read_to_string(&wf_path).unwrap(), original_yaml);

    // (3) Clean preview + approved apply on a workflow with independent jobs (`lint`, `unit`).
    let clean_wf = dir.path().join("clean.yml");
    let clean_str = clean_wf.to_str().unwrap();
    let clean_state = dir.path().join("clean-state");
    let clean_state_str = clean_state.to_str().unwrap();
    let clean_yaml = r#"name: Clean CI
on:
  push:
    branches: [main]
jobs:
  # Moved job comment
  lint:
    runs-on: ubuntu-latest
    steps:
      - run: echo lint
  unit:
    runs-on: ubuntu-latest
    steps:
      - run: echo unit
"#.replace("ubuntu-latest", HOST_LABEL);
    fs::write(&clean_wf, &clean_yaml).unwrap();

    let preview_out = run_cli(&[
        "--workflow-migrate",
        "preview",
        "--workflow-file",
        clean_str,
        "--jobs",
        "lint",
        "--json",
    ]);
    assert_eq!(preview_out.status.code(), Some(0));
    let clean_plan: Value = serde_json::from_slice(&preview_out.stdout).unwrap();
    let digest = clean_plan["preview_digest"].as_str().unwrap();

    let apply_out = run_cli(&[
        "--workflow-migrate",
        "apply",
        "--workflow-file",
        clean_str,
        "--jobs",
        "lint",
        "--approve",
        digest,
        "--state-dir",
        clean_state_str,
        "--json",
    ]);
    assert_eq!(
        apply_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let switch_rec: Value = serde_json::from_slice(&apply_out.stdout).unwrap();
    let switch_id = switch_rec["switch_id"].as_str().unwrap();
    assert_eq!(switch_rec["state"], "active");

    // Simulate online with in-batch duplicate `d-dup`.
    let ev_online = dir.path().join("ev-online.json");
    write_events(&ev_online, &["d-dup", "d-dup"]);
    let sim1 = run_cli(&[
        "--workflow-migrate",
        "simulate",
        "--workflow-file",
        clean_str,
        "--events",
        ev_online.to_str().unwrap(),
        "--runner-status",
        "online",
        "--state-dir",
        clean_state_str,
        "--json",
    ]);
    assert_eq!(sim1.status.code(), Some(0));
    let r1: Value = serde_json::from_slice(&sim1.stdout).unwrap();
    assert_eq!(r1["invariants_ok"], true);
    assert_eq!(r1["total_hosted_runs"], 1);
    assert_eq!(r1["total_local_runs"], 1);

    let first_jobs = r1["events"][0]["jobs"].as_array().unwrap();
    let lint_j = first_jobs.iter().find(|j| j["job_id"] == "lint").unwrap();
    assert_eq!(lint_j["backend_owner"], "priism_local");
    assert_eq!(lint_j["hosted"], "skip_hosted_guard");
    assert_eq!(lint_j["local"], "run");
    assert_eq!(lint_j["total_runs"], 1);

    let unit_j = first_jobs.iter().find(|j| j["job_id"] == "unit").unwrap();
    assert_eq!(unit_j["backend_owner"], "git_hub_hosted");
    assert_eq!(unit_j["hosted"], "run");
    assert_eq!(unit_j["local"], "skip_not_routed");
    assert_eq!(unit_j["total_runs"], 1);

    for j in r1["events"][1]["jobs"].as_array().unwrap() {
        assert_eq!(j["hosted"], "skip_duplicate");
        assert_eq!(j["local"], "skip_duplicate");
        assert_eq!(j["total_runs"], 0);
    }

    // Second CLI invocation with the SAME delivery_id -> persisted dedup via board.json!
    let ev_repeat = dir.path().join("ev-repeat.json");
    write_events(&ev_repeat, &["d-dup"]);
    let sim2 = run_cli(&[
        "--workflow-migrate",
        "simulate",
        "--workflow-file",
        clean_str,
        "--events",
        ev_repeat.to_str().unwrap(),
        "--runner-status",
        "online",
        "--state-dir",
        clean_state_str,
        "--json",
    ]);
    assert_eq!(sim2.status.code(), Some(0));
    let r2: Value = serde_json::from_slice(&sim2.stdout).unwrap();
    assert_eq!(r2["invariants_ok"], true);
    assert_eq!(r2["total_hosted_runs"], 0);
    assert_eq!(r2["total_local_runs"], 0);
    for j in r2["events"][0]["jobs"].as_array().unwrap() {
        assert_eq!(j["hosted"], "skip_duplicate");
        assert_eq!(j["local"], "skip_duplicate");
    }

    // (4) Offline runner: moved job QueuedOffline, 0x hosted, silent_hosted_fallback=false, independent job runs 1x hosted.
    let ev_offline = dir.path().join("ev-offline.json");
    write_events(&ev_offline, &["d-offline-1"]);
    let sim_off = run_cli(&[
        "--workflow-migrate",
        "simulate",
        "--workflow-file",
        clean_str,
        "--events",
        ev_offline.to_str().unwrap(),
        "--runner-status",
        "offline",
        "--state-dir",
        clean_state_str,
        "--json",
    ]);
    assert_eq!(sim_off.status.code(), Some(0));
    let roff: Value = serde_json::from_slice(&sim_off.stdout).unwrap();
    assert_eq!(roff["invariants_ok"], true);
    assert_eq!(roff["total_hosted_runs"], 1);
    assert_eq!(roff["total_local_runs"], 0);
    assert_eq!(roff["total_offline_queued"], 1);
    let off_jobs = roff["events"][0]["jobs"].as_array().unwrap();
    let lint_off = off_jobs.iter().find(|j| j["job_id"] == "lint").unwrap();
    assert_eq!(lint_off["hosted"], "skip_hosted_guard");
    assert_eq!(lint_off["local"], "queued_offline");
    assert_eq!(lint_off["total_runs"], 0);
    assert_eq!(lint_off["silent_hosted_fallback"], false);
    let unit_off = off_jobs.iter().find(|j| j["job_id"] == "unit").unwrap();
    assert_eq!(unit_off["hosted"], "run");
    assert_eq!(unit_off["local"], "skip_not_routed");

    // (5) Failed switch (unwritable state dir): exits 2 AND automatically restores exact original YAML.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fail_wf = dir.path().join("fail.yml");
        let fail_str = fail_wf.to_str().unwrap();
        fs::write(&fail_wf, &clean_yaml).unwrap();
        let ro_state_file = dir.path().join("ro-state");
        fs::create_dir_all(&ro_state_file).unwrap();
        // Make parent dir read-only so routing.json temp file cannot be created.
        fs::set_permissions(&ro_state_file, fs::Permissions::from_mode(0o555)).unwrap();

        let p_out = run_cli(&[
            "--workflow-migrate",
            "preview",
            "--workflow-file",
            fail_str,
            "--jobs",
            "lint",
            "--json",
        ]);
        assert_eq!(p_out.status.code(), Some(0));
        let f_plan: Value = serde_json::from_slice(&p_out.stdout).unwrap();
        let f_digest = f_plan["preview_digest"].as_str().unwrap();

        let a_out = run_cli(&[
            "--workflow-migrate",
            "apply",
            "--workflow-file",
            fail_str,
            "--jobs",
            "lint",
            "--approve",
            f_digest,
            "--state-dir",
            ro_state_file.to_str().unwrap(),
        ]);
        // Restore permissions so tempdir cleanup succeeds.
        let _ = fs::set_permissions(&ro_state_file, fs::Permissions::from_mode(0o755));
        assert_eq!(a_out.status.code(), Some(2));
        // Original YAML bytes restored automatically with zero partial state.
        assert_eq!(fs::read_to_string(&fail_wf).unwrap(), clean_yaml);
        assert!(!ro_state_file.join("routing.json").exists());
    }

    // (6) Unapproved rollback rejected (exit 2); approved rollback restores exact byte-for-byte original YAML.
    let rb_unapproved = run_cli(&[
        "--workflow-migrate",
        "rollback",
        "--workflow-file",
        clean_str,
        "--switch-id",
        switch_id,
        "--state-dir",
        clean_state_str,
    ]);
    assert_eq!(rb_unapproved.status.code(), Some(2));

    let rb_ok = run_cli(&[
        "--workflow-migrate",
        "rollback",
        "--workflow-file",
        clean_str,
        "--switch-id",
        switch_id,
        "--approve",
        "--state-dir",
        clean_state_str,
        "--json",
    ]);
    assert_eq!(
        rb_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rb_ok.stderr)
    );
    let rb_rec: Value = serde_json::from_slice(&rb_ok.stdout).unwrap();
    assert_eq!(rb_rec["state"], "rolled_back");
    assert_eq!(fs::read_to_string(&clean_wf).unwrap(), clean_yaml);

    let ev_after_rb = dir.path().join("ev-after-rb.json");
    write_events(&ev_after_rb, &["d-after-rb"]);
    let sim_rb = run_cli(&[
        "--workflow-migrate",
        "simulate",
        "--workflow-file",
        clean_str,
        "--events",
        ev_after_rb.to_str().unwrap(),
        "--runner-status",
        "online",
        "--state-dir",
        clean_state_str,
        "--json",
    ]);
    assert_eq!(sim_rb.status.code(), Some(0));
    let rrb: Value = serde_json::from_slice(&sim_rb.stdout).unwrap();
    assert_eq!(rrb["invariants_ok"], true);
    assert_eq!(rrb["total_hosted_runs"], 2);
    assert_eq!(rrb["total_local_runs"], 0);
}
