use super::*;
const UNIT: &str = "priism-actions.service";
fn ctl(args: &[&str]) -> Result<()> {
    let result = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(err)?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).trim().into());
    }
    Ok(())
}
pub(super) fn active() -> bool {
    ctl(&["is-active", "--quiet", UNIT]).is_ok()
}
pub(super) fn pause() -> Result<()> {
    ctl(&["disable", "--now", UNIT])
}
pub(super) fn prepare() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(err)?;
    let path = exe.to_str().ok_or("Invalid install path")?;
    if path.contains(['\n', '\r', '"', '%', '$', '\\']) {
        return Err("Unsupported installation path".into());
    }
    let units = home().join(".config/systemd/user");
    fs::create_dir_all(&units).map_err(err)?;
    let file = units.join(UNIT);
    if file.exists()
        && !fs::read_to_string(&file)
            .map_err(err)?
            .contains("# Managed by Priism Actions")
    {
        return Err("A different service already uses this name.".into());
    }
    if file.exists() {
        ctl(&["stop", UNIT])?
    }
    Ok(file)
}
pub(super) fn start(file: PathBuf) -> Result<()> {
    let exe = std::env::current_exe().map_err(err)?;
    let path = exe.to_str().ok_or("Invalid install path")?;
    fs::write(file,format!("# Managed by Priism Actions\n[Unit]\nDescription=Priism Actions background checks\n[Service]\nExecStart=\"{path}\" --worker\nRestart=on-failure\nRestartSec=15\nUMask=0077\n[Install]\nWantedBy=default.target\n")).map_err(err)?;
    ctl(&["daemon-reload"])?;
    ctl(&["enable", "--now", UNIT])
}
