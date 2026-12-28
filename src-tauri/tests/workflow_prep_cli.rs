use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");
const MS_VERSION: &str = "2.1.3";
const MS_RESOLVED: &str = "https://registry.npmjs.org/ms/-/ms-2.1.3.tgz";
const MS_INTEGRITY: &str =
    "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA==";
const FAKE_SHA512: &str =
    "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==";

fn run_prep(args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.arg("--workflow-prep").args(args);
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

fn commit_file_update(repo: &Path, rel_path: &str, content: &str) -> String {
    let full = repo.join(rel_path);
    fs::write(&full, content).expect("update fixture file");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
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
    run(&["add", rel_path]);
    run(&["commit", "-m", "update fixture"]);
    run(&["rev-parse", "HEAD"]).trim().to_owned()
}

fn npm_package_json(pkg_name: &str, pkg_ver: &str, extra_scripts: &str) -> String {
    format!(
        r#"{{
  "name": "priism-prep-fixture",
  "version": "1.0.0",
  "private": true,{extra_scripts}
  "dependencies": {{
    "{pkg_name}": "{pkg_ver}"
  }}
}}
"#
    )
}

fn npm_lockfile_v3(pkg_name: &str, pkg_ver: &str, resolved: &str, integrity: &str) -> String {
    format!(
        r#"{{
  "name": "priism-prep-fixture",
  "version": "1.0.0",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {{
    "": {{
      "name": "priism-prep-fixture",
      "version": "1.0.0",
      "dependencies": {{
        "{pkg_name}": "{pkg_ver}"
      }}
    }},
    "node_modules/{pkg_name}": {{
      "version": "{pkg_ver}",
      "resolved": "{resolved}",
      "integrity": "{integrity}"
    }}
  }}
}}
"#
    )
}

fn parse_json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout was not valid JSON ({e}):\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn find_job<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["jobs"]
        .as_array()
        .expect("jobs array")
        .iter()
        .find(|j| j["job_id"] == id)
        .unwrap_or_else(|| panic!("job '{id}' not found in {report}"))
}

#[test]
fn cold_cache_without_allow_network_exits_2_and_does_not_touch_host_state() {
    let wf = r#"name: Cold Cache Test
on: push
jobs:
  py:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install six==1.17.0
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", wf, 0o644)]);
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache = tmp.path().join("isolated-cache");
    let fake_home = tmp.path().join("fake-home");
    fs::create_dir_all(&fake_home).expect("fake home");

    // Pass real host tool dirs via env override so fake_home stays completely isolated.
    let real_home = std::env::var("HOME").unwrap_or_default();
    let uv_root = Path::new(&real_home).join(".local/share/uv/python");
    let py_dirs = fs::read_dir(&uv_root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            e.ok()
                .map(|entry| entry.path().to_string_lossy().into_owned())
        })
        .collect::<Vec<_>>()
        .join(":");

    let out = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--json",
        ],
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("PRIISM_PYTHON_DIRS", &py_dirs),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_json(&out);
    let job = find_job(&report, "py");
    assert_eq!(job["status"], "failed");
    let err_text = job["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        err_text.contains("--allow-network"),
        "expected opt-in diagnostic, got: {err_text}"
    );
    assert!(
        !fake_home.join(".local/state/priism-actions").exists(),
        "isolated --cache-dir must never create ~/.local/state/priism-actions"
    );
    assert!(
        !cache.join("pip.ready.json").exists(),
        "cache must stay clean on opt-in rejection"
    );
}

#[test]
fn unlaunchable_workflow_exits_2_and_invalid_limits_exit_1() {
    let bad_wf = r#"name: Unlaunchable
on: push
jobs:
  broken:
    runs-on: ubuntu-latest
    steps:
      - uses: third-party/unsupported-action@v1
"#;
    let (repo, sha) = init_git_fixture(&[(".github/workflows/ci.yml", bad_wf, 0o644)]);
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache = tmp.path().join("never-created-cache");

    let out = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "unlaunchable workflow should exit 2"
    );
    let plan = parse_json(&out);
    assert_eq!(plan["launchable"], false);
    assert!(
        !cache.exists(),
        "cache dir must not be created for unlaunchable workflow"
    );

    for bad_flag in [
        &["--cpu", "0"][..],
        &["--memory-mib", "0"][..],
        &["--timeout-secs", "0"][..],
    ] {
        let mut args = vec!["--git", repo.path().to_str().unwrap(), &sha];
        args.extend_from_slice(bad_flag);
        let out = run_prep(&args, &[]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {bad_flag:?}, got {:?}",
            out.status.code()
        );
        assert!(
            !out.stderr.is_empty(),
            "expected error message on stderr for {bad_flag:?}"
        );
    }

    let missing_source = run_prep(&["--allow-network"], &[]);
    assert_eq!(missing_source.status.code(), Some(1));
    assert!(!missing_source.stderr.is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn trap_fixture_never_executes_lifecycle_hooks_or_project_scripts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let marker_sh = tmp.path().join("trap-sh");
    let marker_postinstall = tmp.path().join("trap-postinstall");
    let marker_prepare = tmp.path().join("trap-prepare");
    let marker_run = tmp.path().join("trap-run");

    let scripts = format!(
        r#"
  "scripts": {{
    "postinstall": "touch '{}' && exit 99",
    "prepare": "touch '{}' && exit 99"
  }},"#,
        marker_postinstall.display(),
        marker_prepare.display()
    );
    let pkg = npm_package_json("ms", MS_VERSION, &scripts);
    let lock = npm_lockfile_v3("ms", MS_VERSION, MS_RESOLVED, MS_INTEGRITY);
    let trap_sh = format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker_sh.display());
    let wf = format!(
        r#"name: Trap Fixture
on: push
jobs:
  web:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: "24"
          cache: npm
          cache-dependency-path: site/package-lock.json
      - run: |
          npm --prefix site ci
          touch '{}' && exit 99
"#,
        marker_run.display()
    );

    let (repo, sha) = init_git_fixture(&[
        (".github/workflows/ci.yml", &wf, 0o644),
        ("priism-actions.sh", &trap_sh, 0o755),
        ("site/package.json", &pkg, 0o644),
        ("site/package-lock.json", &lock, 0o644),
    ]);
    let cache = tmp.path().join("cache");

    let out = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--allow-network",
            "--json",
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_json(&out);
    assert_eq!(find_job(&report, "web")["status"], "ready");

    for marker in [
        &marker_sh,
        &marker_postinstall,
        &marker_prepare,
        &marker_run,
    ] {
        assert!(
            !marker.exists(),
            "trap marker '{}' must NOT be created during prep",
            marker.display()
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn per_job_failure_isolation_and_no_poisoned_cache() {
    let wf = r#"name: Failure Isolation
on: push
jobs:
  bad_pip:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install priism-nonexistent-pkg-999999==0.0.1
  good_npm:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: "24"
          cache: npm
          cache-dependency-path: site/package-lock.json
      - run: npm --prefix site ci
  bad_tool:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.99"
      - run: pip install six==1.17.0
"#;
    let pkg = npm_package_json("ms", MS_VERSION, "");
    let lock = npm_lockfile_v3("ms", MS_VERSION, MS_RESOLVED, MS_INTEGRITY);
    let (repo, sha) = init_git_fixture(&[
        (".github/workflows/ci.yml", wf, 0o644),
        ("site/package.json", &pkg, 0o644),
        ("site/package-lock.json", &lock, 0o644),
    ]);
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache = tmp.path().join("cache");

    let out = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--allow-network",
            "--json",
        ],
        &[],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 when some jobs fail, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_json(&out);
    assert_eq!(find_job(&report, "bad_pip")["status"], "failed");
    assert_eq!(find_job(&report, "bad_tool")["status"], "failed");
    assert_eq!(find_job(&report, "good_npm")["status"], "ready");

    // Retrying bad_pip offline must NOT get a false cache hit.
    let retry = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--job",
            "bad_pip",
            "--cache-dir",
            cache.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(retry.status.code(), Some(2));
    let retry_report = parse_json(&retry);
    let bad_pip = find_job(&retry_report, "bad_pip");
    assert_eq!(bad_pip["status"], "failed");
    let err_text = bad_pip["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        err_text.contains("--allow-network"),
        "failed prep must not leave a poisoned marker; got: {err_text}"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn failing_npm_does_not_block_healthy_pip_sibling() {
    let wf = r#"name: Reverse Failure Isolation
on: push
jobs:
  bad_npm:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: "24"
          cache: npm
          cache-dependency-path: bad/package-lock.json
      - run: npm --prefix bad ci
  good_pip:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install six==1.17.0
"#;
    let bad_pkg = npm_package_json("priism-nonexistent-pkg-999999", "1.0.0", "");
    let bad_lock = npm_lockfile_v3(
        "priism-nonexistent-pkg-999999",
        "1.0.0",
        "https://registry.npmjs.org/priism-nonexistent-pkg-999999/-/priism-nonexistent-pkg-999999-1.0.0.tgz",
        FAKE_SHA512,
    );
    let (repo, sha) = init_git_fixture(&[
        (".github/workflows/ci.yml", wf, 0o644),
        ("bad/package.json", &bad_pkg, 0o644),
        ("bad/package-lock.json", &bad_lock, 0o644),
    ]);
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache = tmp.path().join("cache");

    let out = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--allow-network",
            "--json",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(2));
    let report = parse_json(&out);
    assert_eq!(find_job(&report, "bad_npm")["status"], "failed");
    assert_eq!(find_job(&report, "good_pip")["status"], "ready");
}

#[test]
#[cfg(target_os = "linux")]
fn clean_install_then_offline_cached_repeat_and_invalidation() {
    let wf_v1 = r#"name: Clean and Cached
on: push
jobs:
  pyjob:
    runs-on: ubuntu-latest
    timeout-minutes: 1
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: pip install six==1.17.0
  webjob:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: "24"
          cache: npm
          cache-dependency-path: site/package-lock.json
      - run: npm --prefix site ci
"#;
    let pkg = npm_package_json("ms", MS_VERSION, "");
    let lock = npm_lockfile_v3("ms", MS_VERSION, MS_RESOLVED, MS_INTEGRITY);
    let (repo, sha_v1) = init_git_fixture(&[
        (".github/workflows/ci.yml", wf_v1, 0o644),
        ("site/package.json", &pkg, 0o644),
        ("site/package-lock.json", &lock, 0o644),
    ]);
    let tmp = tempfile::tempdir().expect("tempdir");
    let cache = tmp.path().join("cache");

    // 1. Clean networked install into isolated cache with explicit limits.
    let cold = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha_v1,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--cpu",
            "2",
            "--memory-mib",
            "2048",
            "--timeout-secs",
            "120",
            "--allow-network",
            "--json",
        ],
        &[],
    );
    assert_eq!(
        cold.status.code(),
        Some(0),
        "cold prep failed, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&cold.stdout),
        String::from_utf8_lossy(&cold.stderr)
    );
    let cold_report = parse_json(&cold);
    let py_cold = find_job(&cold_report, "pyjob");
    let web_cold = find_job(&cold_report, "webjob");
    assert_eq!(py_cold["status"], "ready");
    assert_eq!(web_cold["status"], "ready");
    assert_eq!(py_cold["effective_limits"]["timeout_secs"], 60);
    assert_eq!(web_cold["effective_limits"]["timeout_secs"], 120);
    assert_eq!(py_cold["tools"][0]["cache_state"], "populated");
    assert_eq!(web_cold["tools"][0]["cache_state"], "populated");
    assert_eq!(py_cold["tools"][0]["offline_verified"], true);
    assert_eq!(web_cold["tools"][0]["offline_verified"], true);

    let py_cache = Path::new(py_cold["cache_root"].as_str().unwrap());
    let web_cache = Path::new(web_cold["cache_root"].as_str().unwrap());
    assert_ne!(
        py_cache, web_cache,
        "sibling jobs must have separate caches"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(py_cache).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(web_cache).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    // 2. Warm repeat WITHOUT --allow-network must succeed 100% offline.
    let warm = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha_v1,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(
        warm.status.code(),
        Some(0),
        "warm offline prep failed, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&warm.stdout),
        String::from_utf8_lossy(&warm.stderr)
    );
    let warm_report = parse_json(&warm);
    assert_eq!(
        find_job(&warm_report, "pyjob")["tools"][0]["cache_state"],
        "hit"
    );
    assert_eq!(
        find_job(&warm_report, "webjob")["tools"][0]["cache_state"],
        "hit"
    );

    // 3. Changing Python requirement invalidates ONLY pyjob cache key.
    let wf_v2 = wf_v1.replace("six==1.17.0", "six==1.16.0");
    let sha_v2 = commit_file_update(repo.path(), ".github/workflows/ci.yml", &wf_v2);
    let invalidated = run_prep(
        &[
            "--git",
            repo.path().to_str().unwrap(),
            &sha_v2,
            "--cache-dir",
            cache.to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(invalidated.status.code(), Some(2));
    let inv_report = parse_json(&invalidated);
    assert_eq!(find_job(&inv_report, "pyjob")["status"], "failed");
    assert_eq!(find_job(&inv_report, "webjob")["status"], "ready");
    assert_eq!(
        find_job(&inv_report, "webjob")["tools"][0]["cache_state"],
        "hit"
    );
}
