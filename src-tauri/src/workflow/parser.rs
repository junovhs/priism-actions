use super::expr::Template;
use super::{
    actions, matrix, sha256_hex, ConcurrencySpec, Diagnostic, DiagnosticCode, HostOs, JobPlan,
    MatrixStrategy, RunDefaults, RunSpec, RunnerSpec, Severity, StepKind, StepPlan, TriggerFilters,
    TriggerSpec, WorkflowPlan, WorkflowSource, WORKFLOW_SCHEMA_VERSION,
};
use std::collections::BTreeMap;
use yaml_rust2::{yaml::Hash, Yaml, YamlLoader};

pub fn parse_workflow_yaml(source: WorkflowSource, yaml_text: &str) -> WorkflowPlan {
    let sha256 = sha256_hex(yaml_text.as_bytes());
    let mut diagnostics = Vec::new();

    let docs = match YamlLoader::load_from_str(yaml_text) {
        Ok(docs) => docs,
        Err(err) => {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::YamlSyntax,
                path: "$".to_string(),
                job_id: None,
                step_index: None,
                message: format!("Malformed YAML: {err}"),
            });
            return empty_plan(source, sha256, diagnostics);
        }
    };

    if docs.is_empty() {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::InvalidStructure,
            path: "$".to_string(),
            job_id: None,
            step_index: None,
            message: "Workflow YAML document is empty.".to_string(),
        });
        return empty_plan(source, sha256, diagnostics);
    }

    if docs.len() > 1 {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::InvalidStructure,
            path: "$".to_string(),
            job_id: None,
            step_index: None,
            message: "Workflow YAML must contain a single document.".to_string(),
        });
    }

    let Some(root) = docs[0].as_hash() else {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::InvalidStructure,
            path: "$".to_string(),
            job_id: None,
            step_index: None,
            message: "Workflow root must be a YAML mapping.".to_string(),
        });
        return empty_plan(source, sha256, diagnostics);
    };

    let mut name = None;
    let mut triggers = Vec::new();
    let mut has_on = false;
    let mut permissions = BTreeMap::new();
    let mut env = BTreeMap::new();
    let mut defaults = RunDefaults::default();
    let mut concurrency: Option<ConcurrencySpec> = None;
    let mut jobs_node: Option<&Yaml> = None;

    for (k, v) in root {
        let Some(key) = scalar_key_to_string(k) else {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::InvalidStructure,
                path: "$".to_string(),
                job_id: None,
                step_index: None,
                message: "Workflow root mapping keys must be scalars.".to_string(),
            });
            continue;
        };

        match key.as_str() {
            "name" => match scalar_to_string(v) {
                Some(s) => {
                    check_expression(&s, "name", None, None, &mut diagnostics);
                    name = Some(s);
                }
                None => push_error(
                    &mut diagnostics,
                    DiagnosticCode::InvalidStructure,
                    "name",
                    None,
                    None,
                    "Workflow 'name' must be a scalar.",
                ),
            },
            // Only GitHub shows it.
            "run-name" => {}
            "on" => {
                has_on = true;
                let before = diagnostics.len();
                parse_triggers(v, &mut triggers, &mut diagnostics);
                let runs_here = triggers
                    .iter()
                    .any(|t| !matches!(t, TriggerSpec::Unsupported { .. }));
                if runs_here {
                    // The workflow still runs for its other events.
                    for d in &mut diagnostics[before..] {
                        if d.code == DiagnosticCode::UnsupportedTrigger {
                            d.severity = Severity::Warning;
                            d.message.push_str(" It never starts this workflow here.");
                        }
                    }
                }
            }
            "permissions" => {
                parse_permissions(v, "permissions", None, &mut permissions, &mut diagnostics);
            }
            "env" => {
                parse_env_map(v, "env", None, None, &mut env, &mut diagnostics);
            }
            "defaults" => {
                parse_defaults(v, "defaults", None, &mut defaults, &mut diagnostics);
            }
            "jobs" => {
                jobs_node = Some(v);
            }
            "concurrency" => {
                concurrency = parse_concurrency(v, "concurrency", &mut diagnostics);
            }
            other => {
                push_error(
                    &mut diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    other,
                    None,
                    None,
                    &format!("Unsupported workflow key '{other}'."),
                );
            }
        }
    }

    if !has_on {
        push_error(
            &mut diagnostics,
            DiagnosticCode::MissingRequiredField,
            "on",
            None,
            None,
            "Workflow is missing required 'on' trigger declaration.",
        );
    }

    let mut jobs = Vec::new();
    match jobs_node {
        None => {
            push_error(
                &mut diagnostics,
                DiagnosticCode::MissingRequiredField,
                "jobs",
                None,
                None,
                "Workflow is missing required 'jobs' mapping.",
            );
        }
        Some(node) => match node.as_hash() {
            None => {
                push_error(
                    &mut diagnostics,
                    DiagnosticCode::InvalidStructure,
                    "jobs",
                    None,
                    None,
                    "Workflow 'jobs' must be a mapping.",
                );
            }
            Some(job_map) => {
                if job_map.is_empty() {
                    push_error(
                        &mut diagnostics,
                        DiagnosticCode::MissingRequiredField,
                        "jobs",
                        None,
                        None,
                        "Workflow 'jobs' mapping must contain at least one job.",
                    );
                }
                for (jk, jv) in job_map {
                    let Some(job_id) = scalar_key_to_string(jk) else {
                        push_error(
                            &mut diagnostics,
                            DiagnosticCode::InvalidStructure,
                            "jobs",
                            None,
                            None,
                            "Job IDs must be scalar strings.",
                        );
                        continue;
                    };
                    let job =
                        parse_job(&job_id, jv, &env, &defaults, &permissions, &mut diagnostics);
                    jobs.push(job);
                }
            }
        },
    }

    let (expanded_jobs, matrix_diagnostics) = matrix::expand_matrix_jobs(jobs);
    jobs = expanded_jobs;
    diagnostics.extend(matrix_diagnostics);

    validate_job_needs(&jobs, &mut diagnostics);

    let has_workflow_error = diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error && d.job_id.is_none());
    let launchable = !diagnostics.iter().any(|d| d.severity == Severity::Error);

    for job in &mut jobs {
        let has_job_error = diagnostics.iter().any(|d| {
            d.severity == Severity::Error
                && (d.job_id.as_deref() == Some(&job.id)
                    || (job.template_job_id.is_some()
                        && d.job_id.as_deref() == job.template_job_id.as_deref()))
        });
        job.launchable = !has_workflow_error && !has_job_error;
    }

    WorkflowPlan {
        schema_version: WORKFLOW_SCHEMA_VERSION,
        source,
        sha256,
        name,
        triggers,
        permissions,
        env,
        defaults,
        concurrency,
        jobs,
        diagnostics,
        launchable,
        routed_local: Vec::new(),
    }
}

fn empty_plan(
    source: WorkflowSource,
    sha256: String,
    diagnostics: Vec<Diagnostic>,
) -> WorkflowPlan {
    WorkflowPlan {
        schema_version: WORKFLOW_SCHEMA_VERSION,
        source,
        sha256,
        name: None,
        triggers: Vec::new(),
        permissions: BTreeMap::new(),
        env: BTreeMap::new(),
        defaults: RunDefaults::default(),
        concurrency: None,
        jobs: Vec::new(),
        diagnostics,
        launchable: false,
        routed_local: Vec::new(),
    }
}

fn push_warning(
    diagnostics: &mut Vec<Diagnostic>,
    code: DiagnosticCode,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    message: &str,
) {
    diagnostics.push(Diagnostic {
        severity: Severity::Warning,
        code,
        path: path.to_string(),
        job_id: job_id.map(str::to_string),
        step_index,
        message: message.to_string(),
    });
}

fn parse_concurrency(
    node: &Yaml,
    path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<ConcurrencySpec> {
    let spec = match node {
        Yaml::String(_) | Yaml::Integer(_) | Yaml::Real(_) | Yaml::Boolean(_) => {
            let group = scalar_to_string(node)?;
            Some(ConcurrencySpec {
                group,
                cancel_in_progress: None,
            })
        }
        Yaml::Hash(map) => {
            let mut group: Option<String> = None;
            let mut cancel_in_progress: Option<String> = None;
            for (k, v) in map {
                let Some(key) = scalar_key_to_string(k) else {
                    push_error(
                        diagnostics,
                        DiagnosticCode::InvalidStructure,
                        path,
                        None,
                        None,
                        "Concurrency mapping keys must be scalar strings.",
                    );
                    continue;
                };
                let field_path = format!("{path}.{key}");
                match key.as_str() {
                    "group" => match scalar_to_string(v) {
                        Some(s) => group = Some(s),
                        None => push_error(
                            diagnostics,
                            DiagnosticCode::InvalidValue,
                            &field_path,
                            None,
                            None,
                            "Concurrency 'group' must be a scalar value.",
                        ),
                    },
                    "cancel-in-progress" => match scalar_to_string(v) {
                        Some(s) => cancel_in_progress = Some(s),
                        None => push_error(
                            diagnostics,
                            DiagnosticCode::InvalidValue,
                            &field_path,
                            None,
                            None,
                            "Concurrency 'cancel-in-progress' must be a scalar value.",
                        ),
                    },
                    other => push_error(
                        diagnostics,
                        DiagnosticCode::UnsupportedFeature,
                        &field_path,
                        None,
                        None,
                        &format!("Unsupported concurrency key '{other}'."),
                    ),
                }
            }
            match group {
                Some(group) => Some(ConcurrencySpec {
                    group,
                    cancel_in_progress,
                }),
                None => {
                    push_error(
                        diagnostics,
                        DiagnosticCode::MissingRequiredField,
                        &format!("{path}.group"),
                        None,
                        None,
                        "Concurrency mapping is missing required 'group' field.",
                    );
                    None
                }
            }
        }
        _ => {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                None,
                None,
                "Workflow 'concurrency' must be a scalar string or mapping.",
            );
            None
        }
    };

    if spec.is_some() {
        push_warning(
            diagnostics,
            DiagnosticCode::UnsupportedFeature,
            path,
            None,
            None,
            "Workflow 'concurrency' is parsed for planning but not enforced during local runs.",
        );
    }

    spec
}

fn push_error(
    diagnostics: &mut Vec<Diagnostic>,
    code: DiagnosticCode,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    message: &str,
) {
    diagnostics.push(Diagnostic {
        severity: Severity::Error,
        code,
        path: path.to_string(),
        job_id: job_id.map(str::to_string),
        step_index,
        message: message.to_string(),
    });
}

fn validate_job_needs(jobs: &[JobPlan], diagnostics: &mut Vec<Diagnostic>) {
    let known: std::collections::BTreeSet<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
    let mut has_unknown = false;
    for job in jobs {
        for dep in &job.needs {
            if !known.contains(dep.as_str()) {
                has_unknown = true;
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &format!("jobs.{}.needs", job.id),
                    Some(&job.id),
                    None,
                    &format!("Job '{}' depends on unknown job '{dep}'.", job.id),
                );
            }
        }
    }
    if !has_unknown {
        if let Err(err) = super::events::topo_sort_jobs(jobs) {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                "jobs",
                None,
                None,
                &err,
            );
        }
    }
}

fn scalar_key_to_string(y: &Yaml) -> Option<String> {
    scalar_to_string(y)
}

fn scalar_to_string(y: &Yaml) -> Option<String> {
    match y {
        Yaml::String(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        Yaml::Real(r) => Some(r.clone()),
        Yaml::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

/// For values that must be known before anything runs.
fn check_expression(
    value: &str,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    check_early_expression(value, path, job_id, step_index, false, diagnostics);
}

/// As above, but a matrix job may take the value from its matrix.
fn check_early_expression(
    value: &str,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    allow_matrix_expr: bool,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if value.contains("${{")
        && !(allow_matrix_expr && matrix::has_only_allowed_matrix_expressions(value))
    {
        push_error(
            diagnostics,
            DiagnosticCode::UnsupportedExpression,
            path,
            job_id,
            step_index,
            "Expressions ('${{ ... }}') are not supported here.",
        );
    }
}

/// For values filled in as the job runs. Only a step can use what earlier steps left.
fn check_template(
    value: &str,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if !value.contains("${{") {
        return;
    }
    let problem = match Template::parse(value) {
        Err(err) => err,
        Ok(template) if step_index.is_none() && template.uses("steps") => {
            "'steps' is only available inside a step.".to_owned()
        }
        Ok(template) if job_id.is_none() && !template.uses_only(&["github", "inputs"]) => {
            "Only 'github' and 'inputs' are available here.".to_owned()
        }
        Ok(_) => return,
    };
    push_error(
        diagnostics,
        DiagnosticCode::UnsupportedExpression,
        path,
        job_id,
        step_index,
        &problem,
    );
}

fn parse_string_list(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<String> {
    parse_string_list_ctx(node, path, job_id, step_index, false, diagnostics)
}

fn parse_string_list_ctx(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    allow_matrix_expr: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<String> {
    match node {
        Yaml::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let item_path = format!("{path}[{idx}]");
                match scalar_to_string(item) {
                    Some(s) => {
                        check_early_expression(
                            &s,
                            &item_path,
                            job_id,
                            step_index,
                            allow_matrix_expr,
                            diagnostics,
                        );
                        out.push(s);
                    }
                    None => push_error(
                        diagnostics,
                        DiagnosticCode::InvalidStructure,
                        &item_path,
                        job_id,
                        step_index,
                        "Expected a scalar value in list.",
                    ),
                }
            }
            out
        }
        other => match scalar_to_string(other) {
            Some(s) => {
                check_early_expression(
                    &s,
                    path,
                    job_id,
                    step_index,
                    allow_matrix_expr,
                    diagnostics,
                );
                vec![s]
            }
            None => {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    path,
                    job_id,
                    step_index,
                    "Expected a scalar or list of scalars.",
                );
                Vec::new()
            }
        },
    }
}

fn parse_triggers(node: &Yaml, triggers: &mut Vec<TriggerSpec>, diagnostics: &mut Vec<Diagnostic>) {
    match node {
        Yaml::String(_) | Yaml::Integer(_) | Yaml::Real(_) | Yaml::Boolean(_) => {
            if let Some(event) = scalar_to_string(node) {
                parse_single_trigger(&event, &Yaml::Null, diagnostics, triggers);
            }
        }
        Yaml::Array(items) => {
            if items.is_empty() {
                push_error(
                    diagnostics,
                    DiagnosticCode::MissingRequiredField,
                    "on",
                    None,
                    None,
                    "Trigger list 'on' must not be empty.",
                );
            }
            for (idx, item) in items.iter().enumerate() {
                match scalar_to_string(item) {
                    Some(event) => parse_single_trigger(&event, &Yaml::Null, diagnostics, triggers),
                    None => push_error(
                        diagnostics,
                        DiagnosticCode::InvalidStructure,
                        &format!("on[{idx}]"),
                        None,
                        None,
                        "Trigger event name must be a string.",
                    ),
                }
            }
        }
        Yaml::Hash(map) => {
            if map.is_empty() {
                push_error(
                    diagnostics,
                    DiagnosticCode::MissingRequiredField,
                    "on",
                    None,
                    None,
                    "Trigger mapping 'on' must not be empty.",
                );
            }
            for (k, v) in map {
                let Some(event) = scalar_key_to_string(k) else {
                    push_error(
                        diagnostics,
                        DiagnosticCode::InvalidStructure,
                        "on",
                        None,
                        None,
                        "Trigger event key must be a string.",
                    );
                    continue;
                };
                parse_single_trigger(&event, v, diagnostics, triggers);
            }
        }
        _ => {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                "on",
                None,
                None,
                "Workflow 'on' must be a string, list, or mapping.",
            );
        }
    }
}

fn parse_single_trigger(
    event: &str,
    config: &Yaml,
    diagnostics: &mut Vec<Diagnostic>,
    triggers: &mut Vec<TriggerSpec>,
) {
    let path = format!("on.{event}");
    match event {
        "push" => {
            let filters = parse_trigger_filters(config, &path, diagnostics);
            triggers.push(TriggerSpec::Push(filters));
        }
        "pull_request" => {
            let filters = parse_trigger_filters(config, &path, diagnostics);
            triggers.push(TriggerSpec::PullRequest(filters));
        }
        "workflow_dispatch" => {
            let mut inputs = BTreeMap::new();
            if let Some(map) = config.as_hash() {
                for (k, v) in map {
                    let Some(key) = scalar_key_to_string(k) else {
                        continue;
                    };
                    if key == "inputs" {
                        if let Some(input_map) = v.as_hash() {
                            for (ik, iv) in input_map {
                                if let Some(input_name) = scalar_key_to_string(ik) {
                                    let desc = iv
                                        .as_hash()
                                        .and_then(|h| h.get(&Yaml::String("description".into())))
                                        .and_then(scalar_to_string)
                                        .unwrap_or_default();
                                    check_expression(
                                        &desc,
                                        &format!("{path}.inputs.{input_name}"),
                                        None,
                                        None,
                                        diagnostics,
                                    );
                                    inputs.insert(input_name, desc);
                                }
                            }
                        } else if !matches!(v, Yaml::Null) {
                            push_error(
                                diagnostics,
                                DiagnosticCode::InvalidStructure,
                                &format!("{path}.inputs"),
                                None,
                                None,
                                "workflow_dispatch.inputs must be a mapping.",
                            );
                        }
                    } else {
                        push_error(
                            diagnostics,
                            DiagnosticCode::UnsupportedFeature,
                            &format!("{path}.{key}"),
                            None,
                            None,
                            &format!("Unsupported workflow_dispatch key '{key}'."),
                        );
                    }
                }
            } else if !matches!(config, Yaml::Null) {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &path,
                    None,
                    None,
                    "workflow_dispatch trigger config must be null or a mapping.",
                );
            }
            triggers.push(TriggerSpec::WorkflowDispatch { inputs });
        }
        "schedule" => {
            let mut crons = Vec::new();
            match config {
                Yaml::Array(items) => {
                    for (idx, item) in items.iter().enumerate() {
                        let item_path = format!("{path}[{idx}]");
                        match item.as_hash() {
                            Some(h) => {
                                if let Some(c) = h.get(&Yaml::String("cron".into())) {
                                    match scalar_to_string(c) {
                                        Some(s) => {
                                            if let Err(err) = super::events::validate_cron(&s) {
                                                push_error(
                                                    diagnostics,
                                                    DiagnosticCode::InvalidValue,
                                                    &format!("{item_path}.cron"),
                                                    None,
                                                    None,
                                                    &err,
                                                );
                                            }
                                            crons.push(s);
                                        }
                                        None => push_error(
                                            diagnostics,
                                            DiagnosticCode::InvalidValue,
                                            &format!("{item_path}.cron"),
                                            None,
                                            None,
                                            "Schedule 'cron' must be a string.",
                                        ),
                                    }
                                } else {
                                    push_error(
                                        diagnostics,
                                        DiagnosticCode::MissingRequiredField,
                                        &format!("{item_path}.cron"),
                                        None,
                                        None,
                                        "Schedule entry is missing 'cron'.",
                                    );
                                }
                            }
                            None => push_error(
                                diagnostics,
                                DiagnosticCode::InvalidStructure,
                                &item_path,
                                None,
                                None,
                                "Schedule entry must be a mapping containing 'cron'.",
                            ),
                        }
                    }
                }
                _ => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &path,
                    None,
                    None,
                    "Trigger 'schedule' must be a list of mappings with 'cron'.",
                ),
            }
            triggers.push(TriggerSpec::Schedule { crons });
        }
        other => {
            push_error(
                diagnostics,
                DiagnosticCode::UnsupportedTrigger,
                &path,
                None,
                None,
                &format!("Unsupported trigger event '{other}'."),
            );
            triggers.push(TriggerSpec::Unsupported {
                event_name: other.to_string(),
            });
        }
    }
}

fn parse_trigger_filters(
    config: &Yaml,
    path: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> TriggerFilters {
    let mut filters = TriggerFilters::default();
    if matches!(config, Yaml::Null) {
        return filters;
    }
    let Some(map) = config.as_hash() else {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            None,
            None,
            "Trigger configuration must be null or a mapping.",
        );
        return filters;
    };

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                None,
                None,
                "Trigger filter key must be a string.",
            );
            continue;
        };
        let field_path = format!("{path}.{key}");
        match key.as_str() {
            "branches" => {
                filters.branches = parse_string_list(v, &field_path, None, None, diagnostics);
            }
            "branches-ignore" => {
                filters.branches_ignore =
                    parse_string_list(v, &field_path, None, None, diagnostics);
            }
            "tags" => {
                filters.tags = parse_string_list(v, &field_path, None, None, diagnostics);
            }
            "tags-ignore" => {
                filters.tags_ignore = parse_string_list(v, &field_path, None, None, diagnostics);
            }
            "paths" => {
                filters.paths = parse_string_list(v, &field_path, None, None, diagnostics);
            }
            "paths-ignore" => {
                filters.paths_ignore = parse_string_list(v, &field_path, None, None, diagnostics);
            }
            "types" => {
                filters.types = parse_string_list(v, &field_path, None, None, diagnostics);
            }
            other => {
                push_error(
                    diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    &field_path,
                    None,
                    None,
                    &format!("Unsupported trigger filter '{other}'."),
                );
            }
        }
    }

    if !filters.branches.is_empty() && !filters.branches_ignore.is_empty() {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            None,
            None,
            "Trigger cannot specify both 'branches' and 'branches-ignore'.",
        );
    }
    if !filters.tags.is_empty() && !filters.tags_ignore.is_empty() {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            None,
            None,
            "Trigger cannot specify both 'tags' and 'tags-ignore'.",
        );
    }
    if !filters.paths.is_empty() && !filters.paths_ignore.is_empty() {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            None,
            None,
            "Trigger cannot specify both 'paths' and 'paths-ignore'.",
        );
    }

    filters
}

fn parse_permissions(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    out: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match node {
        Yaml::String(_) => {
            if let Some(val) = scalar_to_string(node) {
                check_expression(&val, path, job_id, None, diagnostics);
                out.insert("*".to_string(), val.clone());
                if val != "read-all" {
                    push_error(
                        diagnostics,
                        DiagnosticCode::UnsupportedPermission,
                        path,
                        job_id,
                        None,
                        &format!(
                            "Unsupported permissions shorthand '{val}'; only 'read-all' or read/none scopes are allowed."
                        ),
                    );
                }
            }
        }
        Yaml::Hash(map) => {
            for (k, v) in map {
                let Some(scope) = scalar_key_to_string(k) else {
                    push_error(
                        diagnostics,
                        DiagnosticCode::InvalidStructure,
                        path,
                        job_id,
                        None,
                        "Permission scope key must be a string.",
                    );
                    continue;
                };
                let scope_path = format!("{path}.{scope}");
                match scalar_to_string(v) {
                    Some(level) => {
                        check_expression(&level, &scope_path, job_id, None, diagnostics);
                        out.insert(scope.clone(), level.clone());
                        if level != "read" && level != "none" {
                            push_error(
                                diagnostics,
                                DiagnosticCode::UnsupportedPermission,
                                &scope_path,
                                job_id,
                                None,
                                &format!(
                                    "Permission '{scope}: {level}' is not allowed; only 'read' or 'none' are supported."
                                ),
                            );
                        }
                    }
                    None => push_error(
                        diagnostics,
                        DiagnosticCode::InvalidValue,
                        &scope_path,
                        job_id,
                        None,
                        "Permission level must be a scalar string.",
                    ),
                }
            }
        }
        Yaml::Null => {}
        _ => push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            job_id,
            None,
            "Permissions must be a string shorthand or mapping.",
        ),
    }
}

fn parse_env_map(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    out: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    parse_env_map_ctx(node, path, job_id, step_index, false, out, diagnostics);
}

fn parse_env_map_ctx(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    allow_matrix_expr: bool,
    out: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(map) = node.as_hash() else {
        if matches!(node, Yaml::Null) {
            return;
        }
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            job_id,
            step_index,
            "Environment 'env' must be a mapping.",
        );
        return;
    };

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                job_id,
                step_index,
                "Environment variable name must be a scalar string.",
            );
            continue;
        };
        let env_path = format!("{path}.{key}");
        check_early_expression(
            &key,
            &env_path,
            job_id,
            step_index,
            allow_matrix_expr,
            diagnostics,
        );
        match scalar_to_string(v) {
            Some(val) => {
                check_template(&val, &env_path, job_id, step_index, diagnostics);
                out.insert(key, val);
            }
            None if matches!(v, Yaml::Null) => {
                out.insert(key, String::new());
            }
            None => push_error(
                diagnostics,
                DiagnosticCode::InvalidValue,
                &env_path,
                job_id,
                step_index,
                "Environment variable value must be a scalar.",
            ),
        }
    }
}

fn parse_defaults(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    out: &mut RunDefaults,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(map) = node.as_hash() else {
        if matches!(node, Yaml::Null) {
            return;
        }
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            job_id,
            None,
            "'defaults' must be a mapping.",
        );
        return;
    };

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                job_id,
                None,
                "'defaults' key must be a string.",
            );
            continue;
        };
        let section_path = format!("{path}.{key}");
        if key != "run" {
            push_error(
                diagnostics,
                DiagnosticCode::UnsupportedFeature,
                &section_path,
                job_id,
                None,
                &format!("Unsupported defaults section '{key}'."),
            );
            continue;
        }
        let Some(run_map) = v.as_hash() else {
            if matches!(v, Yaml::Null) {
                continue;
            }
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                &section_path,
                job_id,
                None,
                "'defaults.run' must be a mapping.",
            );
            continue;
        };
        for (rk, rv) in run_map {
            let Some(run_key) = scalar_key_to_string(rk) else {
                continue;
            };
            let field_path = format!("{section_path}.{run_key}");
            match run_key.as_str() {
                "shell" => match scalar_to_string(rv) {
                    Some(s) => {
                        check_expression(&s, &field_path, job_id, None, diagnostics);
                        let allowed = if job_id.is_some() {
                            matches!(s.as_str(), "bash" | "sh" | "pwsh" | "powershell" | "cmd")
                        } else {
                            s == "bash" || s == "sh"
                        };
                        if allowed {
                            out.shell = Some(s);
                        } else {
                            push_error(
                                diagnostics,
                                DiagnosticCode::InvalidValue,
                                &field_path,
                                job_id,
                                None,
                                &format!(
                                    "Unsupported shell '{s}'; only 'bash' and 'sh' are supported at workflow level ('pwsh' is allowed on Windows jobs)."
                                ),
                            );
                        }
                    }
                    None => push_error(
                        diagnostics,
                        DiagnosticCode::InvalidValue,
                        &field_path,
                        job_id,
                        None,
                        "'defaults.run.shell' must be a string.",
                    ),
                },
                "working-directory" => match scalar_to_string(rv) {
                    Some(s) => {
                        check_expression(&s, &field_path, job_id, None, diagnostics);
                        if validate_working_directory(&s, &field_path, job_id, None, diagnostics) {
                            out.working_directory = Some(s);
                        }
                    }
                    None => push_error(
                        diagnostics,
                        DiagnosticCode::InvalidValue,
                        &field_path,
                        job_id,
                        None,
                        "'defaults.run.working-directory' must be a string.",
                    ),
                },
                other => push_error(
                    diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    &field_path,
                    job_id,
                    None,
                    &format!("Unsupported defaults.run key '{other}'."),
                ),
            }
        }
    }
}

fn parse_job(
    job_id: &str,
    node: &Yaml,
    workflow_env: &BTreeMap<String, String>,
    workflow_defaults: &RunDefaults,
    workflow_permissions: &BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) -> JobPlan {
    let job_path = format!("jobs.{job_id}");
    let mut name = None;
    let mut runner = RunnerSpec {
        labels: Vec::new(),
        host_os: HostOs::Unsupported,
    };
    let mut has_runs_on = false;
    let mut needs = Vec::new();
    let mut condition = None;
    let mut permissions = workflow_permissions.clone();
    let mut env = workflow_env.clone();
    let mut defaults = workflow_defaults.clone();
    let mut timeout_minutes = None;
    let mut strategy: Option<MatrixStrategy> = None;
    let mut checkout = None;
    let mut steps = Vec::new();
    let mut steps_node: Option<&Yaml> = None;
    let mut outputs = BTreeMap::new();

    let Some(map) = node.as_hash() else {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            &job_path,
            Some(job_id),
            None,
            "Job definition must be a mapping.",
        );
        return JobPlan {
            id: job_id.to_string(),
            name,
            runner,
            needs,
            condition,
            permissions,
            env,
            defaults,
            timeout_minutes,
            strategy,
            matrix_values: BTreeMap::new(),
            template_job_id: None,
            checkout,
            tool_setups: Vec::new(),
            steps,
            outputs,
            launchable: false,
        };
    };

    let allow_matrix_expr = map.contains_key(&Yaml::String("strategy".into()));

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                &job_path,
                Some(job_id),
                None,
                "Job mapping keys must be strings.",
            );
            continue;
        };
        let field_path = format!("{job_path}.{key}");
        match key.as_str() {
            "name" => match scalar_to_string(v) {
                Some(s) => {
                    check_template(&s, &field_path, Some(job_id), None, diagnostics);
                    name = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    None,
                    "Job 'name' must be a scalar string.",
                ),
            },
            "runs-on" => {
                has_runs_on = true;
                runner = parse_runs_on(v, &field_path, job_id, allow_matrix_expr, diagnostics);
            }
            "needs" => {
                needs = parse_string_list(v, &field_path, Some(job_id), None, diagnostics);
            }
            "if" => match scalar_to_string(v) {
                Some(s) => {
                    if let Err(err) = job_condition(&s) {
                        push_error(
                            diagnostics,
                            DiagnosticCode::UnsupportedExpression,
                            &field_path,
                            Some(job_id),
                            None,
                            &err,
                        );
                    }
                    condition = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    None,
                    "Job 'if' condition must be a scalar.",
                ),
            },
            "permissions" => {
                let mut job_perms = BTreeMap::new();
                parse_permissions(v, &field_path, Some(job_id), &mut job_perms, diagnostics);
                permissions = job_perms;
            }
            "env" => {
                parse_env_map_ctx(
                    v,
                    &field_path,
                    Some(job_id),
                    None,
                    allow_matrix_expr,
                    &mut env,
                    diagnostics,
                );
            }
            "defaults" => {
                parse_defaults(v, &field_path, Some(job_id), &mut defaults, diagnostics);
            }
            "timeout-minutes" => {
                timeout_minutes =
                    parse_positive_u32(v, &field_path, Some(job_id), None, diagnostics);
            }
            "strategy" => {
                strategy = parse_strategy(v, &field_path, job_id, diagnostics);
            }
            "steps" => {
                steps_node = Some(v);
            }
            "outputs" => {
                parse_env_map_ctx(
                    v,
                    &field_path,
                    Some(job_id),
                    // Outputs are read when the job ends, so they can use its steps.
                    Some(0),
                    false,
                    &mut outputs,
                    diagnostics,
                );
            }
            // One job runs at a time, so jobs in a group never overlap.
            "concurrency" => {}
            "services" | "container" | "environment" | "uses" | "secrets" => {
                push_error(
                    diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    &field_path,
                    Some(job_id),
                    None,
                    &format!("Unsupported job feature '{key}'."),
                );
            }
            other => {
                push_error(
                    diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    &field_path,
                    Some(job_id),
                    None,
                    &format!("Unsupported job key '{other}'."),
                );
            }
        }
    }

    if !has_runs_on {
        push_error(
            diagnostics,
            DiagnosticCode::MissingRequiredField,
            &format!("{job_path}.runs-on"),
            Some(job_id),
            None,
            "Job is missing required 'runs-on'.",
        );
    }

    match steps_node {
        None => {
            push_error(
                diagnostics,
                DiagnosticCode::MissingRequiredField,
                &format!("{job_path}.steps"),
                Some(job_id),
                None,
                "Job is missing required 'steps' list.",
            );
        }
        Some(node) => match node.as_vec() {
            None => {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &format!("{job_path}.steps"),
                    Some(job_id),
                    None,
                    "Job 'steps' must be a YAML list.",
                );
            }
            Some(step_list) => {
                if step_list.is_empty() {
                    push_error(
                        diagnostics,
                        DiagnosticCode::MissingRequiredField,
                        &format!("{job_path}.steps"),
                        Some(job_id),
                        None,
                        "Job 'steps' must contain at least one step.",
                    );
                }
                for (index, step_yaml) in step_list.iter().enumerate() {
                    let step = parse_step(
                        job_id,
                        index,
                        step_yaml,
                        &env,
                        &defaults,
                        runner.host_os,
                        allow_matrix_expr,
                        diagnostics,
                    );
                    if let StepKind::Checkout(spec) = &step.kind {
                        checkout.get_or_insert_with(|| spec.clone());
                    }
                    steps.push(step);
                }
            }
        },
    }

    // Validate job-level defaults.run.shell compatibility for non-matrix jobs when explicitly set on the job.
    if !allow_matrix_expr && defaults.shell != workflow_defaults.shell {
        if let Some(ref shell) = defaults.shell {
            if !matrix::is_shell_supported_on(shell, runner.host_os) {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &format!("{job_path}.defaults.run.shell"),
                    Some(job_id),
                    None,
                    &matrix::unsupported_shell_message(shell, runner.host_os),
                );
            }
        }
    }

    JobPlan {
        id: job_id.to_string(),
        name,
        runner,
        needs,
        condition,
        permissions,
        env,
        defaults,
        timeout_minutes,
        strategy,
        matrix_values: BTreeMap::new(),
        template_job_id: None,
        checkout,
        tool_setups: matrix::tool_setups(&steps),
        steps,
        outputs,
        launchable: false,
    }
}

fn parse_strategy(
    node: &Yaml,
    path: &str,
    job_id: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<MatrixStrategy> {
    let Some(map) = node.as_hash() else {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            Some(job_id),
            None,
            "Job 'strategy' must be a mapping.",
        );
        return None;
    };

    let mut strategy = MatrixStrategy::default();
    let mut has_matrix = false;

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                Some(job_id),
                None,
                "Job 'strategy' keys must be strings.",
            );
            continue;
        };
        let field_path = format!("{path}.{key}");
        match key.as_str() {
            "fail-fast" => match v {
                Yaml::Boolean(b) => strategy.fail_fast = *b,
                Yaml::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "true" => strategy.fail_fast = true,
                    "false" => strategy.fail_fast = false,
                    _ => push_error(
                        diagnostics,
                        DiagnosticCode::InvalidValue,
                        &field_path,
                        Some(job_id),
                        None,
                        "strategy.fail-fast must be a boolean.",
                    ),
                },
                _ => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    None,
                    "strategy.fail-fast must be a boolean.",
                ),
            },
            "max-parallel" => {
                strategy.max_parallel =
                    parse_positive_u32(v, &field_path, Some(job_id), None, diagnostics);
            }
            "matrix" => {
                has_matrix = true;
                parse_matrix(v, &field_path, job_id, &mut strategy, diagnostics);
            }
            other => {
                push_error(
                    diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    &field_path,
                    Some(job_id),
                    None,
                    &format!("Unsupported strategy key '{other}'."),
                );
            }
        }
    }

    if !has_matrix {
        push_error(
            diagnostics,
            DiagnosticCode::MissingRequiredField,
            &format!("{path}.matrix"),
            Some(job_id),
            None,
            "Job 'strategy' requires a 'matrix' mapping.",
        );
        return None;
    }

    Some(strategy)
}

fn parse_matrix(
    node: &Yaml,
    path: &str,
    job_id: &str,
    strategy: &mut MatrixStrategy,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(map) = node.as_hash() else {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            Some(job_id),
            None,
            "strategy.matrix must be a mapping.",
        );
        return;
    };

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                Some(job_id),
                None,
                "strategy.matrix keys must be strings.",
            );
            continue;
        };
        let field_path = format!("{path}.{key}");
        match key.as_str() {
            "include" => {
                strategy.include = parse_matrix_entry_list(v, &field_path, job_id, diagnostics);
            }
            "exclude" => {
                strategy.exclude = parse_matrix_entry_list(v, &field_path, job_id, diagnostics);
            }
            axis => {
                let values = parse_string_list(v, &field_path, Some(job_id), None, diagnostics);
                strategy.axes.insert(axis.to_string(), values);
            }
        }
    }
}

fn parse_matrix_entry_list(
    node: &Yaml,
    path: &str,
    job_id: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<BTreeMap<String, String>> {
    let Some(items) = node.as_vec() else {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            Some(job_id),
            None,
            "Matrix 'include'/'exclude' must be a list of mappings.",
        );
        return Vec::new();
    };

    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let item_path = format!("{path}[{idx}]");
        let Some(map) = item.as_hash() else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                &item_path,
                Some(job_id),
                None,
                "Matrix 'include'/'exclude' entries must be mappings.",
            );
            continue;
        };
        let mut entry = BTreeMap::new();
        for (ek, ev) in map {
            let Some(k) = scalar_key_to_string(ek) else {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &item_path,
                    Some(job_id),
                    None,
                    "Matrix entry keys must be strings.",
                );
                continue;
            };
            match scalar_to_string(ev) {
                Some(val) => {
                    entry.insert(k, val);
                }
                None => {
                    push_error(
                        diagnostics,
                        DiagnosticCode::InvalidValue,
                        &format!("{item_path}.{k}"),
                        Some(job_id),
                        None,
                        "Matrix entry values must be scalars.",
                    );
                }
            }
        }
        out.push(entry);
    }
    out
}

fn parse_runs_on(
    node: &Yaml,
    path: &str,
    job_id: &str,
    allow_matrix_expr: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> RunnerSpec {
    let labels = parse_string_list_ctx(
        node,
        path,
        Some(job_id),
        None,
        allow_matrix_expr,
        diagnostics,
    );
    if labels.is_empty() {
        push_error(
            diagnostics,
            DiagnosticCode::MissingRequiredField,
            path,
            Some(job_id),
            None,
            "Job 'runs-on' must specify at least one runner label.",
        );
        return RunnerSpec {
            labels,
            host_os: HostOs::Unsupported,
        };
    }

    let mut host_os = HostOs::Unsupported;
    for label in &labels {
        if allow_matrix_expr
            && label.contains("${{")
            && matrix::has_only_allowed_matrix_expressions(label)
        {
            // Deferred to matrix::expand_matrix_jobs for substitution & re-resolution.
            host_os = HostOs::Unsupported;
            continue;
        }
        let resolved = matrix::resolve_host_os(label);
        if resolved == HostOs::Unsupported {
            host_os = HostOs::Unsupported;
            push_error(
                diagnostics,
                DiagnosticCode::UnsupportedRunner,
                path,
                Some(job_id),
                None,
                &format!("Unsupported runner label '{label}'."),
            );
            break;
        }
        host_os = resolved;
    }

    RunnerSpec { labels, host_os }
}

fn parse_step(
    job_id: &str,
    index: usize,
    node: &Yaml,
    job_env: &BTreeMap<String, String>,
    job_defaults: &RunDefaults,
    host_os: HostOs,
    allow_matrix_expr: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepPlan {
    let step_path = format!("jobs.{job_id}.steps[{index}]");
    let mut id = None;
    let mut name = None;
    let mut condition = None;
    let mut continue_on_error = false;
    let mut timeout_minutes = None;
    let mut env = job_env.clone();
    let mut own_env = BTreeMap::new();
    let mut with_problems = Vec::new();
    let mut uses: Option<String> = None;
    let mut run_cmd: Option<String> = None;
    let mut with = BTreeMap::new();
    let mut explicit_shell: Option<String> = None;
    let mut explicit_wd: Option<String> = None;

    let Some(map) = node.as_hash() else {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            &step_path,
            Some(job_id),
            Some(index),
            "Step must be a YAML mapping.",
        );
        return StepPlan {
            index,
            id,
            name,
            condition,
            continue_on_error,
            timeout_minutes,
            env,
            own_env: Vec::new(),
            kind: StepKind::UnsupportedAction {
                uses: String::new(),
                action: None,
                with,
            },
        };
    };

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                &step_path,
                Some(job_id),
                Some(index),
                "Step mapping keys must be strings.",
            );
            continue;
        };
        let field_path = format!("{step_path}.{key}");
        match key.as_str() {
            "id" => match scalar_to_string(v) {
                Some(s) => {
                    check_expression(&s, &field_path, Some(job_id), Some(index), diagnostics);
                    id = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'id' must be a string.",
                ),
            },
            "name" => match scalar_to_string(v) {
                Some(s) => {
                    check_template(&s, &field_path, Some(job_id), Some(index), diagnostics);
                    name = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'name' must be a string.",
                ),
            },
            "if" => match scalar_to_string(v) {
                Some(s) => {
                    if let Err(err) = super::expr::parse_condition_expr(&s) {
                        push_error(
                            diagnostics,
                            DiagnosticCode::UnsupportedExpression,
                            &field_path,
                            Some(job_id),
                            Some(index),
                            &err,
                        );
                    }
                    condition = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'if' condition must be a scalar.",
                ),
            },
            "continue-on-error" => match v {
                Yaml::Boolean(b) => {
                    continue_on_error = *b;
                }
                Yaml::String(s) => {
                    check_expression(s, &field_path, Some(job_id), Some(index), diagnostics);
                    match s.trim().to_ascii_lowercase().as_str() {
                        "true" => {
                            continue_on_error = true;
                        }
                        "false" => continue_on_error = false,
                        _ => push_error(
                            diagnostics,
                            DiagnosticCode::InvalidValue,
                            &field_path,
                            Some(job_id),
                            Some(index),
                            "Step 'continue-on-error' must be a boolean.",
                        ),
                    }
                }
                _ => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'continue-on-error' must be a boolean.",
                ),
            },
            "timeout-minutes" => {
                timeout_minutes =
                    parse_positive_u32(v, &field_path, Some(job_id), Some(index), diagnostics);
            }
            "env" => {
                parse_env_map_ctx(
                    v,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    allow_matrix_expr,
                    &mut own_env,
                    diagnostics,
                );
            }
            "uses" => match scalar_to_string(v) {
                Some(s) => {
                    check_expression(&s, &field_path, Some(job_id), Some(index), diagnostics);
                    uses = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'uses' must be a string.",
                ),
            },
            "with" => {
                parse_with_map(
                    v,
                    &field_path,
                    job_id,
                    index,
                    allow_matrix_expr,
                    &mut with,
                    &mut with_problems,
                );
            }
            "run" => match scalar_to_string(v) {
                Some(s) => {
                    check_template(&s, &field_path, Some(job_id), Some(index), diagnostics);
                    run_cmd = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'run' must be a string.",
                ),
            },
            "shell" => match scalar_to_string(v) {
                Some(s) => {
                    check_early_expression(
                        &s,
                        &field_path,
                        Some(job_id),
                        Some(index),
                        allow_matrix_expr,
                        diagnostics,
                    );
                    explicit_shell = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'shell' must be a string.",
                ),
            },
            "working-directory" => match scalar_to_string(v) {
                Some(s) => {
                    check_template(&s, &field_path, Some(job_id), Some(index), diagnostics);
                    explicit_wd = Some(s);
                }
                None => push_error(
                    diagnostics,
                    DiagnosticCode::InvalidValue,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    "Step 'working-directory' must be a string.",
                ),
            },
            other => {
                push_error(
                    diagnostics,
                    DiagnosticCode::UnsupportedFeature,
                    &field_path,
                    Some(job_id),
                    Some(index),
                    &format!("Unsupported step key '{other}'."),
                );
            }
        }
    }

    env.extend(own_env.clone());
    let own_env = own_env.into_keys().collect();
    // A cache step does nothing here, so it does not matter what it was given.
    if !uses.as_deref().is_some_and(actions::is_cache_step) {
        diagnostics.append(&mut with_problems);
    }

    let kind = match (uses, run_cmd) {
        (Some(u), None) => {
            if explicit_shell.is_some() {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &format!("{step_path}.shell"),
                    Some(job_id),
                    Some(index),
                    "Step with 'uses' cannot specify 'shell'.",
                );
            }
            if explicit_wd.is_some() {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &format!("{step_path}.working-directory"),
                    Some(job_id),
                    Some(index),
                    "Step with 'uses' cannot specify 'working-directory'.",
                );
            }
            if actions::is_tool_setup_step(&u) {
                // Tools are found before the first step runs.
                for (key, value) in &with {
                    if Template::parse(value).is_ok_and(|t| t.uses("steps")) {
                        push_error(
                            diagnostics,
                            DiagnosticCode::UnsupportedExpression,
                            &format!("{step_path}.with.{key}"),
                            Some(job_id),
                            Some(index),
                            "A tool's version cannot come from an earlier step yet.",
                        );
                    }
                }
            }
            actions::plan_uses_step(&u, &with, &step_path, job_id, index, diagnostics)
        }
        (None, Some(command)) => {
            if !with.is_empty() {
                push_error(
                    diagnostics,
                    DiagnosticCode::InvalidStructure,
                    &format!("{step_path}.with"),
                    Some(job_id),
                    Some(index),
                    "Step with 'run' cannot specify 'with'.",
                );
            }
            let shell = explicit_shell
                .clone()
                .or_else(|| job_defaults.shell.clone())
                .unwrap_or_else(|| matrix::default_shell_on(host_os).to_string());
            if let Some(ref s) = explicit_shell {
                if !allow_matrix_expr && !matrix::is_shell_supported_on(s, host_os) {
                    push_error(
                        diagnostics,
                        DiagnosticCode::InvalidValue,
                        &format!("{step_path}.shell"),
                        Some(job_id),
                        Some(index),
                        &matrix::unsupported_shell_message(s, host_os),
                    );
                }
            }

            let working_directory = match &explicit_wd {
                Some(wd) => {
                    validate_working_directory(
                        wd,
                        &format!("{step_path}.working-directory"),
                        Some(job_id),
                        Some(index),
                        diagnostics,
                    );
                    wd.clone()
                }
                None => job_defaults
                    .working_directory
                    .clone()
                    .unwrap_or_else(|| ".".to_string()),
            };

            StepKind::Run(RunSpec {
                command,
                working_directory,
                explicit_working_directory: explicit_wd,
                shell,
                explicit_shell,
            })
        }
        (Some(u), Some(_)) => {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                &step_path,
                Some(job_id),
                Some(index),
                "Step cannot specify both 'uses' and 'run'.",
            );
            StepKind::UnsupportedAction {
                action: actions::parse_action_ref(&u),
                uses: u,
                with,
            }
        }
        (None, None) => {
            push_error(
                diagnostics,
                DiagnosticCode::MissingRequiredField,
                &step_path,
                Some(job_id),
                Some(index),
                "Step must specify either 'uses' or 'run'.",
            );
            StepKind::UnsupportedAction {
                uses: String::new(),
                action: None,
                with,
            }
        }
    };

    StepPlan {
        index,
        id,
        name,
        condition,
        continue_on_error,
        timeout_minutes,
        env,
        own_env,
        kind,
    }
}

fn parse_with_map(
    node: &Yaml,
    path: &str,
    job_id: &str,
    step_index: usize,
    allow_matrix_expr: bool,
    out: &mut BTreeMap<String, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(map): Option<&Hash> = node.as_hash() else {
        if matches!(node, Yaml::Null) {
            return;
        }
        push_error(
            diagnostics,
            DiagnosticCode::InvalidStructure,
            path,
            Some(job_id),
            Some(step_index),
            "Step 'with' must be a mapping.",
        );
        return;
    };

    for (k, v) in map {
        let Some(key) = scalar_key_to_string(k) else {
            push_error(
                diagnostics,
                DiagnosticCode::InvalidStructure,
                path,
                Some(job_id),
                Some(step_index),
                "Step 'with' key must be a string.",
            );
            continue;
        };
        let input_path = format!("{path}.{key}");
        check_early_expression(
            &key,
            &input_path,
            Some(job_id),
            Some(step_index),
            allow_matrix_expr,
            diagnostics,
        );
        match scalar_to_string(v) {
            Some(val) => {
                check_template(
                    &val,
                    &input_path,
                    Some(job_id),
                    Some(step_index),
                    diagnostics,
                );
                out.insert(key, val);
            }
            None => push_error(
                diagnostics,
                DiagnosticCode::InvalidValue,
                &input_path,
                Some(job_id),
                Some(step_index),
                "Step 'with' input value must be a scalar (string, integer, float, or boolean).",
            ),
        }
    }
}

fn job_condition(raw: &str) -> Result<(), String> {
    if super::expr::parse_condition_expr(raw)?.uses("steps") {
        return Err("'steps' is only available inside a step.".to_owned());
    }
    Ok(())
}

fn parse_positive_u32(
    node: &Yaml,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<u32> {
    let parsed = match node {
        Yaml::Integer(i) if *i > 0 && *i <= u32::MAX as i64 => Some(*i as u32),
        Yaml::String(s) => {
            check_expression(s, path, job_id, step_index, diagnostics);
            s.trim().parse::<u32>().ok().filter(|v| *v > 0)
        }
        _ => None,
    };
    if parsed.is_none() {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidValue,
            path,
            job_id,
            step_index,
            "timeout-minutes must be a positive integer.",
        );
    }
    parsed
}

fn validate_working_directory(
    wd: &str,
    path: &str,
    job_id: Option<&str>,
    step_index: Option<usize>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    if wd.is_empty()
        || wd.contains('\0')
        || wd.contains('\\')
        || wd.starts_with('/')
        || wd.split('/').any(|seg| seg == "..")
    {
        push_error(
            diagnostics,
            DiagnosticCode::InvalidValue,
            path,
            job_id,
            step_index,
            &format!("Invalid or escaping working-directory '{wd}'."),
        );
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::ToolSetupSpec;

    fn inline() -> WorkflowSource {
        WorkflowSource::Inline {
            workflow_path: ".github/workflows/ci.yml".to_string(),
        }
    }

    #[test]
    fn parses_yaml12_on_mapping_and_scalar_normalization() {
        let yaml = r#"
name: Sample CI
on:
  push:
    branches: ["main"]
  pull_request:
permissions:
  contents: read
jobs:
  verify:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065
        with:
          python-version: "3.12"
      - run: echo ok
  site:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
      - uses: actions/setup-node@49933ea5288caeca8642d1e84afbd3f7d6820020
        with:
          node-version: 24
          cache: npm
          cache-dependency-path: site/package-lock.json
      - run: echo build
"#;

        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(plan.launchable, "diagnostics: {:?}", plan.diagnostics);
        assert!(plan.diagnostics.is_empty());
        assert_eq!(plan.name.as_deref(), Some("Sample CI"));
        assert_eq!(plan.triggers.len(), 2);
        assert_eq!(
            plan.triggers[0],
            TriggerSpec::Push(TriggerFilters {
                branches: vec!["main".to_string()],
                ..Default::default()
            })
        );
        assert_eq!(
            plan.triggers[1],
            TriggerSpec::PullRequest(TriggerFilters::default())
        );
        assert_eq!(
            plan.permissions.get("contents").map(String::as_str),
            Some("read")
        );

        // Job order preserved
        let job_ids: Vec<&str> = plan.jobs.iter().map(|j| j.id.as_str()).collect();
        assert_eq!(job_ids, vec!["verify", "site"]);
        assert!(plan.jobs[0].launchable);
        assert!(plan.jobs[1].launchable);

        // Python setup version as string
        assert_eq!(plan.jobs[0].tool_setups.len(), 1);
        match &plan.jobs[0].tool_setups[0] {
            ToolSetupSpec::Python(py) => {
                assert_eq!(py.python_version, "3.12");
                assert!(py.action.pinned_sha);
            }
            other => panic!("expected python setup, got {other:?}"),
        }

        // Node setup version normalized from integer scalar 24
        assert_eq!(plan.jobs[1].tool_setups.len(), 1);
        match &plan.jobs[1].tool_setups[0] {
            ToolSetupSpec::Node(node) => {
                assert_eq!(node.node_version, "24");
                assert_eq!(node.cache.as_deref(), Some("npm"));
                assert_eq!(
                    node.cache_dependency_path.as_deref(),
                    Some("site/package-lock.json")
                );
            }
            other => panic!("expected node setup, got {other:?}"),
        }
    }

    #[test]
    fn parses_on_string_and_list_forms_with_supported_dispatch_and_schedule() {
        let s_plan = parse_workflow_yaml(
            inline(),
            "on: push\njobs:\n  a:\n    runs-on: ubuntu-latest\n    steps:\n      - run: true\n",
        );
        assert!(s_plan.launchable);
        assert_eq!(
            s_plan.triggers,
            vec![TriggerSpec::Push(TriggerFilters::default())]
        );

        let l_plan = parse_workflow_yaml(
            inline(),
            r#"
on: [push, pull_request, workflow_dispatch]
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: true
"#,
        );
        assert!(l_plan.launchable, "{:?}", l_plan.diagnostics);
        assert_eq!(l_plan.triggers.len(), 3);
        assert!(
            !l_plan
                .diagnostics
                .iter()
                .any(|d| d.code == DiagnosticCode::DeferredTrigger),
            "DeferredTrigger must be lifted for workflow_dispatch"
        );

        let sched_plan = parse_workflow_yaml(
            inline(),
            r#"
on:
  schedule:
    - cron: "15 3 * * 1-5"
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: true
"#,
        );
        assert!(sched_plan.launchable, "{:?}", sched_plan.diagnostics);
        assert!(sched_plan.diagnostics.is_empty());
    }

    #[test]
    fn validates_cron_mutual_exclusion_needs_and_if_conditions() {
        let bad_cron = parse_workflow_yaml(
            inline(),
            r#"
on:
  schedule:
    - cron: "99 3 * * *"
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: true
"#,
        );
        assert!(!bad_cron.launchable);
        assert!(bad_cron
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue));

        let mutex = parse_workflow_yaml(
            inline(),
            r#"
on:
  push:
    branches: ["main"]
    branches-ignore: ["dev"]
    tags: ["v*"]
    tags-ignore: ["v0*"]
    paths: ["src/**"]
    paths-ignore: ["docs/**"]
jobs:
  a:
    runs-on: ubuntu-latest
    steps:
      - run: true
"#,
        );
        assert!(!mutex.launchable);
        let struct_errs = mutex
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::InvalidStructure)
            .count();
        assert_eq!(struct_errs, 3, "diagnostics: {:?}", mutex.diagnostics);

        let unknown_need = parse_workflow_yaml(
            inline(),
            r#"
on: push
jobs:
  b:
    runs-on: ubuntu-latest
    needs: [missing]
    steps:
      - run: true
"#,
        );
        assert!(!unknown_need.launchable);
        assert!(unknown_need
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue && d.job_id.as_deref() == Some("b")));

        let cycle = parse_workflow_yaml(
            inline(),
            r#"
on: push
jobs:
  a:
    runs-on: ubuntu-latest
    needs: [b]
    steps:
      - run: true
  b:
    runs-on: ubuntu-latest
    needs: [a]
    steps:
      - run: true
"#,
        );
        assert!(!cycle.launchable);
        assert!(cycle
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidStructure));

        let valid_if = parse_workflow_yaml(
            inline(),
            r#"
on: [push, workflow_dispatch]
jobs:
  build:
    runs-on: ubuntu-latest
    if: github.event_name == 'push'
    steps:
      - run: echo build
      - if: failure()
        run: echo cleanup
  report:
    runs-on: ubuntu-latest
    needs: [build]
    if: ${{ always() && needs.build.result != 'skipped' }}
    steps:
      - run: echo report
"#,
        );
        assert!(valid_if.launchable, "{:?}", valid_if.diagnostics);
        assert!(valid_if.diagnostics.is_empty());

        let bad_if = parse_workflow_yaml(
            inline(),
            r#"
on: push
permissions:
  contents: write
jobs:
  a:
    runs-on: ubuntu-latest
    if: ${{ secrets.TOKEN != '' }}
    steps:
      - if: vars.FOO == 'bar'
        run: echo bad
"#,
        );
        assert!(!bad_if.launchable);
        assert!(bad_if
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::UnsupportedPermission));
        let expr_errs = bad_if
            .diagnostics
            .iter()
            .filter(|d| d.code == DiagnosticCode::UnsupportedExpression)
            .count();
        assert_eq!(expr_errs, 2, "diagnostics: {:?}", bad_if.diagnostics);
    }

    #[test]
    fn inherits_and_overrides_env_defaults_shell_and_working_directory() {
        let yaml = r#"
name: Custom Pipeline
on: push
env:
  SHARED: root
  ONLY_ROOT: "yes"
defaults:
  run:
    shell: sh
    working-directory: packages/core
jobs:
  alpha:
    runs-on: ubuntu-latest
    env:
      SHARED: job
      ONLY_JOB: "1"
    defaults:
      run:
        working-directory: apps/web
    timeout-minutes: 25
    steps:
      - name: First
        env:
          SHARED: step
        run: echo one
      - name: Second
        shell: bash
        working-directory: tools/cli
        run: echo two
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(plan.launchable, "diagnostics: {:?}", plan.diagnostics);
        let job = &plan.jobs[0];
        assert_eq!(job.timeout_minutes, Some(25));
        assert_eq!(job.env.get("SHARED").map(String::as_str), Some("job"));
        assert_eq!(job.env.get("ONLY_ROOT").map(String::as_str), Some("yes"));
        assert_eq!(job.env.get("ONLY_JOB").map(String::as_str), Some("1"));

        match &job.steps[0].kind {
            StepKind::Run(r) => {
                assert_eq!(r.shell, "sh");
                assert_eq!(r.explicit_shell, None);
                assert_eq!(r.working_directory, "apps/web");
                assert_eq!(r.explicit_working_directory, None);
            }
            other => panic!("expected run step, got {other:?}"),
        }
        assert_eq!(
            job.steps[0].env.get("SHARED").map(String::as_str),
            Some("step")
        );

        match &job.steps[1].kind {
            StepKind::Run(r) => {
                assert_eq!(r.shell, "bash");
                assert_eq!(r.explicit_shell.as_deref(), Some("bash"));
                assert_eq!(r.working_directory, "tools/cli");
                assert_eq!(r.explicit_working_directory.as_deref(), Some("tools/cli"));
            }
            other => panic!("expected run step, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unsupported_actions_inputs_expressions_permissions_runners_and_paths() {
        let yaml = r#"
on:
  push:
  workflow_call:
permissions:
  contents: write
jobs:
  bad:
    runs-on: self-hosted
    services:
      db:
        image: postgres
    steps:
      - uses: actions/cache@v4
      - uses: ./local-action
      - uses: actions/checkout@v4
        with:
          repository: other/repo
          submodules: recursive
      - uses: actions/setup-node@v4
        with:
          node-version: 20
          cache: yarn
      - run: echo "${{ secrets.TOKEN }}"
        working-directory: ../escape
        shell: pwsh
      - uses: actions/checkout@v4
        run: echo both
      - name: neither
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(!plan.launchable);
        assert!(!plan.jobs[0].launchable);

        let codes: Vec<DiagnosticCode> = plan.diagnostics.iter().map(|d| d.code).collect();
        for expected in [
            DiagnosticCode::UnsupportedTrigger,
            DiagnosticCode::UnsupportedPermission,
            DiagnosticCode::UnsupportedRunner,
            DiagnosticCode::UnsupportedFeature,
            DiagnosticCode::UnsupportedAction,
            DiagnosticCode::UnsupportedActionInput,
            DiagnosticCode::UnsupportedExpression,
            DiagnosticCode::InvalidValue,
            DiagnosticCode::InvalidStructure,
            DiagnosticCode::MissingRequiredField,
        ] {
            assert!(
                codes.contains(&expected),
                "missing {expected:?} in {codes:?}"
            );
        }
    }

    #[test]
    fn allows_windows_and_macos_runners_and_pwsh_only_on_windows() {
        let yaml = r#"
on: push
jobs:
  win:
    runs-on: windows-latest
    steps:
      - run: Write-Host "ok"
        shell: pwsh
  mac:
    runs-on: macos-14
    steps:
      - run: echo ok
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(plan.launchable, "diags: {:?}", plan.diagnostics);
        assert_eq!(plan.jobs[0].runner.host_os, HostOs::Windows);
        assert_eq!(plan.jobs[1].runner.host_os, HostOs::Macos);

        let bad_linux_pwsh = r#"
on: push
jobs:
  lin:
    runs-on: ubuntu-22.04
    steps:
      - run: Write-Host "nope"
        shell: pwsh
"#;
        let bad = parse_workflow_yaml(inline(), bad_linux_pwsh);
        assert!(!bad.launchable);
        assert!(bad
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue && d.message.contains("pwsh")));
    }

    #[test]
    fn rejects_malformed_yaml_syntax() {
        let plan = parse_workflow_yaml(inline(), "on: [unclosed\njobs: {}");
        assert!(!plan.launchable);
        assert!(plan
            .diagnostics
            .iter()
            .any(|d| d.code == DiagnosticCode::YamlSyntax));
    }

    #[test]
    fn parse_action_ref_handles_valid_and_invalid_refs() {
        let pinned =
            actions::parse_action_ref("actions/checkout@11d5960a326750d5838078e36cf38b85af677262")
                .unwrap();
        assert_eq!(pinned.repository, "actions/checkout");
        assert_eq!(pinned.reference, "11d5960a326750d5838078e36cf38b85af677262");
        assert!(pinned.pinned_sha);

        let tag = actions::parse_action_ref("actions/setup-node@v4").unwrap();
        assert!(!tag.pinned_sha);

        assert!(actions::parse_action_ref("./local-action").is_none());
        assert!(actions::parse_action_ref("docker://alpine:3").is_none());
        assert!(actions::parse_action_ref("no-ref-here").is_none());
        assert!(actions::parse_action_ref("owner/repo@").is_none());
    }

    #[test]
    fn rejects_invalid_workflow_defaults_shell_with_uses_only_job() {
        let yaml = r#"
on: push
defaults:
  run:
    shell: pwsh
jobs:
  checkout_only:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a326750d5838078e36cf38b85af677262
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(!plan.launchable);
        let shell_errors: Vec<_> = plan
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error && d.code == DiagnosticCode::InvalidValue)
            .collect();
        assert_eq!(shell_errors.len(), 1, "diagnostics: {:?}", plan.diagnostics);
        assert_eq!(shell_errors[0].path, "defaults.run.shell");
        assert_eq!(shell_errors[0].job_id, None);
        assert_eq!(shell_errors[0].step_index, None);
    }

    #[test]
    fn rejects_invalid_workflow_defaults_shell_without_duplicate_step_error() {
        let yaml = r#"
on: push
defaults:
  run:
    shell: pwsh
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: echo one
      - run: echo two
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(!plan.launchable);
        let shell_errors: Vec<_> = plan
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error && d.code == DiagnosticCode::InvalidValue)
            .collect();
        assert_eq!(shell_errors.len(), 1, "diagnostics: {:?}", plan.diagnostics);
        assert_eq!(shell_errors[0].path, "defaults.run.shell");
        assert_eq!(shell_errors[0].job_id, None);
        assert_eq!(shell_errors[0].step_index, None);
    }

    #[test]
    fn parses_top_level_concurrency_string_and_mapping_with_non_blocking_warning() {
        let yaml_string = r#"
name: ConcStr
on: push
concurrency: ci-main
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#;
        let plan = parse_workflow_yaml(inline(), yaml_string);
        assert!(plan.launchable, "diagnostics: {:?}", plan.diagnostics);
        assert!(plan.jobs[0].launchable);
        assert_eq!(
            plan.concurrency,
            Some(ConcurrencySpec {
                group: "ci-main".to_owned(),
                cancel_in_progress: None,
            })
        );
        assert!(plan.diagnostics.iter().any(|d| {
            d.severity == Severity::Warning
                && d.code == DiagnosticCode::UnsupportedFeature
                && d.path == "concurrency"
        }));

        let yaml_map = r#"
name: ConcMap
on: push
concurrency:
  group: ${{ github.workflow }}-${{ github.ref }}
  cancel-in-progress: true
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#;
        let plan_map = parse_workflow_yaml(inline(), yaml_map);
        assert!(
            plan_map.launchable,
            "diagnostics: {:?}",
            plan_map.diagnostics
        );
        assert!(plan_map.jobs[0].launchable);
        assert_eq!(
            plan_map.concurrency,
            Some(ConcurrencySpec {
                group: "${{ github.workflow }}-${{ github.ref }}".to_owned(),
                cancel_in_progress: Some("true".to_owned()),
            })
        );
        assert!(plan_map.diagnostics.iter().any(|d| {
            d.severity == Severity::Warning
                && d.code == DiagnosticCode::UnsupportedFeature
                && d.path == "concurrency"
        }));
    }

    #[test]
    fn concurrency_keeps_app_launchable_while_deploy_with_secrets_stays_blocked() {
        let yaml = r#"
name: MultiJob
on: push
concurrency:
  group: ci-${{ github.ref }}
  cancel-in-progress: true
jobs:
  app:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@11d5960a14965b334e7c6d457794a0e9a5070e81
      - run: echo check
  deploy:
    runs-on: ubuntu-latest
    needs: [app]
    environment: production
    permissions:
      contents: write
    env:
      API_TOKEN: ${{ secrets.API_TOKEN }}
      TARGET_URL: ${{ vars.TARGET_URL }}
    steps:
      - run: echo publish
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(!plan.launchable);
        let app = plan.jobs.iter().find(|j| j.id == "app").unwrap();
        let deploy = plan.jobs.iter().find(|j| j.id == "deploy").unwrap();
        assert!(app.launchable, "diagnostics: {:?}", plan.diagnostics);
        assert!(!deploy.launchable);
        assert!(plan
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error && d.job_id.as_deref() == Some("deploy")));
    }

    #[test]
    fn rejects_steps_secrets_and_github_token_in_new_tool_setup_actions() {
        let yaml = r#"
on: push
jobs:
  check:
    runs-on: ubuntu-latest
    steps:
      - id: ver
        run: echo "v=1.22" >> "$GITHUB_OUTPUT"
      - uses: actions/setup-go@v5
        with:
          go-version: ${{ steps.ver.outputs.v }}
      - uses: astral-sh/setup-uv@v4
        with:
          version: ${{ steps.ver.outputs.v }}
          github-token: ${{ secrets.GH_TOKEN }}
      - uses: taiki-e/install-action@v2
        with:
          tool: ${{ steps.ver.outputs.v }}
          token: ${{ github.token }}
"#;
        let plan = parse_workflow_yaml(inline(), yaml);
        assert!(!plan.launchable);
        let step_expr_errors: Vec<_> = plan
            .diagnostics
            .iter()
            .filter(|d| {
                d.code == DiagnosticCode::UnsupportedExpression
                    && d.message.contains("cannot come from an earlier step")
            })
            .collect();
        assert_eq!(step_expr_errors.len(), 3, "diags: {:?}", plan.diagnostics);
        assert!(plan.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::UnsupportedExpression
                && d.path.contains("steps[2].with.github-token")
        }));
        assert!(plan.diagnostics.iter().any(|d| {
            d.code == DiagnosticCode::UnsupportedExpression
                && d.path.contains("steps[3].with.token")
        }));
    }
}
