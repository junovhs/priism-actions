use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");
const KEYHANDOFF_REPO: &str = "/home/juno/keyhandoff";
const KEYHANDOFF_HEAD: &str = "ac862f3e0d1bbdd16ad7b220a67f7da2515b3b69";

fn run_cli(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("failed to execute priism-actions binary")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn git_read_only(repo: &str, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("git output not utf8")
}

fn init_temp_git_repo(workflow_rel_path: &str, content: &str) -> (TempDir, String) {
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
    let wf_file = root.join(workflow_rel_path);
    fs::create_dir_all(wf_file.parent().unwrap()).expect("create workflow dir");
    fs::write(&wf_file, content).expect("write workflow");
    run(&["add", workflow_rel_path]);
    run(&["commit", "-m", "add workflow"]);
    let sha = run(&["rev-parse", "HEAD"]).trim().to_owned();
    (dir, sha)
}

#[test]
fn workflow_run_rejects_bad_artifacts_dir_and_host_adapter_flags() {
    let (repo_dir, sha) = init_temp_git_repo(
        ".github/workflows/ci.yml",
        "name: CI\non: [push]\njobs:\n  ok:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
    );
    let repo = repo_dir.path().to_str().unwrap();

    let cases: &[(&[&str], &str)] = &[
        (&["--artifacts-dir"], "Missing <DIR> after --artifacts-dir"),
        (
            &["--artifacts-dir", ""],
            "Empty <DIR> after --artifacts-dir",
        ),
        (
            &["--artifacts-dir", "a", "--artifacts-dir", "b"],
            "Duplicate --artifacts-dir",
        ),
        (
            &["--host-adapter"],
            "Missing <os>=<path> after --host-adapter",
        ),
        (&["--host-adapter", "windows"], "Expected <os>=<path>"),
        (
            &["--host-adapter", "freebsd=/bin/true"],
            "Invalid host OS 'freebsd'",
        ),
        (&["--host-adapter", "windows="], "Empty adapter path"),
        (
            &[
                "--host-adapter",
                "windows=/bin/true",
                "--host-adapter",
                "windows=/bin/false",
            ],
            "Duplicate --host-adapter for host OS 'windows'",
        ),
    ];

    for (extra, expected_err) in cases {
        let mut args = vec!["--workflow-run", "--git", repo, &sha];
        args.extend_from_slice(extra);
        let out = run_cli(&args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {extra:?}, got {:?}; stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "expected stderr containing '{expected_err}' for {extra:?}, got: {stderr}"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_three_os_matrix_fail_fast_false_runs_linux_and_reports_missing_hosts() {
    let wf = r#"name: Three OS Matrix
on: [push]
jobs:
  check:
    strategy:
      fail-fast: false
      matrix:
        os: [ubuntu-latest, windows-latest, macos-latest]
    runs-on: ${{ matrix.os }}
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - uses: actions/setup-node@v4
        with:
          node-version: "22"
      - name: Verify toolchains and write artifact
        run: |
          rustc --version
          cargo --version
          node --version
          mkdir -p dist
          printf 'linux-ok\n' > dist/report.txt
      - uses: actions/upload-artifact@v4
        with:
          name: linux-report
          path: dist/report.txt
"#;
    let (repo_dir, _sha) = init_temp_git_repo(".github/workflows/ci.yml", wf);
    // setup-node prep expects package.json and package-lock.json at the committed revision.
    fs::write(
        repo_dir.path().join("package.json"),
        r#"{"name":"matrix-smoke","private":true,"version":"0.0.0"}"#,
    )
    .expect("write package.json");
    fs::write(
        repo_dir.path().join("package-lock.json"),
        r#"{"name":"matrix-smoke","version":"0.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"matrix-smoke","version":"0.0.0"}}}"#,
    )
    .expect("write package-lock.json");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_dir.path())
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
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8")
    };
    git(&["add", "package.json", "package-lock.json"]);
    git(&["commit", "-m", "add node manifests"]);
    let sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let artifacts_dir = tempfile::tempdir().expect("artifacts dir");

    let out = run_cli(&[
        "--workflow-run",
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--approve",
        "--allow-network",
        "--state-dir",
        state_dir.path().to_str().unwrap(),
        "--cache-dir",
        cache_dir.path().to_str().unwrap(),
        "--artifacts-dir",
        artifacts_dir.path().to_str().unwrap(),
        "--json",
    ]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 because windows/macos hosts are missing; stdout={stdout}; stderr={stderr}"
    );

    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout={stdout}\nstderr={stderr}"));
    assert_eq!(json["passed"], false);
    assert_eq!(json["failure_kind"], "runner");

    let jobs = json["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 3, "expected 3 expanded matrix jobs: {json}");

    let linux_job = jobs
        .iter()
        .find(|j| j["job_id"].as_str().is_some_and(|id| id.contains("ubuntu")))
        .expect("linux matrix job");
    assert_eq!(linux_job["status"], "passed", "linux job: {linux_job}");
    let run_step = linux_job["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "Verify toolchains and write artifact")
        .expect("run step");
    let run_out = run_step["output"].as_str().unwrap_or("");
    assert!(
        run_out.contains("rustc "),
        "missing rustc version: {run_out}"
    );
    assert!(
        run_out.contains("cargo "),
        "missing cargo version: {run_out}"
    );
    assert!(
        run_out.contains("v22"),
        "missing node v22 version: {run_out}"
    );

    // Verify uploaded artifact SHA-256 matches both JSON record and file in --artifacts-dir.
    let expected_bytes = b"linux-ok\n";
    let expected_sha = sha256_hex(expected_bytes);
    let stored_file = artifacts_dir
        .path()
        .join("linux-report/files/dist/report.txt");
    assert!(
        stored_file.is_file(),
        "expected artifact file at {}",
        stored_file.display()
    );
    assert_eq!(sha256_hex(&fs::read(&stored_file).unwrap()), expected_sha);

    let artifacts = json["artifacts"].as_array().expect("artifacts array");
    let rec = artifacts
        .iter()
        .find(|a| a["name"] == "linux-report")
        .expect("linux-report artifact record");
    assert_eq!(rec["host_os"], "linux");
    assert_eq!(rec["files"][0]["sha256"], expected_sha);

    // Windows and macOS must honestly report RunnerError / Runner failure, never green.
    for os_label in ["windows", "macos"] {
        let job = jobs
            .iter()
            .find(|j| j["job_id"].as_str().is_some_and(|id| id.contains(os_label)))
            .unwrap_or_else(|| panic!("missing {os_label} job in {jobs:?}"));
        assert_eq!(job["status"], "runner_error", "{os_label} job: {job}");
        assert_eq!(job["failure_kind"], "runner", "{os_label} job: {job}");
        let msg = job["steps"][0]["output"].as_str().unwrap_or("");
        assert!(
            msg.contains("Required host OS") && msg.contains("unavailable"),
            "unexpected missing-host message for {os_label}: {msg}"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_matrix_fail_fast_true_skips_remaining_siblings() {
    let wf = r#"name: Fail Fast Matrix
on: [push]
jobs:
  check:
    strategy:
      fail-fast: true
      matrix:
        variant: [a-fail, b-skip, c-skip]
    runs-on: ubuntu-latest
    steps:
      - name: Run variant
        run: |
          if [ "${{ matrix.variant }}" = "a-fail" ]; then
            echo "boom"
            exit 1
          fi
          echo "should not run"
"#;
    let (repo_dir, _sha) = init_temp_git_repo(".github/workflows/ci.yml", wf);
    // setup-node prep expects package.json and package-lock.json at the committed revision.
    fs::write(
        repo_dir.path().join("package.json"),
        r#"{"name":"matrix-smoke","private":true,"version":"0.0.0"}"#,
    )
    .expect("write package.json");
    fs::write(
        repo_dir.path().join("package-lock.json"),
        r#"{"name":"matrix-smoke","version":"0.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"matrix-smoke","version":"0.0.0"}}}"#,
    )
    .expect("write package-lock.json");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_dir.path())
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
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8")
    };
    git(&["add", "package.json", "package-lock.json"]);
    git(&["commit", "-m", "add node manifests"]);
    let sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_cli(&[
        "--workflow-run",
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--approve",
        "--state-dir",
        state_dir.path().to_str().unwrap(),
        "--cache-dir",
        cache_dir.path().to_str().unwrap(),
        "--json",
    ]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 on matrix failure; stdout={stdout}; stderr={stderr}"
    );

    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout={stdout}\nstderr={stderr}"));
    assert_eq!(json["passed"], false);
    assert_eq!(json["failure_kind"], "project");

    let jobs = json["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 3, "expected 3 expanded matrix jobs: {json}");
    assert_eq!(jobs[0]["status"], "failed", "first job: {}", jobs[0]);
    assert_eq!(jobs[0]["failure_kind"], "project");
    assert_eq!(jobs[1]["status"], "skipped", "second job: {}", jobs[1]);
    assert_eq!(jobs[2]["status"], "skipped", "third job: {}", jobs[2]);
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_cross_job_upload_and_download_artifact_verifies_sha256() {
    let wf = r#"name: Artifact Handoff
on: [push]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - name: Produce payload
        run: |
          mkdir -p out
          printf 'artifact-handoff-payload\n' > out/hello.txt
      - uses: actions/upload-artifact@v4
        with:
          name: bundle
          path: out/hello.txt
  verify:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - uses: actions/download-artifact@v4
        with:
          name: bundle
          path: downloaded
      - name: Verify payload
        run: |
          test "$(cat downloaded/out/hello.txt)" = "artifact-handoff-payload"
          echo "verified-ok"
"#;
    let (repo_dir, _sha) = init_temp_git_repo(".github/workflows/ci.yml", wf);
    // setup-node prep expects package.json and package-lock.json at the committed revision.
    fs::write(
        repo_dir.path().join("package.json"),
        r#"{"name":"matrix-smoke","private":true,"version":"0.0.0"}"#,
    )
    .expect("write package.json");
    fs::write(
        repo_dir.path().join("package-lock.json"),
        r#"{"name":"matrix-smoke","version":"0.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"matrix-smoke","version":"0.0.0"}}}"#,
    )
    .expect("write package-lock.json");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo_dir.path())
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
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8")
    };
    git(&["add", "package.json", "package-lock.json"]);
    git(&["commit", "-m", "add node manifests"]);
    let sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let artifacts_dir = tempfile::tempdir().expect("artifacts dir");

    let out = run_cli(&[
        "--workflow-run",
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--approve",
        "--allow-network",
        "--state-dir",
        state_dir.path().to_str().unwrap(),
        "--cache-dir",
        cache_dir.path().to_str().unwrap(),
        "--artifacts-dir",
        artifacts_dir.path().to_str().unwrap(),
        "--json",
    ]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0 on artifact handoff; stdout={stdout}; stderr={stderr}"
    );

    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout={stdout}\nstderr={stderr}"));
    assert_eq!(json["passed"], true);

    let jobs = json["jobs"].as_array().expect("jobs array");
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[0]["job_id"], "build");
    assert_eq!(jobs[0]["status"], "passed");
    assert_eq!(jobs[1]["job_id"], "verify");
    assert_eq!(jobs[1]["status"], "passed");

    let verify_out = jobs[1]["steps"][1]["output"].as_str().unwrap_or("");
    assert!(
        verify_out.contains("verified-ok"),
        "verify output: {verify_out}"
    );

    let expected_sha = sha256_hex(b"artifact-handoff-payload\n");
    let artifacts = json["artifacts"].as_array().expect("artifacts array");
    let bundle = artifacts
        .iter()
        .find(|a| a["name"] == "bundle")
        .expect("bundle artifact record");
    assert_eq!(bundle["files"][0]["sha256"], expected_sha);
}

#[test]
fn keyhandoff_pinned_workflows_plan_cleanly_and_block_release_write_jobs() {
    if !Path::new(KEYHANDOFF_REPO).is_dir() {
        eprintln!("Skipping KeyHandoff test: {KEYHANDOFF_REPO} is not present");
        return;
    }

    let head_before = git_read_only(KEYHANDOFF_REPO, &["rev-parse", "HEAD"]);
    let status_before = git_read_only(KEYHANDOFF_REPO, &["status", "--porcelain"]);

    // 1. check.yml
    let check_out = run_cli(&[
        "--workflow-plan",
        "--git",
        KEYHANDOFF_REPO,
        KEYHANDOFF_HEAD,
        "--workflow",
        ".github/workflows/check.yml",
        "--json",
    ]);
    let check_stdout = String::from_utf8_lossy(&check_out.stdout);
    let check_stderr = String::from_utf8_lossy(&check_out.stderr);
    let check_json: Value = serde_json::from_str(&check_stdout).unwrap_or_else(|e| {
        panic!("invalid check.yml JSON: {e}\nstdout={check_stdout}\nstderr={check_stderr}")
    });

    let check_jobs = check_json["jobs"].as_array().expect("check.yml jobs");
    for os_job in ["linux", "windows", "macos"] {
        assert!(
            check_jobs.iter().any(|j| j["id"] == os_job),
            "expected '{os_job}' job in check.yml: {check_jobs:?}"
        );
    }

    let linux_check = check_jobs.iter().find(|j| j["id"] == "linux").unwrap();
    let linux_steps = linux_check["steps"].as_array().unwrap();
    assert!(
        linux_steps.iter().any(|s| s["kind"]["kind"] == "setup_rust"
            || s["kind"]["action"]["raw"]
                .as_str()
                .is_some_and(|r| r.starts_with("dtolnay/rust-toolchain@"))),
        "expected setup_rust step in check.yml linux job: {linux_steps:?}"
    );
    assert!(
        linux_steps
            .iter()
            .any(|s| s["kind"]["kind"] == "setup_node"),
        "expected setup_node step in check.yml linux job: {linux_steps:?}"
    );
    assert!(
        linux_steps
            .iter()
            .any(|s| s["kind"]["kind"] == "upload_artifact"),
        "expected upload_artifact step in check.yml linux job: {linux_steps:?}"
    );

    // 2. release.yml
    let rel_out = run_cli(&[
        "--workflow-plan",
        "--git",
        KEYHANDOFF_REPO,
        KEYHANDOFF_HEAD,
        "--workflow",
        ".github/workflows/release.yml",
        "--json",
    ]);
    let rel_stdout = String::from_utf8_lossy(&rel_out.stdout);
    let rel_stderr = String::from_utf8_lossy(&rel_out.stderr);
    assert_eq!(
        rel_out.status.code(),
        Some(2),
        "expected exit 2 for release.yml (write permissions blocked); stdout={rel_stdout}; stderr={rel_stderr}"
    );
    let rel_json: Value = serde_json::from_str(&rel_stdout).unwrap_or_else(|e| {
        panic!("invalid release.yml JSON: {e}\nstdout={rel_stdout}\nstderr={rel_stderr}")
    });
    assert_eq!(rel_json["launchable"], false);

    let rel_jobs = rel_json["jobs"].as_array().expect("release.yml jobs");
    for blocked in ["plan", "draft"] {
        let job = rel_jobs
            .iter()
            .find(|j| j["id"] == blocked)
            .unwrap_or_else(|| panic!("expected '{blocked}' job in release.yml"));
        assert_eq!(
            job["launchable"], false,
            "job '{blocked}' must remain blocked: {job}"
        );
    }

    // Verify 3-OS build matrix expansion produced linux, windows, and macos jobs.
    let build_jobs: Vec<&Value> = rel_jobs
        .iter()
        .filter(|j| j["template_job_id"] == "build")
        .collect();
    assert_eq!(
        build_jobs.len(),
        3,
        "expected 3 expanded build matrix jobs in release.yml: {build_jobs:?}"
    );
    for os_host in ["linux", "windows", "macos"] {
        assert!(
            build_jobs.iter().any(|j| j["runner"]["host_os"] == os_host),
            "expected expanded build job with host_os='{os_host}': {build_jobs:?}"
        );
    }

    // Ensure KeyHandoff repo remained completely untouched.
    let head_after = git_read_only(KEYHANDOFF_REPO, &["rev-parse", "HEAD"]);
    let status_after = git_read_only(KEYHANDOFF_REPO, &["status", "--porcelain"]);
    assert_eq!(head_before, head_after, "KeyHandoff HEAD changed!");
    assert_eq!(
        status_before, status_after,
        "KeyHandoff working tree changed!"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_download_artifact_rejects_dangling_symlink_escape() {
    let outside_dir = tempfile::tempdir().expect("outside dir");
    let escaped_target = outside_dir.path().join("ESCAPED_OUTSIDE_FILE");
    let escaped_str = escaped_target.to_str().unwrap();

    let wf = format!(
        r#"name: Symlink Escape Repro
on: [push]
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - name: Produce payload
        run: |
          mkdir -p dist
          printf 'secret-payload\n' > dist/app.bin
      - uses: actions/upload-artifact@v4
        with:
          name: escape-pkg
          path: dist/app.bin
  consume:
    needs: build
    runs-on: ubuntu-latest
    steps:
      - name: Plant dangling symlink
        run: |
          mkdir -p fetched/dist
          ln -s '{escaped_str}' fetched/dist/app.bin
      - uses: actions/download-artifact@v4
        with:
          name: escape-pkg
          path: fetched
"#
    );

    let (repo_dir, sha) = init_temp_git_repo(".github/workflows/ci.yml", &wf);
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let artifacts_dir = tempfile::tempdir().expect("artifacts dir");

    let out = run_cli(&[
        "--workflow-run",
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--approve",
        "--state-dir",
        state_dir.path().to_str().unwrap(),
        "--cache-dir",
        cache_dir.path().to_str().unwrap(),
        "--artifacts-dir",
        artifacts_dir.path().to_str().unwrap(),
        "--json",
    ]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 on dangling symlink escape; stdout={stdout}; stderr={stderr}"
    );
    assert!(
        !escaped_target.exists(),
        "CRITICAL: dangling symlink escape created host file at {}!",
        escaped_target.display()
    );

    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout={stdout}\nstderr={stderr}"));
    assert_eq!(json["passed"], false);
    assert_eq!(json["failure_kind"], "runner");
    let consume = json["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["job_id"] == "consume")
        .expect("consume job");
    assert_eq!(consume["status"], "runner_error", "consume job: {consume}");
    assert_eq!(consume["failure_kind"], "runner");
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_run_host_adapter_never_fakes_non_linux_job_locally() {
    let wf = r#"name: Windows Host Adapter Guard
on: [push]
jobs:
  win:
    runs-on: windows-latest
    steps:
      - run: echo hi
"#;
    let (repo_dir, sha) = init_temp_git_repo(".github/workflows/ci.yml", wf);
    let state_dir = tempfile::tempdir().expect("state dir");
    let cache_dir = tempfile::tempdir().expect("cache dir");

    let out = run_cli(&[
        "--workflow-run",
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--approve",
        "--host-adapter",
        "windows=/bin/true",
        "--state-dir",
        state_dir.path().to_str().unwrap(),
        "--cache-dir",
        cache_dir.path().to_str().unwrap(),
        "--json",
    ]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 (never fake green for windows job on linux); stdout={stdout}; stderr={stderr}"
    );

    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout={stdout}\nstderr={stderr}"));
    assert_eq!(json["passed"], false);
    assert_eq!(json["failure_kind"], "runner");
    let win_job = &json["jobs"][0];
    assert_eq!(win_job["job_id"], "win");
    assert_eq!(win_job["status"], "runner_error", "win job: {win_job}");
    assert_eq!(win_job["failure_kind"], "runner");
    let msg = win_job["steps"][0]["output"].as_str().unwrap_or("");
    assert!(
        msg.contains("cannot execute 'windows' job 'win' locally"),
        "unexpected error message: {msg}"
    );
}
