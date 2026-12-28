use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");
const PRIISM_REPO_PATH: &str = "/home/juno/priism";

fn unique_marker(label: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("priism-w20-{label}-{}-{nanos}", std::process::id())
}

fn has_process_with_marker(marker: &str) -> bool {
    let own_pid = std::process::id().to_string();
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name.to_string_lossy();
        if pid == own_pid || !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if bytes.windows(marker.len()).any(|w| w == marker.as_bytes()) {
            return true;
        }
    }
    false
}

fn count_priism_job_dirs(tmpdir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(tmpdir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("priism-job-"))
        .count()
}

fn run_cli(args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args);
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

fn git_readonly_stdout(repo: &Path, args: &[&str]) -> String {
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

fn host_has_playwright_chromium() -> bool {
    let Some(home) = std::env::var_os("HOME") else {
        return false;
    };
    let dir = Path::new(&home).join(".cache").join("ms-playwright");
    if !dir.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.starts_with("chromium-") || name.starts_with("chromium_headless_shell-")
    })
}

const SERVER_PY: &str = r#"
import http.server
import socketserver
import sys

port_file = sys.argv[1]
_marker = sys.argv[2]

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"<!doctype html><html><body><h1 id='status'>PRIISM_BROWSER_E2E_OK</h1></body></html>"
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, format, *args):
        pass

with socketserver.TCPServer(("127.0.0.1", 0), Handler) as httpd:
    port = httpd.server_address[1]
    with open(port_file, "w", encoding="utf-8") as f:
        f.write(str(port))
    httpd.serve_forever()
"#;

const PACKAGE_SH: &str = r#"#!/bin/sh
set -eu
if [ "${1:-}" = "--dry-run" ]; then
  echo "DRY_RUN_PACKAGE_OK"
  exit 0
fi
echo "Unexpected non-dry-run package invocation" >&2
exit 1
"#;

fn browser_workflow_yaml(marker: &str, mode: &str) -> String {
    let middle_step = match mode {
        "success" => format!(
            r#"      - name: Start server, render with Chromium, and check ffmpeg
        run: |
          set -eu
          PORT_FILE="$RUNNER_TEMP/server.port"
          python3 server.py "$PORT_FILE" "{marker}" >/dev/null 2>&1 &
          SERVER_PID=$!
          i=0
          while [ ! -s "$PORT_FILE" ] && [ "$i" -lt 50 ]; do
            sleep 0.1
            i=$((i + 1))
          done
          test -s "$PORT_FILE"
          PORT=$(cat "$PORT_FILE")
          test -n "$PLAYWRIGHT_BROWSERS_PATH"
          CHROME=$(find "$PLAYWRIGHT_BROWSERS_PATH" -maxdepth 3 -type f \( -name chrome-headless-shell -o -name headless_shell -o -name chrome \) | sort -r | head -n 1)
          test -n "$CHROME"
          "$CHROME" --headless --no-sandbox --disable-gpu --disable-dev-shm-usage --dump-dom "http://127.0.0.1:$PORT/" > "$RUNNER_TEMP/dom.txt"
          grep -q "PRIISM_BROWSER_E2E_OK" "$RUNNER_TEMP/dom.txt"
          echo "DOM_RENDER_OK"
          ffmpeg -version | head -n 1
          echo "SERVER_PID=$SERVER_PID"
"#
        ),
        "project_failure" => format!(
            r#"      - name: Start server and fail project check
        run: |
          set -eu
          PORT_FILE="$RUNNER_TEMP/server.port"
          python3 server.py "$PORT_FILE" "{marker}" >/dev/null 2>&1 &
          i=0
          while [ ! -s "$PORT_FILE" ] && [ "$i" -lt 50 ]; do
            sleep 0.1
            i=$((i + 1))
          done
          test -s "$PORT_FILE"
          echo "PROJECT_CHECK_FAILED" >&2
          exit 1
"#
        ),
        "timeout" => format!(
            r#"      - name: Start server and exceed timeout
        run: |
          set -eu
          PORT_FILE="$RUNNER_TEMP/server.port"
          python3 server.py "$PORT_FILE" "{marker}" >/dev/null 2>&1 &
          i=0
          while [ ! -s "$PORT_FILE" ] && [ "$i" -lt 50 ]; do
            sleep 0.1
            i=$((i + 1))
          done
          test -s "$PORT_FILE"
          sleep 30
"#
        ),
        other => panic!("unknown mode: {other}"),
    };

    format!(
        r#"name: Browser E2E
on: push
concurrency:
  group: browser-e2e-${{{{ github.ref }}}}
  cancel-in-progress: true
jobs:
  app:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
{middle_step}      - name: Package dry-run
        run: ./package.sh --dry-run
"#
    )
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_browser_cli_success_failure_and_timeout_cleanup() {
    if !host_has_playwright_chromium() {
        eprintln!("Skipping Chromium E2E test: ~/.cache/ms-playwright has no Chromium binary.");
        return;
    }

    // (a) Success
    {
        let marker = unique_marker("success");
        let wf = browser_workflow_yaml(&marker, "success");
        let (repo, sha) = init_git_fixture(&[
            (".github/workflows/app.yml", &wf, 0o644),
            ("server.py", SERVER_PY, 0o644),
            ("package.sh", PACKAGE_SH, 0o755),
        ]);
        let state = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let iso_tmp = tempfile::tempdir().unwrap();
        let state_s = state.path().to_string_lossy().into_owned();
        let cache_s = cache.path().to_string_lossy().into_owned();
        let tmp_s = iso_tmp.path().to_string_lossy().into_owned();
        let repo_s = repo.path().to_string_lossy().into_owned();

        let out = run_cli(
            &[
                "--workflow-run",
                "--git",
                &repo_s,
                &sha,
                "--workflow",
                ".github/workflows/app.yml",
                "--browser-profile",
                "--approve",
                "--state-dir",
                &state_s,
                "--cache-dir",
                &cache_s,
                "--json",
            ],
            &[("TMPDIR", &tmp_s)],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(0),
            "success case failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let json: Value = serde_json::from_str(&stdout).expect("valid run JSON");
        assert_eq!(json["passed"], true);
        let steps = json["jobs"][0]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[1]["status"], "passed");
        let step1_out = steps[1]["output"].as_str().unwrap_or("");
        assert!(step1_out.contains("DOM_RENDER_OK"), "output:\n{step1_out}");
        assert!(step1_out.contains("ffmpeg version"), "output:\n{step1_out}");
        assert_eq!(steps[2]["status"], "passed");
        assert!(steps[2]["output"]
            .as_str()
            .unwrap_or("")
            .contains("DRY_RUN_PACKAGE_OK"));
        assert!(
            !has_process_with_marker(&marker),
            "orphan server process survived success run"
        );
        assert_eq!(
            count_priism_job_dirs(iso_tmp.path()),
            0,
            "temporary priism-job-* storage leaked after success run"
        );
    }

    // (b) Project failure
    {
        let marker = unique_marker("projfail");
        let wf = browser_workflow_yaml(&marker, "project_failure");
        let (repo, sha) = init_git_fixture(&[
            (".github/workflows/app.yml", &wf, 0o644),
            ("server.py", SERVER_PY, 0o644),
            ("package.sh", PACKAGE_SH, 0o755),
        ]);
        let state = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let iso_tmp = tempfile::tempdir().unwrap();
        let state_s = state.path().to_string_lossy().into_owned();
        let cache_s = cache.path().to_string_lossy().into_owned();
        let tmp_s = iso_tmp.path().to_string_lossy().into_owned();
        let repo_s = repo.path().to_string_lossy().into_owned();

        let out = run_cli(
            &[
                "--workflow-run",
                "--git",
                &repo_s,
                &sha,
                "--workflow",
                ".github/workflows/app.yml",
                "--browser-profile",
                "--approve",
                "--state-dir",
                &state_s,
                "--cache-dir",
                &cache_s,
                "--json",
            ],
            &[("TMPDIR", &tmp_s)],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "project failure exit code mismatch\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let json: Value = serde_json::from_str(&stdout).expect("valid run JSON");
        assert_eq!(json["passed"], false);
        assert_eq!(json["failure_kind"], "project");
        let steps = json["jobs"][0]["steps"].as_array().unwrap();
        assert_eq!(steps[1]["status"], "failed");
        assert_eq!(steps[1]["failure_kind"], "project");
        assert_eq!(steps[2]["status"], "skipped");
        assert!(
            !has_process_with_marker(&marker),
            "orphan server process survived project failure"
        );
        assert_eq!(
            count_priism_job_dirs(iso_tmp.path()),
            0,
            "temporary priism-job-* storage leaked after project failure"
        );
    }

    // (c) Timeout
    {
        let marker = unique_marker("timeout");
        let wf = browser_workflow_yaml(&marker, "timeout");
        let (repo, sha) = init_git_fixture(&[
            (".github/workflows/app.yml", &wf, 0o644),
            ("server.py", SERVER_PY, 0o644),
            ("package.sh", PACKAGE_SH, 0o755),
        ]);
        let state = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let iso_tmp = tempfile::tempdir().unwrap();
        let state_s = state.path().to_string_lossy().into_owned();
        let cache_s = cache.path().to_string_lossy().into_owned();
        let tmp_s = iso_tmp.path().to_string_lossy().into_owned();
        let repo_s = repo.path().to_string_lossy().into_owned();

        let out = run_cli(
            &[
                "--workflow-run",
                "--git",
                &repo_s,
                &sha,
                "--workflow",
                ".github/workflows/app.yml",
                "--browser-profile",
                "--timeout-secs",
                "2",
                "--approve",
                "--state-dir",
                &state_s,
                "--cache-dir",
                &cache_s,
                "--json",
            ],
            &[("TMPDIR", &tmp_s)],
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "timeout exit code mismatch\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let json: Value = serde_json::from_str(&stdout).expect("valid run JSON");
        assert_eq!(json["passed"], false);
        assert_eq!(json["failure_kind"], "runner");
        let steps = json["jobs"][0]["steps"].as_array().unwrap();
        assert_eq!(steps[1]["status"], "runner_error");
        assert_eq!(steps[1]["failure_kind"], "runner");
        assert_eq!(steps[2]["status"], "skipped");
        assert!(
            !has_process_with_marker(&marker),
            "orphan server process survived timeout"
        );
        assert_eq!(
            count_priism_job_dirs(iso_tmp.path()),
            0,
            "temporary priism-job-* storage leaked after timeout"
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn workflow_selective_job_runs_app_and_blocks_deploy() {
    let wf = r#"name: Multi-Job App
on: push
concurrency:
  group: app-${{ github.ref }}
  cancel-in-progress: true
jobs:
  app:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - name: Check app
        run: echo "APP_JOB_OK"
  deploy:
    needs: app
    runs-on: ubuntu-latest
    permissions:
      contents: write
    env:
      DEPLOY_TOKEN: ${{ secrets.DEPLOY_TOKEN }}
    steps:
      - uses: actions/checkout@v4
      - name: Publish
        run: echo "SHOULD_NEVER_RUN"
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/app.yml", wf, 0o644)]);
    let repo_s = repo.path().to_string_lossy().into_owned();
    let state = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let state_s = state.path().to_string_lossy().into_owned();
    let cache_s = cache.path().to_string_lossy().into_owned();

    // Omitting --job fails pre-launch because deploy is not launchable.
    let out = run_cli(
        &[
            "--workflow-run",
            "--git",
            &repo_s,
            &sha,
            "--workflow",
            ".github/workflows/app.yml",
            "--approve",
            "--state-dir",
            &state_s,
            "--cache-dir",
            &cache_s,
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    let plan_json: Value = serde_json::from_slice(&out.stdout).expect("valid plan JSON");
    assert_eq!(plan_json["launchable"], false);
    assert!(!state.path().join("board.json").exists());

    // Selecting --job deploy fails pre-launch.
    let out = run_cli(
        &[
            "--workflow-run",
            "--git",
            &repo_s,
            &sha,
            "--workflow",
            ".github/workflows/app.yml",
            "--job",
            "deploy",
            "--approve",
            "--state-dir",
            &state_s,
            "--cache-dir",
            &cache_s,
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("deploy"));
    assert!(!state.path().join("board.json").exists());

    // Selecting an unknown job fails pre-launch.
    let out = run_cli(
        &[
            "--workflow-run",
            "--git",
            &repo_s,
            &sha,
            "--workflow",
            ".github/workflows/app.yml",
            "--job",
            "does-not-exist",
            "--approve",
            "--state-dir",
            &state_s,
            "--cache-dir",
            &cache_s,
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("does-not-exist"));
    assert!(!state.path().join("board.json").exists());

    // Selecting --job app WITHOUT --approve stays blocked by Trust::Safe.
    let unapproved_state = tempfile::tempdir().unwrap();
    let unapproved_state_s = unapproved_state.path().to_string_lossy().into_owned();
    let out = run_cli(
        &[
            "--workflow-run",
            "--git",
            &repo_s,
            &sha,
            "--workflow",
            ".github/workflows/app.yml",
            "--job",
            "app",
            "--state-dir",
            &unapproved_state_s,
            "--cache-dir",
            &cache_s,
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("APP_JOB_OK"));

    // Passing --playwright-dir implies browser profile enabled (bad dir fails closed).
    let bad_pw_state = tempfile::tempdir().unwrap();
    let bad_pw_state_s = bad_pw_state.path().to_string_lossy().into_owned();
    let out = run_cli(
        &[
            "--workflow-run",
            "--git",
            &repo_s,
            &sha,
            "--workflow",
            ".github/workflows/app.yml",
            "--job",
            "app",
            "--playwright-dir",
            "/nonexistent-priism-playwright-dir",
            "--approve",
            "--state-dir",
            &bad_pw_state_s,
            "--cache-dir",
            &cache_s,
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    let bad_pw_json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(bad_pw_json["passed"], false);
    assert_eq!(bad_pw_json["failure_kind"], "runner");

    // Selecting --job app with --approve runs app and skips deploy.
    let out = run_cli(
        &[
            "--workflow-run",
            "--git",
            &repo_s,
            &sha,
            "--workflow",
            ".github/workflows/app.yml",
            "--job",
            "app",
            "--approve",
            "--state-dir",
            &state_s,
            "--cache-dir",
            &cache_s,
            "--json",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "selective --job app failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let json: Value = serde_json::from_str(&stdout).expect("valid run JSON");
    assert_eq!(json["passed"], true);
    let jobs = json["jobs"].as_array().unwrap();
    let app_job = jobs.iter().find(|j| j["job_id"] == "app").unwrap();
    let deploy_job = jobs.iter().find(|j| j["job_id"] == "deploy").unwrap();
    assert_eq!(app_job["status"], "passed");
    assert!(app_job["steps"][1]["output"]
        .as_str()
        .unwrap_or("")
        .contains("APP_JOB_OK"));
    assert_eq!(deploy_job["status"], "skipped");
    for step in deploy_job["steps"].as_array().unwrap() {
        assert_eq!(step["status"], "skipped");
        assert!(
            !step["output"]
                .as_str()
                .unwrap_or("")
                .contains("SHOULD_NEVER_RUN"),
            "deploy step unexpectedly produced output: {step}"
        );
    }
}

#[test]
fn workflow_plan_priism_pinned_readonly_compatibility() {
    let repo = Path::new(PRIISM_REPO_PATH);
    if !repo.is_dir() || !repo.join(".git").exists() {
        eprintln!("Skipping Priism read-only check: {PRIISM_REPO_PATH} not present.");
        return;
    }

    let head_before = git_readonly_stdout(repo, &["rev-parse", "HEAD"]);
    let head = head_before.trim().to_owned();
    let status_before = git_readonly_stdout(repo, &["status", "--porcelain"]);

    let out = run_cli(
        &[
            "--workflow-plan",
            "--git",
            PRIISM_REPO_PATH,
            &head,
            "--workflow",
            ".github/workflows/app.yml",
            "--json",
        ],
        &[],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let json: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}"));

    let jobs = json["jobs"].as_array().expect("jobs array");
    let app = jobs
        .iter()
        .find(|j| j["id"] == "app")
        .expect("app job present");
    let deploy = jobs
        .iter()
        .find(|j| j["id"] == "deploy")
        .expect("deploy job present");
    assert_eq!(
        app["launchable"], true,
        "expected app.launchable == true, got:\n{app}"
    );
    assert_eq!(
        deploy["launchable"], false,
        "expected deploy.launchable == false (no publishing), got:\n{deploy}"
    );

    let head_after = git_readonly_stdout(repo, &["rev-parse", "HEAD"]);
    let status_after = git_readonly_stdout(repo, &["status", "--porcelain"]);
    assert_eq!(head_before, head_after, "Priism HEAD changed!");
    assert_eq!(status_before, status_after, "Priism git status changed!");
}
