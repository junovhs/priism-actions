#!/usr/bin/env python3
"""Shows how many real GitHub workflows this version could run, and what stops the rest.

    python scripts/workflow-corpus.py fetch FOLDER         download them (needs gh)
    python scripts/workflow-corpus.py plan FOLDER PROGRAM  plan each one, run nothing

It depends on other people's projects and on the internet, so it is not a check that
passes or fails. The project list comes from wrkflw's conformance scripts
(https://github.com/bahdotsh/wrkflw), MIT License, Copyright (c) 2025 Gokul.
"""

import base64
import collections
import json
import pathlib
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

REPOS = """
    pallets/itsdangerous pallets/markupsafe pallets/click psf/requests sharkdp/hyperfine
    sharkdp/bat sharkdp/fd BurntSushi/ripgrep astral-sh/ruff tokio-rs/tokio
    serde-rs/serde clap-rs/clap expressjs/express vitejs/vite prettier/prettier
    golang/go cli/cli nektos/act denoland/deno rust-lang/rustlings chalk/chalk
    sindresorhus/ky rust-lang/log dtolnay/itoa tj/commander.js spf13/cobra fatih/color
    pallets/flask encode/httpx sindresorhus/execa urfave/cli BurntSushi/memchr
    go-chi/chi lib/pq go-sql-driver/mysql jazzband/django-redis dtolnay/anyhow
    python-attrs/attrs encode/starlette pytest-dev/pluggy psf/black gin-gonic/gin
    labstack/echo jackc/pgx redis/go-redis tokio-rs/bytes serde-rs/json rust-lang/regex
    uuidjs/uuid yargs/yargs koajs/koa
""".split()


def api(path):
    out = subprocess.run(["gh", "api", path], capture_output=True)
    return None if out.returncode else json.loads(out.stdout)


def fetch(root, repo):
    folder = root / repo.replace("/", "__")
    entries = api(f"repos/{repo}/contents/.github/workflows") or []
    files = [e for e in entries if e["name"].endswith((".yml", ".yaml"))]
    for entry in files[:12]:
        found = api(f"repos/{repo}/contents/{entry['path']}")
        if found:
            folder.mkdir(parents=True, exist_ok=True)
            (folder / entry["name"]).write_bytes(base64.b64decode(found["content"]))


def plan(program, path):
    args = [program, "--workflow-plan", "--file", str(path), "--json"]
    out = subprocess.run(args, capture_output=True)
    try:
        return path, json.loads(out.stdout)
    except ValueError:
        return path, None


def report(root, program):
    paths = [p for p in root.rglob("*") if p.suffix in (".yml", ".yaml")]
    with ThreadPoolExecutor(8) as pool:
        plans = list(pool.map(lambda p: plan(program, p), paths))
    jobs = ready = workflows = 0
    reasons = collections.Counter()
    for path, result in plans:
        if result is None:
            print("no plan:", path)
            continue
        workflows += result["launchable"]
        errors = [d for d in result["diagnostics"] if d["severity"] == "error"]
        # A matrix job counts once, however many runs it makes.
        groups = collections.defaultdict(set)
        for job in result["jobs"]:
            name = job["template_job_id"] or job["id"]
            groups[name] |= {name, job["id"]}
        for ids in groups.values():
            jobs += 1
            blocked = {d["message"] for d in errors if d["job_id"] in ids}
            ready += not blocked
            reasons.update(blocked)
    print(f"{ready} of {jobs} jobs have nothing in the job itself that stops them.")
    print(f"{workflows} of {len(paths)} workflows can run whole.")
    print("\nWhat stops the most jobs:")
    for reason, count in reasons.most_common(25):
        print(f"{count:4}  {reason}")


if len(sys.argv) == 3 and sys.argv[1] == "fetch":
    with ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda r: fetch(pathlib.Path(sys.argv[2]), r), REPOS))
elif len(sys.argv) == 4 and sys.argv[1] == "plan":
    report(pathlib.Path(sys.argv[2]), sys.argv[3])
else:
    sys.exit(__doc__)
