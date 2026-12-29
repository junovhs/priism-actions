use super::{
    ActionRef, CheckoutSpec, Diagnostic, DiagnosticCode, DownloadArtifactSpec, InstallActionSpec,
    InstallToolRequest, MissingFilePolicy, SetupGoSpec, SetupNodeSpec, SetupPythonSpec,
    SetupRustSpec, SetupUvSpec, Severity, StepKind, UploadArtifactSpec,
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

/// Whether `uses` names a tool-setup action whose inputs are resolved before the first step runs.
pub fn is_tool_setup_step(uses: &str) -> bool {
    parse_action_ref(uses).is_some_and(|action| {
        matches!(
            action.repository.as_str(),
            "actions/setup-python"
                | "actions/setup-node"
                | "actions/setup-go"
                | "dtolnay/rust-toolchain"
                | "astral-sh/setup-uv"
                | "taiki-e/install-action"
        )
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
        "dtolnay/rust-toolchain" => {
            plan_setup_rust(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "actions/setup-go" => {
            plan_setup_go(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "astral-sh/setup-uv" => {
            plan_setup_uv(action_ref, with, step_path, job_id, step_index, diagnostics)
        }
        "taiki-e/install-action" => {
            plan_install_action(action_ref, with, step_path, job_id, step_index, diagnostics)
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

fn plan_setup_go(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut go_version: Option<String> = None;
    let mut go_version_file: Option<String> = None;
    let mut cache: Option<bool> = None;
    let mut cache_dependency_path: Option<String> = None;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "go-version" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "go-version for actions/setup-go cannot be empty.".to_string(),
                    });
                } else {
                    go_version = Some(v.to_string());
                }
            }
            "go-version-file" => {
                if validate_safe_relative_path(
                    value,
                    "go-version-file",
                    &input_path,
                    job_id,
                    step_index,
                    "actions/setup-go",
                    diagnostics,
                ) {
                    go_version_file = Some(value.trim().to_string());
                }
            }
            "cache" => match parse_bool_strict(value) {
                Some(flag) => cache = Some(flag),
                None => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid cache '{value}' for actions/setup-go; expected true or false."
                    ),
                }),
            },
            "check-latest" => {
                if parse_bool_strict(value).is_none() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Invalid check-latest '{value}' for actions/setup-go; expected true or false."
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
                    "actions/setup-go",
                    diagnostics,
                ) {
                    cache_dependency_path = Some(value.clone());
                }
            }
            // Priism Actions uses the host architecture.
            "architecture" => {
                if value.trim().is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "architecture for actions/setup-go cannot be empty.".to_string(),
                    });
                }
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for actions/setup-go."),
                });
            }
        }
    }

    StepKind::SetupGo(SetupGoSpec {
        action,
        go_version,
        go_version_file,
        cache,
        cache_dependency_path,
    })
}

fn plan_setup_uv(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut version: Option<String> = None;
    let mut python_version: Option<String> = None;
    let mut enable_cache: Option<bool> = None;
    let mut cache_dependency_glob: Option<String> = None;
    let mut activate_environment = false;
    let mut working_directory: Option<String> = None;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "version" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "version for astral-sh/setup-uv cannot be empty.".to_string(),
                    });
                } else {
                    version = Some(v.to_string());
                }
            }
            "python-version" => {
                let v = value.trim();
                if v.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "python-version for astral-sh/setup-uv cannot be empty."
                            .to_string(),
                    });
                } else {
                    python_version = Some(v.to_string());
                }
            }
            "enable-cache" => match parse_bool_strict(value) {
                Some(flag) => enable_cache = Some(flag),
                None => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid enable-cache '{value}' for astral-sh/setup-uv; expected true or false."
                    ),
                }),
            },
            "activate-environment" => match parse_bool_strict(value) {
                Some(flag) => activate_environment = flag,
                None => diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::InvalidValue,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!(
                        "Invalid activate-environment '{value}' for astral-sh/setup-uv; expected true or false."
                    ),
                }),
            },
            "prune-cache"
            | "ignore-empty-workdir"
            | "ignore-nothing-to-cache"
            | "add-problem-matchers" => {
                if parse_bool_strict(value).is_none() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Invalid {key} '{value}' for astral-sh/setup-uv; expected true or false."
                        ),
                    });
                }
            }
            "cache-dependency-glob" => {
                if validate_cache_dependency_path(
                    value,
                    &input_path,
                    job_id,
                    step_index,
                    "astral-sh/setup-uv",
                    diagnostics,
                ) {
                    cache_dependency_glob = Some(value.clone());
                }
            }
            "cache-suffix" => {}
            "working-directory" => {
                if validate_safe_relative_path(
                    value,
                    "working-directory",
                    &input_path,
                    job_id,
                    step_index,
                    "astral-sh/setup-uv",
                    diagnostics,
                ) {
                    working_directory = Some(value.trim().to_string());
                }
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for astral-sh/setup-uv."),
                });
            }
        }
    }

    StepKind::SetupUv(SetupUvSpec {
        action,
        version,
        python_version,
        enable_cache,
        cache_dependency_glob,
        activate_environment,
        working_directory,
    })
}

fn is_action_ref_version_or_branch(reference: &str) -> bool {
    let r = reference.trim();
    if r == "main" || r == "master" {
        return true;
    }
    if let Some(rest) = r.strip_prefix('v') {
        return rest.bytes().next().is_some_and(|b| b.is_ascii_digit());
    }
    false
}

fn is_safe_install_tool_name_or_expr(raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let mut rest = raw;
    while let Some(start) = rest.find("${{") {
        let before = &rest[..start];
        if !before
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        {
            return false;
        }
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            return false;
        };
        if after_open[..end].trim().is_empty() {
            return false;
        }
        rest = &after_open[end + 2..];
    }
    rest.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_safe_install_tool_version_or_expr(raw: &str) -> bool {
    if raw.is_empty() || raw.contains('\0') || raw.contains('/') || raw.contains('\\') {
        return false;
    }
    let mut rest = raw;
    while let Some(start) = rest.find("${{") {
        if rest[..start].contains(char::is_whitespace) {
            return false;
        }
        let after_open = &rest[start + 3..];
        let Some(end) = after_open.find("}}") else {
            return false;
        };
        if after_open[..end].trim().is_empty() {
            return false;
        }
        rest = &after_open[end + 2..];
    }
    !rest.contains(char::is_whitespace)
}

fn parse_install_tool_entry(
    entry: &str,
    input_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<InstallToolRequest> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (raw_name, raw_version) = match trimmed.split_once('@') {
        Some((n, v)) => (n.trim(), Some(v.trim())),
        None => (trimmed, None),
    };
    if !is_safe_install_tool_name_or_expr(raw_name) {
        diagnostics.push(Diagnostic {
            severity: Severity::Error,
            code: DiagnosticCode::InvalidValue,
            path: input_path.to_string(),
            job_id: Some(job_id.to_string()),
            step_index: Some(step_index),
            message: format!(
                "Invalid tool name '{raw_name}' for taiki-e/install-action; expected ASCII [a-zA-Z0-9._-]."
            ),
        });
        return None;
    }
    let version = if let Some(v) = raw_version {
        if !is_safe_install_tool_version_or_expr(v) {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::InvalidValue,
                path: input_path.to_string(),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: format!(
                    "Invalid tool version '{v}' for '{raw_name}' in taiki-e/install-action."
                ),
            });
            return None;
        }
        Some(v.to_string())
    } else {
        None
    };

    Some(InstallToolRequest {
        name: raw_name.to_string(),
        version,
    })
}

fn plan_install_action(
    action: ActionRef,
    with: &BTreeMap<String, String>,
    step_path: &str,
    job_id: &str,
    step_index: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> StepKind {
    let mut tools = Vec::new();
    let mut has_tool_input = false;

    for (key, value) in with {
        let input_path = format!("{step_path}.with.{key}");
        match key.as_str() {
            "tool" => {
                has_tool_input = true;
                let entries = split_csv_or_multiline(value);
                if entries.is_empty() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: "tool for taiki-e/install-action cannot be empty.".to_string(),
                    });
                } else {
                    for entry in entries {
                        if let Some(req) = parse_install_tool_entry(
                            &entry,
                            &input_path,
                            job_id,
                            step_index,
                            diagnostics,
                        ) {
                            tools.push(req);
                        }
                    }
                }
            }
            "checksum" => {
                if parse_bool_strict(value).is_none() {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Invalid checksum '{value}' for taiki-e/install-action; expected true or false."
                        ),
                    });
                }
            }
            // Priism Actions never runs remote installers at step time.
            "fallback" => {
                let f = value.trim();
                if !matches!(f, "none" | "cargo-binstall" | "cargo-install") {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        code: DiagnosticCode::InvalidValue,
                        path: input_path,
                        job_id: Some(job_id.to_string()),
                        step_index: Some(step_index),
                        message: format!(
                            "Invalid fallback '{value}' for taiki-e/install-action; expected none, cargo-binstall, or cargo-install."
                        ),
                    });
                }
            }
            other => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    code: DiagnosticCode::UnsupportedActionInput,
                    path: input_path,
                    job_id: Some(job_id.to_string()),
                    step_index: Some(step_index),
                    message: format!("Unsupported input '{other}' for taiki-e/install-action."),
                });
            }
        }
    }

    if !has_tool_input {
        if !action.pinned_sha && !is_action_ref_version_or_branch(&action.reference) {
            let uses_path = format!("{step_path}.uses");
            if let Some(req) = parse_install_tool_entry(
                &action.reference,
                &uses_path,
                job_id,
                step_index,
                diagnostics,
            ) {
                tools.push(req);
            }
        } else {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                code: DiagnosticCode::MissingRequiredField,
                path: format!("{step_path}.with.tool"),
                job_id: Some(job_id.to_string()),
                step_index: Some(step_index),
                message: "taiki-e/install-action requires 'with.tool'.".to_string(),
            });
        }
    }

    StepKind::InstallAction(InstallActionSpec { action, tools })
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

fn validate_safe_relative_path(
    value: &str,
    field_name: &str,
    input_path: &str,
    job_id: &str,
    step_index: usize,
    action_name: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let entry = value.trim();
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
            message: format!("Invalid or escaping {field_name} '{entry}' for {action_name}."),
        });
        return false;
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

    #[test]
    fn is_tool_setup_step_matches_all_supported_tool_actions() {
        for uses in [
            "actions/setup-python@v5",
            "actions/setup-node@v4",
            "actions/setup-go@v5",
            "dtolnay/rust-toolchain@stable",
            "astral-sh/setup-uv@v4",
            "taiki-e/install-action@v2",
            "taiki-e/install-action@cargo-nextest",
        ] {
            assert!(is_tool_setup_step(uses), "expected tool setup for {uses}");
        }
        for uses in [
            "actions/checkout@v4",
            "actions/cache@v4",
            "actions/upload-artifact@v4",
            "docker/login-action@v3",
        ] {
            assert!(
                !is_tool_setup_step(uses),
                "did not expect tool setup for {uses}"
            );
        }
    }

    #[test]
    fn parses_and_validates_setup_go() {
        let mut diags = Vec::new();
        let kind = plan_uses_step(
            "actions/setup-go@v5",
            &test_with(&[
                ("go-version", "1.22.5"),
                ("go-version-file", "go.mod"),
                ("cache", "true"),
                ("check-latest", "false"),
                ("cache-dependency-path", "**/go.sum"),
                ("architecture", "amd64"),
            ]),
            "jobs.test.steps[1]",
            "test",
            1,
            &mut diags,
        );
        assert!(diags.is_empty(), "diags: {diags:?}");
        match kind {
            StepKind::SetupGo(spec) => {
                assert_eq!(spec.go_version.as_deref(), Some("1.22.5"));
                assert_eq!(spec.go_version_file.as_deref(), Some("go.mod"));
                assert_eq!(spec.cache, Some(true));
                assert_eq!(spec.cache_dependency_path.as_deref(), Some("**/go.sum"));
            }
            other => panic!("expected SetupGo, got {other:?}"),
        }

        // Omitting both go-version and go-version-file is allowed (resolves highest host Go).
        let mut empty_diags = Vec::new();
        let empty_kind = plan_uses_step(
            "actions/setup-go@v5",
            &BTreeMap::new(),
            "jobs.test.steps[1]",
            "test",
            1,
            &mut empty_diags,
        );
        assert!(empty_diags.is_empty(), "diags: {empty_diags:?}");
        assert!(matches!(empty_kind, StepKind::SetupGo(_)));

        // Reject invalid path, non-bool cache, and unknown input.
        let mut bad_diags = Vec::new();
        plan_uses_step(
            "actions/setup-go@v5",
            &test_with(&[
                ("go-version-file", "../go.mod"),
                ("cache", "yes"),
                ("token", "nope"),
            ]),
            "jobs.test.steps[1]",
            "test",
            1,
            &mut bad_diags,
        );
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue
                && d.path.ends_with(".with.go-version-file")));
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue && d.path.ends_with(".with.cache")));
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnsupportedActionInput
                && d.path.ends_with(".with.token")));
    }

    #[test]
    fn parses_and_validates_setup_uv() {
        let mut diags = Vec::new();
        let kind = plan_uses_step(
            "astral-sh/setup-uv@v4",
            &test_with(&[
                ("version", "0.5.0"),
                ("python-version", "3.12"),
                ("enable-cache", "true"),
                ("prune-cache", "false"),
                ("activate-environment", "true"),
                ("ignore-empty-workdir", "true"),
                ("ignore-nothing-to-cache", "false"),
                ("add-problem-matchers", "true"),
                ("cache-dependency-glob", "**/uv.lock"),
                ("cache-suffix", "linux"),
                ("working-directory", "services/api"),
            ]),
            "jobs.py.steps[1]",
            "py",
            1,
            &mut diags,
        );
        assert!(diags.is_empty(), "diags: {diags:?}");
        match kind {
            StepKind::SetupUv(spec) => {
                assert_eq!(spec.version.as_deref(), Some("0.5.0"));
                assert_eq!(spec.python_version.as_deref(), Some("3.12"));
                assert_eq!(spec.enable_cache, Some(true));
                assert_eq!(spec.cache_dependency_glob.as_deref(), Some("**/uv.lock"));
                assert!(spec.activate_environment);
                assert_eq!(spec.working_directory.as_deref(), Some("services/api"));
            }
            other => panic!("expected SetupUv, got {other:?}"),
        }

        // Reject escaping working-directory, empty version, invalid bool, unknown input.
        let mut bad_diags = Vec::new();
        plan_uses_step(
            "astral-sh/setup-uv@v4",
            &test_with(&[
                ("version", "   "),
                ("working-directory", "/etc"),
                ("enable-cache", "maybe"),
                ("unknown-flag", "1"),
            ]),
            "jobs.py.steps[1]",
            "py",
            1,
            &mut bad_diags,
        );
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue && d.path.ends_with(".with.version")));
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue
                && d.path.ends_with(".with.working-directory")));
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue
                && d.path.ends_with(".with.enable-cache")));
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnsupportedActionInput
                && d.path.ends_with(".with.unknown-flag")));
    }

    #[test]
    fn parses_and_validates_install_action_and_shorthand() {
        // Multi-tool list with optional versions + ignored checksum/fallback.
        let mut diags = Vec::new();
        let kind = plan_uses_step(
            "taiki-e/install-action@v2",
            &test_with(&[
                ("tool", "cargo-nextest@0.9.80, typos\njust"),
                ("checksum", "true"),
                ("fallback", "none"),
            ]),
            "jobs.rs.steps[1]",
            "rs",
            1,
            &mut diags,
        );
        assert!(diags.is_empty(), "diags: {diags:?}");
        match kind {
            StepKind::InstallAction(spec) => {
                assert_eq!(
                    spec.tools,
                    vec![
                        InstallToolRequest {
                            name: "cargo-nextest".to_string(),
                            version: Some("0.9.80".to_string()),
                        },
                        InstallToolRequest {
                            name: "typos".to_string(),
                            version: None,
                        },
                        InstallToolRequest {
                            name: "just".to_string(),
                            version: None,
                        },
                    ]
                );
            }
            other => panic!("expected InstallAction, got {other:?}"),
        }

        // Shorthand ref: taiki-e/install-action@cargo-nextest.
        let mut short_diags = Vec::new();
        let short_kind = plan_uses_step(
            "taiki-e/install-action@cargo-nextest",
            &BTreeMap::new(),
            "jobs.rs.steps[1]",
            "rs",
            1,
            &mut short_diags,
        );
        assert!(short_diags.is_empty(), "diags: {short_diags:?}");
        match short_kind {
            StepKind::InstallAction(spec) => {
                assert_eq!(
                    spec.tools,
                    vec![InstallToolRequest {
                        name: "cargo-nextest".to_string(),
                        version: None,
                    }]
                );
            }
            other => panic!("expected InstallAction, got {other:?}"),
        }

        // Version/branch/SHA refs without with.tool emit MissingRequiredField.
        for ref_str in [
            "taiki-e/install-action@v2",
            "taiki-e/install-action@main",
            "taiki-e/install-action@master",
            "taiki-e/install-action@1111111111111111111111111111111111111111",
        ] {
            let mut missing_diags = Vec::new();
            plan_uses_step(
                ref_str,
                &BTreeMap::new(),
                "jobs.rs.steps[1]",
                "rs",
                1,
                &mut missing_diags,
            );
            assert!(
                missing_diags
                    .iter()
                    .any(|d| d.code == DiagnosticCode::MissingRequiredField
                        && d.path.ends_with(".with.tool")),
                "expected MissingRequiredField for {ref_str}, got {missing_diags:?}"
            );
        }

        // Invalid tool name, invalid version, invalid fallback, unknown input.
        let mut bad_diags = Vec::new();
        plan_uses_step(
            "taiki-e/install-action@v2",
            &test_with(&[
                ("tool", "bad/name, good@1/2"),
                ("fallback", "curl-pipe-sh"),
                ("extra", "nope"),
            ]),
            "jobs.rs.steps[1]",
            "rs",
            1,
            &mut bad_diags,
        );
        assert!(
            bad_diags
                .iter()
                .filter(|d| d.code == DiagnosticCode::InvalidValue && d.path.ends_with(".with.tool"))
                .count()
                == 2,
            "diags: {bad_diags:?}"
        );
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::InvalidValue && d.path.ends_with(".with.fallback")));
        assert!(bad_diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnsupportedActionInput
                && d.path.ends_with(".with.extra")));
    }
}
