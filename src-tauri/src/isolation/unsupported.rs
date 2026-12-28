//! Fail-closed isolation backend for non-Linux hosts (until ISS-21).

use super::{IsolationBackend, JobCacheLayout, PrepFailure, PrepPolicy, ToolPrepReport};
use crate::workflow::deps::{NpmManifests, NpmPrepSpec, PipPrepSpec};
use crate::workflow::toolchain::ResolvedTool;

pub struct UnsupportedBackend;

impl IsolationBackend for UnsupportedBackend {
    fn prepare_pip(
        &self,
        _tool: &ResolvedTool,
        _spec: &PipPrepSpec,
        _cache: &JobCacheLayout,
        _policy: &PrepPolicy,
    ) -> Result<ToolPrepReport, PrepFailure> {
        Err(PrepFailure::new(
            "Isolated dependency preparation is only supported on Linux hosts.",
        ))
    }

    fn prepare_npm(
        &self,
        _tool: &ResolvedTool,
        _spec: &NpmPrepSpec,
        _manifests: &NpmManifests,
        _cache: &JobCacheLayout,
        _policy: &PrepPolicy,
    ) -> Result<ToolPrepReport, PrepFailure> {
        Err(PrepFailure::new(
            "Isolated dependency preparation is only supported on Linux hosts.",
        ))
    }
}
