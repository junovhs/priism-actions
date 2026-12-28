use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");

fn run_cli(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("failed to execute priism-actions binary")
}

fn init_git_fixture(files: &[(&str, &str)]) -> (TempDir, String) {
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
    for (rel_path, content) in files {
        let full = root.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write fixture file");
        run(&["add", rel_path]);
    }
    run(&["commit", "-m", "fixture"]);
    let sha = run(&["rev-parse", "HEAD"]).trim().to_owned();
    (dir, sha)
}

fn write_json(dir: &TempDir, name: &str, value: &Value) -> std::path::PathBuf {
    let path = dir.path().join(name);
    fs::write(
        &path,
        serde_json::to_string_pretty(value).expect("serialize fixture"),
    )
    .expect("write fixture json");
    path
}

fn parse_stdout_json(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "failed to parse stdout JSON: {e}\nstatus={:?}\nstdout={stdout}\nstderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn recorded_two_job_fixture(sha: &str, job_a_fails: bool) -> Value {
    let (job_a_conclusion, step2_conclusion, step3_conclusion, run_conclusion) = if job_a_fails {
        ("failure", "failure", "skipped", "failure")
    } else {
        ("success", "success", "success", "success")
    };

    // Deliberately list jobs in reverse order ([Build, Checks]) relative to YAML ([Checks, Build])
    // and include GitHub internal lifecycle bookends ("Set up job", "Post Run ...", "Complete job").
    json!({
        "databaseId": 987654321,
        "workflowName": "Synthetic Parity CI",
        "event": "push",
        "headSha": sha,
        "headBranch": "main",
        "status": "completed",
        "conclusion": run_conclusion,
        "startedAt": "2026-12-20T10:00:00Z",
        "updatedAt": "2026-12-20T10:00:12Z",
        "url": "https://github.com/example/synthetic/actions/runs/987654321",
        "jobs": [
            {
                "databaseId": 2002,
                "name": "Build",
                "status": "completed",
                "conclusion": "success",
                "startedAt": "2026-12-20T10:00:00Z",
                "completedAt": "2026-12-20T10:00:06Z",
                "url": "https://github.com/example/synthetic/actions/runs/987654321/job/2002",
                "steps": [
                    {
                        "number": 1,
                        "name": "Set up job",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:00Z",
                        "completedAt": "2026-12-20T10:00:01Z"
                    },
                    {
                        "number": 2,
                        "name": "Build start",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:01Z",
                        "completedAt": "2026-12-20T10:00:03Z"
                    },
                    {
                        "number": 3,
                        "name": "Run echo build-ok",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:03Z",
                        "completedAt": "2026-12-20T10:00:05Z"
                    },
                    {
                        "number": 4,
                        "name": "Post Run actions/checkout@11d5960a",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:05Z",
                        "completedAt": "2026-12-20T10:00:06Z"
                    },
                    {
                        "number": 5,
                        "name": "Complete job",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:06Z",
                        "completedAt": "2026-12-20T10:00:06Z"
                    }
                ]
            },
            {
                "databaseId": 2001,
                "name": "Checks",
                "status": "completed",
                "conclusion": job_a_conclusion,
                "startedAt": "2026-12-20T10:00:00Z",
                "completedAt": "2026-12-20T10:00:10Z",
                "url": "https://github.com/example/synthetic/actions/runs/987654321/job/2001",
                "steps": [
                    {
                        "number": 1,
                        "name": "Set up job",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:00Z",
                        "completedAt": "2026-12-20T10:00:01Z"
                    },
                    {
                        "number": 2,
                        "name": "Prepare",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:01Z",
                        "completedAt": "2026-12-20T10:00:03Z"
                    },
                    {
                        "number": 3,
                        "name": "Fail step",
                        "status": "completed",
                        "conclusion": step2_conclusion,
                        "startedAt": "2026-12-20T10:00:03Z",
                        "completedAt": "2026-12-20T10:00:06Z"
                    },
                    {
                        "number": 4,
                        "name": "After failure",
                        "status": "completed",
                        "conclusion": step3_conclusion,
                        "startedAt": "2026-12-20T10:00:06Z",
                        "completedAt": "2026-12-20T10:00:06Z"
                    },
                    {
                        "number": 5,
                        "name": "Post Run actions/checkout@11d5960a",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:08Z",
                        "completedAt": "2026-12-20T10:00:09Z"
                    },
                    {
                        "number": 6,
                        "name": "Complete job",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T10:00:09Z",
                        "completedAt": "2026-12-20T10:00:10Z"
                    }
                ]
            }
        ]
    })
}

fn minimal_local_result(
    sha: &str,
    job_status: &str,
    job_failure_kind: Option<&str>,
    step_status: &str,
    step_failure_kind: Option<&str>,
    exit_code: Option<i32>,
) -> Value {
    json!({
        "schema_version": 1,
        "workflow_name": "Runner Test CI",
        "workflow_path": ".github/workflows/ci.yml",
        "workflow_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
        "revision": sha,
        "passed": job_status == "passed",
        "failure_kind": job_failure_kind,
        "elapsed_ms": 42,
        "jobs": [
            {
                "job_id": "check",
                "job_name": "Check",
                "status": job_status,
                "failure_kind": job_failure_kind,
                "elapsed_ms": 42,
                "resolved_tools": [],
                "steps": [
                    {
                        "index": 0,
                        "id": null,
                        "name": "Run check",
                        "kind": "run",
                        "command": "echo check",
                        "working_directory": null,
                        "status": step_status,
                        "exit_code": exit_code,
                        "failure_kind": step_failure_kind,
                        "elapsed_ms": 42,
                        "output": "",
                        "truncated": false
                    }
                ]
            }
        ]
    })
}

fn minimal_recorded_run(sha: &str, conclusion: &str) -> Value {
    json!({
        "databaseId": 12345,
        "workflowName": "Runner Test CI",
        "event": "push",
        "headSha": sha,
        "headBranch": "main",
        "status": "completed",
        "conclusion": conclusion,
        "startedAt": "2026-12-20T12:00:00Z",
        "updatedAt": "2026-12-20T12:00:05Z",
        "url": "https://github.com/example/repo/actions/runs/12345",
        "jobs": [
            {
                "databaseId": 500,
                "name": "Check",
                "status": "completed",
                "conclusion": conclusion,
                "startedAt": "2026-12-20T12:00:00Z",
                "completedAt": "2026-12-20T12:00:05Z",
                "url": "https://github.com/example/repo/actions/runs/12345/job/500",
                "steps": [
                    {
                        "number": 1,
                        "name": "Set up job",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T12:00:00Z",
                        "completedAt": "2026-12-20T12:00:01Z"
                    },
                    {
                        "number": 2,
                        "name": "Run check",
                        "status": "completed",
                        "conclusion": conclusion,
                        "startedAt": "2026-12-20T12:00:01Z",
                        "completedAt": "2026-12-20T12:00:04Z"
                    },
                    {
                        "number": 3,
                        "name": "Complete job",
                        "status": "completed",
                        "conclusion": "success",
                        "startedAt": "2026-12-20T12:00:04Z",
                        "completedAt": "2026-12-20T12:00:05Z"
                    }
                ]
            }
        ]
    })
}

#[test]
fn workflow_compare_usage_errors_exit_1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dummy = dir.path().join("x.json");
    fs::write(&dummy, "{}").expect("write dummy");
    let dummy_s = dummy.to_str().unwrap();

    let cases: &[&[&str]] = &[
        &["--workflow-compare"],
        &["--workflow-compare", "--local-result", dummy_s],
        &["--workflow-compare", "--recorded", dummy_s],
        &[
            "--workflow-compare",
            "--local-result",
            dummy_s,
            "--from-board",
            dir.path().to_str().unwrap(),
            "--recorded",
            dummy_s,
        ],
        &[
            "--workflow-compare",
            "--local-result",
            dummy_s,
            "--recorded",
            dummy_s,
            "--gh-run",
            "owner/repo",
            "42",
        ],
        &[
            "--workflow-compare",
            "--local-result",
            dummy_s,
            "--gh-run",
            "owner/repo",
            "not-a-number",
        ],
        &[
            "--workflow-compare",
            "--local-result",
            "/nonexistent/missing-local.json",
            "--recorded",
            dummy_s,
        ],
        &[
            "--workflow-compare",
            "--local-result",
            dummy_s,
            "--gh-run",
            "../invalid",
            "42",
        ],
    ];

    for args in cases {
        let out = run_cli(args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {args:?}, got {:?} stdout={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).trim().is_empty(),
            "expected stderr message for {args:?}"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_compare_synthetic_two_job_failure_and_board_ingestion() {
    let workflow_yaml = r#"
name: Synthetic Parity CI
on: [push]
jobs:
  checks:
    name: Checks
    runs-on: ubuntu-latest
    steps:
      - name: Prepare
        run: echo prep-ok
      - name: Fail step
        run: exit 3
      - name: After failure
        run: echo should-skip
  build:
    name: Build
    runs-on: ubuntu-latest
    steps:
      - name: Build start
        run: echo build-start
      - run: echo build-ok
"#;

    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", workflow_yaml)]);
    let state_dir = tempfile::tempdir().expect("state_dir");
    let cache_dir = tempfile::tempdir().expect("cache_dir");
    let out_dir = tempfile::tempdir().expect("out_dir");

    let run_out = run_cli(&[
        "--workflow-run",
        "--git",
        repo.path().to_str().unwrap(),
        &sha,
        "--approve",
        "--state-dir",
        state_dir.path().to_str().unwrap(),
        "--cache-dir",
        cache_dir.path().to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        run_out.status.code(),
        Some(2),
        "expected synthetic failing workflow to exit 2, got {:?}\nstdout={}\nstderr={}",
        run_out.status,
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );

    let local_json = parse_stdout_json(&run_out);
    assert_eq!(local_json["passed"], false);
    assert_eq!(local_json["failure_kind"], "project");
    assert_eq!(local_json["jobs"][0]["status"], "failed");
    assert_eq!(local_json["jobs"][0]["steps"][1]["status"], "failed");
    assert_eq!(local_json["jobs"][0]["steps"][1]["exit_code"], 3);
    assert_eq!(local_json["jobs"][0]["steps"][2]["status"], "skipped");
    assert_eq!(local_json["jobs"][1]["status"], "passed");

    let local_path = write_json(&out_dir, "local.json", &local_json);
    let rec_fail_path = write_json(
        &out_dir,
        "recorded-fail.json",
        &recorded_two_job_fixture(&sha, true),
    );
    let rec_pass_path = write_json(
        &out_dir,
        "recorded-pass.json",
        &recorded_two_job_fixture(&sha, false),
    );

    // 1. Matching recorded failure (out-of-order GH jobs + lifecycle bookends) -> exit 0.
    let cmp_ok = run_cli(&[
        "--workflow-compare",
        "--local-result",
        local_path.to_str().unwrap(),
        "--recorded",
        rec_fail_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        cmp_ok.status.code(),
        Some(0),
        "expected parity PASS (exit 0), got {:?}\nstdout={}\nstderr={}",
        cmp_ok.status,
        String::from_utf8_lossy(&cmp_ok.stdout),
        String::from_utf8_lossy(&cmp_ok.stderr)
    );
    let report_ok = parse_stdout_json(&cmp_ok);
    assert_eq!(report_ok["parity_passed"], true);
    assert_eq!(report_ok["revision_matches"], true);
    assert_eq!(report_ok["differences"], json!([]));
    assert_eq!(report_ok["jobs"][0]["job_name"], "Checks");
    assert_eq!(report_ok["jobs"][1]["job_name"], "Build");
    assert_eq!(report_ok["jobs"][0]["outcome_matches"], true);
    assert_eq!(report_ok["jobs"][1]["outcome_matches"], true);
    assert_eq!(report_ok["jobs"][0]["steps"].as_array().unwrap().len(), 3);
    assert_eq!(report_ok["jobs"][1]["steps"].as_array().unwrap().len(), 2);
    let lifecycle_a = report_ok["jobs"][0]["recorded_lifecycle_steps"]
        .as_array()
        .unwrap();
    assert!(lifecycle_a.iter().any(|v| v == "Set up job"));
    assert!(lifecycle_a
        .iter()
        .any(|v| v == "Post Run actions/checkout@11d5960a"));
    assert!(lifecycle_a.iter().any(|v| v == "Complete job"));

    // 2. Text output (no --json) also exits 0 and prints readable trace.
    let cmp_text = run_cli(&[
        "--workflow-compare",
        "--local-result",
        local_path.to_str().unwrap(),
        "--recorded",
        rec_fail_path.to_str().unwrap(),
    ]);
    assert_eq!(cmp_text.status.code(), Some(0));
    let text = String::from_utf8_lossy(&cmp_text.stdout);
    assert!(text.contains("Parity Report: PASS"));
    assert!(text.contains("Lifecycle steps:"));
    assert!(text.contains("Checks"));
    assert!(text.contains("Build"));

    // 3. Recorded passing run -> exit 2 pinpointing OutcomeMismatch on Checks while Build matches.
    let cmp_diff = run_cli(&[
        "--workflow-compare",
        "--local-result",
        local_path.to_str().unwrap(),
        "--recorded",
        rec_pass_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        cmp_diff.status.code(),
        Some(2),
        "expected parity DIFF (exit 2), got {:?}\nstdout={}\nstderr={}",
        cmp_diff.status,
        String::from_utf8_lossy(&cmp_diff.stdout),
        String::from_utf8_lossy(&cmp_diff.stderr)
    );
    let report_diff = parse_stdout_json(&cmp_diff);
    assert_eq!(report_diff["parity_passed"], false);
    assert_eq!(report_diff["jobs"][0]["job_name"], "Checks");
    assert_eq!(report_diff["jobs"][0]["outcome_matches"], false);
    assert_eq!(report_diff["jobs"][1]["job_name"], "Build");
    assert_eq!(report_diff["jobs"][1]["outcome_matches"], true);
    let diffs = report_diff["differences"].as_array().unwrap();
    assert!(diffs
        .iter()
        .any(|d| d["kind"] == "outcome_mismatch" && d["job_id"] == "checks"));
    assert!(!diffs.iter().any(|d| d["job_id"] == "build"));

    // 4. --from-board <STATE_DIR> reads the persisted Record.workflow from board.json and passes.
    let cmp_board = run_cli(&[
        "--workflow-compare",
        "--from-board",
        state_dir.path().to_str().unwrap(),
        "--recorded",
        rec_fail_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        cmp_board.status.code(),
        Some(0),
        "expected --from-board parity PASS (exit 0), got {:?}\nstdout={}\nstderr={}",
        cmp_board.status,
        String::from_utf8_lossy(&cmp_board.stdout),
        String::from_utf8_lossy(&cmp_board.stderr)
    );
    let report_board = parse_stdout_json(&cmp_board);
    assert_eq!(report_board["parity_passed"], true);
    assert_eq!(report_board["local_revision"], sha);
}

#[test]
fn workflow_compare_runner_failure_never_matches_recorded_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sha = "1111111111111111111111111111111111111111";
    let local = minimal_local_result(
        sha,
        "runner_error",
        Some("runner"),
        "runner_error",
        Some("runner"),
        None,
    );
    let recorded = minimal_recorded_run(sha, "failure");

    let local_path = write_json(&dir, "local.json", &local);
    let rec_path = write_json(&dir, "recorded.json", &recorded);

    let out = run_cli(&[
        "--workflow-compare",
        "--local-result",
        local_path.to_str().unwrap(),
        "--recorded",
        rec_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let report = parse_stdout_json(&out);
    assert_eq!(report["parity_passed"], false);
    assert_eq!(report["jobs"][0]["outcome_matches"], false);
    let diffs = report["differences"].as_array().unwrap();
    assert!(
        diffs.iter().any(|d| d["kind"] == "runner_failure"),
        "expected runner_failure difference, got {diffs:?}"
    );
}

#[test]
fn workflow_compare_revision_mismatch_exits_2() {
    let dir = tempfile::tempdir().expect("tempdir");
    let local = minimal_local_result(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "passed",
        None,
        "passed",
        None,
        Some(0),
    );
    let recorded = minimal_recorded_run("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "success");

    let local_path = write_json(&dir, "local.json", &local);
    let rec_path = write_json(&dir, "recorded.json", &recorded);

    let out = run_cli(&[
        "--workflow-compare",
        "--local-result",
        local_path.to_str().unwrap(),
        "--recorded",
        rec_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let report = parse_stdout_json(&out);
    assert_eq!(report["parity_passed"], false);
    assert_eq!(report["revision_matches"], false);
    let diffs = report["differences"].as_array().unwrap();
    assert!(
        diffs.iter().any(|d| d["kind"] == "revision_mismatch"),
        "expected revision_mismatch difference, got {diffs:?}"
    );
}

#[test]
fn workflow_compare_from_board_picks_latest_workflow_record() {
    let state_dir = tempfile::tempdir().expect("state_dir");
    let old_sha = "1111111111111111111111111111111111111111";
    let new_sha = "2222222222222222222222222222222222222222";

    let board = json!({
        "history": [
            {
                "time": 100,
                "workflow": minimal_local_result(old_sha, "passed", None, "passed", None, Some(0))
            },
            {
                "time": 300,
                "workflow": null
            },
            {
                "time": 200,
                "workflow": minimal_local_result(new_sha, "passed", None, "passed", None, Some(0))
            }
        ]
    });
    fs::write(
        state_dir.path().join("board.json"),
        serde_json::to_string_pretty(&board).unwrap(),
    )
    .expect("write board.json");

    let recorded = minimal_recorded_run(new_sha, "success");
    let rec_path = write_json(&state_dir, "recorded.json", &recorded);

    let out = run_cli(&[
        "--workflow-compare",
        "--from-board",
        state_dir.path().to_str().unwrap(),
        "--recorded",
        rec_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_stdout_json(&out);
    assert_eq!(report["parity_passed"], true);
    assert_eq!(report["local_revision"], new_sha);
}
