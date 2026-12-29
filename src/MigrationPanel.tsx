import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import {
  AlertCircle,
  ArrowRightLeft,
  Check,
  ChevronDown,
  RotateCcw,
} from "lucide-react";
import type {
  MigrationPlan,
  RoutingTable,
  SwitchRecord,
  WorkflowSummary,
} from "./types";

function joinWorkflowPath(repoPath: string, relPath: string): string {
  const trimmedRepo = repoPath.trim().replace(/[\\/]+$/, "");
  const trimmedRel = relPath.trim().replace(/^[\\/]+/, "");
  if (!trimmedRepo) return trimmedRel;
  if (!trimmedRel) return trimmedRepo;
  const sep = trimmedRepo.includes("\\") && !trimmedRepo.includes("/") ? "\\" : "/";
  const normalizedRel = sep === "\\" ? trimmedRel.replace(/\//g, "\\") : trimmedRel;
  return `${trimmedRepo}${sep}${normalizedRel}`;
}

function parseRequiredChecks(raw: string): string[] {
  return raw
    .split(",")
    .map((part) => part.trim())
    .filter(Boolean);
}

function formatTime(epochSeconds: number): string {
  if (!epochSeconds) return "—";
  return new Date(epochSeconds * 1000).toLocaleString([], {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export function MigrationPanel() {
  const [repoPath, setRepoPath] = useState("");
  const [workflows, setWorkflows] = useState<WorkflowSummary[]>([]);
  const [selectedWorkflowPath, setSelectedWorkflowPath] = useState("");
  const [selectedJobs, setSelectedJobs] = useState<string[]>([]);
  const [requiredChecksInput, setRequiredChecksInput] = useState("");
  const [plan, setPlan] = useState<MigrationPlan | null>(null);
  const [digestConfirmed, setDigestConfirmed] = useState(false);
  const [allowWarnings, setAllowWarnings] = useState(false);
  const [routing, setRouting] = useState<RoutingTable | null>(null);
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");

  async function refreshStatus() {
    try {
      const table = await invoke<RoutingTable>("migration_status");
      setRouting(table);
    } catch (e) {
      setError(String(e));
    }
  }

  useEffect(() => {
    void refreshStatus();
  }, []);

  const selectedWorkflow = workflows.find((w) => w.path === selectedWorkflowPath);
  const activeSwitches = (routing?.switches ?? []).filter(
    (s) => s.state === "active",
  );
  const hasBlockingWarning = (plan?.warnings ?? []).some((w) => w.blocking);
  const hasAnyWarning = (plan?.warnings ?? []).length > 0;

  async function loadWorkflows() {
    const trimmed = repoPath.trim();
    if (!trimmed) return;
    setBusy("list");
    setError("");
    setNotice("");
    setPlan(null);
    setDigestConfirmed(false);
    setAllowWarnings(false);
    setSelectedJobs([]);
    try {
      const list = await invoke<WorkflowSummary[]>("workflow_list", {
        sourceKind: "dir",
        path: trimmed,
        revision: null,
      });
      setWorkflows(list);
      const firstValid = list.find((w) => !w.error) ?? list[0];
      setSelectedWorkflowPath(firstValid?.path ?? "");
      if (!list.length) {
        setNotice("No workflow files found in .github/workflows for this folder.");
      }
    } catch (e) {
      setWorkflows([]);
      setSelectedWorkflowPath("");
      setError(String(e));
    } finally {
      setBusy("");
    }
  }

  function toggleJob(jobId: string, checked: boolean) {
    setPlan(null);
    setDigestConfirmed(false);
    setAllowWarnings(false);
    setSelectedJobs((prev) =>
      checked
        ? Array.from(new Set([...prev, jobId]))
        : prev.filter((id) => id !== jobId),
    );
  }

  async function runPreview() {
    if (!selectedWorkflow || !selectedJobs.length) return;
    const fullPath = joinWorkflowPath(repoPath, selectedWorkflow.path);
    setBusy("preview");
    setError("");
    setNotice("");
    setDigestConfirmed(false);
    setAllowWarnings(false);
    try {
      const result = await invoke<MigrationPlan>("migration_preview", {
        workflowPath: fullPath,
        selectedJobs,
        requiredChecks: parseRequiredChecks(requiredChecksInput),
      });
      setPlan(result);
    } catch (e) {
      setPlan(null);
      setError(String(e));
    } finally {
      setBusy("");
    }
  }

  async function applyPlan() {
    if (!plan || !digestConfirmed || hasBlockingWarning) return;
    setBusy("apply");
    setError("");
    setNotice("");
    try {
      const record = await invoke<SwitchRecord>("migration_apply", {
        workflowPath: plan.workflow_path,
        selectedJobs: plan.selected_jobs,
        requiredChecks: parseRequiredChecks(requiredChecksInput),
        approvalDigest: plan.preview_digest,
        allowWarnings: hasAnyWarning ? allowWarnings : false,
      });
      setPlan(null);
      setDigestConfirmed(false);
      setAllowWarnings(false);
      setSelectedJobs([]);
      setNotice(
        `Switched ${record.moved_jobs.length} ${
          record.moved_jobs.length === 1 ? "job" : "jobs"
        } to Priism Actions.`,
      );
      await refreshStatus();
      if (repoPath.trim()) {
        await loadWorkflows();
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy("");
    }
  }

  async function rollback(record: SwitchRecord) {
    setBusy(`rollback-${record.switch_id}`);
    setError("");
    setNotice("");
    try {
      await invoke<SwitchRecord>("migration_rollback", {
        workflowPath: record.workflow_path,
        switchId: record.switch_id,
      });
      setNotice("Rolled back to the original GitHub workflow file.");
      await refreshStatus();
      if (repoPath.trim()) {
        await loadWorkflows();
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy("");
    }
  }

  return (
    <section>
      <div className="label">
        <ArrowRightLeft size={16} />
        Move jobs off GitHub
      </div>
      <p className="help">
        Choose a local repository folder to move selected workflow jobs to
        Priism Actions. You can review the exact diff first and roll back any
        switch in one click.
      </p>

      <div className="search">
        <input
          aria-label="Local repository folder"
          placeholder="/path/to/local/repository"
          value={repoPath}
          disabled={!!busy}
          onChange={(e) => {
            setRepoPath(e.target.value);
            setPlan(null);
            setDigestConfirmed(false);
            setAllowWarnings(false);
          }}
        />
        <button
          className="btn secondary small"
          disabled={!!busy || !repoPath.trim()}
          onClick={() => void loadWorkflows()}
        >
          {busy === "list" ? "Loading…" : "Load workflows"}
        </button>
      </div>

      {workflows.length > 0 && (
        <div className="output">
          <div className="label">Workflows found</div>
          {workflows.map((wf) => {
            const picked = wf.path === selectedWorkflowPath;
            return (
              <label key={wf.path} className="allow" style={{ marginTop: 0 }}>
                <input
                  type="radio"
                  name="migration-workflow"
                  checked={picked}
                  disabled={!!busy}
                  onChange={() => {
                    setSelectedWorkflowPath(wf.path);
                    setSelectedJobs([]);
                    setPlan(null);
                    setDigestConfirmed(false);
                    setAllowWarnings(false);
                  }}
                />
                <span>
                  <b>{wf.name || wf.path}</b>{" "}
                  <small className="mono" style={{ display: "inline" }}>
                    {wf.path}
                  </small>
                  {wf.routed_local.length > 0 && (
                    <small>
                      Already routed to Priism Actions: {wf.routed_local.join(", ")}
                    </small>
                  )}
                  {wf.triggers.length > 0 && (
                    <small>Triggers: {wf.triggers.join(", ")}</small>
                  )}
                  {wf.error && <small className="bad">{wf.error}</small>}
                </span>
              </label>
            );
          })}

          {selectedWorkflow && selectedWorkflow.jobs.length > 0 && (
            <>
              <div className="label" style={{ marginTop: "6px" }}>
                Jobs to move to Priism Actions
              </div>
              {selectedWorkflow.jobs.map((job) => (
                <label key={job.id} className="allow" style={{ marginTop: 0 }}>
                  <input
                    type="checkbox"
                    disabled={!!busy || job.routed_local}
                    checked={selectedJobs.includes(job.id)}
                    onChange={(e) => toggleJob(job.id, e.target.checked)}
                  />
                  <span>
                    <b>
                      {job.name && job.name !== job.id
                        ? `${job.id} (${job.name})`
                        : job.id}
                    </b>
                    <small>
                      {job.host_os}
                      {job.routed_local ? " · Already on Priism Actions" : ""}
                      {job.needs.length ? ` · Needs ${job.needs.join(", ")}` : ""}
                      {!job.launchable ? " · Not directly launchable" : ""}
                    </small>
                  </span>
                </label>
              ))}

              <div className="search">
                <input
                  aria-label="Required GitHub status checks"
                  placeholder="Optional required checks, separated by commas"
                  value={requiredChecksInput}
                  disabled={!!busy}
                  onChange={(e) => {
                    setRequiredChecksInput(e.target.value);
                    setPlan(null);
                    setDigestConfirmed(false);
                    setAllowWarnings(false);
                  }}
                />
              </div>

              <div className="btn-row">
                <button
                  className="btn secondary small"
                  disabled={!!busy || !selectedJobs.length}
                  onClick={() => void runPreview()}
                >
                  {busy === "preview" ? "Building preview…" : "Preview changes"}
                </button>
              </div>
            </>
          )}
        </div>
      )}

      {plan && (
        <div className="output">
          <div className="row" style={{ minHeight: "32px", padding: 0 }}>
            <span className={plan.safe_to_apply ? "ok" : "bad"}>
              {plan.safe_to_apply ? (
                <Check size={16} />
              ) : (
                <AlertCircle size={16} />
              )}
            </span>
            <div>
              <b>
                Preview for <span className="mono">{plan.workflow_path}</span>
              </b>
              <small className="mono">
                Digest: {plan.preview_digest.slice(0, 16)}… · Offline policy:{" "}
                {plan.offline_policy}
              </small>
            </div>
          </div>

          {plan.warnings.length > 0 && (
            <div style={{ display: "grid", gap: "6px" }}>
              {plan.warnings.map((w, i) => (
                <div
                  key={`${w.code}-${i}`}
                  className={w.blocking ? "err" : "help"}
                  role={w.blocking ? "alert" : "note"}
                >
                  {w.blocking ? "Blocked: " : "Warning: "}
                  {w.job_id ? `[${w.job_id}] ` : ""}
                  {w.message}
                </div>
              ))}
            </div>
          )}

          <details className="run" open>
            <summary className="row" style={{ minHeight: "34px", padding: "4px 0" }}>
              <div>
                <b>Workflow diff</b>
                <small>
                  Moving {plan.selected_jobs.join(", ")} · Leaving{" "}
                  {plan.untouched_jobs.length
                    ? plan.untouched_jobs.join(", ")
                    : "no other jobs"}
                </small>
              </div>
              <ChevronDown size={15} />
            </summary>
            <pre>{plan.unified_diff || "No changes."}</pre>
          </details>

          {!hasBlockingWarning && (
            <div style={{ display: "grid", gap: "6px" }}>
              {hasAnyWarning && (
                <label className="allow" style={{ marginTop: 0 }}>
                  <input
                    type="checkbox"
                    disabled={!!busy}
                    checked={allowWarnings}
                    onChange={(e) => setAllowWarnings(e.target.checked)}
                  />
                  <span>I reviewed the warnings and still want to apply this switch.</span>
                </label>
              )}
              <label className="allow" style={{ marginTop: 0 }}>
                <input
                  type="checkbox"
                  disabled={!!busy}
                  checked={digestConfirmed}
                  onChange={(e) => setDigestConfirmed(e.target.checked)}
                />
                <span>
                  I approve digest{" "}
                  <span className="mono">{plan.preview_digest.slice(0, 12)}</span>{" "}
                  and want Priism Actions to update this workflow file.
                </span>
              </label>
            </div>
          )}

          <div className="btn-row">
            <button
              className="btn primary small"
              disabled={
                !!busy ||
                hasBlockingWarning ||
                !digestConfirmed ||
                (hasAnyWarning && !allowWarnings)
              }
              onClick={() => void applyPlan()}
            >
              {busy === "apply" ? "Applying…" : "Approve & apply"}
            </button>
            <button
              className="btn secondary small"
              disabled={!!busy}
              onClick={() => {
                setPlan(null);
                setDigestConfirmed(false);
                setAllowWarnings(false);
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}

      {error && (
        <div className="err" role="alert">
          {error}
        </div>
      )}
      {notice && (
        <div className="lede" role="status">
          {notice}
        </div>
      )}

      <div className="label" style={{ marginTop: "6px" }}>
        Active switches
      </div>
      {activeSwitches.length === 0 ? (
        <p className="help">
          No active job switches yet. When you move a job to Priism Actions, it
          appears here with one-click rollback.
        </p>
      ) : (
        activeSwitches.map((record) => (
          <div key={record.switch_id} className="output">
            <div className="row" style={{ minHeight: "38px", padding: 0 }}>
              <div>
                <b className="mono">{record.workflow_path}</b>
                <small>
                  Jobs: {record.moved_jobs.map((j) => j.job_id).join(", ")} ·{" "}
                  {formatTime(record.updated_at)}
                </small>
              </div>
              <button
                className="btn secondary small"
                disabled={!!busy}
                onClick={() => void rollback(record)}
              >
                <RotateCcw size={14} />
                {busy === `rollback-${record.switch_id}`
                  ? "Rolling back…"
                  : "Roll back"}
              </button>
            </div>
          </div>
        ))
      )}
    </section>
  );
}
