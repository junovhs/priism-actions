#!/usr/bin/python3
"""Operator controls for the local Priism Actions service."""
import argparse
import datetime
import fcntl
import subprocess as sp
from pipeline import STATE, ROOT, load, save, read, current, verified
from release import WRANGLER, TARGETS

UNIT = "priism-actions-priism"
PAUSED = STATE / "paused"


def status():
    scan = load(STATE / "scan.json", {})
    print("Priism Actions for Priism", "paused" if PAUSED.exists() else "watching")
    print("Last scan", datetime.datetime.fromtimestamp(scan["time"]).astimezone(),
          "main", scan["main"][:8])
    for lane in ("review", "app", "lab"):
        job = load(STATE / (lane + ".json"), {})
        if job:
            print(lane, job["sha"][:8], job["status"], job.get("detail", ""))
            if job.get("log"):
                print(" ", job["log"])
        if lane in TARGETS:
            release = load(STATE / (lane + "-release.json"))
            print(" Last verified", release["sha"][:8], "Cloudflare", release["version"])
            if (STATE / (lane + "-pending.json")).exists():
                print(" Release not confirmed. Inspect Cloudflare before retrying.")
    sp.run(["systemctl", "--user", "list-timers", UNIT + ".timer", "--no-pager"])


def rollback(lane):
    with (STATE / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if not PAUSED.exists():
            raise SystemExit("Pause before rolling back.")
        ledger = STATE / (lane + "-release.json")
        last = load(ledger)
        previous = load(STATE / (lane + "-previous.json"))
        if not previous or last.get("previous") != previous["version"]:
            raise SystemExit("No verified previous release recorded.")
        if (STATE / (lane + "-pending.json")).exists() or current(lane) != last["version"]:
            raise SystemExit("Inspect Cloudflare. Live state differs from the recorded release.")
        sp.run([WRANGLER, "rollback", previous["version"], "--name", TARGETS[lane][0],
                "--yes", "--message", "Priism Actions rollback to " + previous["sha"]], check=True)
        if current(lane) != previous["version"] or not verified(lane, previous["digest"]):
            raise SystemExit("Verify the rollback in Cloudflare. Automation is paused.")
        save(ledger, previous)
        save(STATE / (lane + "-cursor.json"), dict(sha=previous["sha"]))
        print("Verified", previous["sha"], "Automation remains paused.")


parser = argparse.ArgumentParser()
parser.add_argument("action", nargs="?", default="status",
                    choices=["status", "pause", "resume", "run", "rollback"])
parser.add_argument("lane", nargs="?", choices=["review", "app", "lab"])
args = parser.parse_args()
if args.action == "status":
    status()
elif args.action == "pause":
    PAUSED.touch()
    print("Paused. A deployment already submitted to Cloudflare can still complete.")
elif args.action == "resume":
    PAUSED.unlink(missing_ok=True)
    sp.run(["systemctl", "--user", "enable", "--now", UNIT + ".timer"], check=True)
elif args.action == "rollback":
    if args.lane not in TARGETS:
        parser.error("rollback requires app or lab")
    rollback(args.lane)
else:
    if not args.lane or PAUSED.exists():
        parser.error("Choose a job and resume first.")
    sp.run(["/usr/bin/python3", "-u", ROOT / "pipeline.py", "--run", args.lane], check=True)
