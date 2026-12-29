//! Safe, bounded, OS-independent GitHub Actions expression parser and evaluator, for
//! `if:` conditions and for `${{ }}` inside other values.
//!
//! Nothing is guessed: a context or function this app cannot answer for is refused when
//! the workflow is planned, not turned into an empty value when it runs.
//!
//! Arrays, objects, `[...]`, `.*` and the format, join, toJSON and fromJSON functions are
//! adapted from wrkflw (https://github.com/bahdotsh/wrkflw), MIT License,
//! Copyright (c) 2025 Gokul. See NOTICE.

use std::cmp::Ordering;
use std::collections::BTreeMap;

/// Maximum number of tokens allowed in a single expression.
pub const MAX_TOKENS: usize = 256;

/// Maximum recursive-descent nesting depth allowed in a single expression.
pub const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub enum ExprValue {
    Null,
    Bool(bool),
    /// `true` or `false` from a matrix or an input, where it is not known whether it was
    /// written as text. It equals both the word and the boolean.
    Flag(bool),
    Number(f64),
    String(String),
    Array(Vec<ExprValue>),
    Object(BTreeMap<String, ExprValue>),
}

impl ExprValue {
    pub fn to_bool(&self) -> bool {
        match self {
            ExprValue::Null => false,
            ExprValue::Bool(b) | ExprValue::Flag(b) => *b,
            ExprValue::Number(n) => *n != 0.0 && !n.is_nan(),
            ExprValue::String(s) => !s.is_empty(),
            ExprValue::Array(_) | ExprValue::Object(_) => true,
        }
    }

    pub fn to_expr_string(&self) -> String {
        match self {
            ExprValue::Null => String::new(),
            ExprValue::Bool(b) | ExprValue::Flag(b) => b.to_string(),
            ExprValue::Number(n) => {
                if n.fract() == 0.0 && n.is_finite() && n.abs() < 1e15 {
                    format!("{}", *n as i64)
                } else {
                    format!("{n}")
                }
            }
            ExprValue::String(s) => s.clone(),
            ExprValue::Array(_) => "Array".to_string(),
            ExprValue::Object(_) => "Object".to_string(),
        }
    }

    fn from_json(json: &serde_json::Value) -> Self {
        use serde_json::Value;
        match json {
            Value::Null => ExprValue::Null,
            Value::Bool(b) => ExprValue::Bool(*b),
            Value::Number(n) => ExprValue::Number(n.as_f64().unwrap_or(f64::NAN)),
            Value::String(s) => ExprValue::String(s.clone()),
            Value::Array(items) => ExprValue::Array(items.iter().map(Self::from_json).collect()),
            Value::Object(map) => ExprValue::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), Self::from_json(v)))
                    .collect(),
            ),
        }
    }

    fn to_json(&self) -> serde_json::Value {
        match self {
            ExprValue::Null => serde_json::Value::Null,
            ExprValue::Bool(b) | ExprValue::Flag(b) => (*b).into(),
            // Whole numbers stay whole, so `[1, 2]` does not become `[1.0, 2.0]`.
            ExprValue::Number(n) if n.fract() == 0.0 && n.abs() < 1e15 => (*n as i64).into(),
            ExprValue::Number(n) => (*n).into(),
            ExprValue::String(s) => s.clone().into(),
            ExprValue::Array(items) => items.iter().map(Self::to_json).collect(),
            ExprValue::Object(map) => serde_json::Value::Object(
                map.iter().map(|(k, v)| (k.clone(), v.to_json())).collect(),
            ),
        }
    }

    fn strings(map: &BTreeMap<String, String>) -> Self {
        ExprValue::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), ExprValue::String(v.clone())))
                .collect(),
        )
    }

    fn settings(map: &BTreeMap<String, String>) -> Self {
        ExprValue::Object(
            map.iter()
                .map(|(k, v)| {
                    let value = match v.as_str() {
                        "true" => ExprValue::Flag(true),
                        "false" => ExprValue::Flag(false),
                        _ => ExprValue::String(v.clone()),
                    };
                    (k.clone(), value)
                })
                .collect(),
        )
    }

    /// `value[key]`. Names match in any case, and a missing one is null.
    fn index(&self, key: &ExprValue) -> ExprValue {
        match (self, key) {
            (ExprValue::Object(map), ExprValue::String(name)) => map
                .get(name)
                .or_else(|| {
                    map.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v)
                })
                .cloned()
                .unwrap_or(ExprValue::Null),
            (ExprValue::Array(items), ExprValue::Number(n)) if *n >= 0.0 && n.fract() == 0.0 => {
                items.get(*n as usize).cloned().unwrap_or(ExprValue::Null)
            }
            _ => ExprValue::Null,
        }
    }

    fn children(&self) -> Vec<ExprValue> {
        match self {
            ExprValue::Array(items) => items.clone(),
            ExprValue::Object(map) => map.values().cloned().collect(),
            _ => Vec::new(),
        }
    }

    pub fn to_number(&self) -> f64 {
        match self {
            ExprValue::Null => 0.0,
            ExprValue::Bool(b) | ExprValue::Flag(b) => f64::from(*b),
            ExprValue::Number(n) => *n,
            ExprValue::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    0.0
                } else {
                    trimmed.parse::<f64>().unwrap_or(f64::NAN)
                }
            }
            ExprValue::Array(_) | ExprValue::Object(_) => f64::NAN,
        }
    }

    /// GitHub Actions equality: strings compare case-insensitively; mixed types coerce to numbers.
    pub fn equals(&self, other: &ExprValue) -> bool {
        match (self, other) {
            (ExprValue::Null, ExprValue::Null) => true,
            (ExprValue::Bool(a), ExprValue::Bool(b)) => a == b,
            (ExprValue::Flag(flag), ExprValue::String(s))
            | (ExprValue::String(s), ExprValue::Flag(flag)) => {
                s.eq_ignore_ascii_case(&flag.to_string())
            }
            (ExprValue::Number(a), ExprValue::Number(b)) => {
                if a.is_nan() || b.is_nan() {
                    false
                } else {
                    a == b
                }
            }
            (ExprValue::String(a), ExprValue::String(b)) => a.eq_ignore_ascii_case(b),
            _ => {
                let na = self.to_number();
                let nb = other.to_number();
                if na.is_nan() || nb.is_nan() {
                    false
                } else {
                    na == nb
                }
            }
        }
    }

    /// GitHub Actions relational comparison: two strings compare as text, anything else as
    /// numbers. Returns `None` if either value converts to NaN.
    pub fn partial_cmp_github(&self, other: &ExprValue) -> Option<Ordering> {
        if let (ExprValue::String(a), ExprValue::String(b)) = (self, other) {
            return Some(a.to_uppercase().cmp(&b.to_uppercase()));
        }
        let na = self.to_number();
        let nb = other.to_number();
        if na.is_nan() || nb.is_nan() {
            None
        } else {
            na.partial_cmp(&nb)
        }
    }
}

/// What a finished step left for later ones to read.
#[derive(Clone, Debug, Default)]
pub struct StepState {
    pub outputs: BTreeMap<String, String>,
    /// How the step ended, and how that counts once `continue-on-error` is applied.
    pub outcome: &'static str,
    pub conclusion: &'static str,
}

/// Evaluation context for supported GitHub Actions `if:` expressions.
#[derive(Clone, Debug, Default)]
pub struct ExprContext {
    /// Lowercase keys: event_name, ref, ref_name, ref_type, sha, base_ref, head_ref, actor, repository, workflow.
    pub github: BTreeMap<String, String>,
    /// Lowercase input names from `github.event.inputs.<name>`.
    pub github_event_inputs: BTreeMap<String, String>,
    /// Lowercase job IDs mapped to `"success" | "failure" | "cancelled" | "skipped"`.
    pub needs_results: BTreeMap<String, String>,
    /// Lowercase input names from `inputs.<name>`.
    pub inputs: BTreeMap<String, String>,
    /// Lowercase environment variable names from `env.<NAME>`.
    pub env: BTreeMap<String, String>,
    /// Runner OS string: `"Linux" | "Windows" | "macOS"`.
    pub runner_os: String,
    /// Current status for `success()`, `failure()`, `cancelled()`.
    /// Expected values: `"success"`, `"failure"`, `"cancelled"`.
    pub job_status: String,
    /// Lowercase job IDs mapped to the values each job passed on.
    pub needs_outputs: BTreeMap<String, BTreeMap<String, String>>,
    /// Lowercase step IDs. Only steps that have already finished are here.
    pub steps: BTreeMap<String, StepState>,
    pub matrix: BTreeMap<String, String>,
    /// `X64`, `ARM64` and so on.
    pub runner_arch: String,
    pub runner_temp: String,
}

impl ExprContext {
    pub fn new() -> Self {
        Self {
            runner_os: "Linux".to_string(),
            job_status: "success".to_string(),
            ..Self::default()
        }
    }

    pub fn is_success(&self) -> bool {
        if self.job_status.is_empty() {
            true
        } else {
            self.job_status.eq_ignore_ascii_case("success")
        }
    }

    pub fn is_failure(&self) -> bool {
        self.job_status.eq_ignore_ascii_case("failure")
    }

    pub fn is_cancelled(&self) -> bool {
        self.job_status.eq_ignore_ascii_case("cancelled")
    }

    pub fn set_github(&mut self, key: &str, value: impl Into<String>) {
        self.github.insert(key.to_ascii_lowercase(), value.into());
    }

    pub fn set_need_result(&mut self, job_id: &str, result: impl Into<String>) {
        self.needs_results
            .insert(job_id.to_ascii_lowercase(), result.into());
    }

    pub fn set_input(&mut self, name: &str, value: impl Into<String>) {
        let val = value.into();
        let lower = name.to_ascii_lowercase();
        self.inputs.insert(lower.clone(), val.clone());
        self.github_event_inputs.insert(lower, val);
    }

    pub fn set_env(&mut self, name: &str, value: impl Into<String>) {
        self.env.insert(name.to_ascii_lowercase(), value.into());
    }

    fn context(&self, name: &str) -> ExprValue {
        let text = |s: &str| ExprValue::String(s.to_owned());
        let object = |fields: Vec<(&str, ExprValue)>| {
            ExprValue::Object(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
        };
        match name {
            "github" => {
                let mut github = ExprValue::strings(&self.github);
                if let ExprValue::Object(map) = &mut github {
                    let inputs = ExprValue::strings(&self.github_event_inputs);
                    map.insert("event".to_owned(), object(vec![("inputs", inputs)]));
                }
                github
            }
            "needs" => ExprValue::Object(
                self.needs_results
                    .iter()
                    .map(|(id, result)| {
                        let outputs = self.needs_outputs.get(id).cloned().unwrap_or_default();
                        let need = object(vec![
                            ("result", text(result)),
                            ("outputs", ExprValue::strings(&outputs)),
                        ]);
                        (id.clone(), need)
                    })
                    .collect(),
            ),
            "steps" => ExprValue::Object(
                self.steps
                    .iter()
                    .map(|(id, step)| {
                        let step = object(vec![
                            ("outputs", ExprValue::strings(&step.outputs)),
                            ("outcome", text(step.outcome)),
                            ("conclusion", text(step.conclusion)),
                        ]);
                        (id.clone(), step)
                    })
                    .collect(),
            ),
            "inputs" => ExprValue::settings(&self.inputs),
            "matrix" => ExprValue::settings(&self.matrix),
            "env" => ExprValue::strings(&self.env),
            "job" => object(vec![("status", text(&self.job_status))]),
            "runner" => object(vec![
                ("os", text(&self.runner_os)),
                ("arch", text(&self.runner_arch)),
                ("temp", text(&self.runner_temp)),
            ]),
            _ => ExprValue::Null,
        }
    }
}

const ALLOWED_GITHUB_KEYS: &[&str] = &[
    "event_name",
    "ref",
    "ref_name",
    "ref_type",
    "sha",
    "base_ref",
    "head_ref",
    "actor",
    "repository",
    "workflow",
    "repository_owner",
    "triggering_actor",
    "run_id",
    "run_number",
    "run_attempt",
    "job",
    "workspace",
    "server_url",
    "api_url",
    "graphql_url",
];

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Literal(ExprValue),
    Context(String),
    /// A value followed by `.name`, `[...]` or `.*`.
    Access(Box<Expr>, Vec<Accessor>),
    Not(Box<Expr>),
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
}

#[derive(Clone, Debug, PartialEq)]
enum Accessor {
    Key(Expr),
    Star,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinaryOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Expr {
    fn any(&self, test: &dyn Fn(&Expr) -> bool) -> bool {
        test(self)
            || match self {
                Expr::Literal(_) | Expr::Context(_) => false,
                Expr::Not(inner) => inner.any(test),
                Expr::Binary { left, right, .. } => left.any(test) || right.any(test),
                Expr::Call { args, .. } => args.iter().any(|a| a.any(test)),
                Expr::Access(root, parts) => {
                    root.any(test)
                        || parts
                            .iter()
                            .any(|p| matches!(p, Accessor::Key(key) if key.any(test)))
                }
            }
    }

    fn uses(&self, context: &str) -> bool {
        self.any(&|e| matches!(e, Expr::Context(name) if name == context))
    }

    fn eval(&self, ctx: &ExprContext) -> ExprValue {
        match self {
            Expr::Literal(v) => v.clone(),
            Expr::Context(name) => ctx.context(name),
            Expr::Access(root, accessors) => {
                let mut value = root.eval(ctx);
                // After `.*`, what follows applies to every selected item, and items
                // without that property are dropped.
                let mut spread = false;
                for accessor in accessors {
                    value = match accessor {
                        Accessor::Star if spread => ExprValue::Array(
                            value
                                .children()
                                .iter()
                                .flat_map(ExprValue::children)
                                .collect(),
                        ),
                        Accessor::Star => ExprValue::Array(value.children()),
                        Accessor::Key(key) => {
                            let key = key.eval(ctx);
                            if spread {
                                ExprValue::Array(
                                    value
                                        .children()
                                        .iter()
                                        .map(|item| item.index(&key))
                                        .filter(|item| *item != ExprValue::Null)
                                        .collect(),
                                )
                            } else {
                                value.index(&key)
                            }
                        }
                    };
                    spread |= matches!(accessor, Accessor::Star);
                }
                value
            }
            Expr::Not(inner) => ExprValue::Bool(!inner.eval(ctx).to_bool()),
            Expr::Binary { op, left, right } => match op {
                BinaryOp::Or => {
                    let lv = left.eval(ctx);
                    if lv.to_bool() {
                        lv
                    } else {
                        right.eval(ctx)
                    }
                }
                BinaryOp::And => {
                    let lv = left.eval(ctx);
                    if !lv.to_bool() {
                        lv
                    } else {
                        right.eval(ctx)
                    }
                }
                BinaryOp::Eq => ExprValue::Bool(left.eval(ctx).equals(&right.eval(ctx))),
                BinaryOp::Ne => ExprValue::Bool(!left.eval(ctx).equals(&right.eval(ctx))),
                BinaryOp::Lt => ExprValue::Bool(
                    left.eval(ctx).partial_cmp_github(&right.eval(ctx)) == Some(Ordering::Less),
                ),
                BinaryOp::Le => ExprValue::Bool(matches!(
                    left.eval(ctx).partial_cmp_github(&right.eval(ctx)),
                    Some(Ordering::Less | Ordering::Equal)
                )),
                BinaryOp::Gt => ExprValue::Bool(
                    left.eval(ctx).partial_cmp_github(&right.eval(ctx)) == Some(Ordering::Greater),
                ),
                BinaryOp::Ge => ExprValue::Bool(matches!(
                    left.eval(ctx).partial_cmp_github(&right.eval(ctx)),
                    Some(Ordering::Greater | Ordering::Equal)
                )),
            },
            Expr::Call { name, args } => match name.as_str() {
                "success" => ExprValue::Bool(ctx.is_success()),
                "failure" => ExprValue::Bool(ctx.is_failure()),
                "always" => ExprValue::Bool(true),
                "cancelled" => ExprValue::Bool(ctx.is_cancelled()),
                "contains" => {
                    let hay = args[0].eval(ctx);
                    if let ExprValue::Array(items) = &hay {
                        let needle = args[1].eval(ctx);
                        return ExprValue::Bool(items.iter().any(|item| item.equals(&needle)));
                    }
                    let hay = hay.to_expr_string().to_ascii_lowercase();
                    let needle = args[1].eval(ctx).to_expr_string().to_ascii_lowercase();
                    ExprValue::Bool(hay.contains(&needle))
                }
                "startswith" => {
                    let hay = args[0].eval(ctx).to_expr_string().to_ascii_lowercase();
                    let prefix = args[1].eval(ctx).to_expr_string().to_ascii_lowercase();
                    ExprValue::Bool(hay.starts_with(&prefix))
                }
                "endswith" => {
                    let hay = args[0].eval(ctx).to_expr_string().to_ascii_lowercase();
                    let suffix = args[1].eval(ctx).to_expr_string().to_ascii_lowercase();
                    ExprValue::Bool(hay.ends_with(&suffix))
                }
                "format" => {
                    let args: Vec<String> =
                        args.iter().map(|a| a.eval(ctx).to_expr_string()).collect();
                    ExprValue::String(format_placeholders(&args[0], &args[1..]))
                }
                "join" => {
                    let separator = match args.get(1) {
                        Some(arg) => arg.eval(ctx).to_expr_string(),
                        None => ",".to_owned(),
                    };
                    match args[0].eval(ctx) {
                        ExprValue::Array(items) => ExprValue::String(
                            items
                                .iter()
                                .map(ExprValue::to_expr_string)
                                .collect::<Vec<_>>()
                                .join(&separator),
                        ),
                        other => ExprValue::String(other.to_expr_string()),
                    }
                }
                "tojson" => ExprValue::String(
                    serde_json::to_string_pretty(&args[0].eval(ctx).to_json()).unwrap_or_default(),
                ),
                // Text that is not JSON is null. GitHub fails the step instead.
                "fromjson" => serde_json::from_str(&args[0].eval(ctx).to_expr_string())
                    .map_or(ExprValue::Null, |json| ExprValue::from_json(&json)),
                _ => ExprValue::Bool(false),
            },
        }
    }
}

/// Replaces `{0}`, `{1}` and so on. `{{` and `}}` are literal braces. One pass, so text
/// that arrives through an argument is never read as a placeholder.
fn format_placeholders(template: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(ch) = rest.chars().next() {
        if rest.starts_with("{{") || rest.starts_with("}}") {
            out.push(ch);
            rest = &rest[2..];
            continue;
        }
        let placeholder = rest.strip_prefix('{').and_then(|r| r.split_once('}'));
        if let Some((arg, after)) =
            placeholder.and_then(|(n, after)| Some((args.get(n.parse::<usize>().ok()?)?, after)))
        {
            out.push_str(arg);
            rest = after;
            continue;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Text with `${{ }}` in it, checked and ready to fill in.
#[derive(Clone, Debug, PartialEq)]
pub struct Template(Vec<Part>);

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    Expr(Expr),
}

impl Template {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut parts = Vec::new();
        let mut rest = raw;
        while let Some(start) = rest.find("${{") {
            parts.push(Part::Text(rest[..start].to_owned()));
            let inside = &rest[start + 3..];
            let end = closing_braces(inside)
                .ok_or_else(|| format!("Unclosed '${{{{ ... }}}}' expression in '{raw}'."))?;
            let (ast, has_status_check) = parse_expr(&inside[..end], raw)?;
            if has_status_check {
                return Err(
                    "success(), failure(), always() and cancelled() only work in 'if'.".to_owned(),
                );
            }
            parts.push(Part::Expr(ast));
            rest = &inside[end + 2..];
        }
        parts.push(Part::Text(rest.to_owned()));
        Ok(Self(parts))
    }

    /// Whether every expression needs only these contexts.
    pub fn uses_only(&self, contexts: &[&str]) -> bool {
        self.0.iter().all(|part| match part {
            Part::Text(_) => true,
            Part::Expr(ast) => !ast
                .any(&|e| matches!(e, Expr::Context(name) if !contexts.contains(&name.as_str()))),
        })
    }

    pub fn uses(&self, context: &str) -> bool {
        self.0
            .iter()
            .any(|part| matches!(part, Part::Expr(ast) if ast.uses(context)))
    }

    pub fn render(&self, ctx: &ExprContext) -> String {
        self.0
            .iter()
            .map(|part| match part {
                Part::Text(text) => text.clone(),
                Part::Expr(ast) => ast.eval(ctx).to_expr_string(),
            })
            .collect()
    }

    /// For text that becomes a command. A pull request's branch name is chosen by whoever
    /// opened it, so one that a shell could read as code is refused, however it got here.
    pub fn render_command(&self, ctx: &ExprContext) -> Result<String, String> {
        let branch = ctx.github.get("head_ref").map_or("", String::as_str);
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
        let risky = !branch.chars().all(plain);
        let mut out = String::new();
        for part in &self.0 {
            match part {
                Part::Text(text) => out.push_str(text),
                Part::Expr(ast) => {
                    let value = ast.eval(ctx).to_expr_string();
                    if risky && value.contains(branch) {
                        return Err("The pull request's branch name has characters a shell could run as code, so this step was not run. Pass the name through 'env' instead of putting it in the command.".to_owned());
                    }
                    out.push_str(&value);
                }
            }
        }
        Ok(out)
    }
}

/// Where the expression's `}}` is, skipping any inside a quoted string.
fn closing_braces(inside: &str) -> Option<usize> {
    let mut quoted = false;
    for (i, b) in inside.bytes().enumerate() {
        match b {
            b'\'' => quoted = !quoted,
            b'}' if !quoted && inside[i..].starts_with("}}") => return Some(i),
            _ => {}
        }
    }
    None
}

/// A parsed, validated, bounded `if:` condition expression.
#[derive(Clone, Debug, PartialEq)]
pub struct ConditionExpr {
    ast: Expr,
    has_status_check: bool,
}

impl ConditionExpr {
    #[cfg(test)]
    pub fn has_status_check(&self) -> bool {
        self.has_status_check
    }

    /// Evaluates the condition with GitHub Actions implicit `success() && (...)` semantics
    /// when no explicit status-check function (`success`, `failure`, `always`, `cancelled`)
    /// appears in the expression.
    pub fn evaluate(&self, ctx: &ExprContext) -> bool {
        if !self.has_status_check && !ctx.is_success() {
            return false;
        }
        self.ast.eval(ctx).to_bool()
    }

    pub fn uses(&self, context: &str) -> bool {
        self.ast.uses(context)
    }

    /// Whether the answer depends on a value another job works out as it runs.
    pub fn uses_job_outputs(&self) -> bool {
        self.ast.any(&|e| match e {
            Expr::Access(root, parts) => {
                **root == Expr::Context("needs".to_owned())
                    && !parts.iter().any(|p| match p {
                        Accessor::Key(Expr::Literal(ExprValue::String(key))) => key == "result",
                        _ => false,
                    })
            }
            _ => false,
        })
    }
}

/// Parses and validates an `if:` condition expression.
/// Accepts an optional outer `${{ ... }}` wrapper. Rejects unknown contexts/functions,
/// excessive token counts (> 256), and excessive nesting depth (> 32).
pub fn parse_condition_expr(raw: &str) -> Result<ConditionExpr, String> {
    let inner = unwrap_expression(raw)?;
    if inner.is_empty() {
        return Err("Empty 'if' condition expression.".to_string());
    }
    let (ast, has_status_check) = parse_expr(inner, raw)?;
    Ok(ConditionExpr {
        ast,
        has_status_check,
    })
}

fn parse_expr(inner: &str, raw: &str) -> Result<(Expr, bool), String> {
    let mut parser = Parser {
        tokens: tokenize(inner)?,
        pos: 0,
        has_status_check: false,
    };
    let ast = parser.parse_or(0)?;
    if parser.pos < parser.tokens.len() {
        return Err(format!(
            "Unexpected token {:?} in expression '{raw}'.",
            parser.tokens[parser.pos]
        ));
    }
    Ok((ast, parser.has_status_check))
}

fn unwrap_expression(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("${{") {
        let Some(inside) = after_open.strip_suffix("}}") else {
            return Err(format!("Unclosed '${{{{ ... }}}}' expression: '{raw}'."));
        };
        if inside.contains("${{") || closing_braces(inside).is_some() {
            return Err(format!(
                "Nested '${{{{ ... }}}}' expressions are not supported in 'if': '{raw}'."
            ));
        }
        Ok(inside.trim())
    } else if trimmed.contains("${{") || trimmed.contains("}}") {
        Err(format!(
            "Mixed literal and '${{{{ ... }}}}' syntax is not supported in 'if': '{raw}'."
        ))
    } else {
        Ok(trimmed)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    LParen,
    RParen,
    LBracket,
    RBracket,
    Star,
    Dot,
    Comma,
    Not,
    And,
    Or,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    String(String),
    Number(f64),
    Ident(String),
}

fn tokenize(input: &str) -> Result<Vec<Token>, String> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if tokens.len() >= MAX_TOKENS {
            return Err(format!(
                "Expression exceeds maximum token limit ({MAX_TOKENS})."
            ));
        }
        match b {
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            b'.' => {
                tokens.push(Token::Dot);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'!' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Ne);
                    i += 2;
                } else {
                    tokens.push(Token::Not);
                    i += 1;
                }
            }
            b'&' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                    tokens.push(Token::And);
                    i += 2;
                } else {
                    return Err("Unexpected single '&' in expression.".to_string());
                }
            }
            b'|' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    tokens.push(Token::Or);
                    i += 2;
                } else {
                    return Err("Unexpected single '|' in expression.".to_string());
                }
            }
            b'=' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Eq);
                    i += 2;
                } else {
                    return Err("Unexpected single '=' in expression.".to_string());
                }
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Le);
                    i += 2;
                } else {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            b'\'' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    let ch = input[i..].chars().next().unwrap();
                    if ch == '\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            s.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err("Unterminated string literal in expression.".to_string());
                }
                tokens.push(Token::String(s));
            }
            b'0'..=b'9' => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_str = &input[start..i];
                let num = num_str
                    .parse::<f64>()
                    .map_err(|_| format!("Invalid number literal '{num_str}'."))?;
                tokens.push(Token::Number(num));
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_str = &input[start..i];
                let num = num_str
                    .parse::<f64>()
                    .map_err(|_| format!("Invalid number literal '{num_str}'."))?;
                tokens.push(Token::Number(num));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
                {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_string()));
            }
            _ => {
                let ch = input[i..].chars().next().unwrap();
                return Err(format!("Unsupported character '{ch}' in expression."));
            }
        }
    }

    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    has_status_check: bool,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn check_depth(&self, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "Expression exceeds maximum nesting depth ({MAX_DEPTH})."
            ));
        }
        Ok(())
    }

    fn parse_or(&mut self, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        let mut left = self.parse_and(depth)?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            let right = self.parse_and(depth)?;
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        let mut left = self.parse_equality(depth)?;
        while matches!(self.peek(), Some(Token::And)) {
            self.next();
            let right = self.parse_equality(depth)?;
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_equality(&mut self, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        let mut left = self.parse_comparison(depth)?;
        loop {
            let op = match self.peek() {
                Some(Token::Eq) => BinaryOp::Eq,
                Some(Token::Ne) => BinaryOp::Ne,
                _ => break,
            };
            self.next();
            let right = self.parse_comparison(depth)?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_comparison(&mut self, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        let mut left = self.parse_unary(depth)?;
        loop {
            let op = match self.peek() {
                Some(Token::Lt) => BinaryOp::Lt,
                Some(Token::Le) => BinaryOp::Le,
                Some(Token::Gt) => BinaryOp::Gt,
                Some(Token::Ge) => BinaryOp::Ge,
                _ => break,
            };
            self.next();
            let right = self.parse_unary(depth)?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            let inner = self.parse_unary(depth + 1)?;
            Ok(Expr::Not(Box::new(inner)))
        } else {
            self.parse_primary(depth)
        }
    }

    fn parse_primary(&mut self, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        let root = match self.next() {
            Some(Token::LParen) => {
                let inner = self.parse_or(depth + 1)?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err("Expected closing ')' in expression.".to_string());
                }
                inner
            }
            Some(Token::String(s)) => Expr::Literal(ExprValue::String(s)),
            Some(Token::Number(n)) => Expr::Literal(ExprValue::Number(n)),
            Some(Token::Ident(name)) if matches!(self.peek(), Some(Token::LParen)) => {
                self.parse_call(&name, depth)?
            }
            Some(Token::Ident(name)) => match name.to_ascii_lowercase().as_str() {
                "true" => Expr::Literal(ExprValue::Bool(true)),
                "false" => Expr::Literal(ExprValue::Bool(false)),
                "null" => Expr::Literal(ExprValue::Null),
                lower => Expr::Context(lower.to_owned()),
            },
            Some(tok) => return Err(format!("Unexpected token {tok:?} in expression.")),
            None => return Err("Unexpected end of expression.".to_string()),
        };

        let mut accessors = Vec::new();
        loop {
            match self.peek() {
                Some(Token::Dot) => {
                    self.next();
                    accessors.push(match self.next() {
                        Some(Token::Ident(name)) => {
                            Accessor::Key(Expr::Literal(ExprValue::String(name)))
                        }
                        Some(Token::Star) => Accessor::Star,
                        _ => {
                            return Err(
                                "Expected property name after '.' in expression.".to_string()
                            )
                        }
                    });
                }
                Some(Token::LBracket) => {
                    self.next();
                    if matches!(self.peek(), Some(Token::Star)) {
                        self.next();
                        accessors.push(Accessor::Star);
                    } else {
                        accessors.push(Accessor::Key(self.parse_or(depth + 1)?));
                    }
                    if !matches!(self.next(), Some(Token::RBracket)) {
                        return Err("Expected closing ']' in expression.".to_string());
                    }
                }
                _ => break,
            }
        }
        if let Expr::Context(name) = &root {
            validate_context(name, &accessors)?;
        }
        Ok(if accessors.is_empty() {
            root
        } else {
            Expr::Access(Box::new(root), accessors)
        })
    }

    fn parse_call(&mut self, name: &str, depth: usize) -> Result<Expr, String> {
        self.check_depth(depth)?;
        self.next(); // consume '('
        let mut args = Vec::new();
        if !matches!(self.peek(), Some(Token::RParen)) {
            loop {
                args.push(self.parse_or(depth + 1)?);
                match self.peek() {
                    Some(Token::Comma) => {
                        self.next();
                    }
                    Some(Token::RParen) => break,
                    _ => return Err("Expected ',' or ')' in function call.".to_string()),
                }
            }
        }
        if !matches!(self.next(), Some(Token::RParen)) {
            return Err("Expected closing ')' in function call.".to_string());
        }

        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "success" | "failure" | "always" | "cancelled" => {
                if !args.is_empty() {
                    return Err(format!("Function '{name}()' takes 0 arguments."));
                }
                self.has_status_check = true;
            }
            "contains" | "startswith" | "endswith" => {
                if args.len() != 2 {
                    return Err(format!(
                        "Function '{name}()' takes 2 arguments, got {}.",
                        args.len()
                    ));
                }
            }
            "format" if !args.is_empty() => {}
            "join" if matches!(args.len(), 1 | 2) => {}
            "tojson" | "fromjson" if args.len() == 1 => {}
            "format" | "join" | "tojson" | "fromjson" => {
                return Err(format!(
                    "Function '{name}()' does not take {} arguments.",
                    args.len()
                ));
            }
            _ => {
                return Err(format!("Unsupported function '{name}()' in expression."));
            }
        }

        Ok(Expr::Call { name: lower, args })
    }
}

/// Refuses what this app cannot answer for, so a workflow never runs on a made-up value.
fn validate_context(name: &str, accessors: &[Accessor]) -> Result<(), String> {
    // The names as written, up to the first one worked out as the job runs.
    let path: Vec<String> = accessors
        .iter()
        .map_while(|a| match a {
            Accessor::Key(Expr::Literal(ExprValue::String(s))) => Some(s.to_ascii_lowercase()),
            Accessor::Star => Some("*".to_owned()),
            _ => None,
        })
        .collect();
    let path: Vec<&str> = path.iter().map(String::as_str).collect();
    let known = path.len() == accessors.len();
    let ok = match name {
        "github" => match path.as_slice() {
            [key] => known && ALLOWED_GITHUB_KEYS.contains(key),
            ["event", "inputs", ..] => accessors.len() == 3,
            _ => false,
        },
        "needs" => match path.as_slice() {
            [_, field, ..] => matches!(*field, "result" | "outputs"),
            _ => true,
        },
        "steps" => match path.as_slice() {
            [_, field, ..] => matches!(*field, "outputs" | "outcome" | "conclusion"),
            _ => true,
        },
        "matrix" | "inputs" => true,
        "env" => accessors.len() == 1,
        "job" => known && path == ["status"],
        "runner" => known && matches!(path.as_slice(), ["os" | "arch" | "temp"]),
        _ => false,
    };
    if ok {
        return Ok(());
    }
    let mut shown = name.to_owned();
    for part in &path {
        shown.push('.');
        shown.push_str(part);
    }
    Err(match name {
        "secrets" => format!("'{shown}' is not available: Priism Actions never gives secrets to a job."),
        "github" => format!("Unsupported expression context '{shown}'. Priism Actions does not have this GitHub value."),
        _ => format!("Unsupported expression context '{shown}'."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ctx() -> ExprContext {
        let mut ctx = ExprContext::new();
        ctx.set_github("event_name", "pull_request");
        ctx.set_github("ref", "refs/heads/feature/demo");
        ctx.set_github("ref_name", "feature/demo");
        ctx.set_github("ref_type", "branch");
        ctx.set_github("sha", "deadbeef");
        ctx.set_github("base_ref", "main");
        ctx.set_github("head_ref", "feature/demo");
        ctx.set_github("actor", "octocat");
        ctx.set_github("repository", "acme/demo");
        ctx.set_github("workflow", "CI");
        ctx.set_need_result("build-app", "success");
        ctx.set_need_result("lint", "failure");
        ctx.set_input("target", "Staging");
        ctx.set_env("DEPLOY_MODE", "dry-run");
        ctx
    }

    #[test]
    fn evaluates_precedence_and_boolean_operators() {
        let ctx = sample_ctx();
        let e = parse_condition_expr("false || true && false").unwrap();
        assert!(!e.evaluate(&ctx));

        let e2 = parse_condition_expr("(false || true) && !false").unwrap();
        assert!(e2.evaluate(&ctx));

        let e3 =
            parse_condition_expr("${{ 2 < 3 && 5 >= 5 && 4 != 3 && 1 <= 1 && 9 > 2 }}").unwrap();
        assert!(e3.evaluate(&ctx));
    }

    #[test]
    fn evaluates_case_insensitive_strings_and_escaped_quotes() {
        let ctx = sample_ctx();
        let e = parse_condition_expr("github.event_name == 'PULL_REQUEST'").unwrap();
        assert!(e.evaluate(&ctx));

        let e2 = parse_condition_expr("inputs.target == 'staging'").unwrap();
        assert!(e2.evaluate(&ctx));

        let e3 = parse_condition_expr("github.event.inputs.target == 'STAGING'").unwrap();
        assert!(e3.evaluate(&ctx));

        let e4 = parse_condition_expr("'it''s ok' == 'IT''S OK'").unwrap();
        assert!(e4.evaluate(&ctx));

        let e5 = parse_condition_expr(
            "contains(github.ref, 'FEATURE/') && startsWith(github.ref_name, 'FEAT') && endsWith(github.ref_name, 'DEMO')",
        )
        .unwrap();
        assert!(e5.evaluate(&ctx));
    }

    #[test]
    fn evaluates_implicit_success_and_explicit_status_functions() {
        let mut ctx = sample_ctx();
        let no_status = parse_condition_expr("github.event_name == 'pull_request'").unwrap();
        assert!(!no_status.has_status_check());
        assert!(no_status.evaluate(&ctx));

        ctx.job_status = "failure".to_string();
        assert!(
            !no_status.evaluate(&ctx),
            "implicit success() must block when job_status is failure"
        );

        let always = parse_condition_expr("always()").unwrap();
        assert!(always.has_status_check());
        assert!(always.evaluate(&ctx));

        let failure = parse_condition_expr("failure()").unwrap();
        assert!(failure.has_status_check());
        assert!(failure.evaluate(&ctx));

        let success = parse_condition_expr("success()").unwrap();
        assert!(!success.evaluate(&ctx));

        ctx.job_status = "cancelled".to_string();
        assert!(parse_condition_expr("cancelled()").unwrap().evaluate(&ctx));
        assert!(!failure.evaluate(&ctx));
        assert!(always.evaluate(&ctx));
    }

    #[test]
    fn evaluates_needs_env_and_runner_os() {
        let mut ctx = sample_ctx();
        ctx.job_status = "failure".to_string();
        let e = parse_condition_expr(
            "always() && needs.build-app.result == 'success' && needs.lint.result == 'failure' && env.DEPLOY_MODE == 'dry-run' && runner.os == 'linux'",
        )
        .unwrap();
        assert!(e.evaluate(&ctx));
    }

    #[test]
    fn rejects_unsupported_contexts_and_functions() {
        for bad in [
            "${{ secrets.TOKEN }}",
            "vars.MY_VAR == 'x'",
            "github['token'] != ''",
            "toJSON(github)",
            "toJSON(secrets)",
            "github.event.pull_request.title == 'x'",
            "hashFiles('**/*.lock') != ''",
            "github.token != ''",
            "runner.name == 'x'",
            "unknown_var",
            "",
            "${{ unclosed",
            "contains('a')",
            "success('extra')",
        ] {
            assert!(
                parse_condition_expr(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn fills_in_values_from_steps_jobs_and_json() {
        let mut ctx = sample_ctx();
        ctx.matrix.insert("os".into(), "linux".into());
        ctx.needs_outputs.insert(
            "build-app".into(),
            [("list".to_owned(), r#"["a", 2]"#.to_owned())].into(),
        );
        ctx.steps.insert(
            "v".into(),
            StepState {
                outputs: [("Tag".to_owned(), "it's }} 1".to_owned())].into(),
                outcome: "failure",
                conclusion: "success",
            },
        );
        for (raw, expected) in [
            ("v${{ steps.v.outputs.tag }}!", "vit's }} 1!"),
            (
                "${{ steps.v.outcome }}/${{ steps['v'].conclusion }}",
                "failure/success",
            ),
            ("${{ steps.nope.outputs.x }}", ""),
            ("${{ join(needs.*.result, '+') }}", "success+failure"),
            ("${{ contains(needs.*.result, 'failure') }}", "true"),
            ("${{ fromJSON(needs.build-app.outputs.list)[1] }}", "2"),
            (
                "${{ format('{1}{0}{{0}}}}', '{1}', matrix.os) }}",
                "linux{1}{0}}",
            ),
            ("${{ matrix.os == 'linux' && 'yes' || 'no' }}", "yes"),
            ("${{ toJSON(fromJSON('[1]')[0]) }}", "1"),
        ] {
            assert_eq!(
                Template::parse(raw).unwrap().render(&ctx),
                expected,
                "{raw}"
            );
        }
    }

    #[test]
    fn a_pull_request_branch_cannot_become_a_command() {
        let mut ctx = sample_ctx();
        ctx.set_github("head_ref", "x$(curl evil)");
        ctx.set_env("BRANCH", "x$(curl evil)");
        for raw in [
            "echo ${{ github.head_ref }}",
            "echo ${{ env.BRANCH }}",
            "echo ${{ format('a{0}', env.BRANCH) }}",
        ] {
            let template = Template::parse(raw).unwrap();
            assert!(template.render_command(&ctx).is_err(), "{raw}");
        }
        ctx.set_github("head_ref", "feature/demo-1.2");
        let command = Template::parse("echo ${{ github.head_ref }}").unwrap();
        assert_eq!(
            command.render_command(&ctx).unwrap(),
            "echo feature/demo-1.2"
        );
    }

    #[test]
    fn enforces_bounds_on_tokens_and_depth() {
        let nested_ok = parse_condition_expr("(((((github.event_name == 'push')))))").unwrap();
        let mut ctx = ExprContext::new();
        ctx.set_github("event_name", "push");
        assert!(nested_ok.evaluate(&ctx));

        let deep = format!("{}true{}", "(".repeat(40), ")".repeat(40));
        assert!(parse_condition_expr(&deep).is_err());

        let many = std::iter::repeat("true")
            .take(150)
            .collect::<Vec<_>>()
            .join(" && ");
        assert!(parse_condition_expr(&many).is_err());
    }
}
