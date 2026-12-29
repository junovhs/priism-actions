import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import {
  Activity,
  AlertCircle,
  Check,
  ChevronDown,
  Clock,
  Pause,
  Terminal,
} from "lucide-react";
import type {
  ActiveJobProgress,
  ActiveRunProgress,
  ActiveStepProgress,
  LiveJobState,
  LiveStepState,
} from "./types";

function formatElapsed(ms: number): string {
  if (ms < 1000) return `${Math.max(0, Math.round(ms))} ms`;
  const secs = ms / 1000;
  if (secs < 60) return `${secs.toFixed(1)}s`;
  const whole = Math.floor(secs);
  const mins = Math.floor(whole / 60);
  const rem = whole % 60;
  return `${mins}m ${rem}s`;
}

function stateLabel(state: LiveJobState | LiveStepState): string {
  switch (state) {
    case "pending":
      return "waiting";
    case "running":
      return "running";
    case "passed":
      return "passed";
    case "failed":
      return "failed";
    case "skipped":
      return "skipped";
    case "runner_error":
      return "runner error";
  }
}

function StateIcon({
  state,
  size = 14,
}: {
  state: LiveJobState | LiveStepState;
  size?: number;
}) {
  if (state === "passed") {
    return (
      <span className="ok">
        <Check size={size} />
      </span>
    );
  }
  if (state === "failed" || state === "runner_error") {
    return (
      <span className="bad">
        <AlertCircle size={size} />
      </span>
    );
  }
  if (state === "skipped") {
    return <Pause size={size} />;
  }
  if (state === "running") {
    return <i className="live" aria-label="Running" />;
  }
  return <Clock size={size} />;
}

function StepRow({
  step,
  isCurrent,
}: {
  step: ActiveStepProgress;
  isCurrent: boolean;
}) {
  const label = step.name?.trim() || step.id?.trim() || step.kind;
  const hasOutput = step.output_tail.length > 0;
  const detail = [
    stateLabel(step.state),
    step.exit_code !== null ? `exit ${step.exit_code}` : "",
    step.state === "skipped" || step.state === "pending"
      ? ""
      : formatElapsed(step.elapsed_ms),
  ]
    .filter(Boolean)
    .join(" · ");

  if (!hasOutput) {
    return (
      <div
        className="row"
        style={{
          minHeight: "34px",
          padding: "4px 8px 4px 20px",
          opacity: step.state === "skipped" || step.state === "pending" ? 0.65 : 1,
        }}
      >
        <StateIcon state={step.state} size={13} />
        <div>
          <small className="mono" style={{ marginTop: 0 }}>
            {step.index + 1}. {label}
          </small>
        </div>
        <small className="mono" style={{ marginTop: 0 }}>
          {detail}
        </small>
      </div>
    );
  }

  return (
    <details
      className="run"
      open={isCurrent || step.state === "failed" || step.state === "runner_error"}
      style={{ borderTop: "none" }}
    >
      <summary
        className="row"
        style={{ minHeight: "34px", padding: "4px 8px 4px 20px" }}
      >
        <StateIcon state={step.state} size={13} />
        <div>
          <small className="mono" style={{ marginTop: 0 }}>
            {step.index + 1}. {label}
          </small>
        </div>
        <small className="mono" style={{ marginTop: 0 }}>
          {detail}
        </small>
        <ChevronDown size={13} />
      </summary>
      <div style={{ paddingLeft: "20px", paddingBottom: "6px" }}>
        <pre>{step.output_tail}</pre>
        {step.truncated && (
          <small className="help">Showing the latest lines of output.</small>
        )}
      </div>
    </details>
  );
}

function JobCard({ job }: { job: ActiveJobProgress }) {
  const title =
    job.job_name && job.job_name !== job.job_id
      ? `${job.job_id} (${job.job_name})`
      : job.job_id;
  const elapsed =
    job.state === "pending" || job.state === "skipped"
      ? ""
      : ` · ${formatElapsed(job.elapsed_ms)}`;

  return (
    <div style={{ display: "grid", gap: "2px" }}>
      <div className="row" style={{ minHeight: "40px", padding: "4px 8px" }}>
        <StateIcon state={job.state} size={15} />
        <div>
          <b>{title}</b>
          <small>
            {stateLabel(job.state)}
            {elapsed}
          </small>
        </div>
      </div>
      {job.steps.map((step) => (
        <StepRow
          key={`${job.job_id}-${step.index}`}
          step={step}
          isCurrent={job.current_step === step.index && step.state === "running"}
        />
      ))}
    </div>
  );
}

export function LiveProgress({
  progress: initialProgress,
}: {
  progress: ActiveRunProgress | null;
}) {
  const [live, setLive] = useState<ActiveRunProgress | null>(initialProgress);
  const [nowMs, setNowMs] = useState<number>(() => Date.now());

  useEffect(() => {
    setLive(initialProgress);
  }, [initialProgress]);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;

    listen<ActiveRunProgress | null>("workflow-progress", (event) => {
      if (!cancelled) {
        setLive(event.payload ?? null);
      }
    })
      .then((fn) => {
        if (cancelled) {
          fn();
        } else {
          unlisten = fn;
        }
      })
      .catch(() => {
        // Event listener unavailable outside Tauri desktop runtime.
      });

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  useEffect(() => {
    if (!live || live.finished) return;
    const id = setInterval(() => setNowMs(Date.now()), 1000);
    return () => clearInterval(id);
  }, [live?.finished, live?.run_id]);

  if (!live) return null;

  const totalElapsedMs = live.finished
    ? Math.max(0, (live.updated_at - live.started_at) * 1000)
    : Math.max(0, nowMs - live.started_at * 1000);
  const headerState = live.finished
    ? live.passed
      ? "Finished · passed"
      : "Finished · failed"
    : "Running now";

  return (
    <section aria-live="polite">
      <div className="label">
        <Activity size={16} />
        Live run
      </div>
      <div className="output">
        <div className="row" style={{ minHeight: "36px", padding: "0 4px" }}>
          {live.finished ? (
            <span className={live.passed ? "ok" : "bad"}>
              {live.passed ? <Check size={16} /> : <AlertCircle size={16} />}
            </span>
          ) : (
            <i className="live" aria-label="Running" />
          )}
          <div>
            <b>
              {live.repo} · {live.sha.slice(0, 8)}
            </b>
            <small>
              {live.workflow_name ? `${live.workflow_name} · ` : ""}
              <span className="mono">{live.workflow_path}</span>
            </small>
          </div>
          <small className="mono" style={{ textAlign: "right" }}>
            {headerState}
            <br />
            {formatElapsed(totalElapsedMs)}
          </small>
        </div>

        {live.jobs.length > 0 ? (
          live.jobs.map((job) => <JobCard key={job.job_id} job={job} />)
        ) : (
          <div className="row" style={{ minHeight: "32px", padding: "4px 8px" }}>
            <Terminal size={14} />
            <small>Preparing jobs in Priism Actions…</small>
          </div>
        )}
      </div>
    </section>
  );
}
