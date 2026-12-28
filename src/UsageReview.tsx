import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { BarChart3, ChevronDown } from "lucide-react";

type Usage = {
  runs: number;
  failed: number;
  triggers: Record<string, number>;
  hosted_seconds: number;
  self_hosted_seconds: number;
  unknown_runner_seconds: number;
  measured_runs: number;
};
type Report = {
  days: number;
  total: Usage;
  repos: { name: string; usage: Usage; workflows: { name: string; path: string; usage: Usage }[] }[];
  flags: {
    repo: string;
    what: string;
    review: string;
    measured_seconds: number;
    evidence: { url: string; detail: string }[];
  }[];
  unavailable: Record<string, string>;
  note: string;
};

const time = (s: number) =>
  s < 60 ? `${s}s` : s < 3600 ? `${Math.floor(s / 60)}m` : `${Math.floor(s / 3600)}h ${Math.floor((s / 60) % 60)}m`;

const line = (u: Usage) =>
  [
    `${u.runs} ${u.runs === 1 ? "run" : "runs"}`,
    u.failed && `${u.failed} failed`,
    u.hosted_seconds && `${time(u.hosted_seconds)} hosted`,
    u.self_hosted_seconds && `${time(u.self_hosted_seconds)} self-hosted`,
    u.unknown_runner_seconds && `${time(u.unknown_runner_seconds)} unknown runner`,
    u.measured_runs < u.runs && `measured ${u.measured_runs}`,
  ]
    .filter(Boolean)
    .join(" · ");

export function UsageReview({ scope }: { scope: string }) {
  const [report, setReport] = useState<Report>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function review() {
    setBusy(true);
    setError("");
    try {
      setReport(await invoke<Report>("usage_review", { scope }));
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }
  return (
    <section>
      <div className="label">
        <BarChart3 size={16} />
        GitHub Actions usage
      </div>
      {!report && (
        <p className="help">
          See what ran on GitHub in the last 30 days and what might be repeated work. This only reads run history.
        </p>
      )}
      <div className="btn-row">
        <button className="btn secondary small" disabled={busy || !scope} onClick={review}>
          {busy ? "Reading run history…" : report ? "Review again" : "Review usage"}
        </button>
      </div>
      {busy && <p className="help" role="status">This can take a few minutes for a busy account.</p>}
      {error && <div className="err" role="alert">{error}</div>}
      {report && (
        <>
          <div className="strip">
            <div><b>{report.total.runs}</b><small>Runs in {report.days} days</small></div>
            <div><b>{time(report.total.hosted_seconds)}</b><small>On GitHub</small></div>
            <div><b>{time(report.total.self_hosted_seconds)}</b><small>Self-hosted</small></div>
            <div><b>{report.flags.length}</b><small>Worth a look</small></div>
          </div>
          {report.flags.map((f, i) => (
            <details className="run" key={i}>
              <summary className="row">
                <div>
                  <b>{f.repo}</b>
                  <small>{f.what}</small>
                </div>
                <small>{time(f.measured_seconds)}</small>
                <ChevronDown size={15} />
              </summary>
              <div className="output">
                <p className="lede">{f.review}</p>
                {f.evidence.map((e) => (
                  <small key={e.url}>
                    {e.detail}
                    <br />
                    <span className="mono">{e.url}</span>
                  </small>
                ))}
              </div>
            </details>
          ))}
          <details className="run">
            <summary className="row">
              <div><b>All repositories</b><small>{line(report.total)}</small></div>
              <ChevronDown size={15} />
            </summary>
            <div className="output">
              {report.repos.map((r) => (
                <div key={r.name}>
                  <b>{r.name}</b>
                  <small>{line(r.usage)}</small>
                  {r.workflows.map((w) => (
                    <small key={w.path} style={{ paddingLeft: "1.25rem" }}>
                      {w.name}: {line(w.usage)} ·{" "}
                      {Object.entries(w.usage.triggers).map(([k, n]) => `${k} ${n}`).join(", ")}
                    </small>
                  ))}
                </div>
              ))}
              {Object.entries(report.unavailable).map(([name, reason]) => (
                <small key={name}>{name}: incomplete. {reason}</small>
              ))}
            </div>
          </details>
          <p className="help">{report.note}</p>
        </>
      )}
    </section>
  );
}
