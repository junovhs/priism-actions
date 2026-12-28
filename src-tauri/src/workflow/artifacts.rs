//! OS-independent content-addressed artifact store with SHA-256 verification,
//! path-traversal rejection, symlink-escape protection, and bounded byte caps.
//! Zero OS `#[cfg]` gates.

use super::{sha256_hex, HostOs, MissingFilePolicy};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Default maximum total size for a single artifact (256 MiB).
pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)] // Wired into JobRunResult/WorkflowRunResult in ISS-21 Task 2.
pub struct ArtifactFileDigest {
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)] // Wired into JobRunResult/WorkflowRunResult in ISS-21 Task 2.
pub struct ArtifactRecord {
    pub name: String,
    pub job_id: String,
    pub host_os: HostOs,
    pub files: Vec<ArtifactFileDigest>,
    pub total_bytes: u64,
    pub manifest_sha256: String,
}

impl ArtifactRecord {
    #[allow(dead_code)] // Wired in ISS-21 Task 2.
    pub fn compute_manifest_sha256(files: &[ArtifactFileDigest]) -> String {
        let mut sorted: Vec<&ArtifactFileDigest> = files.iter().collect();
        sorted.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        let mut payload = String::new();
        for f in sorted {
            payload.push_str(&f.relative_path);
            payload.push('\0');
            payload.push_str(&f.size_bytes.to_string());
            payload.push('\0');
            payload.push_str(&f.sha256);
            payload.push('\n');
        }
        sha256_hex(payload.as_bytes())
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // Wired into execution/CLI in ISS-21 Task 2/3.
pub struct ArtifactStore {
    root: PathBuf,
    max_total_bytes: u64,
}

impl ArtifactStore {
    #[allow(dead_code)] // Wired by Task 2/3 host dispatcher and CLI.
    pub fn new(root: PathBuf) -> Result<Self, String> {
        Self::with_max_bytes(root, MAX_ARTIFACT_BYTES)
    }

    pub fn with_max_bytes(root: PathBuf, max_total_bytes: u64) -> Result<Self, String> {
        fs::create_dir_all(&root).map_err(|e| {
            format!(
                "Failed to create artifact store directory '{}': {e}",
                root.display()
            )
        })?;
        let canonical = fs::canonicalize(&root).map_err(|e| {
            format!(
                "Failed to canonicalize artifact store directory '{}': {e}",
                root.display()
            )
        })?;
        Ok(Self {
            root: canonical,
            max_total_bytes,
        })
    }

    #[allow(dead_code)] // Exposed for Task 2/3 callers and diagnostics.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Collects matching files from `workspace_root`, rejects escaping symlinks and path
    /// traversal, enforces `max_total_bytes`, computes per-file SHA-256 and deterministic
    /// `manifest_sha256`, and stores the artifact under `<root>/<name>/`.
    #[allow(dead_code)] // Wired in ISS-21 Task 2.
    pub fn upload_from_workspace(
        &self,
        workspace_root: &Path,
        name: &str,
        patterns: &[String],
        job_id: &str,
        host_os: HostOs,
        policy: MissingFilePolicy,
    ) -> Result<Option<ArtifactRecord>, String> {
        let safe_name = sanitize_artifact_name(name)?;
        let ws_canon = fs::canonicalize(workspace_root).map_err(|e| {
            format!(
                "Failed to canonicalize workspace '{}': {e}",
                workspace_root.display()
            )
        })?;

        let mut matched: BTreeMap<String, PathBuf> = BTreeMap::new();
        for pattern in patterns {
            let clean = validate_relative_artifact_path(pattern)?;
            collect_pattern_matches(&ws_canon, &clean, &mut matched)?;
        }

        if matched.is_empty() {
            return match policy {
                MissingFilePolicy::Error => Err(format!(
                    "Artifact '{safe_name}' matched no files in workspace."
                )),
                MissingFilePolicy::Warn | MissingFilePolicy::Ignore => Ok(None),
            };
        }

        let artifact_dir = self.root.join(&safe_name);
        let files_dir = artifact_dir.join("files");
        if artifact_dir.exists() {
            fs::remove_dir_all(&artifact_dir)
                .map_err(|e| format!("Failed to replace existing artifact '{safe_name}': {e}"))?;
        }
        fs::create_dir_all(&files_dir)
            .map_err(|e| format!("Failed to create artifact directory for '{safe_name}': {e}"))?;

        let mut total_bytes = 0u64;
        let mut digests = Vec::with_capacity(matched.len());

        for (rel_path, src_path) in matched {
            let meta = fs::symlink_metadata(&src_path)
                .map_err(|e| format!("Failed to stat matched artifact file '{rel_path}': {e}"))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to upload symlink '{rel_path}' in artifact '{safe_name}'."
                ));
            }
            let size = meta.len();
            total_bytes = total_bytes
                .checked_add(size)
                .ok_or_else(|| format!("Artifact '{safe_name}' size overflow."))?;
            if total_bytes > self.max_total_bytes {
                let _ = fs::remove_dir_all(&artifact_dir);
                return Err(format!(
                    "Artifact '{safe_name}' exceeds maximum allowed size ({} bytes).",
                    self.max_total_bytes
                ));
            }

            let bytes = fs::read(&src_path)
                .map_err(|e| format!("Failed to read artifact file '{rel_path}': {e}"))?;
            let digest = sha256_hex(&bytes);

            let dest = files_dir.join(&rel_path);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("Failed to create artifact parent dir for '{rel_path}': {e}")
                })?;
            }
            fs::write(&dest, &bytes)
                .map_err(|e| format!("Failed to write artifact file '{rel_path}': {e}"))?;

            digests.push(ArtifactFileDigest {
                relative_path: rel_path,
                size_bytes: bytes.len() as u64,
                sha256: digest,
            });
        }

        digests.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        let manifest_sha256 = ArtifactRecord::compute_manifest_sha256(&digests);
        let record = ArtifactRecord {
            name: safe_name,
            job_id: job_id.to_string(),
            host_os,
            files: digests,
            total_bytes,
            manifest_sha256,
        };

        let manifest_bytes = serde_json::to_vec_pretty(&record)
            .map_err(|e| format!("Failed to serialize artifact manifest: {e}"))?;
        fs::write(artifact_dir.join("manifest.json"), manifest_bytes)
            .map_err(|e| format!("Failed to write artifact manifest: {e}"))?;

        Ok(Some(record))
    }

    /// Reads the stored manifest for `name` and verifies its `manifest_sha256`.
    #[allow(dead_code)] // Wired in ISS-21 Task 2.
    pub fn read_manifest(&self, name: &str) -> Result<ArtifactRecord, String> {
        let safe_name = sanitize_artifact_name(name)?;
        let manifest_path = self.root.join(&safe_name).join("manifest.json");
        let meta = fs::symlink_metadata(&manifest_path)
            .map_err(|e| format!("Artifact '{safe_name}' manifest not found: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "Artifact '{safe_name}' manifest must not be a symlink."
            ));
        }
        let raw = fs::read(&manifest_path)
            .map_err(|e| format!("Failed to read artifact '{safe_name}' manifest: {e}"))?;
        let record: ArtifactRecord = serde_json::from_slice(&raw)
            .map_err(|e| format!("Corrupt artifact '{safe_name}' manifest JSON: {e}"))?;
        if record.name != safe_name {
            return Err(format!(
                "Artifact manifest name mismatch: expected '{safe_name}', got '{}'.",
                record.name
            ));
        }
        let expected = ArtifactRecord::compute_manifest_sha256(&record.files);
        if record.manifest_sha256 != expected {
            return Err(format!(
                "Artifact '{safe_name}' manifest SHA-256 verification failed."
            ));
        }
        Ok(record)
    }

    /// Verifies EVERY file's size and SHA-256 against the manifest BEFORE writing any
    /// file into `workspace_root[/<target_rel_path>]`. Rejects tampering and path escapes.
    #[allow(dead_code)] // Wired in ISS-21 Task 2.
    pub fn download_to_workspace(
        &self,
        name: &str,
        workspace_root: &Path,
        target_rel_path: Option<&str>,
    ) -> Result<ArtifactRecord, String> {
        let record = self.read_manifest(name)?;
        let ws_canon = fs::canonicalize(workspace_root).map_err(|e| {
            format!(
                "Failed to canonicalize workspace '{}': {e}",
                workspace_root.display()
            )
        })?;

        let dest_root = match target_rel_path {
            Some(rel) if !rel.trim().is_empty() && rel.trim() != "." => {
                let clean = validate_relative_artifact_path(rel)?;
                let joined = ws_canon.join(&clean);
                ensure_within_root(&ws_canon, &joined, &clean)?;
                joined
            }
            _ => ws_canon.clone(),
        };

        let files_dir = self.root.join(&record.name).join("files");
        let mut verified_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(record.files.len());
        let mut total_bytes = 0u64;

        for file in &record.files {
            let clean_rel = validate_relative_artifact_path(&file.relative_path)?;
            let src = files_dir.join(&clean_rel);
            let meta = fs::symlink_metadata(&src).map_err(|e| {
                format!("Artifact '{}' missing file '{clean_rel}': {e}", record.name)
            })?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to read symlink '{clean_rel}' from artifact store '{}'.",
                    record.name
                ));
            }
            let bytes = fs::read(&src).map_err(|e| {
                format!(
                    "Failed to read artifact '{}' file '{clean_rel}': {e}",
                    record.name
                )
            })?;
            let actual_size = bytes.len() as u64;
            if actual_size != file.size_bytes {
                return Err(format!(
                    "Artifact '{}' file '{clean_rel}' size mismatch (expected {}, got {actual_size}).",
                    record.name, file.size_bytes
                ));
            }
            total_bytes = total_bytes
                .checked_add(actual_size)
                .ok_or_else(|| format!("Artifact '{}' total size overflow.", record.name))?;
            if total_bytes > self.max_total_bytes {
                return Err(format!(
                    "Artifact '{}' exceeds maximum allowed size ({} bytes).",
                    record.name, self.max_total_bytes
                ));
            }
            let actual_sha = sha256_hex(&bytes);
            if actual_sha != file.sha256 {
                return Err(format!(
                    "Artifact '{}' file '{clean_rel}' SHA-256 verification failed (expected {}, got {actual_sha}).",
                    record.name, file.sha256
                ));
            }
            verified_files.push((clean_rel, bytes));
        }

        // All files verified — now write into destination workspace.
        fs::create_dir_all(&dest_root).map_err(|e| {
            format!(
                "Failed to create artifact destination directory '{}': {e}",
                dest_root.display()
            )
        })?;
        for (rel, bytes) in verified_files {
            let dest = dest_root.join(&rel);
            ensure_within_root(&ws_canon, &dest, &rel)?;
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("Failed to create destination parent dir for '{rel}': {e}")
                })?;
            }
            fs::write(&dest, &bytes)
                .map_err(|e| format!("Failed to write downloaded artifact file '{rel}': {e}"))?;
        }

        Ok(record)
    }
}

/// Validates and returns a filesystem-safe artifact name.
#[allow(dead_code)] // Wired in ISS-21 Task 2.
pub fn sanitize_artifact_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("Invalid artifact name '{raw}'."));
    }
    if name.contains('\0') || name.contains('/') || name.contains('\\') {
        return Err(format!(
            "Artifact name '{raw}' must not contain path separators or NUL bytes."
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "Artifact name '{raw}' contains unsupported characters (allowed: A-Z, a-z, 0-9, '.', '_', '-')."
        ));
    }
    Ok(name.to_string())
}

/// Validates a relative artifact path, rejecting empty strings, NUL bytes, backslashes,
/// absolute paths, and `..` traversal segments.
#[allow(dead_code)] // Wired in ISS-21 Task 2.
pub fn validate_relative_artifact_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Artifact path must not be empty.".to_string());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') || trimmed.starts_with('/') {
        return Err(format!("Invalid or absolute artifact path '{trimmed}'."));
    }
    let normalized = trimmed
        .strip_prefix("./")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if normalized.is_empty() || normalized == "." {
        return Err(format!(
            "Artifact path '{trimmed}' must reference a file or directory."
        ));
    }
    for comp in Path::new(normalized).components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(format!(
                    "Artifact path '{trimmed}' contains disallowed traversal or prefix component."
                ));
            }
        }
    }
    if normalized.split('/').any(|seg| seg == "..") {
        return Err(format!("Artifact path '{trimmed}' must not contain '..'."));
    }
    Ok(normalized.to_string())
}

#[allow(dead_code)] // Wired in ISS-21 Task 2.
fn ensure_within_root(root_canon: &Path, candidate: &Path, label: &str) -> Result<(), String> {
    let mut probe = candidate.to_path_buf();
    while !probe.exists() {
        if let Some(parent) = probe.parent() {
            probe = parent.to_path_buf();
        } else {
            break;
        }
    }
    if probe.exists() {
        let probe_canon = fs::canonicalize(&probe)
            .map_err(|e| format!("Failed to canonicalize destination for '{label}': {e}"))?;
        if !probe_canon.starts_with(root_canon) {
            return Err(format!(
                "Artifact path '{label}' escapes workspace root via symlink."
            ));
        }
    }
    Ok(())
}

#[allow(dead_code)] // Wired in ISS-21 Task 2.
fn collect_pattern_matches(
    ws_canon: &Path,
    pattern: &str,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let target = ws_canon.join(pattern);
    if !target.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(&target)
        .map_err(|e| format!("Failed to inspect artifact path '{pattern}': {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "Artifact path '{pattern}' is a symlink (rejected for safety)."
        ));
    }
    let target_canon = fs::canonicalize(&target)
        .map_err(|e| format!("Failed to canonicalize artifact path '{pattern}': {e}"))?;
    if !target_canon.starts_with(ws_canon) {
        return Err(format!("Artifact path '{pattern}' escapes workspace root."));
    }
    if meta.is_file() {
        out.insert(pattern.to_string(), target_canon);
        return Ok(());
    }
    if meta.is_dir() {
        walk_dir_sorted(ws_canon, &target_canon, out)?;
    }
    Ok(())
}

#[allow(dead_code)] // Wired in ISS-21 Task 2.
fn walk_dir_sorted(
    ws_canon: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, PathBuf>,
) -> Result<(), String> {
    let mut entries = Vec::new();
    let rd = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read directory '{}': {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("Directory read error: {e}"))?;
        entries.push(entry.path());
    }
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("Failed to stat '{}': {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            let rel = path
                .strip_prefix(ws_canon)
                .unwrap_or(&path)
                .to_string_lossy();
            return Err(format!(
                "Refusing to traverse symlink '{rel}' during artifact upload."
            ));
        }
        let canon = fs::canonicalize(&path)
            .map_err(|e| format!("Failed to canonicalize '{}': {e}", path.display()))?;
        if !canon.starts_with(ws_canon) {
            return Err(format!(
                "Artifact file '{}' escapes workspace root.",
                path.display()
            ));
        }
        if meta.is_dir() {
            walk_dir_sorted(ws_canon, &canon, out)?;
        } else if meta.is_file() {
            let rel = canon
                .strip_prefix(ws_canon)
                .map_err(|_| "Failed to compute relative artifact path.".to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, canon);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploads_and_verifies_download_with_deterministic_manifest_sha256() {
        let ws_up = tempfile::tempdir().unwrap();
        let ws_down = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();

        fs::create_dir_all(ws_up.path().join("dist/sub")).unwrap();
        fs::write(ws_up.path().join("dist/app.bin"), b"hello-binary").unwrap();
        fs::write(ws_up.path().join("dist/sub/meta.txt"), b"v1.0.0").unwrap();

        let store = ArtifactStore::new(store_dir.path().to_path_buf()).unwrap();
        let rec1 = store
            .upload_from_workspace(
                ws_up.path(),
                "app-linux",
                &["dist".to_string()],
                "build-linux",
                HostOs::Linux,
                MissingFilePolicy::Error,
            )
            .unwrap()
            .expect("artifact record");

        assert_eq!(rec1.files.len(), 2);
        assert_eq!(rec1.total_bytes, 18);
        assert_eq!(rec1.host_os, HostOs::Linux);
        assert_eq!(rec1.job_id, "build-linux");

        // Re-uploading produces identical manifest SHA-256.
        let rec2 = store
            .upload_from_workspace(
                ws_up.path(),
                "app-linux",
                &["dist".to_string()],
                "build-linux",
                HostOs::Linux,
                MissingFilePolicy::Error,
            )
            .unwrap()
            .expect("artifact record");
        assert_eq!(rec1.manifest_sha256, rec2.manifest_sha256);

        let dl = store
            .download_to_workspace("app-linux", ws_down.path(), Some("out"))
            .unwrap();
        assert_eq!(dl.manifest_sha256, rec1.manifest_sha256);
        assert_eq!(
            fs::read(ws_down.path().join("out/dist/app.bin")).unwrap(),
            b"hello-binary"
        );
        assert_eq!(
            fs::read(ws_down.path().join("out/dist/sub/meta.txt")).unwrap(),
            b"v1.0.0"
        );
    }

    #[test]
    fn rejects_tampered_artifact_before_writing_anything() {
        let ws_up = tempfile::tempdir().unwrap();
        let ws_down = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();

        fs::create_dir_all(ws_up.path().join("dist")).unwrap();
        fs::write(ws_up.path().join("dist/a.txt"), b"good").unwrap();
        fs::write(ws_up.path().join("dist/b.txt"), b"also-good").unwrap();

        let store = ArtifactStore::new(store_dir.path().to_path_buf()).unwrap();
        store
            .upload_from_workspace(
                ws_up.path(),
                "bundle",
                &["dist".to_string()],
                "build",
                HostOs::Linux,
                MissingFilePolicy::Error,
            )
            .unwrap();

        // Tamper with b.txt inside the store.
        fs::write(store.root().join("bundle/files/dist/b.txt"), b"TAMPERED!").unwrap();

        let err = store
            .download_to_workspace("bundle", ws_down.path(), None)
            .unwrap_err();
        assert!(err.contains("SHA-256 verification failed"), "err: {err}");
        // Neither file should have been written to downstream workspace.
        assert!(!ws_down.path().join("dist/a.txt").exists());
        assert!(!ws_down.path().join("dist/b.txt").exists());
    }

    #[test]
    fn rejects_path_traversal_and_enforces_missing_policy_and_size_cap() {
        let ws = tempfile::tempdir().unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = ArtifactStore::with_max_bytes(store_dir.path().to_path_buf(), 8).unwrap();

        for bad_name in ["", "..", "a/b", "a\\b", "a\0b", "has space"] {
            assert!(
                sanitize_artifact_name(bad_name).is_err(),
                "name={bad_name:?}"
            );
        }
        for bad_path in ["", "../escape", "a/../b", "/etc/passwd", "a\\b", "a\0b"] {
            assert!(
                validate_relative_artifact_path(bad_path).is_err(),
                "path={bad_path:?}"
            );
        }

        assert!(store
            .upload_from_workspace(
                ws.path(),
                "empty",
                &["missing".to_string()],
                "build",
                HostOs::Linux,
                MissingFilePolicy::Warn,
            )
            .unwrap()
            .is_none());
        assert!(store
            .upload_from_workspace(
                ws.path(),
                "empty",
                &["missing".to_string()],
                "build",
                HostOs::Linux,
                MissingFilePolicy::Error,
            )
            .is_err());

        fs::write(ws.path().join("big.bin"), b"0123456789").unwrap();
        let err = store
            .upload_from_workspace(
                ws.path(),
                "too-big",
                &["big.bin".to_string()],
                "build",
                HostOs::Linux,
                MissingFilePolicy::Error,
            )
            .unwrap_err();
        assert!(err.contains("exceeds maximum allowed size"), "err: {err}");
    }
}
