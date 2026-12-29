//! Strictly read-only workflow snapshot loader for pinned git commits,
//! `.tar.gz` archives (inspected in memory with zero extraction), and local files.

use super::{sha256_hex, WorkflowSource};
use flate2::read::GzDecoder;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use std::process::{Command, Stdio};

pub const DEFAULT_WORKFLOW_PATH: &str = ".github/workflows/ci.yml";
pub const MAX_WORKFLOW_BYTES: u64 = 1 << 20;
pub const MAX_ARCHIVE_EXPANDED_BYTES: u64 = 512 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotRequest {
    GitCommit {
        repo_path: String,
        revision: String,
        workflow_path: String,
    },
    Archive {
        archive_path: String,
        workflow_path: String,
    },
    File {
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedWorkflow {
    pub source: WorkflowSource,
    pub content: String,
    pub sha256: String,
}

pub fn load_workflow(req: &SnapshotRequest) -> Result<LoadedWorkflow, String> {
    match req {
        SnapshotRequest::GitCommit {
            repo_path,
            revision,
            workflow_path,
        } => load_from_git(repo_path, revision, workflow_path),
        SnapshotRequest::Archive {
            archive_path,
            workflow_path,
        } => load_from_archive(archive_path, workflow_path),
        SnapshotRequest::File { path } => load_from_file(path),
    }
}

pub fn validate_workflow_path(path: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("Workflow path must not be empty.".into());
    }
    if path.starts_with('-') {
        return Err(format!("Workflow path must not start with '-': {path}"));
    }
    if path.starts_with('/') {
        return Err(format!("Workflow path must be relative: {path}"));
    }
    if path.contains('\0') || path.contains('\\') || path.contains('\r') || path.contains('\n') {
        return Err(format!(
            "Workflow path contains disallowed characters: {path}"
        ));
    }
    for segment in path.split('/') {
        if segment.is_empty() {
            return Err(format!(
                "Workflow path must not contain empty segments: {path}"
            ));
        }
        if segment == "." || segment == ".." {
            return Err(format!(
                "Workflow path must not contain '.' or '..' segments: {path}"
            ));
        }
    }
    Ok(path.to_owned())
}

pub fn validate_revision(revision: &str) -> Result<&str, String> {
    if revision.is_empty() {
        return Err("Git revision must not be empty.".into());
    }
    if revision.starts_with('-') {
        return Err(format!("Git revision must not start with '-': {revision}"));
    }
    if revision.contains('\0') || revision.chars().any(char::is_whitespace) {
        return Err(format!(
            "Git revision contains disallowed characters: {revision}"
        ));
    }
    Ok(revision)
}

fn validate_local_path(path: &str, label: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err(format!("{label} must not be empty."));
    }
    if path.contains('\0') {
        return Err(format!("{label} must not contain NUL bytes."));
    }
    Ok(())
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

fn run_git_capture(repo_path: &str, args: &[&str], context: &str) -> Result<String, String> {
    let output = git_read_only_command(repo_path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("Failed to invoke git ({context}): {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            return Err(format!(
                "git {context} failed with status {}",
                output.status
            ));
        }
        return Err(format!("git {context} failed: {detail}"));
    }
    String::from_utf8(output.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|e| format!("git {context} output was not valid UTF-8: {e}"))
}

fn read_git_blob(repo_path: &str, object_spec: &str) -> Result<Vec<u8>, String> {
    let mut child = git_read_only_command(repo_path)
        .args(["cat-file", "blob", object_spec])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to invoke git (cat-file blob): {e}"))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to capture git stdout.".to_owned())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Failed to capture git stderr.".to_owned())?;

    let mut bytes = Vec::new();
    let read_result = stdout
        .by_ref()
        .take(MAX_WORKFLOW_BYTES + 1)
        .read_to_end(&mut bytes);
    let too_large = bytes.len() as u64 > MAX_WORKFLOW_BYTES;
    if too_large {
        let _ = child.kill();
    }
    let mut err_bytes = Vec::new();
    let _ = stderr.take(8192).read_to_end(&mut err_bytes);
    let status = child
        .wait()
        .map_err(|e| format!("Failed waiting for git cat-file blob: {e}"))?;

    read_result.map_err(|e| format!("Failed reading git blob {object_spec}: {e}"))?;
    if too_large {
        return Err(format!(
            "Workflow file exceeds the {} byte limit.",
            MAX_WORKFLOW_BYTES
        ));
    }
    if !status.success() {
        let detail = String::from_utf8_lossy(&err_bytes);
        let detail = detail.trim();
        if detail.is_empty() {
            return Err(format!(
                "git cat-file blob {object_spec} failed with status {status}"
            ));
        }
        return Err(format!("git cat-file blob {object_spec} failed: {detail}"));
    }
    Ok(bytes)
}

fn resolve_git_commit_sha(repo_path: &str, revision: &str) -> Result<String, String> {
    validate_local_path(repo_path, "Repository path")?;
    let revision = validate_revision(revision)?;

    let commit_expr = format!("{revision}^{{commit}}");
    let commit_sha = run_git_capture(
        repo_path,
        &["rev-parse", "--verify", "--end-of-options", &commit_expr],
        "rev-parse",
    )?;
    if commit_sha.is_empty()
        || !matches!(commit_sha.len(), 40 | 64)
        || !commit_sha.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(format!(
            "Resolved git commit SHA is invalid for revision '{revision}': {commit_sha}"
        ));
    }
    Ok(commit_sha)
}

fn load_from_git(
    repo_path: &str,
    revision: &str,
    workflow_path: &str,
) -> Result<LoadedWorkflow, String> {
    let workflow_path = validate_workflow_path(workflow_path)?;
    let commit_sha = resolve_git_commit_sha(repo_path, revision)?;

    let object_spec = format!("{commit_sha}:{workflow_path}");
    let object_type = run_git_capture(repo_path, &["cat-file", "-t", &object_spec], "cat-file -t")?;
    if object_type != "blob" {
        return Err(format!(
            "Workflow path '{workflow_path}' at {commit_sha} is not a regular file (found {object_type})."
        ));
    }

    let size_str = run_git_capture(repo_path, &["cat-file", "-s", &object_spec], "cat-file -s")?;
    let size: u64 = size_str
        .parse()
        .map_err(|e| format!("Failed to parse git blob size '{size_str}': {e}"))?;
    if size > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{workflow_path}' ({size} bytes) exceeds the {MAX_WORKFLOW_BYTES} byte limit."
        ));
    }

    let bytes = read_git_blob(repo_path, &object_spec)?;
    finalize_loaded(
        WorkflowSource::GitSnapshot {
            repo_path: repo_path.to_owned(),
            revision: commit_sha,
            workflow_path,
        },
        bytes,
    )
}

fn load_from_archive(archive_path: &str, workflow_path: &str) -> Result<LoadedWorkflow, String> {
    validate_local_path(archive_path, "Archive path")?;
    let workflow_path = validate_workflow_path(workflow_path)?;
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed to open archive '{archive_path}': {e}"))?;
    load_workflow_from_tar_gz(file, archive_path, &workflow_path)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveInspection {
    pub has_priism_script: bool,
    pub workflow_paths: Vec<String>,
}

/// Inspect a `.tar.gz` source archive in a single pass, enforcing `MAX_ARCHIVE_EXPANDED_BYTES`.
///
/// Handles both GitHub's single top-level `<owner>-<repo>-<sha>/` prefix and unprefixed archives.
/// Detects root-level `priism-actions.sh` and collects sorted, validated
/// `.github/workflows/*.{yml,yaml}` entries (direct children only).
pub fn inspect_archive(archive: &Path) -> Result<ArchiveInspection, String> {
    let fail = |e: std::io::Error| format!("Failed to read the source archive: {e}");
    let file = File::open(archive).map_err(fail)?;
    inspect_archive_reader(file, MAX_ARCHIVE_EXPANDED_BYTES)
}

fn inspect_archive_reader(input: impl Read, max_bytes: u64) -> Result<ArchiveInspection, String> {
    let fail = |e: std::io::Error| format!("Failed to read the source archive: {e}");
    let mut tar = tar::Archive::new(GzDecoder::new(input).take(max_bytes));
    let mut common_prefix: Option<Option<String>> = None;
    let mut direct_has_script = false;
    let mut prefixed_scripts: Vec<String> = Vec::new();
    let mut direct_workflows = std::collections::BTreeSet::new();
    let mut prefixed_workflows: Vec<(String, String)> = Vec::new();

    let mut tar_err: Option<String> = None;
    match tar.entries() {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(e) => {
                        tar_err = Some(fail(e));
                        break;
                    }
                };
                if !entry.header().entry_type().is_file() {
                    continue;
                }
                let entry_path = match entry.path() {
                    Ok(path) => path,
                    Err(e) => {
                        tar_err = Some(fail(e));
                        break;
                    }
                };
                let Some(rel_path) = normalize_tar_entry_path(&entry_path) else {
                    common_prefix = Some(None);
                    continue;
                };

                let first_dir = rel_path.split_once('/').map(|(first, _)| first);
                common_prefix = match (&common_prefix, first_dir) {
                    (None, Some(first)) => Some(Some(first.to_owned())),
                    (None, None) => Some(None),
                    (Some(Some(existing)), Some(first)) if existing == first => {
                        Some(Some(existing.clone()))
                    }
                    _ => Some(None),
                };

                if rel_path == "priism-actions.sh" {
                    direct_has_script = true;
                } else if is_direct_workflow_file(&rel_path) {
                    direct_workflows.insert(validate_workflow_path(&rel_path)?);
                } else if let Some((prefix, rest)) = rel_path.split_once('/') {
                    if rest == "priism-actions.sh" {
                        prefixed_scripts.push(prefix.to_owned());
                    } else if is_direct_workflow_file(rest) {
                        prefixed_workflows.push((prefix.to_owned(), validate_workflow_path(rest)?));
                    }
                }
            }
        }
        Err(e) => tar_err = Some(fail(e)),
    }

    let mut stream = tar.into_inner();
    if tar_err.is_none() {
        if let Err(e) = std::io::copy(&mut stream, &mut std::io::sink()) {
            tar_err = Some(fail(e));
        }
    }
    if stream.limit() == 0 {
        return Err(format!(
            "Archive reaches the {max_bytes} byte expanded size limit."
        ));
    }
    if let Some(e) = tar_err {
        return Err(e);
    }

    let has_priism_script;
    let workflow_paths = if let Some(Some(prefix)) = common_prefix {
        has_priism_script =
            direct_has_script || prefixed_scripts.iter().any(|p| p == &prefix);
        let mut set = direct_workflows;
        for (p, wf) in prefixed_workflows {
            if p == prefix {
                set.insert(wf);
            }
        }
        set.into_iter().collect()
    } else {
        has_priism_script = direct_has_script;
        direct_workflows.into_iter().collect()
    };

    Ok(ArchiveInspection {
        has_priism_script,
        workflow_paths,
    })
}

fn is_direct_workflow_file(path: &str) -> bool {
    path.strip_prefix(".github/workflows/").is_some_and(|name| {
        !name.contains('/') && (name.ends_with(".yml") || name.ends_with(".yaml"))
    })
}

/// Validates that `path` is a safe relative path directly inside `.github/workflows/`
/// ending in `.yml` or `.yaml`.
pub fn validate_direct_workflow_path(path: &str) -> Result<String, String> {
    let normalized = validate_workflow_path(path)?;
    if !is_direct_workflow_file(&normalized) {
        return Err(format!(
            "Workflow path '{path}' must be a direct .yml or .yaml file inside .github/workflows/."
        ));
    }
    Ok(normalized)
}

/// Every workflow file in a GitHub source archive, in name order.
pub fn archive_workflow_paths(archive: &Path) -> Result<Vec<String>, String> {
    inspect_archive(archive).map(|inspection| inspection.workflow_paths)
}

/// Lists direct `.yml`/`.yaml` workflow files in `.github/workflows/` at a pinned git revision.
/// Returns sorted, validated paths; missing `.github/workflows` returns `Ok(vec![])`.
pub fn git_workflow_paths(repo_path: &str, revision: &str) -> Result<Vec<String>, String> {
    let commit_sha = resolve_git_commit_sha(repo_path, revision)?;
    let output = run_git_capture(
        repo_path,
        &["ls-tree", "--name-only", &commit_sha, "--", ".github/workflows/"],
        "ls-tree",
    )?;
    let mut paths = std::collections::BTreeSet::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if is_direct_workflow_file(trimmed) {
            paths.insert(validate_workflow_path(trimmed)?);
        }
    }
    Ok(paths.into_iter().collect())
}

/// Lists regular `.yml`/`.yaml` workflow files directly in `<repo_path>/.github/workflows`.
/// Returns sorted, validated paths; missing directory returns `Ok(vec![])`.
pub fn dir_workflow_paths(repo_path: &str) -> Result<Vec<String>, String> {
    validate_local_path(repo_path, "Repository path")?;
    let wf_dir = Path::new(repo_path).join(".github").join("workflows");
    let entries = match std::fs::read_dir(&wf_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "Failed to read workflow directory '{}': {e}",
                wf_dir.display()
            ));
        }
    };
    let mut paths = std::collections::BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            format!(
                "Failed to inspect entry in workflow directory '{}': {e}",
                wf_dir.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|e| {
            format!(
                "Failed to inspect entry type in workflow directory '{}': {e}",
                wf_dir.display()
            )
        })?;
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
            continue;
        }
        let rel = format!(".github/workflows/{name}");
        paths.insert(validate_workflow_path(&rel)?);
    }
    Ok(paths.into_iter().collect())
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

fn load_workflow_from_tar_gz(
    input: impl Read,
    archive_path: &str,
    workflow_path: &str,
) -> Result<LoadedWorkflow, String> {
    let mut archive = tar::Archive::new(GzDecoder::new(input).take(MAX_ARCHIVE_EXPANDED_BYTES));
    let mut regular_files: usize = 0;
    let mut common_prefix: Option<Option<String>> = None;
    let mut exact_match: Option<Vec<u8>> = None;
    let mut prefixed_matches: Vec<(String, Vec<u8>)> = Vec::new();

    let entries = archive
        .entries()
        .map_err(|e| format!("Failed to read archive '{archive_path}': {e}"))?;

    for entry in entries {
        let mut entry =
            entry.map_err(|e| format!("Failed to read entry in archive '{archive_path}': {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        regular_files += 1;

        let entry_path = entry
            .path()
            .map_err(|e| format!("Failed to read entry path in archive '{archive_path}': {e}"))?;
        let Some(rel_path) = normalize_tar_entry_path(&entry_path) else {
            common_prefix = Some(None);
            continue;
        };

        let first_dir = rel_path.split_once('/').map(|(first, _)| first);
        common_prefix = match (&common_prefix, first_dir) {
            (None, Some(first)) => Some(Some(first.to_owned())),
            (None, None) => Some(None),
            (Some(Some(existing)), Some(first)) if existing == first => {
                Some(Some(existing.clone()))
            }
            _ => Some(None),
        };

        if rel_path == workflow_path {
            exact_match = Some(read_capped_tar_entry(&mut entry, workflow_path)?);
        } else if let Some((prefix, rest)) = rel_path.split_once('/') {
            if rest == workflow_path {
                let is_still_common =
                    matches!(&common_prefix, Some(Some(existing)) if existing == prefix);
                if is_still_common && exact_match.is_none() {
                    let bytes = read_capped_tar_entry(&mut entry, workflow_path)?;
                    prefixed_matches.push((prefix.to_owned(), bytes));
                }
            }
        }
    }

    let mut stream = archive.into_inner();
    std::io::copy(&mut stream, &mut std::io::sink())
        .map_err(|e| format!("Failed to finish reading archive '{archive_path}': {e}"))?;
    if stream.limit() == 0 {
        return Err(format!(
            "Archive reaches the {} byte expanded size limit.",
            MAX_ARCHIVE_EXPANDED_BYTES
        ));
    }
    if regular_files == 0 {
        return Err("No regular files in the source archive.".into());
    }

    let bytes = if let Some(data) = exact_match {
        data
    } else if let Some(Some(prefix)) = common_prefix {
        prefixed_matches
            .into_iter()
            .find(|(candidate, _)| candidate == &prefix)
            .map(|(_, data)| data)
            .ok_or_else(|| {
                format!("Workflow file '{workflow_path}' not found in archive '{archive_path}'.")
            })?
    } else {
        return Err(format!(
            "Workflow file '{workflow_path}' not found in archive '{archive_path}'."
        ));
    };

    finalize_loaded(
        WorkflowSource::Archive {
            archive_path: archive_path.to_owned(),
            workflow_path: workflow_path.to_owned(),
        },
        bytes,
    )
}

fn read_capped_tar_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    workflow_path: &str,
) -> Result<Vec<u8>, String> {
    if entry.size() > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{workflow_path}' ({} bytes) exceeds the {MAX_WORKFLOW_BYTES} byte limit.",
            entry.size()
        ));
    }
    let mut bytes = Vec::new();
    entry
        .take(MAX_WORKFLOW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read workflow file '{workflow_path}' from archive: {e}"))?;
    if bytes.len() as u64 > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{workflow_path}' exceeds the {MAX_WORKFLOW_BYTES} byte limit."
        ));
    }
    Ok(bytes)
}

fn load_from_file(path: &str) -> Result<LoadedWorkflow, String> {
    validate_local_path(path, "Workflow file path")?;
    let mut file =
        File::open(path).map_err(|e| format!("Failed to open workflow file '{path}': {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Failed to inspect workflow file '{path}': {e}"))?;
    if !meta.is_file() {
        return Err(format!("Workflow path '{path}' is not a regular file."));
    }
    if meta.len() > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{path}' ({} bytes) exceeds the {MAX_WORKFLOW_BYTES} byte limit.",
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_WORKFLOW_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read workflow file '{path}': {e}"))?;
    if bytes.len() as u64 > MAX_WORKFLOW_BYTES {
        return Err(format!(
            "Workflow file '{path}' exceeds the {MAX_WORKFLOW_BYTES} byte limit."
        ));
    }
    finalize_loaded(
        WorkflowSource::File {
            path: path.to_owned(),
        },
        bytes,
    )
}

fn finalize_loaded(source: WorkflowSource, bytes: Vec<u8>) -> Result<LoadedWorkflow, String> {
    let sha256 = sha256_hex(&bytes);
    let content =
        String::from_utf8(bytes).map_err(|e| format!("Workflow file is not valid UTF-8: {e}"))?;
    Ok(LoadedWorkflow {
        source,
        content,
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::fs;
    use tempfile::tempdir;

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
    fn validates_paths_and_revisions() {
        assert_eq!(
            validate_workflow_path(".github/workflows/ci.yml").unwrap(),
            ".github/workflows/ci.yml"
        );
        assert!(validate_workflow_path("").is_err());
        assert!(validate_workflow_path("../secret.yml").is_err());
        assert!(validate_workflow_path(".github/../secret.yml").is_err());
        assert!(validate_workflow_path("/etc/passwd").is_err());
        assert!(validate_workflow_path("-flag.yml").is_err());
        assert!(validate_workflow_path(".github\\workflows\\ci.yml").is_err());
        assert!(validate_workflow_path(".github/ci.yml\0x").is_err());
        assert!(validate_workflow_path(".github//ci.yml").is_err());
        assert!(validate_workflow_path("./.github/ci.yml").is_err());

        assert_eq!(validate_revision("HEAD").unwrap(), "HEAD");
        assert_eq!(
            validate_revision("1af178f3cb15e1f07dd212c51101b391310a9b62").unwrap(),
            "1af178f3cb15e1f07dd212c51101b391310a9b62"
        );
        assert!(validate_revision("").is_err());
        assert!(validate_revision("--upload-pack=sh").is_err());
        assert!(validate_revision("HEAD main").is_err());
        assert!(validate_revision("HEAD\0x").is_err());
    }

    #[test]
    fn git_snapshot_reads_pinned_commit_ignoring_worktree_edits() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        run_git(repo, &["init"]);
        run_git(repo, &["config", "user.name", "Test"]);
        run_git(repo, &["config", "user.email", "test@example.com"]);

        let wf_dir = repo.join(".github/workflows");
        fs::create_dir_all(&wf_dir).unwrap();
        let wf_file = wf_dir.join("ci.yml");
        let original = "name: Pinned\non: push\njobs: {}\n";
        fs::write(&wf_file, original).unwrap();
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-m", "initial"]);
        let head = run_git(repo, &["rev-parse", "HEAD"]);

        // Dirty the worktree after committing.
        fs::write(&wf_file, "name: Dirty\non: push\njobs: {}\n").unwrap();

        let loaded = load_workflow(&SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: head.clone(),
            workflow_path: DEFAULT_WORKFLOW_PATH.to_owned(),
        })
        .unwrap();

        assert_eq!(loaded.content, original);
        assert_eq!(loaded.sha256, sha256_hex(original.as_bytes()));
        assert_eq!(
            loaded.source,
            WorkflowSource::GitSnapshot {
                repo_path: repo.to_string_lossy().into_owned(),
                revision: head,
                workflow_path: DEFAULT_WORKFLOW_PATH.to_owned(),
            }
        );

        // Missing file / tree / flag injection rejected.
        assert!(load_workflow(&SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: "HEAD".to_owned(),
            workflow_path: ".github/workflows".to_owned(),
        })
        .is_err());
        assert!(load_workflow(&SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: "-n".to_owned(),
            workflow_path: DEFAULT_WORKFLOW_PATH.to_owned(),
        })
        .is_err());
    }

    #[test]
    fn archive_reads_with_prefix_stripping_without_extraction() {
        let yaml = b"name: ArchiveCI\non: push\njobs: {}\n";
        let bytes = build_tar_gz(&[
            ("owner-repo-deadbeef/.github/workflows/ci.yml", yaml),
            ("owner-repo-deadbeef/README.md", b"hello"),
        ]);
        let dir = tempdir().unwrap();
        let archive_path = dir.path().join("snapshot.tar.gz");
        fs::write(&archive_path, &bytes).unwrap();

        let loaded = load_workflow(&SnapshotRequest::Archive {
            archive_path: archive_path.to_string_lossy().into_owned(),
            workflow_path: DEFAULT_WORKFLOW_PATH.to_owned(),
        })
        .unwrap();

        assert_eq!(loaded.content, std::str::from_utf8(yaml).unwrap());
        assert_eq!(loaded.sha256, sha256_hex(yaml));
        assert!(!dir.path().join("owner-repo-deadbeef").exists());
        assert!(!dir.path().join(".github").exists());

        // Exact match without prefix also works.
        let direct = build_tar_gz(&[(".github/workflows/ci.yml", yaml)]);
        let loaded_direct =
            load_workflow_from_tar_gz(direct.as_slice(), "direct.tar.gz", DEFAULT_WORKFLOW_PATH)
                .unwrap();
        assert_eq!(loaded_direct.content, std::str::from_utf8(yaml).unwrap());

        // Mixed top-level directories must not strip prefix.
        let mixed = build_tar_gz(&[
            ("other/.github/workflows/ci.yml", yaml),
            ("unrelated/file.txt", b"x"),
        ]);
        assert!(
            load_workflow_from_tar_gz(mixed.as_slice(), "mixed.tar.gz", DEFAULT_WORKFLOW_PATH)
                .is_err()
        );
    }

    #[test]
    fn rejects_files_and_entries_over_one_mib() {
        let dir = tempdir().unwrap();
        let huge = vec![b'a'; (MAX_WORKFLOW_BYTES as usize) + 1];

        let file_path = dir.path().join("huge.yml");
        fs::write(&file_path, &huge).unwrap();
        assert!(load_workflow(&SnapshotRequest::File {
            path: file_path.to_string_lossy().into_owned(),
        })
        .is_err());

        let archive_bytes = build_tar_gz(&[(".github/workflows/ci.yml", &huge)]);
        assert!(load_workflow_from_tar_gz(
            archive_bytes.as_slice(),
            "huge.tar.gz",
            DEFAULT_WORKFLOW_PATH
        )
        .is_err());

        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".github/workflows")).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);
        fs::write(repo.join(".github/workflows/ci.yml"), &huge).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "huge"]);
        assert!(load_workflow(&SnapshotRequest::GitCommit {
            repo_path: repo.to_string_lossy().into_owned(),
            revision: "HEAD".to_owned(),
            workflow_path: DEFAULT_WORKFLOW_PATH.to_owned(),
        })
        .is_err());
    }

    #[test]
    fn file_loader_reads_valid_utf8_yaml() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("ci.yml");
        let yaml = "name: Local\non: push\njobs: {}\n";
        fs::write(&path, yaml).unwrap();

        let loaded = load_workflow(&SnapshotRequest::File {
            path: path.to_string_lossy().into_owned(),
        })
        .unwrap();
        assert_eq!(loaded.content, yaml);
        assert_eq!(loaded.sha256, sha256_hex(yaml.as_bytes()));
    }

    #[test]
    fn inspect_archive_handles_prefixes_workflows_scripts_and_bombs() {
        let dir = tempdir().unwrap();

        // Prefixed archive with multiple .yml/.yaml, nested workflow (ignored), and priism-actions.sh.
        let prefixed_path = dir.path().join("prefixed.tar.gz");
        let prefixed = build_tar_gz(&[
            ("owner-repo-123/priism-actions.sh", b"#!/bin/sh\n"),
            ("owner-repo-123/.github/workflows/z.yaml", b"on: push\n"),
            ("owner-repo-123/.github/workflows/a.yml", b"on: push\n"),
            (
                "owner-repo-123/.github/workflows/nested/ignored.yml",
                b"on: push\n",
            ),
            ("owner-repo-123/.github/workflows/notes.txt", b"nope"),
        ]);
        fs::write(&prefixed_path, &prefixed).unwrap();
        let info = inspect_archive(&prefixed_path).unwrap();
        assert!(info.has_priism_script);
        assert_eq!(
            info.workflow_paths,
            vec![
                ".github/workflows/a.yml".to_owned(),
                ".github/workflows/z.yaml".to_owned()
            ]
        );
        assert_eq!(
            archive_workflow_paths(&prefixed_path).unwrap(),
            info.workflow_paths
        );

        // Unprefixed archive without priism-actions.sh.
        let unprefixed_path = dir.path().join("unprefixed.tar.gz");
        let unprefixed = build_tar_gz(&[
            (".github/workflows/build.yaml", b"on: push\n"),
            (".github/workflows/sub/skip.yml", b"on: push\n"),
        ]);
        fs::write(&unprefixed_path, &unprefixed).unwrap();
        let info = inspect_archive(&unprefixed_path).unwrap();
        assert!(!info.has_priism_script);
        assert_eq!(
            info.workflow_paths,
            vec![".github/workflows/build.yaml".to_owned()]
        );

        // Mixed top-level directories must not strip prefix.
        let mixed = build_tar_gz(&[
            ("a/priism-actions.sh", b"#!/bin/sh\n"),
            ("a/.github/workflows/ci.yml", b"on: push\n"),
            ("b/README.md", b"other"),
        ]);
        let info = inspect_archive_reader(mixed.as_slice(), MAX_ARCHIVE_EXPANDED_BYTES).unwrap();
        assert!(!info.has_priism_script);
        assert!(info.workflow_paths.is_empty());

        // Oversize expanded archive rejected when limit reaches 0.
        let err = inspect_archive_reader(unprefixed.as_slice(), 128).unwrap_err();
        assert!(err.contains("expanded size limit"), "{err}");
    }

    #[test]
    fn git_and_dir_workflow_paths_discover_direct_yaml_only() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Test"]);
        run_git(&repo, &["config", "user.email", "test@example.com"]);

        // Missing .github/workflows returns empty Vec for dir_workflow_paths.
        let repo_str = repo.to_string_lossy().into_owned();
        assert!(dir_workflow_paths(&repo_str).unwrap().is_empty());

        fs::write(repo.join("README.md"), "empty").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "no workflows yet"]);
        assert!(git_workflow_paths(&repo_str, "HEAD").unwrap().is_empty());

        // Add multiple .yml/.yaml files, a nested subdir workflow, and a non-YAML file.
        let wf_dir = repo.join(".github/workflows");
        fs::create_dir_all(wf_dir.join("nested")).unwrap();
        fs::write(wf_dir.join("z.yaml"), "on: push\n").unwrap();
        fs::write(wf_dir.join("a.yml"), "on: push\n").unwrap();
        fs::write(wf_dir.join("notes.txt"), "ignore me").unwrap();
        fs::write(wf_dir.join("nested/ignored.yml"), "on: push\n").unwrap();

        let expected = vec![
            ".github/workflows/a.yml".to_owned(),
            ".github/workflows/z.yaml".to_owned(),
        ];
        assert_eq!(dir_workflow_paths(&repo_str).unwrap(), expected);

        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "add workflows"]);
        let head = run_git(&repo, &["rev-parse", "HEAD"]);
        assert_eq!(git_workflow_paths(&repo_str, &head).unwrap(), expected);

        // Worktree additions after commit do not affect git_workflow_paths.
        fs::write(wf_dir.join("dirty.yml"), "on: push\n").unwrap();
        assert_eq!(git_workflow_paths(&repo_str, &head).unwrap(), expected);
        assert_eq!(
            dir_workflow_paths(&repo_str).unwrap(),
            vec![
                ".github/workflows/a.yml".to_owned(),
                ".github/workflows/dirty.yml".to_owned(),
                ".github/workflows/z.yaml".to_owned(),
            ]
        );

        // Flag-like revision rejected.
        assert!(git_workflow_paths(&repo_str, "-flag").is_err());
    }
}
