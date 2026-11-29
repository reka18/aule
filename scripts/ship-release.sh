#!/bin/sh
# Sign, publish and ship a drafted release, in one run on skeptic-mac.
#
#   scripts/ship-release.sh v0.2.0
#
# Run it after `scripts/release.sh` has built the release and the draft
# exists on GitHub. It works the same from the Mac's own terminal or over
# SSH, and it can be run again after a failure: each step that is already
# done is skipped.
#
#   1. Checks everything first: unlocks the login keychain if it is locked
#      (it is over SSH; you are asked for the Mac's login password), checks
#      that `gh` is signed in as an account that can see the draft, finds
#      the Developer ID identity and its Team ID, and checks the notarytool
#      profile and the minisign key.
#   2. Signs and notarizes the macOS binaries (scripts/sign-macos.sh),
#      unless the draft's macOS checksums already differ from the built ones.
#   3. Signs SHA256SUMS with minisign (scripts/sign-release.sh; minisign asks
#      for the key's password), unless the draft already has the signature.
#   4. Asks before publishing the draft.
#   5. Points the Homebrew tap's formula at the published release, as a
#      signed commit.
#   6. Adds the release's .deb packages to the apt repository
#      (scripts/update-apt.sh), whose packages are assets of a GitHub
#      release on reka18/apt. The apt key's passphrase is checked in step 1,
#      before anything is public.
#
# The BUILT-SHA256SUMS hash defaults to the one of dist/<version>/ on this
# Mac, which is where release.sh built it. Building elsewhere, pass the hash
# release.sh printed there as AULE_BUILT_SUMS_SHA256 instead.
#
# Environment (all optional):
#   AULE_BUILT_SUMS_SHA256  hash of BUILT-SHA256SUMS (see above)
#   AULE_SIGN_IDENTITY      codesign identity (default: the only
#                                "Developer ID Application" in the keychain)
#   AULE_NOTARY_PROFILE     notarytool profile (default codesmith-notary)
#   AULE_REPO               GitHub repo (default reka18/aule)
#   AULE_TAP                Homebrew tap repo (default reka18/homebrew-tap)
#   AULE_APT                apt repository repo (default reka18/apt)
#   AULE_YES=1              publish without asking

set -eu

say() { printf 'ship-release: %s\n' "$*" >&2; }
die() { printf 'ship-release: error: %s\n' "$*" >&2; exit 1; }
step() { printf '\n== %s\n' "$*" >&2; }

[ $# -eq 1 ] || die "usage: scripts/ship-release.sh vX.Y.Z"
tag=$1
case "$tag" in
    v[0-9]*.[0-9]*.[0-9]*) ;;
    *) die "tag must look like v0.2.0, not '$tag'" ;;
esac
version=${tag#v}

root=$(git rev-parse --show-toplevel 2>/dev/null) || die "run this from the aule checkout"
cd "$root"
repo=${AULE_REPO:-reka18/aule}
tap=${AULE_TAP:-reka18/homebrew-tap}
aptrepo=${AULE_APT:-reka18/apt}
profile=${AULE_NOTARY_PROFILE:-codesmith-notary}
dist="$root/dist/$version"

# ------------------------------------------------------------- pre-flight

step "pre-flight"

# Over SSH the login keychain is locked, so gh's token, the signing key and
# the notary profile are all out of reach until it is unlocked.
keychain="$HOME/Library/Keychains/login.keychain-db"
if ! security show-keychain-info "$keychain" >/dev/null 2>&1; then
    say "the login keychain is locked; unlocking it (this Mac's login password)"
    security unlock-keychain "$keychain" || die "could not unlock $keychain"
fi
say "keychain: unlocked"
# The apt step needs these at the end; find out now, not after publishing.
cargo deb --version >/dev/null 2>&1 || die "cargo-deb not found (cargo install --locked cargo-deb)"
command -v gpg >/dev/null || die "gpg not found (brew install gnupg)"
command -v gh >/dev/null 2>&1 || die "gh is not installed (brew install gh)"
# publish.sh --check signs a test message, so a wrong apt passphrase stops
# the release here, before it's public (gpg-agent then remembers it).
aptdir=$(mktemp -d)
git -c credential.helper= -c 'credential.helper=!gh auth git-credential' \
    clone --quiet "https://github.com/$aptrepo.git" "$aptdir" || die "cannot clone $aptrepo"
"$aptdir/scripts/publish.sh" --check \
    || die "the apt key check failed ($aptrepo's scripts/publish.sh --check; export GPG_TTY=\$(tty) first)"

command -v gh >/dev/null 2>&1 || die "gh is not installed (brew install gh)"
draft=$(gh release view "$tag" --repo "$repo" --json isDraft --jq .isDraft 2>/dev/null) || {
    gh auth status >&2 2>&1 || true
    die "gh cannot see release $tag on $repo. Drafts are visible only to accounts with write access: sign in or switch to one (gh auth switch --user <account>), or create the draft first (RELEASING.md)"
}
say "release $tag: draft=$draft"

if [ "$draft" = true ]; then
    identity=${AULE_SIGN_IDENTITY:-}
    if [ -z "$identity" ]; then
        ids=$(security find-identity -v -p codesigning \
            | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | sort -u)
        case $(printf '%s\n' "$ids" | grep -c .) in
            0) die "no Developer ID Application identity in the keychain (RELEASING.md, one-time setup)" ;;
            1) identity=$ids ;;
            *) die "several Developer ID Application identities; pick one with AULE_SIGN_IDENTITY:
$ids" ;;
        esac
    fi
    team=$(printf '%s\n' "$identity" | sed -n 's/.*(\([0-9A-Z]\{10\}\))$/\1/p')
    [ -n "$team" ] || die "cannot read a Team ID from identity '$identity'"
    say "identity: $identity"

    built_sha=${AULE_BUILT_SUMS_SHA256:-}
    if [ -z "$built_sha" ]; then
        [ -f "$dist/BUILT-SHA256SUMS" ] \
            || die "no $dist/BUILT-SHA256SUMS; set AULE_BUILT_SUMS_SHA256 to the hash release.sh printed"
        built_sha=$(shasum -a 256 "$dist/BUILT-SHA256SUMS" | cut -c1-64)
        say "built manifest: $built_sha (from dist/$version)"
    else
        say "built manifest: $built_sha (from AULE_BUILT_SUMS_SHA256)"
    fi

    assets=$(gh release view "$tag" --repo "$repo" --json assets --jq '.assets[].name')
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    # sign-macos.sh rewrites the macOS lines of SHA256SUMS; while the draft's
    # copy is still the built one, the binaries are unsigned.
    gh release download "$tag" --repo "$repo" --pattern SHA256SUMS --dir "$work" \
        || die "cannot download SHA256SUMS from the draft"
    if [ -f "$dist/SHA256SUMS" ]; then
        if cmp -s "$work/SHA256SUMS" "$dist/SHA256SUMS"; then need_macos=1; else need_macos=0; fi
    elif printf '%s\n' "$assets" | grep -qx 'SHA256SUMS.minisig'; then
        need_macos=0
    else
        die "no $dist/SHA256SUMS to tell whether the macOS binaries are signed yet"
    fi
    if printf '%s\n' "$assets" | grep -qx 'SHA256SUMS.minisig'; then need_minisig=0; else need_minisig=1; fi

    if [ "$need_macos" = 1 ]; then
        xcrun notarytool history --keychain-profile "$profile" >/dev/null 2>&1 \
            || die "notarytool profile '$profile' is missing or its credentials are rejected. Create it once with:
  xcrun notarytool store-credentials $profile --apple-id <Apple ID> --team-id $team --password <app-specific password>"
        say "notary profile: $profile"
    fi
    if [ "$need_minisig" = 1 ]; then
        scripts/sign-release.sh --check >/dev/null || die "the minisign check failed (scripts/sign-release.sh --check)"
        say "minisign key: ok"
    fi

    # -------------------------------------------------------- signing
    if [ "$need_macos" = 1 ]; then
        step "sign and notarize the macOS binaries"
        AULE_BUILT_SUMS_SHA256=$built_sha AULE_SIGN_IDENTITY=$identity \
            AULE_NOTARY_PROFILE=$profile AULE_REPO=$repo \
            scripts/sign-macos.sh "$tag"
    else
        say "macOS binaries: already signed on the draft; skipping"
    fi

    if [ "$need_minisig" = 1 ]; then
        step "sign SHA256SUMS (minisign asks for the key's password)"
        AULE_BUILT_SUMS_SHA256=$built_sha AULE_TEAM_ID=$team AULE_REPO=$repo \
            scripts/sign-release.sh "$tag"
    else
        say "SHA256SUMS.minisig: already on the draft; skipping"
    fi

    # -------------------------------------------------------- publish
    step "publish"
    if [ "${AULE_YES:-}" != 1 ]; then
        printf 'Publish %s to everyone now? [y/N] ' "$tag" >&2
        read -r answer || answer=
        case "$answer" in
            y | Y | yes | YES) ;;
            *) say "left $tag as a draft. Run this again to publish it."; exit 0 ;;
        esac
    fi
    gh release edit "$tag" --repo "$repo" --draft=false >/dev/null
    say "published https://github.com/$repo/releases/tag/$tag"
else
    say "already published; going on to the Homebrew tap"
fi

# ------------------------------------------------------------- homebrew

step "Homebrew tap $tap"
# The tap commit is signed like this repository's commits.
name=$(git config user.name) || die "git user.name is not set in $root"
email=$(git config user.email) || die "git user.email is not set in $root"
key=$(git config user.signingkey || true)

# Over HTTPS with gh's token, not SSH: an SSH session has no key agent,
# while gh's token is in the keychain unlocked above.
gitgh() { git -c credential.helper= -c 'credential.helper=!gh auth git-credential' "$@"; }
# gpg asks for its passphrase on this terminal (over SSH there is no GUI).
if [ -t 0 ]; then GPG_TTY=$(tty); export GPG_TTY; fi

tapdir=$(mktemp -d)
gitgh clone --quiet "https://github.com/$tap.git" "$tapdir" || die "cannot clone $tap"
scripts/update-homebrew.sh "$version" > "$tapdir/Formula/aule.rb.new" \
    || die "update-homebrew.sh failed"
mv "$tapdir/Formula/aule.rb.new" "$tapdir/Formula/aule.rb"
# Staged first, so the first release's formula (a new file) counts too.
git -C "$tapdir" add Formula/aule.rb
if git -C "$tapdir" diff --cached --quiet; then
    say "the formula is already at $version"
else
    set -- -c "user.name=$name" -c "user.email=$email" -c commit.gpgsign=true
    [ -z "$key" ] || set -- "$@" -c "user.signingkey=$key"
    git -C "$tapdir" "$@" commit -q -m "aule $version"
    gitgh -C "$tapdir" push -q origin HEAD
    say "formula updated to $version"
fi
rm -rf "$tapdir"

# ------------------------------------------------------------- apt

step "apt repository $aptrepo"
# publish.sh uploads to the repository's release; nothing is committed.
scripts/update-apt.sh "$tag" "$aptdir" || die "update-apt.sh failed"
rm -rf "$aptdir"

step "done"
say "upgrade with:  brew update && brew upgrade aule"
say "          or:  sudo apt update && sudo apt upgrade"
