# aulë

Keeps a fixed number of GitHub Actions self-hosted runners ready on machines you own, on Linux and macOS. Each runner is ephemeral and single-use, gets a clean workspace, and runs under a dedicated, unprivileged user. You install one Rust binary with `cargo`, `brew` or `apt`.

Status: **v0.1 in progress** (Linux). The design is in [SPEC.md](SPEC.md).

## Install (Linux, from source)

```sh
cargo build --release
sudo bash packaging/install.sh          # binary, systemd unit, /etc/aule, group `aule`
sudo $EDITOR /etc/aule/aule.toml         # see packaging/aule.toml.example
sudo install -m 600 /dev/stdin /etc/aule/secrets/example.token <<< "$TOKEN"
sudo aule doctor                         # checks the config, token, GitHub access, users and tools
sudo systemctl enable --now aule
aule status                              # as root, or as a member of group `aule`
```

Or, for the binary alone: `cargo install --locked --git https://github.com/reka18/aule`.

A pool's token needs to manage self-hosted runners. For a fine-grained token that's organization permission "Self-hosted runners: read and write" for an org pool, or repository "Administration: read and write" for a repo pool. A classic token needs `admin:org` or `repo`. Jobs never see the token: each runner gets a single-use just-in-time configuration instead.

## Use

```sh
aule status [--json]                     # pools, health, and what each slot is doing
aule drain [--pool P] [--force]          # idle slots stop now, busy ones after their job
aule resume [--pool P]
sudo systemctl stop aule                 # drains, then forces after shutdown_grace
```

In a workflow, target a pool by its labels: `runs-on: [self-hosted, my-label]`.

Named for Aulë, the smith of the Valar.
