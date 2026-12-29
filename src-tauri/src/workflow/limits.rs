//! OS-independent resource limits for isolated workflow execution and dependency prep.

use serde::{Deserialize, Serialize};

pub const MIN_CPU_CORES: u32 = 1;
pub const MAX_CPU_CORES: u32 = 64;
pub const MIN_MEMORY_MIB: u32 = 256;
pub const MAX_MEMORY_MIB: u32 = 65_536;
pub const MIN_TIMEOUT_SECS: u64 = 1;
pub const MAX_TIMEOUT_SECS: u64 = 21_600;
pub const MIN_TASKS_MAX: u32 = 16;
pub const MAX_TASKS_MAX: u32 = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLimits {
    pub cpu_cores: u32,
    pub memory_mib: u32,
    pub timeout_secs: u64,
    pub tasks_max: u32,
}

impl ResourceLimits {
    /// Maps the app's older resource levels (0, 1, 2) to concrete limits.
    /// Higher indices are clamped to level 2.
    #[allow(dead_code)] // Legacy runner level mapping; wired in ISS-17.
    pub fn from_level(level: usize) -> Self {
        let cores = [1u32, 2, 4][level.min(2)];
        Self {
            cpu_cores: cores,
            memory_mib: cores * 1024,
            timeout_secs: 300,
            tasks_max: 128,
        }
    }

    /// UI budget presets (0 = 1 CPU / 2 GiB, 1 = 2 CPU / 4 GiB, 2 = 4 CPU / 8 GiB, 900s timeout).
    pub fn from_workflow_level(level: usize) -> Self {
        match level.min(2) {
            0 => Self {
                cpu_cores: 1,
                memory_mib: 2048,
                timeout_secs: 900,
                tasks_max: 256,
            },
            1 => Self {
                cpu_cores: 2,
                memory_mib: 4096,
                timeout_secs: 900,
                tasks_max: 256,
            },
            _ => Self {
                cpu_cores: 4,
                memory_mib: 8192,
                timeout_secs: 900,
                tasks_max: 512,
            },
        }
    }

    /// Default limits for workflow dependency prep and job execution.
    /// Uses a 15-minute timeout rather than assuming 5 minutes.
    pub fn workflow_default() -> Self {
        Self {
            cpu_cores: 2,
            memory_mib: 4096,
            timeout_secs: 900,
            tasks_max: 256,
        }
    }

    /// Returns effective limits for a specific job.
    /// Workflows may narrow the timeout budget via `timeout-minutes`, never exceed it.
    pub fn effective_for_job(&self, job_timeout_minutes: Option<u32>) -> Self {
        let mut effective = self.clone();
        if let Some(minutes) = job_timeout_minutes {
            let job_secs = u64::from(minutes).saturating_mul(60);
            effective.timeout_secs = effective.timeout_secs.min(job_secs);
        }
        effective
    }

    /// Validates that all resource limits are within safe supported bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !(MIN_CPU_CORES..=MAX_CPU_CORES).contains(&self.cpu_cores) {
            return Err(format!(
                "cpu_cores ({}) must be between {MIN_CPU_CORES} and {MAX_CPU_CORES}.",
                self.cpu_cores
            ));
        }
        if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&self.memory_mib) {
            return Err(format!(
                "memory_mib ({}) must be between {MIN_MEMORY_MIB} and {MAX_MEMORY_MIB}.",
                self.memory_mib
            ));
        }
        if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&self.timeout_secs) {
            return Err(format!(
                "timeout_secs ({}) must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}.",
                self.timeout_secs
            ));
        }
        if !(MIN_TASKS_MAX..=MAX_TASKS_MAX).contains(&self.tasks_max) {
            return Err(format!(
                "tasks_max ({}) must be between {MIN_TASKS_MAX} and {MAX_TASKS_MAX}.",
                self.tasks_max
            ));
        }
        Ok(())
    }
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self::workflow_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_level_matches_legacy_budgets_and_clamps() {
        assert_eq!(
            ResourceLimits::from_level(0),
            ResourceLimits {
                cpu_cores: 1,
                memory_mib: 1024,
                timeout_secs: 300,
                tasks_max: 128,
            }
        );
        assert_eq!(
            ResourceLimits::from_level(1),
            ResourceLimits {
                cpu_cores: 2,
                memory_mib: 2048,
                timeout_secs: 300,
                tasks_max: 128,
            }
        );
        assert_eq!(
            ResourceLimits::from_level(2),
            ResourceLimits {
                cpu_cores: 4,
                memory_mib: 4096,
                timeout_secs: 300,
                tasks_max: 128,
            }
        );
        assert_eq!(ResourceLimits::from_level(9), ResourceLimits::from_level(2));
    }

    #[test]
    fn from_workflow_level_maps_presets_and_clamps() {
        assert_eq!(
            ResourceLimits::from_workflow_level(0),
            ResourceLimits {
                cpu_cores: 1,
                memory_mib: 2048,
                timeout_secs: 900,
                tasks_max: 256,
            }
        );
        assert_eq!(
            ResourceLimits::from_workflow_level(1),
            ResourceLimits {
                cpu_cores: 2,
                memory_mib: 4096,
                timeout_secs: 900,
                tasks_max: 256,
            }
        );
        assert_eq!(
            ResourceLimits::from_workflow_level(2),
            ResourceLimits {
                cpu_cores: 4,
                memory_mib: 8192,
                timeout_secs: 900,
                tasks_max: 512,
            }
        );
        assert_eq!(
            ResourceLimits::from_workflow_level(99),
            ResourceLimits::from_workflow_level(2)
        );
        for level in 0..=2 {
            ResourceLimits::from_workflow_level(level).validate().unwrap();
        }
    }

    #[test]
    fn workflow_default_is_valid_and_not_five_minutes() {
        let limits = ResourceLimits::workflow_default();
        assert_eq!(limits.cpu_cores, 2);
        assert_eq!(limits.memory_mib, 4096);
        assert_eq!(limits.timeout_secs, 900);
        assert_eq!(limits.tasks_max, 256);
        limits.validate().unwrap();
    }

    #[test]
    fn effective_for_job_only_narrows_timeout() {
        let budget = ResourceLimits::workflow_default();
        assert_eq!(budget.effective_for_job(None).timeout_secs, 900);
        assert_eq!(budget.effective_for_job(Some(5)).timeout_secs, 300);
        assert_eq!(budget.effective_for_job(Some(15)).timeout_secs, 900);
        assert_eq!(budget.effective_for_job(Some(60)).timeout_secs, 900);
        assert_eq!(budget.effective_for_job(Some(0)).timeout_secs, 0);
        assert!(budget.effective_for_job(Some(0)).validate().is_err());

        let narrowed = budget.effective_for_job(Some(5));
        assert_eq!(narrowed.cpu_cores, budget.cpu_cores);
        assert_eq!(narrowed.memory_mib, budget.memory_mib);
        assert_eq!(narrowed.tasks_max, budget.tasks_max);
    }

    #[test]
    fn validate_rejects_out_of_bounds_values() {
        let base = ResourceLimits::workflow_default();

        let mut bad = base.clone();
        bad.cpu_cores = 0;
        assert!(bad.validate().is_err());
        bad.cpu_cores = MAX_CPU_CORES + 1;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.memory_mib = MIN_MEMORY_MIB - 1;
        assert!(bad.validate().is_err());
        bad.memory_mib = MAX_MEMORY_MIB + 1;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.timeout_secs = 0;
        assert!(bad.validate().is_err());
        bad.timeout_secs = MAX_TIMEOUT_SECS + 1;
        assert!(bad.validate().is_err());

        let mut bad = base;
        bad.tasks_max = MIN_TASKS_MAX - 1;
        assert!(bad.validate().is_err());
        bad.tasks_max = MAX_TASKS_MAX + 1;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn json_round_trip() {
        let limits = ResourceLimits::workflow_default();
        let json = serde_json::to_string(&limits).unwrap();
        let parsed: ResourceLimits = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, limits);
    }
}
