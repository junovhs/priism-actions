//! Checkout, output capture and artifact steps shared by the native step runners.

use crate::workflow::artifacts::{ArtifactRecord, ArtifactStore};
use crate::workflow::exec::{
    truncate_output_tail, FailureKind, StepOutcome, StepStatus, MAX_STEP_OUTPUT_BYTES,
};
use crate::workflow::snapshot::{SnapshotRequest, MAX_ARCHIVE_EXPANDED_BYTES};
use crate::workflow::{DownloadArtifactSpec, JobPlan, UploadArtifactSpec};
use flate2::read::GzDecoder;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tar::{Archive, EntryType};

pub(super) fn passed(output: String, start: Instant) -> StepOutcome {
    StepOutcome {
        status: StepStatus::Passed,
        exit_code: Some(0),
        failure_kind: None,
        elapsed_ms: start.elapsed().as_millis() as u64,
        output,
        truncated: false,
    }
}

pub(super) fn upload_artifact(
    store: Option<&ArtifactStore>,
    work_dir: &Path,
    job: &JobPlan,
    spec: &UploadArtifactSpec,
    uploaded: &mut Vec<ArtifactRecord>,
) -> StepOutcome {
    let start = Instant::now();
    let Some(store) = store else {
        return runner_error("Artifact store is not configured for upload-artifact step.");
    };
    match store.upload_from_workspace(
        work_dir,
        &spec.name,
        &spec.paths,
        &job.id,
        job.runner.host_os,
        spec.if_no_files_found,
    ) {
        Ok(Some(record)) => {
            let msg = format!(
                "Uploaded artifact '{}' ({} files, {} bytes, manifest_sha256={}).",
                record.name,
                record.files.len(),
                record.total_bytes,
                record.manifest_sha256
            );
            uploaded.push(record);
            passed(msg, start)
        }
        Ok(None) => passed(
            format!(
                "No files matched artifact '{}' (if-no-files-found={:?}).",
                spec.name, spec.if_no_files_found
            ),
            start,
        ),
        Err(err) => runner_error(err),
    }
}

pub(super) fn download_artifact(
    store: Option<&ArtifactStore>,
    work_dir: &Path,
    spec: &DownloadArtifactSpec,
) -> StepOutcome {
    let start = Instant::now();
    let Some(store) = store else {
        return runner_error("Artifact store is not configured for download-artifact step.");
    };
    match store.download_to_workspace(&spec.name, work_dir, spec.path.as_deref()) {
        Ok(record) => passed(
            format!(
                "Downloaded and SHA-256 verified artifact '{}' ({} files, {} bytes, manifest_sha256={}) into '{}'.",
                record.name,
                record.files.len(),
                record.total_bytes,
                record.manifest_sha256,
                spec.path.as_deref().unwrap_or(".")
            ),
            start,
        ),
        Err(err) => runner_error(err),
    }
}

/// Callback receiving throttled `(output_tail, truncated)` snapshots during live step output.
pub(super) type OutputCallback = Arc<dyn Fn(&str, bool) + Send + Sync>;

/// Reads a child's stream to its end, keeping only the tail in `buf` and
/// forwarding throttled snapshots to `on_chunk` at most once per
/// `PROGRESS_FLUSH_MIN_INTERVAL_MS` (plus a final flush on EOF).
pub(super) fn drain_with_callback<R: Read + Send + 'static>(
    stream: Option<R>,
    buf: Arc<Mutex<TailBuffer>>,
    on_chunk: Option<OutputCallback>,
) -> std::thread::JoinHandle<()> {
    let min_interval = std::time::Duration::from_millis(
        crate::workflow::exec::PROGRESS_FLUSH_MIN_INTERVAL_MS,
    );
    std::thread::spawn(move || {
        let Some(mut s) = stream else { return };
        let mut chunk = [0u8; 4096];
        let mut last_flush: Option<Instant> = None;
        let mut dirty = false;
        loop {
            match s.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let snapshot = if let Ok(mut guard) = buf.lock() {
                        guard.push(&chunk[..n]);
                        dirty = true;
                        let should_flush = on_chunk.is_some()
                            && last_flush
                                .map_or(true, |prev| prev.elapsed() >= min_interval);
                        if should_flush {
                            last_flush = Some(Instant::now());
                            dirty = false;
                            Some(guard.snapshot())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let (Some(cb), Some((text, truncated))) = (&on_chunk, snapshot) {
                        cb(&text, truncated);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if dirty {
            if let Some(cb) = &on_chunk {
                let snapshot = buf.lock().ok().map(|guard| guard.snapshot());
                if let Some((text, truncated)) = snapshot {
                    cb(&text, truncated);
                }
            }
        }
    })
}

pub(super) fn runner_error(message: impl Into<String>) -> StepOutcome {
    let msg = message.into();
    let (output, truncated) = truncate_output_tail(msg.as_bytes(), MAX_STEP_OUTPUT_BYTES);
    StepOutcome {
        status: StepStatus::RunnerError,
        exit_code: None,
        failure_kind: Some(FailureKind::Runner),
        elapsed_ms: 0,
        output,
        truncated,
    }
}

pub(super) struct TailBuffer {
    cap: usize,
    data: VecDeque<u8>,
    omitted: usize,
}

impl TailBuffer {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            cap,
            data: VecDeque::with_capacity(cap.min(MAX_STEP_OUTPUT_BYTES)),
            omitted: 0,
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.data.len() == self.cap {
                self.data.pop_front();
                self.omitted = self.omitted.saturating_add(1);
            }
            self.data.push_back(b);
        }
    }

    pub(super) fn snapshot(&self) -> (String, bool) {
        if self.omitted == 0 {
            let raw: Vec<u8> = self.data.iter().copied().collect();
            return (String::from_utf8_lossy(&raw).into_owned(), false);
        }
        let raw: Vec<u8> = self.data.iter().copied().collect();
        let marker_guess = format!(
            "[output truncated: omitted {} leading bytes]\n",
            self.omitted
        );
        let marker_len = marker_guess.len();
        if self.cap <= marker_len {
            let slice = &raw[raw.len().saturating_sub(self.cap)..];
            return (String::from_utf8_lossy(slice).into_owned(), true);
        }
        let keep = self.cap - marker_len;
        let mut start = raw.len().saturating_sub(keep);
        while start < raw.len() && (raw[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        let total_omitted = self.omitted.saturating_add(start);
        let marker = format!("[output truncated: omitted {total_omitted} leading bytes]\n");
        let mut out = String::with_capacity(marker.len() + (raw.len() - start));
        out.push_str(&marker);
        out.push_str(&String::from_utf8_lossy(&raw[start..]));
        (out, true)
    }

    pub(super) fn finish(self) -> (String, bool) {
        self.snapshot()
    }
}

pub(super) fn validate_working_dir(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw == "." {
        return Ok(".".to_owned());
    }
    if raw.contains('\0') {
        return Err("Working directory must not contain NUL bytes.".to_owned());
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!(
            "Working directory must be relative to workspace: '{raw}'."
        ));
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Working directory must not escape workspace: '{raw}'."
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        Ok(".".to_owned())
    } else {
        Ok(clean.to_string_lossy().into_owned())
    }
}

pub(super) fn materialize_snapshot(req: &SnapshotRequest, dest: &Path) -> Result<(), String> {
    match req {
        SnapshotRequest::GitCommit {
            repo_path,
            revision,
            ..
        } => materialize_git_archive(repo_path, revision, dest),
        SnapshotRequest::Archive {
            archive_path,
            workflow_path,
        } => {
            materialize_tar_gz(Path::new(archive_path), dest)?;
            lift_archive_root(dest, workflow_path)
        }
        SnapshotRequest::File { .. } => Err(
            "Workflow execution requires a pinned git commit or .tar.gz archive snapshot."
                .to_owned(),
        ),
    }
}

/// GitHub's archives hold everything in one `owner-repo-sha` folder. Steps
/// expect the project itself at the top of the workspace.
fn lift_archive_root(dest: &Path, workflow_path: &str) -> Result<(), String> {
    if dest.join(workflow_path).is_file() {
        return Ok(());
    }
    let fail = |e: io::Error| format!("Failed to arrange the source archive: {e}");
    let entries = fs::read_dir(dest)
        .and_then(|dir| dir.collect::<io::Result<Vec<_>>>())
        .map_err(fail)?;
    let [root] = entries.as_slice() else {
        return Ok(());
    };
    if !root.path().join(workflow_path).is_file() {
        return Ok(());
    }
    // Rename first, in case the project has an entry with the folder's own name.
    let staged = tempfile::Builder::new()
        .prefix(".priism-root-")
        .tempdir_in(dest)
        .map_err(fail)?;
    let inner = staged.path().join("source");
    fs::rename(root.path(), &inner).map_err(fail)?;
    for entry in fs::read_dir(&inner).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        fs::rename(entry.path(), dest.join(entry.file_name())).map_err(fail)?;
    }
    staged.close().map_err(fail)
}

fn materialize_git_archive(repo_path: &str, revision: &str, dest: &Path) -> Result<(), String> {
    let canonical_repo = plain_path(
        fs::canonicalize(repo_path)
            .map_err(|e| format!("Failed to resolve git repository '{repo_path}': {e}"))?,
    );

    let git_env = |cmd: &mut Command| {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
    };

    let run_git = |cwd: &Path, args: &[&str], label: &str| -> Result<Vec<u8>, String> {
        let mut cmd = Command::new("git");
        cmd.arg("-C")
            .arg(cwd)
            .arg("--no-optional-locks")
            .arg("-c")
            .arg("core.fsmonitor=false")
            .arg("-c")
            .arg("core.hooksPath=/dev/null")
            .args(args)
            .stdin(Stdio::null());
        git_env(&mut cmd);
        let output = cmd
            .output()
            .map_err(|e| format!("Failed to launch {label}: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(if detail.is_empty() {
                format!("{label} failed with status {}", output.status)
            } else {
                format!("{label} failed: {detail}")
            });
        }
        Ok(output.stdout)
    };

    let rev_spec = format!("{revision}^{{commit}}");
    let sha_bytes = run_git(
        &canonical_repo,
        &["rev-parse", "--verify", &rev_spec],
        "git rev-parse",
    )?;
    let sha = String::from_utf8_lossy(&sha_bytes).trim().to_owned();
    if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "Resolved git commit SHA '{sha}' for revision '{revision}' is invalid."
        ));
    }

    run_git(dest, &["init", "-q"], "git init")?;
    if cfg!(windows) {
        // GitHub's Windows runners check text files out with CRLF line endings.
        run_git(dest, &["config", "core.autocrlf", "true"], "git config")?;
        run_git(dest, &["config", "core.longpaths", "true"], "git config")?;
    }
    let hooks_dir = dest.join(".git/hooks");
    if hooks_dir.exists() {
        let _ = fs::remove_dir_all(&hooks_dir);
    }

    let repo_arg = canonical_repo.to_string_lossy().into_owned();
    run_git(
        dest,
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "--no-tags",
            "--depth=1",
            "--no-recurse-submodules",
            "--upload-pack=git -c uploadpack.allowAnySHA1InWant=true upload-pack",
            &repo_arg,
            &sha,
        ],
        "git fetch",
    )?;
    run_git(
        dest,
        &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
        "git checkout",
    )?;

    Ok(())
}

fn materialize_tar_gz(archive_path: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(archive_path)
        .map_err(|e| format!("Failed to open archive '{}': {e}", archive_path.display()))?;
    let decoder = GzDecoder::new(file);
    unpack_tar_bounded(decoder, dest, MAX_ARCHIVE_EXPANDED_BYTES)
}

pub(super) fn sanitize_archive_rel_path(path: &Path) -> Result<PathBuf, String> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Archive entry escapes workspace: '{}'.",
                    path.display()
                ));
            }
        }
    }
    Ok(clean)
}

pub(super) fn validate_relative_link_target(entry_rel: &Path, target: &Path) -> Result<(), String> {
    if target.is_absolute() {
        return Err(format!(
            "Archive link '{}' points to absolute path '{}'.",
            entry_rel.display(),
            target.display()
        ));
    }
    let mut depth: isize = entry_rel
        .parent()
        .map(|p| {
            p.components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .count() as isize
        })
        .unwrap_or(0);
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!(
                        "Archive link '{}' escapes workspace via '{}'.",
                        entry_rel.display(),
                        target.display()
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Archive link '{}' has invalid target '{}'.",
                    entry_rel.display(),
                    target.display()
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn unpack_tar_bounded(
    reader: impl Read,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), String> {
    let mut archive = Archive::new(reader);
    let mut total_bytes: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|e| format!("Failed to read tar archive entries: {e}"))?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("Failed to read tar entry: {e}"))?;
        let raw_path = entry
            .path()
            .map_err(|e| format!("Invalid tar entry path: {e}"))?
            .into_owned();
        let rel_path = sanitize_archive_rel_path(&raw_path)?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }
        let entry_type = entry.header().entry_type();
        let target_path = dest.join(&rel_path);

        match entry_type {
            EntryType::Directory => {
                fs::create_dir_all(&target_path).map_err(|e| {
                    format!(
                        "Failed to create directory '{}' from archive: {e}",
                        rel_path.display()
                    )
                })?;
            }
            EntryType::Regular => {
                let declared = entry.header().size().unwrap_or(0);
                if total_bytes.saturating_add(declared) > max_bytes {
                    return Err(format!(
                        "Archive expanded size exceeds {max_bytes} byte limit."
                    ));
                }
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directory for '{}': {e}",
                            rel_path.display()
                        )
                    })?;
                }
                let remaining = max_bytes.saturating_sub(total_bytes);
                let mut out_file = File::create(&target_path).map_err(|e| {
                    format!(
                        "Failed to create file '{}' from archive: {e}",
                        rel_path.display()
                    )
                })?;
                let copied = io::copy(&mut entry.by_ref().take(remaining + 1), &mut out_file)
                    .map_err(|e| {
                        format!(
                            "Failed to extract file '{}' from archive: {e}",
                            rel_path.display()
                        )
                    })?;
                if copied > remaining {
                    return Err(format!(
                        "Archive expanded size exceeds {max_bytes} byte limit."
                    ));
                }
                total_bytes = total_bytes.saturating_add(copied);

                #[cfg(unix)]
                if let Ok(mode) = entry.header().mode() {
                    use std::os::unix::fs::PermissionsExt;
                    let safe_mode = mode & 0o777;
                    let _ =
                        fs::set_permissions(&target_path, fs::Permissions::from_mode(safe_mode));
                }
            }
            EntryType::Symlink => {
                let link_target = entry
                    .link_name()
                    .map_err(|e| format!("Invalid symlink target: {e}"))?
                    .ok_or_else(|| format!("Symlink '{}' missing target.", rel_path.display()))?;
                validate_relative_link_target(&rel_path, link_target.as_ref())?;
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directory for symlink '{}': {e}",
                            rel_path.display()
                        )
                    })?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(link_target.as_ref(), &target_path).map_err(|e| {
                    format!("Failed to create symlink '{}': {e}", rel_path.display())
                })?;
            }
            EntryType::Link => {
                let link_target = entry
                    .link_name()
                    .map_err(|e| format!("Invalid hardlink target: {e}"))?
                    .ok_or_else(|| format!("Hardlink '{}' missing target.", rel_path.display()))?;
                let clean_target = sanitize_archive_rel_path(link_target.as_ref())?;
                if let Some(parent) = target_path.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent directory for hardlink '{}': {e}",
                            rel_path.display()
                        )
                    })?;
                }
                fs::hard_link(dest.join(clean_target), &target_path).map_err(|e| {
                    format!("Failed to create hardlink '{}': {e}", rel_path.display())
                })?;
            }
            EntryType::GNULongName
            | EntryType::GNULongLink
            | EntryType::XHeader
            | EntryType::XGlobalHeader => {}
            other => {
                return Err(format!(
                    "Archive entry '{}' has disallowed type {:?}.",
                    rel_path.display(),
                    other
                ));
            }
        }
    }

    Ok(())
}

/// Drops Windows' `\\?\` prefix, which Git, npm and shells do not accept.
pub(super) fn plain_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(rest) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if !rest.starts_with("UNC") {
            return PathBuf::from(rest);
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::time::Duration;

    struct ChunkedReader {
        chunks: VecDeque<(Duration, Vec<u8>)>,
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some((delay, data)) = self.chunks.pop_front() else {
                return Ok(0);
            };
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            if n < data.len() {
                self.chunks.push_front((Duration::ZERO, data[n..].to_vec()));
            }
            Ok(n)
        }
    }

    #[test]
    fn drain_with_callback_forwards_throttled_chunks_and_flushes_eof() {
        let buf = Arc::new(Mutex::new(TailBuffer::new(1024)));
        let seen = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let seen_cb = Arc::clone(&seen);
        let reader = ChunkedReader {
            chunks: VecDeque::from([
                (Duration::ZERO, b"first\n".to_vec()),
                // Inside 250ms throttle window: coalesced into the EOF flush.
                (Duration::from_millis(10), b"second\n".to_vec()),
            ]),
        };

        let handle = drain_with_callback(
            Some(reader),
            Arc::clone(&buf),
            Some(Arc::new(move |text, truncated| {
                seen_cb.lock().unwrap().push((text.to_owned(), truncated));
            })),
        );
        handle.join().unwrap();

        let events = seen.lock().unwrap().clone();
        assert_eq!(events.len(), 2, "expected initial + final EOF flush: {events:?}");
        assert_eq!(events[0], ("first\n".to_owned(), false));
        assert_eq!(events[1], ("first\nsecond\n".to_owned(), false));

        let final_buf = Arc::try_unwrap(buf).ok().unwrap().into_inner().unwrap();
        assert_eq!(final_buf.finish(), ("first\nsecond\n".to_owned(), false));
    }

    #[test]
    fn drain_with_callback_none_captures_tail_and_marks_truncated() {
        let buf = Arc::new(Mutex::new(TailBuffer::new(64)));
        let payload = vec![b'x'; 200];
        let handle = drain_with_callback(Some(Cursor::new(payload)), Arc::clone(&buf), None);
        handle.join().unwrap();

        let final_buf = Arc::try_unwrap(buf).ok().unwrap().into_inner().unwrap();
        let (text, truncated) = final_buf.finish();
        assert!(truncated);
        assert!(text.starts_with("[output truncated:"));
        assert!(text.ends_with("xxxx"));
    }
}
