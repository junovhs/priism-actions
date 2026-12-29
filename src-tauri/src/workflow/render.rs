//! Deterministic text and JSON formatters for workflow dry-run plans.

use super::{
    CheckoutSpec, Diagnostic, DiagnosticCode, HostOs, JobPlan, RunDefaults, Severity, StepKind,
    StepPlan, ToolSetupSpec, TriggerFilters, TriggerSpec, WorkflowPlan, WorkflowSource,
};
use std::collections::BTreeMap;
use std::fmt::Write;

pub fn format_plan_json(plan: &WorkflowPlan) -> Result<String, String> {
    serde_json::to_string_pretty(plan)
        .map_err(|e| format!("Failed to serialize workflow plan to JSON: {e}"))
}

pub fn format_plan_text(plan: &WorkflowPlan) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Workflow Dry-Run Plan (schema v{})",
        plan.schema_version
    );
    let _ = writeln!(
        out,
        "Status: {}",
        if plan.launchable {
            "launchable"
        } else {
            "rejected (not launchable)"
        }
    );
    let _ = writeln!(out, "Source: {}", format_source(&plan.source));
    let _ = writeln!(out, "SHA-256: {}", plan.sha256);
    if let Some(name) = &plan.name {
        let _ = writeln!(out, "Name: {name}");
    }

    if plan.triggers.is_empty() {
        let _ = writeln!(out, "Triggers: none");
    } else {
        let _ = writeln!(out, "Triggers ({}):", plan.triggers.len());
        for trigger in &plan.triggers {
            let _ = writeln!(out, "  - {}", format_trigger(trigger));
        }
    }

    if !plan.permissions.is_empty() {
        let _ = writeln!(out, "Permissions:");
        write_kv_map(&mut out, &plan.permissions, "  ", ": ");
    }

    if !plan.env.is_empty() {
        let _ = writeln!(out, "Env:");
        write_kv_map(&mut out, &plan.env, "  ", "=");
    }

    write_defaults(&mut out, &plan.defaults, "");

    let _ = writeln!(out, "Jobs ({}):", plan.jobs.len());
    for job in &plan.jobs {
        write_job(&mut out, job);
    }

    if plan.diagnostics.is_empty() {
        let _ = writeln!(out, "Diagnostics: none");
    } else {
        let _ = writeln!(out, "Diagnostics ({}):", plan.diagnostics.len());
        for diag in &plan.diagnostics {
            write_diagnostic(&mut out, diag);
        }
    }

    out
}

fn format_source(source: &WorkflowSource) -> String {
    match source {
        WorkflowSource::GitSnapshot {
            repo_path,
            revision,
            workflow_path,
        } => format!("git {repo_path}@{revision}:{workflow_path}"),
        WorkflowSource::Archive {
            archive_path,
            workflow_path,
        } => format!("archive {archive_path}:{workflow_path}"),
        WorkflowSource::File { path } => format!("file {path}"),
        WorkflowSource::Inline { workflow_path } => format!("inline {workflow_path}"),
    }
}

fn format_trigger(trigger: &TriggerSpec) -> String {
    match trigger {
        TriggerSpec::Push(filters) => format_filtered_trigger("push", filters),
        TriggerSpec::PullRequest(filters) => format_filtered_trigger("pull_request", filters),
        TriggerSpec::WorkflowDispatch { inputs } => {
            if inputs.is_empty() {
                "workflow_dispatch".to_owned()
            } else {
                let keys: Vec<&str> = inputs.keys().map(String::as_str).collect();
                format!("workflow_dispatch (inputs: {})", keys.join(", "))
            }
        }
        TriggerSpec::Schedule { crons } => {
            if crons.is_empty() {
                "schedule".to_owned()
            } else {
                format!("schedule (crons: {})", crons.join(", "))
            }
        }
        TriggerSpec::Unsupported { event_name } => format!("{event_name} (unsupported)"),
    }
}

fn format_filtered_trigger(event: &str, filters: &TriggerFilters) -> String {
    let mut parts = Vec::new();
    if !filters.branches.is_empty() {
        parts.push(format!("branches: [{}]", filters.branches.join(", ")));
    }
    if !filters.branches_ignore.is_empty() {
        parts.push(format!(
            "branches-ignore: [{}]",
            filters.branches_ignore.join(", ")
        ));
    }
    if !filters.tags.is_empty() {
        parts.push(format!("tags: [{}]", filters.tags.join(", ")));
    }
    if !filters.tags_ignore.is_empty() {
        parts.push(format!("tags-ignore: [{}]", filters.tags_ignore.join(", ")));
    }
    if !filters.paths.is_empty() {
        parts.push(format!("paths: [{}]", filters.paths.join(", ")));
    }
    if !filters.paths_ignore.is_empty() {
        parts.push(format!(
            "paths-ignore: [{}]",
            filters.paths_ignore.join(", ")
        ));
    }
    if !filters.types.is_empty() {
        parts.push(format!("types: [{}]", filters.types.join(", ")));
    }
    if parts.is_empty() {
        event.to_owned()
    } else {
        format!("{event} ({})", parts.join("; "))
    }
}

fn format_host_os(host_os: HostOs) -> &'static str {
    match host_os {
        HostOs::Linux => "linux",
        HostOs::Windows => "windows",
        HostOs::Macos => "macos",
        HostOs::Unsupported => "unsupported",
    }
}

fn write_kv_map(out: &mut String, map: &BTreeMap<String, String>, indent: &str, sep: &str) {
    for (k, v) in map {
        let _ = writeln!(out, "{indent}{k}{sep}{v}");
    }
}

fn write_defaults(out: &mut String, defaults: &RunDefaults, indent: &str) {
    let mut parts = Vec::new();
    if let Some(shell) = &defaults.shell {
        parts.push(format!("shell={shell}"));
    }
    if let Some(wd) = &defaults.working_directory {
        parts.push(format!("working-directory={wd}"));
    }
    if !parts.is_empty() {
        let _ = writeln!(out, "{indent}Defaults: {}", parts.join(", "));
    }
}

fn write_job(out: &mut String, job: &JobPlan) {
    let status = if job.launchable {
        "launchable"
    } else {
        "rejected"
    };
    match &job.name {
        Some(name) => {
            let _ = writeln!(out, "  Job: {} ({name}) [{status}]", job.id);
        }
        None => {
            let _ = writeln!(out, "  Job: {} [{status}]", job.id);
        }
    }

    let runner_labels = if job.runner.labels.is_empty() {
        "(none)".to_owned()
    } else {
        job.runner.labels.join(", ")
    };
    let _ = writeln!(
        out,
        "    Runner: {runner_labels} ({})",
        format_host_os(job.runner.host_os)
    );
    if !job.needs.is_empty() {
        let _ = writeln!(out, "    Needs: {}", job.needs.join(", "));
    }
    if let Some(cond) = &job.condition {
        let _ = writeln!(out, "    If: {cond}");
    }
    if !job.permissions.is_empty() {
        let _ = writeln!(out, "    Permissions:");
        write_kv_map(out, &job.permissions, "      ", ": ");
    }
    if !job.env.is_empty() {
        let _ = writeln!(out, "    Env:");
        write_kv_map(out, &job.env, "      ", "=");
    }
    write_defaults(out, &job.defaults, "    ");
    if let Some(timeout) = job.timeout_minutes {
        let _ = writeln!(out, "    Timeout: {timeout}m");
    }
    if let Some(checkout) = &job.checkout {
        let _ = writeln!(out, "    Checkout: {}", format_checkout(checkout));
    }
    if !job.tool_setups.is_empty() {
        let _ = writeln!(out, "    Tool setups:");
        for setup in &job.tool_setups {
            let _ = writeln!(out, "      - {}", format_tool_setup(setup));
        }
    }
    let _ = writeln!(out, "    Steps ({}):", job.steps.len());
    for step in &job.steps {
        write_step(out, step);
    }
}

fn format_checkout(checkout: &CheckoutSpec) -> String {
    let mut parts = vec![checkout.action.raw.clone()];
    if let Some(r) = &checkout.ref_name {
        parts.push(format!("ref={r}"));
    }
    if let Some(p) = &checkout.path {
        parts.push(format!("path={p}"));
    }
    if let Some(depth) = checkout.fetch_depth {
        parts.push(format!("fetch-depth={depth}"));
    }
    if let Some(sub) = &checkout.submodules {
        parts.push(format!("submodules={sub}"));
    }
    if let Some(persist) = checkout.persist_credentials {
        parts.push(format!("persist-credentials={persist}"));
    }
    parts.join(", ")
}

fn format_tool_setup(setup: &ToolSetupSpec) -> String {
    match setup {
        ToolSetupSpec::Python(spec) => format_setup_details(
            "python",
            &spec.python_version,
            &spec.action.raw,
            spec.cache.as_deref(),
            spec.cache_dependency_path.as_deref(),
        ),
        ToolSetupSpec::Node(spec) => format_setup_details(
            "node",
            &spec.node_version,
            &spec.action.raw,
            spec.cache.as_deref(),
            spec.cache_dependency_path.as_deref(),
        ),
        ToolSetupSpec::Rust(spec) => {
            let mut extras = vec![spec.action.raw.clone()];
            if !spec.targets.is_empty() {
                extras.push(format!("targets={}", spec.targets.join(",")));
            }
            if !spec.components.is_empty() {
                extras.push(format!("components={}", spec.components.join(",")));
            }
            format!("rust {} ({})", spec.toolchain, extras.join(", "))
        }
        ToolSetupSpec::Go(spec) => format_go_setup(spec),
        ToolSetupSpec::Uv(spec) => format_uv_setup(spec),
        ToolSetupSpec::InstallTools(spec) => format_install_action(spec),
    }
}

fn format_go_setup(spec: &super::SetupGoSpec) -> String {
    let mut extras = vec![spec.action.raw.clone()];
    if let Some(file) = &spec.go_version_file {
        extras.push(format!("go-version-file={file}"));
    }
    if let Some(cache) = spec.cache {
        extras.push(format!("cache={cache}"));
    }
    if let Some(path) = &spec.cache_dependency_path {
        extras.push(format!("cache-dependency-path={path}"));
    }
    let version = spec.go_version.as_deref().unwrap_or("default");
    format!("go {version} ({})", extras.join(", "))
}

fn format_uv_setup(spec: &super::SetupUvSpec) -> String {
    let mut extras = vec![spec.action.raw.clone()];
    if let Some(py) = &spec.python_version {
        extras.push(format!("python-version={py}"));
    }
    if let Some(cache) = spec.enable_cache {
        extras.push(format!("enable-cache={cache}"));
    }
    if let Some(glob) = &spec.cache_dependency_glob {
        extras.push(format!("cache-dependency-glob={glob}"));
    }
    if spec.activate_environment {
        extras.push("activate-environment=true".to_owned());
    }
    if let Some(wd) = &spec.working_directory {
        extras.push(format!("working-directory={wd}"));
    }
    let version = spec.version.as_deref().unwrap_or("default");
    format!("uv {version} ({})", extras.join(", "))
}

fn format_install_action(spec: &super::InstallActionSpec) -> String {
    let tools: Vec<String> = spec
        .tools
        .iter()
        .map(|t| match &t.version {
            Some(v) => format!("{}@{v}", t.name),
            None => t.name.clone(),
        })
        .collect();
    format!("tools {} ({})", tools.join(","), spec.action.raw)
}

fn format_setup_details(
    tool: &str,
    version: &str,
    action_raw: &str,
    cache: Option<&str>,
    cache_dep_path: Option<&str>,
) -> String {
    let mut extras = vec![action_raw.to_owned()];
    if let Some(cache) = cache {
        extras.push(format!("cache={cache}"));
    }
    if let Some(path) = cache_dep_path {
        extras.push(format!("cache-dependency-path={path}"));
    }
    format!("{tool} {version} ({})", extras.join(", "))
}

fn write_step(out: &mut String, step: &StepPlan) {
    let mut header = format!("      [{}]", step.index);
    if let Some(name) = &step.name {
        let _ = write!(header, " {name}");
    }
    if let Some(id) = &step.id {
        let _ = write!(header, " (id={id})");
    }
    let _ = writeln!(out, "{header}");

    if let Some(cond) = &step.condition {
        let _ = writeln!(out, "        if: {cond}");
    }
    if step.continue_on_error {
        let _ = writeln!(out, "        continue-on-error: true");
    }
    if let Some(timeout) = step.timeout_minutes {
        let _ = writeln!(out, "        timeout: {timeout}m");
    }
    if !step.env.is_empty() {
        let _ = writeln!(out, "        env:");
        write_kv_map(out, &step.env, "          ", "=");
    }

    match &step.kind {
        StepKind::Checkout(spec) => {
            let _ = writeln!(out, "        checkout: {}", format_checkout(spec));
        }
        StepKind::SetupPython(spec) => {
            let _ = writeln!(
                out,
                "        setup-python: {}",
                format_setup_details(
                    "python",
                    &spec.python_version,
                    &spec.action.raw,
                    spec.cache.as_deref(),
                    spec.cache_dependency_path.as_deref(),
                )
            );
        }
        StepKind::SetupNode(spec) => {
            let _ = writeln!(
                out,
                "        setup-node: {}",
                format_setup_details(
                    "node",
                    &spec.node_version,
                    &spec.action.raw,
                    spec.cache.as_deref(),
                    spec.cache_dependency_path.as_deref(),
                )
            );
        }
        StepKind::SetupRust(spec) => {
            let mut extras = vec![spec.action.raw.clone()];
            if !spec.targets.is_empty() {
                extras.push(format!("targets={}", spec.targets.join(",")));
            }
            if !spec.components.is_empty() {
                extras.push(format!("components={}", spec.components.join(",")));
            }
            let _ = writeln!(
                out,
                "        setup-rust: rust {} ({})",
                spec.toolchain,
                extras.join(", ")
            );
        }
        StepKind::SetupGo(spec) => {
            let _ = writeln!(out, "        setup-go: {}", format_go_setup(spec));
        }
        StepKind::SetupUv(spec) => {
            let _ = writeln!(out, "        setup-uv: {}", format_uv_setup(spec));
        }
        StepKind::InstallAction(spec) => {
            let _ = writeln!(
                out,
                "        install-action: {}",
                format_install_action(spec)
            );
        }
        StepKind::UploadArtifact(spec) => {
            let _ = writeln!(
                out,
                "        upload-artifact: {} (paths={}, {})",
                spec.name,
                spec.paths.join(", "),
                spec.action.raw
            );
        }
        StepKind::DownloadArtifact(spec) => {
            let dest = spec.path.as_deref().unwrap_or(".");
            let _ = writeln!(
                out,
                "        download-artifact: {} (path={dest}, {})",
                spec.name, spec.action.raw
            );
        }
        StepKind::Run(spec) => {
            let _ = writeln!(
                out,
                "        run [shell={}, cwd={}]:",
                spec.shell, spec.working_directory
            );
            for line in spec.command.lines() {
                let _ = writeln!(out, "          {line}");
            }
            if spec.command.is_empty() {
                let _ = writeln!(out, "          (empty)");
            }
        }
        StepKind::Cache(action) => {
            let _ = writeln!(
                out,
                "        cache: {} (nothing is kept between jobs)",
                action.raw
            );
        }
        StepKind::UnsupportedAction { uses, with, .. } => {
            let _ = writeln!(out, "        unsupported-action: {uses}");
            if !with.is_empty() {
                let _ = writeln!(out, "        with:");
                write_kv_map(out, with, "          ", ": ");
            }
        }
    }
}

fn format_diagnostic_code(code: DiagnosticCode) -> &'static str {
    match code {
        DiagnosticCode::YamlSyntax => "yaml_syntax",
        DiagnosticCode::InvalidStructure => "invalid_structure",
        DiagnosticCode::MissingRequiredField => "missing_required_field",
        DiagnosticCode::InvalidValue => "invalid_value",
        DiagnosticCode::UnsupportedTrigger => "unsupported_trigger",
        DiagnosticCode::DeferredTrigger => "deferred_trigger",
        DiagnosticCode::UnsupportedRunner => "unsupported_runner",
        DiagnosticCode::UnsupportedAction => "unsupported_action",
        DiagnosticCode::UnsupportedActionInput => "unsupported_action_input",
        DiagnosticCode::UnsupportedFeature => "unsupported_feature",
        DiagnosticCode::UnsupportedExpression => "unsupported_expression",
        DiagnosticCode::UnsupportedPermission => "unsupported_permission",
    }
}

fn write_diagnostic(out: &mut String, diag: &Diagnostic) {
    let level = match diag.severity {
        Severity::Error => "ERROR",
        Severity::Warning => "WARNING",
    };
    let mut loc = diag.path.clone();
    if let Some(job_id) = &diag.job_id {
        let _ = write!(loc, " job={job_id}");
    }
    if let Some(step_index) = diag.step_index {
        let _ = write!(loc, " step={step_index}");
    }
    let _ = writeln!(
        out,
        "  [{level}] {} ({loc}): {}",
        format_diagnostic_code(diag.code),
        diag.message
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::plan_workflow_yaml;

    #[test]
    fn renders_deterministic_text_and_json_for_valid_plan() {
        let yaml = r#"
name: Demo CI
on:
  push:
    branches: ["main"]
  pull_request:
permissions:
  contents: read
env:
  GLOBAL_FLAG: "1"
defaults:
  run:
    working-directory: app
jobs:
  build:
    runs-on: ubuntu-latest
    env:
      JOB_FLAG: yes
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065
        with:
          python-version: "3.12"
      - uses: actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020
        with:
          node-version: 24
          cache: npm
          cache-dependency-path: web/package-lock.json
      - name: Run check
        run: echo hello
"#;
        let plan = plan_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_owned(),
            },
            yaml,
        );
        let text1 = format_plan_text(&plan);
        let text2 = format_plan_text(&plan);
        assert_eq!(text1, text2);
        assert!(text1.contains("Status: launchable"));
        assert!(text1.contains(&plan.sha256));
        assert!(text1.contains("Name: Demo CI"));
        assert!(text1.contains("push (branches: [main])"));
        assert!(text1.contains("pull_request"));
        assert!(text1.contains("contents: read"));
        assert!(text1.contains("GLOBAL_FLAG=1"));
        assert!(text1.contains("JOB_FLAG=yes"));
        assert!(text1.contains("python 3.12"));
        assert!(text1.contains("node 24"));
        assert!(text1.contains("cache=npm"));
        assert!(text1.contains("cache-dependency-path=web/package-lock.json"));
        assert!(text1.contains("cwd=app"));
        assert!(text1.contains("echo hello"));
        assert!(text1.contains("Diagnostics: none"));

        let json1 = format_plan_json(&plan).unwrap();
        let json2 = format_plan_json(&plan).unwrap();
        assert_eq!(json1, json2);
        let parsed: WorkflowPlan = serde_json::from_str(&json1).unwrap();
        assert_eq!(parsed, plan);
    }

    #[test]
    fn renders_diagnostics_for_rejected_plan() {
        let yaml = r#"
name: Bad
on: push
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: docker/login-action@v3
"#;
        let plan = plan_workflow_yaml(
            WorkflowSource::File {
                path: "bad.yml".to_owned(),
            },
            yaml,
        );
        assert!(!plan.launchable);
        let text = format_plan_text(&plan);
        assert!(text.contains("Status: rejected (not launchable)"));
        assert!(text.contains("[ERROR] unsupported_action"));
        assert!(text.contains("job=test step=0"));
        assert!(text.contains("unsupported-action: docker/login-action@v3"));
    }

    #[test]
    fn renders_setup_go_setup_uv_and_install_action_deterministically() {
        let yaml = r#"
name: Extra Tools
on: push
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/setup-go@v5
        with:
          go-version: "1.22"
          go-version-file: go.mod
          cache: true
      - uses: astral-sh/setup-uv@v4
        with:
          version: "0.5.0"
          python-version: "3.12"
          activate-environment: true
          working-directory: backend
      - uses: taiki-e/install-action@cargo-nextest
"#;
        let plan = plan_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/tools.yml".to_owned(),
            },
            yaml,
        );
        assert!(plan.launchable, "diags: {:?}", plan.diagnostics);
        let text1 = format_plan_text(&plan);
        let text2 = format_plan_text(&plan);
        assert_eq!(text1, text2);
        assert!(text1.contains("setup-go: go 1.22 (actions/setup-go@v5, go-version-file=go.mod, cache=true)"));
        assert!(text1.contains("setup-uv: uv 0.5.0 (astral-sh/setup-uv@v4, python-version=3.12, activate-environment=true, working-directory=backend)"));
        assert!(text1.contains("install-action: tools cargo-nextest (taiki-e/install-action@cargo-nextest)"));
        assert!(text1.contains("- go 1.22"));
        assert!(text1.contains("- uv 0.5.0"));
        assert!(text1.contains("- tools cargo-nextest"));

        let json = format_plan_json(&plan).unwrap();
        let parsed: WorkflowPlan = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, plan);
    }
}
