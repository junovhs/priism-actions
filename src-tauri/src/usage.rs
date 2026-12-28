//! A read-only review of GitHub Actions usage. Every GitHub request here is a GET.
//!
//! Flags describe patterns with evidence. A busy workflow is never flagged for being busy.
use crate::workflow::parity::{is_github_lifecycle_step, parse_rfc3339_ms};
use crate::{github, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

const DAY_MS: u64 = 86_400_000;
/// GitHub returns at most this many results for a filtered run list.
const FILTER_CAP: u64 = 1000;
const MIN_REPEATS: usize = 3;
const MAX_EVIDENCE: usize = 5;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Commit {
    pub tree_id: String,
    pub message: String,
    pub timestamp: String,
    pub author: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RunInfo {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub event: String,
    pub conclusion: Option<String>,
    pub head_sha: String,
    pub created_at: String,
    pub updated_at: String,
    pub html_url: String,
    pub commit: Commit,
    /// `None` means the jobs were not looked up, so compute time is unknown.
    pub jobs: Option<Vec<JobInfo>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobInfo {
    pub name: String,
    pub labels: Vec<String>,
    pub runner_group_name: Option<String>,
    pub runner_name: Option<String>,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub conclusion: Option<String>,
    pub steps: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoHistory {
    pub name: String,
    pub runs: Vec<RunInfo>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    pub days: u64,
    pub repos: Vec<RepoHistory>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub runs: usize,
    pub failed: usize,
    pub triggers: BTreeMap<String, usize>,
    pub hosted_seconds: u64,
    pub self_hosted_seconds: u64,
    pub unknown_runner_seconds: u64,
    /// Runs counted in the seconds above. Lower than `runs` when some were not looked up.
    pub measured_runs: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct WorkflowUsage {
    pub name: String,
    pub path: String,
    pub usage: Usage,
}

#[derive(Clone, Debug, Serialize)]
pub struct RepoUsage {
    pub name: String,
    pub usage: Usage,
    pub workflows: Vec<WorkflowUsage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pattern {
    GeneratedCommitChain,
    SameFilesAgain,
    ScheduleWithoutChanges,
    OverlappingWorkflows,
    MostlyFailing,
}

#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
    pub url: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Flag {
    pub pattern: Pattern,
    pub repo: String,
    pub workflows: Vec<String>,
    pub runs: usize,
    pub measured_seconds: u64,
    pub what: String,
    pub review: String,
    pub evidence: Vec<Evidence>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub days: u64,
    pub total: Usage,
    pub repos: Vec<RepoUsage>,
    pub flags: Vec<Flag>,
    pub unavailable: BTreeMap<String, String>,
    pub note: &'static str,
}

const NOTE: &str = "Times are measured from job start and finish. They are not billed minutes: GitHub rounds up, weights by machine type and does not charge public repositories for standard runners. Flags are worth a look, not proof of waste. Nothing was changed.";

enum Runner {
    Hosted,
    SelfHosted,
    Unknown,
}

fn runner(job: &JobInfo) -> Runner {
    let group = job.runner_group_name.as_deref().unwrap_or("");
    if job
        .labels
        .iter()
        .any(|l| l.eq_ignore_ascii_case("self-hosted"))
        || group == "Default"
    {
        Runner::SelfHosted
    } else if group == "GitHub Actions" {
        Runner::Hosted
    } else {
        Runner::Unknown
    }
}

fn job_ms(job: &JobInfo) -> u64 {
    let at = |t: &Option<String>| t.as_deref().and_then(parse_rfc3339_ms);
    match (at(&job.started_at), at(&job.completed_at)) {
        // GitHub also gives start and finish times to jobs that only ever waited for a machine.
        _ if job.runner_name.as_deref().unwrap_or("").is_empty() => 0,
        (Some(start), Some(end)) => end.saturating_sub(start),
        _ => 0,
    }
}

fn usage(runs: &[&RunInfo]) -> Usage {
    let mut out = Usage {
        runs: runs.len(),
        ..Usage::default()
    };
    let (mut hosted, mut own, mut unknown) = (0, 0, 0);
    for run in runs {
        *out.triggers.entry(run.event.clone()).or_default() += 1;
        out.failed += usize::from(failed(run));
        let Some(jobs) = &run.jobs else { continue };
        out.measured_runs += 1;
        for job in jobs {
            match runner(job) {
                Runner::Hosted => hosted += job_ms(job),
                Runner::SelfHosted => own += job_ms(job),
                Runner::Unknown => unknown += job_ms(job),
            }
        }
    }
    out.hosted_seconds = hosted / 1000;
    out.self_hosted_seconds = own / 1000;
    out.unknown_runner_seconds = unknown / 1000;
    out
}

fn failed(run: &RunInfo) -> bool {
    matches!(
        run.conclusion.as_deref(),
        Some("failure" | "timed_out" | "startup_failure")
    )
}

fn succeeded(run: &RunInfo) -> bool {
    run.conclusion.as_deref() == Some("success")
}

fn title(run: &RunInfo) -> &str {
    run.commit.message.lines().next().unwrap_or("")
}

/// "Update tiles 41 (a1b2c3d)" and "Update tiles 42 (e4f5a6b)" are the same message.
fn message_shape(run: &RunInfo) -> String {
    title(run)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !w.bytes().any(|b| b.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn is_bot(author: &str) -> bool {
    let author = author.to_lowercase();
    author.contains("[bot]") || author == "github-actions" || author == "github actions"
}

pub fn analyze(history: &History) -> Report {
    let mut repos = Vec::new();
    let mut flags = Vec::new();
    let mut unavailable = BTreeMap::new();
    for repo in &history.repos {
        if let Some(error) = &repo.error {
            unavailable.insert(repo.name.clone(), error.clone());
        }
        if repo.runs.is_empty() {
            continue;
        }
        let mut runs: Vec<&RunInfo> = repo.runs.iter().collect();
        runs.sort_by(|a, b| (&a.created_at, a.id).cmp(&(&b.created_at, b.id)));
        let mut by_workflow: BTreeMap<&str, Vec<&RunInfo>> = BTreeMap::new();
        for run in &runs {
            by_workflow.entry(&run.path).or_default().push(run);
        }
        let mut workflows: Vec<_> = by_workflow
            .iter()
            .map(|(path, runs)| WorkflowUsage {
                // The newest name, in case the workflow was renamed.
                name: runs.last().map(|r| r.name.clone()).unwrap_or_default(),
                path: (*path).to_owned(),
                usage: usage(runs),
            })
            .collect();
        workflows.sort_by_key(|w| std::cmp::Reverse(w.usage.runs));
        generated_commit_chains(&repo.name, &runs, &mut flags);
        for runs in by_workflow.values() {
            same_files_again(&repo.name, runs, &mut flags);
            mostly_failing(&repo.name, runs, &mut flags);
        }
        overlapping_workflows(&repo.name, &runs, &mut flags);
        repos.push(RepoUsage {
            name: repo.name.clone(),
            usage: usage(&runs),
            workflows,
        });
    }
    repos.sort_by_key(|r| std::cmp::Reverse(r.usage.runs));
    flags.sort_by_key(|f| std::cmp::Reverse((f.measured_seconds, f.runs)));
    let all: Vec<&RunInfo> = history.repos.iter().flat_map(|r| &r.runs).collect();
    Report {
        days: history.days,
        total: usage(&all),
        repos,
        flags,
        unavailable,
        note: NOTE,
    }
}

fn push_flag(
    flags: &mut Vec<Flag>,
    pattern: Pattern,
    repo: &str,
    workflows: Vec<String>,
    runs: &[&RunInfo],
    what: String,
    review: &str,
    detail: impl Fn(&RunInfo) -> String,
) {
    let time = usage(runs);
    flags.push(Flag {
        pattern,
        repo: repo.to_owned(),
        workflows,
        runs: runs.len(),
        measured_seconds: time.hosted_seconds
            + time.self_hosted_seconds
            + time.unknown_runner_seconds,
        what,
        review: review.to_owned(),
        evidence: runs
            .iter()
            .rev()
            .take(MAX_EVIDENCE)
            .map(|r| Evidence {
                url: r.html_url.clone(),
                detail: detail(r),
            })
            .collect(),
    });
}

/// One workflow commits generated files, and that commit starts another run.
///
/// People also commit while CI is running, so timing alone proves nothing. The commit must
/// come from a bot, or from someone other than the author of the commit being built with a
/// message that repeats and nearly always lands during that workflow.
fn generated_commit_chains(repo: &str, runs: &[&RunInfo], flags: &mut Vec<Flag>) {
    let mut messages: BTreeMap<(&str, String), usize> = BTreeMap::new();
    for run in runs {
        *messages.entry((&run.path, message_shape(run))).or_default() += 1;
    }
    let spans: Vec<(u64, u64)> = runs
        .iter()
        .map(|r| {
            let at = |t: &str| parse_rfc3339_ms(t).unwrap_or(0);
            (at(&r.created_at), at(&r.updated_at))
        })
        .collect();
    let mut chains: BTreeMap<(&str, &str, String), Vec<&RunInfo>> = BTreeMap::new();
    for (i, run) in runs.iter().enumerate() {
        let Some(committed) = parse_rfc3339_ms(&run.commit.timestamp) else {
            continue;
        };
        // Started by the commit itself, not by a later re-run or schedule.
        if !matches!(run.event.as_str(), "push" | "dynamic")
            || spans[i].0.saturating_sub(committed) > 10 * 60_000
        {
            continue;
        }
        let bot = is_bot(&run.commit.author);
        let mut producers = BTreeSet::new();
        for (j, producer) in runs.iter().enumerate() {
            if producer.head_sha != run.head_sha
                && (spans[j].0..=spans[j].1).contains(&committed)
                && (bot || producer.commit.author != run.commit.author)
            {
                producers.insert(producer.path.as_str());
            }
        }
        for producer in producers {
            chains
                .entry((producer, &run.path, message_shape(run)))
                .or_default()
                .push(run);
        }
    }
    for ((producer, consumer, shape), chained) in chains {
        let total = messages[&(consumer, shape)];
        let bots = chained.iter().filter(|r| is_bot(&r.commit.author)).count();
        if chained.len() < MIN_REPEATS || chained.len() * 5 < total * 4 {
            continue;
        }
        let name = |path: &str| {
            runs.iter()
                .rev()
                .find(|r| r.path == path)
                .map(|r| r.name.clone())
                .unwrap_or_default()
        };
        let (from, to) = (name(producer), name(consumer));
        let who = if bots == chained.len() {
            "a bot"
        } else {
            "the same automated author"
        };
        push_flag(
            flags,
            Pattern::GeneratedCommitChain,
            repo,
            vec![from.clone(), to.clone()],
            &chained,
            format!(
                "{} runs of {to} were started by commits {who} made while {from} was running.",
                chained.len()
            ),
            "Check whether those commits need this workflow. A paths-ignore filter, or building and deploying in one workflow, would avoid the extra runs.",
            |r| format!("Commit \"{}\" by {}", title(r), r.commit.author),
        );
    }
}

/// The same workflow ran again on files it had already passed.
fn same_files_again(repo: &str, runs: &[&RunInfo], flags: &mut Vec<Flag>) {
    let mut passed: BTreeMap<&str, &RunInfo> = BTreeMap::new();
    let mut repeats: Vec<&RunInfo> = Vec::new();
    let mut scheduled: Vec<&RunInfo> = Vec::new();
    for run in runs {
        let tree = run.commit.tree_id.as_str();
        if tree.is_empty() {
            continue;
        }
        if let Some(earlier) = passed.get(tree) {
            if run.event == "schedule" {
                scheduled.push(run);
            } else if run.event != "workflow_dispatch" && earlier.updated_at <= run.created_at {
                repeats.push(run);
            }
        }
        if succeeded(run) {
            passed.insert(tree, run);
        }
    }
    let name = runs.last().map(|r| r.name.clone()).unwrap_or_default();
    if repeats.len() >= MIN_REPEATS {
        push_flag(
            flags,
            Pattern::SameFilesAgain,
            repo,
            vec![name.clone()],
            &repeats,
            format!(
                "{} runs of {name} checked files it had already passed.",
                repeats.len()
            ),
            "Look at overlapping triggers, such as push and pull_request on the same branch.",
            |r| {
                format!(
                    "{} on {} has the same files as an earlier passing run",
                    r.event,
                    short(&r.head_sha)
                )
            },
        );
    }
    if scheduled.len() > MIN_REPEATS {
        push_flag(
            flags,
            Pattern::ScheduleWithoutChanges,
            repo,
            vec![name.clone()],
            &scheduled,
            format!("{} scheduled runs of {name} had no new files since it last passed.", scheduled.len()),
            "Fine if it checks something outside the repository. Otherwise consider a longer interval.",
            |r| format!("Scheduled on {}", short(&r.head_sha)),
        );
    }
}

/// Two workflows ran the same steps for the same commit.
fn overlapping_workflows(repo: &str, runs: &[&RunInfo], flags: &mut Vec<Flag>) {
    let mut by_commit: BTreeMap<(&str, Vec<&str>), Vec<&RunInfo>> = BTreeMap::new();
    for run in runs {
        let mut seen = BTreeSet::new();
        for job in run.jobs.iter().flatten() {
            let steps: Vec<&str> = job
                .steps
                .iter()
                .map(String::as_str)
                .filter(|s| !is_github_lifecycle_step(s))
                .collect();
            // One shared step is usually just checkout.
            if steps.len() > 1 && seen.insert(steps.clone()) {
                by_commit
                    .entry((&run.head_sha, steps))
                    .or_default()
                    .push(run);
            }
        }
    }
    let mut pairs: BTreeMap<(&str, &str), BTreeMap<&str, &RunInfo>> = BTreeMap::new();
    for ((sha, _), group) in &by_commit {
        for (i, a) in group.iter().enumerate() {
            for b in &group[i + 1..] {
                if a.path != b.path {
                    let key = if a.path < b.path {
                        (&*a.path, &*b.path)
                    } else {
                        (&*b.path, &*a.path)
                    };
                    pairs.entry(key).or_default().insert(sha, b);
                }
            }
        }
    }
    for ((a, b), commits) in pairs {
        if commits.len() < MIN_REPEATS {
            continue;
        }
        let name = |path: &str| {
            runs.iter()
                .rev()
                .find(|r| r.path == path)
                .map(|r| r.name.clone())
                .unwrap_or_default()
        };
        let mut hits: Vec<&RunInfo> = commits.into_values().collect();
        hits.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        push_flag(
            flags,
            Pattern::OverlappingWorkflows,
            repo,
            vec![name(a), name(b)],
            &hits,
            format!(
                "{} and {} ran a job with identical steps on {} commits.",
                name(a),
                name(b),
                hits.len()
            ),
            "Check whether both workflows still need that job.",
            |r| format!("Both ran on {}", short(&r.head_sha)),
        );
    }
}

/// Mostly red for a while: people have probably stopped reading the result.
fn mostly_failing(repo: &str, runs: &[&RunInfo], flags: &mut Vec<Flag>) {
    let done: Vec<&RunInfo> = runs
        .iter()
        .copied()
        .filter(|r| failed(r) || succeeded(r))
        .collect();
    let bad: Vec<&RunInfo> = done.iter().copied().filter(|r| failed(r)).collect();
    if done.len() < 10 || bad.len() * 5 < done.len() * 4 || !done.last().is_some_and(|r| failed(r))
    {
        return;
    }
    let name = runs.last().map(|r| r.name.clone()).unwrap_or_default();
    push_flag(
        flags,
        Pattern::MostlyFailing,
        repo,
        vec![name.clone()],
        &bad,
        format!(
            "{name} failed {} of its last {} runs, including the latest.",
            bad.len(),
            done.len()
        ),
        "Fix it, or pause it until someone can. A check that is always red hides new problems.",
        |r| format!("Failed on {}", short(&r.head_sha)),
    );
}

fn short(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

const RUN_FILTER: &str = "{total: .total_count, runs: [.workflow_runs[] | {id, name: (.name // \"\"), path: (.path // \"\"), event, conclusion, head_sha, created_at, updated_at, html_url, commit: {tree_id: (.head_commit.tree_id // \"\"), message: ((.head_commit.message // \"\") | split(\"\\n\")[0]), timestamp: (.head_commit.timestamp // \"\"), author: (.head_commit.author.name // \"\")}}]}";
const JOB_FILTER: &str = "[.jobs[] | {name, labels, runner_group_name, runner_name, started_at, completed_at, conclusion, steps: [.steps[]?.name]}]";

#[derive(Deserialize)]
struct Page {
    total: u64,
    runs: Vec<RunInfo>,
}

fn get<T: serde::de::DeserializeOwned>(path: &str, filter: &str) -> Result<T> {
    let bytes = github::api(&["--method", "GET", path, "--jq", filter], 60)?;
    serde_json::from_slice(&bytes).map_err(|e| format!("Unexpected GitHub response. {e}"))
}

fn iso(ms: u64) -> String {
    let days = (ms / DAY_MS) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let year = yoe + era * 400 + i64::from(month <= 2);
    let s = ms / 1000 % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// Splits the time range whenever GitHub would cut the list short.
fn fetch_runs(repo: &str, from: u64, to: u64, out: &mut BTreeMap<u64, RunInfo>) -> Result<()> {
    let page = |n: u64| -> Result<Page> {
        get(
            &format!(
                "repos/{repo}/actions/runs?per_page=100&page={n}&created={}..{}",
                iso(from),
                iso(to)
            ),
            RUN_FILTER,
        )
    };
    let first = page(1)?;
    if first.total > FILTER_CAP && to - from > 60_000 {
        let middle = from + (to - from) / 2;
        fetch_runs(repo, from, middle, out)?;
        return fetch_runs(repo, middle, to, out);
    }
    let pages = first.total.min(FILTER_CAP).div_ceil(100);
    out.extend(first.runs.into_iter().map(|r| (r.id, r)));
    for n in 2..=pages {
        out.extend(page(n)?.runs.into_iter().map(|r| (r.id, r)));
    }
    Ok(())
}

fn parallel<T: Send>(items: Vec<T>, work: impl Fn(T) + Sync) {
    let queue = Mutex::new(items);
    std::thread::scope(|s| {
        for _ in 0..16 {
            s.spawn(|| loop {
                let Some(item) = queue.lock().unwrap().pop() else {
                    return;
                };
                work(item);
            });
        }
    });
}

pub fn fetch(scope: &str, days: u64, progress: impl Fn(String) + Sync) -> Result<History> {
    let names = crate::runner::project_names(scope)?;
    let to = crate::runner::now() * 1000;
    let from = to - days * DAY_MS;
    progress(format!(
        "Reading run history for {} repositories…",
        names.len()
    ));
    let repos = Mutex::new(Vec::new());
    parallel(names, |name| {
        let mut runs = BTreeMap::new();
        let error = fetch_runs(&name, from, to, &mut runs).err();
        repos.lock().unwrap().push(RepoHistory {
            name,
            runs: runs.into_values().collect(),
            error,
        });
    });
    let mut repos = repos.into_inner().unwrap();
    repos.sort_by(|a, b| a.name.cmp(&b.name));

    // Job times need one request per run. Leave half the hourly allowance for everything else.
    let remaining: u64 = get("rate_limit", ".resources.core.remaining")?;
    let mut wanted: Vec<(usize, usize)> = repos
        .iter()
        .enumerate()
        .flat_map(|(r, repo)| (0..repo.runs.len()).map(move |i| (r, i)))
        .collect();
    wanted.sort_by(|a, b| {
        let at = |(r, i): &(usize, usize)| &repos[*r].runs[*i].created_at;
        at(b).cmp(at(a))
    });
    wanted.truncate((remaining / 2) as usize);
    let total = wanted.len();
    let (done, jobs) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    // Workers take from the end, so the newest runs go last in the list.
    wanted.reverse();
    parallel(wanted, |(r, i)| {
        let path = format!(
            "repos/{}/actions/runs/{}/jobs?filter=all&per_page=100",
            repos[r].name, repos[r].runs[i].id
        );
        if let Ok(found) = get::<Vec<JobInfo>>(&path, JOB_FILTER) {
            jobs.lock().unwrap().push((r, i, found));
        }
        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
        if n % 100 == 0 || n == total {
            progress(format!("Measured {n} of {total} runs…"));
        }
    });
    for (r, i, found) in jobs.into_inner().unwrap() {
        repos[r].runs[i].jobs = Some(found);
    }
    Ok(History { days, repos })
}

fn time(seconds: u64) -> String {
    match seconds {
        0 => "0".into(),
        1..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

fn usage_line(u: &Usage) -> String {
    let triggers: Vec<String> = u.triggers.iter().map(|(k, v)| format!("{k} {v}")).collect();
    let mut line = format!(
        "{} runs, {} failed · hosted {} · self-hosted {}",
        u.runs,
        u.failed,
        time(u.hosted_seconds),
        time(u.self_hosted_seconds)
    );
    if u.unknown_runner_seconds > 0 {
        line += &format!(" · unknown runner {}", time(u.unknown_runner_seconds));
    }
    if u.measured_runs < u.runs {
        line += &format!(" (measured {} of {} runs)", u.measured_runs, u.runs);
    }
    line + " · " + &triggers.join(", ")
}

pub fn format_text(report: &Report) -> String {
    let mut out = format!(
        "GitHub Actions, last {} days\n{}\n",
        report.days,
        usage_line(&report.total)
    );
    out += &format!("\nWorth a look ({})\n", report.flags.len());
    for flag in &report.flags {
        out += &format!(
            "\n* {}\n  {} · {} of measured time\n  {}\n",
            flag.repo,
            flag.what,
            time(flag.measured_seconds),
            flag.review
        );
        for e in &flag.evidence {
            out += &format!("    {}  {}\n", e.url, e.detail);
        }
    }
    out += "\nBy repository\n";
    for repo in &report.repos {
        out += &format!("\n{}\n  {}\n", repo.name, usage_line(&repo.usage));
        for w in &repo.workflows {
            out += &format!("  - {}: {}\n", w.name, usage_line(&w.usage));
        }
    }
    for (repo, error) in &report.unavailable {
        out += &format!("\n{repo}: incomplete. {error}\n");
    }
    out + "\n" + report.note + "\n"
}

pub fn run_cli(args: &[String]) -> i32 {
    const USAGE: &str = "Usage: priism-actions --usage-review <OWNER|OWNER/REPO> [--days N] [--json]\n       priism-actions --usage-review --recorded <HISTORY_JSON> [--json]";
    let (mut scope, mut recorded, mut days, mut json) = (None, None, 30, false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--days" => match args.next().and_then(|v| v.parse().ok()) {
                Some(n @ 1..=90) => days = n,
                _ => {
                    eprintln!("--days takes 1 to 90.");
                    return 1;
                }
            },
            "--recorded" => recorded = args.next(),
            name if !name.starts_with('-') && scope.is_none() => scope = Some(name.to_owned()),
            _ => {
                eprintln!("{USAGE}");
                return 1;
            }
        }
    }
    let history = match (scope, recorded) {
        (Some(scope), None) => fetch(&scope, days, |m| eprintln!("{m}")),
        (None, Some(path)) => std::fs::read(path)
            .map_err(|e| format!("Cannot read {path}: {e}"))
            .and_then(|b| {
                serde_json::from_slice(&b).map_err(|e| format!("Cannot read {path}: {e}"))
            }),
        _ => Err(USAGE.into()),
    };
    match history {
        Ok(history) => {
            let report = analyze(&history);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).expect("report is plain data")
                );
            } else {
                print!("{}", format_text(&report));
            }
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

#[tauri::command]
pub async fn usage_review(scope: String) -> Result<Report> {
    tauri::async_runtime::spawn_blocking(move || Ok(analyze(&fetch(&scope, 30, |_| ())?)))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3_600_000;
    const START: u64 = 1_796_000_000_000;

    fn run(id: u64, name: &str, sha: &str, author: &str, message: &str, at: u64) -> RunInfo {
        RunInfo {
            id,
            name: name.into(),
            path: format!(".github/workflows/{name}.yml"),
            event: "push".into(),
            conclusion: Some("success".into()),
            head_sha: sha.into(),
            created_at: iso(at + 5_000),
            updated_at: iso(at + 5_000 + 10 * 60_000),
            html_url: format!("https://github.com/o/r/actions/runs/{id}"),
            commit: Commit {
                tree_id: format!("tree-{sha}"),
                message: message.into(),
                timestamp: iso(at),
                author: author.into(),
            },
            jobs: Some(vec![JobInfo {
                name: "job".into(),
                labels: vec!["ubuntu-latest".into()],
                runner_group_name: Some("GitHub Actions".into()),
                runner_name: Some("GitHub Actions 1".into()),
                started_at: Some(iso(at + 10_000)),
                completed_at: Some(iso(at + 70_000)),
                conclusion: Some("success".into()),
                steps: vec![
                    "Set up job".into(),
                    format!("Run {name}"),
                    format!("Check {name}"),
                ],
            }]),
        }
    }

    fn report(runs: Vec<RunInfo>) -> Report {
        analyze(&History {
            days: 30,
            repos: vec![RepoHistory {
                name: "o/r".into(),
                runs,
                error: None,
            }],
        })
    }

    /// The point of the feature: find the automated chain, leave the busy project alone.
    #[test]
    fn flags_a_generated_deploy_chain_but_not_a_busy_workflow() {
        let mut runs = Vec::new();
        for i in 0..6 {
            let at = START + i * HOUR;
            runs.push(run(
                i,
                "build",
                &format!("src{i}"),
                "dev",
                &format!("Work on part {i}"),
                at,
            ));
            runs.push(run(
                100 + i,
                "deploy",
                &format!("gen{i}"),
                "github-actions[bot]",
                &format!("Update assets {i}"),
                at + 4 * 60_000,
            ));
        }
        // A person committing every five minutes while ten-minute checks overlap.
        for i in 0..200 {
            let at = START + 100 * HOUR + i * 5 * 60_000;
            runs.push(run(
                1000 + i,
                "busy",
                &format!("dev{i}"),
                "dev",
                "updates",
                at,
            ));
        }
        let report = report(runs);
        assert_eq!(report.flags.len(), 1, "{:#?}", report.flags);
        let flag = &report.flags[0];
        assert_eq!(flag.pattern, Pattern::GeneratedCommitChain);
        assert_eq!(flag.workflows, ["build", "deploy"]);
        assert_eq!((flag.runs, flag.measured_seconds), (6, 6 * 60));
        assert!(flag.evidence[0].url.ends_with("/105"));
        assert_eq!(
            (report.total.runs, report.total.hosted_seconds),
            (212, 212 * 60)
        );
    }

    #[test]
    fn keeps_hosted_self_hosted_and_unmeasured_time_apart() {
        let mut own = run(1, "ci", "a", "dev", "one", START);
        let job = &mut own.jobs.as_mut().unwrap()[0];
        job.labels = vec!["self-hosted".into(), "Linux".into()];
        job.runner_group_name = Some("Default".into());
        let mut waited = run(2, "ci", "b", "dev", "two", START + HOUR);
        // Cancelled after 15 minutes in the queue. No machine ever picked it up.
        waited.jobs.as_mut().unwrap()[0].runner_name = Some("".into());
        let mut unmeasured = run(3, "ci", "c", "dev", "three", START + 2 * HOUR);
        unmeasured.jobs = None;
        let total = report(vec![
            own,
            waited,
            unmeasured,
            run(4, "ci", "d", "dev", "four", START),
        ])
        .total;
        assert_eq!((total.hosted_seconds, total.self_hosted_seconds), (60, 60));
        assert_eq!((total.runs, total.measured_runs), (4, 3));
    }

    #[test]
    fn flags_repeated_overlapping_and_always_failing_work() {
        let mut runs = Vec::new();
        for i in 0..12 {
            let sha = format!("s{i}");
            let at = START + i * HOUR;
            // push, then pull_request on the same files after the first run finished.
            runs.push(run(
                i,
                "test",
                &sha,
                "dev",
                &format!("Change {i} thing"),
                at,
            ));
            let mut again = run(100 + i, "test", &sha, "dev", "x", at + 20 * 60_000);
            again.event = "pull_request".into();
            runs.push(again);
            // A second workflow with identical steps, which always fails.
            let mut copy = run(200 + i, "test", &sha, "dev", "x", at);
            copy.path = ".github/workflows/copy.yml".into();
            copy.name = "copy".into();
            copy.conclusion = Some("failure".into());
            runs.push(copy);
        }
        let mut found: Vec<_> = report(runs)
            .flags
            .iter()
            .map(|f| (f.pattern, f.runs))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                (Pattern::SameFilesAgain, 12),
                (Pattern::OverlappingWorkflows, 12),
                (Pattern::MostlyFailing, 12),
            ]
        );
    }
}
