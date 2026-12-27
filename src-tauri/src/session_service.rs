//! User-session worker for hosts without a systemd user manager.
use super::*;
use std::process::Stdio;

pub(super) fn active() -> bool {
    let Ok(lock) = fs::OpenOptions::new()
        .write(true)
        .open(root().join("worker.lock"))
    else {
        return false;
    };
    matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock))
}

pub(super) fn stop_requested() -> bool {
    root().join("pause").exists()
}

pub(super) fn pause() -> Result<()> {
    fs::write(root().join("pause"), []).map_err(err)?;
    for _ in 0..50 {
        if !active() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("Pausing after the current operation finishes.".into())
}

pub(super) fn prepare() -> Result<PathBuf> {
    if active() {
        return Err("Pause the background worker before editing settings.".into());
    }
    std::env::current_exe().map_err(err)
}

pub(super) fn start(exe: PathBuf) -> Result<()> {
    match fs::remove_file(root().join("pause")) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(err(e)),
    }
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .arg("--worker")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(err)?;
    for _ in 0..50 {
        if child.try_wait().map_err(err)?.is_some() {
            return Err("Background worker exited during startup.".into());
        }
        if active() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("Background worker startup timed out.".into())
}
