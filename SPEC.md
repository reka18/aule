# Aulë: specification

> *Aulë, the smith of the Valar, maker of things.*
> `aule` keeps a fixed number of GitHub Actions self-hosted runners ready on machines you own.

Status: **draft v0.1** · 2026-11-26

---

## 1. Summary

`aule` is a single Rust binary that supervises self-hosted GitHub Actions runners on bare metal (Linux and macOS). For each configured **pool** it keeps a fixed number of **slots**. Each slot runs one ephemeral runner at a time, from a single-use just-in-time (JIT) configuration, then cleans up and starts the next. It is installed with `cargo install aule`, `brew install aule` or `apt install aule`, and runs as a system service under a dedicated, unprivileged user.

It replaces `bare-metal-gha-autoscaler` (bash), keeping what worked and designing out the failures listed in §2.

## 2. Why: lessons from the bash fleet

Every requirement below traces to a real failure seen running `bare-metal-gha-autoscaler` on a Linux workstation and a Mac mini.

| # | What happened | Root cause | Requirement in aulë |
|---|---|---|---|
| L1 | Busy runners were killed mid-job, and GitHub failed the jobs with "lost communication with the server". | Scale-down picked a victim by index, without checking whether it was busy. | Fixed slot counts by default (§5.1). Any stop waits for the job to finish (§5.5). |
| L2 | Duplicate loops for one slot, and orphaned `Runner.Worker` processes. | Children were tracked with PID files and `pkill` patterns. | The supervisor owns child process handles and process groups. No PID files and no `pkill` (§5.3). |
| L3 | No fleet ever started on macOS. | `nohup` fails under launchd ("can't detach from console"). | No shell detaching. aulë runs in the foreground under systemd or launchd (§8). |
| L4 | A fleet pointed at a renamed org failed silently for hours. A revoked token drained a fleet with only a log line repeated every 60 s. | Credential and config errors were treated as transient. | Classify errors as fatal or transient, report health, and alert (§7). `aule doctor` checks everything before start (§6). |
| L5 | Same-named runners fought each other through `--replace`, and registration files were left on disk. | `config.sh` registration, reused names. | JIT config: single-use, unique names, and a slot runner root that's rebuilt every cycle, so no registration outlives its job (§5.2). |
| L6 | The admin token was visible to every job step. | It was inherited through the environment. | Credentials never enter a runner's environment. The supervisor and the jobs run as different users (§9). |
| L7 | Fleets shared a user, home directory and caches with a personal account. | Ran as the login user. | A dedicated system user per pool, created by the package (§9). |
| L8 | Tool caches grew to 108 GB of stale Flutter SDKs. Build output was lost to `git clean`. | Unmanaged caches. | Declared, size-capped caches that persist on purpose. Everything else is wiped every job (§5.4). |
| L9 | A repo's tests failed with "Invalid image data" on some runners and passed on others. 3 of 5 slots had kept 147 Git LFS pointer files in place of the real images after the app moved into `app/`. | `_work/<repo>` persisted between ephemeral jobs, and `actions/checkout` reused it without rewriting files git considered up to date. | The workspace is wiped before every job (§5.4). An optional per-slot LFS object cache outside the workspace avoids downloading unchanged LFS files again. |

## 3. Goals and non-goals

**Goals**
- Keep N runners per pool online and idle-ready. Recover by itself from crashes, reboots, network loss and runner updates.
- Never interrupt a running job, except on an explicit `--force`.
- A clean workspace for every job, plus persistent caches you choose explicitly.
- First-class Linux (systemd) and macOS (launchd), x86_64 and arm64.
- One static binary. Install with cargo, brew or apt. Configure with one TOML file.
- Operable without reading source: `aule status`, `aule doctor`, and clear logs and alerts.

**Non-goals (v1)**
- Windows.
- Kubernetes. Use actions-runner-controller for that. The README, "Why aulë", says when each fits.
- Demand-based autoscaling across machines. An optional bounded mode within one machine is a v2 candidate (§13).
- Running jobs in containers or VMs per job. Isolation is a v2 candidate (§13).
- Replacing the GitHub runner itself. aulë drives the official `actions/runner`.

## 4. Concepts

- **Pool**: a named group of slots on one machine. It shares a GitHub scope (an org, or a repo), labels, a runner group, a Unix user, caches and limits. One machine can have several pools, for example `skeptic` and `web`.
- **Slot**: one position in a pool, numbered `1..=slots`. A slot runs at most one runner, and that runner runs one job, at a time. A slot has its own workspace, cache directories and runner name.
- **Runner instance**: one JIT-configured, ephemeral `actions/runner` process. It is created for a slot, takes exactly one job (or none, if stopped while idle), and is never reused.
- **Runner name**: `{name_prefix}-{slot}-{host_id}-{seq}`. `host_id` is a stable 6-hex identifier per machine, and `seq` is a per-slot counter. Names never repeat, so GitHub never has to arbitrate between two runners with the same name.

## 5. Behaviour

### 5.1 Slot model

Each pool has a fixed `slots = N`. aulë keeps exactly N slots active. Idle runners are cheap on owned hardware, so there is no scaling logic in v1, and with it no wrong-victim bug (L1).

### 5.2 Slot lifecycle

```
           ┌──────────────────────────────────────────────┐
           ▼                                              │
 PREPARE ──► REQUEST_JIT ──► RUNNING ──► (job ends) ──► CLEANUP
   │             │  ▲            │                         │
   │   transient │  │ backoff    │ drain / stop requested  │
   │       error └──┘            ▼                         │
   │   fatal error ──────────► FAILED (pool health=down)   │
   └───────────────────────────────────────────────────────┘
```

1. **PREPARE**: build a fresh **slot runner root** (`{slot}/root`) from the verified install (§5.6), as a tree of hard links. The install's files are root-owned and read-only, so a job can't change what other slots run. Every cycle gets a new root, because the runner writes into its own directory: `.runner`, `.credentials`, `.credentials_rsaparams`, `_diag/`, `_work/` and a `run-helper.sh` copied from its template. `run.sh` resolves symlinks back to the real directory, so symlinking to a shared install doesn't work (verified 2026-11-28). The previous cycle's `_diag` is kept as `{slot}/diag.prev` for debugging. Everything else from the old root is deleted.
2. **REQUEST_JIT**: `POST /orgs/{org}/actions/runners/generate-jitconfig` (or `/repos/{owner}/{repo}/…`) with `name`, `runner_group_id`, `labels` and `work_folder`. GitHub returns `runner.id` and `encoded_jit_config`. The config is passed to the runner in the `ACTIONS_RUNNER_INPUT_JITCONFIG` environment variable, **never on the command line**. Any local user can read a process's command line, but its `/proc/<pid>/environ` is mode 0400 (verified 2026-11-28: the runner connects with no arguments, and its command line is just `Runner.Listener run`). **`labels` must list every label, including `self-hosted`, the OS and the architecture.** A JIT runner gets only the labels it's given, with no defaults (verified 2026-11-27). aulë sends those three, then the pool's own, unless the pool sets `generic_labels = false`: then only the pool's own (a runner with no `self-hosted` label is accepted, verified 2026-11-29). GitHub gives a job to any runner that has every label the job asks for, so with the three a pool also takes jobs asking only for them, like `runs-on: [self-hosted, macOS]`. Without them it takes only jobs naming its labels, and `runs-on: [self-hosted, my-label]` no longer matches it.
3. **RUNNING**: spawn `{slot}/root/run.sh` with no arguments, as the pool's job user, in its own process group, with a curated environment (§9). Stream its stdout and stderr into aulë's log, tagged with pool, slot and runner. Parse lines like `Running job: …` and `Job … completed with result: …` to track `idle` and `busy`, and `… is deprecated and cannot receive messages` to raise `runner-outdated` (§5.6).
4. **CLEANUP**: after the runner exits, kill anything left in its process group (strays a job left running), wipe the workspace, enforce cache caps, and delete the GitHub registration if it still exists (an idle runner that was stopped). Then loop.

### 5.3 Supervision

- aulë is the parent of every runner process. It holds the `Child` handle and the process group ID, and reaps exits directly. Nothing is tracked through files or found by pattern-matching.
- The runner and everything it spawns run in a process group (and on Linux, a cgroup under aulë's unit where available), so cleanup can't miss descendants.
- If the runner crashes, CLEANUP still runs and the slot restarts with a fresh JIT config. Repeated crashes back off exponentially (1 s → 5 min).
- If aulë itself is killed, systemd or launchd restarts it. On start it reconciles: it lists the pool's runners on GitHub whose names have this machine's `host_id`, deletes offline leftovers, and starts slots from scratch.

### 5.4 Workspace and caches

- **Workspace** (`{slot}/root/_work`, inside the slot runner root): rebuilt in PREPARE with the rest of the root. Nothing a job leaves there survives. That includes checkouts, so there's no stale LFS or git state (L9).
- **LFS object cache** (optional, `lfs_cache = true`): a per-slot `lfs.storage` outside the workspace, set for the runner through `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`. Fresh checkouts reuse LFS objects that are already downloaded, which saves time and GitHub LFS bandwidth.
- **Caches**: declared per pool, persisted per slot (or per pool, if marked `shared = true`, read-mostly), and each exposed to jobs through an environment variable:

  ```toml
  [[pools.skeptic.caches]]
  name = "cargo-target"; env = "CARGO_TARGET_DIR"; per_slot = true; max_size = "20GiB"
  [[pools.skeptic.caches]]
  name = "toolcache";    env = "RUNNER_TOOL_CACHE"; per_slot = true; max_size = "15GiB"; keep_newest_per_tool = 2
  ```
- Caps are enforced in CLEANUP. Over the cap, aulë evicts least-recently-used entries (by top-level directory atime or mtime). For `RUNNER_TOOL_CACHE` it keeps the newest `keep_newest_per_tool` versions of each tool (L8).
- `aule cache ls|prune [--pool] [--slot]` inspects and prunes caches by hand.

### 5.5 Stopping, draining, updating

- `aule drain [--pool P] [--slot N]`: idle slots stop now (their runner is stopped and deregistered). Busy slots finish their job, then stop. Drained slots stay stopped until `aule resume`.
- Service stop (SIGTERM): drain everything, waiting up to `shutdown_grace` (default 6 h, configurable), then stop. On a second SIGTERM, or when the grace period runs out, it stops busy runners and logs which jobs were cut off. systemd's `TimeoutStopSec` and launchd's `ExitTimeOut` are set from `shutdown_grace`.
- `aule restart --graceful` (used by package upgrades): drain, re-exec the new binary, resume. Running jobs are never cut off (L1).
- Changes to `aule.toml` are picked up by `aule reload` or SIGHUP. A slot count that grows starts new slots. One that shrinks drains the highest-numbered idle slots first and never touches busy ones.

### 5.6 Runner binary management

- aulë downloads `actions/runner` releases into `{state_dir}/runner/{version}/`, checks each against the SHA-256 published in the release notes, and runs slots from that directory (read-only for the job user).
- Version policy: `runner_version = "latest"` (default) or a pinned `"2.338.2"`. With `latest`, aulë checks for a new release every 6 h, downloads and verifies it, and switches each slot over at its next PREPARE. It never swaps a running runner.
- **JIT runners never self-update.** The JIT config's `.runner` settings carry `DisableUpdate: True`, and once GitHub deprecates a version it refuses the runner immediately: `Runner version v2.333.0 is deprecated and cannot receive messages … stop the service, no retry needed` (verified 2026-11-27 with 2.333.0, while 2.338.2 was current). So aulë must keep `runner_version` current. With `latest` it checks for releases every 6 h and fetches a new version before the old one is deprecated. aulë treats that log line, or the listener's "terminated" exit, as a fatal `runner-outdated` pool error: it fetches the newest release at once and retries, and never loops on the old binary.

## 6. CLI

```
aule run                     # the daemon (foreground). What the service runs.
aule status [--json]         # pools, slots: state, runner name, job (repo/run) if busy, uptime, GitHub view
aule doctor [--pool P]       # preflight checks; exit code is non-zero on any failure
aule drain|resume [--pool P] [--slot N]
aule reload                  # re-read aule.toml
aule logs [--pool P] [--slot N] [-f]
aule cache ls|prune [--pool P] [--slot N]
aule service install|uninstall [--user U]   # writes and enables the systemd unit or launchd plist
aule token check [--pool P]  # validity, type, scopes or permissions, expiry
aule init [--token-file F] [--repair]   # interactive host setup: adds a pool, or checks and repairs the host
```

`aule init` is the one setup command: it takes a fresh host to running runners, and fixes up an existing one. On a host that already has pools it first asks whether to add a pool or check and repair the host; `--repair` goes straight to the repair. doctor reports, init fixes. Each step below reads the host's state first and acts only if something is missing. Every change is listed in the plan init shows and confirms before writing, so on a healthy host `--repair` prints only ✓ lines and changes nothing. If a step fails, init stops with the error; the ✓ lines above it say what was done. (Listing what is still to do is not built yet.) It never starts or restarts aulë after a failure, and running it again picks up where it stopped: a copy that was installed but not restarted for, and on macOS a service definition that was changed but not reloaded, are noticed by the next run. The steps:

1. **Binary.** If anyone but root could change the running binary (a Homebrew install), offer, defaulting to Yes, to install a copy at `/usr/local/bin/aule`. It copies from the file it opened, owned by root, mode 755. The copy is written to a temporary name and renamed into place. It is then checked by hash and ownership, and every later step uses it.
2. **Token.** If another pool already has a token for the same org or repo and GitHub still accepts it there, offer to use it, defaulting to Yes; the new pool gets its own copy in its own token file. A token GitHub rejects is named and not offered. If a `--token-file` fails the check on a terminal, explain why and ask for the token instead; off a terminal it stays an error. The `--token-file` source is never deleted; init says so at the end.
3. **Pool questions.** As now, plus "Do this pool's jobs use Git LFS?" (Yes adds `git-lfs` to `require_tools`; the default is Yes if another pool requires it). Turning LFS on for an existing pool in repair mode is still to come; until then, add `git-lfs` to the pool's `require_tools` by hand and run `--repair`.
4. **Git LFS filter.** If a pool requires `git-lfs` (the new one, or in repair mode any) and the git on the default PATH lacks the filter in its system config, set `filter.lfs.clean`, `smudge`, `process` and `required` with `git config --system`, and read it back. That runs as root if that `git` is root-only. Otherwise, as with Homebrew's git, whose system config is in the admin's own prefix, it runs as the user who ran sudo; without one, init says how to set it by hand. On macOS `/usr/bin/git` is Apple's shim, so init checks and runs the git it leads to, in the selected Xcode or Command Line Tools; an Xcode that belongs to the admin keeps its system config in root's `/etc/gitconfig`, which init then leaves to the admin. git runs with umask 022, so a config file it creates is readable by job users. If setting the filter fails, init says so and carries on; doctor's check then keeps aulë from starting. If `git-lfs` itself is missing, init prints how to install it (`brew install git-lfs`, `apt install git-lfs`), and doctor's failed tool check keeps init from starting aulë. Setting the filter needs no restart.
5. **Service definition.** Install it if it is missing, as now. If it runs a different binary than the one from step 1 (the copy, or the running binary when only root can change that), offer to point it at that one. The question is asked with step 1's and the change is listed in the summary. The old definition is copied next to the config (`/etc/aule/<name>.bak-<time>`), and the definition is edited in place where it names the old binary, so the admin's other settings stay; a definition loaded from elsewhere (the .deb's unit) gets a fresh one in `/etc/systemd/system`. Only a definition that runs a file named `aule` by its full path is moved. Then reload. systemd: `daemon-reload` and restart. launchd: `bootout`, wait until aulë has drained and exited, then `bootstrap`; init says that it waits for running jobs, and if the restart is declined it prints the commands.
6. **doctor**, then start or restart aulë. It restarts only when the binary, the service definition or a pool changed.

Rule for every step: root never runs a binary that anyone but root could change. That is why init sets the LFS filter with `git config` and never runs `git lfs install`: Homebrew's git-lfs belongs to the admin. Every child process gets a cleared environment with HOME, USER, LOGNAME and PATH (the default PATH) set explicitly. A child that runs as the sudo user gets that user's uid and gid from the password database and no supplementary groups (setting them would need `unsafe` code, which the crate forbids). No step installs packages (no brew, no apt). The token never appears in argv, the environment or a log.

`aule status` reconciles what aulë believes with what GitHub reports, and flags mismatches (for example, a runner reported offline while its process is alive). That shows things like the transient "all offline" view seen on 2026-11-27 instead of hiding them.

`aule doctor` checks:
- the org or repo exists
- the token or App can list runners and generate JIT configs
- the runner group exists and allows the target repos
- the labels are valid
- the job user exists and isn't an admin or sudoer
- the directories have the right ownership and modes
- free disk space against the cache caps
- the runner version is allowed by GitHub
- the declared tools are present (§10)
- when `git-lfs` is on the slot PATH, that the job user's git has the Git LFS filter (`git lfs install`), failing if the pool requires `git-lfs` and warning if not. Without it `git lfs pull` leaves pointer files in place of LFS files (L9). Debian's and Ubuntu's git-lfs package sets it system-wide; Homebrew's doesn't, so `aule init` sets it for pools that require `git-lfs` (step 4 above), and doctor's fix for such a pool is `sudo <full path to this aule> init --repair`. Nothing runs as the job user: doctor runs as root in an admin's terminal, and a job could take over any process of the job user's (ptrace) and type into that terminal. doctor reads the job user's `~/.gitconfig` and `$XDG_CONFIG_HOME/git/config` as files, walking from the real folder above the home by file descriptor so nothing can be swapped between a check and an open: no link is followed on the way (a job could point one at a device), only regular files the job user owns, opened non-blocking, includes not followed. It runs `git config` itself for the system and command-line scopes, which the admin controls: with `GIT_CONFIG_GLOBAL=/dev/null`, a home that doesn't exist, the system PATH and, from the slot's environment, only the `GIT_CONFIG_*` variables that pick those scopes. If the pool sets `GIT_CONFIG_GLOBAL`, doctor warns that it can't tell rather than guess. It runs that `git` only if no pool's job user could have replaced it (owns, or can write through a group or as anyone, the binary, a link on the way to it, or a folder above any of them; anything it can't check counts as replaceable), runs the resolved file, and kills it and anything it started after 10 s. doctor escapes control and invisible formatting characters in everything it prints, and shows at most 100 characters of a value, since some of it quotes files a job can write.
- that the service definition runs a binary only root can change, and the same binary as the one running doctor. If others could change it, that is a failure, so `aule init` doesn't start or restart the service; the fix doctor prints is `sudo <full path to this aule> init --repair`, which offers a root-owned copy and points the service at it. If the definition starts aulë through a wrapper or by a bare name, doctor can't tell which binary runs: that is a warning, `aule init` doesn't default to starting or restarting the service, and it doesn't move such a service. A different binary from the one running doctor is a warning too. If the binaries differ, doctor prints the fix, naming this binary by its full path, since plain `aule` under sudo would find the old copy. When the service runs init's copy at `/usr/local/bin/aule` and this binary isn't root's alone (Homebrew after an upgrade), the fix is `sudo <full path to this aule> init --repair`; otherwise it is the command that copies this one over the service's. A definition that names a file that isn't there is a failure
- on macOS, that there are developer tools with a git: the Xcode or Command Line Tools that `xcode-select` selected or, with nothing selected, the default places macOS itself falls back to. doctor reads this without running anything (the stubs can open an install dialog). Without them `/usr/bin/git` is only a stub, so this is a failure when a pool's git is `/usr/bin/git` and a warning when its jobs use another git. A pool whose env sets `DEVELOPER_DIR` is checked against that folder instead
- on macOS, whether the job user can use Xcode if requested

The CLI talks to the daemon over a Unix socket (`{run_dir}/aule.sock`, mode 0660, group `aule`), so `status`, `drain` and the rest don't need root.

## 7. Health, logging and alerts

- **Error classes**:
  - **Fatal**: 401 bad credentials, a missing org or repo (404), missing permissions (403). These stop the affected pool's slots from requesting new runners. Running jobs carry on.
  - **Transient**: network failures, 5xx responses, secondary rate limits. These back off with jitter.
  - **Rate limit**: aulë honours `x-ratelimit-reset` and `retry-after`.
- **Pool health**: `up` / `degraded` (some slots failing) / `down` (fatal error), shown in `aule status`.
- **Logs**: structured (JSON or logfmt), to journald on Linux and the unified log on macOS (subsystem `org.aule`), or a file.
- **Metrics** (optional `[metrics] listen = "127.0.0.1:9184"`), as Prometheus text:
  - `aule_slots{pool,state}`
  - `aule_jobs_total{pool,result}`
  - `aule_job_duration_seconds`
  - `aule_jit_errors_total{pool,class}`
  - `aule_cache_bytes{pool,cache}`
  - `aule_token_expiry_seconds{pool}`
- **Alerts** (optional): `[alerts] command = "/usr/local/bin/notify %s"` and/or `webhook = "https://…"`. They fire when pool health changes, when a token expires within 14 days, when free disk drops below a threshold, and on crash loops.

## 8. Platform integration

| | Linux | macOS |
|---|---|---|
| Service | systemd system unit `aule.service`: `Type=notify`, `Restart=always`, `NoNewPrivileges`, `ProtectSystem=strict`, `ReadWritePaths=` the state dirs, `KillMode=mixed`, `TimeoutStopSec` from `shutdown_grace`. | launchd `/Library/LaunchDaemons/org.aule.daemon.plist`: `KeepAlive`, `RunAtLoad`, `ExitTimeOut`, `ProcessType=Background`. aulë runs in the foreground, with no forking or `nohup` (L3). |
| Users | Supervisor user `aule`. Job user per pool, default `aule-<pool>`, created with `useradd --system`, a locked password and no extra groups. | Hidden standard users created with `sysadminctl` and `dscl IsHidden 1`. aulë refuses to use an admin user. |
| Paths | `/etc/aule/aule.toml`, `/etc/aule/secrets/` (0700 root or aule), `/var/lib/aule/`, `/var/log/aule/` (if logging to a file). | Homebrew prefix: `$(brew --prefix)/etc/aule/aule.toml`, `/Library/Application Support/aule/`. |
| Privilege split | The daemon runs as root only to spawn runners as job users (`setuid` per child). The alternative is to run as `aule` with `CAP_SETUID`/`CAP_SETGID` only. See open question Q1. | Runs as root, launching each runner with `posix_spawn` as the job user. |

### 8.1 Hosts and platforms

A pool runs on exactly one machine, and every machine runs its own `aule` daemon. There is no cluster or controller. Linux pools need a Linux host. macOS pools, and anything that has to run macOS (including aulë's own macOS tests), need an Apple silicon Mac. macOS can't be virtualized on other hardware, and Apple's licence allows macOS VMs only on Apple hardware. Workflows choose a platform by label:

```yaml
jobs:
  linux: { runs-on: [self-hosted, skeptic-baremetal] }
  macos: { runs-on: [self-hosted, macOS, skeptic-macmini] }
```

A non-Mac host can store and serve macOS VM images (a `tart push` to any OCI registry), and can drive a Mac over SSH, but can't run them.

### 8.2 macOS integration tests in a Tart VM

aulë's macOS code changes the system: it creates hidden users, installs and boots launchd daemons, and kills and recovers processes. It's tested in a throwaway [Tart](https://tart.run) VM on the test Mac, never on the host itself.

- **One VM at a time.** The test Mac also runs simulators, agent work and real runner slots, and Apple allows at most 2 macOS VMs per Mac. So the harness holds a host-wide lock (`/tmp/aule-tart.lock`, `flock`/`lockf`) and runs one VM at a time. A second test run waits for the lock, with a timeout. It doesn't start a second VM.
- **Base image**: a pinned macOS image with Homebrew and `jq` (`aule-test-base`), built once from a Cirrus Labs image and stored on the test Mac (optionally pushed to a registry). Each run uses `tart clone aule-test-base aule-test-<run>`, a copy-on-write clone, so it costs only what the run writes.
- **Run**:
  1. clone, then `tart run --no-graphics`
  2. wait for SSH
  3. copy in the built `aule` binary and a test `aule.toml`, pointed at a throwaway test org, or at a fake GitHub API on the host
  4. run the scenario suite
  5. collect logs
  6. `tart stop` and `tart delete`, always, including on failure, via a trap
- **Scenarios**:
  - `aule service install` creates a hidden standard user, refuses an admin user, and bootstraps the daemon
  - slots reach RUNNING
  - `kill -9` of a runner, then of aulë, recovers
  - drain waits for a fake busy job
  - `aule service uninstall` leaves no user, plist or processes
  - `nohup`-free start-up works under launchd (L3)
- **Entry point**: `cargo xtask test-macos`. It runs locally on the test Mac, or from a Linux host or CI job over SSH to it.
- **Resources**: a VM with 4 CPUs and 8 GB of memory, a time limit per run (default 20 min), and a check for at least 60 GB of free disk before cloning.

## 9. Security model

**Threats considered**
1. A job reads the GitHub admin credential.
2. A job running for one repo tampers with what a later job (possibly another repo's) reuses.
3. A job escalates to root or to the owner's account.
4. A fork PR runs untrusted code.

**Measures**
- **Credentials**: aulë reads them from a root-only file (`/etc/aule/secrets/<pool>.token`, mode 0600) or a GitHub App key. Only the aulë process holds them. Runners get a single-use JIT config and nothing else. Job users can't read the supervisor's `/proc/<pid>/environ` because it's a different uid (L6). The JIT config itself is readable by the job that runs under it, through `.credentials` in the slot root and the listener's environment. It is **not** in the job steps' environment: the runner removes `ACTIONS_RUNNER_INPUT_*` before running steps (verified 2026-11-28, `env | grep -c ACTIONS_RUNNER_INPUT_JITCONFIG` printed 0 in a job). That's accepted, because it authenticates only that one single-use runner, which is deleted after the job. Other local users can't read it, because it never appears on a command line.
- **GitHub App auth is preferred.** You configure `app_id`, `installation_id` and a private key, and aulë mints 1-hour installation tokens itself. There's no long-lived PAT to expire or revoke silently (L4). PATs (fine-grained: org "Self-hosted runners: read & write" only) remain supported.
- **Environment**: a runner's environment is built from an allowlist (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, cache variables and the pool's `env = {}`), never inherited from the daemon. `PATH` is the pool's `path_prepend`, then `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`. On macOS, `/opt/homebrew/bin:/opt/homebrew/sbin` come first in that default, as on GitHub's hosted macOS runners, so Homebrew's tools (`git-lfs`, a current `bash`) are found without a `path_prepend`.
- **Persistence between jobs** is limited to the declared caches (§5.4). Caches are per slot by default, so one slot can't poison another's. The spec states plainly that a cache can be poisoned by a job in the same pool. Pools that hold secrets (deploys) should use a separate pool with `caches = []`, its own job user, and a runner group restricted to protected-branch workflows.
- **Job users** are never in `sudo`, `admin`, `wheel` or `docker` (doctor enforces this). The systemd unit uses `NoNewPrivileges`, so `sudo` can't elevate.
- **Docs and `doctor` warnings** cover fork PRs and `pull_request_target` on self-hosted runners.

## 10. Configuration

`/etc/aule/aule.toml`:

```toml
host_id = "auto"                  # stored in state_dir on first start
state_dir = "/var/lib/aule"
runner_version = "latest"          # or "2.338.2"
shutdown_grace = "6h"

[alerts]
command = "/usr/local/bin/notify %s"

[pools.skeptic]
scope        = { org = "SkepticDogSoftware" }      # or { repo = "owner/name" }
auth         = { app_id = 123456, installation_id = 789, key_file = "/etc/aule/secrets/skeptic.pem" }
# auth       = { token_file = "/etc/aule/secrets/skeptic.token" }
slots        = 5
labels       = ["skeptic-baremetal"]               # added to self-hosted, OS, arch
# generic_labels = false                           # only the labels above: jobs must name one
runner_group = "Default"
name_prefix  = "baremetal-runner"
user         = "aule-skeptic"
env          = { JAVA_HOME = "/usr/lib/jvm/temurin-25-jdk-amd64" }
path_prepend = ["~/.cargo/bin"]                    # relative to the job user's home
require_tools = ["git", "git-lfs", "cc", "pkg-config", "gh"]   # checked by doctor
caches = [
  { name = "cargo-target", env = "CARGO_TARGET_DIR",  per_slot = true, max_size = "20GiB" },
  { name = "toolcache",    env = "RUNNER_TOOL_CACHE", per_slot = true, max_size = "15GiB", keep_newest_per_tool = 2 },
]

[pools.web]
scope  = { org = "OtherOrg" }
auth   = { token_file = "/etc/aule/secrets/web.token" }
slots  = 6
user   = "aule-web"
```

## 11. Distribution

- **crates.io**: `cargo install aule`. Then `sudo aule service install` writes the unit or plist and creates users. Rust MSRV: latest stable minus 2.
- **Homebrew**: the existing tap [`reka18/homebrew-tap`](https://github.com/reka18/homebrew-tap), which already ships CodeSmith (`brew install reka18/tap/aule`), and homebrew-core later. The formula installs the binary and a `service do … end` block, so `sudo brew services start aule` runs it as a LaunchDaemon. A caveats message points to `aule init`.
- **apt**: a `.deb` built with `cargo-deb`, published to a signed apt repo (GitHub Pages + `reprepro`, or Cloudsmith or packagecloud). postinst creates the `aule` user and group, installs `aule.service` (disabled until `aule init` has written a config), and `prerm` drains gracefully. Supports amd64 and arm64.
- **Releases follow [CodeSmith's process](https://github.com/reka18/codesmith/blob/main/RELEASING.md)**, reusing its scripts and keys rather than inventing a second pipeline:
  - Builds and signing happen on the owner's machines. GitHub hosts the code and the release page, and holds no signing keys.
  - Artefacts: static musl Linux tarballs (x86_64, aarch64, linked with zig), macOS arm64 and x86_64 tarballs, and the `.deb`s.
  - macOS binaries are codesigned with the existing Developer ID Application key and notarized with notarytool on the Mac that holds them (adapting `scripts/sign-macos.sh`).
  - `SHA256SUMS` is signed with minisign (`SHA256SUMS.minisig`, adapting `scripts/sign-release.sh`), using an aulë key separate from CodeSmith's. `aule upgrade` (if added) and the install script check it against the public key compiled in.
  - The release stays a draft until both signing steps are done. A script modelled on `update-homebrew.sh` then pins the signed sha256 values into `Formula/aule.rb` in the tap.
- **CI**: GitHub Actions for tests, on aulë's own self-hosted pools once they're dogfooding. Release builds and signing don't run in CI.

## 12. Implementation notes

- Crates: `tokio`, `reqwest` (rustls), `serde` + `toml`, `clap`, `tracing` + `tracing-journald`, `nix` (process groups, setuid, signals), `sd-notify`, `jsonwebtoken` (App JWT), `octocrab` (optional) or a thin typed client covering roughly 6 endpoints.
- GitHub endpoints used:
  - `generate-jitconfig`
  - list, get and delete runners
  - list runner groups
  - App: `POST /app/installations/{id}/access_tokens`
  - `GET /repos/actions/runner/releases/latest`
- Module layout: `config`, `github` (client, auth, error classes), `runner` (download, verify, spawn), `slot` (state machine), `pool`, `supervisor`, `cache`, `ipc` (socket and CLI), `platform::{systemd,launchd}`, `doctor`.
- Testing:
  - Unit tests for the slot state machine with a fake GitHub and a fake runner (a script that prints the real runner's log lines and exits with chosen codes).
  - Integration tests: Linux in a container, macOS in one throwaway Tart VM at a time (§8.2), both against a throwaway test org or a fake GitHub API.
  - Chaos tests: kill the runner, kill aulë, drop the network, revoke the token, fill the disk.

## 13. Roadmap

- **v0.1 (MVP)**: Linux, one or more pools, fixed slots, JIT config, PAT auth, workspace wipe, `status`, `doctor`, `drain`, a systemd unit, `cargo install`.
- **v0.2**: macOS and launchd, GitHub App auth, caches with caps, metrics and alerts, Homebrew tap, `.deb`.
- **v0.3**: graceful self-upgrade, `aule cache`, per-slot cgroup resource limits (CPU and memory per slot, so one job can't starve the others).
- **v0.2 (continued)**: `aule init` as the one host setup command (§6). Built: the root-owned binary copy, `--repair`, re-pointing the service, the Git LFS question and filter, token reuse, and doctor's checks of the service binary and the macOS developer tools. Still to do: turning Git LFS on for an existing pool from `--repair`, and listing what is left to do when a step fails.
- **v1.0**: stable config format, signed apt repo, homebrew-core submission.
- **v2 candidates**:
  - bounded on-host scaling (`min_idle`/`max`, idle-only scale-down)
  - per-job isolation: throwaway users or containers on Linux, and a throwaway Tart VM per job on macOS. That starts with `max_vms = 1` per Mac, the same single-VM policy as testing (§8.2), and never more than Apple's limit of 2
  - Linux user namespaces
  - webhook-driven runner start (`workflow_job` events) instead of always-on slots
  - repo-level and enterprise scopes

## 14. Migration from bare-metal-gha-autoscaler

Both hosts that ran the bash fleet now run aulë, so there's no built-in migration tool. To retire a fleet by hand:

1. Run `sudo aule init` to add a pool with the same labels and a different `name_prefix`, and check `aule status`. Workflows that target labels (`skeptic-baremetal`) don't change.
2. Stop the old fleet's service (`launchctl bootout system/<label>` or `systemctl disable --now <unit>`) and its autoscaler and runner loops. Then stop its idle runners and wait for busy ones to finish their job.
3. Deregister and wipe the old runners as the old user, with that user's HOME set explicitly: `sudo -u <user> env -i HOME=<home> PATH=/usr/bin:/bin bash -c 'set -a; . <home>/.fleet.env; set +a; cd <fleet> && ./purge.sh'`. A plain `sudo -u` keeps the admin's HOME on macOS.
4. Remove the old plist or unit. Then delete the old user and its home: `sysadminctl -deleteUser <user>` on macOS, `userdel -r <user>` on Linux.

## 15. Open questions

- **Q1. Privilege model on Linux**: *resolved for v0.1.* The daemon runs as root and drops to the job user per child (`setuid`/`setgid`/`setgroups` before exec), because it's simpler to debug. Running as `aule` with only `CAP_SETUID`/`CAP_SETGID` is a later hardening step.
- **Q2. Job tracking**: is parsing the runner's stdout stable enough, or should aulë poll the runner's `busy` flag on GitHub as well? (Plan: both, with the local signal authoritative.)
- **Q3. Cache poisoning**: should `toolcache` default to per-pool read-only plus a per-slot overlay, instead of per-slot read-write?
- **Q4. macOS signing**: *resolved.* Reuse CodeSmith's Developer ID Application key and notarytool setup (§11). Still to decide: whether aulë gets its own minisign key (recommended, so one key leaking doesn't compromise both tools) and its own notarytool profile name.
- **Q5. Licence**: *resolved.* MIT, matching CodeSmith.
- **Q6. Name**: `aule` (ASCII) for the crate, formula, package and binary, and "Aulë" in prose. Confirm there are no trademark conflicts before publishing.
- **Q7. Runner self-update with JIT**: *resolved.* JIT runners have self-update disabled, and GitHub refuses deprecated versions, so aulë owns runner updates (§5.6).
