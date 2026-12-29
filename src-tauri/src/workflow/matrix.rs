//! OS-independent matrix expansion and `${{ matrix.* }}` / `${{ runner.os }}`
//! interpolation for workflow jobs. Zero OS `#[cfg]` gates.

use super::expr::{self, Template};
use super::{
    Diagnostic, DiagnosticCode, HostOs, JobPlan, MatrixStrategy, RunnerSpec, Severity, StepKind,
    StepPlan, ToolSetupSpec,
};
use std::collections::{BTreeMap, BTreeSet};

/// Hard upper bound on expanded combinations per matrix job.
pub const MAX_MATRIX_COMBINATIONS: usize = 64;

/// Resolves a single runner label to its target `HostOs`.
/// Unknown labels (e.g. `self-hosted`, unresolved expressions) return `HostOs::Unsupported`.
pub fn resolve_host_os(label: &str) -> HostOs {
    let lower = label.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "ubuntu-latest" | "ubuntu-24.04" | "ubuntu-22.04" | "ubuntu-slim" | "linux"
    ) {
        HostOs::Linux
    } else if matches!(
        lower.as_str(),
        "windows-latest" | "windows-2022" | "windows-2025" | "windows-2019" | "windows"
    ) || lower.starts_with("windows-")
    {
        HostOs::Windows
    } else if matches!(
        lower.as_str(),
        "macos-latest" | "macos-15" | "macos-14" | "macos-13" | "macos-12" | "macos"
    ) || lower.starts_with("macos-")
    {
        HostOs::Macos
    } else {
        HostOs::Unsupported
    }
}

/// Whether every `${{ }}` in `s` can be filled in while planning, because it needs only the
/// matrix or the runner's system.
pub fn has_only_allowed_matrix_expressions(s: &str) -> bool {
    s.contains("${{") && Template::parse(s).is_ok_and(|t| t.uses_only(&["matrix", "runner"]))
}

/// Expands all jobs carrying a `strategy` into deterministic concrete `JobPlan`s.
/// Rewrites downstream `needs:` entries that reference an expanded template job ID
/// to depend on all expanded sibling IDs.
pub fn expand_matrix_jobs(jobs: Vec<JobPlan>) -> (Vec<JobPlan>, Vec<Diagnostic>) {
    let mut expanded_jobs = Vec::with_capacity(jobs.len());
    let mut diagnostics = Vec::new();
    let mut used_ids = BTreeSet::new();
    let mut expanded_id_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for job in jobs {
        let Some(strategy) = job.strategy.clone() else {
            used_ids.insert(job.id.clone());
            expanded_jobs.push(job);
            continue;
        };

        let combos = match compute_combinations(&strategy, &job.id) {
            Ok(c) => c,
            Err(diag) => {
                diagnostics.push(diag);
                used_ids.insert(job.id.clone());
                expanded_jobs.push(job);
                continue;
            }
        };

        let mut sibling_ids = Vec::with_capacity(combos.len());
        for (idx, combo) in combos.into_iter().enumerate() {
            let mut expanded = job.clone();
            let expanded_id = make_unique_job_id(&job.id, &combo, idx, &mut used_ids);
            expanded.id = expanded_id.clone();
            expanded.template_job_id = Some(job.id.clone());
            expanded.matrix_values = combo.clone();
            sibling_ids.push(expanded_id.clone());

            // `runs-on` may come from the matrix, and `runner.os` depends on it.
            interpolate_job(&mut expanded, &combo, "");
            expanded.runner =
                re_resolve_runner(&expanded.runner.labels, &expanded.id, &mut diagnostics);
            let runner_os = expanded.runner.host_os.runner_os_str();
            if !runner_os.is_empty() {
                interpolate_job(&mut expanded, &combo, runner_os);
            }
            validate_expanded_job(&mut expanded, &mut diagnostics);

            expanded_jobs.push(expanded);
        }

        expanded_id_map.insert(job.id, sibling_ids);
    }

    // Rewrite downstream `needs:` referencing template job IDs.
    if !expanded_id_map.is_empty() {
        for job in &mut expanded_jobs {
            if job.needs.is_empty() {
                continue;
            }
            let mut new_needs = Vec::new();
            let mut seen = BTreeSet::new();
            for dep in &job.needs {
                if let Some(siblings) = expanded_id_map.get(dep) {
                    for sid in siblings {
                        if seen.insert(sid.clone()) {
                            new_needs.push(sid.clone());
                        }
                    }
                } else if seen.insert(dep.clone()) {
                    new_needs.push(dep.clone());
                }
            }
            job.needs = new_needs;
        }
    }

    (expanded_jobs, diagnostics)
}

fn compute_combinations(
    strategy: &MatrixStrategy,
    job_id: &str,
) -> Result<Vec<BTreeMap<String, String>>, Diagnostic> {
    let mut combos: Vec<BTreeMap<String, String>>;

    if strategy.axes.is_empty() {
        if strategy.include.is_empty() {
            return Err(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::InvalidValue,
                path: format!("jobs.{job_id}.strategy.matrix"),
                job_id: Some(job_id.to_string()),
                step_index: None,
                message: "Matrix must define at least one axis or 'include' entry.".to_string(),
            });
        }
        combos = Vec::with_capacity(strategy.include.len());
        for entry in &strategy.include {
            if combos.len() >= MAX_MATRIX_COMBINATIONS {
                return Err(matrix_cap_diagnostic(job_id));
            }
            combos.push(entry.clone());
        }
    } else {
        combos = vec![BTreeMap::new()];
        for (axis, values) in &strategy.axes {
            if values.is_empty() {
                return Err(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: format!("jobs.{job_id}.strategy.matrix.{axis}"),
                    job_id: Some(job_id.to_string()),
                    step_index: None,
                    message: format!("Matrix axis '{axis}' must contain at least one value."),
                });
            }
            let next_len = combos.len().saturating_mul(values.len());
            if next_len > MAX_MATRIX_COMBINATIONS {
                return Err(matrix_cap_diagnostic(job_id));
            }
            let mut next = Vec::with_capacity(next_len);
            for existing in &combos {
                for val in values {
                    let mut c = existing.clone();
                    c.insert(axis.clone(), val.clone());
                    next.push(c);
                }
            }
            combos = next;
        }

        // Apply `exclude` filter.
        if !strategy.exclude.is_empty() {
            combos.retain(|combo| {
                !strategy.exclude.iter().any(|excl| {
                    !excl.is_empty() && excl.iter().all(|(k, v)| combo.get(k) == Some(v))
                })
            });
        }

        // Apply `include` merge/append.
        for inc in &strategy.include {
            let mut matched_any = false;
            for combo in &mut combos {
                let agrees = inc.iter().all(|(k, v)| match combo.get(k) {
                    Some(existing) => existing == v,
                    None => true,
                });
                if agrees {
                    matched_any = true;
                    for (k, v) in inc {
                        combo.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }
            if !matched_any {
                if combos.len() >= MAX_MATRIX_COMBINATIONS {
                    return Err(matrix_cap_diagnostic(job_id));
                }
                combos.push(inc.clone());
            }
        }
    }

    if combos.is_empty() {
        return Err(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::InvalidValue,
            path: format!("jobs.{job_id}.strategy.matrix"),
            job_id: Some(job_id.to_string()),
            step_index: None,
            message: "Matrix expansion produced zero combinations after applying 'exclude'."
                .to_string(),
        });
    }

    if combos.len() > MAX_MATRIX_COMBINATIONS {
        return Err(matrix_cap_diagnostic(job_id));
    }

    Ok(combos)
}

fn matrix_cap_diagnostic(job_id: &str) -> Diagnostic {
    Diagnostic {
        severity: Severity::Error,
        code: DiagnosticCode::InvalidValue,
        path: format!("jobs.{job_id}.strategy.matrix"),
        job_id: Some(job_id.to_string()),
        step_index: None,
        message: format!(
            "Matrix expands to more than {MAX_MATRIX_COMBINATIONS} combinations (capped)."
        ),
    }
}

fn make_unique_job_id(
    base_id: &str,
    combo: &BTreeMap<String, String>,
    idx: usize,
    used: &mut BTreeSet<String>,
) -> String {
    let raw_slug = combo
        .values()
        .map(|v| sanitize_slug(v))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");

    let candidate_base = if raw_slug.is_empty() {
        format!("{base_id}-matrix-{}", idx + 1)
    } else {
        format!("{base_id}-{raw_slug}")
    };

    let mut candidate = candidate_base.clone();
    let mut suffix = 2usize;
    while !used.insert(candidate.clone()) {
        candidate = format!("{candidate_base}-{suffix}");
        suffix += 1;
    }
    candidate
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Fills in `input` if it needs only the matrix (and the runner's system, once known).
/// Anything else stays as written until the job runs.
fn substitute_exprs(input: &str, matrix: &BTreeMap<String, String>, runner_os: &str) -> String {
    let known: &[&str] = if runner_os.is_empty() {
        &["matrix"]
    } else {
        &["matrix", "runner"]
    };
    match Template::parse(input) {
        // Where the job runs decides `runner.temp` and `runner.arch`.
        Ok(template)
            if input.contains("${{")
                && template.uses_only(known)
                && !["runner.temp", "runner.arch"]
                    .iter()
                    .any(|r| input.contains(r)) =>
        {
            let mut ctx = expr::ExprContext::new();
            ctx.matrix = matrix.clone();
            ctx.runner_os = runner_os.to_owned();
            template.render(&ctx)
        }
        _ => input.to_owned(),
    }
}

/// Fills in every value in the job that can be filled in now.
fn interpolate_job(job: &mut JobPlan, matrix: &BTreeMap<String, String>, runner_os: &str) {
    let fill = |s: &mut String| *s = substitute_exprs(s, matrix, runner_os);
    let fill_env = |env: &mut BTreeMap<String, String>| {
        *env = std::mem::take(env)
            .into_iter()
            .map(|(mut k, mut v)| {
                fill(&mut k);
                fill(&mut v);
                (k, v)
            })
            .collect();
    };
    job.name.iter_mut().for_each(fill);
    job.runner.labels.iter_mut().for_each(fill);
    fill_env(&mut job.env);
    job.defaults.shell.iter_mut().for_each(fill);
    job.defaults.working_directory.iter_mut().for_each(fill);
    for step in &mut job.steps {
        step.name.iter_mut().for_each(fill);
        fill_env(&mut step.env);
        step.own_env.iter_mut().for_each(fill);
        each_text(&mut step.kind, &mut |s, _| fill(s));
    }
}

/// Visits every value in a step that may hold `${{ }}`, and says which one is the command.
pub fn each_text(kind: &mut StepKind, visit: &mut dyn FnMut(&mut String, bool)) {
    let mut texts: Vec<&mut String> = Vec::new();
    match kind {
        StepKind::Run(run) => {
            visit(&mut run.command, true);
            texts.push(&mut run.working_directory);
            texts.extend(&mut run.explicit_working_directory);
            texts.push(&mut run.shell);
            texts.extend(&mut run.explicit_shell);
        }
        StepKind::SetupPython(spec) => {
            texts.push(&mut spec.python_version);
            texts.extend(&mut spec.cache);
            texts.extend(&mut spec.cache_dependency_path);
        }
        StepKind::SetupNode(spec) => {
            texts.push(&mut spec.node_version);
            texts.extend(&mut spec.cache);
            texts.extend(&mut spec.cache_dependency_path);
        }
        StepKind::SetupRust(spec) => {
            texts.push(&mut spec.toolchain);
            texts.extend(&mut spec.targets);
            texts.extend(&mut spec.components);
        }
        StepKind::SetupGo(spec) => {
            texts.extend(&mut spec.go_version);
            texts.extend(&mut spec.go_version_file);
            texts.extend(&mut spec.cache_dependency_path);
        }
        StepKind::SetupUv(spec) => {
            texts.extend(&mut spec.version);
            texts.extend(&mut spec.python_version);
            texts.extend(&mut spec.cache_dependency_glob);
            texts.extend(&mut spec.working_directory);
        }
        StepKind::InstallAction(spec) => {
            for tool in &mut spec.tools {
                texts.push(&mut tool.name);
                texts.extend(&mut tool.version);
            }
        }
        StepKind::UploadArtifact(spec) => {
            texts.push(&mut spec.name);
            texts.extend(&mut spec.paths);
        }
        StepKind::DownloadArtifact(spec) => {
            texts.push(&mut spec.name);
            texts.extend(&mut spec.path);
        }
        StepKind::UnsupportedAction { uses, with, .. } => {
            texts.push(uses);
            texts.extend(with.values_mut());
        }
        StepKind::Checkout(_) | StepKind::Cache(_) => {}
    }
    for text in texts {
        visit(text, false);
    }
}

/// The tools a job's steps set up, in order.
pub fn tool_setups(steps: &[StepPlan]) -> Vec<ToolSetupSpec> {
    steps
        .iter()
        .filter_map(|step| match &step.kind {
            StepKind::SetupPython(spec) => Some(ToolSetupSpec::Python(spec.clone())),
            StepKind::SetupNode(spec) => Some(ToolSetupSpec::Node(spec.clone())),
            StepKind::SetupRust(spec) => Some(ToolSetupSpec::Rust(spec.clone())),
            StepKind::SetupGo(spec) => Some(ToolSetupSpec::Go(spec.clone())),
            StepKind::SetupUv(spec) => Some(ToolSetupSpec::Uv(spec.clone())),
            StepKind::InstallAction(spec) => Some(ToolSetupSpec::InstallTools(spec.clone())),
            _ => None,
        })
        .collect()
}

fn re_resolve_runner(
    labels: &[String],
    job_id: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> RunnerSpec {
    if labels.is_empty() {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::MissingRequiredField,
            path: format!("jobs.{job_id}.runs-on"),
            job_id: Some(job_id.to_string()),
            step_index: None,
            message: "Job 'runs-on' must specify at least one runner label.".to_string(),
        });
        return RunnerSpec {
            labels: Vec::new(),
            host_os: HostOs::Unsupported,
        };
    }

    let mut host_os = HostOs::Unsupported;
    for label in labels {
        let resolved = resolve_host_os(label);
        if resolved == HostOs::Unsupported {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::UnsupportedRunner,
                path: format!("jobs.{job_id}.runs-on"),
                job_id: Some(job_id.to_string()),
                step_index: None,
                message: format!("Unsupported runner label '{label}'."),
            });
            host_os = HostOs::Unsupported;
            break;
        }
        host_os = resolved;
    }

    RunnerSpec {
        labels: labels.to_vec(),
        host_os,
    }
}

fn validate_expanded_job(job: &mut JobPlan, diagnostics: &mut Vec<Diagnostic>) {
    // Validate shell compatibility with resolved host_os and re-sync tool_setups.
    let default_shell = job
        .defaults
        .shell
        .clone()
        .unwrap_or_else(|| default_shell_on(job.runner.host_os).to_owned());
    for step in &mut job.steps {
        if let StepKind::Run(run) = &mut step.kind {
            run.shell = run
                .explicit_shell
                .clone()
                .unwrap_or_else(|| default_shell.clone());
        }
        if let StepKind::Run(run) = &step.kind {
            if let Some(shell) = &run.explicit_shell {
                if !is_shell_supported_on(shell, job.runner.host_os) {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: format!("jobs.{}.steps[{}].shell", job.id, step.index),
                        job_id: Some(job.id.clone()),
                        step_index: Some(step.index),
                        message: unsupported_shell_message(shell, job.runner.host_os),
                    });
                }
            }
        }
    }
    job.tool_setups = tool_setups(&job.steps);
}

/// Returns whether `shell` is allowed on `host_os`.
/// `pwsh` is allowed on Windows only; `bash` and `sh` are allowed on all hosts.
pub fn is_shell_supported_on(shell: &str, host_os: HostOs) -> bool {
    match shell {
        "bash" | "sh" => true,
        "pwsh" | "powershell" | "cmd" => host_os == HostOs::Windows,
        _ => false,
    }
}

/// The shell GitHub uses when a workflow names none.
pub fn default_shell_on(host_os: HostOs) -> &'static str {
    if host_os == HostOs::Windows {
        "pwsh"
    } else {
        "bash"
    }
}

pub fn unsupported_shell_message(shell: &str, host_os: HostOs) -> String {
    if matches!(shell, "pwsh" | "powershell" | "cmd") {
        format!(
            "Unsupported shell '{shell}' on host OS '{}'; '{shell}' is only supported on Windows.",
            match host_os {
                HostOs::Linux => "linux",
                HostOs::Windows => "windows",
                HostOs::Macos => "macos",
                HostOs::Unsupported => "unsupported",
            }
        )
    } else {
        format!(
            "Unsupported shell '{shell}'; only 'bash', 'sh', and on Windows 'pwsh', 'powershell' and 'cmd' are supported."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{parser::parse_workflow_yaml, WorkflowSource};

    fn plan(yaml: &str) -> crate::workflow::WorkflowPlan {
        parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_string(),
            },
            yaml,
        )
    }

    #[test]
    fn expands_cartesian_with_exclude_and_include() {
        let p = plan(
            r#"
on: push
jobs:
  build:
    name: Build ${{ matrix.os }} / Node ${{ matrix.node }}
    runs-on: ${{ matrix.os }}
    strategy:
      fail-fast: false
      max-parallel: 2
      matrix:
        os: [ubuntu-22.04, windows-latest]
        node: ["20", "22"]
        exclude:
          - os: windows-latest
            node: "20"
        include:
          - os: ubuntu-22.04
            node: "20"
            extra: base
          - os: ubuntu-22.04
            node: "22"
            extra: full
          - os: windows-latest
            node: "22"
            extra: win
          - os: macos-latest
            node: "22"
            extra: apple
    env:
      RUNNER_OS_NAME: ${{ runner.os }}
    steps:
      - name: Echo ${{ matrix.extra }}
        run: echo "${{ matrix.os }}:${{ matrix.node }}"
"#,
        );
        assert!(p.launchable, "diags: {:?}", p.diagnostics);
        assert_eq!(p.jobs.len(), 4);

        let ids: Vec<&str> = p.jobs.iter().map(|j| j.id.as_str()).collect();
        // Deterministic unique IDs
        let unique: BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 4);

        for job in &p.jobs {
            assert_eq!(job.template_job_id.as_deref(), Some("build"));
            assert_eq!(job.strategy.as_ref().unwrap().fail_fast, false);
            assert_eq!(job.strategy.as_ref().unwrap().max_parallel, Some(2));
        }

        let mac = p
            .jobs
            .iter()
            .find(|j| j.runner.host_os == HostOs::Macos)
            .expect("macos job");
        assert_eq!(
            mac.env.get("RUNNER_OS_NAME").map(String::as_str),
            Some("macOS")
        );
        assert_eq!(
            mac.matrix_values.get("extra").map(String::as_str),
            Some("apple")
        );

        let win = p
            .jobs
            .iter()
            .find(|j| j.runner.host_os == HostOs::Windows)
            .expect("windows job");
        assert_eq!(
            win.matrix_values.get("node").map(String::as_str),
            Some("22")
        );
        assert_eq!(
            win.env.get("RUNNER_OS_NAME").map(String::as_str),
            Some("Windows")
        );
    }

    #[test]
    fn expands_include_only_three_os_matrix_and_rewrites_needs() {
        let p = plan(
            r#"
on: push
jobs:
  build:
    runs-on: ${{ matrix.os }}
    strategy:
      fail-fast: true
      matrix:
        include:
          - os: ubuntu-22.04
            target: x86_64-unknown-linux-gnu
            artifact: app-linux
          - os: windows-latest
            target: x86_64-pc-windows-msvc
            artifact: app-windows
          - os: macos-latest
            target: aarch64-apple-darwin
            artifact: app-macos
    steps:
      - uses: dtolnay/rust-toolchain@stable
        with:
          targets: ${{ matrix.target }}
      - name: Upload
        uses: actions/upload-artifact@v4
        with:
          name: ${{ matrix.artifact }}
          path: dist/
  package:
    runs-on: ubuntu-22.04
    needs: build
    steps:
      - run: echo done
"#,
        );
        assert!(p.launchable, "diags: {:?}", p.diagnostics);
        assert_eq!(p.jobs.len(), 4);
        let build_jobs: Vec<&JobPlan> = p
            .jobs
            .iter()
            .filter(|j| j.template_job_id.as_deref() == Some("build"))
            .collect();
        assert_eq!(build_jobs.len(), 3);
        let package = p.jobs.iter().find(|j| j.id == "package").unwrap();
        assert_eq!(package.needs.len(), 3);
    }

    #[test]
    fn missing_matrix_key_is_empty_and_cap_is_enforced() {
        let missing = plan(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        node: ["20"]
    steps:
      - run: echo "[${{ matrix.missing }}] ${{ matrix.node }}"
"#,
        );
        assert!(missing.launchable, "{:?}", missing.diagnostics);
        let StepKind::Run(run) = &missing.jobs[0].steps[0].kind else {
            panic!("not a run step");
        };
        assert_eq!(run.command, "echo \"[] 20\"");

        let too_big = plan(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        a: [1, 2, 3, 4, 5, 6, 7, 8, 9]
        b: [1, 2, 3, 4, 5, 6, 7, 8]
    steps:
      - run: echo ok
"#,
        );
        assert!(!too_big.launchable);
        assert!(too_big.diagnostics.iter().any(|d| d.message.contains("64")));
    }

    #[test]
    fn matrix_still_blocks_secrets_vars_and_github_token() {
        let p = plan(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        os: [ubuntu-latest]
    env:
      A: ${{ secrets.TOKEN }}
      B: ${{ vars.FOO }}
      C: ${{ github.token }}
    steps:
      - run: echo ok
"#,
        );
        assert!(!p.launchable);
        let expr_errors = p
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnsupportedExpression)
            .count();
        assert!(expr_errors >= 3, "diags: {:?}", p.diagnostics);
    }

    #[test]
    fn interpolates_go_uv_and_install_action_matrix_fields() {
        let p = plan(
            r#"
on: push
jobs:
  tools:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        go: ["1.22", "1.23"]
        include:
          - go: "1.22"
            uv: "0.5.0"
            py: "3.12"
            tool: cargo-nextest
            tool_ver: "0.9.80"
          - go: "1.23"
            uv: "0.5.1"
            py: "3.13"
            tool: just
            tool_ver: "1.36.0"
    steps:
      - uses: actions/setup-go@v5
        with:
          go-version: ${{ matrix.go }}
      - uses: astral-sh/setup-uv@v4
        with:
          version: ${{ matrix.uv }}
          python-version: ${{ matrix.py }}
      - uses: taiki-e/install-action@v2
        with:
          tool: "${{ matrix.tool }}@${{ matrix.tool_ver }}"
"#,
        );
        assert!(p.launchable, "diags: {:?}", p.diagnostics);
        assert_eq!(p.jobs.len(), 2);
        let first = &p.jobs[0];
        assert_eq!(first.tool_setups.len(), 3);
        match &first.tool_setups[0] {
            ToolSetupSpec::Go(spec) => assert_eq!(spec.go_version.as_deref(), Some("1.22")),
            other => panic!("expected Go, got {other:?}"),
        }
        match &first.tool_setups[1] {
            ToolSetupSpec::Uv(spec) => {
                assert_eq!(spec.version.as_deref(), Some("0.5.0"));
                assert_eq!(spec.python_version.as_deref(), Some("3.12"));
            }
            other => panic!("expected Uv, got {other:?}"),
        }
        match &first.tool_setups[2] {
            ToolSetupSpec::InstallTools(spec) => {
                assert_eq!(spec.tools[0].name, "cargo-nextest");
                assert_eq!(spec.tools[0].version.as_deref(), Some("0.9.80"));
            }
            other => panic!("expected InstallTools, got {other:?}"),
        }
    }
}
