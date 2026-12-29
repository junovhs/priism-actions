//! OS-independent dependency extraction, lockfile validation, and read-only
//! manifest loading for workflow jobs. Executes zero project code or shells.

use super::snapshot::{
    validate_revision, validate_workflow_path, SnapshotRequest, MAX_ARCHIVE_EXPANDED_BYTES,
};
use super::{sha256_hex, JobPlan, StepKind, ToolSetupSpec};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use std::process::{Command, Stdio};

pub const MAX_MANIFEST_BYTES: u64 = 16 << 20;
const NPM_REGISTRY_PREFIX: &str = "https://registry.npmjs.org/";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipPrepSpec {
    pub python_version: String,
    pub requirements: Vec<String>,
    pub requirements_files: Vec<String>,
    pub cache_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NpmPrepSpec {
    pub node_version: String,
    pub manifest_dir: String,
    pub package_json_path: String,
    pub lockfile_path: String,
    pub lockfile_version: u64,
    pub package_count: usize,
    pub cache_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NpmManifests {
    pub manifest_dir: String,
    pub package_json: String,
    pub package_lock_json: String,
    pub lockfile_version: u64,
    pub package_count: usize,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobDependencyPlan {
    pub job_id: String,
    pub pip: Option<PipPrepSpec>,
    pub npm: Option<NpmPrepSpec>,
}

/// Extracts Python (`pip`) and Node (`npm`) dependency plans from a parsed `JobPlan`.
/// Manifests and optional requirements files are read strictly read-only from `req`.
pub fn extract_job_dependencies(
    job: &JobPlan,
    req: &SnapshotRequest,
) -> Result<JobDependencyPlan, String> {
    let mut python_setup = None;
    let mut node_setup = None;
    for setup in &job.tool_setups {
        match setup {
            ToolSetupSpec::Python(spec) if python_setup.is_none() => {
                python_setup = Some(spec);
            }
            ToolSetupSpec::Node(spec) if node_setup.is_none() => {
                node_setup = Some(spec);
            }
            _ => {}
        }
    }

    let commands: Vec<String> = job
        .steps
        .iter()
        .filter_map(|step| match &step.kind {
            StepKind::Run(run) => Some(run.command.clone()),
            _ => None,
        })
        .collect();

    let pip = if let Some(py) = python_setup {
        let extracted = extract_pip_tokens(&commands)?;
        let mut reqs: BTreeSet<String> = extracted.requirements.into_iter().collect();
        let mut req_files: BTreeSet<String> =
            extracted.requirements_files.iter().cloned().collect();

        if let Some(dep_path) = &py.cache_dependency_path {
            let trimmed = dep_path.trim();
            if !trimmed.is_empty() && !trimmed.contains('\n') && !trimmed.contains('*') {
                if let Ok(normalized) = validate_relative_path(trimmed) {
                    req_files.insert(normalized);
                }
            }
        }

        let mut loaded_files = Vec::new();
        for rel_path in &req_files {
            if let Ok(bytes) = read_snapshot_file(req, rel_path) {
                let text = String::from_utf8(bytes).map_err(|e| {
                    format!("Requirements file '{rel_path}' is not valid UTF-8: {e}")
                })?;
                for req_token in parse_requirements_file(&text, rel_path)? {
                    reqs.insert(req_token);
                }
                loaded_files.push(rel_path.clone());
            } else if extracted.requirements_files.contains(rel_path) {
                return Err(format!(
                    "Requirements file '{rel_path}' referenced by pip install was not found in snapshot."
                ));
            }
        }

        if reqs.is_empty() && loaded_files.is_empty() {
            None
        } else {
            let requirements: Vec<String> = reqs.into_iter().collect();
            let cache_key = compute_pip_cache_key(&py.python_version, &requirements);
            Some(PipPrepSpec {
                python_version: py.python_version.clone(),
                requirements,
                requirements_files: loaded_files,
                cache_key,
            })
        }
    } else {
        None
    };

    let npm = if let Some(node) = node_setup {
        let manifest_dir = detect_npm_manifest_dir(job, node.cache_dependency_path.as_deref())?;
        let manifests = load_npm_manifests(req, &manifest_dir)?;
        let package_json_path = join_rel(&manifest_dir, "package.json");
        let lockfile_path = join_rel(&manifest_dir, "package-lock.json");
        let cache_key = compute_npm_cache_key(&node.node_version, &manifest_dir, &manifests.sha256);
        Some(NpmPrepSpec {
            node_version: node.node_version.clone(),
            manifest_dir,
            package_json_path,
            lockfile_path,
            lockfile_version: manifests.lockfile_version,
            package_count: manifests.package_count,
            cache_key,
        })
    } else {
        None
    };

    Ok(JobDependencyPlan {
        job_id: job.id.clone(),
        pip,
        npm,
    })
}

/// Extracts and validates pip requirement tokens from shell command strings without
/// executing any shell. Rejects unsafe flags, editable installs, local paths, VCS URLs,
/// shell substitutions, and custom index URLs.
#[allow(dead_code)] // Public helper used by unit tests and deferred ISS-17 callers.
pub fn extract_pip_requirements(commands: &[String]) -> Result<Vec<String>, String> {
    Ok(extract_pip_tokens(commands)?.requirements)
}

/// Validates an `npm` `package-lock.json`:
/// - `lockfileVersion` must be `2` or `3`.
/// - `packages` object must exist.
/// - Every non-root, non-link package with `resolved` must use `https://registry.npmjs.org/`.
/// - Every non-root, non-link package with `integrity` (or `resolved`) must provide a
///   valid `sha512-...` integrity digest.
/// Returns `(lockfile_version, package_count)`.
pub fn validate_npm_lockfile(lockfile_json: &str) -> Result<(u64, usize), String> {
    let root: Value = serde_json::from_str(lockfile_json)
        .map_err(|e| format!("Invalid package-lock.json JSON: {e}"))?;
    let obj = root
        .as_object()
        .ok_or_else(|| "package-lock.json root must be a JSON object.".to_owned())?;

    let lockfile_version = obj
        .get("lockfileVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| "package-lock.json is missing numeric lockfileVersion.".to_owned())?;
    if !matches!(lockfile_version, 2 | 3) {
        return Err(format!(
            "Unsupported lockfileVersion {lockfile_version} (expected 2 or 3)."
        ));
    }

    let packages = obj
        .get("packages")
        .and_then(Value::as_object)
        .ok_or_else(|| "package-lock.json is missing a 'packages' object.".to_owned())?;

    let mut package_count = 0usize;
    for (name, entry) in packages {
        if name.is_empty() {
            continue;
        }
        let entry_obj = entry
            .as_object()
            .ok_or_else(|| format!("Lockfile package entry '{name}' must be an object."))?;
        if entry_obj.get("link").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        package_count += 1;

        let resolved = match entry_obj.get("resolved") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return Err(format!(
                    "Package '{name}' 'resolved' field must be a string."
                ));
            }
            None => None,
        };
        let integrity = match entry_obj.get("integrity") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => {
                return Err(format!(
                    "Package '{name}' 'integrity' field must be a string."
                ));
            }
            None => None,
        };
        let bundled = entry_obj.get("inBundle").and_then(Value::as_bool) == Some(true)
            || entry_obj.get("bundled").and_then(Value::as_bool) == Some(true);

        if let Some(url) = resolved {
            if !url.starts_with(NPM_REGISTRY_PREFIX) {
                return Err(format!(
                    "Package '{name}' resolved URL must start with '{NPM_REGISTRY_PREFIX}' (got '{url}')."
                ));
            }
            match integrity {
                Some(digest) if is_valid_sha512_integrity(digest) => {}
                Some(digest) => {
                    return Err(format!(
                        "Package '{name}' has invalid integrity digest (expected sha512-...): '{digest}'."
                    ));
                }
                None => {
                    return Err(format!(
                        "Package '{name}' is missing required sha512 integrity digest."
                    ));
                }
            }
        } else if let Some(digest) = integrity {
            if !is_valid_sha512_integrity(digest) {
                return Err(format!(
                    "Package '{name}' has invalid integrity digest (expected sha512-...): '{digest}'."
                ));
            }
        } else if !bundled {
            return Err(format!(
                "Package '{name}' is missing 'resolved' URL and 'integrity' digest."
            ));
        }
    }

    Ok((lockfile_version, package_count))
}

/// Reads `package.json` and `package-lock.json` strictly read-only from `req` and
/// validates the lockfile against supply-chain invariants.
pub fn load_npm_manifests(
    req: &SnapshotRequest,
    manifest_dir: &str,
) -> Result<NpmManifests, String> {
    let normalized_dir = normalize_manifest_dir(manifest_dir)?;
    let pkg_path = join_rel(&normalized_dir, "package.json");
    let lock_path = join_rel(&normalized_dir, "package-lock.json");

    let pkg_bytes = read_snapshot_file(req, &pkg_path)?;
    let lock_bytes = read_snapshot_file(req, &lock_path)?;

    let package_json = String::from_utf8(pkg_bytes)
        .map_err(|e| format!("'{pkg_path}' is not valid UTF-8: {e}"))?;
    let package_lock_json = String::from_utf8(lock_bytes)
        .map_err(|e| format!("'{lock_path}' is not valid UTF-8: {e}"))?;

    let pkg_val: Value = serde_json::from_str(&package_json)
        .map_err(|e| format!("Invalid JSON in '{pkg_path}': {e}"))?;
    if !pkg_val.is_object() {
        return Err(format!("'{pkg_path}' root must be a JSON object."));
    }

    let (lockfile_version, package_count) = validate_npm_lockfile(&package_lock_json)?;

    let mut hash_input = Vec::with_capacity(package_json.len() + 1 + package_lock_json.len());
    hash_input.extend_from_slice(package_json.as_bytes());
    hash_input.push(0);
    hash_input.extend_from_slice(package_lock_json.as_bytes());
    let sha256 = sha256_hex(&hash_input);

    Ok(NpmManifests {
        manifest_dir: normalized_dir,
        package_json,
        package_lock_json,
        lockfile_version,
        package_count,
        sha256,
    })
}

fn compute_pip_cache_key(python_version: &str, requirements: &[String]) -> String {
    let mut payload = String::new();
    payload.push_str("pip\0");
    payload.push_str(python_version.trim());
    payload.push('\0');
    for req in requirements {
        payload.push_str(req);
        payload.push('\n');
    }
    sha256_hex(payload.as_bytes())
}

fn compute_npm_cache_key(node_version: &str, manifest_dir: &str, manifests_sha256: &str) -> String {
    let mut payload = String::new();
    payload.push_str("npm\0");
    payload.push_str(node_version.trim());
    payload.push('\0');
    payload.push_str(manifest_dir);
    payload.push('\0');
    payload.push_str(manifests_sha256);
    sha256_hex(payload.as_bytes())
}

fn is_valid_sha512_integrity(digest: &str) -> bool {
    let Some(encoded) = digest.strip_prefix("sha512-") else {
        return false;
    };
    encoded.len() == 88
        && encoded.ends_with("==")
        && encoded[..86]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

struct ExtractedPip {
    requirements: Vec<String>,
    requirements_files: Vec<String>,
}

fn extract_pip_tokens(commands: &[String]) -> Result<ExtractedPip, String> {
    let mut reqs = BTreeSet::new();
    let mut files = BTreeSet::new();

    for cmd in commands {
        let joined = join_line_continuations(cmd);
        for segment in split_shell_segments(&joined)? {
            let trimmed = segment.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let tokens = tokenize_shell_words(trimmed)?;
            let Some(pip_args_start) = find_pip_install_args(&tokens) else {
                continue;
            };
            parse_pip_install_args(&tokens[pip_args_start..], &mut reqs, &mut files)?;
        }
    }

    Ok(ExtractedPip {
        requirements: reqs.into_iter().collect(),
        requirements_files: files.into_iter().collect(),
    })
}

fn join_line_continuations(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut lines = input.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if let Some(stripped) = trimmed_end.strip_suffix('\\') {
            if lines.peek().is_some() {
                out.push_str(stripped);
                out.push(' ');
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn split_shell_segments(input: &str) -> Result<Vec<String>, String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    while let Some(ch) = chars.next() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            continue;
        }
        if !in_single && !in_double {
            if ch == '\n' || ch == ';' {
                segments.push(std::mem::take(&mut current));
                continue;
            }
            if ch == '&' && chars.peek() == Some(&'&') {
                chars.next();
                segments.push(std::mem::take(&mut current));
                continue;
            }
            if ch == '|' {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                segments.push(std::mem::take(&mut current));
                continue;
            }
        }
        current.push(ch);
    }

    if in_single || in_double {
        return Err("Unclosed quote in command while parsing dependencies.".to_owned());
    }
    segments.push(current);
    Ok(segments)
}

fn tokenize_shell_words(segment: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' && !in_single {
            if let Some(next) = chars.next() {
                current.push(next);
                in_word = true;
            }
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            in_word = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            in_word = true;
            continue;
        }
        if !in_single && !in_double {
            if ch == '#' && !in_word {
                break;
            }
            if ch.is_whitespace() {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
                continue;
            }
        }
        current.push(ch);
        in_word = true;
    }

    if in_single || in_double {
        return Err("Unclosed quote in command token.".to_owned());
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

fn token_basename(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

fn is_python_executable(token: &str) -> bool {
    let base = token_basename(token);
    if base == "python" || base == "python3" {
        return true;
    }
    if let Some(rest) = base.strip_prefix("python3.") {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_pip_executable(token: &str) -> bool {
    let base = token_basename(token);
    base == "pip" || base == "pip3"
}

fn find_pip_install_args(tokens: &[String]) -> Option<usize> {
    if tokens.len() >= 2 && is_pip_executable(&tokens[0]) && tokens[1] == "install" {
        return Some(2);
    }
    if tokens.len() >= 4
        && is_python_executable(&tokens[0])
        && tokens[1] == "-m"
        && is_pip_executable(&tokens[2])
        && tokens[3] == "install"
    {
        return Some(4);
    }
    None
}

fn parse_pip_install_args(
    args: &[String],
    reqs: &mut BTreeSet<String>,
    files: &mut BTreeSet<String>,
) -> Result<(), String> {
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        check_no_shell_substitution(tok)?;

        match tok.as_str() {
            "-e" | "--editable" => {
                return Err(format!("Unsafe pip flag rejected: '{tok}'."));
            }
            "-i" | "--index-url" | "--extra-index-url" | "-f" | "--find-links"
            | "--trusted-host" | "--install-option" | "--global-option" => {
                return Err(format!(
                    "Disallowed custom pip index/option rejected: '{tok}'."
                ));
            }
            "-r" | "--requirement" => {
                let next = args.get(i + 1).ok_or_else(|| {
                    format!("pip flag '{tok}' requires a requirements file path.")
                })?;
                check_no_shell_substitution(next)?;
                let normalized = validate_relative_path(next)?;
                files.insert(normalized);
                i += 2;
                continue;
            }
            "--upgrade"
            | "-U"
            | "--no-cache-dir"
            | "--quiet"
            | "-q"
            | "--disable-pip-version-check"
            | "--no-input"
            | "--require-hashes"
            | "--break-system-packages"
            | "--no-deps"
            | "--prefer-binary" => {
                i += 1;
                continue;
            }
            "--only-binary" | "--no-binary" | "--upgrade-strategy" => {
                i += 2;
                continue;
            }
            _ => {}
        }

        if tok.starts_with("--index-url=")
            || tok.starts_with("--extra-index-url=")
            || tok.starts_with("--find-links=")
            || tok.starts_with("--trusted-host=")
            || tok.starts_with("--editable=")
            || tok.starts_with("--install-option=")
            || tok.starts_with("--global-option=")
        {
            return Err(format!("Disallowed pip option rejected: '{tok}'."));
        }
        if let Some(path) = tok.strip_prefix("--requirement=") {
            check_no_shell_substitution(path)?;
            let normalized = validate_relative_path(path)?;
            files.insert(normalized);
            i += 1;
            continue;
        }
        if tok.starts_with('-') {
            return Err(format!("Unsupported or unsafe pip flag rejected: '{tok}'."));
        }

        let validated = validate_pip_requirement(tok)?;
        reqs.insert(validated);
        i += 1;
    }
    Ok(())
}

fn parse_requirements_file(content: &str, file_path: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let without_comment = raw_line.split('#').next().unwrap_or("").trim();
        if without_comment.is_empty() {
            continue;
        }
        if without_comment.starts_with('-') {
            return Err(format!(
                "Disallowed option in requirements file '{file_path}' line {}: '{without_comment}'.",
                idx + 1
            ));
        }
        out.push(validate_pip_requirement(without_comment)?);
    }
    Ok(out)
}

fn check_no_shell_substitution(token: &str) -> Result<(), String> {
    if token.contains("$(") || token.contains('`') || token.contains('\0') {
        return Err(format!(
            "Unsafe shell substitution or NUL character rejected in pip token: '{token}'."
        ));
    }
    Ok(())
}

fn validate_pip_requirement(raw: &str) -> Result<String, String> {
    let tok = raw.trim();
    if tok.is_empty() {
        return Err("Empty pip requirement rejected.".to_owned());
    }
    check_no_shell_substitution(tok)?;

    if tok.starts_with('-') {
        return Err(format!("Unsafe pip requirement rejected: '{tok}'."));
    }
    if tok.starts_with('/')
        || tok.starts_with("./")
        || tok.starts_with("../")
        || tok.starts_with('~')
        || tok.starts_with('.')
        || tok.contains('\\')
    {
        return Err(format!("Local path pip requirement rejected: '{tok}'."));
    }
    let lower = tok.to_ascii_lowercase();
    if lower.contains("://")
        || lower.starts_with("git+")
        || lower.starts_with("hg+")
        || lower.starts_with("svn+")
        || lower.starts_with("bzr+")
        || lower.starts_with("file:")
        || tok.contains(" @ ")
        || tok.contains('@')
    {
        return Err(format!("VCS or URL pip requirement rejected: '{tok}'."));
    }
    if tok.contains('/') {
        return Err(format!("Path-like pip requirement rejected: '{tok}'."));
    }
    if !tok.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'.' | b'_' | b'-' | b'[' | b']' | b',' | b'=' | b'<' | b'>' | b'!' | b'~'
            )
    }) {
        return Err(format!(
            "Pip requirement contains disallowed characters: '{tok}'."
        ));
    }
    if !tok
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return Err(format!(
            "Pip requirement must start with an alphanumeric package name: '{tok}'."
        ));
    }
    Ok(tok.to_owned())
}

fn detect_npm_manifest_dir(
    job: &JobPlan,
    cache_dependency_path: Option<&str>,
) -> Result<String, String> {
    if let Some(dep_path) = cache_dependency_path {
        let trimmed = dep_path.trim();
        if !trimmed.is_empty() && !trimmed.contains('\n') && !trimmed.contains('*') {
            if let Some(parent) = trimmed
                .strip_suffix("/package-lock.json")
                .or_else(|| trimmed.strip_suffix("/package.json"))
            {
                return normalize_manifest_dir(parent);
            }
            if trimmed == "package-lock.json" || trimmed == "package.json" {
                return Ok(String::new());
            }
            return normalize_manifest_dir(trimmed);
        }
    }

    for step in &job.steps {
        let StepKind::Run(run) = &step.kind else {
            continue;
        };
        let joined = join_line_continuations(&run.command);
        let Ok(segments) = split_shell_segments(&joined) else {
            continue;
        };
        for seg in segments {
            let Ok(tokens) = tokenize_shell_words(seg.trim()) else {
                continue;
            };
            if tokens.first().is_some_and(|t| token_basename(t) == "npm") {
                for pair in tokens.windows(2) {
                    if pair[0] == "--prefix" || pair[0] == "-C" {
                        return normalize_manifest_dir(&pair[1]);
                    }
                }
                for tok in &tokens[1..] {
                    if let Some(prefix) = tok.strip_prefix("--prefix=") {
                        return normalize_manifest_dir(prefix);
                    }
                }
                if !run.working_directory.is_empty() && run.working_directory != "." {
                    return normalize_manifest_dir(&run.working_directory);
                }
            }
        }
    }

    Ok(String::new())
}

fn normalize_manifest_dir(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    validate_relative_path(trimmed)
}

fn validate_relative_path(path: &str) -> Result<String, String> {
    let trimmed = path.trim();
    let stripped = trimmed.strip_prefix("./").unwrap_or(trimmed);
    validate_workflow_path(stripped)
}

fn join_rel(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_owned()
    } else {
        format!("{dir}/{file}")
    }
}

pub(crate) fn read_snapshot_file(req: &SnapshotRequest, rel_path: &str) -> Result<Vec<u8>, String> {
    let rel_path = validate_workflow_path(rel_path)?;
    match req {
        SnapshotRequest::GitCommit {
            repo_path,
            revision,
            ..
        } => read_git_file(repo_path, revision, &rel_path),
        SnapshotRequest::Archive { archive_path, .. } => read_archive_file(archive_path, &rel_path),
        SnapshotRequest::File { path } => read_local_repo_file(path, &rel_path),
    }
}

fn git_read_only_command(repo_path: &str) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo_path)
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    cmd
}

fn read_git_file(repo_path: &str, revision: &str, rel_path: &str) -> Result<Vec<u8>, String> {
    if repo_path.is_empty() || repo_path.contains('\0') {
        return Err("Invalid repository path.".to_owned());
    }
    let revision = validate_revision(revision)?;

    let commit_expr = format!("{revision}^{{commit}}");
    let rev_out = git_read_only_command(repo_path)
        .args(["rev-parse", "--verify", "--end-of-options", &commit_expr])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to invoke git rev-parse: {e}"))?;
    if !rev_out.status.success() {
        return Err(format!(
            "git rev-parse failed for '{revision}': {}",
            String::from_utf8_lossy(&rev_out.stderr).trim()
        ));
    }
    let commit_sha = String::from_utf8(rev_out.stdout)
        .map_err(|e| format!("git rev-parse output was not valid UTF-8: {e}"))?
        .trim()
        .to_owned();

    let object_spec = format!("{commit_sha}:{rel_path}");
    let type_out = git_read_only_command(repo_path)
        .args(["cat-file", "-t", &object_spec])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to invoke git cat-file -t: {e}"))?;
    if !type_out.status.success() {
        return Err(format!(
            "File '{rel_path}' not found at commit {commit_sha}."
        ));
    }
    if String::from_utf8_lossy(&type_out.stdout).trim() != "blob" {
        return Err(format!(
            "Path '{rel_path}' at commit {commit_sha} is not a regular file."
        ));
    }

    let size_out = git_read_only_command(repo_path)
        .args(["cat-file", "-s", &object_spec])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to invoke git cat-file -s: {e}"))?;
    if !size_out.status.success() {
        return Err(format!("Failed to inspect size of '{rel_path}' in git."));
    }
    let size: u64 = String::from_utf8_lossy(&size_out.stdout)
        .trim()
        .parse()
        .map_err(|e| format!("Invalid git blob size for '{rel_path}': {e}"))?;
    if size > MAX_MANIFEST_BYTES {
        return Err(format!(
            "File '{rel_path}' ({size} bytes) exceeds the {MAX_MANIFEST_BYTES} byte limit."
        ));
    }

    let mut child = git_read_only_command(repo_path)
        .args(["cat-file", "blob", &object_spec])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to invoke git cat-file blob: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture git stdout.".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture git stderr.".to_owned())?;

    let mut bytes = Vec::new();
    let read_res = stdout
        .by_ref()
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes);
    let too_large = bytes.len() as u64 > MAX_MANIFEST_BYTES;
    if too_large {
        let _ = child.kill();
    }
    let mut err_bytes = Vec::new();
    let _ = stderr.take(8192).read_to_end(&mut err_bytes);
    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for git cat-file blob: {e}"))?;
    read_res.map_err(|e| format!("Failed reading git blob '{rel_path}': {e}"))?;
    if too_large {
        return Err(format!(
            "File '{rel_path}' exceeds the {MAX_MANIFEST_BYTES} byte limit."
        ));
    }
    if !status.success() {
        return Err(format!(
            "git cat-file blob '{rel_path}' failed: {}",
            String::from_utf8_lossy(&err_bytes).trim()
        ));
    }
    Ok(bytes)
}

fn normalize_tar_entry_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => {
                let text = segment.to_str()?;
                if text.is_empty() || text.contains('\0') || text.contains('\\') {
                    return None;
                }
                parts.push(text);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn read_archive_file(archive_path: &str, rel_path: &str) -> Result<Vec<u8>, String> {
    if archive_path.is_empty() || archive_path.contains('\0') {
        return Err("Invalid archive path.".to_owned());
    }
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed to open archive '{archive_path}': {e}"))?;
    let mut archive = tar::Archive::new(GzDecoder::new(file).take(MAX_ARCHIVE_EXPANDED_BYTES));

    let mut common_prefix: Option<Option<String>> = None;
    let mut exact_match: Option<Vec<u8>> = None;
    let mut prefixed_matches: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    for entry in archive
        .entries()
        .map_err(|e| format!("Failed to read archive '{archive_path}': {e}"))?
    {
        let mut entry =
            entry.map_err(|e| format!("Failed to read entry in archive '{archive_path}': {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let entry_path = entry
            .path()
            .map_err(|e| format!("Failed to read entry path in archive '{archive_path}': {e}"))?;
        let Some(norm) = normalize_tar_entry_path(&entry_path) else {
            common_prefix = Some(None);
            continue;
        };

        let first_dir = norm.split_once('/').map(|(first, _)| first);
        common_prefix = match (&common_prefix, first_dir) {
            (None, Some(first)) => Some(Some(first.to_owned())),
            (None, None) => Some(None),
            (Some(Some(existing)), Some(first)) if existing == first => {
                Some(Some(existing.clone()))
            }
            _ => Some(None),
        };

        if norm == rel_path {
            exact_match = Some(read_capped_entry(&mut entry, rel_path)?);
        } else if let Some((prefix, rest)) = norm.split_once('/') {
            if rest == rel_path && exact_match.is_none() {
                if matches!(&common_prefix, Some(Some(existing)) if existing == prefix) {
                    prefixed_matches
                        .insert(prefix.to_owned(), read_capped_entry(&mut entry, rel_path)?);
                }
            }
        }
    }

    let mut stream = archive.into_inner();
    std::io::copy(&mut stream, &mut std::io::sink())
        .map_err(|e| format!("Failed to finish reading archive '{archive_path}': {e}"))?;
    if stream.limit() == 0 {
        return Err(format!(
            "Archive reaches the {MAX_ARCHIVE_EXPANDED_BYTES} byte expanded size limit."
        ));
    }

    if let Some(bytes) = exact_match {
        return Ok(bytes);
    }
    if let Some(Some(prefix)) = common_prefix {
        if let Some(bytes) = prefixed_matches.remove(&prefix) {
            return Ok(bytes);
        }
    }
    Err(format!(
        "File '{rel_path}' not found in archive '{archive_path}'."
    ))
}

fn read_capped_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    rel_path: &str,
) -> Result<Vec<u8>, String> {
    if entry.size() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "File '{rel_path}' ({} bytes) exceeds the {MAX_MANIFEST_BYTES} byte limit.",
            entry.size()
        ));
    }
    let mut bytes = Vec::new();
    entry
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed reading '{rel_path}' from archive: {e}"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "File '{rel_path}' exceeds the {MAX_MANIFEST_BYTES} byte limit."
        ));
    }
    Ok(bytes)
}

fn read_local_repo_file(workflow_file_path: &str, rel_path: &str) -> Result<Vec<u8>, String> {
    let wf_path = Path::new(workflow_file_path);
    let base_dir = infer_repo_root_from_workflow_file(wf_path);
    let base_canon = std::fs::canonicalize(base_dir).map_err(|e| {
        format!(
            "Failed to resolve base directory '{}': {e}",
            base_dir.display()
        )
    })?;
    let target = base_canon.join(rel_path);
    let target_canon = std::fs::canonicalize(&target).map_err(|e| {
        format!(
            "File '{rel_path}' not found under '{}': {e}",
            base_canon.display()
        )
    })?;
    if !target_canon.starts_with(&base_canon) {
        return Err(format!(
            "Path '{rel_path}' escapes repository base directory."
        ));
    }
    let mut file =
        File::open(&target_canon).map_err(|e| format!("Failed to open '{rel_path}': {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed to inspect '{rel_path}': {e}"))?;
    if !meta.is_file() {
        return Err(format!("Path '{rel_path}' is not a regular file."));
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "File '{rel_path}' ({} bytes) exceeds the {MAX_MANIFEST_BYTES} byte limit.",
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed reading '{rel_path}': {e}"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "File '{rel_path}' exceeds the {MAX_MANIFEST_BYTES} byte limit."
        ));
    }
    Ok(bytes)
}

fn infer_repo_root_from_workflow_file(wf_path: &Path) -> &Path {
    if let Some(workflows_dir) = wf_path.parent() {
        if workflows_dir.file_name().and_then(|n| n.to_str()) == Some("workflows") {
            if let Some(github_dir) = workflows_dir.parent() {
                if github_dir.file_name().and_then(|n| n.to_str()) == Some(".github") {
                    if let Some(root) = github_dir.parent() {
                        if !root.as_os_str().is_empty() {
                            return root;
                        }
                        return Path::new(".");
                    }
                }
            }
        }
        if !workflows_dir.as_os_str().is_empty() {
            return workflows_dir;
        }
    }
    Path::new(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{plan_workflow_yaml, WorkflowSource};
    use flate2::{write::GzEncoder, Compression};
    use std::fs;
    use tempfile::tempdir;

    fn sample_lock_v3() -> &'static str {
        r#"{
  "name": "sample",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": { "name": "sample", "version": "1.0.0" },
    "node_modules/tiny": {
      "version": "1.2.3",
      "resolved": "https://registry.npmjs.org/tiny/-/tiny-1.2.3.tgz",
      "integrity": "sha512-6FlzubTLZG3J2a/NVCAleEhjzq5oxgHyaCU9yYXvcLsvoVaHJq/s5xXI6/XXP6tz7R9xAOtHnSO/tXtF3WRTlA=="
    }
  }
}"#
    }

    fn sample_lock_v2() -> &'static str {
        r#"{
  "name": "sample-v2",
  "lockfileVersion": 2,
  "packages": {
    "": { "name": "sample-v2" },
    "node_modules/alpha": {
      "version": "2.0.0",
      "resolved": "https://registry.npmjs.org/alpha/-/alpha-2.0.0.tgz",
      "integrity": "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
    }
  }
}"#
    }

    fn build_tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn validates_npm_lockfile_v2_and_v3_and_rejects_bad_entries() {
        assert_eq!(validate_npm_lockfile(sample_lock_v3()).unwrap(), (3, 1));
        assert_eq!(validate_npm_lockfile(sample_lock_v2()).unwrap(), (2, 1));

        // Wrong lockfileVersion
        let bad_ver = r#"{"lockfileVersion": 1, "packages": {}}"#;
        assert!(validate_npm_lockfile(bad_ver).is_err());

        // Missing packages object
        let no_pkgs = r#"{"lockfileVersion": 3}"#;
        assert!(validate_npm_lockfile(no_pkgs).is_err());

        // Non-npmjs resolved URL
        let bad_host = r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/evil": {
      "resolved": "https://evil.example/evil-1.0.0.tgz",
      "integrity": "sha512-abc=="
    }
  }
}"#;
        assert!(validate_npm_lockfile(bad_host).is_err());

        // Weak SHA-1 integrity instead of SHA-512
        let bad_integrity = r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/weak": {
      "resolved": "https://registry.npmjs.org/weak/-/weak-1.0.0.tgz",
      "integrity": "sha1-deadbeef"
    }
  }
}"#;
        assert!(validate_npm_lockfile(bad_integrity).is_err());

        // Missing integrity
        let missing_integrity = r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/nohash": {
      "resolved": "https://registry.npmjs.org/nohash/-/nohash-1.0.0.tgz"
    }
  }
}"#;
        assert!(validate_npm_lockfile(missing_integrity).is_err());

        // Malformed sha512 integrity (short / missing padding)
        let short_integrity = r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/short": {
      "resolved": "https://registry.npmjs.org/short/-/short-1.0.0.tgz",
      "integrity": "sha512-invalid"
    }
  }
}"#;
        assert!(validate_npm_lockfile(short_integrity).is_err());

        // Non-string integrity
        let non_string_integrity = r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/badtype": {
      "resolved": "https://registry.npmjs.org/badtype/-/badtype-1.0.0.tgz",
      "integrity": 12345
    }
  }
}"#;
        assert!(validate_npm_lockfile(non_string_integrity).is_err());

        // Non-string resolved
        let non_string_resolved = r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/badresolved": {
      "resolved": true,
      "integrity": "sha512-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=="
    }
  }
}"#;
        assert!(validate_npm_lockfile(non_string_resolved).is_err());
    }

    #[test]
    fn extracts_pip_requirements_and_rejects_unsafe_specs() {
        let cmds = vec![
            "python -m pip install --upgrade --no-cache-dir requests==2.32.3 \\\n  ruff==0.6.9"
                .to_owned(),
            "python3 -m pip install pytest==8.3.2 && echo done".to_owned(),
            "pip install \"mkdocs-material==9.5.3\"".to_owned(),
        ];
        let reqs = extract_pip_requirements(&cmds).unwrap();
        assert_eq!(
            reqs,
            vec![
                "mkdocs-material==9.5.3",
                "pytest==8.3.2",
                "requests==2.32.3",
                "ruff==0.6.9",
            ]
        );

        let unsafe_cases = [
            "pip install -e .",
            "pip install --editable ./pkg",
            "pip install ./local.whl",
            "pip install ../other",
            "pip install /abs/path.whl",
            "pip install git+https://example.com/repo.git",
            "pip install https://example.com/pkg.whl",
            "pip install foo@https://example.com/foo.whl",
            "pip install $(whoami)",
            "pip install `id`",
            "pip install --index-url https://evil.example/simple foo==1.0",
            "pip install --extra-index-url=https://evil.example/simple foo==1.0",
            "pip install -i https://evil.example/simple foo==1.0",
        ];
        for bad in unsafe_cases {
            assert!(
                extract_pip_requirements(&[bad.to_owned()]).is_err(),
                "expected rejection for: {bad}"
            );
        }
    }

    #[test]
    fn loads_npm_manifests_from_git_archive_and_local_file() {
        let dir = tempdir().unwrap();
        let pkg = r#"{"name":"demo","version":"1.0.0"}"#;
        let lock = sample_lock_v3();

        // 1. Archive with top-level prefix
        let tar_bytes = build_tar_gz(&[
            ("owner-demo-123/site/package.json", pkg.as_bytes()),
            ("owner-demo-123/site/package-lock.json", lock.as_bytes()),
        ]);
        let archive_path = dir.path().join("snap.tar.gz");
        fs::write(&archive_path, tar_bytes).unwrap();
        let arch_req = SnapshotRequest::Archive {
            archive_path: archive_path.to_string_lossy().into_owned(),
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let from_arch = load_npm_manifests(&arch_req, "site").unwrap();
        assert_eq!(from_arch.lockfile_version, 3);
        assert_eq!(from_arch.package_count, 1);

        // 2. Git commit (ignoring dirty worktree)
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join("site")).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join("site/package.json"), pkg).unwrap();
        fs::write(repo.join("site/package-lock.json"), lock).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);
        let head = run_git(&repo, &["rev-parse", "HEAD"]);
        fs::write(repo.join("site/package-lock.json"), "{broken").unwrap();

        let git_req = SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: head,
            workflow_path: ".github/workflows/ci.yml".to_owned(),
        };
        let from_git = load_npm_manifests(&git_req, "site").unwrap();
        assert_eq!(from_git.sha256, from_arch.sha256);

        // 3. Local file under <root>/.github/workflows/ci.yml
        let local_root = dir.path().join("local");
        fs::create_dir_all(local_root.join(".github/workflows")).unwrap();
        fs::create_dir_all(local_root.join("site")).unwrap();
        let wf = local_root.join(".github/workflows/ci.yml");
        fs::write(&wf, "name: CI\n").unwrap();
        fs::write(local_root.join("site/package.json"), pkg).unwrap();
        fs::write(local_root.join("site/package-lock.json"), lock).unwrap();

        let file_req = SnapshotRequest::File {
            path: wf.to_string_lossy().into_owned(),
        };
        let from_file = load_npm_manifests(&file_req, "site").unwrap();
        assert_eq!(from_file.sha256, from_arch.sha256);
    }

    #[test]
    fn extract_job_dependencies_handles_pip_and_npm_jobs() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
        fs::create_dir_all(dir.path().join("web")).unwrap();
        fs::write(dir.path().join("web/package.json"), r#"{"name":"web"}"#).unwrap();
        fs::write(dir.path().join("web/package-lock.json"), sample_lock_v3()).unwrap();
        fs::write(
            dir.path().join("requirements.txt"),
            "# comment\npytest==8.3.2\n",
        )
        .unwrap();

        let yaml = r#"
name: CI
on: push
jobs:
  py:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: "3.12"
      - run: python -m pip install -r requirements.txt ruff==0.6.9
  web:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-node@v4
        with:
          node-version: "24"
          cache-dependency-path: web/package-lock.json
      - run: npm --prefix web ci
"#;
        let wf = dir.path().join(".github/workflows/ci.yml");
        fs::write(&wf, yaml).unwrap();
        let req = SnapshotRequest::File {
            path: wf.to_string_lossy().into_owned(),
        };
        let plan = plan_workflow_yaml(
            WorkflowSource::File {
                path: wf.to_string_lossy().into_owned(),
            },
            yaml,
        );
        assert_eq!(plan.jobs.len(), 2);

        let py_deps = extract_job_dependencies(&plan.jobs[0], &req).unwrap();
        let pip = py_deps.pip.unwrap();
        assert_eq!(pip.python_version, "3.12");
        assert_eq!(pip.requirements, vec!["pytest==8.3.2", "ruff==0.6.9"]);
        assert_eq!(pip.requirements_files, vec!["requirements.txt"]);
        assert_eq!(pip.cache_key.len(), 64);
        assert!(py_deps.npm.is_none());

        let web_deps = extract_job_dependencies(&plan.jobs[1], &req).unwrap();
        let npm = web_deps.npm.unwrap();
        assert_eq!(npm.node_version, "24");
        assert_eq!(npm.manifest_dir, "web");
        assert_eq!(npm.lockfile_version, 3);
        assert_eq!(npm.package_count, 1);
        assert_eq!(npm.cache_key.len(), 64);
        assert!(web_deps.pip.is_none());
    }
}
