#!/usr/bin/python3
"""Priism Actions Linux worker extension for junovhs/priism."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import subprocess as sp
import tempfile
import time

from release import ROOT, STATE, REPO, current, publish, read, save, verified

os.chdir(ROOT)
os.umask(0o077)
os.environ.update(PATH=f"{ROOT}/tools/bin:/usr/bin:/bin", WRANGLER_SEND_METRICS="false",
                  WRANGLER_HIDE_BANNER="true", GIT_TERMINAL_PROMPT="0")
BOARD = Path.home() / ".local/state/priism-actions/board.json"
LOGS = ROOT / "logs"
LAB_PATHS = ("scripts/swarm-lab/phone/", "src/unified/keyboard/")
LAB_FILES = {"src/unified/grow.ts", "src/unified/playing.ts", "src/unified/MediaCard.tsx",
             "src/unified/VaultMosaic.tsx", "src/lib/library-layout.ts", ".github/workflows/lab.yml"}


def git(*args):
    return read("git", "-C", "source", *args)


def load(path, default=None):
    return json.loads(path.read_text()) if path.exists() else default


def matches(lane, path):
    if path.endswith(".md"):
        return False
    if lane == "app":
        return not path.startswith(LAB_PATHS[0]) and path != ".github/workflows/lab.yml"
    return path.startswith(LAB_PATHS) or path in LAB_FILES


def run_job(log, seconds, *args):
    with log.open("ab") as stream:
        sp.run(["timeout", "-k", "20", str(seconds), *args], check=True, stdout=stream,
               stderr=sp.STDOUT, stdin=sp.DEVNULL)


def report(sha, lane, result, description):
    print(sha[:8], lane, result, description, flush=True)
    try:
        read("gh", "api", "-X", "POST", f"repos/{REPO}/statuses/{sha}", "-f",
             "context=Priism Actions / " + lane, "-f", "state=" + result, "-f",
             "description=" + description, "--silent", timeout=20)
    except (sp.SubprocessError, OSError):
        print("GitHub status update unavailable", flush=True)


def connector_pin(sha):
    workflow = git("show", sha + ":.github/workflows/app.yml")
    pins = re.findall(r"(?m)^ +CONNECTORS_REVISION: ([0-9a-f]{40}) *$", workflow)
    if len(pins) != 1:
        raise RuntimeError("Expected one pinned release input")
    pin = pins[0]
    if sp.call(["git", "-C", "private", "cat-file", "-e", pin + "^{commit}"],
               stderr=sp.DEVNULL):
        read("git", "-C", "private", "fetch", "--quiet", "origin", pin, timeout=180)
    return pin


def build(lane, sha, base, log, output, production):
    if lane == "app":
        if production and git("show", sha + ":wrangler.unified.jsonc") != (ROOT / "app.jsonc").read_text().strip():
            raise RuntimeError("Review Worker configuration change before deploying")
        run_job(log, 1900, "bash", "check-node-build.sh", ROOT / "source", sha)
    pin = connector_pin(sha) if production and lane == "app" else ""
    run_job(log, {"review": 300, "app": 1500, "lab": 900}[lane],
            "bash", "verify.sh", lane, sha, base, output, pin)
    if production and lane != "review":
        release = load(STATE / (lane + "-release.json"))
        if release["sha"] == sha and not (STATE / (lane + "-pending.json")).exists():
            if current(lane) != release["version"] or not verified(lane, release["digest"], 3):
                raise RuntimeError("Expected release is no longer live")
            return
        with log.open("a") as stream:
            print("Checks passed. Verifying deployment conditions.", file=stream)
        publish(lane, sha, output)


def process(lane, sha, base, key, production, force=False):
    path = STATE / (key + ".json")
    previous = load(path, {})
    if previous.get("sha") != sha or force:
        previous = {}
    if previous.get("status") == "success":
        return True
    if previous.get("retry", 0) > time.time():
        return False
    if production and lane != "review":
        release = load(STATE / (lane + "-release.json"))
        if not force and release["sha"] == sha and not (STATE / (lane + "-pending.json")).exists():
            save(path, dict(sha=sha, status="success", detail="Already live"))
            return True
    attempt = previous.get("attempt", 0) + 1
    log = LOGS / f"{key}-{sha[:12]}-{int(time.time())}.log"
    job = dict(sha=sha, base=base, attempt=attempt, status="running", log=str(log),
               started=int(time.time()))
    save(path, job)
    report(sha, lane, "pending", "Running locally on Linux")
    try:
        with tempfile.TemporaryDirectory(dir=STATE) as out:
            build(lane, sha, base, log, Path(out), production)
    except Exception as error:
        delay = (120, 600, 1800, 3600)[min(attempt - 1, 3)]
        detail = str(error) if isinstance(error, RuntimeError) else type(error).__name__
        print(key, detail, log, flush=True)
        job.update(status="failure", detail=detail, retry=int(time.time()) + delay)
        save(path, job)
        report(sha, lane, "failure", "Local check or release failed. See the Priism Actions worker log.")
        return False
    detail = "Checked and verified live" if production and lane != "review" else "Checks passed"
    job.update(status="success", detail=detail, finished=int(time.time()))
    save(path, job)
    report(sha, lane, "success", detail)
    return True


def main_head():
    # Reconcile the desktop worker's latest observation with origin to catch
    # pushes during an active job, missed scans, and service restarts.
    try:
        board = load(BOARD, {})
    except (ValueError, OSError):
        print("Desktop observations unavailable. Checking origin directly.", flush=True)
        board = {}
    seen = next((x["repo"]["sha"] for x in board.get("items", {}).values()
                 if x["repo"]["name"] == REPO), None)
    head = git("ls-remote", "origin", "refs/heads/main").split()[0]
    if not re.fullmatch("[0-9a-f]{40}", head):
        raise RuntimeError("Invalid main revision")
    if head != git("rev-parse", "origin/main"):
        git("fetch", "--quiet", "origin", "+refs/heads/main:refs/remotes/origin/main")
        head = git("rev-parse", "origin/main")
    # Builds use the pinned commit. Keep the worker's checkout in sync too.
    if git("rev-parse", "HEAD") != head:
        if git("branch", "--show-current") != "main" or git("status", "--porcelain"):
            raise RuntimeError("Worker checkout has local changes or is off main")
        git("merge", "--ff-only", "--quiet", head)
    save(STATE / "scan.json", dict(time=int(time.time()), main=head, observed=seen))
    return head


def check_main(head, manual):
    reviewed = STATE / "reviewed.json"
    base = load(reviewed)["sha"]
    if manual == "review" and base == head:
        base = load(STATE / "review.json", {}).get("base", base)
    if base != head or manual == "review":
        git("merge-base", "--is-ancestor", base, head)
        if not process("review", head, base, "review", True, manual == "review"):
            return False
        save(reviewed, dict(sha=head))
    successful = True
    for lane in ("app", "lab"):
        cursor = STATE / (lane + "-cursor.json")
        base = load(cursor)["sha"]
        force = manual == lane
        if base == head and not force:
            continue
        git("merge-base", "--is-ancestor", base, head)
        paths = git("diff", "--no-renames", "--name-only", "-z", base, head).split("\0")
        if force or any(matches(lane, p) for p in paths if p):
            if not process(lane, head, base, lane, True, force):
                successful = False
                continue
        save(cursor, dict(sha=head))
    return successful


def pull_requests():
    # PRs run without a credential, release inputs or any path to the publisher.
    rows = read("gh", "api", "--paginate", f"repos/{REPO}/pulls?state=open&per_page=100",
                "-q", '.[] | [.number,.head.sha,.base.sha] | @tsv')
    for row in rows.splitlines():
        number, sha, base = row.split()
        if not number.isdigit() or not all(re.fullmatch("[0-9a-f]{40}", s) for s in (sha, base)):
            raise RuntimeError("Bad pull request reference")
        key = "pr-" + number + "-" + base[:12]
        result = load(STATE / (key + "-app.json"), {})
        if result.get("sha") == sha and result.get("status") == "success":
            continue
        git("fetch", "--quiet", "origin", "refs/pull/" + number + "/head")
        if git("rev-parse", "FETCH_HEAD") != sha:
            continue
        if sp.call(["git", "-C", "source", "cat-file", "-e", base], stderr=sp.DEVNULL):
            git("fetch", "--quiet", "origin", base)
        if process("review", sha, base, key + "-review", False):
            process("app", sha, base, key + "-app", False)


def run():
    parser = argparse.ArgumentParser()
    parser.add_argument("--run", choices=["app", "lab", "review"])
    args = parser.parse_args()
    with (STATE / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if (STATE / "paused").exists():
            print("Paused")
            return
        head = main_head()
        ok = check_main(head, args.run)
        if not args.run:
            pull_requests()
        for log in LOGS.glob("*.log"):
            if log.stat().st_mtime < time.time() - 30 * 86400:
                log.unlink()
        if not ok:
            raise SystemExit(1)


if __name__ == "__main__":
    run()
