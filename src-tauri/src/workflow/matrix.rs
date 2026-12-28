//! OS-independent matrix expansion and `${{ matrix.* }}` / `${{ runner.os }}`
//! interpolation for workflow jobs. Zero OS `#[cfg]` gates.

use super::{
    expr, Diagnostic, DiagnosticCode, HostOs, JobPlan, MatrixStrategy, RunnerSpec, Severity,
    StepKind, ToolSetupSpec,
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
        "ubuntu-latest" | "ubuntu-24.04" | "ubuntu-22.04" | "linux"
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

/// Returns `true` if `s` contains only allowlisted matrix/runner interpolation expressions
/// (`${{ matrix.<key> }}` or `${{ runner.os }}`), rejecting `secrets.*`, `vars.*`,
/// `github.token`, or any other expression.
pub fn has_only_allowed_matrix_expressions(s: &str) -> bool {
    let mut rest = s;
    let mut saw_any = false;
    while let Some(start) = rest.find("${{") {
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            return false;
        };
        let inner = after_open[..end].trim();
        if inner.contains("${{") {
            return false;
        }
        saw_any = true;
        if is_allowed_matrix_or_runner_key(inner) {
            rest = &after_open[end + 2..];
        } else {
            return false;
        }
    }
    saw_any
}

fn is_allowed_matrix_or_runner_key(inner: &str) -> bool {
    let lower = inner.trim().to_ascii_lowercase();
    if lower == "runner.os" {
        return true;
    }
    if let Some(key) = lower.strip_prefix("matrix.") {
        return !key.is_empty()
            && !key.contains('.')
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    }
    false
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

            // Phase 1: substitute ${{ matrix.<key> }} across fields including runs-on.
            let mut runner_os_str = "";
            interpolate_job_fields(
                &mut expanded,
                &combo,
                runner_os_str,
                &job.id,
                &mut diagnostics,
            );

            // Phase 2: re-resolve runner labels and HostOs after matrix substitution.
            expanded.runner =
                re_resolve_runner(&expanded.runner.labels, &expanded.id, &mut diagnostics);
            runner_os_str = expanded.runner.host_os.runner_os_str();

            // Phase 3: substitute ${{ runner.os }} now that host_os is resolved.
            if !runner_os_str.is_empty() {
                interpolate_runner_os_in_job(&mut expanded, runner_os_str);
            }

            // Phase 4: validate no unresolved ${{ matrix.* }} remain, re-validate if:
            // expressions, validate shell compatibility with resolved HostOs, and re-sync tool_setups.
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

fn substitute_exprs(
    input: &str,
    matrix: &BTreeMap<String, String>,
    runner_os: &str,
    path: &str,
    job_id: &str,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) -> String {
    if !input.contains("${{") {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let raw_expr = &after_open[..end];
        let trimmed = raw_expr.trim();
        let lower = trimmed.to_ascii_lowercase();

        if lower == "runner.os" && !runner_os.is_empty() {
            out.push_str(runner_os);
        } else if let Some(key) = lower.strip_prefix("matrix.") {
            if let Some(val) = lookup_matrix_key(matrix, key) {
                out.push_str(val);
            } else {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedExpression,
                    path: path.to_string(),
                    job_id: Some(job_id.to_string()),
                    step_index,
                    message: format!("Unresolved matrix key '{trimmed}' in job '{job_id}'."),
                });
                out.push_str(&rest[start..start + 3 + end + 2]);
            }
        } else {
            out.push_str(&rest[start..start + 3 + end + 2]);
        }

        rest = &after_open[end + 2..];
    }
    out.push_str(rest);
    out
}

fn lookup_matrix_key<'a>(matrix: &'a BTreeMap<String, String>, lower_key: &str) -> Option<&'a str> {
    if let Some(v) = matrix.get(lower_key) {
        return Some(v.as_str());
    }
    matrix
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(lower_key))
        .map(|(_, v)| v.as_str())
}

fn interpolate_job_fields(
    job: &mut JobPlan,
    matrix: &BTreeMap<String, String>,
    runner_os: &str,
    template_id: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let job_id = job.id.clone();

    if let Some(ref mut name) = job.name {
        *name = substitute_exprs(
            name,
            matrix,
            runner_os,
            &format!("jobs.{template_id}.name"),
            &job_id,
            None,
            diagnostics,
        );
    }

    for (idx, label) in job.runner.labels.iter_mut().enumerate() {
        *label = substitute_exprs(
            label,
            matrix,
            runner_os,
            &format!("jobs.{template_id}.runs-on[{idx}]"),
            &job_id,
            None,
            diagnostics,
        );
    }

    if let Some(ref mut cond) = job.condition {
        *cond = substitute_matrix_in_condition(
            cond,
            matrix,
            &format!("jobs.{template_id}.if"),
            &job_id,
            None,
            diagnostics,
        );
    }

    job.env = interpolate_env_map(
        &job.env,
        matrix,
        runner_os,
        &format!("jobs.{template_id}.env"),
        &job_id,
        None,
        diagnostics,
    );

    if let Some(ref mut shell) = job.defaults.shell {
        *shell = substitute_exprs(
            shell,
            matrix,
            runner_os,
            &format!("jobs.{template_id}.defaults.run.shell"),
            &job_id,
            None,
            diagnostics,
        );
    }
    if let Some(ref mut wd) = job.defaults.working_directory {
        *wd = substitute_exprs(
            wd,
            matrix,
            runner_os,
            &format!("jobs.{template_id}.defaults.run.working-directory"),
            &job_id,
            None,
            diagnostics,
        );
    }

    for step in &mut job.steps {
        let idx = step.index;
        let step_path = format!("jobs.{template_id}.steps[{idx}]");
        if let Some(ref mut name) = step.name {
            *name = substitute_exprs(
                name,
                matrix,
                runner_os,
                &format!("{step_path}.name"),
                &job_id,
                Some(idx),
                diagnostics,
            );
        }
        if let Some(ref mut cond) = step.condition {
            *cond = substitute_matrix_in_condition(
                cond,
                matrix,
                &format!("{step_path}.if"),
                &job_id,
                Some(idx),
                diagnostics,
            );
        }
        step.env = interpolate_env_map(
            &step.env,
            matrix,
            runner_os,
            &format!("{step_path}.env"),
            &job_id,
            Some(idx),
            diagnostics,
        );

        match &mut step.kind {
            StepKind::Run(run) => {
                run.command = substitute_exprs(
                    &run.command,
                    matrix,
                    runner_os,
                    &format!("{step_path}.run"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                run.working_directory = substitute_exprs(
                    &run.working_directory,
                    matrix,
                    runner_os,
                    &format!("{step_path}.working-directory"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                if let Some(ref mut ewd) = run.explicit_working_directory {
                    *ewd = substitute_exprs(
                        ewd,
                        matrix,
                        runner_os,
                        &format!("{step_path}.working-directory"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
                run.shell = substitute_exprs(
                    &run.shell,
                    matrix,
                    runner_os,
                    &format!("{step_path}.shell"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                if let Some(ref mut es) = run.explicit_shell {
                    *es = substitute_exprs(
                        es,
                        matrix,
                        runner_os,
                        &format!("{step_path}.shell"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
            }
            StepKind::SetupPython(spec) => {
                spec.python_version = substitute_exprs(
                    &spec.python_version,
                    matrix,
                    runner_os,
                    &format!("{step_path}.with.python-version"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                if let Some(ref mut c) = spec.cache {
                    *c = substitute_exprs(
                        c,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.cache"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
                if let Some(ref mut p) = spec.cache_dependency_path {
                    *p = substitute_exprs(
                        p,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.cache-dependency-path"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
            }
            StepKind::SetupNode(spec) => {
                spec.node_version = substitute_exprs(
                    &spec.node_version,
                    matrix,
                    runner_os,
                    &format!("{step_path}.with.node-version"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                if let Some(ref mut c) = spec.cache {
                    *c = substitute_exprs(
                        c,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.cache"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
                if let Some(ref mut p) = spec.cache_dependency_path {
                    *p = substitute_exprs(
                        p,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.cache-dependency-path"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
            }
            StepKind::SetupRust(spec) => {
                spec.toolchain = substitute_exprs(
                    &spec.toolchain,
                    matrix,
                    runner_os,
                    &format!("{step_path}.with.toolchain"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                for target in &mut spec.targets {
                    *target = substitute_exprs(
                        target,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.targets"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
                for comp in &mut spec.components {
                    *comp = substitute_exprs(
                        comp,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.components"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
            }
            StepKind::UploadArtifact(spec) => {
                spec.name = substitute_exprs(
                    &spec.name,
                    matrix,
                    runner_os,
                    &format!("{step_path}.with.name"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                for p in &mut spec.paths {
                    *p = substitute_exprs(
                        p,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.path"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
            }
            StepKind::DownloadArtifact(spec) => {
                spec.name = substitute_exprs(
                    &spec.name,
                    matrix,
                    runner_os,
                    &format!("{step_path}.with.name"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                if let Some(ref mut p) = spec.path {
                    *p = substitute_exprs(
                        p,
                        matrix,
                        runner_os,
                        &format!("{step_path}.with.path"),
                        &job_id,
                        Some(idx),
                        diagnostics,
                    );
                }
            }
            StepKind::Checkout(_) => {}
            StepKind::UnsupportedAction { uses, with, .. } => {
                *uses = substitute_exprs(
                    uses,
                    matrix,
                    runner_os,
                    &format!("{step_path}.uses"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
                *with = interpolate_env_map(
                    with,
                    matrix,
                    runner_os,
                    &format!("{step_path}.with"),
                    &job_id,
                    Some(idx),
                    diagnostics,
                );
            }
        }
    }
}

fn substitute_matrix_in_condition(
    cond: &str,
    matrix: &BTreeMap<String, String>,
    path: &str,
    job_id: &str,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) -> String {
    // Handle both `${{ matrix.foo }}` wrapped interpolation and bare `matrix.foo` inside `if:`.
    let replaced = substitute_exprs(cond, matrix, "", path, job_id, step_index, diagnostics);
    if !replaced.contains("matrix.") {
        return replaced;
    }
    let mut out = String::with_capacity(replaced.len());
    let mut rest = replaced.as_str();
    while let Some(pos) = rest.find("matrix.") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "matrix.".len()..];
        let key_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .count();
        let key = &after[..key_len];
        if !key.is_empty() {
            if let Some(val) = lookup_matrix_key(matrix, &key.to_ascii_lowercase()) {
                let escaped = val.replace('\'', "''");
                out.push('\'');
                out.push_str(&escaped);
                out.push('\'');
                rest = &after[key_len..];
                continue;
            }
        }
        out.push_str("matrix.");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn interpolate_env_map(
    map: &BTreeMap<String, String>,
    matrix: &BTreeMap<String, String>,
    runner_os: &str,
    path: &str,
    job_id: &str,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let new_k = substitute_exprs(k, matrix, runner_os, path, job_id, step_index, diagnostics);
        let new_v = substitute_exprs(
            v,
            matrix,
            runner_os,
            &format!("{path}.{new_k}"),
            job_id,
            step_index,
            diagnostics,
        );
        out.insert(new_k, new_v);
    }
    out
}

fn interpolate_runner_os_in_job(job: &mut JobPlan, runner_os: &str) {
    let replace = |s: &mut String| {
        if s.contains("${{") {
            let mut out = String::with_capacity(s.len());
            let mut rest = s.as_str();
            while let Some(start) = rest.find("${{") {
                out.push_str(&rest[..start]);
                let after = &rest[start + 3..];
                let Some(end) = after.find("}}") else {
                    out.push_str(&rest[start..]);
                    *s = out;
                    return;
                };
                let inner = after[..end].trim();
                if inner.eq_ignore_ascii_case("runner.os") {
                    out.push_str(runner_os);
                } else {
                    out.push_str(&rest[start..start + 3 + end + 2]);
                }
                rest = &after[end + 2..];
            }
            out.push_str(rest);
            *s = out;
        }
    };

    if let Some(ref mut name) = job.name {
        replace(name);
    }
    let new_env: BTreeMap<String, String> = job
        .env
        .iter()
        .map(|(k, v)| {
            let mut nk = k.clone();
            let mut nv = v.clone();
            replace(&mut nk);
            replace(&mut nv);
            (nk, nv)
        })
        .collect();
    job.env = new_env;
    if let Some(ref mut shell) = job.defaults.shell {
        replace(shell);
    }
    if let Some(ref mut wd) = job.defaults.working_directory {
        replace(wd);
    }
    for step in &mut job.steps {
        if let Some(ref mut name) = step.name {
            replace(name);
        }
        let new_senv: BTreeMap<String, String> = step
            .env
            .iter()
            .map(|(k, v)| {
                let mut nk = k.clone();
                let mut nv = v.clone();
                replace(&mut nk);
                replace(&mut nv);
                (nk, nv)
            })
            .collect();
        step.env = new_senv;
        match &mut step.kind {
            StepKind::Run(run) => {
                replace(&mut run.command);
                replace(&mut run.working_directory);
                if let Some(ref mut ewd) = run.explicit_working_directory {
                    replace(ewd);
                }
                replace(&mut run.shell);
                if let Some(ref mut es) = run.explicit_shell {
                    replace(es);
                }
            }
            StepKind::SetupPython(spec) => {
                replace(&mut spec.python_version);
                if let Some(ref mut c) = spec.cache {
                    replace(c);
                }
                if let Some(ref mut p) = spec.cache_dependency_path {
                    replace(p);
                }
            }
            StepKind::SetupNode(spec) => {
                replace(&mut spec.node_version);
                if let Some(ref mut c) = spec.cache {
                    replace(c);
                }
                if let Some(ref mut p) = spec.cache_dependency_path {
                    replace(p);
                }
            }
            StepKind::SetupRust(spec) => {
                replace(&mut spec.toolchain);
                for t in &mut spec.targets {
                    replace(t);
                }
                for c in &mut spec.components {
                    replace(c);
                }
            }
            StepKind::UploadArtifact(spec) => {
                replace(&mut spec.name);
                for p in &mut spec.paths {
                    replace(p);
                }
            }
            StepKind::DownloadArtifact(spec) => {
                replace(&mut spec.name);
                if let Some(ref mut p) = spec.path {
                    replace(p);
                }
            }
            StepKind::Checkout(_) => {}
            StepKind::UnsupportedAction { uses, with, .. } => {
                replace(uses);
                let new_with: BTreeMap<String, String> = with
                    .iter()
                    .map(|(k, v)| {
                        let mut nv = v.clone();
                        replace(&mut nv);
                        (k.clone(), nv)
                    })
                    .collect();
                *with = new_with;
            }
        }
    }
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
    // Re-validate job condition after matrix substitution.
    if let Some(ref cond) = job.condition {
        if let Err(err) = expr::parse_condition_expr(cond) {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::UnsupportedExpression,
                path: format!("jobs.{}.if", job.id),
                job_id: Some(job.id.clone()),
                step_index: None,
                message: err,
            });
        }
    }

    // Validate shell compatibility with resolved host_os and re-sync tool_setups.
    let mut new_setups = Vec::new();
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
        if let Some(ref cond) = step.condition {
            if let Err(err) = expr::parse_condition_expr(cond) {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedExpression,
                    path: format!("jobs.{}.steps[{}].if", job.id, step.index),
                    job_id: Some(job.id.clone()),
                    step_index: Some(step.index),
                    message: err,
                });
            }
        }
        match &step.kind {
            StepKind::SetupPython(spec) => {
                new_setups.push(ToolSetupSpec::Python(spec.clone()));
            }
            StepKind::SetupNode(spec) => {
                new_setups.push(ToolSetupSpec::Node(spec.clone()));
            }
            StepKind::SetupRust(spec) => {
                new_setups.push(ToolSetupSpec::Rust(spec.clone()));
            }
            StepKind::Run(run) => {
                if let Some(ref shell) = run.explicit_shell {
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
            _ => {}
        }
    }
    job.tool_setups = new_setups;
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
    fn rejects_unresolved_matrix_key_and_cap_exceeded() {
        let unresolved = plan(
            r#"
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    strategy:
      matrix:
        node: ["20"]
    steps:
      - run: echo "${{ matrix.missing }}"
"#,
        );
        assert!(!unresolved.launchable);
        assert!(unresolved
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::UnsupportedExpression));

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
}
