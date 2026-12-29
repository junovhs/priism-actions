use super::{
    ActionRef, CheckoutSpec, Diagnostic, DiagnosticCode, DownloadArtifactSpec, MissingFilePolicy,
    SetupNodeSpec, SetupPythonSpec, SetupRustSpec, Severity, StepKind, UploadArtifactSpec,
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

/// Actions that only save time. A job must already work when they find nothing.
fn is_cache(repository: &str) -> bool {
    matches!(
        repository,
        "actions/cache" | "actions/cache/restore" | "actions/cache/save" | "Swatinem/rust-cache"
    )
}

pub fn is_cache_step(uses: &str) -> bool {
    parse_action_ref(uses).is_some_and(|action| is_cache(&action.repository))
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
        "dtolnay/rust-toolchain" => {
            plan_setup_rust(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "actions/upload-artifact" => {
            plan_upload_artifact(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "actions/download-artifact" => {
            plan_download_artifact(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        name if is_cache(name) => {
            if let Some(value) = with.get("fail-on-cache-miss").filter(|v| *v != "false") {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: format!("{step_path}.with.fail-on-cache-miss"),
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Unsupported fail-on-cache-miss '{value}' for {name}: Priism Actions keeps no caches, so this step would always fail."
                    ),
                });
            }
            StepKind::Cache(action_ref)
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
            // Only the Python versions installed here are used, whatever these say.
            "allow-prereleases" | "check-latest" => {}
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

fn plan_setup_rust(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut toolchain: Option<String> = None;
    let mut targets = Vec::new();
    let mut components = Vec::new();

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "toolchain" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "toolchain for dtolnay/rust-toolchain cannot be empty."
                            .to_string(),
                    });
                } else {
                    toolchain = Some(v.to_string());
                }
            }
            "targets" => {
                targets = split_csv_or_multiline(value);
            }
            "components" => {
                components = split_csv_or_multiline(value);
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for dtolnay/rust-toolchain."),
                });
            }
        }
    }

    let toolchain = match toolchain {
        Some(t) => t,
        None => {
            let from_ref = action.reference.trim();
            if from_ref.is_empty() {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::MissingRequiredField,
                    path: format!("{step_path}.with.toolchain"),
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: "dtolnay/rust-toolchain requires a toolchain ref or 'with.toolchain'."
                        .to_string(),
                });
                String::new()
            } else {
                from_ref.to_string()
            }
        }
    };

    StepKind::SetupRust(SetupRustSpec {
        action,
        toolchain,
        targets,
        components,
    })
}

fn plan_upload_artifact(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut name: Option<String> = None;
    let mut paths = Vec::new();
    let mut if_no_files_found = MissingFilePolicy::Warn;
    let mut retention_days: Option<u32> = None;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "name" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "name for actions/upload-artifact cannot be empty.".to_string(),
                    });
                } else if !is_safe_artifact_name_or_expr(v) {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Invalid artifact name '{v}' for actions/upload-artifact."
                        ),
                    });
                } else {
                    name = Some(v.to_string());
                }
            }
            "path" => {
                if validate_artifact_paths(
                    value,
                    &input_path,
                    job_id,
                    step_index,
                    "actions/upload-artifact",
                    diagnostics,
                ) {
                    paths = value
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(str::to_string)
                        .collect();
                }
            }
            "if-no-files-found" => match value.trim().to_ascii_lowercase().as_str() {
                "warn" => if_no_files_found = MissingFilePolicy::Warn,
                "error" => if_no_files_found = MissingFilePolicy::Error,
                "ignore" => if_no_files_found = MissingFilePolicy::Ignore,
                _ => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid if-no-files-found '{value}' for actions/upload-artifact; expected warn, error, or ignore."
                    ),
                }),
            },
            // The run keeps its files either way, and replaces one with the same name.
            "compression-level" | "overwrite" => {}
            "retention-days" if value.contains("${{") => {}
            "retention-days" => match value.trim().parse::<u32>() {
                Ok(days) if (1..=400).contains(&days) => retention_days = Some(days),
                _ => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid retention-days '{value}' for actions/upload-artifact; expected 1..=400."
                    ),
                }),
            },
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for actions/upload-artifact."),
                });
            }
        }
    }

    let name = name.unwrap_or_else(|| "artifact".to_owned());

    if paths.is_empty() && !with.contains_key("path") {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::MissingRequiredField,
            path: format!("{step_path}.with.path"),
            job_id: Some(job_id.to_string()),
            step_index: Some(step_index),
            message: "actions/upload-artifact requires 'with.path'.".to_string(),
        });
    }

    StepKind::UploadArtifact(UploadArtifactSpec {
        action,
        name,
        paths,
        if_no_files_found,
        retention_days,
    })
}

fn plan_download_artifact(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut name: Option<String> = None;
    let mut path: Option<String> = None;
    let mut merge_multiple = false;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "name" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "name for actions/download-artifact cannot be empty.".to_string(),
                    });
                } else if !is_safe_artifact_name_or_expr(v) {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Invalid artifact name '{v}' for actions/download-artifact."
                        ),
                    });
                } else {
                    name = Some(v.to_string());
                }
            }
            "path" => {
                if validate_artifact_paths(
                    value,
                    &input_path,
                    job_id,
                    step_index,
                    "actions/download-artifact",
                    diagnostics,
                ) {
                    path = Some(value.trim().to_string());
                }
            }
            "merge-multiple" => match parse_bool_strict(value) {
                Some(flag) => merge_multiple = flag,
                None => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid merge-multiple '{value}' for actions/download-artifact; expected true or false."
                    ),
                }),
            },
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for actions/download-artifact."),
                });
            }
        }
    }

    let name = match name {
        Some(n) => n,
        None => {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::MissingRequiredField,
                path: format!("{step_path}.with.name"),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: "actions/download-artifact requires 'with.name'.".to_string(),
            });
            String::new()
        }
    };

    StepKind::DownloadArtifact(DownloadArtifactSpec {
        action,
        name,
        path,
        merge_multiple,
    })
}

fn split_csv_or_multiline(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn is_safe_artifact_name_or_expr(raw: &str) -> bool {
    if raw.contains('\0') || raw.contains('\\') || raw.contains('/') || raw == "." || raw == ".." {
        return false;
    }
    true
}

fn validate_artifact_paths(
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
            message: format!("path for {action_name} cannot be empty."),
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
                message: format!("Invalid or escaping path entry '{entry}' for {action_name}."),
            });
            return false;
        }
    }
    true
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

    #[test]
    fn parses_rust_toolchain_from_ref_and_with_inputs() {
        let mut diags = Vec::new();
        let kind = plan_uses_step(
            "dtolnay/rust-toolchain@stable",
            &test_with(&[
                ("targets", "x86_64-pc-windows-msvc, aarch64-apple-darwin"),
                ("components", "rustfmt\nclippy"),
            ]),
            "jobs.build.steps[0]",
            "build",
            0,
            &mut diags,
        );
        assert!(diags.is_empty(), "diags: {diags:?}");
        match kind {
            StepKind::SetupRust(spec) => {
                assert_eq!(spec.toolchain, "stable");
                assert_eq!(
                    spec.targets,
                    vec!["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
                );
                assert_eq!(spec.components, vec!["rustfmt", "clippy"]);
            }
            other => panic!("expected SetupRust, got {other:?}"),
        }

        let mut diags2 = Vec::new();
        let kind2 = plan_uses_step(
            "dtolnay/rust-toolchain@e97e2d8cc328f1b50210efc529dca0028893a2d9",
            &test_with(&[("toolchain", "1.90.0")]),
            "jobs.build.steps[0]",
            "build",
            0,
            &mut diags2,
        );
        assert!(diags2.is_empty(), "diags: {diags2:?}");
        match kind2 {
            StepKind::SetupRust(spec) => {
                assert_eq!(spec.toolchain, "1.90.0");
                assert!(spec.action.pinned_sha);
            }
            other => panic!("expected SetupRust, got {other:?}"),
        }
    }

    #[test]
    fn parses_and_validates_upload_and_download_artifact_actions() {
        let mut diags = Vec::new();
        let up = plan_uses_step(
            "actions/upload-artifact@v4",
            &test_with(&[
                ("name", "release-bin"),
                ("path", "target/release/app\ndist/checksums.txt"),
                ("if-no-files-found", "error"),
                ("retention-days", "14"),
            ]),
            "jobs.build.steps[2]",
            "build",
            2,
            &mut diags,
        );
        assert!(diags.is_empty(), "diags: {diags:?}");
        match up {
            StepKind::UploadArtifact(spec) => {
                assert_eq!(spec.name, "release-bin");
                assert_eq!(spec.paths, vec!["target/release/app", "dist/checksums.txt"]);
                assert_eq!(spec.if_no_files_found, MissingFilePolicy::Error);
                assert_eq!(spec.retention_days, Some(14));
            }
            other => panic!("expected UploadArtifact, got {other:?}"),
        }

        let mut bad_diags = Vec::new();
        plan_uses_step(
            "actions/upload-artifact@v4",
            &test_with(&[("name", "bad"), ("path", "../etc/passwd")]),
            "jobs.build.steps[2]",
            "build",
            2,
            &mut bad_diags,
        );
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue));

        let mut bad_abs = Vec::new();
        plan_uses_step(
            "actions/upload-artifact@v4",
            &test_with(&[("name", "bad/name"), ("path", "dist\\out")]),
            "jobs.build.steps[2]",
            "build",
            2,
            &mut bad_abs,
        );
        assert!(bad_abs.len() >= 2, "diags: {bad_abs:?}");

        let mut dl_diags = Vec::new();
        let dl = plan_uses_step(
            "actions/download-artifact@v4",
            &test_with(&[
                ("name", "release-bin"),
                ("path", "artifacts"),
                ("merge-multiple", "true"),
            ]),
            "jobs.pkg.steps[0]",
            "pkg",
            0,
            &mut dl_diags,
        );
        assert!(dl_diags.is_empty(), "diags: {dl_diags:?}");
        match dl {
            StepKind::DownloadArtifact(spec) => {
                assert_eq!(spec.name, "release-bin");
                assert_eq!(spec.path.as_deref(), Some("artifacts"));
                assert!(spec.merge_multiple);
            }
            other => panic!("expected DownloadArtifact, got {other:?}"),
        }
    }
}
