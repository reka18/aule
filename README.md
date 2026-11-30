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
sudo "$(brew --prefix)/opt/aule/bin/aule" init   # adds a pool, installs the service, starts aulë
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

`aule init` asks where the runners should register (an organization or one repository) and checks your token against GitHub straight away. If another pool already has a working token for the same organization or repository, it offers that one and asks for none. If the token can't manage runners, it says which permission is missing. It then asks for a pool name, labels, the number of slots, the job user (and creates it), whether jobs need Docker or Git LFS, and which caches to keep. For Git LFS it also sets the LFS filter in git's system config if it is missing, which Homebrew's git-lfs doesn't do on its own. Before changing anything it shows exactly what it will write. It finishes by running `aule doctor` on the new pool and starting aulë. If aulë isn't installed as a service yet (installed with `cargo` or `brew` rather than `install.sh` or `apt`), it offers to write the systemd unit or launchd plist for the binary it runs from. If anyone but root could change that binary, as with a Homebrew install, it first offers to install a copy that only root can change at `/usr/local/bin/aule`, and the service runs the copy. Run it again to add another pool.

`sudo aule init --repair` checks the setup of a host that already has pools and fixes what it can, without adding a pool; on a healthy host it changes nothing. After `brew upgrade aule`, run `sudo "$(brew --prefix)/opt/aule/bin/aule" init --repair` (plain `sudo aule` may find the old copy): it brings the copy in `/usr/local/bin` up to date and offers to restart aulë. If the service still runs Homebrew's binary, or another aulë than the one you ran, it offers to point the service at the right one and keeps the old service definition in `/etc/aule`.

A pool's token needs to manage self-hosted runners. For a fine-grained token that's organization permission "Self-hosted runners: read and write" for an org pool, or repository "Administration: read and write" for a repo pool. A classic token needs `admin:org` or `repo`. Jobs never see the token: each runner gets a single-use just-in-time configuration instead.

To set things up by hand instead, edit `/etc/aule/aule.toml` (see `packaging/aule.toml.example`), put each token in `/etc/aule/secrets/` with mode 600, and run `sudo aule doctor`. For the binary alone: `cargo install --locked --git https://github.com/reka18/aule`.

## Use

```sh
aule status [--json]                     # pools, health, and what each slot is doing
aule drain [--pool P] [--force]          # idle slots stop now, busy ones after their job
aule resume [--pool P]
sudo systemctl stop aule                 # drains, then forces after shutdown_grace
```

In a workflow, target a pool by its labels: `runs-on: [self-hosted, my-label]`. A pool with `generic_labels = false` takes only jobs that name its own labels, so target it with `runs-on: my-label`.

Named for Aulë, the smith of the Valar.
