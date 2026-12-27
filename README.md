# Priism Actions

Run a trusted GitHub repository's checks on your own Linux computer. Pick a CPU and memory budget, go online and see the latest result in the desktop app. This early prototype runs independently of GitHub Actions.

## Try it

1. Install the amd64 Debian package or build from source below. The test machine runs Pop!_OS with a systemd user session and working Bubblewrap user namespaces.
2. Open Priism Actions. It uses your active GitHub CLI account for github.com. If needed, choose **Sign in with GitHub**, complete the CLI's browser flow in the terminal, then choose **Refresh account**.
3. Enter a repository you trust in the form `owner/repository`. Review its default branch and who can change it before enabling automatic checks.
4. Choose a limit. Each job gets 1, 2 or 4 CPU equivalents and the same number of GiB of RAM.
5. Choose **Run once** for one check. **Go online** checks immediately and polls every 30 seconds while the window is open. **Stop watching** lets the current job finish.

Only the latest observed default-branch commit runs. Intermediate pushes may be skipped. Changing the limit and selecting **Run once** reruns the same commit. The app remembers the repository and limit on this device. Reopening starts offline.

## Define a job

Commit a file named `priism-actions.sh` at the repository root. Use POSIX shell commands available under the host's /usr. For example, a project with Python standard-library tests could use the following.

```sh
set -eu
python3 -I -m unittest discover -s tests
```

The app fetches a GitHub archive pinned to the observed commit. It extracts the source into temporary memory-backed storage and runs `/bin/sh -e ./priism-actions.sh`. A zero exit status passes. This repository includes its own small smoke check. Without a script, the app only checks that files exist and checks shell syntax and JSON parsing where applicable. That fallback does not build or test your app.

The terminal equivalent uses the smallest budget.

```sh
priism-actions --check=OWNER/REPOSITORY
```

## Trust and limits

**Use only repositories and maintainers you trust.** Any change on a watched default branch can introduce executable code. Do not use this prototype for untrusted pull requests or as a production security boundary.

- The desktop process calls GitHub CLI outside the job. The job runs with a cleared environment, private process and network namespaces, temporary storage, a minimal /dev and read-only access to the host's /usr and source archive. It shares the host kernel. Tools installed only in your home directory are unavailable.
- Downloads are limited to 128 MiB compressed and 90 seconds. The job has five minutes, up to 128 tasks and no external network. The systemd user service applies the selected limits on supported hosts. The source and its extracted files count toward the resources required. There is no fallback to executing jobs directly on the desktop.
- One job runs at a time per app process. Output is capped at 32 KiB per stream and shown after completion. Avoid printing sensitive data. Closing the window stops polling. A started systemd job may finish after the window closes.
- No GitHub workflow YAML, GitHub check reporting, deployment credentials, shared queue, tray service, remote dashboard or automatic startup yet. Dependencies requiring network access need a different build environment.

## Build and test

Use a recent Rust toolchain, Node.js 22.12+ or 24, npm, the [Tauri Linux prerequisites](https://v2.tauri.app/start/prerequisites/), GitHub CLI, Python 3, Bash, GNU tar, gzip, util-linux, systemd and Bubblewrap. The login button uses x-terminal-emulator. Existing CLI sessions also work without opening a terminal.

```sh
npm ci
npm run build
cargo test --manifest-path src-tauri/Cargo.toml
npm run tauri -- build --bundles deb
```

Find the package under `src-tauri/target/release/bundle/deb/`. For development run `npm run tauri -- dev`. Integration tests actually start local jobs and require the systemd user session and Bubblewrap. They do not use GitHub.

## Credits

The desktop design and build setup adapt [KeyHandoff](https://github.com/junovhs/keyhandoff). See [NOTICE](NOTICE) for attribution. The local scheduler, GitHub CLI integration and job launcher are specific to this prototype.

Licensed under [Apache 2.0](LICENSE).
