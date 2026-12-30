"""Trusted Cloudflare publisher for the Priism Actions Linux adapter."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path
from urllib.parse import quote
import re
import shutil
import subprocess as sp
import tempfile
import time

ROOT = Path(__file__).resolve().parent
STATE = ROOT / "state"
WRANGLER = ROOT / "tools/node_modules/.bin/wrangler"
REPO = "junovhs/priism"
TARGETS = {
    "app": ("priism", "https://priism.strangesystems.dev/app.js", "dist/priism-unified/app.js"),
    "lab": ("priism-option-d-lab", "https://priism-option-d-lab.junovhs.workers.dev/phone.js", "live/phone.js"),
}


def read(*args, cwd=ROOT, timeout=60):
    return sp.check_output(args, cwd=cwd, text=True, timeout=timeout).strip()


def save(path, data):
    tmp = path.with_suffix(".new")
    tmp.write_text(json.dumps(data, indent=2) + "\n")
    tmp.replace(path)


def current(kind):
    name = TARGETS[kind][0]
    rows = json.loads(read(WRANGLER, "deployments", "list", "--name", name, "--json"))
    latest = max(rows, key=lambda row: row["created_on"])
    versions = latest["versions"]
    if len(versions) != 1 or versions[0]["percentage"] != 100:
        raise RuntimeError("Unexpected split deployment. Check Cloudflare before releasing.")
    return versions[0]["version_id"]


def live_bytes(kind):
    return sp.check_output(["curl", "-fsS", "--max-time", "15", "--compressed",
                            TARGETS[kind][1] + "?verify=" + str(time.time_ns())])


def verified(kind, digest, attempts=12):
    for i in range(attempts):
        try:
            if hashlib.sha256(live_bytes(kind)).hexdigest() == digest:
                return True
        except sp.CalledProcessError:
            pass
        if i + 1 < attempts:
            time.sleep(5)
    return False


def verify_assets(directory):
    """Wait for Cloudflare to serve every file, including lazy-loaded chunks."""
    assets = directory / "dist/priism-unified"
    def matches(path):
        url = "https://priism.strangesystems.dev/" + quote(path.relative_to(assets).as_posix())
        response = sp.run(["curl", "--compressed", "-fsSL", "--max-time", "20",
                           "--proto-redir", "=https", url], stdout=sp.PIPE, stderr=sp.DEVNULL)
        return response.returncode == 0 and response.stdout == path.read_bytes()

    pending = [path for path in assets.rglob("*") if path.is_file()]
    if not pending:
        raise RuntimeError("Empty asset directory")
    count = len(pending)
    with ThreadPoolExecutor(max_workers=5) as workers:
        for delay in (0, 5, 10, 15, 30):
            time.sleep(delay)
            pending = [path for path, ok in zip(pending, workers.map(matches, pending)) if not ok]
            if not pending:
                print(count, "live assets verified", flush=True)
                return
    raise RuntimeError(f"{len(pending)} live assets could not be verified")


def guard(sha):
    if (STATE / "paused").exists():
        raise RuntimeError("Paused locally")
    if read("gh", "variable", "get", "DEPLOY", "-R", REPO) != "on":
        raise RuntimeError("DEPLOY is off")
    if read("gh", "api", "repos/" + REPO, "-q", ".private") != "true":
        raise RuntimeError("Repository visibility changed")
    active = read("gh", "api", "repos/" + REPO + "/actions/workflows",
                  "-q", '.workflows[] | select(.state=="active") | .path')
    if any(name in active.splitlines() for name in [".github/workflows/app.yml", ".github/workflows/lab.yml"]):
        raise RuntimeError("GitHub Actions deployment workflow still active")
    if read("git", "-C", "source", "ls-remote", "origin", "refs/heads/main").split()[0] != sha:
        raise RuntimeError("Newer main detected. Skipping stale release.")


def stage(kind, build, directory):
    # Copy only the tested output. Do not pass job-controlled Wrangler settings,
    # environment files, plugins or symlinks into the authenticated process.
    source = build if kind == "app" else build / "lab"
    assets = "dist/priism-unified" if kind == "app" else "live"
    entry = "dist/priism-unified-worker.mjs" if kind == "app" else "worker.mjs"
    for path in source.rglob("*"):
        if path.is_symlink() or not (path.is_file() or path.is_dir()):
            raise RuntimeError("Invalid release file")
    shutil.copytree(source / assets, directory / assets)
    (directory / "code").mkdir()
    shutil.copyfile(source / entry, directory / "code/worker.mjs")
    if kind == "app":
        shutil.copyfile(ROOT / "app.jsonc", directory / "wrangler.jsonc")
    else:
        config = json.loads((ROOT / "lab.json").read_text())
        if config != json.loads((source / "wrangler.json").read_text()):
            raise RuntimeError("Lab settings changed. Review before releasing.")
        digest = (STATE / "read-hash").read_text().strip()
        if not re.fullmatch("[a-f0-9]{64}", digest):
            raise RuntimeError("Invalid Lab reader setting")
        config["vars"]["READ_HASH"] = digest
        save(directory / "wrangler.jsonc", config)
    return [WRANGLER, "deploy", "code/worker.mjs", "--config", "wrangler.jsonc", "--no-bundle"]


def upload(args, directory, timeout):
    # Wrangler includes variable values in its summary. Keep them out of the journal.
    result = sp.run(args, cwd=directory, timeout=timeout, text=True,
                    stdout=sp.PIPE, stderr=sp.STDOUT)
    output = result.stdout.replace((STATE / "read-hash").read_text().strip(), "[redacted]")
    if result.returncode:
        print(output[-2000:], flush=True)
        result.check_returncode()


def publish(kind, sha, build):
    ledger = STATE / (kind + "-release.json")
    pending = STATE / (kind + "-pending.json")
    last = json.loads(ledger.read_text())
    before = current(kind)
    if pending.exists():
        request = json.loads(pending.read_text())
        if before != request["previous"] and verified(kind, request["digest"], 3):
            if kind == "app":
                if request["sha"] != sha:
                    raise RuntimeError("Inspect the prior unconfirmed app release")
                verify_assets(build)
            save(ledger, dict(request, version=before))
            pending.unlink()
            if request["sha"] == sha:
                return
            last = json.loads(ledger.read_text())
        else:
            raise RuntimeError("Release outcome uncertain. Inspect pending record before retry.")
    if before != last["version"]:
        raise RuntimeError("Cloudflare version changed outside Priism Actions")
    with tempfile.TemporaryDirectory(dir=STATE) as tmp:
        directory = Path(tmp)
        command = stage(kind, build, directory)
        data = (directory / TARGETS[kind][2]).read_bytes()
        if sha[:8].encode() not in data:
            raise RuntimeError("Built revision does not match")
        digest = hashlib.sha256(data).hexdigest()
        upload(command + ["--dry-run"], directory, 120)
        if current(kind) != before:
            raise RuntimeError("Release superseded")
        guard(sha)
        request = dict(sha=sha, digest=digest, previous=before, time=int(time.time()))
        save(STATE / (kind + "-previous.json"), last)
        save(pending, request)
        try:
            upload(command + ["--message", "Priism Actions " + sha], directory, 300)
        except (sp.CalledProcessError, sp.TimeoutExpired):
            print("Checking Cloudflare after an interrupted deployment", flush=True)
        after = current(kind)
        if after == before or not verified(kind, digest) or current(kind) != after:
            raise RuntimeError("Live verification failed. Automatic republishing blocked.")
        if kind == "app":
            verify_assets(directory)
        save(ledger, dict(request, version=after))
        pending.unlink()
        print(kind, sha, "verified live", after, flush=True)
