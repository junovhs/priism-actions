# Priism Actions — product direction and handoff

**30 December 2026 update.** The [Linux release adapter for Priism](adapters/priism/) is live. The planning checkpoint below records the earlier project scope. The adapter is specific to Priism.

**27 December 2026 · Planning checkpoint after v0.2 · [Implementation at this checkpoint](https://github.com/junovhs/priism-actions/tree/a976413)**

**The next task is to set up the project tracker and file issues. Stop there.** The owner paused implementation. Do not resume the release rehearsal, change live automation, or deploy anything as part of planning.

Priism Actions should make it easy for an independent developer or small team to run builds, tests and eventually releases on computers they already own. The experience we want is simple enough to explain in four steps.

1. Download and install.
2. Sign in with GitHub.
3. Choose how much computing power to share.
4. You're online.

The hard part is keeping that promise six months later, after a computer has slept, a toolchain has changed, a token has expired and a build has failed while nobody was looking.

**Production is on hold.** The owner wants all nine areas in [the readiness review](#what-ready-for-production-means) fully addressed before relying on Priism Actions in production. A demo, a successful smoke test or one working deployment cannot establish that. The owner decides when to make the switch.

For installation and the current command line, see the [README](README.md). This document explains why the product exists, what has actually been demonstrated and which decisions remain open.

## Why we started

The first question was how to make a home computer the default for GitHub Actions across a long-lived personal account. Hosted runners should be an explicit choice. The computer already had useful hardware, warm build caches, access to a real GPU and a Windows VM dedicated to CI. Several repository-specific runners were doing useful work. Adding a project still meant another registration and service. Several runners ran as the everyday desktop user, with more access than a build should need.

That experience felt backwards. The developer had already bought the computer. Why should using it across their own projects take so much administration? Why should a hosted service limit block a build when the computer is sitting there able to do the work?

GitHub supports shared runners at organization and enterprise level. A personal account has no equivalent account-wide runner registration. Moving projects into an organization helps with that part. Existing jobs still choose where to run through `runs-on`. See [GitHub's runner scopes](https://docs.github.com/en/actions/how-tos/manage-runners/self-hosted-runners/add-runners) and [job routing](https://docs.github.com/en/actions/how-tos/write-workflows/choose-where-workflows-run/choose-the-runner-for-a-job).

The owner plans to move projects into a Strange Systems organization and keep a personal GitHub identity. That made it worth asking whether a new runner manager was necessary at all. The idea became more interesting when the question changed to **could the computer run the work independently of GitHub Actions?**

That is the direction we chose. GitHub can remain the home for source, collaboration and eventually visible check results. Priism Actions can own discovery, scheduling and local execution. A developer should be able to keep hosted jobs where they make sense. Silent fallback to a paid machine would defeat the original goal.

The wider plan includes moving Vercel workloads to Cloudflare. That migration, the organization transfer and replacing CI are separate projects. Do not change all three for a live service at once. Keep private inventories, account information, domain mappings and recovery records outside this public repository.

## What made the idea click

Priism Cinema showed how natural it feels to offer a resource from one device and use it from another. Turn on hosting, see who is available and let the devices do the expensive work. That was the inspiration for the runner. It did not commit us to copying Cinema's networking, identity model or media code.

The first idea was a website that someone could install as a PWA. The appealing part was the speed of getting started. Native builds need compilers, background execution, controlled access to the operating system and sometimes a VM. We chose a native desktop app with a separate background process. A phone-friendly PWA for watching results or managing devices could come later. Browser-only compute and peer-to-peer scheduling are ideas, not first-release commitments.

The first pass deliberately favored reusing existing code. The suggested ratio was 90% reuse and 10% glue. It was a way to get something real quickly, never a requirement to reproduce someone else's architecture. The desktop design and build setup came from KeyHandoff. The owner particularly liked that choice. Preserve the quiet dark interface, legible type, restrained color, obvious primary action and sense that the device belongs to the person using it. See [NOTICE](NOTICE) for attribution.

The second pass gave more freedom to improve reliability, performance, ease of use and setup. Keep that freedom. A rewrite needs a concrete reason. The best feedback so far was the feeling that it might really be this easy. Keep the simplicity while making the results worthy of that trust.

## Product principles

- **The computer still belongs to its user.** Set a machine-wide budget. Leave enough room to work, play a game or take a call. Make pausing obvious. Consider battery, idle time, storage pressure and the actual cost of starting a VM.
- **Add an owner once.** A developer with one project and a developer with eighty should face roughly the same setup. Discover new projects automatically. Let people see exclusions, opt out and choose a single repository when appropriate.
- **Watching, checking, testing, building and deploying are different promises.** Say exactly what ran, what was skipped and what remains unknown. A project without a test command has no test result.
- **Keep ordinary operation deterministic.** A scheduler, a timeout and a retry policy should work without a model, a conversation or a paid AI account.
- **Earn trust one capability at a time.** Reading source, executing a script, reaching the network, using a GPU, writing to GitHub and publishing to Cloudflare are different permissions. Signing in should not grant them all.
- **Fail visibly and recover predictably.** Show the affected project, revision, stage, last successful result and a useful next action. Preserve a working release. Never guess that a timed-out deployment failed and repeat it blindly.
- **Make the next machine easy.** A clean install should reproduce the setup from documented configuration and a fresh sign-in. Keep credentials and machine paths out of project files.
- **Stay useful to people outside Strange Systems.** The first real app is a demanding test case. Keep project-specific build steps in project configuration and machine-specific details in local adapters. The public project is Apache-2.0.
- **Keep maintenance small.** Prefer an existing engine, library or OS service when it does the job well. Every custom service becomes something a person may have to repair.

## What exists today

**Launch targets agreed after v0.2.** Support Windows 11, Ubuntu, Pop!_OS and macOS on Apple Silicon as native desktop hosts. The Windows SSH guest remains a separate integration. Keep discovery, scheduling, trust decisions, recovery and result reporting in one Rust core with a shared Tauri interface. Use platform adapters for service registration, credentials, resource limits and isolation. If a host cannot enforce a required limit or permission, stop before running the job and explain why.

For each target, record the exact OS build and architecture. Repeat the same portable job on a clean machine and verify success, failure, cancellation, restart, denied access and cleanup. Test installation, upgrade and removal on each platform. Keep support claims tied to the evidence in the readiness review. The project remains Apache-2.0. Monetization can wait.

Version 0.2 is a Linux desktop prototype with a Rust worker, a Tauri interface and a systemd user service. The window can close independently. A command-line interface can also control it. The [worker](src-tauri/src/runner.rs), [discovery query](src-tauri/src/discover.graphql), [job launcher](src-tauri/src/main.rs), [Linux checks](src-tauri/src/job.sh) and [Windows adapter](adapters/windows-ssh) are the starting points for a code review.

| What the app says or does | What that means today |
| --- | --- |
| Online | The user service is active. Check the last successful scan and error state separately. A locked keyring can delay access. |
| Watching an owner | It reads default-branch commit IDs in batches of up to 100 about once a minute while idle. It selects nonempty, unarchived, non-fork projects with admin access. One account, organization or single repo is selected at a time. |
| First scan | It records the current revisions. It does not build everything. Later discoveries and changed heads enter the queue. Changing scope replaces the local list and history. |
| Queued | One service job runs at a time. A long job delays discovery. Several pushes can collapse into one observed revision. A standalone CLI check can bypass the service queue. |
| Built-in checks passed | The archive contained files, shell syntax checks succeeded and JSON files parsed where present. These checks can pass without exercising the application. Strict JSON parsing can also reject files a project accepts. |
| Custom Linux run | A trusted root-level `priism-actions.sh` can run on private repos when enabled. Public repos default to built-in checks. A manual run can approve a script for the selected revision. |
| Isolated Linux job | Bubblewrap supplies temporary storage, a cleared environment, read-only system tools and a private network namespace. Jobs share the host kernel. No normal dependency downloads or persistent build cache. Treat this as a prototype for trusted code. |
| Windows run | A person approves a revision. An optional SSH adapter can start an existing VM, transfer the source, run `priism-actions.cmd` and attempt cleanup. The guest has its own resources, network and persistent state. The Linux limits do not cover it. |
| Recovery | The service records the queue and up to 12 recent results locally. Discovery backs off on errors. Some Linux preparation failures retry. Interrupted Linux work may repeat. Interrupted Windows work needs review. |

**Evidence so far.** On the original machine, one scan found 81 eligible repositories across the personal account. The service detected new commits without an open window. It survived a restart, ran a Linux check and booted a powered-off Windows VM for a successful smoke check. The VM manager could see the job's activity lock. Six automated tests passed at the v0.2 checkpoint. These are observations on one setup. They do not certify other machines, organization policies, long-running recovery or safe execution of arbitrary code.

**The most important lesson.** A real app commit received a green local result while its normal hosted pipeline could not even start. The local job had checked source files. It had never installed dependencies, run the application's tests, built it or shipped it. Both systems were reporting their own work accurately, but the green result was easy to misunderstand. Make this the first product issue. A person glancing at the dashboard should never have to open a log to discover that the app was not tested.

## What we want to build, and what we can borrow

| Reference | What it already offers | Question for us |
| --- | --- | --- |
| [runner-mgr](https://github.com/patrickserrano/runner-dashboard) | Registration, services and monitoring across personal repos and organizations | Can we borrow setup and recovery ideas without maintaining a separate installation per repo? |
| [GARM](https://github.com/cloudbase/garm) and [Incus provider](https://github.com/cloudbase/garm-provider-incus) | Provisioning disposable runners, including VMs | Would a disposable guest solve isolation more reliably than adding exceptions to the host sandbox? |
| [GitHub scale set client](https://github.com/actions/scaleset) | Integration with GitHub's job scheduling | Useful if compatibility with hosted scheduling becomes a deliberate option. It does not provide independence from that scheduler. |
| [act](https://github.com/nektos/act) | Local execution of many GitHub workflow steps using containers | Measure compatibility on actual workflows before considering any YAML interpreter of our own. |
| [Woodpecker CI](https://woodpecker-ci.org/docs/intro) | Independent CI with a pipeline model | Compare the effort of adopting an existing engine with maintaining our own execution model. |

The opportunity is the whole experience. A developer can bring a personal account, a spare computer and an existing project, understand the proposed work, and get a trustworthy result without becoming an infrastructure administrator. Neither local execution nor repository discovery alone is unusual. Avoid claiming uniqueness without testing those alternatives.

## What ready for production means

The percentages below were conversational estimates from an earlier assessment. They are historical context, not measurements, completion targets to average or permission to ship. The owner asked for **all nine areas to be complete before production use**. Translate that into a supported scope and explicit acceptance checks. Review the scope with the owner. Never shrink it to get a green board.

Each row needs a named test, the exact version and environment, reproducible evidence, a date and a reviewer. Mark a row unverified when a test has not run. A passing rehearsal is evidence for the behavior rehearsed. It cannot prove that a live release succeeded. Where final proof requires a live operation, record that limitation and ask the owner to resolve the gate before proceeding.

| Area | Earlier estimate | Evidence to require before calling it ready |
| --- | ---: | --- |
| Desktop experience | 85% | A new user on a clean supported machine can install, sign in, set limits, understand the first scan, find a result, pause, upgrade and uninstall without terminal repair. Verify keyboard use, readable errors and what remains after uninstall. |
| Account-wide discovery | 90% | Compare discovered IDs with an independent inventory on a personal account and an organization. Test more than 100 repos, rename, transfer, archive, new repos, permission loss, API limits and switching identity. Explain every exclusion. |
| Background operation | 80% | Close the UI, sign out where supported, reboot, sleep, wake, lose network, lock the keyring, expire credentials and upgrade during a job. Show one healthy worker and no unexpected jobs after pause or uninstall. |
| Scheduling and recovery | 60% | Exercise burst pushes, long jobs, crashes, bad state, full disk, cancellation, timeouts and stale approvals. Prove that queued work is accounted for, budgets hold across entry points and a retried job cannot double-publish. |
| Windows integration | 50% | Test cold boot, busy guest, wrong host key, SSH loss, hanging process, host restart, cleanup and idle shutdown. Confirm the exact revision ran. Demonstrate clean state between trust levels and recovery when the remote outcome is unknown. |
| Running real project builds | 20% | Rebuild the pilot from a clean checkout and a locked dependency set. Pass lint, type checks, tests, browser checks, build and packaging. Introduce known failures at each stage and confirm downstream stages stop. Repeat cold and warm. |
| Security and isolation | 30% | Document the trust model. Verify job access to files, network, credentials, caches, logs and other jobs. Prove public contributions cannot acquire release authority and build code cannot read production credentials. Review host and guest separately. |
| Deployment automation | 5% | In an isolated test target, promote the exact tested artifact, verify the served revision, prevent stale or duplicate releases, rehearse rollback and record who authorized it. Demonstrate failure handling without touching production. |
| Replacing GitHub Actions | 15% | Inventory every existing event, branch and path rule, check, release, manual trigger and status consumer. Demonstrate equivalent outcomes on representative commits, including failures and skipped jobs, with a recovery route and no dependency on hosted Actions for the replacement. |

**All nine rows remain open.** A readiness review is a decision, not an automatic deployment trigger. Production cutover and retirement of the old workflows are separate decisions.

## First real project — Priism

The goal is for Priism to build, test and eventually deploy to Cloudflare through Priism Actions. Keep the live app, Lab, current workflows and installed runner unchanged during planning. Do not copy private source, operational data, credentials or detailed logs into this repo, issues or screenshots.

The previous session inspected the workflows and began preparing a local, offline rehearsal. It stopped before completing an end-to-end run. No production cutover took place. There is no verified replacement pipeline yet. Check the project's own coordination records for unfinished work before duplicating it. Temporary inputs on one workstation are not a reproducible build system.

### Work that must be accounted for

1. **Publication checks.** Inspect every incoming commit, including names, paths and messages, and run the public-boundary tests. A tarball of the latest head alone lacks the history required. A skipped intermediate build must never skip a revision that needs review.
2. **App checks.** Reproduce the locked Node environment, clean dependency installation, lint, type checking, full test suite and production build. Start a local Worker and exercise the built app in a real browser with the required media tools. Validate Cloudflare packaging with a dry run.
3. **Release build.** Keep the public build independently usable. Handle required private build inputs only in the authorized environment, pinned to the intended revision. Stop if a required input is missing. Test the actual release artifact before promotion. Testing one build and silently shipping another would leave a gap.
4. **Lab.** Preserve its separate path rules, manual launch, build, keyboard tests, browser checks and bounded retry for timing-sensitive interactions. Keep its access controls and reports intact. Verify the served revision on a test target before considering any live operation.
5. **Triggers and feedback.** Cover changes on the main branch, pull requests, documentation-only changes, manual runs and overlapping pushes. Decide how results appear on GitHub and which checks are required. [GitHub Checks](https://docs.github.com/en/rest/guides/using-the-rest-api-to-interact-with-checks) is a candidate. Polling the default branch alone cannot cover this list.
6. **Recovery.** Keep a known-good artifact and a tested way to restore it. Keep builds separate from deployment credentials. Prevent an older job from overwriting a newer release. Verify the deployed revision and essential user behavior before reporting success.

### Proposed rehearsal sequence, once implementation is authorized again

- Start with a clean, isolated runner and a synthetic fixture. Demonstrate that a failing test cannot produce a successful build or release status.
- Rehearse Priism at a pinned revision. Supply verified tools and dependencies without exposing the developer's home directory. Keep production credentials absent. Record exact versions, elapsed time and stage outcomes.
- Compare results against the current workflow definitions. Use controlled pass and fail cases when hosted runs are unavailable. A dry run checks packaging only.
- After explicit approval for a separate test target, rehearse deployment, verification, interrupted deployment and rollback there. No production routes, data, secrets, scheduled side effects or shared write targets.
- Review all nine gates with the owner. Only after a separate production decision should anyone plan a live switch. Retire GitHub Actions only after the replacement is verified and a recovery path exists.

## Decisions the tracker should make visible

**What is a project job?** Today it is a shell or command file. Consider a small project-owned declaration of stages, supported platforms, inputs, timeouts and expected outputs. Let teams keep their existing scripts. Compare that with a compatible workflow engine. Do not commit to implementing the entire GitHub Actions language.

**What gets skipped?** Latest-only scheduling is sensible for some builds. Publication review, required checks, release tags and a deployment already in progress have different needs. Define a policy per job type and show skipped revisions. Separate discovery from execution so long builds cannot make status silently stale.

**Where do dependencies come from?** The current offline sandbox cannot run an ordinary clean dependency install. Evaluate a separate fetch step with lockfile verification and a read-only cache. Compare it with a disposable networked guest. Protect against one project poisoning another project's cache. Measure cold starts, warm builds, cleanup, disk use and reproducibility.

**How should trust work?** Private does not mean every contributor is trusted. Public does not mean a maintainer can never approve a particular revision. Define identities, allowed events, immutable revisions, approval expiry and permissions per stage. Keep release authority outside the process running project code. Treat output from jobs as untrusted data.

**Which configurations have passed?** Track exact releases and architectures for the agreed desktop targets. Other hosts, dedicated GPU jobs and headless machines need explicit scope decisions.

**What happens during the organization move?** A single selected owner works before and after a migration. During a gradual transfer, projects may be split across both. Decide whether to watch multiple owners or offer a migration mode. Preserve history by stable project ID where possible. Never carry approvals silently across a change in ownership or access.

**How much infrastructure do we really need?** Prefer local operation and no inbound ports for the basic product. Compare polling, event delivery and a small coordination service using measured traffic and recovery needs. A fleet scheduler, phone dashboard, streamed logs, native notifications and remote cancellation are later possibilities. Do not make them dependencies of a single-machine build.

## AI and MCP — explicit boundary

**No local AI wake-up.** The owner considered automatic failure diagnosis, narrowed it to read-only advice and then explicitly dropped it. Do not file work for a resident AI, automatic agent launch, model-based diagnosis, automated fixes, AI spending controls or a library to summon agents. Ordinary operation must not require an AI account.

An agent the user deliberately invokes could eventually operate Priism Actions through MCP. That remains optional. The existing `mcp-product-infra` project is worth evaluating for typed tools, serialized mutations, recovery and upgrades. The CI service must remain the single owner of its job state. A disconnected client must be able to check the result of a request before retrying it.

We discussed [Cloudflare's Code Mode](https://blog.cloudflare.com/code-mode-mcp/). Its search-and-execute pattern helps agents discover a large API on demand. It is a useful reference if the interface grows. For a handful of operations, compare a few typed tools with structured discovery and execution. Do not add a general JavaScript interpreter or unrestricted shell simply to reduce the number of tool names. Reading status and logs is a different permission from running, canceling, configuring or deploying.

## How the next agent should set up the tracker

Start by reading the current repository instructions, README, this document and the existing issue history. Check which tracker is already in use. Use the project's established tracker when available. Avoid parallel backlogs. Review the pilot project's existing work before filing cross-project dependencies. Keep restricted details in the appropriate private system.

**Suggested structure** — one outcome for each of the nine readiness areas, a cross-cutting Priism pilot milestone, and a separate release decision. Link each piece of work to the gate it proves. Use a small number of independently verifiable issues. Split a ticket if it needs two unrelated proofs. Record uncertain product decisions as questions with alternatives and a concrete way to decide.

| Order | Candidate first issue | Proof to put in the issue |
| --- | --- | --- |
| 1 | Tell the truth about a green result | A source-only fixture shows tests, build and deployment as unrun. A failing test cannot appear as a successful project build. |
| 2 | Make an explicit readiness matrix | Every gate has supported environments, failure cases, evidence, reviewer and open decisions. The owner agrees on what counts as complete. |
| 3 | Map the pilot's workflow behavior | Every existing event and outcome maps to a proposed replacement or a documented gap. Include publication and Lab. |
| 4 | Define job trust and release permissions | A documented test demonstrates what each stage may access and what must be denied. No production credential enters a build. |
| 5 | Run a clean offline or disposable build | A clean test machine can reproduce a pinned build without relying on the developer's working directory. |
| 6 | Prove scheduler and service recovery | A reproducible fixture exercises a crash, reconnect, superseded commit and duplicate request without losing required work. |
| 7 | Prove a Windows job ends cleanly | A guest can go from cold boot through a failed or interrupted job to a clean next run with no leaked state. |
| 8 | Rehearse the complete pilot | A pinned revision passes all required local stages. Deliberate faults stop the right stage. No live deployment occurs. |
| 9 | Demonstrate release recovery away from production | A separate approved target serves the expected artifact, rejects stale work and restores a known-good version after a simulated failure. |

These are seeds for planning. They do not cover every row on their own. Add the missing desktop, discovery, performance, security and replacement cases from the matrix. Keep later ideas in a short parking lot, especially remote management and MCP. Avoid turning every brainstorm into a commitment.

For each issue, explain the user's problem, the desired outcome, what is outside scope, dependencies, one reproducible acceptance check, evidence to retain and any approval needed. Include cleanup or rollback for changes with side effects. A useful issue should let the next person decide whether it passed without access to this conversation.

**The tracker setup is finished when** the owner can open one view and see what works today, what remains unproven, what blocks the pilot, what needs a decision and why production is still on hold. Return the tracker link and a short summary. Do not begin implementation as part of that handoff.
