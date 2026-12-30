# Priism Actions worker for Priism

This is the Linux release service for Priism. The timer runs the service about a minute after the previous scan finishes. It checks the latest main revision directly with Git and records what the Priism Actions desktop worker observed. It also checks open pull requests. Only main can publish.

## Code and release controls

- `pipeline.py` coordinates publication checks, app builds, Lab builds, commit statuses and retries. It fast-forwards a clean worker checkout and checks the pinned revision.
- `check-node-build.sh` runs the locked Node build. It is copied unchanged from [Priism Actions](https://github.com/junovhs/priism-actions/blob/c0d222da58632b49f569edf679deb3f43d433d8a/scripts/check-node-build.sh) under the [Apache License 2.0](LICENSE-Priism-Actions).
- `verify.sh` creates temporary workspaces. `browser.sh` runs inside an isolated network so the browser can exercise direct connections locally.
- `release.py` stages tested files for Cloudflare, checks main again, records the previous version and verifies the live deployment. It blocks unexpected version changes and uncertain uploads.
- `control.py` provides status, pause, resume, manual runs and rollback. Pause before rollback. A rollback leaves publishing paused.

## Running the worker

Install reviewed code separately from the project it checks. A push to the app must never replace the trusted publisher automatically. The user service runs in `~/.local/share/priism-actions/priism`. The systemd units go in `~/.config/systemd/user`. Use `install.sh --check` to compare an installation with this directory or `install.sh` to update a provisioned worker while idle.

The host needs Linux user namespaces, Bubblewrap, systemd user services, iproute2, Git, GitHub CLI, Python 3, curl and Node 22. Use Git and GitHub CLI authentication for repository access and Wrangler login for Cloudflare. Install the locked packages under `tools` with `npm ci`, then run `tools/node_modules/.bin/playwright-core install chromium --only-shell`. The worker expects Node at `tools/node` and links in `tools/bin` for Node, npm and ffmpeg.

Provision a full repository clone at `source` and the separate release input checkout at `private`. Keep the reviewed copy of the root `wrangler.unified.jsonc` at `app.jsonc`. The Lab template contains a dummy digest. The publisher supplies the existing reader digest from `state/read-hash` only when staging a deployment.

Keep the private state directory backed up separately. Restore the last verified Cloudflare versions, file digests and Git cursors before enabling a replacement host. A clean checkout alone cannot authorize a release. Run only one publisher. GitHub Actions deployment workflows must be disabled and the repository variable `DEPLOY` must be on.

```sh
priism-ci status
journalctl --user -u priism-actions-priism.service -n 30
```

Use `priism-ci run review` to repeat publication checks. Manual `run app` and `run lab` can publish current main. Use `priism-ci pause` and `priism-ci resume` to control future runs. To restore a verified previous version while paused, use `priism-ci rollback app` or `priism-ci rollback lab`.
