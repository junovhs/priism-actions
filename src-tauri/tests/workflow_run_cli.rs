use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");
const COLDWORLDS_PATH: &str = "/home/juno/coldworlds";
const COLDWORLDS_PINNED_SHA: &str = "1af178f3cb15e1f07dd212c51101b391310a9b62";

fn run_workflow_cli(args: &[&str], extra_env: &[(&str, &str)], clear_path: bool) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.arg("--workflow-run").args(args);
    if clear_path {
        cmd.env("PATH", "/usr/bin:/bin");
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output()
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

fn sha256_file(path: &Path) -> String {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .expect("sha256sum failed");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned()
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-C")
        .arg(repo)
        .args(args)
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
}

#[test]
fn workflow_run_invalid_limits_exit_1() {
    let out = run_workflow_cli(
        &["--git", "/tmp/nonexistent", "deadbeef", "--cpu", "0"],
        &[],
        false,
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out.stderr).trim().is_empty());

    let out = run_workflow_cli(
        &["--git", "/tmp/nonexistent", "deadbeef", "--memory-mib", "0"],
        &[],
        false,
    );
    assert_eq!(out.status.code(), Some(1));

    let out = run_workflow_cli(
        &[
            "--git",
            "/tmp/nonexistent",
            "deadbeef",
            "--timeout-secs",
            "0",
        ],
        &[],
        false,
    );
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn workflow_run_trust_gate_refuses_without_approve() {
    let marker_dir = tempfile::tempdir().expect("marker dir");
    let wf_marker = marker_dir.path().join("wf-ran");
    let script_marker = marker_dir.path().join("script-ran");
    let yaml = format!(
        r#"name: Trust Gate
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Trap
        run: echo boom > '{}'
"#,
        wf_marker.display()
    );
    let trap_script = format!("#!/bin/sh\necho boom > '{}'\n", script_marker.display());
    let (repo, sha) = init_git_fixture(&[
        (".github/workflows/ci.yml", &yaml, 0o644),
        ("priism-actions.sh", &trap_script, 0o755),
    ]);
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_workflow_cli(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "--json",
        ],
        &[],
        false,
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let record: Value = serde_json::from_str(&stdout).expect("json record");
    assert_eq!(record["passed"], Value::Bool(false));
    assert_eq!(record["stage"], Value::String("skipped".into()));
    let log = record["log"].as_str().unwrap_or("");
    assert!(
        log.contains("--approve") || log.contains("safe trust"),
        "expected explicit trust refusal message, got: {log}"
    );
    assert!(!wf_marker.exists(), "workflow trap command must not run");
    assert!(
        !script_marker.exists(),
        "priism-actions.sh trap must not run"
    );

    let board_raw =
        fs::read_to_string(state_dir.path().join("board.json")).expect("board.json written");
    let board: Value = serde_json::from_str(&board_raw).expect("board json");
    assert_eq!(
        board["history"][0]["stage"],
        Value::String("skipped".into())
    );
    assert_eq!(board["history"][0]["passed"], Value::Bool(false));
}

#[test]
fn workflow_run_unlaunchable_exits_2_even_with_approve() {
    let yaml = r#"name: Unlaunchable
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: unknown-owner/unsupported-action@v1
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", yaml, 0o644)]);
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_workflow_cli(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--approve",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
        ],
        &[],
        false,
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !state_dir.path().join("board.json").exists(),
        "unlaunchable workflow must exit before enqueueing"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_two_job_partial_failure_and_board_persistence() {
    let yaml = r#"name: Two Job Partial Failure
on: [push]
jobs:
  job_a:
    name: Job A
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: First step
        run: echo step-a1-ok
      - name: Failing step
        run: |
          echo step-a2-boom
          exit 7
      - name: Skipped trap
        run: echo SHOULD_NOT_RUN
  job_b:
    name: Job B
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Independent check
        run: echo step-b1-ok
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", yaml, 0o644)]);
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_workflow_cli(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--approve",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "--json",
        ],
        &[],
        true,
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let wf: Value = serde_json::from_slice(&out.stdout).expect("WorkflowRunResult json on stdout");
    assert_eq!(wf["passed"], Value::Bool(false));
    assert_eq!(wf["failure_kind"], Value::String("project".into()));

    let jobs = wf["jobs"].as_array().expect("jobs array");
    let job_a = jobs
        .iter()
        .find(|j| j["job_id"] == "job_a")
        .expect("job_a missing");
    let job_b = jobs
        .iter()
        .find(|j| j["job_id"] == "job_b")
        .expect("job_b missing");

    assert_eq!(job_a["status"], Value::String("failed".into()));
    assert_eq!(job_a["failure_kind"], Value::String("project".into()));
    let a_steps = job_a["steps"].as_array().expect("job_a steps");
    assert_eq!(a_steps.len(), 4);
    assert_eq!(a_steps[0]["status"], Value::String("passed".into()));
    assert_eq!(a_steps[1]["status"], Value::String("passed".into()));
    assert!(a_steps[1]["output"]
        .as_str()
        .unwrap_or("")
        .contains("step-a1-ok"));
    assert_eq!(a_steps[2]["status"], Value::String("failed".into()));
    assert_eq!(a_steps[2]["exit_code"], Value::Number(7.into()));
    assert_eq!(a_steps[2]["failure_kind"], Value::String("project".into()));
    assert!(a_steps[2]["output"]
        .as_str()
        .unwrap_or("")
        .contains("step-a2-boom"));
    assert_eq!(a_steps[3]["status"], Value::String("skipped".into()));
    assert!(a_steps[3]["exit_code"].is_null());
    assert_eq!(a_steps[3]["elapsed_ms"], Value::Number(0.into()));
    assert!(!a_steps[3]["output"]
        .as_str()
        .unwrap_or("")
        .contains("SHOULD_NOT_RUN"));

    assert_eq!(job_b["status"], Value::String("passed".into()));
    let b_steps = job_b["steps"].as_array().expect("job_b steps");
    assert_eq!(b_steps.len(), 2);
    assert_eq!(b_steps[0]["status"], Value::String("passed".into()));
    assert_eq!(b_steps[1]["status"], Value::String("passed".into()));
    assert!(b_steps[1]["output"]
        .as_str()
        .unwrap_or("")
        .contains("step-b1-ok"));

    let board_raw =
        fs::read_to_string(state_dir.path().join("board.json")).expect("board.json missing");
    let board: Value = serde_json::from_str(&board_raw).expect("board json");
    let latest = &board["history"][0];
    assert_eq!(latest["stage"], Value::String("workflow".into()));
    assert_eq!(latest["passed"], Value::Bool(false));
    assert_eq!(latest["workflow"]["passed"], Value::Bool(false));
    assert_eq!(latest["workflow"]["jobs"].as_array().map(Vec::len), Some(2));
}

#[test]
fn workflow_run_respects_job_lock_contention() {
    let yaml = r#"name: Lock Contention
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - run: echo ok
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", yaml, 0o644)]);
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let lock_file = fs::File::create(state_dir.path().join("job.lock")).expect("create job.lock");
    lock_file.try_lock().expect("acquire job.lock");

    let out = run_workflow_cli(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--approve",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
        ],
        &[],
        false,
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Another job is running"),
        "expected lock contention message, got: {stderr}"
    );
    assert!(
        !state_dir.path().join("board.json").exists(),
        "board.json must not be mutated while job.lock is held"
    );
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "slow nightly E2E (~3m, live pip+npm); run with cargo test --test workflow_run_cli -- --ignored"]
fn workflow_run_coldworlds_pinned_snapshot() {
    let cw = Path::new(COLDWORLDS_PATH);
    if !cw.exists() {
        eprintln!("Skipping Coldworlds E2E: {COLDWORLDS_PATH} not present");
        return;
    }

    let ci_yml = cw.join(".github/workflows/ci.yml");
    let head_before = git_stdout(cw, &["rev-parse", "HEAD"]).trim().to_owned();
    let ci_sha_before = sha256_file(&ci_yml);
    let status_before = git_stdout(cw, &["status", "--porcelain"]);

    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_workflow_cli(
        &[
            "--git",
            COLDWORLDS_PATH,
            COLDWORLDS_PINNED_SHA,
            "--approve",
            "--allow-network",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "--json",
        ],
        &[],
        true,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "Coldworlds run failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let wf: Value = serde_json::from_slice(&out.stdout).expect("WorkflowRunResult json on stdout");
    assert_eq!(wf["passed"], Value::Bool(true));
    assert!(wf["failure_kind"].is_null());
    assert_eq!(wf["revision"], Value::String(COLDWORLDS_PINNED_SHA.into()));

    let jobs = wf["jobs"].as_array().expect("jobs array");
    let verify = jobs
        .iter()
        .find(|j| j["job_id"] == "verify")
        .expect("verify job missing");
    let site = jobs
        .iter()
        .find(|j| j["job_id"] == "site")
        .expect("site job missing");

    assert_eq!(verify["status"], Value::String("passed".into()));
    let verify_steps = verify["steps"].as_array().expect("verify steps");
    assert_eq!(verify_steps.len(), 8);
    assert!(verify_steps
        .iter()
        .all(|s| s["status"] == "passed" && s["exit_code"] == 0));

    assert_eq!(site["status"], Value::String("passed".into()));
    let site_steps = site["steps"].as_array().expect("site steps");
    assert_eq!(site_steps.len(), 6);
    assert!(site_steps
        .iter()
        .all(|s| s["status"] == "passed" && s["exit_code"] == 0));

    let board_raw =
        fs::read_to_string(state_dir.path().join("board.json")).expect("board.json missing");
    let board: Value = serde_json::from_str(&board_raw).expect("board json");
    assert_eq!(
        board["history"][0]["stage"],
        Value::String("workflow".into())
    );
    assert_eq!(board["history"][0]["passed"], Value::Bool(true));

    // Coldworlds repository must remain byte-for-byte unchanged.
    assert_eq!(
        git_stdout(cw, &["rev-parse", "HEAD"]).trim(),
        head_before,
        "Coldworlds HEAD changed"
    );
    assert_eq!(
        sha256_file(&ci_yml),
        ci_sha_before,
        "Coldworlds ci.yml sha256 changed"
    );
    assert_eq!(
        git_stdout(cw, &["status", "--porcelain"]),
        status_before,
        "Coldworlds git status changed"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_pins_symbolic_head_to_resolved_commit_sha() {
    let yaml = r#"name: Pin HEAD
on: [push]
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Echo ok
        run: echo pinned-ok
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", yaml, 0o644)]);
    assert_eq!(sha.len(), 40);
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));

    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_workflow_cli(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            "HEAD",
            "--approve",
            "--state-dir",
            state_dir.path().to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "--json",
        ],
        &[],
        true,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let wf: Value = serde_json::from_slice(&out.stdout).expect("WorkflowRunResult json on stdout");
    assert_eq!(wf["passed"], Value::Bool(true));
    assert_eq!(
        wf["revision"],
        Value::String(sha.clone()),
        "WorkflowRunResult.revision must be pinned to the resolved 40-char SHA"
    );
    assert_ne!(wf["revision"], Value::String("HEAD".into()));

    let board_raw =
        fs::read_to_string(state_dir.path().join("board.json")).expect("board.json missing");
    let board: Value = serde_json::from_str(&board_raw).expect("board json");
    assert_eq!(
        board["history"][0]["sha"],
        Value::String(sha),
        "board.json history[0].sha must be pinned to the resolved 40-char SHA"
    );
    assert_ne!(board["history"][0]["sha"], Value::String("HEAD".into()));
}
