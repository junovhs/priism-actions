//! OS-independent discovery of browser and media runtime tooling for sandboxed
//! workflow jobs. Strictly read-only: never downloads, installs, or mutates host
//! caches.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserProfileConfig {
    pub enabled: bool,
    pub playwright_browsers_dir: Option<PathBuf>,
    pub require_ffmpeg: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedBrowserRuntime {
    pub playwright_browsers_dir: Option<PathBuf>,
    pub chromium_executable: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
    pub ffmpeg_version: Option<String>,
    pub system_ca_certs: Option<PathBuf>,
    pub system_fonts_dir: Option<PathBuf>,
    pub extra_lib_dirs: Vec<PathBuf>,
}

/// Resolves browser and media runtime paths using host environment variables and
/// standard read-only system locations. Returns an empty runtime when
/// `config.enabled` is `false`.
#[allow(dead_code)] // Wired into Linux sandbox execution in ISS-20 Task 2.
pub fn resolve_browser_runtime(
    config: &BrowserProfileConfig,
) -> Result<ResolvedBrowserRuntime, String> {
    resolve_browser_runtime_with_env(config, |key| std::env::var_os(key))
}

#[allow(dead_code)] // Wired into Linux sandbox execution in ISS-20 Task 2.
pub fn resolve_browser_runtime_with_env<F>(
    config: &BrowserProfileConfig,
    get_env: F,
) -> Result<ResolvedBrowserRuntime, String>
where
    F: Fn(&str) -> Option<OsString>,
{
    if !config.enabled {
        return Ok(ResolvedBrowserRuntime::default());
    }

    let playwright_dir = resolve_playwright_dir(config, &get_env)?;
    let chromium_executable = find_chromium_executable(&playwright_dir).ok_or_else(|| {
        format!(
            "Browser profile enabled, but no Chromium executable was found under '{}'. \
             Install Playwright Chromium or point PRIISM_PLAYWRIGHT_BROWSERS_PATH / \
             PLAYWRIGHT_BROWSERS_PATH to a directory containing chromium-* or \
             chromium_headless_shell-*.",
            playwright_dir.display()
        )
    })?;

    let ffmpeg_path = resolve_ffmpeg_path(config, &get_env)?;
    let ffmpeg_version = ffmpeg_path.as_deref().and_then(probe_ffmpeg_version);

    let system_ca_certs = existing_dir(Path::new("/etc/ssl/certs"));
    let system_fonts_dir = existing_dir(Path::new("/etc/fonts"));
    let extra_lib_dirs = [
        "/usr/lib/x86_64-linux-gnu/blas",
        "/usr/lib/x86_64-linux-gnu/lapack",
        "/usr/lib/aarch64-linux-gnu/blas",
        "/usr/lib/aarch64-linux-gnu/lapack",
    ]
    .into_iter()
    .filter_map(|p| existing_dir(Path::new(p)))
    .collect();

    Ok(ResolvedBrowserRuntime {
        playwright_browsers_dir: Some(playwright_dir),
        chromium_executable: Some(chromium_executable),
        ffmpeg_path,
        ffmpeg_version,
        system_ca_certs,
        system_fonts_dir,
        extra_lib_dirs,
    })
}

fn non_empty_env_path<F>(get_env: &F, key: &str) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<OsString>,
{
    let val = get_env(key)?;
    if val.is_empty() {
        return None;
    }
    Some(PathBuf::from(val))
}

fn existing_dir(path: &Path) -> Option<PathBuf> {
    path.is_dir().then(|| path.to_path_buf())
}

fn resolve_playwright_dir<F>(config: &BrowserProfileConfig, get_env: &F) -> Result<PathBuf, String>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(dir) = config.playwright_browsers_dir.as_ref() {
        return if dir.is_dir() {
            Ok(dir.clone())
        } else {
            Err(format!(
                "Configured Playwright browsers directory '{}' does not exist or is not a directory.",
                dir.display()
            ))
        };
    }

    if let Some(dir) = non_empty_env_path(get_env, "PRIISM_PLAYWRIGHT_BROWSERS_PATH") {
        return if dir.is_dir() {
            Ok(dir)
        } else {
            Err(format!(
                "PRIISM_PLAYWRIGHT_BROWSERS_PATH '{}' does not exist or is not a directory.",
                dir.display()
            ))
        };
    }

    if let Some(dir) = non_empty_env_path(get_env, "PLAYWRIGHT_BROWSERS_PATH") {
        return if dir.is_dir() {
            Ok(dir)
        } else {
            Err(format!(
                "PLAYWRIGHT_BROWSERS_PATH '{}' does not exist or is not a directory.",
                dir.display()
            ))
        };
    }

    if let Some(home) = non_empty_env_path(get_env, "HOME") {
        let candidate = home.join(".cache").join("ms-playwright");
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }

    Err(
        "Browser profile enabled, but no Playwright browsers directory was found. \
         Set --playwright-dir, PRIISM_PLAYWRIGHT_BROWSERS_PATH, PLAYWRIGHT_BROWSERS_PATH, \
         or populate ~/.cache/ms-playwright."
            .to_owned(),
    )
}

fn parse_revision_suffix(name: &str, prefix: &str) -> Option<u64> {
    name.strip_prefix(prefix)?.parse::<u64>().ok()
}

fn find_chromium_executable(browsers_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(browsers_dir).ok()?;
    let mut headless_candidates: Vec<(u64, PathBuf)> = Vec::new();
    let mut full_candidates: Vec<(u64, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(rev) = parse_revision_suffix(&name, "chromium_headless_shell-") {
            headless_candidates.push((rev, path));
        } else if let Some(rev) = parse_revision_suffix(&name, "chromium-") {
            full_candidates.push((rev, path));
        }
    }

    headless_candidates.sort_by(|a, b| b.0.cmp(&a.0));
    full_candidates.sort_by(|a, b| b.0.cmp(&a.0));

    let headless_rel_paths = [
        "chrome-linux/headless_shell",
        "chrome-linux64/headless_shell",
        "chrome-headless-shell-linux64/chrome-headless-shell",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
        "chrome-headless-shell-mac-x64/chrome-headless-shell",
        "chrome-headless-shell-win64/chrome-headless-shell.exe",
    ];
    for (_, dir) in headless_candidates {
        for rel in headless_rel_paths {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let full_rel_paths = [
        "chrome-linux/chrome",
        "chrome-linux64/chrome",
        "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        "chrome-win/chrome.exe",
    ];
    for (_, dir) in full_candidates {
        for rel in full_rel_paths {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn resolve_ffmpeg_path<F>(
    config: &BrowserProfileConfig,
    get_env: &F,
) -> Result<Option<PathBuf>, String>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(explicit) = non_empty_env_path(get_env, "PRIISM_FFMPEG") {
        return if explicit.is_file() {
            Ok(Some(explicit))
        } else {
            Err(format!(
                "PRIISM_FFMPEG '{}' does not exist or is not a file.",
                explicit.display()
            ))
        };
    }

    if let Some(path_var) = get_env("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join("ffmpeg");
            if candidate.is_file() {
                return Ok(Some(candidate));
            }
        }
    }

    let system_ffmpeg = Path::new("/usr/bin/ffmpeg");
    if system_ffmpeg.is_file() {
        return Ok(Some(system_ffmpeg.to_path_buf()));
    }

    if config.require_ffmpeg {
        return Err(
            "Browser profile requires ffmpeg, but no ffmpeg binary was found. \
             Set PRIISM_FFMPEG or install ffmpeg in PATH or /usr/bin/ffmpeg."
                .to_owned(),
        );
    }

    Ok(None)
}

fn probe_ffmpeg_version(ffmpeg_path: &Path) -> Option<String> {
    let output = Command::new(ffmpeg_path).arg("-version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_from<'a>(entries: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        let map: BTreeMap<&str, &str> = entries.iter().copied().collect();
        move |key| map.get(key).map(OsString::from)
    }

    fn touch_file(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"fake").unwrap();
    }

    #[test]
    fn disabled_profile_returns_empty_runtime_without_probing() {
        let cfg = BrowserProfileConfig::default();
        assert!(!cfg.enabled);
        let resolved =
            resolve_browser_runtime_with_env(&cfg, env_from(&[("PRIISM_FFMPEG", "/no/such/file")]))
                .unwrap();
        assert_eq!(resolved, ResolvedBrowserRuntime::default());
    }

    #[test]
    fn discovers_chromium_and_ffmpeg_via_env_vars_and_prefers_latest_headless_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let browsers = tmp.path().join("pw");
        let old_shell = browsers.join("chromium_headless_shell-1100/chrome-linux/headless_shell");
        let new_shell = browsers.join("chromium_headless_shell-1260/chrome-linux/headless_shell");
        let full_chrome = browsers.join("chromium-1300/chrome-linux/chrome");
        touch_file(&old_shell);
        touch_file(&new_shell);
        touch_file(&full_chrome);

        let fake_ffmpeg = tmp.path().join("bin/ffmpeg");
        touch_file(&fake_ffmpeg);

        let cfg = BrowserProfileConfig {
            enabled: true,
            playwright_browsers_dir: None,
            require_ffmpeg: true,
        };
        let resolved = resolve_browser_runtime_with_env(
            &cfg,
            env_from(&[
                (
                    "PRIISM_PLAYWRIGHT_BROWSERS_PATH",
                    browsers.to_str().unwrap(),
                ),
                ("PRIISM_FFMPEG", fake_ffmpeg.to_str().unwrap()),
            ]),
        )
        .unwrap();

        assert_eq!(resolved.playwright_browsers_dir, Some(browsers));
        assert_eq!(resolved.chromium_executable, Some(new_shell));
        assert_eq!(resolved.ffmpeg_path, Some(fake_ffmpeg));
    }

    #[test]
    fn discovers_playwright_cache_from_home_and_ffmpeg_from_path() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".cache/ms-playwright");
        let chrome = cache_dir.join("chromium-1228/chrome-linux64/chrome");
        touch_file(&chrome);

        let bin_dir = tmp.path().join("custom-bin");
        let path_ffmpeg = bin_dir.join("ffmpeg");
        touch_file(&path_ffmpeg);

        let cfg = BrowserProfileConfig {
            enabled: true,
            playwright_browsers_dir: None,
            require_ffmpeg: true,
        };
        let resolved = resolve_browser_runtime_with_env(
            &cfg,
            env_from(&[
                ("HOME", tmp.path().to_str().unwrap()),
                ("PATH", bin_dir.to_str().unwrap()),
            ]),
        )
        .unwrap();

        assert_eq!(resolved.playwright_browsers_dir, Some(cache_dir));
        assert_eq!(resolved.chromium_executable, Some(chrome));
        assert_eq!(resolved.ffmpeg_path, Some(path_ffmpeg));
    }

    #[test]
    fn fails_closed_when_playwright_dir_or_chromium_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let empty_dir = tmp.path().join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();

        let cfg = BrowserProfileConfig {
            enabled: true,
            playwright_browsers_dir: None,
            require_ffmpeg: false,
        };

        let missing_dir_err =
            resolve_browser_runtime_with_env(&cfg, env_from(&[("HOME", "/nonexistent/home")]))
                .unwrap_err();
        assert!(missing_dir_err.contains("Playwright browsers directory"));

        let missing_explicit_err = resolve_browser_runtime_with_env(
            &cfg,
            env_from(&[("PLAYWRIGHT_BROWSERS_PATH", "/nonexistent/pw")]),
        )
        .unwrap_err();
        assert!(missing_explicit_err.contains("PLAYWRIGHT_BROWSERS_PATH"));

        let missing_chromium_err = resolve_browser_runtime_with_env(
            &cfg,
            env_from(&[(
                "PRIISM_PLAYWRIGHT_BROWSERS_PATH",
                empty_dir.to_str().unwrap(),
            )]),
        )
        .unwrap_err();
        assert!(missing_chromium_err.contains("no Chromium executable"));
    }

    #[test]
    fn fails_closed_when_explicit_ffmpeg_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let browsers = tmp.path().join("pw");
        let chrome = browsers.join("chromium-1260/chrome-linux/chrome");
        touch_file(&chrome);

        let cfg = BrowserProfileConfig {
            enabled: true,
            playwright_browsers_dir: Some(browsers),
            require_ffmpeg: true,
        };
        let err = resolve_browser_runtime_with_env(
            &cfg,
            env_from(&[("PRIISM_FFMPEG", "/nonexistent/ffmpeg")]),
        )
        .unwrap_err();
        assert!(err.contains("PRIISM_FFMPEG"));
    }
}
