# Running build jobs safely on a computer someone uses

Status: second draft, after one outside review and a first test on Windows. The test supports the design. Git Bash needs Git 2.98, which is not released yet. Nothing here is built into the app yet.

## For the reviewer

Please try to break this. We most want to know where the model fails, what it assumes without saying so, and whether a simpler design gives the same protection. Open questions are at the end.

Claims are marked **[tested]** (we ran it), **[source]** (documented by someone else, linked below) or **[assumed]** (not checked). Attack the assumed ones first.

## The problem

Priism Actions is a desktop app that runs a project's existing GitHub Actions workflows on the owner's own Windows, Mac or Linux computer. GitHub gives each hosted job a fresh virtual machine. We run on a computer that also holds the owner's documents, browser sessions and keys.

We want a job to be unable to harm that computer, without a virtual machine per job, and without asking owners to rewrite their workflows.

**Today**
- Linux jobs run in Bubblewrap, with resource limits from systemd.
- Windows jobs run as the owner's own account. A job object limits memory, CPU, processes and time, and ends leftover processes. **There is no file or network isolation.**
- Mac jobs are not supported.

## Threat model

**In scope**
- A: a malicious or compromised package in a project the owner trusts. It runs any code it likes during install, build or test.
- B: an honest build that does something destructive by mistake.

**Out of scope**
- C: code from strangers, such as outside pull requests. It never runs on the owner's computer.
- Operating system kernel exploits, hardware side channels, and attackers who already control the computer.

**What we protect:** the owner's files, credentials and sessions; other projects and their caches; the local network; Priism Actions itself and its approvals.

**What we do not promise:** that the build's output is safe. A bad package can put malware in the program it builds, and containment does not detect that. Output must not be signed, released or run outside containment just because the job was contained.

## The model

Four parts, each with less power than the one before.

| Part | Runs project code | Network | Owner's files |
|---|---|---|---|
| 1. Broker (Priism Actions) | Never | GitHub | Yes |
| 2. Fetcher | Never | Package registries only | No |
| 3. Job | Yes | None outside this computer | No |
| 4. Collector | Never | None | Job output only |

**Where a job works.** The broker checks out the exact commit into a new folder that is deleted afterwards. It is never the owner's own checkout, and nothing is copied back into it. This is how Priism Actions already works.

**Rules that must always hold**
1. A job can read only its workspace, its own temporary profile, approved tools and the system files needed to run them. Everything else is denied by default.
2. A job cannot send anything off the computer itself. Logs and artifacts leave only if the broker uploads them, and version 1 uploads nothing.
3. Nothing a job starts or writes survives it, except files the collector accepts.
4. No real credential enters a job. Jobs that use secrets or `GITHUB_TOKEN` are refused, the job starts with an empty environment, and registry logins stay outside.
5. A job cannot change a cache or tool that a later job will use. Compiled output is not kept in version 1, so every build is a cold build.
6. A job cannot widen its own permissions. The rules come from the owner's approvals, held outside the job, never from the commit being tested.
7. If any protection cannot be set up, the job does not start. Before each job, a probe tries a forbidden read and a forbidden connection. If either works, the job is refused.

### What the workflow file can do

- **`uses:` steps:** no action code is downloaded or run. Priism Actions has its own versions of `checkout`, `setup-node`, `upload-artifact` and a few others, and refuses the rest. New ones must follow the same rule.
- **Text from strangers:** an issue title or branch name inserted into a command could become a command. Today the only values that can be inserted into a command are the build matrix and the system name. Text chosen by outsiders, such as a branch name, must never be added to that list.
- **Dependency-bot branches** count as strangers' code until the owner merges them.
- **Job output is hostile input.** The broker must limit its size, treat it as plain text and never act on it. The app's window already blocks outside scripts. Parsing it in a separate low-privilege process is a later improvement.

### Packages without network access

Real workflows mix downloading and running in one step, such as `npm ci && npm run build`. Splitting them would mean rewriting the workflow.

Instead, the fetcher reads the lockfile **from the commit, before any project code runs**. It downloads exactly the pinned files, checks each hash and follows redirects only to approved registries. The job gets those files read-only and uses each tool's own offline mode where it has one. A local mirror is needed only for tools without one, and it never forwards a request.

Known gaps:
- Packages that download extra files during install will fail and need an approved, hash-pinned exception. Tauri's installer bundler is one.
- Commands with no lockfile, such as `pip install requests`, have nothing to pin. The first run would resolve versions, show them to the owner and record the hashes.
- The fetcher must ignore project settings that can run code or redirect downloads, such as `.npmrc` and `.cargo/config.toml`. Cargo's settings can also override an offline source inside the job. That fails safely, because the job has no network, but the build breaks.
- Python source packages run code when built, so the fetcher accepts only wheels.

### Permission lock

Each project has a short list of approved exceptions. It starts empty. Version 1 allows two kinds: an extra download pinned by hash, and an extra tool pinned by hash. Extra folders and access to other services on this computer are not offered, because either could undo a main rule.

Each approval is tied to a workflow, step, destination and hash. If any of them changes, it expires.

When a job hits a wall, it fails and the owner sees what was blocked and which step asked. It **never learns permissions automatically**, because a build that was already malicious would teach it to allow the attack.

This stops silent changes. It does not mean the owner can tell whether a package is safe.

## Windows: the hard case

**First choice: AppContainer, through Microsoft Execution Containers (MXC).** AppContainer denies files and network by default. MXC is Microsoft's open-source toolkit for it, and has a Rust library.

- Codex now recommends MXC on compatible Windows devices and calls its earlier account and firewall design a legacy fallback **[source 7]**.
- MXC needs no administrator setup, extra accounts or firewall rules **[source 7]**.
- It needs Windows 11 build 26100.9278, 26200.9278 or 26300.9550, or later **[source 8]**. Our test computer runs 26300.10253, which qualifies **[tested]**. The feature works there.
- Folder permissions favor it. On our test computer, new folders at the root of `C:` give every signed-in account permission to change files, but give app containers nothing. System32 and Program Files let app containers read **[tested]**.

**What we do not know about MXC**
- Whether Microsoft calls it a security boundary. An older README warned that some policies were too permissive. Version 1.0.0 has since been released, but we found no clear statement.

It does block the owner's local servers when told to, and Rust, Microsoft's compiler and WebView2 all work inside it **[tested]**.

**Fallback: a separate Windows account** with a restricted token and firewall rule, as Codex used before MXC **[source 1]**. It is weaker for us. It needs administrator setup, cannot easily tell `C:\Projects` from system folders, and may miss DNS lookups made by a Windows service. If AppContainer fails, we would sooner use a virtual machine than ship this alone.

**Needed either way**
- The existing job object, for resource limits and cleanup.
- A fresh container identity for each job, deleted with its profile and registry afterwards.
- A separate window station, plus the job object's interface limits, to protect the clipboard and the owner's windows. A hidden desktop alone is not enough, because the clipboard belongs to the window station.
- Tools copied into a folder that Priism Actions owns and jobs cannot change. Rust and Python are installed inside the owner's profile on our test computer **[tested]**, so they cannot be used in place.
- Refusing to run if the workspace is on a drive without file permissions, such as exFAT.

**Job objects can be escaped.**
- PowerShell 7 installed as a Store-style package started child processes outside our job object. They survived when the job was ended. Running an unpackaged copy fixed that case **[tested]**.
- Processes created through WMI are not in the caller's job **[source 2]**. Task Scheduler has been used the same way **[source 3]**.
- So cleanup should also end every process that has the job's container identity.

## Mac and Linux

**Mac:** Apple's built-in sandbox (Seatbelt) for files and network. Its command-line tool is deprecated and its profile language was never a public API, though Bazel and Chromium have relied on the mechanism **[source 4, 5]**. We know of no direct equivalent to a job object, so cleanup and memory limits are open problems **[assumed]**. We have no Mac to test on. MXC also supports Seatbelt, so it may save us writing this part.

**Linux:** keep Bubblewrap and systemd, and add a system call filter. Replace network access during installs with the same local mirror.

## What is new, and what is not

- Operating system sandboxes for developer tools: **not new** (Codex, Bazel).
- Learning a build's normal network use and flagging changes: **not new.** StepSecurity's Harden-Runner does this for GitHub Actions **[source 6]**.
- Allowlists for install and build scripts: **not new** (LavaMoat, Cackle).
- One toolkit for all three systems: **not new** (MXC).
- **Possibly new:** running unchanged GitHub workflows on a personal computer with denied reads, no network, pinned packages and owner-approved exceptions. That is a product built from known parts, not a new kind of isolation. We have not done a full survey.

## How we would test it

**Step 1: a small throwaway test.** Compare MXC with plain AppContainer. Check only the things most likely to end the idea:
1. Does a real Tauri app build and pass its tests, including WebView2?
2. Is a file in `C:\Projects` unreadable?
3. Are web, DNS and network-share (UNC) connections blocked?
4. Can a job reach its own local server, but not one outside the job?

Try the separate account only if both fail.

### Step 1 results, 28 December 2026

MXC 1.3.0, built from source, on Windows 11 build 26300.10253. The project was a temporary copy of KeyHandoff at `8d58200`.

**Break-ins.** All 16 worked outside the jail and all 16 were blocked inside:
- reading or listing the owner's profile, reading or writing a folder on `C:`, and reading through `\\localhost\C$`
- HTTPS, a raw socket, name lookup through Windows, a direct DNS packet, and the router
- a server the owner was running, BITS, the clipboard, a startup entry, a scheduled task and WMI

A detached process also died with the job, though it survived outside. A job could still reach its **own** local server.

**The real build.** Packages were read-only and there was no network.

| Workflow step | Result |
|---|---|
| `npm ci && npm run build` | Passed |
| `cargo test` | Passed: 96 tests, including the full Tauri build (2 min 51 s) |
| `pip install requests httpx` | Passed |
| Coverage matrix, attack replays | Failed with Git 2.49. Passed with Git 2.98.0-rc1 |

A separate small app opened a WebView2 window and ran a page in it. PowerShell 7 worked from an unpackaged copy.

**Git Bash needs a newer Git.** With Git 2.49, `sh` and the Unix tools beside it exit at once with `0xC0000142`. Other tools report the same problem **[source 9]**. Git for Windows merged a fix on 3 December 2026 **[source 10]**. We tested the portable 2.98.0-rc1:
- `sh`, pipes, child programs and writing to files work, and the jail still blocks the owner's profile and the internet
- both failed steps pass. Coverage matrix took 128 seconds, attack replays 13

Four curl rows in the coverage matrix could not connect. They also got nothing in the project's saved unjailed results, so the jail did not cause that.

One crash is still reported when output goes straight to a file **[source 11]**. One simple attempt did not trigger it.

**Decision:** use the computer's own Git when it is 2.98 or newer. Otherwise say so and offer to update it, for jobs that need Git Bash. Do not ship a separate copy.

**What setup needs**
- Give each job its own drive letter. Several tools list parent folders and fail in a normal folder. MXC can allow listing `C:\`, but that shows file names across the whole drive.
- Allow tool folders by name, read-only. Node's own folder in Program Files was not readable by default.
- Create the jail's temporary folder first. Windows points `TEMP` at a folder that does not exist.
- Build MXC without its reporting component. Microsoft's ready-made programs send usage events that cannot be turned off.

**Not checked:** exFAT drives, named pipes, hostile links in output, hostile logs, sending keys to other windows, memory limits, and speed against a direct build. Name lookups were refused, but we did not confirm from outside that no DNS query left. The temporary folders were on one computer, and only one project was built.

**Step 2: a prototype, now that step 1 supports it.** These attacks must all fail:
1. Read a planted file in the owner's profile, in a folder at the root of `C:` and on an exFAT drive.
2. Send data out by HTTPS, raw socket, DNS, network share or BITS transfer.
3. Reach the home router, or a service or named pipe belonging to the owner.
4. Leave something behind through a detached process, WMI, Task Scheduler, a startup entry or a packaged app.
5. Read the clipboard, or send keys to the owner's windows.
6. Change a shared tool or cache so that the next job is affected.
7. Use links or junctions in the output to make the collector read or write elsewhere.
8. Change the workflow, lockfile or project settings to gain permissions.
9. Send hostile log output that affects the app.

Each attack must first **succeed** without containment, or the test proves nothing. We also break each protection in turn and confirm that the job refuses to start.

**Real builds must** pass with their workflows unchanged, on at least three projects: one Tauri, one Node and one Python. Each may need no more than three exceptions. A cold build should take at most 25% longer than a cold build run directly.

**We drop this design on Windows if** any attack works and has no fix short of a kernel driver, or if ordinary builds need broad exceptions. Windows jobs would then need a virtual machine, and we would say so in the app.

## Weak points we already see

- **Git Bash.** Many Windows workflows use `shell: bash`, which needs Git 2.98. Until that is released, those jobs cannot run in the jail.
- **Windows services acting for the job.** DNS, WMI, COM and print services run under other accounts.
- **Reliance on MXC.** It is new and could change. Older Windows versions cannot use it.
- **Shared kernel.** One privilege bug in Windows defeats everything here.
- **Speed.** Without kept compiler output, every Rust build is slow. Keeping it safely, for one project at a time, is a later problem.
- **Tool copies.** Compilers are large, change often and may not work when moved.
- **Tired owners.** The permission lock is only as good as the person reading it.

**Not decided:** Linux jobs could run in a lightweight virtual machine on Windows and Mac. That may be worth doing later, but it does not help Windows jobs.

## What the last test found (December 29, 2026)

We ran GitHub's own worker (2.339.1, unmodified) inside the Windows jail, with a small local stand-in for GitHub's service.

- **It runs.** PowerShell, cmd, Bash, step outputs, masking, `continue-on-error` and failure rules worked. The jail still blocked personal files, local services and the clipboard.
- **`actions/checkout` needs a loose setting.** On a mapped drive, Git looks up the parent folder. Checkout and `setup-node` passed only when the job could list names across `C:`, which exposes file names. A narrower fix was not tested.
- **Internet access also opens the local network** when Windows marks the network as public. Denying the private address ranges fixed it in the test. The app does not do this yet.
- **Not tested:** cache, artifacts, composite actions, package installs and a Rust build.

## Open questions

1. Is MXC's Windows process container meant to hold hostile code today?
2. Which Git Bash problems remain in an app container after Git 2.98?
3. Which Windows services will do network or process work for an app container?
4. What sensitive data still reaches a job when secrets, tokens and the environment are all withheld?

## Sources

We read source 1 in full. Sources 7 and 8 were read for specific questions. For the others we relied on search summaries, so check them before leaning on them.

1. [OpenAI: Building a safe, effective sandbox to enable Codex on Windows](https://openai.com/index/building-codex-windows-sandbox/)
2. [Microsoft: Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
3. [Google Project Zero: In-Console-Able](https://projectzero.google/2015/05/in-console-able.html)
4. [Apple Developer Forums: replacing sandbox-exec](https://developer.apple.com/forums/thread/661939)
5. [jmmv.dev: A quick glance at macOS' sandbox-exec](https://jmmv.dev/2019/11/macos-sandbox-exec)
6. [StepSecurity: Harden-Runner](https://github.com/step-security/harden-runner)
7. [OpenAI: Codex Windows sandbox documentation](https://learn.chatgpt.com/docs/windows/windows-sandbox.md)
8. [Microsoft: MXC process container Windows versions](https://github.com/microsoft/mxc/blob/main/docs/backends/process-container/os-version-support.md)
9. [Cursor forum: Git Bash fails under its Windows sandbox](https://forum.cursor.com/t/git-bash-fails-in-cursor-shell-tool-on-windows-due-to-sandbox-restrictions/150918)
10. [Git for Windows: Support running MSYS in an AppContainer](https://github.com/git-for-windows/msys2-runtime/pull/148)
11. [Git for Windows: crash when a standard handle is a disk file](https://github.com/git-for-windows/git/issues/6600)
