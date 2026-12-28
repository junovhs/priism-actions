use super::{
    ActionRef, CheckoutSpec, Diagnostic, DiagnosticCode, SetupNodeSpec, SetupPythonSpec, Severity,
    StepKind,
};
use std::collections::BTreeMap;

/// Parse an action reference of the form `owner/repo@ref` (or `owner/repo/subpath@ref`).
/// Local (`./...`), Docker (`docker://...`), empty, or `@`-less references return `None`.
pub fn parse_action_ref(raw: &str) -> Option<ActionRef> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with("docker://")
        || trimmed.starts_with('/')
    {
        return None;
    }

    let (repo_part, reference) = trimmed.split_once('@')?;
    let repo_part = repo_part.trim();
    let reference = reference.trim();
    if repo_part.is_empty() || reference.is_empty() {
        return None;
    }

    let segments: Vec<&str> = repo_part.split('/').collect();
    if segments.len() < 2
        || segments.iter().any(|s| {
            s.is_empty()
                || *s == "."
                || *s == ".."
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
    {
        return None;
    }

    if reference.contains(char::is_whitespace) {
        return None;
    }

    let pinned_sha = reference.len() == 40 && reference.bytes().all(|b| b.is_ascii_hexdigit());

    Some(ActionRef {
        raw: trimmed.to_string(),
        repository: repo_part.to_string(),
        reference: reference.to_string(),
        pinned_sha,
    })
}

pub fn plan_uses_step(
    uses: &str,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let action = parse_action_ref(uses);

    let Some(action_ref) = action.clone() else {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::UnsupportedAction,
            path: format!("{step_path}.uses"),
            job_id: Some(job_id.to_string()),
            step_index: Some(step_index),
            message: format!("Unsupported action reference '{uses}'."),
        });
        return StepKind::UnsupportedAction {
            uses: uses.to_string(),
            action: None,
            with: with.clone(),
        };
    };

    match action_ref.repository.as_str() {
        "actions/checkout" => {
            plan_checkout(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "actions/setup-python" => {
            plan_setup_python(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "actions/setup-node" => {
            plan_setup_node(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        _ => {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::UnsupportedAction,
                path: format!("{step_path}.uses"),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: format!("Unsupported action '{}'.", action_ref.repository),
            });
            StepKind::UnsupportedAction {
                uses: uses.to_string(),
                action: Some(action_ref),
                with: with.clone(),
            }
        }
    }
}

fn plan_checkout(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut spec = CheckoutSpec {
        action,
        ref_name: None,
        path: None,
        fetch_depth: None,
        submodules: None,
        persist_credentials: None,
    };

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "fetch-depth" => match value.trim().parse::<u32>() {
                Ok(depth) => spec.fetch_depth = Some(depth),
                Err(_) => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid fetch-depth '{value}' for actions/checkout; expected non-negative integer."
                    ),
                }),
            },
            "persist-credentials" => match parse_bool_strict(value) {
                Some(flag) => spec.persist_credentials = Some(flag),
                None => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid persist-credentials '{value}' for actions/checkout; expected true or false."
                    ),
                }),
            },
            "submodules" => {
                let normalized = value.trim().to_ascii_lowercase();
                if normalized == "false" {
                    spec.submodules = Some("false".to_string());
                } else {
                    spec.submodules = Some(value.clone());
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::UnsupportedActionInput,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Unsupported submodules value '{value}' for actions/checkout; only false is supported."
                        ),
                    });
                }
            }
            "ref" => {
                spec.ref_name = Some(value.clone());
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: "Unsupported input 'ref' for actions/checkout.".to_string(),
                });
            }
            "path" => {
                spec.path = Some(value.clone());
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: "Unsupported input 'path' for actions/checkout.".to_string(),
                });
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for actions/checkout."),
                });
            }
        }
    }

    StepKind::Checkout(spec)
}

fn plan_setup_python(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut python_version: Option<String> = None;
    let mut cache: Option<String> = None;
    let mut cache_dependency_path: Option<String> = None;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "python-version" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "python-version for actions/setup-python cannot be empty."
                            .to_string(),
                    });
                } else {
                    python_version = Some(v.to_string());
                }
            }
            "cache" => {
                let c = value.trim();
                if c == "pip" {
                    cache = Some(c.to_string());
                } else {
                    cache = Some(c.to_string());
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::UnsupportedActionInput,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Unsupported cache provider '{value}' for actions/setup-python; only 'pip' is supported."
                        ),
                    });
                }
            }
            "cache-dependency-path" => {
                if validate_cache_dependency_path(
                    value,
                    &input_path,
                    job_id,
                    step_index,
                    "actions/setup-python",
                    diagnostics,
                ) {
                    cache_dependency_path = Some(value.clone());
                }
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for actions/setup-python."),
                });
            }
        }
    }

    let python_version = match python_version {
        Some(v) => v,
        None => {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::MissingRequiredField,
                path: format!("{step_path}.with.python-version"),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: "actions/setup-python requires 'with.python-version'.".to_string(),
            });
            String::new()
        }
    };

    StepKind::SetupPython(SetupPythonSpec {
        action,
        python_version,
        cache,
        cache_dependency_path,
    })
}

fn plan_setup_node(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut node_version: Option<String> = None;
    let mut cache: Option<String> = None;
    let mut cache_dependency_path: Option<String> = None;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "node-version" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "node-version for actions/setup-node cannot be empty.".to_string(),
                    });
                } else {
                    node_version = Some(v.to_string());
                }
            }
            "cache" => {
                let c = value.trim();
                if c == "npm" {
                    cache = Some(c.to_string());
                } else {
                    cache = Some(c.to_string());
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::UnsupportedActionInput,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Unsupported cache provider '{value}' for actions/setup-node; only 'npm' is supported."
                        ),
                    });
                }
            }
            "cache-dependency-path" => {
                if validate_cache_dependency_path(
                    value,
                    &input_path,
                    job_id,
                    step_index,
                    "actions/setup-node",
                    diagnostics,
                ) {
                    cache_dependency_path = Some(value.clone());
                }
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for actions/setup-node."),
                });
            }
        }
    }

    let node_version = match node_version {
        Some(v) => v,
        None => {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::MissingRequiredField,
                path: format!("{step_path}.with.node-version"),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: "actions/setup-node requires 'with.node-version'.".to_string(),
            });
            String::new()
        }
    };

    StepKind::SetupNode(SetupNodeSpec {
        action,
        node_version,
        cache,
        cache_dependency_path,
    })
}

fn validate_cache_dependency_path(
    value: &str,
    input_path: &str,
    job_id: &str,
    step_index: usize,
    action_name: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    if value.trim().is_empty() {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::InvalidValue,
            path: input_path.to_string(),
            job_id: Some(job_id.to_string()),
            step_index: Some(step_index),
            message: format!("cache-dependency-path for {action_name} cannot be empty."),
        });
        return false;
    }

    for line in value.lines() {
        let entry = line.trim();
        if entry.is_empty()
            || entry.contains('\0')
            || entry.contains('\\')
            || entry.starts_with('/')
            || entry.split('/').any(|seg| seg == "..")
        {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::InvalidValue,
                path: input_path.to_string(),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: format!(
                    "Invalid or escaping cache-dependency-path entry '{entry}' for {action_name}."
                ),
            });
            return false;
        }
    }
    true
}

fn parse_bool_strict(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_with(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn rejects_invalid_cache_dependency_paths() {
        let invalid_cases = [
            "",
            "   ",
            "/etc/passwd",
            "../../etc/passwd",
            "site/../../etc/passwd",
            "site\\package-lock.json",
            "site/package-lock.json\0",
            "site/package-lock.json\n\nother/package-lock.json",
            "site/package-lock.json\n../escape/package-lock.json",
        ];

        for bad in invalid_cases {
            let mut py_diags = Vec::new();
            let py_kind = plan_uses_step(
                "actions/setup-python@v5",
                &test_with(&[
                    ("python-version", "3.12"),
                    ("cache", "pip"),
                    ("cache-dependency-path", bad),
                ]),
                "jobs.verify.steps[1]",
                "verify",
                1,
                &mut py_diags,
            );
            assert!(
                py_diags.iter().any(|d| {
                    d.severity == Severity::Error
                        && d.code == DiagnosticCode::InvalidValue
                        && d.path == "jobs.verify.steps[1].with.cache-dependency-path"
                }),
                "setup-python should reject {bad:?}, got {py_diags:?}"
            );
            assert!(matches!(
                py_kind,
                StepKind::SetupPython(SetupPythonSpec {
                    cache_dependency_path: None,
                    ..
                })
            ));

            let mut node_diags = Vec::new();
            let node_kind = plan_uses_step(
                "actions/setup-node@v4",
                &test_with(&[
                    ("node-version", "24"),
                    ("cache", "npm"),
                    ("cache-dependency-path", bad),
                ]),
                "jobs.site.steps[1]",
                "site",
                1,
                &mut node_diags,
            );
            assert!(
                node_diags.iter().any(|d| {
                    d.severity == Severity::Error
                        && d.code == DiagnosticCode::InvalidValue
                        && d.path == "jobs.site.steps[1].with.cache-dependency-path"
                }),
                "setup-node should reject {bad:?}, got {node_diags:?}"
            );
            assert!(matches!(
                node_kind,
                StepKind::SetupNode(SetupNodeSpec {
                    cache_dependency_path: None,
                    ..
                })
            ));
        }
    }

    #[test]
    fn accepts_valid_relative_and_glob_cache_dependency_paths() {
        let valid_cases = [
            "site/package-lock.json",
            "**/package-lock.json",
            "packages/a/requirements.txt\npackages/b/requirements.txt",
            "requirements*.txt",
        ];

        for good in valid_cases {
            let mut py_diags = Vec::new();
            let py_kind = plan_uses_step(
                "actions/setup-python@v5",
                &test_with(&[
                    ("python-version", "3.12"),
                    ("cache", "pip"),
                    ("cache-dependency-path", good),
                ]),
                "jobs.verify.steps[1]",
                "verify",
                1,
                &mut py_diags,
            );
            assert!(
                py_diags.is_empty(),
                "setup-python should accept {good:?}, got {py_diags:?}"
            );
            match py_kind {
                StepKind::SetupPython(spec) => {
                    assert_eq!(spec.cache_dependency_path.as_deref(), Some(good));
                }
                other => panic!("expected SetupPython, got {other:?}"),
            }

            let mut node_diags = Vec::new();
            let node_kind = plan_uses_step(
                "actions/setup-node@v4",
                &test_with(&[
                    ("node-version", "24"),
                    ("cache", "npm"),
                    ("cache-dependency-path", good),
                ]),
                "jobs.site.steps[1]",
                "site",
                1,
                &mut node_diags,
            );
            assert!(
                node_diags.is_empty(),
                "setup-node should accept {good:?}, got {node_diags:?}"
            );
            match node_kind {
                StepKind::SetupNode(spec) => {
                    assert_eq!(spec.cache_dependency_path.as_deref(), Some(good));
                }
                other => panic!("expected SetupNode, got {other:?}"),
            }
        }
    }
}
