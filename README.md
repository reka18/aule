# aulë

Keeps a fixed number of GitHub Actions self-hosted runners ready on machines you own, on Linux and macOS. Each runner is ephemeral and single-use, gets a clean workspace, and runs under a dedicated, unprivileged user. You install one Rust binary with `cargo`, `brew` or `apt`.

Status: **v0.1** (Linux). The design and roadmap are in [SPEC.md](SPEC.md).

## Install (Linux, from source)

```sh
cargo build --release
sudo bash packaging/install.sh     # binary, systemd unit, /etc/aule, group `aule`
sudo aule init                     # step-by-step: adds a pool, then starts aulë
aule status                        # as root, or as a member of group `aule`
```

`aule init` asks where the runners should register (an organization or one repository) and checks your token against GitHub straight away. If the token can't manage runners, it says which permission is missing. It then asks for a pool name, labels, the number of slots, the job user (and creates it), whether jobs need Docker, and which caches to keep. Before changing anything it shows exactly what it will write. It finishes by running `aule doctor` on the new pool and starting aulë. If aulë isn't installed as a service yet (installed with `cargo` or `brew` rather than `install.sh` or `apt`), it offers to write the systemd unit or launchd plist for the binary it runs from, a Homebrew install's `opt` link included; it warns first if anyone but root could change that binary. Run it again to add another pool.

A pool's token needs to manage self-hosted runners. For a fine-grained token that's organization permission "Self-hosted runners: read and write" for an org pool, or repository "Administration: read and write" for a repo pool. A classic token needs `admin:org` or `repo`. Jobs never see the token: each runner gets a single-use just-in-time configuration instead.

To set things up by hand instead, edit `/etc/aule/aule.toml` (see `packaging/aule.toml.example`), put each token in `/etc/aule/secrets/` with mode 600, and run `sudo aule doctor`. For the binary alone: `cargo install --locked --git https://github.com/reka18/aule`.

## Use

```sh
aule status [--json]                     # pools, health, and what each slot is doing
aule drain [--pool P] [--force]          # idle slots stop now, busy ones after their job
aule resume [--pool P]
sudo systemctl stop aule                 # drains, then forces after shutdown_grace
```

In a workflow, target a pool by its labels: `runs-on: [self-hosted, my-label]`.

Named for Aulë, the smith of the Valar.
