//! Runs a Windows step in an app container, using Microsoft's MXC library.
//!
//! The runner starts this program again as `--jailed-step SPEC` inside the
//! step's Job Object, and that copy starts the container. The container is then
//! in the same Job Object, so the same limits and cleanup cover it.
//!
//! The container can only use the folders in its spec and Windows' own files.
//! It cannot reach services on this computer or the local network, and can
//! reach the internet only when the run allows it.

use mxc_sdk::v1::{
    self, ContainerRequest, Containment, FilesystemPolicy, NetworkAction, NetworkEgressPolicy,
    NetworkIngressPolicy, NetworkPolicy, SpawnExtendedOptions, SpawnStdio, UiPolicy, WaitResult,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{
    DefineDosDeviceW, GetLogicalDrives, QueryDosDeviceW, DDD_EXACT_MATCH_ON_REMOVE,
    DDD_REMOVE_DEFINITION,
};

pub const COMMAND: &str = "--jailed-step";

#[derive(Serialize, Deserialize)]
pub struct JailSpec {
    pub command_line: String,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub readonly: Vec<String>,
    pub readwrite: Vec<String>,
    pub internet: bool,
    /// Written only when the jail could not start, so that is never mistaken
    /// for the project's own failure. The step cannot write here.
    pub error_file: PathBuf,
}

/// Why this computer cannot run jailed jobs, if it cannot.
pub fn unavailable() -> Option<String> {
    let support = v1::platform_support();
    (!support.is_supported).then(|| {
        format!(
            "This version of Windows cannot run jobs in a jail{} Update Windows. If you trust this project, you can run it without the jail by adding --unsandboxed.",
            support.reason.map_or_else(|| ".".to_owned(), |r| format!(": {r}."))
        )
    })
}

/// The `--jailed-step` command. Returns the step's exit code.
pub fn run_cli(args: &[String]) -> i32 {
    let spec: JailSpec = match args
        .first()
        .ok_or_else(|| "No spec was given.".to_owned())
        .and_then(|path| fs::read(path).map_err(|e| e.to_string()))
        .and_then(|data| serde_json::from_slice(&data).map_err(|e| e.to_string()))
    {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("Failed to read the jail settings: {e}");
            return 1;
        }
    };
    let error_file = spec.error_file.clone();
    match start(spec) {
        Ok(code) => code,
        Err(e) => {
            let _ = fs::write(error_file, &e);
            1
        }
    }
}

fn start(spec: JailSpec) -> Result<i32, String> {
    let deny = Some(NetworkAction::Deny);
    let egress = if spec.internet {
        Some(NetworkAction::Allow)
    } else {
        deny
    };
    let mut request = ContainerRequest::new(spec.command_line);
    request.containment = Containment::ProcessContainer(Default::default());
    request.working_directory = Some(spec.cwd);
    request.environment = Some(spec.env);
    request.inherit_default_environment = Some(false);
    request.filesystem = Some(FilesystemPolicy {
        readonly_paths: spec.readonly,
        readwrite_paths: spec.readwrite,
        ..Default::default()
    });
    request.network = Some(NetworkPolicy {
        egress: Some(NetworkEgressPolicy {
            default: egress,
            ..Default::default()
        }),
        ingress: Some(NetworkIngressPolicy {
            default: deny,
            host_loopback: deny,
        }),
        ..Default::default()
    });
    // Windows can open, but the clipboard and other apps are out of reach.
    request.ui = Some(UiPolicy {
        disable: false,
        ..Default::default()
    });
    let mut options = SpawnExtendedOptions::default();
    options.stdio = SpawnStdio::Inherit;
    let mut process =
        v1::spawn_with_extended_options(request, options).map_err(|e| e.to_string())?;
    match process.wait().map_err(|e| e.to_string())? {
        WaitResult::Exited(code) => Ok(code),
        WaitResult::TimedOut => Err("The jail stopped the step.".to_owned()),
    }
}

/// A drive letter for the job's folder. Many tools look at every parent of the
/// folder they work in, and the jail blocks the parents of a normal folder.
pub struct JobDrive {
    letter: char,
    target: Vec<u16>,
}

impl JobDrive {
    pub fn new(folder: &Path) -> io::Result<Self> {
        let target = wide(&folder.to_string_lossy());
        // SAFETY: takes no arguments.
        let used = unsafe { GetLogicalDrives() };
        for letter in ('G'..='Z').rev() {
            if used & (1 << (letter as u8 - b'A')) != 0 {
                continue;
            }
            let device = wide(&format!("{letter}:"));
            // SAFETY: both strings end in a null and outlive the call.
            if unsafe { DefineDosDeviceW(0, device.as_ptr(), target.as_ptr()) } == 0 {
                continue;
            }
            let drive = Self {
                letter,
                target: target.clone(),
            };
            // Another job may have taken the letter at the same moment. Windows
            // then lists both folders, and dropping `drive` removes only ours.
            if drive.mappings() == 1 {
                return Ok(drive);
            }
        }
        Err(io::Error::other("No drive letter is free."))
    }

    pub fn root(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", self.letter))
    }

    fn mappings(&self) -> usize {
        let device = wide(&format!("{}:", self.letter));
        let mut names = [0u16; 4096];
        // SAFETY: the buffer's length is passed and the name ends in a null.
        let len = unsafe {
            QueryDosDeviceW(device.as_ptr(), names.as_mut_ptr(), names.len() as u32) as usize
        };
        names[..len]
            .split(|c| *c == 0)
            .filter(|name| !name.is_empty())
            .count()
    }
}

impl Drop for JobDrive {
    fn drop(&mut self) {
        let device = wide(&format!("{}:", self.letter));
        // SAFETY: both strings end in a null and outlive the call.
        unsafe {
            DefineDosDeviceW(
                DDD_REMOVE_DEFINITION | DDD_EXACT_MATCH_ON_REMOVE,
                device.as_ptr(),
                self.target.as_ptr(),
            )
        };
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
