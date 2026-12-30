# Priism Actions reference

Setup, commands and limits in detail. For an overview, see the [README](../README.md).

The desktop app runs a supported subset of GitHub Actions workflows from a pinned commit. The [Priism Linux adapter](../adapters/priism/) watches Git directly, reports commit statuses, checks pull requests and deploys eligible main builds to Cloudflare. It uses a separate systemd timer and release controls.

## Desktop support

- **Linux** uses a systemd user service and Bubblewrap for built-in checks and approved scripts. The optional Windows guest runs through SSH.
- **Windows 11** checks source files, and runs the Windows jobs of repositories you trust. See [Windows jobs on Windows](#windows-jobs-on-windows). Going online also starts the worker each time you sign in, until you pause. Uninstalling keeps your settings in `%LOCALAPPDATA%\dev.strangesystems.priism-actions`. In PowerShell, add `| Out-Host` to a command to wait for its output.
- **macOS on Apple Silicon** has an experimental source-only path. The Rust worker reads regular files in the downloaded archive and parses JSON without extracting files or running project scripts. It rejects archives that reach 512 MiB expanded and JSON files over 8 MiB. It runs through the current sign-in session. Go online again after signing in. Native installation and recovery still need verification.

Build on the target OS with GitHub CLI, the Tauri build prerequisites, Rust and Node.js installed. Run `npm ci` and `npm run tauri -- build`. Windows targets NSIS, macOS targets DMG and Linux targets a Debian package. Sign in to github.com using GitHub CLI. On Windows and macOS, enter an owner or repository and select **Go online** for built-in checks.

## Getting started on Linux

1. Install the amd64 Debian package, or build from source below. Open **Priism Actions**. The app uses the active github.com account in GitHub CLI. If needed, click **Sign in with GitHub**, finish the terminal and browser flow, then click **Refresh account**.
2. Your username appears automatically. Enter an organization you belong to instead, or type `owner/repository` to watch just one project. Priism Actions watches one scope at a time.
3. Pick a job limit preset (available on both Linux and Windows: 1 CPU / 2 GiB, 2 CPU / 4 GiB, or 4 CPU / 8 GiB, with a 900-second timeout). Choose automatic checks. The default runs built-in source checks only.
4. Click **Go online**. The first scan records the current commits. It does not download every project. Use the repository search to run an immediate check. Expand any result to see its output.
5. Close the window. The service stays online and starts with the user session. **Pause & edit** stops the service and disables automatic startup. To migrate to an organization, pause, replace the username with the organization name and go online again. Switching scope replaces the local watch list and history.

If GitHub CLI needs an unlocked desktop keyring, discovery may have to wait until you sign in. You can open the app to see connection errors. Keep the installed executable in place while the service is enabled. Pause before uninstalling.

## What runs on Linux

- About once a minute, including during jobs, one GitHub GraphQL query per 100 projects reads default-branch commit IDs. Search the repository list to see why a visible project was excluded (archived, fork, no default branch or missing admin access). GitHub permissions can hide repositories entirely. A complete empty scan clears the queue. An incomplete scan pauses dispatch until discovery succeeds.
- A newly discovered repository or changed commit enters the queue. If several commits arrive, the latest observed revision wins. One job runs at a time. The worker keeps scanning during a job and saves newer revisions separately. The dashboard flags scans more than two minutes old. Recent checks records observed revisions that were superseded or cancelled before launch. Revisions between polls can still be missed.
- All projects get built-in source checks by default. These check that files exist, run Bash syntax checks on .sh files and parse strict JSON files. A pass says nothing about application behavior. Files that use nonstandard JSON extensions such as comments may fail.
- Trusted repositories enables automatic scripts and workflows for selected GitHub repository IDs. Changes to visibility or loss of access revoke individual grants. Trusted owner covers all eligible repositories, including public and future ones. Choose it only if you trust everyone who can update those default branches. After upgrading from the private-scripts checkbox, select a trust mode again. Older settings default to built-in checks. A root-level `priism-actions.sh` runs through `/bin/sh -e` and takes precedence over `.github/workflows/`. Otherwise, on each new commit, Priism Actions inspects every `.github/workflows/*.{yml,yaml}` file and runs the Linux jobs of every workflow that a push to the default branch starts. Workflows with `paths` filters always run because Priism Actions does not check which files changed. Once a workflow has moved jobs here, only those run. Jobs for other systems, and jobs that wait for them, are shown as skipped; the result lists skipped workflows and why. Automatic Linux workflow runs stay offline (no network during prep). A repository with no Linux workflow that can run by itself gets the built-in source check along with the skip notes. A manual Linux run authorizes the selected commit's script or workflows even in a public repository. Review it first. Manual queue requests trigger a fresh GitHub scan. Unused approval expires after 15 minutes or when the worker restarts. A rename, a new revision or a visibility change invalidates approval.
- Recent checks shows what each result covers. For a Linux script that only runs tests, put `# priism-stage: tests` on the first line of `priism-actions.sh`. The dashboard uses its exit status as the test result. A failure shows build and deployment as blocked. Use this label only for test-only scripts. Other scripts and Windows adapters report their overall exit status, with individual stages marked unknown. Older results also show unknown stages.

The Linux shell can use tools under /usr. No dependency downloads, persistent caches or home-directory tools are available in a job. The source is a GitHub archive pinned to one commit, without Git history. The following example works with standard-library Python tests.

```sh
set -eu
python3 -I -m unittest discover -s tests
```

## What a workflow can use

Priism Actions reads the whole workflow before it starts anything. If a job needs something it cannot do, it says what and where.

- **Expressions:** `${{ }}` works in commands, `env`, `with`, names, `if` and job `outputs`. The `github`, `env`, `inputs`, `matrix`, `needs`, `steps`, `job` and `runner` values work, along with `contains`, `startsWith`, `endsWith`, `format`, `join`, `toJSON` and `fromJSON`. `hashFiles`, `vars` and most of `github.event` do not.
- **Passing values on:** steps can write to `GITHUB_OUTPUT`, `GITHUB_ENV`, `GITHUB_PATH` and `GITHUB_STEP_SUMMARY`. Jobs can pass outputs to the jobs that need them.
- **Actions:** `actions/checkout`, `setup-python`, `setup-node`, `setup-go`, `astral-sh/setup-uv`, `taiki-e/install-action`, `upload-artifact` and `download-artifact`, and `dtolnay/rust-toolchain`. Priism Actions does their work itself and never downloads or runs an action's code.
- **Caches:** `actions/cache` and `Swatinem/rust-cache` steps pass without restoring or saving anything. The job still works, but takes longer. This stops one job leaving something bad for the next.
- **Secrets:** never given to a job. A job that asks for one, or for `github.token`, does not start.
- **Pull requests:** whoever opens one picks its branch name. If the name has characters a shell could run as code, a command that includes it is not run.

`github.run_id` and `github.run_number` are the time the run started, because GitHub's own counter is not available here.

To see how many real workflows this version can run, use `scripts/workflow-corpus.py`. It plans about 200 from well-known public projects and runs none of them.

## Desktop workflow picker, live progress and pre-flight checks

When you approve a manual run on Linux or Windows in the desktop app:

- **Workflow picker:** lists every `.github/workflows/*.{yml,yaml}` file found at the reviewed commit. Leave it on **Automatic** to run all matching push workflows, or pick one workflow to run only that file (bypassing `priism-actions.sh` precedence and push-trigger filters while still enforcing host OS matching).
- **Pre-flight checks:** when you pick a workflow, Priism Actions checks required tools (Python, Node, Rust, Go, uv and CLI tools), shells and sandbox availability before launch, showing missing items inline.
- **Live progress:** while a workflow runs, the worker atomically updates `<state_dir>/active-progress.json` on job/step state changes and throttled output chunks (every 250 ms). The desktop app watches that file and streams `workflow-progress` events into the **Live run** panel with a job/step timeline and collapsible live log tail. Opening the app mid-run reads the current snapshot immediately. Stale progress files are cleared on completion and worker recovery.

## Moving a job off GitHub

Running a workflow here does not stop GitHub from running it too. To move a job, use the **Move jobs off GitHub** panel in the desktop app (pick a local repository folder, select workflows and jobs, review the diff and warnings, confirm the preview digest, then apply or roll back active switches in one click), or run the CLI commands directly:

```sh
priism-actions --workflow-migrate preview --workflow-file .github/workflows/ci.yml --jobs lint --required-check "NAME"
priism-actions --workflow-migrate apply --workflow-file .github/workflows/ci.yml --jobs lint --required-check "NAME" --approve PREVIEW_DIGEST
priism-actions --workflow-migrate rollback --workflow-file .github/workflows/ci.yml --switch-id SWITCH_ID --approve
```

These commands edit the file on your disk only. Nothing changes on GitHub until you commit and push it.

- The moved job gets an `if: false` guard with a `priism-actions:routed=local` comment. GitHub skips it. Priism Actions reads the comment, restores the original condition and runs that job. Once a workflow has a moved job, Priism Actions runs only the moved ones.
- If your computer is off, the job waits. When it is back, Priism Actions checks the latest commit. It never falls back to GitHub.
- List every required status check with `--required-check`. Priism Actions cannot look them up. GitHub counts a skipped job as successful, so moving a required check would let pull requests merge untested. Priism Actions refuses.
- Priism Actions also refuses deployments, jobs that use secrets or write permissions, and jobs whose `needs` would be split between GitHub and your computer.
- Rollback restores the original file exactly. It refuses if the file has changed since the switch.

## Reviewing GitHub Actions usage

Select **Review usage** in the app, or run:

```sh
priism-actions --usage-review OWNER
priism-actions --usage-review OWNER/REPOSITORY --days 7 --json
```

It reads the last 30 days of run history and shows runs, triggers and measured time for each repository and workflow, with hosted and self-hosted time apart. Time spent waiting for a machine is not counted. These are not billed minutes.

It also points out patterns worth a look, with links to the runs: automated commits that keep starting another workflow, repeat runs on files that already passed, two workflows running the same steps, scheduled runs with nothing new, and workflows that almost always fail. Being busy is not a reason to be listed. It never changes anything on GitHub. It makes about one request per run, so a busy account takes a few minutes.

## Windows jobs on Windows

On Windows 11, `--workflow-run` runs a workflow's Windows jobs on this computer, each in a jail:

```sh
priism-actions --workflow-run --git PATH REVISION --job JOB --approve
```

The jail is a Windows app container, started with Microsoft's open-source [MXC](https://github.com/microsoft/mxc) library. It needs no administrator rights or virtual machine. A job gets a temporary checkout and profile folder, and can read Windows, installed programs and the tools it uses. It cannot open your files or reach other programs or devices on your network. While it runs, its folder appears as an extra drive.

- **Downloads:** a job has no internet unless you add `--allow-network`. Nothing it downloads is kept for the next job.
- **Bash:** `bash` and `sh` steps need Git for Windows 2.98 or newer in the jail.
- **File names:** a job cannot open, list or change your files. If it already knows a full path, it can tell whether that file exists.
- **No jail, no run:** if the jail cannot start, the step does not run, and the job says why.
- **Not for strangers' code:** the jail shares Windows itself with you, so a serious Windows flaw could let a job out.

**To run without the jail, add `--unsandboxed`.** The job then runs as your Windows account and can reach your files and the network. Only use it for projects you trust.

Either way, each step gets CPU, memory, process and time limits (configured by the Windows job limit preset in the app or explicit `ResourceLimits`), and anything it leaves running is ended. Your environment variables stay out of it.

Steps use PowerShell 7 unless the workflow names another shell, as on GitHub. `powershell`, `cmd`, `bash` and `sh` also work. Bash comes from Git for Windows. Install the Python, Node and Rust versions the workflow asks for. If one is missing, the job stops before it starts and lists it. Linux and macOS jobs in the same workflow are reported as having no host here.

In the desktop app, choose **Trusted repositories** or **Trusted owner** under Automatic checks. On each new commit, trusted repositories run the Windows jobs of every workflow that a push to the default branch starts, whatever its file is called. The result lists the workflows that were left out and why. A workflow with `paths` filters always runs, because Priism Actions does not check which files changed. These runs always use the jail, with internet access so they can download packages. They get no access to your files, to other programs on this computer or to your network. Once a workflow has moved jobs here, only those run. Jobs for other systems, and jobs that wait for them, are shown as skipped. A repository with no Windows job gets the source check. To run one commit of any repository, find it in the list and select **Run jobs**.

## Optional Windows VM

Windows runs are manual. They require a trusted guest with OpenSSH, tar and a writable home directory. The guest uses its own CPU and memory settings and may have network access and persistent credentials. It does not get the Linux sandbox. **Only approve trusted Windows commits.**

1. Confirm key-based SSH and SCP work, and verify the guest host key on the Linux machine.
2. Copy [the example adapter](../adapters/windows-ssh) to `~/.config/priism-actions/windows-ssh`. Make it executable. Create an executable `~/.config/priism-actions/windows` wrapper using local settings like the example below. Omit the unit for an always-on guest.
3. Commit a root-level `priism-actions.cmd` to a trusted project. Return a nonzero exit code on failure. Search for the project and choose **Windows**. The guest starts on demand if a unit is configured. Only the selected commit archive is copied. The adapter removes its temporary directory on normal exit.

```sh
#!/bin/sh
export PRIISM_WINDOWS_HOST=builder@127.0.0.1
export PRIISM_WINDOWS_PORT=2222
export PRIISM_WINDOWS_KEY="$HOME/.ssh/windows_builder"
export PRIISM_WINDOWS_UNIT=windows-build.service
exec "$HOME/.config/priism-actions/windows-ssh" "$@"
```

If the VM has an idle shutdown timer, have it treat a held lock at `$XDG_RUNTIME_DIR/priism-actions-windows.lock` as activity. The adapter waits up to three minutes for SSH. The host stops waiting after 15 minutes. A broken SSH connection or host shutdown can leave a process or directory in the guest. Check it before retrying. Priism Actions does not automatically replay interrupted Windows jobs.

## Reliability and privacy

The service saves the queue, current revisions and up to 12 recent results under `~/.local/state/priism-actions` in a user-only directory. Repositories are tracked by GitHub ID. GitHub credentials stay with the CLI. Logs are local plaintext. Avoid printing secrets. The app uses a service definition at `~/.config/systemd/user/priism-actions.service`.

GitHub discovery errors delay the next scan with increasing waits up to eight minutes. The worker keeps its prior queue and pauses dispatch until discovery succeeds with the same GitHub identity. Linux download and launch errors get three retries. Failing tests stay failed until another change or manual run. After a worker restart, interrupted automatic checks share the same three-retry limit. Keep checks safe to repeat. Interrupted manual jobs require a new approval. History distinguishes interruptions from expired approvals.

Linux jobs run inside Bubblewrap with private network and process namespaces, a cleared environment, temporary workspace, minimal devices and read-only access to /usr and the input archive. They share the host kernel. This is for trusted projects, not hostile code. The systemd job limits are five minutes, 128 tasks, no swap and the selected CPU and RAM budget. Downloads are limited to 128 MiB compressed and 90 seconds. Logs are capped at 32 KiB per stream. These limits apply to the Linux job, not the desktop app or the Windows guest.

## Linux terminal commands

```sh
# Start with built-in checks only
priism-actions --enable OWNER
# Or allow automatic scripts in selected projects
priism-actions --enable OWNER --trust-repos OWNER/ONE OWNER/TWO
# Or trust all eligible repositories, including public and future ones
priism-actions --enable OWNER --trust-owner
# Queue a trusted revision from the most recent scan
priism-actions --queue OWNER/REPOSITORY linux
priism-actions --queue OWNER/REPOSITORY windows
# Cancel a waiting job
priism-actions --cancel OWNER/REPOSITORY
systemctl --user status priism-actions
journalctl --user -u priism-actions
priism-actions --pause
```

For a separate one-off Linux check with permission to execute the project script, run `priism-actions --check=OWNER/REPOSITORY`. It shares the worker’s job lock and returns a busy error if another job is running.

## Rehearse a locked Node build on Linux

From a source checkout of Priism Actions, run `scripts/check-node-build.sh /path/to/trusted/project REVISION`. Use a trusted commit with a version 2 or 3 npm lockfile and lint, typecheck, test and build scripts. Select the project's Node and npm versions on your PATH first.

This development check takes the same job lock as the runner. It uses its own test budget of up to four CPUs, 4 GiB and 15 minutes per phase. The networked step sees only the package manifests and downloads public npm dependencies with SHA-512 integrity and install scripts disabled. The second step mounts that cache read-only, unpacks the pinned Git archive and runs a clean install and each check offline. A failure blocks the remaining steps. The script reports stage times and discards temporary inputs, logs and build outputs on exit. Browser checks, release inputs and deployment require separate verification.

Run `scripts/test-node-build.sh` to check a successful build, failure at each stage, lockfile rejection and cleanup with a disposable project.

## Build and test on Linux

Use recent Rust, Node.js 22.12+ or 24, npm, the [Tauri Linux prerequisites](https://v2.tauri.app/start/prerequisites/), GitHub CLI, Python 3, Bash, GNU tar, gzip, util-linux, systemd and Bubblewrap. The login button uses x-terminal-emulator. Tests need a working systemd user session and Bubblewrap user namespaces. The optional Windows adapter needs OpenSSH client tools.

```sh
npm ci
npm run build
(cd src-tauri && cargo test)
npm run tauri -- build --bundles deb
```

After building, run `scripts/test-queue-storage.sh` to check recovery from a full filesystem and a damaged queue. It runs the worker offline in a private Linux mount namespace with 1 MiB of temporary storage.

Install the package from `src-tauri/target/release/bundle/deb/`. Use `npm run tauri -- dev` for development. Enabling the service uses the path of the executable that started it. Pause a development service before replacing or cleaning its binary.

To compare discovery with GitHub's REST inventory, sign in with GitHub CLI and run `cargo test compare_inventory -- --ignored --nocapture` in `src-tauri`. This read-only test uses your personal account by default. Set `PRIISM_TEST_ORG` to a test organization login to check that organization instead. It prints counts and compares eligible IDs and excluded names.

The design and build setup adapt [KeyHandoff](https://github.com/junovhs/keyhandoff). See [NOTICE](../NOTICE) and the [Apache 2.0 license](../LICENSE).
