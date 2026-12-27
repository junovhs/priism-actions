import { useEffect, useState, useRef } from "react";
import { createRoot } from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import {
  Cpu,
  GitBranch,
  Triangle,
  Play,
  Pause,
  Terminal,
  CircleCheck,
  CircleX,
} from "lucide-react";
import { trackSheen, stagger } from "./motion";
import { Presence } from "./Presence";
import "./styles.css";

type Run = { sha: string; passed: boolean; log: string };
function App() {
  const [user, setUser] = useState(""),
    [error, fail] = useState(""),
    [repo, edit] = useState(localStorage.repo || "");
  const [level, select] = useState(Number(localStorage.level) || 0),
    [online, toggle] = useState(false),
    [busy, working] = useState(false);
  const [last, show] = useState<Run>(),
    [time, stamp] = useState(""),
    [loading, load] = useState(true);
  const lock = useRef(false),
    prev = useRef("");
  async function account() {
    load(true);
    fail("");
    try {
      const name = await invoke<string>("account");
      setUser(name);
      if (!repo) edit(name + "/");
    } catch {
      fail("Sign in with GitHub CLI, then refresh your account.");
    } finally {
      load(false);
    }
  }
  useEffect(() => {
    void account();
    stagger(document.querySelector("main"));
    return trackSheen();
  }, []);
  async function run(force = false) {
    if (lock.current) return;
    lock.current = true;
    working(true);
    fail("");
    localStorage.repo = repo;
    localStorage.level = String(level);
    try {
      const result = await invoke<Run | null>("check", {
        repo,
        level,
        previous: force ? "" : prev.current,
      });
      if (result) {
        show(result);
        prev.current = result.sha;
      }
      stamp(new Date().toLocaleTimeString());
    } catch (e) {
      fail(String(e));
      toggle(false);
    } finally {
      working(false);
      lock.current = false;
    }
  }
  useEffect(() => {
    if (!online) return;
    void run();
    const id = setInterval(() => void run(), 30000);
    return () => clearInterval(id);
  }, [online]);
  const ready =
    !!user && /^[a-zA-Z0-9_.-]+\/[a-zA-Z0-9_.-]+$/.test(repo) && !busy;
  return (
    <main>
      <header>
        <Triangle size={20} fill="#d4ccff" strokeWidth={0} />
        Priism Actions
        <span className="account mono">
          {user ? "@" + user : loading ? "Connecting…" : "Signed out"}
        </span>
      </header>
      <section className="intro">
        <div className="eyebrow mono">
          <i className={online ? "live" : ""} />
          {online ? "ONLINE" : "OFFLINE"} · LINUX
        </div>
        <h1 className="display">
          {busy
            ? "Checking the latest commit…"
            : online
              ? "Watching for changes"
              : "Run checks on this computer"}
        </h1>
        <p className="lede">
          {online
            ? "Checking the default branch every 30 seconds while the app is open."
            : "Choose a trusted repository and set a limit for each job."}
        </p>
      </section>
      <Presence show={!user && !loading}>
        <div className="btn-row">
          <button
            className="btn primary"
            onClick={() => invoke("login").catch((e) => fail(String(e)))}
          >
            Sign in with GitHub
          </button>
          <button className="btn secondary" onClick={account}>
            Refresh account
          </button>
        </div>
      </Presence>
      <section>
        <label className="label" htmlFor="repo">
          GitHub repository
        </label>
        <div className="search">
          <GitBranch size={17} />
          <input
            id="repo"
            value={repo}
            disabled={busy || online}
            placeholder="owner/repository"
            onChange={(e) => {
              edit(e.target.value.trim());
              show(undefined);
              prev.current = "";
              stamp("");
              fail("");
            }}
          />
        </div>
        <p className="help">
          Only use code you trust. A commit can run its own priism-actions.sh
          script.
        </p>
      </section>
      <section>
        <div className="label">
          <Cpu size={16} />
          Job limits
        </div>
        <div className="segmented">
          {[1, 2, 4].map((n, i) => (
            <button
              key={i}
              disabled={busy || online}
              aria-pressed={i === level}
              className={i === level ? "pick" : ""}
              onClick={() => select(i)}
            >
              {n} CPU · {n} GiB
            </button>
          ))}
        </div>
      </section>
      <div className="btn-row">
        <button
          className="btn primary grow"
          disabled={!online && !ready}
          onClick={() => toggle(!online)}
        >
          {online ? (
            <>
              <Pause size={16} />
              Stop watching
            </>
          ) : (
            <>
              <Play size={16} />
              Go online
            </>
          )}
        </button>
        <button
          className="btn secondary"
          disabled={!ready}
          onClick={() => run(true)}
        >
          Run once
        </button>
      </div>
      <Presence show={!!error}>
        <div role="alert" className="err">
          {error}
        </div>
      </Presence>
      <section className="output" aria-live="polite">
        <div className="label">
          <Terminal size={16} />
          Latest check
          <span className="account mono">{time && "Checked " + time}</span>
        </div>
        {last && (
          <div className={"result mono " + (last.passed ? "ok" : "bad")}>
            {last.passed ? <CircleCheck size={16} /> : <CircleX size={16} />}
            {last.passed ? "Passed" : "Failed"} · {last.sha.slice(0, 9)}
          </div>
        )}
        <pre>
          {last?.log ||
            (busy
              ? "Reading source from GitHub…"
              : "No output yet. Run once to test this setup.")}
        </pre>
      </section>
      <footer className="help">
        Jobs have no network access. Stopping the watch lets the current job
        finish.
      </footer>
    </main>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
