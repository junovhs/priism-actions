//! Safe, bounded, OS-independent GitHub Actions `if:` expression parser and evaluator.
//!
//! Zero `eval`, zero external crates. Supports a strict allowlist of contexts, operators,
//! status functions, and string helpers; rejects all unknown contexts or functions at
//! compile time (fail-closed).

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
    Number(f64),
    String(String),
}

impl ExprValue {
    pub fn to_bool(&self) -> bool {
        match self {
            ExprValue::Null => false,
            ExprValue::Bool(b) => *b,
            ExprValue::Number(n) => *n != 0.0 && !n.is_nan(),
            ExprValue::String(s) => !s.is_empty(),
        }
    }

    pub fn to_expr_string(&self) -> String {
        match self {
            ExprValue::Null => String::new(),
            ExprValue::Bool(true) => "true".to_string(),
            ExprValue::Bool(false) => "false".to_string(),
            ExprValue::Number(n) => {
                if n.fract() == 0.0 && n.is_finite() && n.abs() < 1e15 {
                    format!("{}", *n as i64)
                } else {
                    format!("{n}")
                }
            }
            ExprValue::String(s) => s.clone(),
        }
    }

    pub fn to_number(&self) -> f64 {
        match self {
            ExprValue::Null => 0.0,
            ExprValue::Bool(true) => 1.0,
            ExprValue::Bool(false) => 0.0,
            ExprValue::Number(n) => *n,
            ExprValue::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    0.0
                } else {
                    trimmed.parse::<f64>().unwrap_or(f64::NAN)
                }
            }
        }
    }

    /// GitHub Actions equality: strings compare case-insensitively; mixed types coerce to numbers.
    pub fn equals(&self, other: &ExprValue) -> bool {
        match (self, other) {
            (ExprValue::Null, ExprValue::Null) => true,
            (ExprValue::Bool(a), ExprValue::Bool(b)) => a == b,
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

    /// GitHub Actions relational comparison: coerces both sides to numbers.
    /// Returns `None` if either value converts to NaN.
    pub fn partial_cmp_github(&self, other: &ExprValue) -> Option<Ordering> {
        let na = self.to_number();
        let nb = other.to_number();
        if na.is_nan() || nb.is_nan() {
            None
        } else {
            na.partial_cmp(&nb)
        }
    }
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

    fn lookup_path(&self, segments: &[String]) -> ExprValue {
        let first = segments[0].as_str();
        match first {
            "github" if segments.len() == 2 => match self.github.get(&segments[1]) {
                Some(v) => ExprValue::String(v.clone()),
                None => ExprValue::Null,
            },
            "github"
                if segments.len() == 4 && segments[1] == "event" && segments[2] == "inputs" =>
            {
                match self.github_event_inputs.get(&segments[3]) {
                    Some(v) => ExprValue::String(v.clone()),
                    None => ExprValue::Null,
                }
            }
            "needs" if segments.len() == 3 && segments[2] == "result" => {
                match self.needs_results.get(&segments[1]) {
                    Some(v) => ExprValue::String(v.clone()),
                    None => ExprValue::Null,
                }
            }
            "inputs" if segments.len() == 2 => match self.inputs.get(&segments[1]) {
                Some(v) => ExprValue::String(v.clone()),
                None => ExprValue::Null,
            },
            "env" if segments.len() == 2 => match self.env.get(&segments[1]) {
                Some(v) => ExprValue::String(v.clone()),
                None => ExprValue::Null,
            },
            "runner" if segments.len() == 2 && segments[1] == "os" => {
                ExprValue::String(self.runner_os.clone())
            }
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
];

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Literal(ExprValue),
    Path(Vec<String>),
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
    fn eval(&self, ctx: &ExprContext) -> ExprValue {
        match self {
            Expr::Literal(v) => v.clone(),
            Expr::Path(segs) => ctx.lookup_path(segs),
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
                    let hay = args[0].eval(ctx).to_expr_string().to_ascii_lowercase();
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
                _ => ExprValue::Bool(false),
            },
        }
    }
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
}

/// Parses and validates an `if:` condition expression.
/// Accepts an optional outer `${{ ... }}` wrapper. Rejects unknown contexts/functions,
/// excessive token counts (> 256), and excessive nesting depth (> 32).
pub fn parse_condition_expr(raw: &str) -> Result<ConditionExpr, String> {
    let inner = unwrap_expression(raw)?;
    if inner.is_empty() {
        return Err("Empty 'if' condition expression.".to_string());
    }
    let tokens = tokenize(inner)?;
    if tokens.is_empty() {
        return Err("Empty 'if' condition expression.".to_string());
    }
    let mut parser = Parser {
        tokens,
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
    Ok(ConditionExpr {
        ast,
        has_status_check: parser.has_status_check,
    })
}

fn unwrap_expression(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("${{") {
        let Some(inside) = after_open.strip_suffix("}}") else {
            return Err(format!("Unclosed '${{{{ ... }}}}' expression: '{raw}'."));
        };
        if inside.contains("${{") || inside.contains("}}") {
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
        match self.next() {
            Some(Token::LParen) => {
                let inner = self.parse_or(depth + 1)?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return Err("Expected closing ')' in expression.".to_string());
                }
                Ok(inner)
            }
            Some(Token::String(s)) => Ok(Expr::Literal(ExprValue::String(s))),
            Some(Token::Number(n)) => Ok(Expr::Literal(ExprValue::Number(n))),
            Some(Token::Ident(name)) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.parse_call(&name, depth)
                } else {
                    let lower = name.to_ascii_lowercase();
                    if !matches!(self.peek(), Some(Token::Dot)) {
                        match lower.as_str() {
                            "true" => return Ok(Expr::Literal(ExprValue::Bool(true))),
                            "false" => return Ok(Expr::Literal(ExprValue::Bool(false))),
                            "null" => return Ok(Expr::Literal(ExprValue::Null)),
                            _ => {
                                return Err(format!(
                                    "Unsupported identifier or context '{name}' in expression."
                                ));
                            }
                        }
                    }
                    let mut segments = vec![lower];
                    while matches!(self.peek(), Some(Token::Dot)) {
                        self.next();
                        match self.next() {
                            Some(Token::Ident(seg)) => segments.push(seg.to_ascii_lowercase()),
                            _ => {
                                return Err(
                                    "Expected property name after '.' in expression.".to_string()
                                );
                            }
                        }
                    }
                    validate_context_path(&segments)?;
                    Ok(Expr::Path(segments))
                }
            }
            Some(tok) => Err(format!("Unexpected token {tok:?} in expression.")),
            None => Err("Unexpected end of expression.".to_string()),
        }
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
            _ => {
                return Err(format!("Unsupported function '{name}()' in expression."));
            }
        }

        Ok(Expr::Call { name: lower, args })
    }
}

fn validate_context_path(segments: &[String]) -> Result<(), String> {
    let joined = segments.join(".");
    match segments[0].as_str() {
        "github" => {
            if segments.len() == 2 && ALLOWED_GITHUB_KEYS.contains(&segments[1].as_str()) {
                Ok(())
            } else if segments.len() == 4
                && segments[1] == "event"
                && segments[2] == "inputs"
                && !segments[3].is_empty()
            {
                Ok(())
            } else {
                Err(format!(
                    "Unsupported expression context '{joined}'. Allowed github fields: event_name, ref, ref_name, ref_type, sha, base_ref, head_ref, actor, repository, workflow, event.inputs.<name>."
                ))
            }
        }
        "needs" => {
            if segments.len() == 3 && !segments[1].is_empty() && segments[2] == "result" {
                Ok(())
            } else {
                Err(format!(
                    "Unsupported expression context '{joined}'. Only 'needs.<job_id>.result' is allowed."
                ))
            }
        }
        "inputs" => {
            if segments.len() == 2 && !segments[1].is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "Unsupported expression context '{joined}'. Only 'inputs.<name>' is allowed."
                ))
            }
        }
        "env" => {
            if segments.len() == 2 && !segments[1].is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "Unsupported expression context '{joined}'. Only 'env.<NAME>' is allowed."
                ))
            }
        }
        "runner" => {
            if segments.len() == 2 && segments[1] == "os" {
                Ok(())
            } else {
                Err(format!(
                    "Unsupported expression context '{joined}'. Only 'runner.os' is allowed."
                ))
            }
        }
        _ => Err(format!("Unsupported expression context '{joined}'.")),
    }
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
            "matrix.os == 'linux'",
            "steps.build.outputs.url != ''",
            "fromJSON('{}')",
            "hashFiles('**/*.lock') != ''",
            "github.token != ''",
            "needs.build.outputs.sha == 'abc'",
            "runner.arch == 'X64'",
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
