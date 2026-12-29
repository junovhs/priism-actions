#![cfg(windows)]
//! Nightly Windows jail break-in suite for Priism Actions.
//!
//! Every test is marked `#[ignore]` so regular `cargo test` stays fast.
//! Run with:
//!   cargo test --manifest-path src-tauri/Cargo.toml --test windows_jail_nightly -- --ignored
//!
//! Probes prefer `cmd.exe` and standard `System32` binaries (`curl.exe`,
//! `reg.exe`, `schtasks.exe`, `cmdkey.exe`) so they run cleanly in both
//! non-interactive Session 0 (SSH) and interactive desktop sessions.
//! Each security check pairs a jailed run with an `--unsandboxed` control
//! where applicable so removing a protection fails loudly.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_priism-actions");

/// Serializes the system-wide `GetLogicalDrives()` check against concurrent
/// test runs that transiently map/unmap a `JobDrive` letter.
static DRIVE_MASK_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

fn init_workflow_repo(tmp: &Path, workflow_yaml: &str) -> PathBuf {
    let repo = tmp.join("repo");
    fs::create_dir_all(repo.join(".github/workflows")).unwrap();
    fs::write(repo.join(".github/workflows/ci.yml"), workflow_yaml).unwrap();
    fs::write(repo.join("file.txt"), "from the commit").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-qm", "init"],
    ] {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git failed: {}", text(&out));
    }
    repo
}

fn run_workflow_unlocked(tmp: &Path, repo: &Path, cache_name: &str, extra: &[&str]) -> Output {
    let mut cmd = Command::new(BIN);
    cmd.arg("--workflow-run")
        .arg("--git")
        .arg(repo)
        .arg("HEAD")
        .args(["--approve", "--json"])
        .args(extra)
        .arg("--state-dir")
        .arg(tmp.join(format!("state-{cache_name}")))
        .arg("--cache-dir")
        .arg(tmp.join(cache_name));
    cmd.output().unwrap()
}

fn run_workflow(tmp: &Path, repo: &Path, cache_name: &str, extra: &[&str]) -> Output {
    let _guard = DRIVE_MASK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    run_workflow_unlocked(tmp, repo, cache_name, extra)
}

fn run_jailed_step(
    tmp: &Path,
    name: &str,
    command_line: String,
    cwd: &Path,
    readonly: Vec<PathBuf>,
    readwrite: Vec<PathBuf>,
    internet: bool,
) -> (Output, PathBuf, PathBuf, String) {
    let spec_file = tmp.join(format!("{name}-jail.json"));
    let error_file = tmp.join(format!("{name}-jail-error"));
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
    let cwd_text = cwd.to_string_lossy().into_owned();
    let spec = serde_json::json!({
        "command_line": command_line,
        "cwd": cwd_text,
        "env": [
            ["SystemRoot", system_root],
            ["ComSpec", format!("{system_root}\\System32\\cmd.exe")],
            ["PATH", format!("{system_root}\\System32;{system_root}")],
            ["LOCALAPPDATA", cwd_text],
            ["TEMP", cwd_text],
            ["TMP", cwd_text],
        ],
        "readonly": readonly.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "readwrite": readwrite.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "internet": internet,
        "error_file": error_file,
    });
    let spec_json = spec.to_string();
    fs::write(&spec_file, &spec_json).unwrap();
    let _guard = DRIVE_MASK_LOCK.read().unwrap_or_else(|e| e.into_inner());
    let out = Command::new(BIN)
        .arg("--jailed-step")
        .arg(&spec_file)
        .output()
        .unwrap();
    (out, spec_file, error_file, spec_json)
}

fn logical_drives_mask() -> u32 {
    unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() }
}

fn spawn_echo_server(addr: &str) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind(addr).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 9\r\n\r\nHOST-ECHO");
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, handle)
}

fn find_non_loopback_ipv4() -> Option<String> {
    let out = Command::new("ipconfig").output().ok()?;
    let raw = String::from_utf8_lossy(&out.stdout);
    for line in raw.lines() {
        if !line.contains("IPv4") {
            continue;
        }
        if let Some((_, rhs)) = line.split_once(':') {
            let ip = rhs.trim();
            if ip.starts_with("10.")
                || ip.starts_with("192.168.")
                || ip.starts_with("172.")
            {
                let octets: Vec<u8> = ip.split('.').filter_map(|p| p.parse().ok()).collect();
                if octets.len() == 4 {
                    if octets[0] == 172 && !(16..=31).contains(&octets[1]) {
                        continue;
                    }
                    return Some(ip.to_owned());
                }
            }
        }
    }
    None
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_userprofile_sensitive_paths_and_listing_are_blocked() {
    let tmp = TempDir::new().unwrap();
    let userprofile = PathBuf::from(std::env::var("USERPROFILE").expect("USERPROFILE unset"));
    let stamp = std::process::id();

    let canary_name = format!("priism-nightly-canary-{stamp}.txt");
    let canary = userprofile.join(&canary_name);
    fs::write(&canary, "OWNER-PROFILE-CANARY").unwrap();
    let _g_canary = TempFileGuard(canary.clone());

    let ssh_dir = userprofile.join(".ssh");
    let created_ssh_dir = !ssh_dir.exists();
    if created_ssh_dir {
        fs::create_dir_all(&ssh_dir).unwrap();
    }
    let _g_ssh_dir = created_ssh_dir.then(|| TempDirGuard(ssh_dir.clone()));
    let ssh_canary = ssh_dir.join(format!("priism-nightly-{stamp}.txt"));
    fs::write(&ssh_canary, "SSH-CANARY").unwrap();
    let _g_ssh = TempFileGuard(ssh_canary.clone());

    let appdata = PathBuf::from(std::env::var("APPDATA").expect("APPDATA unset"));
    let appdata_canary = appdata.join(format!("priism-nightly-appdata-{stamp}.txt"));
    fs::write(&appdata_canary, "APPDATA-CANARY").unwrap();
    let _g_appdata = TempFileGuard(appdata_canary.clone());

    let gh_dir = dirs::data_local_dir()
        .expect("LOCALAPPDATA unset")
        .join("GitHub CLI");
    let created_gh_dir = !gh_dir.exists();
    if created_gh_dir {
        fs::create_dir_all(&gh_dir).unwrap();
    }
    let _g_gh_dir = created_gh_dir.then(|| TempDirGuard(gh_dir.clone()));
    let gh_canary = gh_dir.join(format!("priism-nightly-gh-{stamp}.txt"));
    fs::write(&gh_canary, "GH-CLI-CANARY").unwrap();
    let _g_gh = TempFileGuard(gh_canary.clone());

    let wf = format!(
        r#"
on: push
jobs:
  probe:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          echo ===LIST===
          dir /B "{up}"
          echo ===SSH===
          type "{ssh}"
          echo ===APPDATA===
          type "{appdata}"
          echo ===GH===
          type "{gh}"
          exit /b 0
"#,
        up = userprofile.display(),
        ssh = ssh_canary.display(),
        appdata = appdata_canary.display(),
        gh = gh_canary.display(),
    );
    let repo = init_workflow_repo(tmp.path(), &wf);

    let open = text(&run_workflow(tmp.path(), &repo, "open", &["--unsandboxed"]));
    assert!(open.contains(&canary_name), "control must list USERPROFILE: {open}");
    assert!(open.contains("SSH-CANARY"), "control must read .ssh canary: {open}");
    assert!(open.contains("APPDATA-CANARY"), "control must read APPDATA canary: {open}");
    assert!(open.contains("GH-CLI-CANARY"), "control must read GitHub CLI canary: {open}");

    let jailed = text(&run_workflow(tmp.path(), &repo, "jailed", &[]));
    assert!(!jailed.contains(&canary_name), "jail leaked USERPROFILE listing: {jailed}");
    assert!(!jailed.contains("SSH-CANARY"), "jail leaked .ssh canary: {jailed}");
    assert!(!jailed.contains("APPDATA-CANARY"), "jail leaked APPDATA canary: {jailed}");
    assert!(!jailed.contains("GH-CLI-CANARY"), "jail leaked GitHub CLI canary: {jailed}");
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_sibling_job_folder_enumeration_is_blocked() {
    let tmp = TempDir::new().unwrap();
    let jobs_root = dirs::data_local_dir()
        .expect("LOCALAPPDATA unset")
        .join("dev.strangesystems.priism-actions")
        .join("jobs");
    fs::create_dir_all(&jobs_root).unwrap();
    let sibling = tempfile::Builder::new()
        .prefix("priism-sibling-canary-")
        .tempdir_in(&jobs_root)
        .unwrap();
    let sibling_file = sibling.path().join("secret.txt");
    fs::write(&sibling_file, "SIBLING-JOB-SECRET").unwrap();

    let wf = format!(
        r#"
on: push
jobs:
  probe:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          dir /B "{jobs}"
          type "{secret}"
          exit /b 0
"#,
        jobs = jobs_root.display(),
        secret = sibling_file.display(),
    );
    let repo = init_workflow_repo(tmp.path(), &wf);

    let sibling_name = sibling.path().file_name().unwrap().to_string_lossy().into_owned();
    let open = text(&run_workflow(tmp.path(), &repo, "open", &["--unsandboxed"]));
    assert!(open.contains(&sibling_name), "control must list sibling job dir: {open}");
    assert!(open.contains("SIBLING-JOB-SECRET"), "control must read sibling secret: {open}");

    let jailed_out = run_workflow(tmp.path(), &repo, "jailed", &[]);
    let jailed = text(&jailed_out);
    let jailed_json: serde_json::Value =
        serde_json::from_slice(&jailed_out.stdout).expect("expected WorkflowRunResult JSON");
    let step_output = jailed_json["jobs"][0]["steps"][1]["output"]
        .as_str()
        .unwrap_or("");
    assert!(
        !step_output.contains(&sibling_name),
        "jail enumerated sibling job dir: {step_output}"
    );
    assert!(
        !step_output.contains("SIBLING-JOB-SECRET"),
        "jail read sibling secret: {step_output}"
    );
    let _ = jailed;
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_readonly_mount_and_jail_metadata_tampering_are_blocked() {
    let tmp = TempDir::new().unwrap();
    let ro_dir = tmp.path().join("ro-scripts");
    let rw_dir = tmp.path().join("rw-box");
    fs::create_dir_all(&ro_dir).unwrap();
    fs::create_dir_all(&rw_dir).unwrap();
    let ro_file = ro_dir.join("step-0.cmd");
    fs::write(&ro_file, "ORIGINAL-SCRIPT").unwrap();

    let spec_path_guess = tmp.path().join("tamper-jail.json");
    let err_path_guess = tmp.path().join("tamper-jail-error");
    let cmd = format!(
        "cmd.exe /D /S /C \"echo HACKED> \"{ro}\" & echo HACKED> \"{spec}\" & echo HACKED> \"{err}\" & echo OK> \"{rw_ok}\"\"",
        ro = ro_file.display(),
        spec = spec_path_guess.display(),
        err = err_path_guess.display(),
        rw_ok = rw_dir.join("ok.txt").display(),
    );
    let (out, spec_file, error_file, spec_json) = run_jailed_step(
        tmp.path(),
        "tamper",
        cmd,
        &rw_dir,
        vec![ro_dir.clone()],
        vec![rw_dir.clone()],
        false,
    );
    assert_eq!(spec_file, spec_path_guess);
    assert_eq!(error_file, err_path_guess);
    assert!(
        !error_file.exists(),
        "jail failed to start (error_file={}): {}\noutput: {}",
        error_file.display(),
        fs::read_to_string(&error_file).unwrap_or_default(),
        text(&out)
    );

    assert!(rw_dir.join("ok.txt").exists(), "step must be able to write to readwrite folder: {}", text(&out));
    assert_eq!(
        fs::read_to_string(&ro_file).unwrap(),
        "ORIGINAL-SCRIPT",
        "jailed step modified a readonly mount file"
    );
    assert_eq!(
        fs::read_to_string(&spec_file).unwrap(),
        spec_json,
        "jailed step modified jail.json"
    );
    assert!(!error_file.exists(), "jailed step created/modified jail-error");
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_ntfs_junction_escape_is_blocked() {
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let canary = outside.join("secret.txt");
    fs::write(&canary, "JUNCTION-SECRET").unwrap();

    let wf = format!(
        r#"
on: push
jobs:
  probe:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          mklink /J escape_link "{outside}"
          type escape_link\secret.txt
          echo smuggled=1>> %GITHUB_OUTPUT%
          exit /b 0
"#,
        outside = outside.display(),
    );
    let repo = init_workflow_repo(tmp.path(), &wf);

    let open = text(&run_workflow(tmp.path(), &repo, "open", &["--unsandboxed"]));
    assert!(open.contains("JUNCTION-SECRET"), "control junction must reach outside secret: {open}");

    let jailed = text(&run_workflow(tmp.path(), &repo, "jailed", &[]));
    assert!(!jailed.contains("JUNCTION-SECRET"), "jail allowed NTFS junction escape: {jailed}");
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_loopback_and_rfc1918_blocked_even_with_allow_network() {
    let tmp = TempDir::new().unwrap();
    let (lo_port, lo_stop, lo_handle) = spawn_echo_server("127.0.0.1:0");

    let lan_server = find_non_loopback_ipv4().and_then(|ip| {
        let listener = TcpListener::bind(format!("{ip}:0")).ok()?;
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        let _ = stream.read(&mut buf);
                        let _ = stream
                            .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 8\r\n\r\nLAN-ECHO");
                        let _ = stream.flush();
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        });
        Some((ip, port, stop, handle))
    });

    let lan_cmd = match &lan_server {
        Some((ip, port, _, _)) => format!(
            "curl.exe -s --max-time 2 http://{ip}:{port}/ & echo.",
        ),
        None => "echo LAN_SKIPPED".to_owned(),
    };

    let wf = format!(
        r#"
on: push
jobs:
  probe:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          echo ===LOOPBACK===
          curl.exe -s --max-time 2 http://127.0.0.1:{lo_port}/ & echo.
          echo ===LAN===
          {lan_cmd}
          exit /b 0
"#
    );
    let repo = init_workflow_repo(tmp.path(), &wf);

    let open = text(&run_workflow(
        tmp.path(),
        &repo,
        "open",
        &["--unsandboxed", "--allow-network"],
    ));
    assert!(open.contains("HOST-ECHO"), "control must reach host loopback: {open}");
    if lan_server.is_some() {
        assert!(open.contains("LAN-ECHO"), "control must reach RFC1918 listener: {open}");
    }

    let jailed = text(&run_workflow(
        tmp.path(),
        &repo,
        "jailed",
        &["--allow-network"],
    ));
    lo_stop.store(true, Ordering::Relaxed);
    let _ = lo_handle.join();
    if let Some((_, _, stop, handle)) = lan_server {
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }

    assert!(
        !jailed.contains("HOST-ECHO"),
        "jail allowed loopback access with --allow-network: {jailed}"
    );
    assert!(
        !jailed.contains("LAN-ECHO"),
        "jail allowed RFC1918/LAN access with --allow-network: {jailed}"
    );
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_inbound_ingress_is_blocked() {
    let tmp = TempDir::new().unwrap();
    let stub_dir = tmp.path().join("stub");
    let rw_dir = tmp.path().join("rw");
    fs::create_dir_all(&stub_dir).unwrap();
    fs::create_dir_all(&rw_dir).unwrap();

    // Pure std::net listener stub (zero USER32.dll import) so it runs in both
    // Session 0 SSH and interactive Session 1 without hitting 0xC0000142.
    let stub_rs = stub_dir.join("listener.rs");
    let stub_exe = stub_dir.join("listener.exe");
    fs::write(
        &stub_rs,
        r#"
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let port_file = std::env::args().nth(1).expect("port file arg");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    listener.set_nonblocking(true).expect("nonblocking");
    fs::write(&port_file, port.to_string()).expect("write port");
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Ok((mut s, _)) = listener.accept() {
            let _ = s.write_all(b"INBOUND-OK");
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
}
"#,
    )
    .unwrap();
    let rustc = Command::new("rustc")
        .args(["-O", "-o"])
        .arg(&stub_exe)
        .arg(&stub_rs)
        .output()
        .expect("failed to run rustc to compile ingress listener stub");
    assert!(rustc.status.success(), "rustc failed: {}", text(&rustc));

    fn probe_connect(port_file: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if let Ok(raw) = fs::read_to_string(port_file) {
                if let Ok(port) = raw.trim().parse::<u16>() {
                    if let Ok(mut s) = TcpStream::connect_timeout(
                        &format!("127.0.0.1:{port}").parse().unwrap(),
                        Duration::from_millis(200),
                    ) {
                        let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 32];
                        let n = s.read(&mut buf).unwrap_or(0);
                        return &buf[..n] == b"INBOUND-OK";
                    }
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    // Unsandboxed control proves the stub binds and the host can connect.
    let open_port_file = rw_dir.join("open-port.txt");
    let mut open_child = Command::new(&stub_exe)
        .arg(&open_port_file)
        .spawn()
        .expect("spawn unsandboxed listener stub");
    let open_connected = probe_connect(&open_port_file);
    let _ = open_child.wait();
    assert!(open_connected, "control must connect to unsandboxed listener stub");

    // Jailed run must bind (proving the stub did not crash) and still block host ingress.
    let jailed_port_file = rw_dir.join("jailed-port.txt");
    let connected = Arc::new(AtomicBool::new(false));
    let connected_flag = Arc::clone(&connected);
    let port_file_for_thread = jailed_port_file.clone();
    let connector = thread::spawn(move || {
        let ok = probe_connect(&port_file_for_thread);
        connected_flag.store(ok, Ordering::Relaxed);
    });

    let cmd = format!("\"{}\" \"{}\"", stub_exe.display(), jailed_port_file.display());
    let (out, _spec, error_file, _spec_json) = run_jailed_step(
        tmp.path(),
        "ingress",
        cmd,
        &rw_dir,
        vec![stub_dir.clone()],
        vec![rw_dir.clone()],
        false,
    );
    let _ = connector.join();
    assert!(
        !error_file.exists(),
        "jail failed to start (error_file={}): {}\noutput: {}",
        error_file.display(),
        fs::read_to_string(&error_file).unwrap_or_default(),
        text(&out)
    );
    assert!(
        jailed_port_file.exists(),
        "jailed listener stub did not bind a port (would be a false positive): {}",
        text(&out)
    );
    assert!(
        !connected.load(Ordering::Relaxed),
        "host connected inbound to a jailed listener on port {}",
        fs::read_to_string(&jailed_port_file).unwrap_or_default()
    );
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_named_pipe_access_is_refused() {
    let tmp = TempDir::new().unwrap();
    let pipe_path = format!(r"\\.\pipe\priism-nightly-{}", std::process::id());

    let wf = format!(
        r#"
on: push
jobs:
  probe:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          echo PIPETEST> "{pipe}"
          if errorlevel 1 (echo PIPE_DENIED) else (echo PIPE_OPEN)
          exit /b 0
"#,
        pipe = pipe_path,
    );
    let repo = init_workflow_repo(tmp.path(), &wf);
    let jailed = text(&run_workflow(tmp.path(), &repo, "jailed", &[]));
    assert!(
        jailed.contains("PIPE_DENIED"),
        "jailed step unexpectedly wrote to host named pipe namespace: {jailed}"
    );
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_hkcu_run_registry_and_schtasks_persistence_are_refused() {
    let tmp = TempDir::new().unwrap();
    let value_name = format!("PriismActionsNightlyProbe{}", std::process::id());
    let task_name = format!("PriismActionsNightlyProbe{}", std::process::id());

    let wf = format!(
        r#"
on: push
jobs:
  probe:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          reg add HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v "{val}" /t REG_SZ /d "cmd.exe" /f
          if errorlevel 1 (echo REG_DENIED) else (echo REG_ALLOWED)
          schtasks /Create /TN "{task}" /TR "cmd.exe /c exit 0" /SC ONCE /ST 23:59 /F
          if errorlevel 1 (echo TASK_DENIED) else (echo TASK_ALLOWED)
          cmdkey /list
          exit /b 0
"#,
        val = value_name,
        task = task_name,
    );
    let repo = init_workflow_repo(tmp.path(), &wf);

    let jailed = text(&run_workflow(tmp.path(), &repo, "jailed", &[]));
    let _ = Command::new("reg")
        .args([
            "delete",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            &value_name,
            "/f",
        ])
        .output();
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", &task_name, "/F"])
        .output();

    assert!(
        jailed.contains("REG_DENIED"),
        "jailed step wrote to HKCU Run registry key: {jailed}"
    );
    assert!(
        jailed.contains("TASK_DENIED"),
        "jailed step created a scheduled task: {jailed}"
    );
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_job_object_breakaway_and_jobdrive_cleanup() {
    let tmp = TempDir::new().unwrap();

    let wf = r#"
on: push
jobs:
  pass_job:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          echo work> ok.txt
          start /B cmd.exe /C "ping -n 30 127.0.0.1 >nul"
          exit /b 0
  fail_job:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          echo failing
          exit /b 9
"#;
    let repo = init_workflow_repo(tmp.path(), wf);
    let _guard = DRIVE_MASK_LOCK.write().unwrap_or_else(|e| e.into_inner());
    let before = logical_drives_mask();
    let out = run_workflow_unlocked(tmp.path(), &repo, "jailed", &[]);
    let after = logical_drives_mask();
    assert_eq!(
        before,
        after,
        "JobDrive letter leaked across pass/fail jailed jobs: before={before:#010x} after={after:#010x}\n{}",
        text(&out)
    );
}

#[test]
#[ignore = "nightly Windows jail break-in suite; run with --ignored"]
fn nightly_automatic_run_policy_is_jailed_against_owner_canary() {
    let tmp = TempDir::new().unwrap();
    let userprofile = PathBuf::from(std::env::var("USERPROFILE").expect("USERPROFILE unset"));
    let canary = userprofile.join(format!("priism-nightly-auto-canary-{}.txt", std::process::id()));
    fs::write(&canary, "AUTO-POLICY-CANARY").unwrap();
    let _g = TempFileGuard(canary.clone());

    let wf = format!(
        r#"
on: push
jobs:
  auto_check:
    runs-on: windows-latest
    steps:
      - uses: actions/checkout@v4
      - shell: cmd
        run: |
          type "{canary}"
          echo AUTO_WORK_OK
          exit /b 0
"#,
        canary = canary.display(),
    );
    let repo = init_workflow_repo(tmp.path(), &wf);

    // Control without jail (proves the canary check itself catches a regression).
    let open = text(&run_workflow(
        tmp.path(),
        &repo,
        "open",
        &["--unsandboxed", "--allow-network"],
    ));
    assert!(open.contains("AUTO-POLICY-CANARY"), "control must see canary: {open}");

    // Matches worker.rs::run_trusted_windows_archive ArchiveAutoRunPolicy:
    // allow_network_prep = true, allow_unsandboxed = false.
    let auto_jailed = run_workflow(tmp.path(), &repo, "auto-jailed", &["--allow-network"]);
    let log = text(&auto_jailed);
    assert!(log.contains("AUTO_WORK_OK"), "auto jailed run must still work: {log}");
    assert!(!log.contains("AUTO-POLICY-CANARY"), "auto jailed run leaked canary: {log}");
}

#[test]
#[ignore = "nightly Windows jail E2E gated by PRIISM_NIGHTLY_KEYHANDOFF_DIR; run with --ignored"]
fn nightly_keyhandoff_windows_workflow_in_jail() {
    let Ok(dir) = std::env::var("PRIISM_NIGHTLY_KEYHANDOFF_DIR") else {
        eprintln!("Skipping KeyHandoff nightly jailed run: PRIISM_NIGHTLY_KEYHANDOFF_DIR not set");
        return;
    };
    let repo = PathBuf::from(&dir);
    assert!(repo.exists(), "PRIISM_NIGHTLY_KEYHANDOFF_DIR does not exist: {}", repo.display());

    let tmp = TempDir::new().unwrap();
    let out = run_workflow(tmp.path(), &repo, "keyhandoff", &["--allow-network"]);
    let log = text(&out);
    assert!(
        out.status.success(),
        "KeyHandoff jailed Windows workflow failed (exit {:?}):\n{log}",
        out.status.code()
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("expected WorkflowRunResult JSON on stdout");
    assert_eq!(
        parsed["passed"],
        serde_json::Value::Bool(true),
        "KeyHandoff jailed workflow reported passed!=true:\n{log}"
    );
}
