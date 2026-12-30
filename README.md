# Priism Actions

**Run your real GitHub Actions jobs on your own computers.** Same workflow files, no hosted minutes, no virtual machine and no Docker.

Point Priism Actions at a commit. It reads the workflow you already have, runs its jobs on hardware you already own and shows you what happened, step by step. On Linux it ran a real project's CI from the original file and matched GitHub's result step for step.

## In production

Priism Actions checks and releases [Priism](adapters/priism/), a real app, from an ordinary Linux computer. It watches for new commits, runs the publication and browser checks, deploys to Cloudflare, then confirms the live files are the ones it tested. If a release goes wrong, you can put the last verified version back.

On December 30, 2026, GitHub Actions had an outage that delayed runs. Priism went from push to verified live in about seven minutes anyway.

This release service is built for Priism and runs separately from the desktop app described below.

## What it does

- **Runs your workflows as written.** It handles push, pull request, schedule and manual triggers, build matrices, expressions, values passed between steps and jobs, artifacts and headless browser jobs. If a job needs something it can't run yet, it tells you before anything starts.
- **Keeps jobs in their place.** Each job runs in its own jail, away from your personal files. Every job gets a temporary checkout, a clean environment and firm CPU, memory and time limits.
- **Moves jobs off GitHub one at a time.** Preview the exact change, approve it, and undo it whenever you like.
- **Shows where your minutes go.** Review 30 days of GitHub Actions usage and find the runs you don't need.
- **Works in the background.** The desktop app watches your repositories and checks new commits after you close the window.

## Where it runs

| | Status |
|---|---|
| **Linux** | Runs workflow jobs, each in a [Bubblewrap](https://github.com/containers/bubblewrap) jail |
| **Windows 11** | Runs workflow jobs, each in a Windows app container, with no administrator rights. The same kind of jail stopped all 16 break-in attempts in our tests while a real desktop app still built inside it. Automatic checks use it too |
| **macOS** | Checks source files today. Workflow jobs are planned |

**On Windows, leave automatic runs off for now.** A job allowed on the internet can also reach your local network when Windows treats that network as public.

The goal is simple: need a Mac job? Put Priism Actions on a Mac.

## Try it

You need [GitHub CLI](https://cli.github.com), Rust, Node.js and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```sh
npm ci
npm run tauri -- build
```

Install the package it builds, sign in with GitHub, choose what to watch and select **Go online**. Or run one job from the command line:

```sh
priism-actions --workflow-run --git PATH REVISION --job JOB --approve
```

Add `--allow-network` on Windows if the job downloads packages.

Priism Actions is young and built in the open. Use it for code you trust, and keep GitHub for pull requests from strangers.

## More

- [Reference](docs/REFERENCE.md): setup, every command, and the limits
- [Product direction](PRODUCT.md): why it exists and what comes next

Its design and build setup adapt [KeyHandoff](https://github.com/junovhs/keyhandoff). Parts of its workflow support come from [wrkflw](https://github.com/bahdotsh/wrkflw). See [NOTICE](NOTICE) and the [Apache 2.0 license](LICENSE).
