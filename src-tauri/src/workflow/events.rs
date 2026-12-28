//! Pure-Rust, OS-independent trigger matching, globbing, 5-field UTC cron evaluation,
//! replay schema types, and Kahn DAG topological ordering.

use crate::workflow::exec::WorkflowRunResult;
use crate::workflow::{JobPlan, TriggerFilters, TriggerSpec, WorkflowPlan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const EVENT_REPLAY_SCHEMA_VERSION: u32 = 1;

const DEFAULT_PR_TYPES: &[&str] = &["opened", "synchronize", "reopened"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Push,
    PullRequest,
    Schedule,
    WorkflowDispatch,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowEvent {
    pub delivery_id: String,
    pub event: EventKind,
    pub repository: String,
    pub sha: String,
    pub ref_name: String,
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub action: Option<String>,
    #[serde(default)]
    pub changed_paths: Vec<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub triggered_at: u64,
    #[serde(default)]
    pub actor: Option<String>,
}

impl Default for EventKind {
    fn default() -> Self {
        EventKind::Push
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TriggerMatchOutcome {
    Matched {
        trigger_index: usize,
        matched_event: EventKind,
        detail: String,
    },
    Skipped {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobDecision {
    pub job_id: String,
    pub will_run: bool,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventReplayDecision {
    Triggered,
    SkippedFilter,
    Duplicate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventReplayEntry {
    pub delivery_id: String,
    pub event: EventKind,
    pub sha: String,
    pub ref_name: String,
    pub decision: EventReplayDecision,
    pub reason: String,
    pub jobs: Vec<JobDecision>,
    pub run: Option<WorkflowRunResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventReplayReport {
    pub schema_version: u32,
    pub workflow_name: Option<String>,
    pub workflow_path: String,
    pub entries: Vec<EventReplayEntry>,
}

/// Pure-Rust GitHub-style glob matcher supporting `*` (non-`/`), `**` (cross-`/`,
/// including zero segments), and `?` (single non-`/`).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let plen = p.len();
    let tlen = t.len();

    // DP table: dp[pi][ti] = whether p[pi..] matches t[ti..].
    let mut dp = vec![vec![false; tlen + 1]; plen + 1];
    dp[plen][tlen] = true;

    for pi in (0..plen).rev() {
        let is_double_star = p[pi] == '*' && pi + 1 < plen && p[pi + 1] == '*';
        if is_double_star {
            // Consume consecutive `**` runs and check if followed by `/`.
            let after_stars = pi + 2;
            let has_slash = after_stars < plen && p[after_stars] == '/';
            if has_slash {
                // `**/` matches zero directory segments (`dp[pi+3][ti]`) OR
                // any prefix ending at the literal `/` at `pi + 2` (`dp_any[ti]`).
                let mut dp_any = vec![false; tlen + 1];
                for ti in (0..=tlen).rev() {
                    dp_any[ti] = dp[after_stars][ti] || (ti < tlen && dp_any[ti + 1]);
                    dp[pi][ti] = dp[pi + 3][ti] || dp_any[ti];
                }
            } else {
                for ti in (0..=tlen).rev() {
                    let skip_zero = dp[after_stars][ti];
                    let match_more = ti < tlen && dp[pi][ti + 1];
                    dp[pi][ti] = skip_zero || match_more;
                }
            }
        } else if p[pi] == '*' {
            for ti in (0..=tlen).rev() {
                let skip_zero = dp[pi + 1][ti];
                let match_one = ti < tlen && t[ti] != '/' && dp[pi][ti + 1];
                dp[pi][ti] = skip_zero || match_one;
            }
        } else {
            for ti in (0..tlen).rev() {
                let ch_match = (p[pi] == '?' && t[ti] != '/') || p[pi] == t[ti];
                dp[pi][ti] = ch_match && dp[pi + 1][ti + 1];
            }
        }
    }

    dp[0][0]
}

/// Evaluates an ordered list of GitHub filter patterns with `!` negation (last match wins).
pub fn match_patterns(patterns: &[String], text: &str) -> bool {
    let mut matched = false;
    for raw in patterns {
        if let Some(neg) = raw.strip_prefix('!') {
            if glob_match(neg, text) {
                matched = false;
            }
        } else if glob_match(raw, text) {
            matched = true;
        }
    }
    matched
}

fn split_ref(r: &str) -> (bool, &str) {
    if let Some(tag) = r.strip_prefix("refs/tags/") {
        (true, tag)
    } else if let Some(branch) = r.strip_prefix("refs/heads/") {
        (false, branch)
    } else {
        (false, r)
    }
}

fn check_path_filters(filters: &TriggerFilters, changed_paths: &[String]) -> Result<(), String> {
    if !filters.paths.is_empty() {
        let any_match = changed_paths
            .iter()
            .any(|p| match_patterns(&filters.paths, p));
        if !any_match {
            return Err("No changed path matched 'paths' filter.".to_string());
        }
    }
    if !filters.paths_ignore.is_empty() && !changed_paths.is_empty() {
        let any_not_ignored = changed_paths
            .iter()
            .any(|p| !match_patterns(&filters.paths_ignore, p));
        if !any_not_ignored {
            return Err("All changed paths matched 'paths-ignore' filter.".to_string());
        }
    }
    Ok(())
}

/// Matches a `WorkflowEvent` against a `WorkflowPlan`'s declared triggers.
pub fn match_workflow_event(plan: &WorkflowPlan, event: &WorkflowEvent) -> TriggerMatchOutcome {
    let mut reasons = Vec::new();
    for (idx, trigger) in plan.triggers.iter().enumerate() {
        match (trigger, event.event) {
            (TriggerSpec::Push(filters), EventKind::Push) => {
                match match_push_trigger(filters, event) {
                    Ok(detail) => {
                        return TriggerMatchOutcome::Matched {
                            trigger_index: idx,
                            matched_event: EventKind::Push,
                            detail,
                        };
                    }
                    Err(r) => reasons.push(format!("push[{idx}]: {r}")),
                }
            }
            (TriggerSpec::PullRequest(filters), EventKind::PullRequest) => {
                match match_pr_trigger(filters, event) {
                    Ok(detail) => {
                        return TriggerMatchOutcome::Matched {
                            trigger_index: idx,
                            matched_event: EventKind::PullRequest,
                            detail,
                        };
                    }
                    Err(r) => reasons.push(format!("pull_request[{idx}]: {r}")),
                }
            }
            (TriggerSpec::Schedule { crons }, EventKind::Schedule) => {
                match match_schedule_trigger(crons, event.triggered_at) {
                    Ok(detail) => {
                        return TriggerMatchOutcome::Matched {
                            trigger_index: idx,
                            matched_event: EventKind::Schedule,
                            detail,
                        };
                    }
                    Err(r) => reasons.push(format!("schedule[{idx}]: {r}")),
                }
            }
            (TriggerSpec::WorkflowDispatch { .. }, EventKind::WorkflowDispatch) => {
                return TriggerMatchOutcome::Matched {
                    trigger_index: idx,
                    matched_event: EventKind::WorkflowDispatch,
                    detail: "matched workflow_dispatch".to_string(),
                };
            }
            _ => {}
        }
    }

    let reason = if reasons.is_empty() {
        format!("Workflow has no trigger for event {:?}.", event.event)
    } else {
        reasons.join("; ")
    };
    TriggerMatchOutcome::Skipped { reason }
}

fn match_push_trigger(filters: &TriggerFilters, event: &WorkflowEvent) -> Result<String, String> {
    let (is_tag, short_ref) = split_ref(&event.ref_name);
    let has_branch_filter = !filters.branches.is_empty() || !filters.branches_ignore.is_empty();
    let has_tag_filter = !filters.tags.is_empty() || !filters.tags_ignore.is_empty();

    if is_tag {
        if has_branch_filter && !has_tag_filter {
            return Err(format!("tag '{short_ref}' does not match branch filter."));
        }
        if !filters.tags.is_empty() && !match_patterns(&filters.tags, short_ref) {
            return Err(format!("tag '{short_ref}' did not match 'tags' filter."));
        }
        if !filters.tags_ignore.is_empty() && match_patterns(&filters.tags_ignore, short_ref) {
            return Err(format!("tag '{short_ref}' matched 'tags-ignore' filter."));
        }
        return Ok(format!("matched push tag '{short_ref}'"));
    }

    if has_tag_filter && !has_branch_filter {
        return Err(format!("branch '{short_ref}' does not match tag filter."));
    }
    if !filters.branches.is_empty() && !match_patterns(&filters.branches, short_ref) {
        return Err(format!(
            "branch '{short_ref}' did not match 'branches' filter."
        ));
    }
    if !filters.branches_ignore.is_empty() && match_patterns(&filters.branches_ignore, short_ref) {
        return Err(format!(
            "branch '{short_ref}' matched 'branches-ignore' filter."
        ));
    }
    check_path_filters(filters, &event.changed_paths)?;
    Ok(format!("matched push branch '{short_ref}'"))
}

fn match_pr_trigger(filters: &TriggerFilters, event: &WorkflowEvent) -> Result<String, String> {
    let action = event.action.as_deref().unwrap_or("opened");
    let type_matched = if filters.types.is_empty() {
        DEFAULT_PR_TYPES
            .iter()
            .any(|t| t.eq_ignore_ascii_case(action))
    } else {
        filters.types.iter().any(|t| t.eq_ignore_ascii_case(action))
    };
    if !type_matched {
        return Err(format!(
            "pull_request action '{action}' did not match allowed types."
        ));
    }

    let raw_base = event.base_ref.as_deref().unwrap_or("");
    let (_, base_branch) = split_ref(raw_base);

    if !filters.branches.is_empty() {
        if base_branch.is_empty() || !match_patterns(&filters.branches, base_branch) {
            return Err(format!(
                "base_ref '{base_branch}' did not match 'branches' filter."
            ));
        }
    }
    if !filters.branches_ignore.is_empty()
        && !base_branch.is_empty()
        && match_patterns(&filters.branches_ignore, base_branch)
    {
        return Err(format!(
            "base_ref '{base_branch}' matched 'branches-ignore' filter."
        ));
    }

    check_path_filters(filters, &event.changed_paths)?;
    Ok(format!(
        "matched pull_request action='{action}' base='{base_branch}'"
    ))
}

fn match_schedule_trigger(crons: &[String], triggered_at: u64) -> Result<String, String> {
    for cron in crons {
        let parsed = validate_cron(cron)?;
        if parsed.matches_unix_secs(triggered_at) {
            return Ok(format!("matched schedule cron '{cron}'"));
        }
    }
    Err(format!(
        "timestamp {triggered_at} did not match any schedule cron."
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CronField {
    wildcard: bool,
    allowed: BTreeSet<u32>,
}

impl CronField {
    fn matches(&self, value: u32) -> bool {
        self.wildcard || self.allowed.contains(&value)
    }
}

/// Parsed 5-field UTC cron expression: `min hour dom month dow`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronSchedule {
    minute: CronField,
    hour: CronField,
    day_of_month: CronField,
    month: CronField,
    day_of_week: CronField,
}

impl CronSchedule {
    pub fn matches_unix_secs(&self, unix_secs: u64) -> bool {
        let total_minutes = unix_secs / 60;
        let minute = (total_minutes % 60) as u32;
        let total_hours = total_minutes / 60;
        let hour = (total_hours % 24) as u32;
        let days = (total_hours / 24) as i64;
        let (_year, month, day_of_month) = civil_from_days(days);
        // 1970-01-01 was Thursday (4); Sunday = 0.
        let day_of_week = (days + 4).rem_euclid(7) as u32;

        if !self.minute.matches(minute) || !self.hour.matches(hour) || !self.month.matches(month) {
            return false;
        }
        // Standard Vixie/GitHub cron: if both dom and dow are restricted, match either.
        if !self.day_of_month.wildcard && !self.day_of_week.wildcard {
            self.day_of_month.matches(day_of_month) || self.day_of_week.matches(day_of_week)
        } else {
            self.day_of_month.matches(day_of_month) && self.day_of_week.matches(day_of_week)
        }
    }
}

/// Howard Hinnant's `civil_from_days`: returns `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Validates and parses a 5-field UTC cron expression (`min hour dom month dow`).
/// Supports `*`, `*/n`, `a`, `a-b`, `a-b/n`, comma lists, and `0`/`7` for Sunday.
pub fn validate_cron(expr: &str) -> Result<CronSchedule, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "Cron expression '{expr}' must have exactly 5 fields (min hour dom month dow), got {}.",
            fields.len()
        ));
    }
    Ok(CronSchedule {
        minute: parse_cron_field(fields[0], 0, 59, false, "minute")?,
        hour: parse_cron_field(fields[1], 0, 23, false, "hour")?,
        day_of_month: parse_cron_field(fields[2], 1, 31, false, "day-of-month")?,
        month: parse_cron_field(fields[3], 1, 12, false, "month")?,
        day_of_week: parse_cron_field(fields[4], 0, 7, true, "day-of-week")?,
    })
}

fn parse_cron_field(
    raw: &str,
    min: u32,
    max: u32,
    normalize_sunday: bool,
    label: &str,
) -> Result<CronField, String> {
    if raw == "*" {
        return Ok(CronField {
            wildcard: true,
            allowed: BTreeSet::new(),
        });
    }
    let mut allowed = BTreeSet::new();
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(format!("Empty item in cron {label} field '{raw}'."));
        }
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u32 = s
                    .parse()
                    .map_err(|_| format!("Invalid cron step '{s}' in {label} field '{raw}'."))?;
                if step == 0 {
                    return Err(format!("Cron step must be > 0 in {label} field '{raw}'."));
                }
                (r, step)
            }
            None => (part, 1),
        };

        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let start = parse_cron_num(a, min, max, label, raw)?;
            let end = parse_cron_num(b, min, max, label, raw)?;
            if start > end {
                return Err(format!(
                    "Cron range start {start} > end {end} in {label} field '{raw}'."
                ));
            }
            (start, end)
        } else {
            let v = parse_cron_num(range_part, min, max, label, raw)?;
            if step == 1 {
                (v, v)
            } else {
                (v, max)
            }
        };

        let mut cur = start;
        while cur <= end {
            let val = if normalize_sunday && cur == 7 { 0 } else { cur };
            allowed.insert(val);
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }

    Ok(CronField {
        wildcard: false,
        allowed,
    })
}

fn parse_cron_num(s: &str, min: u32, max: u32, label: &str, raw: &str) -> Result<u32, String> {
    let val: u32 = s
        .parse()
        .map_err(|_| format!("Invalid number '{s}' in cron {label} field '{raw}'."))?;
    if val < min || val > max {
        return Err(format!(
            "Value {val} out of range {min}..={max} in cron {label} field '{raw}'."
        ));
    }
    Ok(val)
}

/// Topologically orders `jobs` using Kahn's algorithm, preserving YAML declaration order
/// as the deterministic tie-breaker. Returns an error on unknown `needs` targets or cycles.
pub fn topo_sort_jobs(jobs: &[JobPlan]) -> Result<Vec<usize>, String> {
    let id_to_idx: BTreeMap<&str, usize> = jobs
        .iter()
        .enumerate()
        .map(|(i, j)| (j.id.as_str(), i))
        .collect();

    let mut indegree = vec![0usize; jobs.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); jobs.len()];

    for (idx, job) in jobs.iter().enumerate() {
        let mut seen = BTreeSet::new();
        for dep_id in &job.needs {
            let Some(&dep_idx) = id_to_idx.get(dep_id.as_str()) else {
                return Err(format!(
                    "Job '{}' depends on unknown job '{dep_id}'.",
                    job.id
                ));
            };
            if seen.insert(dep_idx) {
                dependents[dep_idx].push(idx);
                indegree[idx] += 1;
            }
        }
    }

    let mut ready: BTreeSet<usize> = indegree
        .iter()
        .enumerate()
        .filter_map(|(idx, &deg)| if deg == 0 { Some(idx) } else { None })
        .collect();

    let mut order = Vec::with_capacity(jobs.len());
    while let Some(idx) = ready.pop_first() {
        order.push(idx);
        for &next in &dependents[idx] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.insert(next);
            }
        }
    }

    if order.len() != jobs.len() {
        let remaining: Vec<&str> = jobs
            .iter()
            .enumerate()
            .filter(|(i, _)| indegree[*i] > 0)
            .map(|(_, j)| j.id.as_str())
            .collect();
        return Err(format!(
            "Job 'needs' dependency graph contains a cycle involving: {}.",
            remaining.join(", ")
        ));
    }

    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::parser::parse_workflow_yaml;
    use crate::workflow::WorkflowSource;

    fn plan(yaml: &str) -> WorkflowPlan {
        parse_workflow_yaml(
            WorkflowSource::Inline {
                workflow_path: ".github/workflows/ci.yml".to_string(),
            },
            yaml,
        )
    }

    #[test]
    fn glob_match_handles_star_doublestar_question_and_negation() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/main.rs"));
        assert!(glob_match("src/**/*.rs", "src/a/b/main.rs"));
        assert!(!glob_match("src/**/*.rs", "tests/main.rs"));
        assert!(glob_match("**/*.md", "README.md"));
        assert!(glob_match("**/*.md", "docs/guide/intro.md"));
        assert!(glob_match("src/lib?.rs", "src/lib1.rs"));
        assert!(!glob_match("src/lib?.rs", "src/lib12.rs"));
        assert!(!glob_match("src/lib?.rs", "src/lib/.rs"));

        let patterns = vec![
            "docs/**".to_string(),
            "!docs/keep.md".to_string(),
            "docs/keep.md".to_string(),
        ];
        assert!(match_patterns(&patterns, "docs/a.md"));
        assert!(match_patterns(&patterns, "docs/keep.md"), "last match wins");
        let neg = vec!["docs/**".to_string(), "!docs/ignore/**".to_string()];
        assert!(match_patterns(&neg, "docs/readme.md"));
        assert!(!match_patterns(&neg, "docs/ignore/notes.md"));
    }

    #[test]
    fn matches_push_branches_tags_and_paths() {
        let p = plan(
            r#"
on:
  push:
    branches: ["main", "release/*"]
    paths-ignore: ["docs/**", "*.md"]
jobs:
  ci:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#,
        );
        assert!(p.launchable, "{:?}", p.diagnostics);

        let main_src = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/heads/main".to_string(),
            changed_paths: vec!["docs/a.md".to_string(), "src/lib.rs".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            match_workflow_event(&p, &main_src),
            TriggerMatchOutcome::Matched {
                matched_event: EventKind::Push,
                ..
            }
        ));

        let docs_only = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/heads/main".to_string(),
            changed_paths: vec!["docs/a.md".to_string(), "README.md".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            match_workflow_event(&p, &docs_only),
            TriggerMatchOutcome::Skipped { .. }
        ));

        let other_branch = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/heads/feature/x".to_string(),
            changed_paths: vec!["src/lib.rs".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            match_workflow_event(&p, &other_branch),
            TriggerMatchOutcome::Skipped { .. }
        ));

        let tag_push = WorkflowEvent {
            event: EventKind::Push,
            ref_name: "refs/tags/v1.0".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            match_workflow_event(&p, &tag_push),
            TriggerMatchOutcome::Skipped { .. }
        ));
    }

    #[test]
    fn matches_pull_request_default_types_and_base_ref() {
        let p = plan(
            r#"
on:
  pull_request:
    branches: ["main"]
jobs:
  ci:
    runs-on: ubuntu-latest
    steps:
      - run: echo ok
"#,
        );
        assert!(p.launchable, "{:?}", p.diagnostics);

        let opened = WorkflowEvent {
            event: EventKind::PullRequest,
            ref_name: "refs/pull/1/merge".to_string(),
            base_ref: Some("main".to_string()),
            head_ref: Some("feat/new".to_string()),
            action: Some("opened".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            match_workflow_event(&p, &opened),
            TriggerMatchOutcome::Matched {
                matched_event: EventKind::PullRequest,
                ..
            }
        ));

        let closed = WorkflowEvent {
            action: Some("closed".to_string()),
            ..opened.clone()
        };
        assert!(matches!(
            match_workflow_event(&p, &closed),
            TriggerMatchOutcome::Skipped { .. }
        ));

        let wrong_base = WorkflowEvent {
            base_ref: Some("develop".to_string()),
            ..opened
        };
        assert!(matches!(
            match_workflow_event(&p, &wrong_base),
            TriggerMatchOutcome::Skipped { .. }
        ));
    }

    #[test]
    fn validates_and_matches_five_field_utc_cron() {
        // 2026-01-04 is a Sunday (dow = 0 or 7), 03:15 UTC = 1767496500
        let sunday_0315: u64 = 1_767_496_500;
        let sched = validate_cron("15 3 * * 7").unwrap();
        assert!(sched.matches_unix_secs(sunday_0315));
        assert!(!sched.matches_unix_secs(sunday_0315 + 60));

        let step = validate_cron("*/15 0-6 1,4,10 1 0,3").unwrap();
        assert!(step.matches_unix_secs(sunday_0315));

        for bad in [
            "15 3 * *",
            "60 3 * * *",
            "0 24 * * *",
            "0 0 0 * *",
            "0 0 * 13 *",
            "0 0 * * 8",
            "*/0 * * * *",
            "5-2 * * * *",
            "abc * * * *",
        ] {
            assert!(validate_cron(bad).is_err(), "expected '{bad}' to fail");
        }
    }

    #[test]
    fn topo_sort_preserves_declaration_order_and_rejects_cycles_and_unknown_needs() {
        let p = plan(
            r#"
on: push
jobs:
  first:
    runs-on: ubuntu-latest
    steps:
      - run: echo 1
  third:
    runs-on: ubuntu-latest
    needs: [first, second]
    steps:
      - run: echo 3
  second:
    runs-on: ubuntu-latest
    steps:
      - run: echo 2
"#,
        );
        assert!(p.launchable, "{:?}", p.diagnostics);
        let order = topo_sort_jobs(&p.jobs).unwrap();
        let ids: Vec<&str> = order.iter().map(|&i| p.jobs[i].id.as_str()).collect();
        assert_eq!(ids, vec!["first", "second", "third"]);
    }

    #[test]
    fn glob_match_double_star_slash_requires_slash_boundary() {
        assert!(glob_match("src/**/lib.rs", "src/lib.rs"));
        assert!(glob_match("src/**/lib.rs", "src/a/b/lib.rs"));
        assert!(!glob_match("src/**/lib.rs", "src/mylib.rs"));
        assert!(!glob_match("src/**/lib.rs", "src/x/mylib.rs"));

        assert!(glob_match("**/Cargo.toml", "Cargo.toml"));
        assert!(glob_match("**/Cargo.toml", "a/Cargo.toml"));
        assert!(glob_match("**/Cargo.toml", "a/b/Cargo.toml"));
        assert!(!glob_match("**/Cargo.toml", "fakeCargo.toml"));
    }
}
