# Releasing aulë

Releases are built and signed on our own Macs, the same way tailbus's and
tailhop's are (these scripts are theirs, renamed).
GitHub hosts the code and the release page, and Homebrew downloads the
tarballs from that page. Debian and Ubuntu machines install the same Linux
binaries as `.deb` packages from reka18's apt repository
([reka18/apt](https://github.com/reka18/apt), signed with its own OpenPGP
key). No CI system holds a secret or a signing key.

## What a release contains

`aule` for four targets, all built on one Apple Silicon Mac by
`scripts/release.sh`:

| Target | Built with | Notes |
|---|---|---|
| `aarch64-apple-darwin` | `cargo build` | native |
| `x86_64-apple-darwin` | `cargo build` | cross-compiled with Xcode's SDK; smoke-tested under Rosetta |
| `aarch64-unknown-linux-musl` | `cargo zigbuild` | static |
| `x86_64-unknown-linux-musl` | `cargo zigbuild` | static |

The Linux binaries are static musl builds, so they have no glibc version
floor: a glibc build from a newer distribution won't run on an older one
(Ubuntu 24.04 has glibc 2.39, Arch has 2.43). The only C code is ring's
(rustls's cryptography), which
[cargo-zigbuild](https://github.com/rust-cross/cargo-zigbuild) compiles and
links with zig against musl. The macOS binaries target macOS 11 and later
(`MACOSX_DEPLOYMENT_TARGET`).

Each build is packaged as `aule-<version>-<target>.tar.gz`, containing a
`aule-<version>-<target>/` folder with the binary, `LICENSE`, `README.md`,
`SPEC.md` and `packaging/` (`install.sh`, the systemd unit, the launchd plist
and the example config), plus a `SHA256SUMS` file. The text files come from
`HEAD` with `git archive`, so only committed, tracked files ship.

The `.deb` packages hold the released static binary as `/usr/bin/aule`, the
systemd unit `packaging/deb/aule.service` (the same as
`packaging/systemd/aule.service` but for `/usr/bin`), and the docs. Installing
creates group `aule` and `/etc/aule/secrets`, as `install.sh` does, and
neither enables nor starts the service: `sudo aule init` does. An upgrade
leaves a running aulë alone, since restarting it drains and can take as long
as the longest job; the new binary runs from the next
`sudo systemctl restart aule` or boot.

The macOS binaries are signed with the Developer ID and notarized.
`SHA256SUMS` is signed with [minisign](https://jedisct1.github.io/minisign/)
(`SHA256SUMS.minisig`), with the key whose public half is in
`packaging/release_key.pub`. The Homebrew formula pins the sha256 values
copied from the signed `SHA256SUMS`, and Homebrew checks those.

Releases are created as **drafts** and stay drafts until both signing steps
are done, so nobody downloads an unsigned build. Neither signing script
publishes, and both refuse a release that is no longer a draft.

## One-time setup

On the build Mac (Xcode or its command line tools installed):

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin \
  aarch64-unknown-linux-musl x86_64-unknown-linux-musl
brew install zig minisign gh gnupg
cargo install --locked cargo-zigbuild cargo-deb
softwareupdate --install-rosetta   # optional: runs the x86_64 macOS binary
gh auth login                      # with write access to reka18/aule
```

Docker Desktop is optional. With it, each Linux binary is also run in Alpine
and Debian containers of its own architecture.

Releases are cut on skeptic-mac. It holds the `Developer ID Application`
identity in its login keychain (`security find-identity -v -p codesigning`),
the notarytool profile (`AULE_NOTARY_PROFILE`, default `codesmith-notary`,
the one tailbus and tailhop use too), gpg for the signed tag and tap commit,
the reka18/apt signing key, and aulë's own minisign key,
`~/.minisign/aule.key` (`AULE_MINISIGN_KEY` for another path). Keys stay on
that Mac; none is copied to another machine.

The minisign key was made once, like this:

```sh
mkdir -p ~/.minisign && chmod 700 ~/.minisign
minisign -G -p ~/.minisign/aule.pub -s ~/.minisign/aule.key
chmod 600 ~/.minisign/aule.key
```

`minisign -G` asks for a password for the secret key; it's in the password
manager. Don't pass `-W`, which leaves the key unencrypted. The second line
of `~/.minisign/aule.pub` is in `packaging/release_key.pub`. Keep an
encrypted offline copy of `~/.minisign/aule.key` and, separately, its
password, as for the tailbus key.

## Checklist

1. **Bump the version** in `[package]` in `Cargo.toml`, then run
   `cargo check` so `Cargo.lock` follows. Run `cargo test`, and open the
   pull request. Commit: `aule 0.3.0`.
2. **Tag and push** once it's merged:

   ```sh
   git switch main && git pull
   git tag -s v0.3.0 -m "aule 0.3.0"
   git push origin v0.3.0
   ```

3. **Dry run:** `scripts/release.sh 0.3.0`. It checks the version against
   `Cargo.toml`, builds the four targets and smoke-tests them (`--version`
   for the macOS binaries; `file` must call the Linux ones static, and with
   Docker they run in containers with no network). It then packages into
   `dist/<version>/`, writes `SHA256SUMS`, renders the Homebrew formula, and
   unpacks the Apple Silicon tarball and runs its binary. It prints the `gh`
   command it would run, without any call to GitHub.
4. **Build and upload the draft:** `scripts/release.sh 0.3.0 --draft-upload`.
   This needs a clean tree at the pushed tag and a key in
   `packaging/release_key.pub`. The draft gets the four tarballs,
   `SHA256SUMS` and `BUILT-SHA256SUMS`, unsigned. `BUILT-SHA256SUMS` is the
   manifest of what was built, and the script prints its SHA-256: the
   signing scripts check the draft against that hash, so it must reach them
   another way than the draft.
5. **Sign, publish and update the tap:** `scripts/ship-release.sh v0.3.0` on
   the Mac that holds the keys. It can be run again after a failure; each
   step already done is skipped. It:
   1. unlocks the login keychain if it is locked, as it is over SSH;
   2. checks that `gh` can see the draft, finds the one `Developer ID
      Application` identity and its Team ID, checks the notary profile and
      the minisign key, and takes the `BUILT-SHA256SUMS` hash from
      `dist/<version>/` (set `AULE_BUILT_SUMS_SHA256` when the build was
      on another Mac);
   3. runs `scripts/sign-macos.sh`, then `scripts/sign-release.sh` (minisign
      asks for the key's password);
   4. asks before publishing (`AULE_YES=1` skips the question);
   5. renders the formula from the published `SHA256SUMS` and pushes it to
      `reka18/homebrew-tap` as a signed commit;
   6. runs `scripts/update-apt.sh` (below) with the clone of `reka18/apt`
      made in step 1, which builds the `.deb` packages, and the apt
      repository's `scripts/publish.sh` uploads them and the signed index
      to that repository's `stable` release. Step 1 already ran
      `publish.sh --check`, which signs a test message, so a wrong apt
      passphrase stops the release before it's public.
6. **Check the install:**

   ```sh
   brew update && brew upgrade reka18/tap/aule || brew install reka18/tap/aule
   brew test reka18/tap/aule
   codesign -dv --verbose=2 "$(brew --prefix)/bin/aule"   # Developer ID, flags=0x10000(runtime)
   ```

   and on a Debian or Ubuntu machine with the apt repository set up
   (README, "Install"): `sudo apt update && sudo apt install aule`, then
   `aule --version`.

## The signing scripts on their own

`scripts/sign-macos.sh vX.Y.Z` (with `AULE_BUILT_SUMS_SHA256`,
`AULE_SIGN_IDENTITY` and `AULE_NOTARY_PROFILE`) downloads the draft's
tarballs and `BUILT-SHA256SUMS` and refuses unless the manifest has the
pinned hash and every tarball matches it. It refuses a macOS tarball holding
anything but plain files and folders under its own folder, signs each macOS
binary with the hardened runtime and a secure timestamp, notarizes it, re-tars
it, writes `SHA256SUMS` from the manifest's Linux lines and the new macOS
tarballs, and uploads them. There is nothing to staple: a bare executable
can't carry a ticket, and Homebrew downloads aren't quarantined.
`AULE_DRY_RUN=1` signs without notarizing or uploading.

`scripts/sign-release.sh vX.Y.Z` (with `AULE_BUILT_SUMS_SHA256` and
`AULE_TEAM_ID`) checks the draft's final `SHA256SUMS` against its
tarballs, the Linux tarballs and the macOS tarballs' other files against the
manifest, and the macOS binaries' Developer ID and Team ID. It then signs
`SHA256SUMS` with the trusted comment `aule <version> SHA256SUMS
timestamp:<UTC time>`, verifies the signature against
`packaging/release_key.pub`, and uploads `SHA256SUMS.minisig`.
`scripts/sign-release.sh --check` only checks minisign and the keys. The key
defaults to `~/.minisign/aule.key` (`AULE_MINISIGN_KEY` for another
path), and the script refuses a key inside the repository.

`scripts/update-homebrew.sh VERSION [SHA256SUMS] [OUTPUT]` renders
`packaging/homebrew/aule.rb` with the version and the four sha256 values.

`scripts/update-apt.sh vX.Y.Z APT_CHECKOUT` builds the `.deb` packages for
a published release and adds them to a clone of `reka18/apt`. It packages
only the released Linux binaries, nothing rebuilt: it downloads the
release's `SHA256SUMS`, its signature and the two Linux tarballs, and
refuses unless the signature verifies with a key in
`packaging/release_key.pub` and names this version, and each tarball matches
`SHA256SUMS`. cargo-deb then packages each binary with the tag's own
`Cargo.toml` (`[package.metadata.deb]`) and files, with `SOURCE_DATE_EPOCH`
set to the tag's commit time so a re-run on another day builds the same
bytes. The script checks that each package holds exactly the released
binary, and the apt repository's `scripts/publish.sh` uploads them and
signs the index. The apt repository's
README says how the index is built and signed.

`tests/release_scripts.rs` runs these scripts against stand-in `gh`,
`minisign`, `codesign` and `xcrun`, so the tests never reach GitHub or a
real key.

## Checking a download

Anyone can check a release by hand:

```sh
gh release download v0.3.0 --repo reka18/aule --dir /tmp/v0.3.0
key=$(grep '^RW' packaging/release_key.pub)   # in a checkout of the tag
cd /tmp/v0.3.0
minisign -V -P "$key" -m SHA256SUMS
shasum -a 256 -c SHA256SUMS
```

The trusted comment minisign prints must say `aule` and the version you downloaded.

## Rotating the key

Generate the new key as `~/.minisign/aule-2.key`, back it up, and add its
public key as a second line in `packaging/release_key.pub`. Sign with it
(`AULE_MINISIGN_KEY=~/.minisign/aule-2.key`) from the next release, and
drop the old line in a later one. If the old key is compromised, drop it at
once.
