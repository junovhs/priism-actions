import { useState, useEffect, useRef } from "react";
import { createRoot } from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import {
  Cpu,
  Triangle,
  Play,
  Pause,
  RefreshCw,
  Search,
  Terminal,
  ChevronDown,
  Monitor,
  Check,
  AlertCircle,
} from "lucide-react";
import { trackSheen, stagger } from "./motion";
import { Presence } from "./Presence";
import { UsageReview } from "./UsageReview";
import { LiveProgress } from "./LiveProgress";
import { MigrationPanel } from "./MigrationPanel";
import type {
  PreflightReport,
  Preview,
  Repo,
  Run,
  Selection,
  Status,
  Trust,
  WorkflowSummary,
} from "./types";
import "./styles.css";
function stageSummary({ stage, passed, workflow }: Run) {
  const outcome = passed ? "passed" : "failed";
  switch (stage) {
    case "skipped":
      return "Skipped · No stages ran";
    case "cancelled":
      return "Cancelled before launch";
    case "source":
      return `Source checks ${outcome} · Tests, build and deployment not run`;
    case "tests":
      return passed
        ? "Tests passed · Build and deployment not run"
        : "Tests failed · Build and deployment blocked";
    case "script":
      return `Project script ${outcome} · Individual stages unknown`;
    case "workflow": {
      if (!workflow) return `Workflow ${outcome}`;
      const jobsPassed = workflow.jobs.filter((j) => j.status === "passed").length;
      const stepsSkipped = workflow.jobs.reduce(
        (sum, j) => sum + j.steps.filter((s) => s.status === "skipped").length,
        0,
      );
      const skippedText = stepsSkipped > 0 ? ` · ${stepsSkipped} skipped` : "";
      const runnerText = workflow.failure_kind === "runner" ? " · Runner error" : "";
      return `Workflow ${outcome} · ${jobsPassed}/${workflow.jobs.length} jobs passed${skippedText}${runnerText}`;
    }
    case "adapter":
      return `Windows adapter ${outcome} · Individual stages unknown`;
    case "interrupted":
      return "Worker interrupted · Stage results unknown";
    case "setup":
      return "Job setup failed · Stages unknown";
    default:
      return `Check ${outcome} · Stages unknown`;
  }
}

const clock = (t: number) =>
  new Date(t * 1000).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
function App() {
  const [state, update] = useState<Status>(),
    [who, user] = useState(""),
    [scope, edit] = useState(""),
    [level, select] = useState(0),
    [trust, setTrust] = useState<Trust>({ mode: "safe" }),
    [preview, setPreview] = useState<Preview>(),
    [repoSearch, setRepoSearch] = useState("");
  const [error, fail] = useState(""),
    [busy, work] = useState(""),
    [filter, search] = useState(""),
    [expanded, expand] = useState(false),
    [approval, confirm] = useState<{ repo: Repo; platform: string; session: string }>(),
    [notice, say] = useState("");
  const [needsCli, setNeedsCli] = useState(false);
  const [approvalWorkflows, setApprovalWorkflows] = useState<WorkflowSummary[]>([]);
  const [pickedWorkflow, setPickedWorkflow] = useState("");
  const [preflight, setPreflight] = useState<PreflightReport | null>(null);
  const [preflightBusy, setPreflightBusy] = useState(false);
  const [preflightError, setPreflightError] = useState("");
  const loaded = useRef(false),
    login = useRef("");
  async function account() {
    try {
      const name = await invoke<string>("account");
      user(name);
      login.current = name;
      edit((old) => old || name);
      fail("");
    } catch (e) {
      user("-");
      setNeedsCli(String(e).includes("not installed"));
    }
  }
  async function refresh() {
    try {
      const s = await invoke<Status>("status");
      update(s);
      if (!loaded.current || s.online) {
        loaded.current = true;
        edit(s.config.scope || login.current);
        select(s.config.level);
        setTrust(s.config.trust);
        setPreview({
          identity: s.config.identity,
          projects: Object.values(s.board.items).map((item) => item.repo),
        });
      }
    } catch (e) {
      fail(String(e));
    }
  }
  useEffect(() => {
    void refresh();
    void account();
    stagger(document.querySelector("main"));
    const stop = trackSheen();
    const id = setInterval(() => {
      if (!document.hidden) void refresh();
    }, 2500);
    return () => {
      stop();
      clearInterval(id);
    };
  }, []);
  useEffect(() => {
    // Pick up the sign-in or install when the person comes back to the window.
    if (who !== "-") return;
    const back = () => void account();
    window.addEventListener("focus", back);
    return () => window.removeEventListener("focus", back);
  }, [who]);
  async function chooseTrust(mode: Trust["mode"]) {
    setRepoSearch("");
    setTrust({ mode: "safe" });
    fail("");
    if (mode === "safe") return;
    work("preview");
    try {
      const list = await invoke<Preview>("preview", { scope: scope.trim() });
      setPreview(list);
      setTrust(mode === "selected" ? { mode, repositories: {} } : { mode });
    } catch (e) {
      fail(String(e));
    } finally {
      work("");
    }
  }
  async function control(
    action: string,
    selection?: Selection,
    workflowPath?: string | null,
  ) {
    work(action);
    fail("");
    say("");
    confirm(undefined);
    expand(false);
    search("");
    try {
      await invoke("control", {
        action,
        scope: scope.trim(),
        level,
        trust,
        selection,
        identity: preview?.identity ?? "",
        limits: null,
        workflowPath: workflowPath ?? null,
      });
      await refresh();
      if (["linux", "windows", "workflow", "source"].includes(action))
        say("Requested. The worker will check GitHub before running.");
      if (action === "cancel") say("Cancellation requested.");
      if (action === "refresh")
        say("Refresh requested. The last scan time will update shortly.");
    } catch (e) {
      fail(String(e));
    } finally {
      work("");
    }
  }
  useEffect(() => {
    if (!approval || (approval.platform !== "linux" && approval.platform !== "workflow")) {
      setApprovalWorkflows([]);
      setPickedWorkflow("");
      setPreflight(null);
      setPreflightError("");
      setPreflightBusy(false);
      return;
    }
    let cancelled = false;
    setApprovalWorkflows([]);
    setPickedWorkflow("");
    setPreflight(null);
    setPreflightError("");
    invoke<WorkflowSummary[]>("workflow_list", {
      sourceKind: "github",
      path: approval.repo.name,
      revision: approval.repo.sha,
    })
      .then((list) => {
        if (!cancelled) setApprovalWorkflows(list);
      })
      .catch((e) => {
        if (!cancelled) setPreflightError(String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [approval?.repo.id, approval?.repo.sha, approval?.platform]);
  useEffect(() => {
    if (!approval || !pickedWorkflow) {
      setPreflight(null);
      setPreflightBusy(false);
      return;
    }
    let cancelled = false;
    setPreflightBusy(true);
    setPreflightError("");
    invoke<PreflightReport>("workflow_preflight", {
      sourceKind: "github",
      path: approval.repo.name,
      revision: approval.repo.sha,
      workflowPath: pickedWorkflow,
      selectedJobs: null,
      allowUnsandboxed: false,
    })
      .then((report) => {
        if (!cancelled) setPreflight(report);
      })
      .catch((e) => {
        if (!cancelled) {
          setPreflight(null);
          setPreflightError(String(e));
        }
      })
      .finally(() => {
        if (!cancelled) setPreflightBusy(false);
      });
    return () => {
      cancelled = true;
    };
  }, [approval?.repo.name, approval?.repo.sha, pickedWorkflow]);
  useEffect(() => {
    if (notice) {
      const id = setTimeout(() => say(""), 6000);
      return () => clearTimeout(id);
    }
  }, [notice]);
  const host = state?.host ?? "Linux";
  const linux = host === "Linux",
    onWindows = host === "Windows";
  const b = state?.board,
    online = !!state?.online;
  const all = Object.values(b?.items || {}).sort(
    (a, b) => b.queued - a.queued || a.repo.name.localeCompare(b.repo.name),
  );
  const shown = all.filter((i) =>
    i.repo.name.toLowerCase().includes(filter.toLowerCase()),
  );
  const excluded = Object.entries(b?.excluded ?? {}).filter(([name]) =>
    name.toLowerCase().includes(filter.toLowerCase()),
  );
  const stale = online && !!b?.last && Date.now() / 1000 - b.last > 120;
  const health = !online ? "OFFLINE" : b?.error ? "RETRYING" : stale ? "SCAN OVERDUE" : "ONLINE";
  const active = online && b?.active;
  const running = (r: Repo) => b?.running?.repo.id === r.id && b.running.repo.sha === r.sha;
  const isUser = who && who !== "-";
  return (
    <main>
      <header>
        <Triangle size={21} fill="#d4ccff" strokeWidth={0} />
        Priism Actions
        <span className="account mono">
          {isUser ? "@" + who : who ? "Signed out" : "Connecting…"}
        </span>
      </header>
      <section className="intro">
        <div className="eyebrow mono">
          <i className={health === "ONLINE" ? "live" : ""} />
          {health} ·{" "}
          {online ? "BACKGROUND SERVICE" : host.toUpperCase()}
        </div>
        <h1 className="display">
          {busy === "start"
            ? "Finding repositories…"
            : active
              ? "Running " + active
              : online
                ? "Watching " +
                  all.length +
                  " " +
                  (all.length === 1 ? "repository" : "repositories")
                : "Run checks in the background"}
        </h1>
        <p className="lede">
          {stale
            ? "The last successful scan was over two minutes ago. Check your connection and scan again."
            : online
            ? "You can close this window. New commits on default branches are checked automatically."
            : "Choose a GitHub account or organization. The first scan records current commits."}
        </p>
      </section>
      <Presence show={who === "-"}>
        <p className="help">
          {needsCli
            ? "Priism Actions uses GitHub CLI to reach your account, and it is not installed yet."
            : "A window opens with a code to enter on github.com. Come back here when you are done."}
        </p>
        <div className="btn-row">
          <button
            className="btn primary"
            onClick={() => invoke(needsCli ? "install_github_cli" : "login").catch((e) => fail(String(e)))}
          >
            {needsCli ? "Install GitHub CLI" : "Sign in with GitHub"}
          </button>
          <button className="btn secondary" onClick={account}>
            Refresh account
          </button>
        </div>
      </Presence>
      {online ? (
        <section>
          <div className="strip">
            <div>
              <b>{state.config.scope}</b>
              <small>Watching</small>
            </div>
            <div>
              <b>
                {linux || onWindows
                  ? `${[1, 2, 4][level]} CPU · ${[2, 4, 8][level]} GiB`
                  : host}
              </b>
              <small>
                {linux
                  ? "Linux limit"
                  : onWindows
                    ? trust.mode !== "safe"
                      ? "Windows limit"
                      : "Source checks"
                    : "Source checks"}
              </small>
            </div>
            <div>
              <b>{state.queued}</b>
              <small>Queued</small>
            </div>
            <div>
              <b>{b?.last ? clock(b.last) : "—"}</b>
              <small>Last scan</small>
            </div>
          </div>
          <div className="btn-row">
            <button
              disabled={!!busy || !!active}
              className="btn secondary grow"
              onClick={() => control("stop")}
            >
              <Pause size={15} />
              Pause & edit
            </button>
            <button
              disabled={!!busy}
              className="btn secondary"
              onClick={() => control("refresh")}
            >
              <RefreshCw size={15} />
              Scan now
            </button>
          </div>
          <p className="help">
            {onWindows && trust.mode === "owner"
              ? "Every eligible repository can run its Windows jobs here, including new ones."
              : onWindows && trust.mode === "selected"
              ? `Windows jobs run here for ${Object.keys(trust.repositories).length} trusted ${Object.keys(trust.repositories).length === 1 ? "repository" : "repositories"}. All others get built-in checks.`
              : trust.mode === "owner"
              ? "All eligible repositories can run Linux jobs in their GitHub workflows (or priism-actions.sh), including new ones."
              : trust.mode === "selected"
                ? `Automatic Linux workflow and script runs enabled for ${Object.keys(trust.repositories).length} selected ${Object.keys(trust.repositories).length === 1 ? "repository" : "repositories"}.`
                : "All automatic jobs use built-in checks."}{" "}
            {active ? "Pause after the job finishes." : ""}
          </p>
        </section>
      ) : (
        <>
          <section>
            <label className="label" htmlFor="owner">
              GitHub owner or single repository
            </label>
            <div className="search">
              <input
                id="owner"
                placeholder="owner or owner/repository"
                value={scope}
                disabled={!!busy}
                onChange={(e) => {
                  edit(e.target.value);
                  setTrust({ mode: "safe" });
                  setPreview(undefined);
                }}
              />
            </div>
            <p className="help">
              Includes active, non-fork repositories you administer. New
              projects join automatically.
            </p>
          </section>
          {linux || onWindows ? (
            <>
              <section>
                <div className="label">
                  <Cpu size={16} />
                  {onWindows ? "Windows job limits" : "Linux job limits"}
                </div>
                <div className="segmented">
                  {[
                    [1, 2],
                    [2, 4],
                    [4, 8],
                  ].map(([cpu, mem], i) => (
                    <button
                      key={i}
                      disabled={!!busy}
                      aria-pressed={i === level}
                      className={level === i ? "pick" : ""}
                      onClick={() => select(i)}
                    >
                      {cpu} CPU · {mem} GiB
                    </button>
                  ))}
                </div>
              </section>
              <section>
                <fieldset className="trust">
                  <legend>Automatic checks</legend>
                  {(["safe", "selected", "owner"] as const).map((mode) => (
                    <label key={mode} className="allow">
                      <input
                        type="radio"
                        name="trust"
                        checked={trust.mode === mode}
                        disabled={!!busy || !scope.trim() || (mode === "owner" && scope.includes("/"))}
                        onChange={() => void chooseTrust(mode)}
                      />
                      {mode === "safe" ? "Built-in checks only" :
                        mode === "selected" ? "Trusted repositories" : "Trusted owner"}
                    </label>
                  ))}
                </fieldset>
                <p className="help">
                  {busy === "preview" ? "Finding repositories…" :
                    onWindows ? (trust.mode === "safe"
                      ? "Check source files automatically. Run a project's own jobs only when you approve a commit."
                      : `${trust.mode === "owner" ? `Every eligible repository under ${scope.trim()}, including public and future ones, runs` : "The repositories you select run"} the Windows jobs in their GitHub workflows on each new commit. Everything else gets built-in checks.`) :
                    trust.mode === "safe" ? "Check source files automatically. Run Linux jobs in GitHub workflows or priism-actions.sh only when you approve a revision." :
                    trust.mode === "owner" ? `Allow every eligible repository under ${scope.trim()} to run Linux jobs in their GitHub workflows (or priism-actions.sh if present), including public and future repositories. Only choose this if you trust everyone who can update their default branches.` :
                    "Only the repositories you select can run Linux jobs in their GitHub workflows (or priism-actions.sh if present) automatically. All others get built-in checks."}
                </p>
                {onWindows && trust.mode !== "safe" && (
                  <div className="help" role="note">
                    These jobs run in a jail. They can use the internet, but not your files or other programs on this computer. Jobs that use Bash need Git for Windows 2.98 or newer.
                  </div>
                )}
                {trust.mode === "selected" && preview && (
                  <>
                    <div className="search">
                      <Search size={17} />
                      <input
                        aria-label="Filter trusted repositories"
                        placeholder="Find a repository"
                        value={repoSearch}
                        onChange={(e) => setRepoSearch(e.target.value)}
                      />
                      <small>{Object.keys(trust.repositories).length} selected</small>
                    </div>
                    <div className="repos">
                      {preview.projects.filter((r) => r.name.toLowerCase().includes(repoSearch.toLowerCase())).map((r) => (
                        <label key={r.id} className="allow">
                          <input
                            type="checkbox"
                            disabled={!!busy}
                            checked={Object.hasOwnProperty.call(trust.repositories, r.id)}
                            onChange={(e) => {
                              const repositories = { ...trust.repositories };
                              if (e.target.checked) repositories[r.id] = r.private;
                              else delete repositories[r.id];
                              setTrust({ mode: "selected", repositories });
                            }}
                          />
                          {r.name} · {r.private ? "Private" : "Public"}
                        </label>
                      ))}
                      {!preview.projects.length && <p>No eligible repositories.</p>}
                    </div>
                  </>
                )}
              </section>
            </>
          ) : (
            <p className="help">
              {host} preview checks source archives and JSON files. Project scripts and shell syntax checks are unavailable.
            </p>
          )}
          <button
            className="btn primary"
            disabled={!state || !!busy || !isUser || !scope.trim() ||
              (trust.mode === "selected" && !Object.keys(trust.repositories).length)}
            onClick={() => control("start")}
          >
            <Play size={16} />
            Go online
          </button>
          <p className="help">
            {linux || host === "Windows" ? "Starts now and whenever you sign in to this computer. Pause to turn that off."
              : "Runs in the background until you pause or sign out. Go online again after signing in."}
          </p>
        </>
      )}
      {(error || (online && b?.error)) && (
        <div className="err" role="alert">
          {error || b?.error}
        </div>
      )}
      {online && b?.approval_notice && (
        <div className="err" role="alert">{b.approval_notice}</div>
      )}
      {notice && (
        <div className="lede" role="status">
          {notice}
        </div>
      )}
      {online && (
        <section>
          <div className="search">
            <Search size={17} />
            <input
              aria-label="Search repositories"
              placeholder="Find a repository to run now"
              value={filter}
              onChange={(e) => {
                search(e.target.value);
                expand(true);
                confirm(undefined);
              }}
            />
            <button
              className="quiet"
              onClick={() => {
                search("");
                expand(!expanded);
                confirm(undefined);
              }}
              aria-label="Toggle repository list"
            >
              {expanded ? "Close" : <ChevronDown size={17} />}
            </button>
          </div>
          {expanded && (
            <div className="repos">
              {shown.map(({ repo: r, queued }) => (
                <div key={r.id} className="row">
                  <div>
                    <b>{r.name}</b>
                    <small>
                      {r.private ? "Private" : "Public"} · {r.sha.slice(0, 8)}
                      {running(r) ? " · Running" : queued ? " · Queued" : ""}
                    </small>
                  </div>
                  {!!queued && !running(r) && (
                    <button
                      className="btn secondary small"
                      disabled={!!busy}
                      onClick={() => control("cancel", { session: b?.session ?? "", repo: r, queued })}
                    >
                      Cancel
                    </button>
                  )}
                  <button
                    className="btn secondary small"
                    disabled={!!busy || !!queued}
                    onClick={() => confirm({ session: b?.session ?? "", repo: r, platform: linux ? "linux" : "source" })}
                  >
                    {linux ? "Linux" : "Check source"}
                  </button>
                  {onWindows && (
                    <button
                      className="btn secondary small"
                      disabled={!!busy || !!queued}
                      onClick={() => confirm({ session: b?.session ?? "", repo: r, platform: "workflow" })}
                    >
                      Run jobs
                    </button>
                  )}
                  {state.windows && (
                    <button
                      className="btn secondary small"
                      disabled={!!busy || !!queued}
                      onClick={() => confirm({ session: b?.session ?? "", repo: r, platform: "windows" })}
                    >
                      <Monitor size={14} />
                      Windows
                    </button>
                  )}
                </div>
              ))}
              {excluded.map(([name, reason]) => (
                <div key={name} className="row">
                  <div>
                    <b>{name}</b>
                    <small>Excluded · {reason}</small>
                  </div>
                </div>
              ))}
              {!shown.length && !excluded.length && (
                <p className="help">No matching repository visible to this account.</p>
              )}
            </div>
          )}
          {approval && (
            <div className="output">
              <strong>
                Run {approval.repo.name} ({approval.repo.private ? "private" : "public"}) at {approval.repo.sha.slice(0, 8)}?
              </strong>
              <p className="lede">
                {approval.platform === "windows"
                  ? "Starts the Windows VM and runs priism-actions.cmd with network access. Only run trusted code. The VM has its own limits."
                  : approval.platform === "workflow"
                    ? "Runs the Windows jobs in this repository's GitHub workflows in a jail. They can use the internet, but not your files or other programs on this computer. Only approve a commit you trust."
                  : approval.platform === "source"
                    ? "Reads the archive and checks JSON files without running project scripts."
                    : pickedWorkflow
                      ? "Runs the Linux jobs in the selected GitHub workflow. Only approve a commit you trust."
                      : "Runs priism-actions.sh if present, or the Linux jobs in this repository's GitHub workflows. Only approve a commit you trust."}
              </p>
              <p className="help">Unused approval expires in 15 minutes or when the worker restarts.</p>
              {(approval.platform === "linux" || approval.platform === "workflow") &&
                approvalWorkflows.length > 0 && (
                  <div style={{ display: "grid", gap: "6px" }}>
                    <label className="label" htmlFor="approval-workflow-picker">
                      Workflow to run
                    </label>
                    <select
                      id="approval-workflow-picker"
                      value={pickedWorkflow}
                      onChange={(e) => setPickedWorkflow(e.target.value)}
                    >
                      <option value="">Automatic (all matching push workflows)</option>
                      {approvalWorkflows.map((wf) => (
                        <option key={wf.path} value={wf.path}>
                          {wf.name ? `${wf.name} (${wf.path})` : wf.path}
                        </option>
                      ))}
                    </select>
                  </div>
                )}
              {preflightBusy && (
                <p className="help">Checking tools and shells for this workflow…</p>
              )}
              {preflightError && (
                <div className="err" role="alert">
                  {preflightError}
                </div>
              )}
              {preflight && (
                <div style={{ display: "grid", gap: "4px" }}>
                  {preflight.ready ? (
                    <small className="ok">
                      Pre-flight ready · {preflight.host_runnable_jobs.length} job
                      {preflight.host_runnable_jobs.length === 1 ? "" : "s"} can run on this computer.
                    </small>
                  ) : (
                    <>
                      {preflight.jail_unavailable_reason && (
                        <div className="err" role="alert">
                          Sandbox unavailable: {preflight.jail_unavailable_reason}
                        </div>
                      )}
                      {preflight.host_runnable_jobs.length === 0 && (
                        <div className="err" role="alert">
                          No jobs in this workflow can run on {preflight.host_os} by themselves.
                        </div>
                      )}
                      {preflight.tools
                        .filter((t) => t.error)
                        .map((t, idx) => (
                          <div key={`${t.job_id}-${t.kind}-${idx}`} className="err" role="alert">
                            Missing {t.kind} ({t.requested}) for job {t.job_id}: {t.error}
                          </div>
                        ))}
                      {preflight.shells
                        .filter((s) => !s.available)
                        .map((s, idx) => (
                          <div key={`${s.job_id}-${s.shell}-${idx}`} className="err" role="alert">
                            Missing shell ({s.shell}) for job {s.job_id}: {s.error || "unavailable"}
                          </div>
                        ))}
                    </>
                  )}
                </div>
              )}
              <div className="btn-row">
                <button
                  className="btn primary small"
                  onClick={() => {
                    search("");
                    expand(false);
                    void control(
                      approval.platform,
                      { session: approval.session, repo: approval.repo, queued: 0 },
                      pickedWorkflow || null,
                    );
                  }}
                >
                  Run once
                </button>
                <button
                  className="btn secondary small"
                  onClick={() => confirm(undefined)}
                >
                  Cancel
                </button>
              </div>
            </div>
          )}
        </section>
      )}
      <LiveProgress progress={state?.progress ?? null} />
      <section>
        <div className="label">
          <Terminal size={16} />
          Recent checks
        </div>
        {!b?.history.length && (
          <p className="help">
            Waiting for a new commit. You can also choose a repository above to
            run a check.
          </p>
        )}
        {b?.history.map((r, index) => (
          <details className="run" key={r.time + r.name + r.platform + index}>
            <summary className="row">
              {r.stage === "skipped" || r.stage === "cancelled" ? (
                <Pause size={17} />
              ) : (
                <span className={r.passed ? "ok" : "bad"}>
                  {r.passed ? <Check size={17} /> : <AlertCircle size={17} />}
                </span>
              )}
              <div>
                <b>{r.name}</b>
                <small>
                  {stageSummary(r)}
                </small>
                <small>
                  {r.platform} · {r.sha.slice(0, 8)}
                </small>
              </div>
              <small>{clock(r.time)}</small>
              <ChevronDown size={15} />
            </summary>
            {r.workflow && (
              <div className="output">
                {r.workflow.jobs.map((job) => (
                  <div key={job.job_id} style={{ marginBottom: "0.65rem" }}>
                    <div className="row">
                      <span className={job.status === "passed" ? "ok" : "bad"}>
                        {job.status === "passed" ? <Check size={14} /> : <AlertCircle size={14} />}
                      </span>
                      <div>
                        <b>
                          {job.job_name && job.job_name !== job.job_id
                            ? `${job.job_id} (${job.job_name})`
                            : job.job_id}
                        </b>
                        <small>
                          {job.status}
                          {job.failure_kind ? ` · ${job.failure_kind}` : ""} · {job.elapsed_ms} ms
                        </small>
                      </div>
                    </div>
                    {job.steps.map((step) => {
                      const label =
                        step.name?.trim() ||
                        step.command?.split("\n")[0]?.trim() ||
                        step.kind;
                      return (
                        <div
                          key={step.index}
                          className="row"
                          style={{ paddingLeft: "1.25rem", opacity: step.status === "skipped" ? 0.65 : 1 }}
                        >
                          <small className="mono">
                            {step.index + 1}. [{step.status}] {label}
                            {step.exit_code !== null && step.exit_code !== undefined
                              ? ` · exit ${step.exit_code}`
                              : ""}
                            {step.status === "skipped" ? " · not run" : ` · ${step.elapsed_ms} ms`}
                          </small>
                        </div>
                      );
                    })}
                  </div>
                ))}
              </div>
            )}
            <pre>{r.log || "No output."}</pre>
          </details>
        ))}
      </section>
      <MigrationPanel />
      {isUser && <UsageReview scope={scope.trim()} />}
    </main>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
