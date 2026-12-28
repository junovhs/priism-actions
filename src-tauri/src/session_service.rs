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
    #[cfg(windows)]
    startup::disable()?;
    stop()
}

/// Stops the worker without turning off starting at sign-in. The Windows
/// installer uses this so an upgrade can replace the program file.
pub(super) fn stop() -> Result<()> {
    if !active() {
        return Ok(());
    }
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
            #[cfg(windows)]
            startup::enable()?;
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

/// Starts the worker at sign-in through the account's own Run key, the entry
/// Windows lists under Settings > Apps > Startup. The uninstaller removes it.
#[cfg(windows)]
mod startup {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        RegDeleteKeyValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "Priism Actions";

    fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        text.as_ref().encode_wide().chain([0]).collect()
    }

    /// A custom state folder means a test or a second setup, not the installed app.
    fn applies() -> bool {
        std::env::var_os("PRIISM_STATE_DIR").is_none_or(|dir| dir.is_empty())
    }

    pub fn enable() -> Result<()> {
        if !applies() {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(err)?;
        let command = wide(format!("\"{}\" --worker", exe.display()));
        // SAFETY: every string is null-terminated and the size is in bytes.
        let code = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(NAME).as_ptr(),
                REG_SZ,
                command.as_ptr().cast(),
                (command.len() * 2) as u32,
            )
        };
        if code == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!("Online, but it will not start at sign-in (Windows error {code})."))
        }
    }

    pub fn disable() -> Result<()> {
        if !applies() {
            return Ok(());
        }
        // SAFETY: both strings are null-terminated.
        let code = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(NAME).as_ptr(),
            )
        };
        if code == ERROR_SUCCESS || code == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("Cannot turn off starting at sign-in (Windows error {code})."))
        }
    }
}
