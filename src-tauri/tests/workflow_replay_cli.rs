use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");

fn run_replay_cli(args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--workflow-replay")
        .args(args)
        .output()
        .expect("failed to execute priism-actions binary")
}

fn init_git_fixture(files: &[(&str, &str, u32)]) -> (TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git command failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8")
    };

    run(&["init", "-b", "main"]);
    for (rel_path, content, mode) in files {
        let full = root.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write fixture file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&full, fs::Permissions::from_mode(*mode)).expect("chmod");
        }
        let _ = mode;
        run(&["add", rel_path]);
    }
    run(&["commit", "-m", "fixture"]);
    let sha = run(&["rev-parse", "HEAD"]).trim().to_owned();
    (dir, sha)
}

fn write_json_file(dir: &Path, name: &str, value: &Value) -> std::path::PathBuf {
    let path = dir.join(name);
    fs::write(&path, serde_json::to_string_pretty(value).unwrap()).expect("write json");
    path
}

fn parse_stdout_json(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse stdout as JSON: {e}\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn find_entry<'a>(report: &'a Value, delivery_id: &str) -> &'a Value {
    report["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .find(|e| e["delivery_id"] == delivery_id)
        .unwrap_or_else(|| panic!("missing entry '{delivery_id}' in report: {report}"))
}

fn find_job_decision<'a>(entry: &'a Value, job_id: &str) -> &'a Value {
    entry["jobs"]
        .as_array()
        .expect("jobs array")
        .iter()
        .find(|j| j["job_id"] == job_id)
        .unwrap_or_else(|| panic!("missing job decision '{job_id}' in entry: {entry}"))
}

#[test]
fn replay_cli_dry_run_filters_cron_dispatch_paths_and_dedup_across_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let wf_path = tmp.path().join("ci.yml");
    let state_dir = tmp.path().join("state");

    let workflow_yaml = r#"name: Replay CI
on:
  push:
    branches:
      - release/*
    paths-ignore:
      - docs/**
  pull_request:
    branches:
      - release/*
  schedule:
    - cron: "30 14 * * 1"
  workflow_dispatch:
    inputs:
      deploy:
        description: Deploy toggle
        required: false
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo build
  deploy_job:
    runs-on: ubuntu-latest
    needs: [build]
    if: github.event_name == 'workflow_dispatch' && inputs.deploy == 'yes'
    steps:
      - run: echo deploy
  cleanup:
    runs-on: ubuntu-latest
    needs: [build]
    if: always()
    steps:
      - run: echo cleanup
"#;
    fs::write(&wf_path, workflow_yaml).expect("write workflow");

    // 2025-01-06T14:30:00Z is a Monday at 14:30 UTC (epoch 1736173800).
    // 2025-01-06T14:31:00Z does not match minute 30 (epoch 1736173860).
    let events_batch_1 = json!([
        {
            "delivery_id": "push-rel-match",
            "event": "push",
            "repository": "acme/demo",
            "sha": "1111111111111111111111111111111111111111",
            "ref_name": "refs/heads/release/v2",
            "changed_paths": ["src/main.rs"],
            "triggered_at": 1736173800
        },
        {
            "delivery_id": "push-main-skip",
            "event": "push",
            "repository": "acme/demo",
            "sha": "2222222222222222222222222222222222222222",
            "ref_name": "refs/heads/main",
            "changed_paths": ["src/main.rs"],
            "triggered_at": 1736173801
        },
        {
            "delivery_id": "push-docs-only-skip",
            "event": "push",
            "repository": "acme/demo",
            "sha": "3333333333333333333333333333333333333333",
            "ref_name": "refs/heads/release/v2",
            "changed_paths": ["docs/guide.md", "docs/api.md"],
            "triggered_at": 1736173802
        },
        {
            "delivery_id": "push-mixed-paths-match",
            "event": "push",
            "repository": "acme/demo",
            "sha": "4444444444444444444444444444444444444444",
            "ref_name": "refs/heads/release/v2",
            "changed_paths": ["docs/guide.md", "src/lib.rs"],
            "triggered_at": 1736173803
        },
        {
            "delivery_id": "pr-match",
            "event": "pull_request",
            "repository": "acme/demo",
            "sha": "5555555555555555555555555555555555555555",
            "ref_name": "refs/pull/7/merge",
            "base_ref": "release/v2",
            "head_ref": "feature/x",
            "action": "opened",
            "changed_paths": ["src/app.rs"],
            "triggered_at": 1736173804
        },
        {
            "delivery_id": "pr-action-skip",
            "event": "pull_request",
            "repository": "acme/demo",
            "sha": "6666666666666666666666666666666666666666",
            "ref_name": "refs/pull/8/merge",
            "base_ref": "release/v2",
            "head_ref": "feature/y",
            "action": "closed",
            "changed_paths": ["src/app.rs"],
            "triggered_at": 1736173805
        },
        {
            "delivery_id": "cron-match",
            "event": "schedule",
            "repository": "acme/demo",
            "sha": "7777777777777777777777777777777777777777",
            "ref_name": "refs/heads/main",
            "triggered_at": 1736173800
        },
        {
            "delivery_id": "cron-skip",
            "event": "schedule",
            "repository": "acme/demo",
            "sha": "8888888888888888888888888888888888888888",
            "ref_name": "refs/heads/main",
            "triggered_at": 1736173860
        },
        {
            "delivery_id": "dispatch-yes",
            "event": "workflow_dispatch",
            "repository": "acme/demo",
            "sha": "9999999999999999999999999999999999999999",
            "ref_name": "refs/heads/main",
            "inputs": { "deploy": "yes" },
            "triggered_at": 1736173810
        },
        {
            "delivery_id": "push-rel-match",
            "event": "push",
            "repository": "acme/demo",
            "sha": "1111111111111111111111111111111111111111",
            "ref_name": "refs/heads/release/v2",
            "changed_paths": ["src/main.rs"],
            "triggered_at": 1736173811
        }
    ]);
    let events_file_1 = write_json_file(tmp.path(), "events1.json", &events_batch_1);

    let out1 = run_replay_cli(&[
        "--file",
        wf_path.to_str().unwrap(),
        "--events",
        events_file_1.to_str().unwrap(),
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let report1 = parse_stdout_json(&out1);
    assert_eq!(report1["schema_version"], 1);
    assert_eq!(report1["workflow_name"], "Replay CI");

    // 1. Non-default branch push
    assert_eq!(
        find_entry(&report1, "push-rel-match")["decision"],
        "triggered"
    );
    assert!(find_entry(&report1, "push-rel-match")["run"].is_null());
    assert_eq!(
        find_entry(&report1, "push-main-skip")["decision"],
        "skipped_filter"
    );

    // 2. Ignored path (all docs skipped, mixed docs+src triggered)
    assert_eq!(
        find_entry(&report1, "push-docs-only-skip")["decision"],
        "skipped_filter"
    );
    assert_eq!(
        find_entry(&report1, "push-mixed-paths-match")["decision"],
        "triggered"
    );

    // 3. Pull request (base_ref match + non-matching action)
    assert_eq!(find_entry(&report1, "pr-match")["decision"], "triggered");
    assert_eq!(
        find_entry(&report1, "pr-action-skip")["decision"],
        "skipped_filter"
    );

    // 4. Schedule 5-field UTC cron (match + non-match)
    assert_eq!(find_entry(&report1, "cron-match")["decision"], "triggered");
    assert_eq!(
        find_entry(&report1, "cron-skip")["decision"],
        "skipped_filter"
    );

    // 5. Manual workflow_dispatch with inputs & needs/if evaluation
    let dispatch = find_entry(&report1, "dispatch-yes");
    assert_eq!(dispatch["decision"], "triggered");
    assert_eq!(find_job_decision(dispatch, "build")["will_run"], true);
    assert_eq!(find_job_decision(dispatch, "deploy_job")["will_run"], true);
    assert_eq!(find_job_decision(dispatch, "cleanup")["will_run"], true);

    let push_entry = find_entry(&report1, "push-rel-match");
    assert_eq!(find_job_decision(push_entry, "build")["will_run"], true);
    assert_eq!(
        find_job_decision(push_entry, "deploy_job")["will_run"],
        false
    );
    assert_eq!(find_job_decision(push_entry, "cleanup")["will_run"], true);

    // 6. Duplicate delivery_id skipped in-batch
    let entries1 = report1["entries"].as_array().unwrap();
    let last_entry = entries1.last().unwrap();
    assert_eq!(last_entry["delivery_id"], "push-rel-match");
    assert_eq!(last_entry["decision"], "duplicate");

    // Verify board.json persisted seen_deliveries in state_dir
    let board_path = state_dir.join("board.json");
    assert!(board_path.exists(), "board.json should be persisted");
    let board_json: Value =
        serde_json::from_str(&fs::read_to_string(&board_path).expect("read board.json"))
            .expect("parse board.json");
    assert!(
        board_json["seen_deliveries"]["dispatch-yes"].is_u64(),
        "expected dispatch-yes in seen_deliveries: {board_json}"
    );

    // 7. Second CLI invocation (simulated restart) skips previously seen delivery_id
    let events_batch_2 = json!([
        {
            "delivery_id": "dispatch-yes",
            "event": "workflow_dispatch",
            "repository": "acme/demo",
            "sha": "9999999999999999999999999999999999999999",
            "ref_name": "refs/heads/main",
            "inputs": { "deploy": "yes" },
            "triggered_at": 1736173900
        },
        {
            "delivery_id": "dispatch-new",
            "event": "workflow_dispatch",
            "repository": "acme/demo",
            "sha": "9999999999999999999999999999999999999999",
            "ref_name": "refs/heads/main",
            "inputs": { "deploy": "no" },
            "triggered_at": 1736173901
        }
    ]);
    let events_file_2 = write_json_file(tmp.path(), "events2.json", &events_batch_2);

    let out2 = run_replay_cli(&[
        "--file",
        wf_path.to_str().unwrap(),
        "--events",
        events_file_2.to_str().unwrap(),
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out2.status.code(), Some(0));
    let report2 = parse_stdout_json(&out2);
    assert_eq!(
        find_entry(&report2, "dispatch-yes")["decision"],
        "duplicate"
    );
    let dispatch_new = find_entry(&report2, "dispatch-new");
    assert_eq!(dispatch_new["decision"], "triggered");
    assert_eq!(
        find_job_decision(dispatch_new, "deploy_job")["will_run"],
        false
    );

    // Also verify human-readable text output without --json
    let out_text = run_replay_cli(&[
        "--file",
        wf_path.to_str().unwrap(),
        "--events",
        events_file_2.to_str().unwrap(),
    ]);
    assert_eq!(out_text.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out_text.stdout);
    assert!(text.contains("Workflow: Replay CI"));
    assert!(text.contains("dispatch-yes"));
    assert!(text.contains("triggered"));
}

#[test]
fn replay_cli_execute_without_approve_is_blocked_by_trust_safe() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let trap_path = tmp.path().join("trap_ran");
    let workflow_yaml = format!(
        r#"name: Trap Workflow
on:
  push:
    branches: [main]
jobs:
  trap:
    runs-on: ubuntu-latest
    steps:
      - run: touch {}
"#,
        trap_path.display()
    );
    let (repo_dir, sha) = init_git_fixture(&[(".github/workflows/ci.yml", &workflow_yaml, 0o644)]);
    let events_file = write_json_file(
        tmp.path(),
        "events.json",
        &json!([
            {
                "delivery_id": "trap-1",
                "event": "push",
                "repository": "acme/trap",
                "sha": sha,
                "ref_name": "refs/heads/main",
                "changed_paths": ["src/main.rs"],
                "triggered_at": 1736173800
            }
        ]),
    );

    let out = run_replay_cli(&[
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--events",
        events_file.to_str().unwrap(),
        "--execute",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Trust::Safe"),
        "expected Trust::Safe message, got: {stderr}"
    );
    assert!(
        !trap_path.exists(),
        "trap file must never be created without --approve"
    );
}

#[test]
fn replay_cli_rejects_unlaunchable_and_invalid_limits() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bad_wf = tmp.path().join("bad.yml");
    fs::write(
        &bad_wf,
        r#"name: Bad Workflow
on: [push]
permissions:
  contents: write
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: echo nope
"#,
    )
    .expect("write bad workflow");
    let events_file = write_json_file(tmp.path(), "events.json", &json!([]));

    let out_bad = run_replay_cli(&[
        "--file",
        bad_wf.to_str().unwrap(),
        "--events",
        events_file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out_bad.status.code(), Some(2));
    let plan = parse_stdout_json(&out_bad);
    assert_eq!(plan["launchable"], false);

    let out_limit = run_replay_cli(&[
        "--file",
        bad_wf.to_str().unwrap(),
        "--events",
        events_file.to_str().unwrap(),
        "--execute",
        "--approve",
        "--cpu",
        "0",
    ]);
    assert_eq!(out_limit.status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn replay_cli_execute_approve_runs_dag_conditions_and_exit_codes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let cache_dir = tmp.path().join("cache");

    let workflow_yaml = r#"name: DAG Execute Replay
on:
  workflow_dispatch:
    inputs:
      mode:
        required: false
jobs:
  gate:
    runs-on: ubuntu-latest
    steps:
      - name: checkout
        uses: actions/checkout@v4
      - name: check mode
        if: inputs.mode == 'pass'
        run: echo "gate-passed"
      - name: force fail
        if: inputs.mode == 'fail'
        run: echo "gate-failed" && exit 1
      - name: on failure step
        if: failure()
        run: echo "recovered-step"
      - name: always step
        if: always()
        run: echo "always-step"
  after_ok:
    runs-on: ubuntu-latest
    needs: [gate]
    if: success()
    steps:
      - name: ok step
        run: echo "after-ok-ran"
  after_fail:
    runs-on: ubuntu-latest
    needs: [gate]
    if: failure()
    steps:
      - name: fail handler
        run: echo "after-fail-ran"
  after_always:
    runs-on: ubuntu-latest
    needs: [gate]
    if: always()
    steps:
      - name: always handler
        run: echo "after-always-ran"
"#;
    let (repo_dir, sha) = init_git_fixture(&[
        (".github/workflows/ci.yml", workflow_yaml, 0o644),
        ("README.md", "fixture\n", 0o644),
    ]);

    // First execute a passing dispatch event -> exit 0
    let pass_events = write_json_file(
        tmp.path(),
        "pass.json",
        &json!([
            {
                "delivery_id": "exec-pass-1",
                "event": "workflow_dispatch",
                "repository": "acme/dag",
                "sha": sha,
                "ref_name": "refs/heads/main",
                "inputs": { "mode": "pass" },
                "triggered_at": 1736173800
            }
        ]),
    );
    let out_pass = run_replay_cli(&[
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--events",
        pass_events.to_str().unwrap(),
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--cache-dir",
        cache_dir.to_str().unwrap(),
        "--execute",
        "--approve",
        "--json",
    ]);
    assert_eq!(
        out_pass.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_pass.stdout),
        String::from_utf8_lossy(&out_pass.stderr)
    );
    let report_pass = parse_stdout_json(&out_pass);
    let pass_entry = find_entry(&report_pass, "exec-pass-1");
    assert_eq!(pass_entry["decision"], "triggered");
    let pass_run = &pass_entry["run"];
    assert_eq!(pass_run["passed"], true);
    let job_status = |run: &Value, id: &str| -> String {
        run["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|j| j["job_id"] == id)
            .unwrap_or_else(|| panic!("missing job {id} in {run}"))["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(job_status(pass_run, "gate"), "passed");
    assert_eq!(job_status(pass_run, "after_ok"), "passed");
    assert_eq!(job_status(pass_run, "after_fail"), "skipped");
    assert_eq!(job_status(pass_run, "after_always"), "passed");

    // Second execute a failing dispatch event -> exit 2, with failure() & always() jobs running
    let fail_events = write_json_file(
        tmp.path(),
        "fail.json",
        &json!([
            {
                "delivery_id": "exec-fail-1",
                "event": "workflow_dispatch",
                "repository": "acme/dag",
                "sha": sha,
                "ref_name": "refs/heads/main",
                "inputs": { "mode": "fail" },
                "triggered_at": 1736173810
            }
        ]),
    );
    let out_fail = run_replay_cli(&[
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--events",
        fail_events.to_str().unwrap(),
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--cache-dir",
        cache_dir.to_str().unwrap(),
        "--execute",
        "--approve",
        "--json",
    ]);
    assert_eq!(
        out_fail.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out_fail.stdout),
        String::from_utf8_lossy(&out_fail.stderr)
    );
    let report_fail = parse_stdout_json(&out_fail);
    let fail_entry = find_entry(&report_fail, "exec-fail-1");
    assert_eq!(fail_entry["decision"], "triggered");
    let fail_run = &fail_entry["run"];
    assert_eq!(fail_run["passed"], false);
    assert_eq!(job_status(fail_run, "gate"), "failed");
    assert_eq!(job_status(fail_run, "after_ok"), "skipped");
    assert_eq!(job_status(fail_run, "after_fail"), "passed");
    assert_eq!(job_status(fail_run, "after_always"), "passed");

    // Verify step-level failure() and always() ran inside the failing gate job
    let gate_job = fail_run["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job_id"] == "gate")
        .unwrap();
    let step_status = |name: &str| -> String {
        gate_job["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("missing step {name} in {gate_job}"))["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(step_status("force fail"), "failed");
    assert_eq!(step_status("on failure step"), "passed");
    assert_eq!(step_status("always step"), "passed");
}

#[test]
fn workflow_replay_rejects_empty_delivery_id_without_touching_board() {
    let tmp = TempDir::new().unwrap();
    let workflow_path = tmp.path().join("ci.yml");
    fs::write(
        &workflow_path,
        r#"
name: EmptyDelivery
on: [push]
jobs:
  ci:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#,
    )
    .unwrap();

    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    let board_path = state_dir.join("board.json");

    let events_path = write_json_file(
        tmp.path(),
        "events.json",
        &json!([
            {
                "delivery_id": "valid-first",
                "event": "push",
                "repository": "acme/repo",
                "sha": "1111111111111111111111111111111111111111",
                "ref_name": "refs/heads/main"
            },
            {
                "delivery_id": "   ",
                "event": "push",
                "repository": "acme/repo",
                "sha": "2222222222222222222222222222222222222222",
                "ref_name": "refs/heads/main"
            }
        ]),
    );

    let out = run_replay_cli(&[
        "--file",
        workflow_path.to_str().unwrap(),
        "--events",
        events_path.to_str().unwrap(),
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("delivery_id"),
        "expected delivery_id error in stderr, got: {stderr}"
    );
    assert!(
        !board_path.exists(),
        "board.json must not be created when an event has an empty delivery_id"
    );
}
