use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tar::{Builder, Header};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");
const COLDWORLDS_REPO: &str = "/home/juno/coldworlds";
const COLDWORLDS_HEAD: &str = "1af178f3cb15e1f07dd212c51101b391310a9b62";
const COLDWORLDS_CI_SHA256: &str =
    "7543bcc2174c3ce99b22c60a0baff8dfb3b3b7090a294501e39ae49bf5d1dbdd";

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

fn write_tgz(path: &Path, entry_path: &str, content: &[u8]) {
    let file = fs::File::create(path).expect("create tgz");
    let enc = GzEncoder::new(file, Compression::default());
    let mut tar = Builder::new(enc);
    let mut header = Header::new_gnu();
    header.set_size(content.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, entry_path, content)
        .expect("append entry");
    tar.finish().expect("finish tar");
}

#[test]
fn coldworlds_pinned_snapshot_matches_plan_and_leaves_repo_untouched() {
    if !Path::new(COLDWORLDS_REPO).is_dir() {
        eprintln!("Skipping Coldworlds test: {COLDWORLDS_REPO} is not present");
        return;
    }

    let head_before = git_read_only(COLDWORLDS_REPO, &["rev-parse", "HEAD"]);
    let status_before = git_read_only(COLDWORLDS_REPO, &["status", "--porcelain"]);
    let file_before = fs::read(Path::new(COLDWORLDS_REPO).join(".github/workflows/ci.yml"))
        .expect("read coldworlds ci.yml");
    let sha_before = sha256_hex(&file_before);

    // JSON mode
    let out_json = run_cli(&[
        "--workflow-plan",
        "--git",
        COLDWORLDS_REPO,
        COLDWORLDS_HEAD,
        "--json",
    ]);
    assert_eq!(
        out_json.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    assert!(out_json.stderr.is_empty());

    let plan: Value = serde_json::from_slice(&out_json.stdout).expect("valid json plan");
    assert_eq!(plan["schema_version"], 1);
    assert_eq!(plan["launchable"], true);
    assert_eq!(plan["sha256"], COLDWORLDS_CI_SHA256);
    assert_eq!(plan["name"], "CI");
    assert_eq!(plan["permissions"]["contents"], "read");
    assert_eq!(plan["env"], serde_json::json!({}));
    assert_eq!(plan["diagnostics"].as_array().unwrap().len(), 0);

    let triggers = plan["triggers"].as_array().unwrap();
    assert_eq!(triggers.len(), 2);
    assert_eq!(triggers[0]["event"], "push");
    assert_eq!(triggers[0]["branches"], serde_json::json!(["main"]));
    assert_eq!(triggers[1]["event"], "pull_request");

    let jobs = plan["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 2);

    // Job 1: verify (8 steps, python 3.12)
    let verify = &jobs[0];
    assert_eq!(verify["id"], "verify");
    assert_eq!(verify["launchable"], true);
    assert_eq!(
        verify["runner"]["labels"],
        serde_json::json!(["ubuntu-latest"])
    );
    assert_eq!(verify["runner"]["host_os"], "linux");
    let verify_steps = verify["steps"].as_array().unwrap();
    assert_eq!(verify_steps.len(), 8);
    assert_eq!(verify_steps[0]["kind"]["kind"], "checkout");
    assert_eq!(
        verify_steps[0]["kind"]["action"]["repository"],
        "actions/checkout"
    );
    assert_eq!(verify_steps[1]["kind"]["kind"], "setup_python");
    assert_eq!(verify_steps[1]["kind"]["python_version"], "3.12");
    assert_eq!(verify_steps[2]["kind"]["kind"], "run");
    assert!(verify_steps[2]["kind"]["command"]
        .as_str()
        .unwrap()
        .starts_with("pip install "));
    assert_eq!(verify_steps[7]["kind"]["command"], "PYTHONPATH=. pytest -q");

    // Job 2: site (6 steps, node 24, cache npm, site/package-lock.json)
    let site = &jobs[1];
    assert_eq!(site["id"], "site");
    assert_eq!(site["launchable"], true);
    assert_eq!(
        site["runner"]["labels"],
        serde_json::json!(["ubuntu-latest"])
    );
    assert_eq!(site["runner"]["host_os"], "linux");
    let site_steps = site["steps"].as_array().unwrap();
    assert_eq!(site_steps.len(), 6);
    assert_eq!(site_steps[0]["kind"]["kind"], "checkout");
    assert_eq!(site_steps[1]["kind"]["kind"], "setup_node");
    assert_eq!(site_steps[1]["kind"]["node_version"], "24");
    assert_eq!(site_steps[1]["kind"]["cache"], "npm");
    assert_eq!(
        site_steps[1]["kind"]["cache_dependency_path"],
        "site/package-lock.json"
    );
    assert_eq!(site_steps[2]["kind"]["command"], "npm --prefix site ci");
    assert_eq!(
        site_steps[3]["kind"]["command"],
        "npm --prefix site run check"
    );
    assert_eq!(
        site_steps[4]["kind"]["command"],
        "npm --prefix site run test"
    );
    assert_eq!(
        site_steps[5]["kind"]["command"],
        "npm --prefix site run build"
    );

    // Text mode
    let out_text = run_cli(&["--workflow-plan", "--git", COLDWORLDS_REPO, COLDWORLDS_HEAD]);
    assert_eq!(out_text.status.code(), Some(0));
    let text = String::from_utf8(out_text.stdout).expect("utf8 text");
    assert!(text.contains("Status: launchable"));
    assert!(text.contains(COLDWORLDS_CI_SHA256));
    assert!(text.contains("push (branches: [main])"));
    assert!(text.contains("pull_request"));
    assert!(text.contains("Job: verify [launchable]"));
    assert!(text.contains("Job: site [launchable]"));
    assert!(text.contains("python 3.12"));
    assert!(text.contains("node 24"));
    assert!(text.contains("cache=npm"));
    assert!(text.contains("cache-dependency-path=site/package-lock.json"));
    assert!(text.contains("PYTHONPATH=. pytest -q"));
    assert!(
        text.contains("npm --prefix site build") || text.contains("npm --prefix site run build")
    );
    assert!(text.find("Job: verify").unwrap() < text.find("Job: site").unwrap());

    // Snapshot immutability check
    let head_after = git_read_only(COLDWORLDS_REPO, &["rev-parse", "HEAD"]);
    let status_after = git_read_only(COLDWORLDS_REPO, &["status", "--porcelain"]);
    let file_after = fs::read(Path::new(COLDWORLDS_REPO).join(".github/workflows/ci.yml"))
        .expect("read coldworlds ci.yml after");
    assert_eq!(head_before, head_after);
    assert_eq!(status_before, status_after);
    assert_eq!(sha_before, sha256_hex(&file_after));
}

#[test]
fn temp_git_repo_pinned_snapshot_ignores_dirty_worktree() {
    let workflow = r#"name: CI
on:
  push:
    branches: ["main"]
  pull_request:
permissions:
  contents: read
jobs:
  verify:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065
        with:
          python-version: "3.12"
      - run: python3 -m unittest
  site:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020
        with:
          node-version: 24
          cache: npm
          cache-dependency-path: site/package-lock.json
      - run: npm --prefix site run build
"#;
    let expected_sha = sha256_hex(workflow.as_bytes());
    let (repo_dir, sha) = init_temp_git_repo(".github/workflows/ci.yml", workflow);

    // Dirty the working tree with invalid YAML after committing.
    fs::write(
        repo_dir.path().join(".github/workflows/ci.yml"),
        "not: [valid: yaml",
    )
    .expect("dirty workflow");

    let out = run_cli(&[
        "--workflow-plan",
        "--git",
        repo_dir.path().to_str().unwrap(),
        &sha,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let plan: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(plan["launchable"], true);
    assert_eq!(plan["sha256"], expected_sha);
    assert_eq!(plan["jobs"][0]["id"], "verify");
    assert_eq!(
        plan["jobs"][0]["steps"][1]["kind"]["python_version"],
        "3.12"
    );
    assert_eq!(plan["jobs"][1]["id"], "site");
    assert_eq!(plan["jobs"][1]["steps"][1]["kind"]["node_version"], "24");
    assert_eq!(plan["jobs"][1]["steps"][1]["kind"]["cache"], "npm");
    assert_eq!(
        plan["jobs"][1]["steps"][1]["kind"]["cache_dependency_path"],
        "site/package-lock.json"
    );
}

#[test]
fn archive_source_dry_run_parses_custom_workflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let archive = dir.path().join("snapshot.tar.gz");
    let workflow = r#"name: Archive CI
on: push
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#;
    write_tgz(
        &archive,
        "acme-widget-deadbeef/.github/workflows/custom.yml",
        workflow.as_bytes(),
    );

    let out = run_cli(&[
        "--workflow-plan",
        "--archive",
        archive.to_str().unwrap(),
        "--workflow",
        ".github/workflows/custom.yml",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let plan: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(plan["launchable"], true);
    assert_eq!(plan["source"]["kind"], "archive");
    assert_eq!(
        plan["source"]["workflow_path"],
        ".github/workflows/custom.yml"
    );
    assert_eq!(plan["name"], "Archive CI");
}

#[test]
fn unsupported_step_and_features_exit_2_with_diagnostics() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("unsupported.yml");
    let workflow = r#"name: Unsupported Fixture
on: push
permissions:
  contents: write
jobs:
  package:
    runs-on: ubuntu-latest
    services:
      db:
        image: postgres:16
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/upload-artifact@v4
        with:
          name: dist
          path: out/
"#;
    fs::write(&file, workflow).expect("write fixture");

    let out_json = run_cli(&[
        "--workflow-plan",
        "--file",
        file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        out_json.status.code(),
        Some(2),
        "expected exit 2, stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let plan: Value = serde_json::from_slice(&out_json.stdout).expect("json");
    assert_eq!(plan["launchable"], false);
    assert_eq!(plan["jobs"][0]["launchable"], false);

    let diags = plan["diagnostics"].as_array().unwrap();
    assert!(diags.iter().any(|d| {
        d["code"] == "unsupported_action"
            && d["job_id"] == "package"
            && d["step_index"] == 1
            && d["path"] == "jobs.package.steps[1].uses"
            && d["message"]
                .as_str()
                .unwrap()
                .contains("actions/upload-artifact")
    }));
    assert!(diags
        .iter()
        .any(|d| d["code"] == "unsupported_feature"
            && d["path"].as_str().unwrap().contains("services")));
    assert!(diags.iter().any(|d| d["code"] == "unsupported_permission"));

    // Text mode also exits 2 and prints diagnostics to stdout.
    let out_text = run_cli(&["--workflow-plan", "--file", file.to_str().unwrap()]);
    assert_eq!(out_text.status.code(), Some(2));
    let text = String::from_utf8(out_text.stdout).expect("utf8");
    assert!(text.contains("Status: rejected (not launchable)"));
    assert!(text.contains("[ERROR] unsupported_action"));
    assert!(text.contains("job=package step=1"));
    assert!(text.contains("actions/upload-artifact@v4"));
}

#[test]
fn non_coldworlds_workflow_env_and_working_directory_inheritance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("widget.yml");
    let workflow = r#"name: Widget Pipeline
on:
  push:
    branches: ["release"]
env:
  GLOBAL_VAR: from-workflow
  SHARED_VAR: workflow-value
defaults:
  run:
    working-directory: packages/api
    shell: sh
jobs:
  lint_api:
    runs-on: ubuntu-latest
    env:
      SHARED_VAR: job-value
      JOB_ONLY: present
    steps:
      - uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065
        with:
          python-version: "3.11"
      - name: Inherit cwd and shell
        run: echo "$SHARED_VAR"
      - name: Override cwd and env
        working-directory: packages/shared
        env:
          SHARED_VAR: step-value
        run: printf '%s\n' "$SHARED_VAR"
  bundle_docs:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020
        with:
          node-version: "22"
      - run: node --version
"#;
    fs::write(&file, workflow).expect("write widget.yml");

    let out = run_cli(&[
        "--workflow-plan",
        "--file",
        file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let plan: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(plan["launchable"], true);
    assert_eq!(plan["name"], "Widget Pipeline");
    assert_eq!(plan["env"]["GLOBAL_VAR"], "from-workflow");
    assert_eq!(plan["env"]["SHARED_VAR"], "workflow-value");

    let lint = &plan["jobs"][0];
    assert_eq!(lint["id"], "lint_api");
    assert_eq!(lint["env"]["SHARED_VAR"], "job-value");
    assert_eq!(lint["env"]["JOB_ONLY"], "present");
    assert_eq!(lint["steps"][0]["kind"]["python_version"], "3.11");
    assert_eq!(
        lint["steps"][1]["kind"]["working_directory"],
        "packages/api"
    );
    assert_eq!(lint["steps"][1]["kind"]["shell"], "sh");
    assert_eq!(
        lint["steps"][2]["kind"]["working_directory"],
        "packages/shared"
    );
    assert_eq!(lint["steps"][2]["env"]["SHARED_VAR"], "step-value");

    let docs = &plan["jobs"][1];
    assert_eq!(docs["id"], "bundle_docs");
    assert_eq!(docs["steps"][0]["kind"]["node_version"], "22");
    assert_eq!(docs["steps"][1]["kind"]["command"], "node --version");
}

#[test]
fn trap_command_never_executes_and_never_touches_state_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake_home = tempfile::tempdir().expect("fake home");
    let sentinel = dir.path().join("sentinel-must-not-exist");
    let script_sentinel = dir.path().join("script-sentinel-must-not-exist");
    let trap_script = dir.path().join("priism-actions.sh");
    fs::write(
        &trap_script,
        format!(
            "#!/bin/sh\ntouch '{}'\nexit 42\n",
            script_sentinel.display()
        ),
    )
    .expect("write trap script");

    let file = dir.path().join("trap.yml");
    let trap_cmd = format!("touch '{}' && exit 99", sentinel.display());
    let workflow = format!(
        "name: Trap\non: push\njobs:\n  trap_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: {trap_cmd}\n"
    );
    fs::write(&file, workflow).expect("write trap.yml");

    let out = Command::new(BIN)
        .args(["--workflow-plan", "--file", file.to_str().unwrap()])
        .env("HOME", fake_home.path())
        .output()
        .expect("run binary");
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).expect("utf8");
    assert!(text.contains(&trap_cmd));
    assert!(!sentinel.exists(), "trap run command must never execute");
    assert!(
        !script_sentinel.exists(),
        "trap priism-actions.sh must never execute"
    );
    assert!(
        !fake_home
            .path()
            .join(".local/state/priism-actions")
            .exists(),
        "dry run must never create or touch state directory"
    );
}

#[test]
fn cli_usage_and_io_errors_exit_1() {
    let cases: &[&[&str]] = &[
        &["--workflow-plan"],
        &["--workflow-plan", "--bogus"],
        &["--workflow-plan", "--git", "/tmp"],
        &[
            "--workflow-plan",
            "--file",
            "/tmp/nonexistent-workflow-file-for-priism-test.yml",
        ],
        &[
            "--workflow-plan",
            "--file",
            "/tmp/a.yml",
            "--workflow",
            ".github/workflows/ci.yml",
        ],
        &["--workflow-plan", "--git", "/tmp", "-bad-rev"],
        &[
            "--workflow-plan",
            "--git",
            "/tmp",
            "HEAD",
            "--workflow",
            "../escape.yml",
        ],
    ];

    for args in cases {
        let out = run_cli(args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "args {:?} expected exit 1, got {:?}, stdout={}, stderr={}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !out.stderr.is_empty(),
            "args {:?} should print error to stderr",
            args
        );
    }
}
