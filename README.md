# aulë

Keeps a fixed number of GitHub Actions self-hosted runners ready on machines you own, on Linux and macOS. Each runner is ephemeral and single-use, gets a clean workspace, and runs under a dedicated, unprivileged user. You install one Rust binary with `cargo`, `brew` or `apt`.

Status: **v0.1.1**, on Linux and macOS. The design and roadmap are in [SPEC.md](SPEC.md).

## Why aulë

The usual ways to run self-hosted runners at scale are container-based: [actions-runner-controller](https://github.com/actions/actions-runner-controller) (ARC), which runs each job in a Kubernetes pod, or a runner per Docker container. aulë runs the official runner straight on the machine instead. It fits better when:

- **You have machines, not a cluster.** ARC needs Kubernetes and a controller to keep running. aulë is one binary under systemd or launchd on each machine, with one TOML file.
- **You need macOS.** macOS can't be a container or a Kubernetes node, so container-based setups can't run macOS jobs at all. aulë runs on macOS with launchd, the same as on Linux.
- **Jobs need the real host.** eBPF and other kernel work, Docker builds, Xcode and simulators, GPUs. In a pod these need privileged containers or Docker-in-Docker, which give up most of the isolation containers are for. Under aulë they use the host's tools directly.
- **Caches should stay on local disk.** aulë keeps the caches you declare per slot between jobs, such as the tool cache and Cargo build output, so a big toolchain is downloaded once per slot and Rust builds stay incremental. A pod starts cold unless you add persistent volumes or a cache service.
- **You want hosted-runner hygiene without the hosted bill.** Each runner is single-use and registered just-in-time for one job. Its workspace is wiped before every job, so nothing leaks from one job into the next. Jobs run as a dedicated unprivileged user with an allowlisted environment, and never see the GitHub token. macOS minutes on GitHub-hosted runners cost many times Linux minutes; a Mac you own costs nothing per minute.

A container-based setup is the better choice when:

- **You run untrusted code**, such as pull requests from forks of a public repository. Jobs in one aulë pool share the host and that pool's caches, so a hostile job could tamper with what later jobs use. A container gives each job its own filesystem and processes; for untrusted code, a VM per job is safer still. Per-job isolation is a candidate for a later aulë (SPEC.md §13).
- **You need elastic scale**, across many nodes or down to zero. aulë keeps a fixed number of slots on each machine.
- **The environment must be reproducible from an image.** With aulë, jobs get whatever is installed on the host. `aule doctor` checks that the pool's `require_tools` are there, not their versions.
- **You already run Kubernetes** and want runners managed like everything else there.

## Install

With Homebrew, on macOS or Linux:

```sh
brew install reka18/tap/aule
sudo "$(brew --prefix)/opt/aule/bin/aule" init   # sets up the machine, adds a pool, starts aulë
```

With apt, on Debian or Ubuntu (amd64 or arm64), from [reka18/apt](https://github.com/reka18/apt):

```sh
sudo install -d -m 755 /etc/apt/keyrings
sudo curl -fsSL https://raw.githubusercontent.com/reka18/apt/main/reka18-apt.asc -o /etc/apt/keyrings/reka18-apt.asc
echo "deb [signed-by=/etc/apt/keyrings/reka18-apt.asc] https://github.com/reka18/apt/releases/download/stable ./" \
  | sudo tee /etc/apt/sources.list.d/reka18.list
sudo apt update && sudo apt install aule
sudo aule init                     # adds a pool, then starts aulë
```

The package installs the binary, the systemd unit (not started), `/etc/aule` and group `aule`. Each release's `SHA256SUMS` is signed with minisign; [RELEASING.md](RELEASING.md#checking-a-download) says how to check a download.

From source, on Linux:

```sh
cargo build --release
sudo bash packaging/install.sh     # binary, systemd unit, /etc/aule, group `aule`
sudo aule init                     # step-by-step: adds a pool, then starts aulë
aule status                        # as root, or as a member of group `aule`
```

### What `aule init` does

`sudo aule init` is the one setup command. It takes a fresh machine to running runners, and you run it again to add another pool. It asks its questions first, shows a summary of everything it will change, and changes nothing until you confirm.

- **The binary the service runs.** aulë's service runs as root, so nobody but root should be able to change its binary. A Homebrew install belongs to you, so init offers to install a copy that only root can change at `/usr/local/bin/aule`, and the service runs the copy.
- **The token.** It asks where the runners should register (an organization or one repository) and checks your token against GitHub straight away. If the token can't manage runners, it says which permission is missing. If another pool already has a working token for the same organization or repository, it offers that one and asks for none.
- **The pool.** A name, labels, the number of slots, the job user (which it creates), whether jobs need Docker or Git LFS, and which caches to keep.
- **Git LFS.** For a pool whose jobs use it, init sets the LFS filter in git's system config if it is missing. Homebrew's git-lfs doesn't do that on its own, and without it `git lfs pull` leaves pointer files in the checkout.
- **The service.** If aulë isn't installed as a service yet (installed with `cargo` or `brew` rather than `install.sh` or `apt`), it writes the systemd unit or launchd plist. If an installed service runs another binary than it should, it offers to point it at the right one and keeps the old definition in `/etc/aule`.
- **The check.** It finishes by running `aule doctor` on the new pool, and starts or restarts aulë only if nothing failed.

### Repairing and upgrading

`sudo aule init --repair` checks the setup of a machine that already has pools and fixes what it can, without adding a pool. It goes through the same steps as above except the pool questions, runs `aule doctor` on every pool, and restarts aulë only if something changed. On a healthy machine it asks nothing and changes nothing. When `aule doctor` finds something init can fix, the command it prints is this one.

After `brew upgrade aule`, the copy in `/usr/local/bin` is still the old version. Bring it up to date with:

```sh
sudo "$(brew --prefix)/opt/aule/bin/aule" init --repair
```

Name the new binary by its full path, as here: plain `sudo aule` may find the old copy. After `apt upgrade` nothing more is needed; restart aulë when it suits you (`sudo systemctl restart aule`; running jobs finish first).

### Tokens

A pool's token needs to manage self-hosted runners. For a fine-grained token that's organization permission "Self-hosted runners: read and write" for an org pool, or repository "Administration: read and write" for a repo pool. A classic token needs `admin:org` or `repo`. Jobs never see the token: each runner gets a single-use just-in-time configuration instead.

### By hand

To set things up by hand instead, edit `/etc/aule/aule.toml` (see `packaging/aule.toml.example`), put each token in `/etc/aule/secrets/` with mode 600, and run `sudo aule doctor`. For the binary alone: `cargo install --locked --git https://github.com/reka18/aule`.

## Use

```sh
aule status [--json]                     # pools, health, and what each slot is doing
sudo aule doctor [--pool P]              # checks the config, token, job user, tools and service; prints a fix for what fails
sudo aule init                           # adds a pool
sudo aule init --repair                  # checks the setup and fixes what it can
aule drain [--pool P] [--force]          # idle slots stop now, busy ones after their job
aule resume [--pool P]
sudo systemctl stop aule                 # drains, then forces after shutdown_grace
```

In a workflow, target a pool by its labels: `runs-on: [self-hosted, my-label]`. A pool with `generic_labels = false` takes only jobs that name its own labels, so target it with `runs-on: my-label`.

Named for Aulë, the smith of the Valar.
