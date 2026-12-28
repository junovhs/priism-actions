//! Linux isolation backend using `systemd-run --user` resource limits and
//! `/usr/bin/bwrap` sandboxing with two-phase fetch + offline-verify isolation.

use super::{
    ensure_private_dir, has_valid_marker, npm_marker_path, pip_marker_path, write_marker_atomic,
    CacheState, IsolationBackend, JobCacheLayout, PrepFailure, PrepPolicy, ToolPrepReport,
};
use crate::workflow::deps::{NpmManifests, NpmPrepSpec, PipPrepSpec};
use crate::workflow::limits::ResourceLimits;
use crate::workflow::toolchain::{ResolvedTool, ToolKind};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_LOG_BYTES: u64 = 32_768;
const PYTHON_MOUNT: &str = "/opt/priism/python";
const NODE_MOUNT: &str = "/opt/priism/node";
const NET_ETC_FILES: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/ssl",
    "/etc/ca-certificates",
];

pub struct LinuxBackend;

impl IsolationBackend for LinuxBackend {
    fn prepare_pip(
        &self,
        tool: &ResolvedTool,
        spec: &PipPrepSpec,
        cache: &JobCacheLayout,
        policy: &PrepPolicy,
    ) -> Result<ToolPrepReport, PrepFailure> {
        let marker = pip_marker_path(cache);
        let cache_hit = has_valid_marker(&marker, &spec.cache_key, &tool.resolved_version);

        if !cache_hit && !policy.allow_network_fetch {
            return Err(PrepFailure::opt_in_required(format!(
                "Python dependency cache miss (cache key {}). Re-run with --allow-network to populate the isolated cache.",
                &spec.cache_key[..spec.cache_key.len().min(12)]
            )));
        }

        let metadata_dir = tempfile::tempdir().map_err(|e| {
            PrepFailure::new(format!("Failed to create pip metadata temp dir: {e}"))
        })?;
        let mut req_text = spec.requirements.join("\n");
        if !req_text.is_empty() {
            req_text.push('\n');
        }
        fs::write(metadata_dir.path().join("requirements.txt"), req_text).map_err(|e| {
            PrepFailure::new(format!("Failed to write staged requirements.txt: {e}"))
        })?;

        let (tool_mount, tool_exe, tool_bin_dir) = sandbox_tool_paths(tool, PYTHON_MOUNT);
        let path_env = format!("{tool_bin_dir}:/usr/bin:/bin");
        let mut log = String::new();

        let staging_guard = if !cache_hit {
            let staging = tempfile::tempdir_in(&cache.root).map_err(|e| {
                PrepFailure::new(format!("Failed to create pip staging cache dir: {e}"))
            })?;
            let st_wheel = staging.path().join("wheelhouse");
            let st_http = staging.path().join("http");
            ensure_private_dir(&st_wheel).map_err(PrepFailure::new)?;
            ensure_private_dir(&st_http).map_err(PrepFailure::new)?;

            let mut cmd = build_sandbox_cmd(
                &policy.limits,
                true,
                &path_env,
                tool,
                tool_mount,
                &[
                    (metadata_dir.path(), Path::new("/metadata"), true),
                    (&st_wheel, Path::new("/cache/wheelhouse"), false),
                    (&st_http, Path::new("/cache/http"), false),
                ],
                &[
                    ("PIP_CONFIG_FILE", "/dev/null"),
                    ("PYTHONNOUSERSITE", "1"),
                    ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
                ],
            );
            cmd.args([
                "/bin/sh",
                "-ec",
                "mkdir -p /tmp/home /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data && exec \"$1\" -I -m pip wheel --wheel-dir /cache/wheelhouse --cache-dir /cache/http --no-input --disable-pip-version-check -r /metadata/requirements.txt",
                "priism-pip-fetch",
                &tool_exe,
            ]);

            let (ok, fetch_log, timed_out) = run_collected(cmd, &policy.limits)?;
            log.push_str(&fetch_log);
            if !ok {
                return Err(if timed_out {
                    PrepFailure::timed_out(format!(
                        "Python dependency fetch timed out after {}s.\n{fetch_log}",
                        policy.limits.timeout_secs
                    ))
                } else {
                    PrepFailure::new(format!("Python dependency fetch failed.\n{fetch_log}"))
                });
            }
            Some((staging, st_wheel, st_http))
        } else {
            None
        };

        let (verify_wheel, verify_http) = if let Some((_, ref sw, ref sh)) = staging_guard {
            (sw.as_path(), sh.as_path())
        } else {
            (cache.pip_wheelhouse.as_path(), cache.pip_http.as_path())
        };

        let mut verify_cmd = build_sandbox_cmd(
            &policy.limits,
            false,
            &path_env,
            tool,
            tool_mount,
            &[
                (metadata_dir.path(), Path::new("/metadata"), true),
                (verify_wheel, Path::new("/cache/wheelhouse"), true),
                (verify_http, Path::new("/cache/http"), true),
            ],
            &[
                ("PIP_CONFIG_FILE", "/dev/null"),
                ("PYTHONNOUSERSITE", "1"),
                ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
                ("PIP_NO_INDEX", "1"),
                ("PIP_FIND_LINKS", "/cache/wheelhouse"),
            ],
        );
        verify_cmd.args([
            "/bin/sh",
            "-ec",
            "mkdir -p /tmp/home /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data /tmp/venv/site-packages && exec \"$1\" -I -m pip install --target /tmp/venv/site-packages --no-index --find-links=/cache/wheelhouse --no-input --disable-pip-version-check -r /metadata/requirements.txt",
            "priism-pip-verify",
            &tool_exe,
        ]);

        let (ok, verify_log, timed_out) = run_collected(verify_cmd, &policy.limits)?;
        if !log.is_empty() && !verify_log.is_empty() {
            log.push('\n');
        }
        log.push_str(&verify_log);
        if !ok {
            return Err(if timed_out {
                PrepFailure::timed_out(format!(
                    "Python offline verification timed out after {}s.\n{verify_log}",
                    policy.limits.timeout_secs
                ))
            } else {
                PrepFailure::new(format!("Python offline verification failed.\n{verify_log}"))
            });
        }

        let cache_state = if let Some((_staging, st_wheel, st_http)) = staging_guard {
            promote_dir(&st_wheel, &cache.pip_wheelhouse).map_err(PrepFailure::new)?;
            promote_dir(&st_http, &cache.pip_http).map_err(PrepFailure::new)?;
            write_marker_atomic(
                &marker,
                ToolKind::Python,
                &spec.cache_key,
                &tool.resolved_version,
            )
            .map_err(PrepFailure::new)?;
            CacheState::Populated
        } else {
            CacheState::Hit
        };

        Ok(ToolPrepReport {
            tool: ToolKind::Python,
            requested_version: tool.requested.clone(),
            resolved_version: tool.resolved_version.clone(),
            cache_key: spec.cache_key.clone(),
            cache_dir: cache.pip_wheelhouse.clone(),
            cache_state,
            offline_verified: true,
            log,
        })
    }

    fn prepare_npm(
        &self,
        tool: &ResolvedTool,
        spec: &NpmPrepSpec,
        manifests: &NpmManifests,
        cache: &JobCacheLayout,
        policy: &PrepPolicy,
    ) -> Result<ToolPrepReport, PrepFailure> {
        let marker = npm_marker_path(cache);
        let cache_hit = has_valid_marker(&marker, &spec.cache_key, &tool.resolved_version);

        if !cache_hit && !policy.allow_network_fetch {
            return Err(PrepFailure::opt_in_required(format!(
                "Node dependency cache miss (cache key {}). Re-run with --allow-network to populate the isolated cache.",
                &spec.cache_key[..spec.cache_key.len().min(12)]
            )));
        }

        let metadata_dir = tempfile::tempdir().map_err(|e| {
            PrepFailure::new(format!("Failed to create npm metadata temp dir: {e}"))
        })?;
        fs::write(
            metadata_dir.path().join("package.json"),
            &manifests.package_json,
        )
        .map_err(|e| PrepFailure::new(format!("Failed to write staged package.json: {e}")))?;
        fs::write(
            metadata_dir.path().join("package-lock.json"),
            &manifests.package_lock_json,
        )
        .map_err(|e| PrepFailure::new(format!("Failed to write staged package-lock.json: {e}")))?;

        let (tool_mount, tool_exe, tool_bin_dir) = sandbox_tool_paths(tool, NODE_MOUNT);
        let npm_args = npm_command_args(tool, tool_mount, &tool_exe)?;
        let path_env = format!("{tool_bin_dir}:/usr/bin:/bin");
        let mut log = String::new();

        let staging_guard = if !cache_hit {
            let staging = tempfile::tempdir_in(&cache.root).map_err(|e| {
                PrepFailure::new(format!("Failed to create npm staging cache dir: {e}"))
            })?;
            let st_npm = staging.path().join("npm");
            ensure_private_dir(&st_npm).map_err(PrepFailure::new)?;

            let mut cmd = build_sandbox_cmd(
                &policy.limits,
                true,
                &path_env,
                tool,
                tool_mount,
                &[
                    (metadata_dir.path(), Path::new("/metadata"), true),
                    (&st_npm, Path::new("/cache/npm"), false),
                ],
                &[
                    ("npm_config_cache", "/cache/npm"),
                    ("npm_config_update_notifier", "false"),
                    ("npm_config_audit", "false"),
                    ("npm_config_fund", "false"),
                    ("npm_config_ignore_scripts", "true"),
                    ("npm_config_userconfig", "/tmp/home/.npmrc"),
                    ("npm_config_globalconfig", "/tmp/npm-global-rc"),
                ],
            );
            cmd.args([
                "/bin/sh",
                "-ec",
                "mkdir -p /tmp/home /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data && cp /metadata/package.json /metadata/package-lock.json /work/ && cd /work && exec \"$@\" ci --ignore-scripts --no-audit --no-fund",
                "priism-npm-fetch",
            ]);
            cmd.args(&npm_args);

            let (ok, fetch_log, timed_out) = run_collected(cmd, &policy.limits)?;
            log.push_str(&fetch_log);
            if !ok {
                return Err(if timed_out {
                    PrepFailure::timed_out(format!(
                        "Node dependency fetch timed out after {}s.\n{fetch_log}",
                        policy.limits.timeout_secs
                    ))
                } else {
                    PrepFailure::new(format!("Node dependency fetch failed.\n{fetch_log}"))
                });
            }
            Some((staging, st_npm))
        } else {
            None
        };

        let verify_npm = if let Some((_, ref sn)) = staging_guard {
            sn.as_path()
        } else {
            cache.npm_cache.as_path()
        };

        let mut verify_cmd = build_sandbox_cmd(
            &policy.limits,
            false,
            &path_env,
            tool,
            tool_mount,
            &[
                (metadata_dir.path(), Path::new("/metadata"), true),
                (verify_npm, Path::new("/cache/npm"), true),
            ],
            &[
                ("npm_config_cache", "/cache/npm"),
                ("npm_config_offline", "true"),
                ("npm_config_update_notifier", "false"),
                ("npm_config_audit", "false"),
                ("npm_config_fund", "false"),
                ("npm_config_ignore_scripts", "true"),
                ("npm_config_userconfig", "/tmp/home/.npmrc"),
                ("npm_config_globalconfig", "/tmp/npm-global-rc"),
            ],
        );
        verify_cmd.args([
            "/bin/sh",
            "-ec",
            "mkdir -p /tmp/home /tmp/xdg-cache /tmp/xdg-config /tmp/xdg-data && cp /metadata/package.json /metadata/package-lock.json /work/ && cd /work && exec \"$@\" ci --offline --ignore-scripts --no-audit --no-fund",
            "priism-npm-verify",
        ]);
        verify_cmd.args(&npm_args);

        let (ok, verify_log, timed_out) = run_collected(verify_cmd, &policy.limits)?;
        if !log.is_empty() && !verify_log.is_empty() {
            log.push('\n');
        }
        log.push_str(&verify_log);
        if !ok {
            return Err(if timed_out {
                PrepFailure::timed_out(format!(
                    "Node offline verification timed out after {}s.\n{verify_log}",
                    policy.limits.timeout_secs
                ))
            } else {
                PrepFailure::new(format!("Node offline verification failed.\n{verify_log}"))
            });
        }

        let cache_state = if let Some((_staging, st_npm)) = staging_guard {
            promote_dir(&st_npm, &cache.npm_cache).map_err(PrepFailure::new)?;
            write_marker_atomic(
                &marker,
                ToolKind::Node,
                &spec.cache_key,
                &tool.resolved_version,
            )
            .map_err(PrepFailure::new)?;
            CacheState::Populated
        } else {
            CacheState::Hit
        };

        Ok(ToolPrepReport {
            tool: ToolKind::Node,
            requested_version: tool.requested.clone(),
            resolved_version: tool.resolved_version.clone(),
            cache_key: spec.cache_key.clone(),
            cache_dir: cache.npm_cache.clone(),
            cache_state,
            offline_verified: true,
            log,
        })
    }
}

fn sandbox_tool_paths(
    tool: &ResolvedTool,
    mount_point: &'static str,
) -> (&'static str, String, String) {
    let base = if tool.is_system_usr {
        "/usr"
    } else {
        mount_point
    };
    let exe = Path::new(base).join(&tool.executable_rel);
    let bin_dir = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/usr/bin".to_owned());
    (base, exe.to_string_lossy().into_owned(), bin_dir)
}

fn npm_command_args(
    tool: &ResolvedTool,
    tool_mount: &str,
    tool_exe: &str,
) -> Result<Vec<String>, PrepFailure> {
    let Some(rel) = &tool.package_manager_rel else {
        return Err(PrepFailure::new(format!(
            "npm was not found inside resolved Node installation '{}'.",
            tool.root_dir.display()
        )));
    };
    let full = Path::new(tool_mount).join(rel);
    let full_str = full.to_string_lossy().into_owned();
    if rel.extension().and_then(|e| e.to_str()) == Some("js") {
        Ok(vec![tool_exe.to_owned(), full_str])
    } else {
        Ok(vec![full_str])
    }
}

#[allow(clippy::too_many_arguments)]
fn build_sandbox_cmd(
    limits: &ResourceLimits,
    allow_network: bool,
    path_env: &str,
    tool: &ResolvedTool,
    tool_mount: &str,
    binds: &[(&Path, &Path, bool)],
    extra_env: &[(&str, &str)],
) -> Command {
    let mut cmd = Command::new("systemd-run");
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        cmd.args(["-p", "PartOf=priism-actions.service"]);
    }
    cmd.args([
        "--user",
        "--pipe",
        "--wait",
        "--quiet",
        "--collect",
        "-p",
        &format!("RuntimeMaxSec={}", limits.timeout_secs),
        "-p",
        &format!("TasksMax={}", limits.tasks_max),
        "-p",
        "MemorySwapMax=0",
        "-p",
        &format!("CPUQuota={}00%", limits.cpu_cores),
        "-p",
        &format!("MemoryMax={}M", limits.memory_mib),
        "/usr/bin/bwrap",
        "--unshare-all",
    ]);
    if allow_network {
        cmd.arg("--share-net");
    }
    cmd.args([
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--setenv",
        "PATH",
        path_env,
        "--setenv",
        "HOME",
        "/tmp/home",
        "--setenv",
        "TMPDIR",
        "/tmp",
        "--setenv",
        "XDG_CACHE_HOME",
        "/tmp/xdg-cache",
        "--setenv",
        "XDG_CONFIG_HOME",
        "/tmp/xdg-config",
        "--setenv",
        "XDG_DATA_HOME",
        "/tmp/xdg-data",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/work",
    ]);

    if allow_network {
        for etc_path in NET_ETC_FILES {
            if Path::new(etc_path).exists() {
                cmd.args(["--ro-bind", etc_path, etc_path]);
            }
        }
        if Path::new("/etc/ssl/certs").is_dir() {
            cmd.args(["--setenv", "SSL_CERT_DIR", "/etc/ssl/certs"]);
        }
        if Path::new("/etc/ssl/certs/ca-certificates.crt").is_file() {
            cmd.args([
                "--setenv",
                "SSL_CERT_FILE",
                "/etc/ssl/certs/ca-certificates.crt",
            ]);
        }
    }

    if !tool.is_system_usr {
        cmd.arg("--ro-bind").arg(&tool.root_dir).arg(tool_mount);
    }

    for (src, dst, read_only) in binds {
        cmd.arg(if *read_only { "--ro-bind" } else { "--bind" })
            .arg(src)
            .arg(dst);
    }

    for (key, val) in extra_env {
        cmd.args(["--setenv", key, val]);
    }

    cmd.args(["--chdir", "/work"]);
    cmd
}

fn promote_dir(staging: &Path, target: &Path) -> Result<(), String> {
    let backup = target.with_file_name(format!(
        ".{}.old-{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cache"),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&backup);
    let had_existing = target.exists();
    if had_existing {
        fs::rename(target, &backup).map_err(|e| {
            format!(
                "Failed to move existing cache '{}' aside: {e}",
                target.display()
            )
        })?;
    }
    if let Err(e) = fs::rename(staging, target) {
        if had_existing {
            let _ = fs::rename(&backup, target);
        }
        return Err(format!(
            "Failed to promote staging cache '{}' to '{}': {e}",
            staging.display(),
            target.display()
        ));
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

fn run_collected(
    mut cmd: Command,
    limits: &ResourceLimits,
) -> Result<(bool, String, bool), PrepFailure> {
    let start = Instant::now();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| PrepFailure::new(format!("Failed to launch sandbox command: {e}")))?;

    fn drain(stream: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut s = stream;
            let mut buf = Vec::new();
            let _ = s.by_ref().take(MAX_LOG_BYTES).read_to_end(&mut buf);
            let mut rest = std::io::sink();
            if std::io::copy(&mut s, &mut rest).unwrap_or(0) > 0 {
                let _ = writeln!(buf, "\n[output truncated]");
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    }

    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    let status = child
        .wait()
        .map_err(|e| PrepFailure::new(format!("Failed waiting for sandbox command: {e}")))?;
    let elapsed = start.elapsed();
    let combined = format!(
        "{}{}",
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default()
    );
    let ok = status.success();
    let timed_out = !ok
        && (elapsed >= Duration::from_secs(limits.timeout_secs)
            || combined.to_ascii_lowercase().contains("timeout"));
    Ok((ok, combined, timed_out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::toolchain::HostToolResolver;
    use crate::workflow::toolchain::ToolResolver;
    use std::path::PathBuf;

    fn fake_system_tool(kind: ToolKind) -> ResolvedTool {
        ResolvedTool {
            kind,
            requested: "system".to_owned(),
            resolved_version: "0.0.0".to_owned(),
            root_dir: PathBuf::from("/usr"),
            executable_rel: PathBuf::from("bin/sh"),
            package_manager_rel: None,
            is_system_usr: true,
        }
    }

    #[test]
    fn offline_sandbox_hides_home_etc_creds_and_network_and_mounts_cache_ro() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = JobCacheLayout::for_job(tmp.path(), "test", "job1").unwrap();
        let limits = ResourceLimits {
            cpu_cores: 1,
            memory_mib: 512,
            timeout_secs: 30,
            tasks_max: 64,
        };
        let tool = fake_system_tool(ToolKind::Python);

        let mut cmd = build_sandbox_cmd(
            &limits,
            false,
            "/usr/bin:/bin",
            &tool,
            PYTHON_MOUNT,
            &[(&cache.pip_wheelhouse, Path::new("/cache/wheelhouse"), true)],
            &[],
        );
        cmd.env("GH_TOKEN", "secret-gh-token")
            .env("GITHUB_TOKEN", "secret-github-token")
            .env("SSH_AUTH_SOCK", "/tmp/fake-ssh.sock")
            .env("NPM_TOKEN", "secret-npm-token");
        cmd.args([
            "/bin/sh",
            "-ec",
            r#"
set -e
test ! -e /home
test ! -e /etc/passwd
test ! -e /etc/resolv.conf
test "$HOME" = "/tmp/home"
test -z "${GH_TOKEN:-}"
test -z "${GITHUB_TOKEN:-}"
test -z "${SSH_AUTH_SOCK:-}"
test -z "${NPM_TOKEN:-}"
test ! -e "$HOME/.npmrc"
test ! -e "$HOME/.pypirc"
test ! -e "$HOME/.netrc"
# /cache/wheelhouse must be read-only
if touch /cache/wheelhouse/should_fail 2>/dev/null; then
  echo "cache was writable!" >&2
  exit 1
fi
# /proc/net/route must have header only (zero routes = no network)
routes=$(wc -l < /proc/net/route)
test "$routes" -le 1
echo "OFFLINE_SANDBOX_OK"
"#,
        ]);

        let (ok, log, timed_out) = run_collected(cmd, &limits).unwrap();
        assert!(!timed_out);
        assert!(ok, "sandbox check failed:\n{log}");
        assert!(log.contains("OFFLINE_SANDBOX_OK"));
    }

    #[test]
    fn online_sandbox_mounts_only_metadata_and_minimal_etc_no_home() {
        let tmp = tempfile::tempdir().unwrap();
        let meta = tmp.path().join("meta");
        fs::create_dir_all(&meta).unwrap();
        fs::write(meta.join("requirements.txt"), "pytest==8.3.3\n").unwrap();
        let limits = ResourceLimits {
            cpu_cores: 1,
            memory_mib: 512,
            timeout_secs: 30,
            tasks_max: 64,
        };
        let tool = fake_system_tool(ToolKind::Python);

        let mut cmd = build_sandbox_cmd(
            &limits,
            true,
            "/usr/bin:/bin",
            &tool,
            PYTHON_MOUNT,
            &[(&meta, Path::new("/metadata"), true)],
            &[],
        );
        cmd.args([
            "/bin/sh",
            "-ec",
            r#"
set -e
test ! -e /home
test ! -e /etc/passwd
test -f /metadata/requirements.txt
test -e /etc/resolv.conf
if touch /metadata/nope 2>/dev/null; then
  echo "metadata was writable!" >&2
  exit 1
fi
echo "ONLINE_SANDBOX_OK"
"#,
        ]);

        let (ok, log, timed_out) = run_collected(cmd, &limits).unwrap();
        assert!(!timed_out);
        assert!(ok, "online sandbox check failed:\n{log}");
        assert!(log.contains("ONLINE_SANDBOX_OK"));
    }

    #[test]
    fn relocatable_host_python_and_node_mounted_ro_without_home() {
        let resolver = HostToolResolver::new();
        let limits = ResourceLimits {
            cpu_cores: 1,
            memory_mib: 512,
            timeout_secs: 30,
            tasks_max: 64,
        };

        if let Ok(py) = resolver.resolve(ToolKind::Python, "3.12") {
            let (mount, exe, bin_dir) = sandbox_tool_paths(&py, PYTHON_MOUNT);
            let path_env = format!("{bin_dir}:/usr/bin:/bin");
            let mut cmd = build_sandbox_cmd(&limits, false, &path_env, &py, mount, &[], &[]);
            cmd.args([
                "/bin/sh",
                "-ec",
                &format!(
                    "test ! -e /home && if touch '{mount}/ro_test' 2>/dev/null; then exit 1; fi && '{exe}' --version"
                ),
            ]);
            let (ok, log, _) = run_collected(cmd, &limits).unwrap();
            assert!(ok, "python ro mount test failed:\n{log}");
            assert!(
                log.contains("Python 3.12"),
                "unexpected python output: {log}"
            );
        }

        if let Ok(node) = resolver.resolve(ToolKind::Node, "24") {
            let (mount, exe, bin_dir) = sandbox_tool_paths(&node, NODE_MOUNT);
            let path_env = format!("{bin_dir}:/usr/bin:/bin");
            let mut cmd = build_sandbox_cmd(&limits, false, &path_env, &node, mount, &[], &[]);
            cmd.args([
                "/bin/sh",
                "-ec",
                &format!(
                    "test ! -e /home && if touch '{mount}/ro_test' 2>/dev/null; then exit 1; fi && '{exe}' --version"
                ),
            ]);
            let (ok, log, _) = run_collected(cmd, &limits).unwrap();
            assert!(ok, "node ro mount test failed:\n{log}");
            assert!(log.contains("v24"), "unexpected node output: {log}");
        }
    }

    #[test]
    fn runtime_max_sec_timeout_stops_runaway_sandbox() {
        let limits = ResourceLimits {
            cpu_cores: 1,
            memory_mib: 256,
            timeout_secs: 1,
            tasks_max: 32,
        };
        let tool = fake_system_tool(ToolKind::Python);
        let mut cmd = build_sandbox_cmd(
            &limits,
            false,
            "/usr/bin:/bin",
            &tool,
            PYTHON_MOUNT,
            &[],
            &[],
        );
        cmd.args(["/bin/sh", "-ec", "sleep 10"]);

        let (ok, _log, timed_out) = run_collected(cmd, &limits).unwrap();
        assert!(!ok, "runaway command should have been killed");
        assert!(timed_out, "expected timed_out=true from RuntimeMaxSec=1");
    }
}
