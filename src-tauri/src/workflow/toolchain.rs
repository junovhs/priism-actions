//! OS-independent toolchain version parsing and host tool discovery for Python, Node, and Rust.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Python,
    Node,
    Rust,
}

impl ToolKind {
    pub fn display_name(self) -> &'static str {
        match self {
            ToolKind::Python => "Python",
            ToolKind::Node => "Node",
            ToolKind::Rust => "Rust",
        }
    }

    pub fn env_override_var(self) -> &'static str {
        match self {
            ToolKind::Python => "PRIISM_PYTHON_DIRS",
            ToolKind::Node => "PRIISM_NODE_DIRS",
            ToolKind::Rust => "PRIISM_RUST_DIRS",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSpec {
    pub raw: String,
    pub major: u32,
    pub minor: Option<u32>,
    pub patch: Option<u32>,
}

impl VersionSpec {
    /// Parses version selectors such as `"3.12"`, `"3.12.15"`, `"24"`, `"v24"`, `"24.22"`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Version specification must not be empty.".to_owned());
        }
        let stripped = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let parts: Vec<&str> = stripped.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return Err(format!(
                "Invalid version specification '{raw}' (expected major, major.minor, or major.minor.patch)."
            ));
        }

        let parse_part = |s: &str| -> Result<u32, String> {
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("Invalid numeric segment '{s}' in version '{raw}'."));
            }
            s.parse::<u32>()
                .map_err(|e| format!("Invalid numeric segment '{s}' in version '{raw}': {e}"))
        };

        let major = parse_part(parts[0])?;
        let minor = if parts.len() >= 2 {
            Some(parse_part(parts[1])?)
        } else {
            None
        };
        let patch = if parts.len() == 3 {
            Some(parse_part(parts[2])?)
        } else {
            None
        };

        Ok(Self {
            raw: trimmed.to_owned(),
            major,
            minor,
            patch,
        })
    }

    pub fn matches(&self, version: (u32, u32, u32)) -> bool {
        if self.major != version.0 {
            return false;
        }
        if let Some(m) = self.minor {
            if m != version.1 {
                return false;
            }
        }
        if let Some(p) = self.patch {
            if p != version.2 {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTool {
    pub kind: ToolKind,
    pub requested: String,
    pub resolved_version: String,
    pub root_dir: PathBuf,
    pub executable_rel: PathBuf,
    pub package_manager_rel: Option<PathBuf>,
    pub is_system_usr: bool,
}

pub trait ToolResolver {
    fn resolve(&self, kind: ToolKind, requested: &str) -> Result<ResolvedTool, String>;
}

#[derive(Clone, Debug, Default)]
pub struct HostToolResolver {
    extra_python_dirs: Vec<PathBuf>,
    extra_node_dirs: Vec<PathBuf>,
    extra_rust_dirs: Vec<PathBuf>,
}

impl HostToolResolver {
    #[allow(dead_code)] // Convenience constructor alongside Default; wired in ISS-17.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a resolver with explicit directory overrides (checked before env/host roots).
    #[allow(dead_code)] // Used by unit tests and deferred ISS-17 callers.
    pub fn with_overrides(extra_python_dirs: Vec<PathBuf>, extra_node_dirs: Vec<PathBuf>) -> Self {
        Self {
            extra_python_dirs,
            extra_node_dirs,
            extra_rust_dirs: Vec::new(),
        }
    }

    /// Attaches explicit Rust toolchain directories (checked before env/host roots).
    #[cfg(test)]
    pub fn with_rust_dirs(mut self, extra_rust_dirs: Vec<PathBuf>) -> Self {
        self.extra_rust_dirs = extra_rust_dirs;
        self
    }

    fn candidate_dirs(&self, kind: ToolKind) -> Vec<PathBuf> {
        let mut dirs = Vec::new();

        // 1. Explicit overrides passed programmatically
        match kind {
            ToolKind::Python => dirs.extend(self.extra_python_dirs.iter().cloned()),
            ToolKind::Node => dirs.extend(self.extra_node_dirs.iter().cloned()),
            ToolKind::Rust => dirs.extend(self.extra_rust_dirs.iter().cloned()),
        }

        // 2. PRIISM_PYTHON_DIRS / PRIISM_NODE_DIRS / PRIISM_RUST_DIRS env overrides
        if let Some(val) = std::env::var_os(kind.env_override_var()) {
            for entry in std::env::split_paths(&val) {
                if !entry.as_os_str().is_empty() {
                    dirs.push(entry);
                }
            }
        }

        // 3. Standard user version-manager roots (independent of interactive shell PATH)
        if let Some(home) = dirs::home_dir() {
            match kind {
                ToolKind::Python => {
                    push_child_dirs(&mut dirs, &home.join(".local/share/uv/python"));
                    push_child_dirs(&mut dirs, &home.join(".pyenv/versions"));
                    dirs.push(home.join(".local/bin"));
                }
                ToolKind::Node => {
                    push_child_dirs(&mut dirs, &home.join(".nvm/versions/node"));
                    push_nested_dirs(
                        &mut dirs,
                        &home.join(".local/share/fnm/node-versions"),
                        "installation",
                    );
                    push_nested_dirs(&mut dirs, &home.join(".fnm/node-versions"), "installation");
                    push_child_dirs(&mut dirs, &home.join(".volta/tools/image/node"));
                }
                ToolKind::Rust => {
                    push_child_dirs(&mut dirs, &home.join(".rustup/toolchains"));
                    dirs.push(home.join(".cargo/bin"));
                }
            }
        }

        #[cfg(windows)]
        {
            if let Some(local) = dirs::data_local_dir() {
                match kind {
                    ToolKind::Python => push_child_dirs(&mut dirs, &local.join("Programs/Python")),
                    ToolKind::Node => {
                        push_child_dirs(&mut dirs, &local.join("Volta/tools/image/node"))
                    }
                    ToolKind::Rust => {}
                }
            }
            if let Some(roaming) = dirs::config_dir() {
                match kind {
                    ToolKind::Python => push_child_dirs(&mut dirs, &roaming.join("uv/python")),
                    ToolKind::Node => {
                        push_child_dirs(&mut dirs, &roaming.join("nvm"));
                        push_nested_dirs(
                            &mut dirs,
                            &roaming.join("fnm/node-versions"),
                            "installation",
                        );
                    }
                    ToolKind::Rust => {}
                }
            }
        }

        // 4. PATH entries
        if let Some(path_var) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path_var) {
                if !entry.as_os_str().is_empty() {
                    dirs.push(entry);
                }
            }
        }

        // Store apps start their children outside the caller's job limits.
        #[cfg(windows)]
        dirs.retain(|dir| !dir.components().any(|c| c.as_os_str() == "WindowsApps"));

        // 5. System prefixes
        dirs.push(PathBuf::from("/usr/local"));
        dirs.push(PathBuf::from("/usr"));

        dirs
    }
}

impl ToolResolver for HostToolResolver {
    fn resolve(&self, kind: ToolKind, requested: &str) -> Result<ResolvedTool, String> {
        let candidates = self.candidate_dirs(kind);
        if kind == ToolKind::Rust {
            return resolve_rust_from_dirs(requested, &candidates);
        }
        let spec = VersionSpec::parse(requested)?;
        resolve_from_dirs(kind, &spec, &candidates)
    }
}

fn push_child_dirs(out: &mut Vec<PathBuf>, parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.push(path);
        }
    }
}

fn push_nested_dirs(out: &mut Vec<PathBuf>, parent: &Path, child: &str) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path().join(child);
        if path.is_dir() {
            out.push(path);
        }
    }
}

fn candidate_executable_names(kind: ToolKind) -> &'static [&'static str] {
    match kind {
        ToolKind::Python => &["python3", "python", "python.exe"],
        ToolKind::Node => &["node", "node.exe"],
        ToolKind::Rust => &["rustc", "rustc.exe"],
    }
}

fn is_rustup_proxy(canonical: &Path) -> bool {
    matches!(
        canonical.file_name().and_then(|n| n.to_str()),
        Some("rustup" | "rustup.exe")
    ) || canonical.with_file_name("rustup.exe").is_file() // Windows proxies are copies, not links.
}

fn resolve_rust_from_dirs(requested: &str, dirs: &[PathBuf]) -> Result<ResolvedTool, String> {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return Err("Rust toolchain specification must not be empty.".to_owned());
    }
    let semver = VersionSpec::parse(trimmed).ok();
    let lower_req = trimmed.to_ascii_lowercase();
    let is_channel = matches!(
        lower_req.as_str(),
        "stable" | "nightly" | "beta" | "default"
    );

    let mut seen_exes = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut exact_dir_match: Option<((u32, u32, u32), ResolvedTool)> = None;
    let mut best_match: Option<((u32, u32, u32), ResolvedTool)> = None;

    for dir in dirs {
        for exe_name in candidate_executable_names(ToolKind::Rust) {
            let direct = dir.join(exe_name);
            let in_bin = dir.join("bin").join(exe_name);
            for path in [in_bin, direct] {
                if !path.is_file() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                if is_rustup_proxy(&canonical) {
                    continue;
                }
                if !seen_exes.insert(canonical.clone()) {
                    continue;
                }
                let Some(version) = probe_tool_version(ToolKind::Rust, &canonical) else {
                    continue;
                };
                let ver_str = format!("{}.{}.{}", version.0, version.1, version.2);
                let (root_dir, executable_rel) = split_root_and_exe(&canonical);
                let dir_name = root_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !dir_name.is_empty() {
                    available.insert(format!("{ver_str} ({dir_name})"));
                } else {
                    available.insert(ver_str.clone());
                }

                // GitHub's Windows runners use the MSVC toolchain.
                if cfg!(windows) && dir_name.ends_with("-gnu") && !lower_req.contains("gnu") {
                    continue;
                }
                let package_manager_rel = find_package_manager_rel(ToolKind::Rust, &root_dir);
                let is_system_usr = root_dir == Path::new("/usr");
                let candidate = ResolvedTool {
                    kind: ToolKind::Rust,
                    requested: trimmed.to_owned(),
                    resolved_version: ver_str,
                    root_dir,
                    executable_rel,
                    package_manager_rel,
                    is_system_usr,
                };

                let matches_dir_prefix =
                    dir_name == lower_req || dir_name.starts_with(&format!("{lower_req}-"));
                if matches_dir_prefix {
                    if exact_dir_match
                        .as_ref()
                        .is_none_or(|(best_ver, _)| version > *best_ver)
                    {
                        exact_dir_match = Some((version, candidate));
                    }
                    continue;
                }

                if let Some(ref spec) = semver {
                    if spec.matches(version)
                        && best_match
                            .as_ref()
                            .is_none_or(|(best_ver, _)| version > *best_ver)
                    {
                        best_match = Some((version, candidate));
                    }
                } else if is_channel
                    && (lower_req == "default"
                        || (lower_req == "stable"
                            && !dir_name.starts_with("nightly")
                            && !dir_name.starts_with("beta")))
                    && best_match
                        .as_ref()
                        .is_none_or(|(best_ver, _)| version > *best_ver)
                {
                    best_match = Some((version, candidate));
                }
            }
        }
    }

    if let Some((_, tool)) = exact_dir_match.or(best_match) {
        return Ok(tool);
    }

    if available.is_empty() {
        Err(format!(
            "Rust '{trimmed}' was not found (no usable standalone rustc installations detected)."
        ))
    } else {
        let list: Vec<String> = available.into_iter().collect();
        Err(format!(
            "Rust '{trimmed}' was not found (available toolchains: {}).",
            list.join(", ")
        ))
    }
}

fn resolve_from_dirs(
    kind: ToolKind,
    spec: &VersionSpec,
    dirs: &[PathBuf],
) -> Result<ResolvedTool, String> {
    let mut seen_exes = BTreeSet::new();
    let mut available = BTreeSet::new();
    let mut best: Option<((u32, u32, u32), ResolvedTool)> = None;

    for dir in dirs {
        for exe_name in candidate_executable_names(kind) {
            let direct = dir.join(exe_name);
            let in_bin = dir.join("bin").join(exe_name);
            for path in [in_bin, direct] {
                if !path.is_file() {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&path) else {
                    continue;
                };
                if !seen_exes.insert(canonical.clone()) {
                    continue;
                }
                let Some(version) = probe_tool_version(kind, &canonical) else {
                    continue;
                };
                let ver_str = format!("{}.{}.{}", version.0, version.1, version.2);
                available.insert(ver_str.clone());

                if !spec.matches(version) {
                    continue;
                }

                let (root_dir, executable_rel) = split_root_and_exe(&canonical);
                let package_manager_rel = find_package_manager_rel(kind, &root_dir);
                let is_system_usr = root_dir == Path::new("/usr");
                let candidate = ResolvedTool {
                    kind,
                    requested: spec.raw.clone(),
                    resolved_version: ver_str,
                    root_dir,
                    executable_rel,
                    package_manager_rel,
                    is_system_usr,
                };

                if best
                    .as_ref()
                    .is_none_or(|(best_ver, _)| version > *best_ver)
                {
                    best = Some((version, candidate));
                }
            }
        }
    }

    if let Some((_, tool)) = best {
        return Ok(tool);
    }

    if available.is_empty() {
        Err(format!(
            "{} '{}' was not found (no usable {} installations detected).",
            kind.display_name(),
            spec.raw,
            kind.display_name()
        ))
    } else {
        let list: Vec<String> = available.into_iter().collect();
        Err(format!(
            "{} '{}' was not found (available versions: {}).",
            kind.display_name(),
            spec.raw,
            list.join(", ")
        ))
    }
}

fn split_root_and_exe(canonical_exe: &Path) -> (PathBuf, PathBuf) {
    if let Some(parent) = canonical_exe.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some("bin") {
            if let Some(root) = parent.parent() {
                if let Ok(rel) = canonical_exe.strip_prefix(root) {
                    return (root.to_path_buf(), rel.to_path_buf());
                }
            }
        }
        if let Ok(rel) = canonical_exe.strip_prefix(parent) {
            return (parent.to_path_buf(), rel.to_path_buf());
        }
    }
    (
        canonical_exe.to_path_buf(),
        PathBuf::from(canonical_exe.file_name().unwrap_or_default()),
    )
}

fn find_package_manager_rel(kind: ToolKind, root_dir: &Path) -> Option<PathBuf> {
    let candidates: &[&str] = match kind {
        ToolKind::Python => &["bin/pip3", "bin/pip", "Scripts/pip3.exe", "Scripts/pip.exe"],
        ToolKind::Node => &[
            "lib/node_modules/npm/bin/npm-cli.js",
            "bin/npm",
            "node_modules/npm/bin/npm-cli.js",
        ],
        ToolKind::Rust => &["bin/cargo", "bin/cargo.exe", "cargo", "cargo.exe"],
    };
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|rel| root_dir.join(rel).is_file())
}

fn probe_tool_version(kind: ToolKind, exe: &Path) -> Option<(u32, u32, u32)> {
    let output = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let text = if stdout.trim().is_empty() {
        stderr.as_ref()
    } else {
        stdout.as_ref()
    };
    parse_version_output(kind, text)
}

fn parse_version_output(kind: ToolKind, text: &str) -> Option<(u32, u32, u32)> {
    let trimmed = text.trim();
    let version_token = match kind {
        ToolKind::Python => trimmed.strip_prefix("Python")?.trim(),
        ToolKind::Node => trimmed.strip_prefix('v').unwrap_or(trimmed).trim(),
        ToolKind::Rust => trimmed.strip_prefix("rustc")?.trim(),
    };
    let core = version_token.split_whitespace().next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch_raw = parts.next().unwrap_or("0");
    let patch_digits: String = patch_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = if patch_digits.is_empty() {
        0
    } else {
        patch_digits.parse::<u32>().ok()?
    };
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use tempfile::tempdir;

    #[test]
    fn version_spec_parses_and_matches_semver() {
        let v312 = VersionSpec::parse("3.12").unwrap();
        assert!(v312.matches((3, 12, 0)));
        assert!(v312.matches((3, 12, 15)));
        assert!(!v312.matches((3, 11, 9)));
        assert!(!v312.matches((3, 13, 0)));

        let v31215 = VersionSpec::parse("3.12.15").unwrap();
        assert!(v31215.matches((3, 12, 15)));
        assert!(!v31215.matches((3, 12, 14)));

        let v24 = VersionSpec::parse("24").unwrap();
        assert!(v24.matches((24, 22, 0)));
        assert!(!v24.matches((22, 17, 1)));

        let vv24 = VersionSpec::parse("v24").unwrap();
        assert_eq!(vv24.major, 24);
        assert!(vv24.matches((24, 0, 0)));

        let v2422 = VersionSpec::parse("24.22").unwrap();
        assert!(v2422.matches((24, 22, 0)));
        assert!(!v2422.matches((24, 21, 9)));

        assert!(VersionSpec::parse("").is_err());
        assert!(VersionSpec::parse("3.12.x").is_err());
        assert!(VersionSpec::parse("1.2.3.4").is_err());
        assert!(VersionSpec::parse("latest").is_err());
    }

    #[test]
    fn parses_real_tool_version_outputs() {
        assert_eq!(
            parse_version_output(ToolKind::Python, "Python 3.12.15\n"),
            Some((3, 12, 15))
        );
        assert_eq!(
            parse_version_output(ToolKind::Node, "v24.22.0\n"),
            Some((24, 22, 0))
        );
        assert_eq!(
            parse_version_output(ToolKind::Node, "22.17.1\n"),
            Some((22, 17, 1))
        );
        assert_eq!(parse_version_output(ToolKind::Python, "nope"), None);
    }

    #[test]
    #[cfg(unix)] // The fake tools are shell scripts.
    fn picks_highest_matching_version_and_reports_available_on_miss() {
        let dir = tempdir().unwrap();
        let make_fake_tool = |root: &Path, name: &str, output: &str| {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let exe = bin.join(name);
            let script = format!("#!/bin/sh\necho '{output}'\n");
            fs::write(&exe, script).unwrap();
            let status = Command::new("chmod")
                .args(["755", exe.to_string_lossy().as_ref()])
                .status()
                .unwrap();
            assert!(status.success());
        };

        let n22 = dir.path().join("node-22");
        let n24_old = dir.path().join("node-24-0");
        let n24_new = dir.path().join("node-24-22");
        make_fake_tool(&n22, "node", "v22.17.1");
        make_fake_tool(&n24_old, "node", "v24.0.1");
        make_fake_tool(&n24_new, "node", "v24.22.0");

        let spec24 = VersionSpec::parse("24").unwrap();
        let resolved = resolve_from_dirs(
            ToolKind::Node,
            &spec24,
            &[n22.clone(), n24_old.clone(), n24_new.clone()],
        )
        .unwrap();
        assert_eq!(resolved.resolved_version, "24.22.0");
        assert_eq!(resolved.executable_rel, PathBuf::from("bin/node"));
        assert!(!resolved.is_system_usr);

        let spec99 = VersionSpec::parse("99").unwrap();
        let err = resolve_from_dirs(ToolKind::Node, &spec99, &[n22, n24_old, n24_new]).unwrap_err();
        assert!(err.contains("22.17.1"));
        assert!(err.contains("24.22.0"));

        // Verify programmatic override helper routes PRIISM_PYTHON_DIRS / PRIISM_NODE_DIRS style dirs.
        let p312 = dir.path().join("py-312");
        make_fake_tool(&p312, "python3", "Python 3.12.15");
        let resolver = HostToolResolver::with_overrides(vec![p312], vec![]);
        let py = resolver.resolve(ToolKind::Python, "3.12").unwrap();
        assert_eq!(py.resolved_version, "3.12.15");
        assert_eq!(py.executable_rel, PathBuf::from("bin/python3"));
    }

    #[test]
    #[cfg(unix)] // The fake tools are shell scripts.
    fn resolves_rust_toolchain_by_channel_and_semver_and_skips_rustup_proxy() {
        let dir = tempdir().unwrap();
        let make_fake_rust = |root: &Path, rustc_out: &str| {
            let bin = root.join("bin");
            fs::create_dir_all(&bin).unwrap();
            let rustc = bin.join("rustc");
            let cargo = bin.join("cargo");
            fs::write(&rustc, format!("#!/bin/sh\necho '{rustc_out}'\n")).unwrap();
            fs::write(&cargo, "#!/bin/sh\necho 'cargo 1.90.0'\n").unwrap();
            for exe in [&rustc, &cargo] {
                let status = Command::new("chmod")
                    .args(["755", exe.to_string_lossy().as_ref()])
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        };

        let stable = dir.path().join("stable-x86_64-unknown-linux-gnu");
        let v190 = dir.path().join("1.90.0-x86_64-unknown-linux-gnu");
        let nightly = dir.path().join("nightly-x86_64-unknown-linux-gnu");
        make_fake_rust(&stable, "rustc 1.91.0 (aaaa 2025-10-01)");
        make_fake_rust(&v190, "rustc 1.90.0 (1159e78c4 2025-09-14)");
        make_fake_rust(&nightly, "rustc 1.93.0-nightly (bbbb 2025-11-01)");

        // Verify a direct rustup binary is skipped (unix symlink proxy test lives in isolation/).
        let proxy_dir = dir.path().join("proxy");
        fs::create_dir_all(&proxy_dir).unwrap();
        let rustup = proxy_dir.join("rustup");
        fs::write(&rustup, "#!/bin/sh\necho 'rustup 1.28.0'\n").unwrap();
        let _ = Command::new("chmod")
            .args(["755", rustup.to_string_lossy().as_ref()])
            .status()
            .unwrap();

        assert_eq!(
            parse_version_output(ToolKind::Rust, "rustc 1.90.0 (1159e78c4 2025-09-14)\n"),
            Some((1, 90, 0))
        );
        assert_eq!(
            parse_version_output(ToolKind::Rust, "rustc 1.93.0-nightly (bbbb 2025-11-01)\n"),
            Some((1, 93, 0))
        );

        let dirs = vec![proxy_dir, stable.clone(), v190.clone(), nightly.clone()];
        let res_stable = resolve_rust_from_dirs("stable", &dirs).unwrap();
        assert_eq!(res_stable.resolved_version, "1.91.0");
        assert_eq!(res_stable.root_dir, fs::canonicalize(&stable).unwrap());
        assert_eq!(
            res_stable.package_manager_rel,
            Some(PathBuf::from("bin/cargo"))
        );

        let res_190 = resolve_rust_from_dirs("1.90", &dirs).unwrap();
        assert_eq!(res_190.resolved_version, "1.90.0");
        assert_eq!(res_190.root_dir, fs::canonicalize(&v190).unwrap());

        let res_nightly = resolve_rust_from_dirs("nightly", &dirs).unwrap();
        assert_eq!(res_nightly.resolved_version, "1.93.0");
        assert_eq!(res_nightly.root_dir, fs::canonicalize(&nightly).unwrap());

        let resolver = HostToolResolver::new().with_rust_dirs(vec![v190]);
        let via_resolver = resolver.resolve(ToolKind::Rust, "1.90.0").unwrap();
        assert_eq!(via_resolver.resolved_version, "1.90.0");
    }
}
