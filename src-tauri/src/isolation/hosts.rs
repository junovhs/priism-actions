//! Host OS registry and dispatch classification for cross-OS workflow execution.

use crate::workflow::HostOs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostDispatch {
    LocalNative,
    RemoteAdapter(PathBuf),
    MissingHost { required: HostOs, local: HostOs },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRegistry {
    pub local_os: HostOs,
    /// Configured remote adapter executables keyed by canonical OS label
    /// (`"linux"`, `"windows"`, `"macos"`).
    #[serde(default)]
    pub remote_adapters: BTreeMap<String, PathBuf>,
}

impl Default for HostRegistry {
    fn default() -> Self {
        Self {
            local_os: Self::local_os(),
            remote_adapters: BTreeMap::new(),
        }
    }
}

impl HostRegistry {
    /// Detects the current host OS from `std::env::consts::OS`.
    pub fn local_os() -> HostOs {
        match std::env::consts::OS {
            "linux" => HostOs::Linux,
            "windows" => HostOs::Windows,
            "macos" => HostOs::Macos,
            _ => HostOs::Unsupported,
        }
    }

    /// Creates a registry for a specific local OS and optional remote adapters.
    #[allow(dead_code)] // Used by unit tests and CLI/adapter wiring in ISS-21 Task 3.
    pub fn with_local_os(local_os: HostOs, remote_adapters: BTreeMap<String, PathBuf>) -> Self {
        Self {
            local_os,
            remote_adapters,
        }
    }

    /// Canonical map key for a `HostOs`.
    pub fn os_key(os: HostOs) -> &'static str {
        match os {
            HostOs::Linux => "linux",
            HostOs::Windows => "windows",
            HostOs::Macos => "macos",
            HostOs::Unsupported => "unsupported",
        }
    }

    /// Returns the configured remote adapter path for `os`, if any.
    pub fn adapter_for(&self, os: HostOs) -> Option<&Path> {
        self.remote_adapters
            .get(Self::os_key(os))
            .map(PathBuf::as_path)
    }

    /// Classifies how a job requiring `required` should be dispatched.
    pub fn dispatch(&self, required: HostOs) -> HostDispatch {
        if required == HostOs::Unsupported {
            return HostDispatch::MissingHost {
                required,
                local: self.local_os,
            };
        }
        if required == self.local_os {
            return HostDispatch::LocalNative;
        }
        if let Some(adapter) = self.adapter_for(required) {
            return HostDispatch::RemoteAdapter(adapter.to_path_buf());
        }
        HostDispatch::MissingHost {
            required,
            local: self.local_os,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_local_remote_and_missing_honestly() {
        let mut adapters = BTreeMap::new();
        adapters.insert(
            "windows".to_owned(),
            PathBuf::from("/usr/local/bin/win-adapter"),
        );
        let reg = HostRegistry::with_local_os(HostOs::Linux, adapters);

        assert_eq!(reg.dispatch(HostOs::Linux), HostDispatch::LocalNative);
        assert_eq!(
            reg.dispatch(HostOs::Windows),
            HostDispatch::RemoteAdapter(PathBuf::from("/usr/local/bin/win-adapter"))
        );
        assert_eq!(
            reg.dispatch(HostOs::Macos),
            HostDispatch::MissingHost {
                required: HostOs::Macos,
                local: HostOs::Linux,
            }
        );
        assert_eq!(
            reg.dispatch(HostOs::Unsupported),
            HostDispatch::MissingHost {
                required: HostOs::Unsupported,
                local: HostOs::Linux,
            }
        );
    }
}
