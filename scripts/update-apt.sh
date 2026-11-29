#!/bin/sh
# Build a published release's .deb packages and add them to the apt
# repository.
#
#   scripts/update-apt.sh vX.Y.Z APT_CHECKOUT
#
# APT_CHECKOUT is a clone of reka18/apt. ship-release.sh clones it and runs
# this; the checkout's scripts/publish.sh uploads the packages and the
# signed index to that repository's GitHub release. Nothing is committed.
#
# The packages hold the released Linux binaries, nothing rebuilt: this
# downloads the published release's SHA256SUMS, its minisign signature and
# the two Linux tarballs, and refuses unless the signature verifies with a
# key in packaging/release_key.pub, its trusted comment names this version,
# and each tarball matches SHA256SUMS. cargo-deb then packages each binary
# with the tag's own Cargo.toml ([package.metadata.deb]) and files, with
# SOURCE_DATE_EPOCH set to the tag's commit time so a re-run builds the same
# bytes, and the apt checkout's scripts/publish.sh adds them and signs the
# index (gpg asks for the apt key's passphrase).
set -eu

die() { printf 'update-apt: error: %s\n' "$*" >&2; exit 1; }
say() { printf 'update-apt: %s\n' "$*" >&2; }

[ $# -eq 2 ] || die "usage: scripts/update-apt.sh vX.Y.Z APT_CHECKOUT"
tag=$1
case "$tag" in
    v[0-9]*.[0-9]*.[0-9]*) ;;
    *) die "tag must look like v0.2.0, not '$tag'" ;;
esac
version=${tag#v}
apt=$(cd "$2" && pwd) || die "no such directory: $2"
[ -x "$apt/scripts/publish.sh" ] || die "$apt is not a checkout of the apt repository (no scripts/publish.sh)"

root=$(cd "$(dirname "$0")/.." && pwd)
repo=${AULE_REPO:-reka18/aule}
pubfile="$root/packaging/release_key.pub"
targets="x86_64-unknown-linux-musl aarch64-unknown-linux-musl"

command -v gh >/dev/null || die "gh not found"
command -v minisign >/dev/null || die "minisign not found (brew install minisign)"
command -v cargo >/dev/null || die "cargo not found"
cargo deb --version >/dev/null 2>&1 || die "cargo-deb not found (cargo install --locked cargo-deb)"
keys=$(grep '^RW' "$pubfile" || true)
[ -n "$keys" ] || die "no key in packaging/release_key.pub"
git -C "$root" rev-parse -q --verify "refs/tags/$tag" >/dev/null || die "no tag $tag here (git fetch --tags)"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
trap 'exit 1' INT TERM

# ---------------------------------------------------------------- the release

draft=$(gh release view "$tag" --repo "$repo" --json isDraft --jq .isDraft) \
    || die "gh cannot see release $tag on $repo"
[ "$draft" = false ] || die "$tag is still a draft: publish it first (ship-release.sh)"

mkdir "$work/dl"
gh release download "$tag" --repo "$repo" --dir "$work/dl" \
    --pattern SHA256SUMS --pattern SHA256SUMS.minisig \
    --pattern "aule-${version}-*-linux-musl.tar.gz" >/dev/null \
    || die "cannot download $tag's assets"
sums="$work/dl/SHA256SUMS"
[ -f "$sums" ] && [ -f "${sums}.minisig" ] || die "$tag has no SHA256SUMS or SHA256SUMS.minisig"

comment=""
verified=""
for k in $keys; do
    if comment=$(minisign -V -Q -P "$k" -m "$sums" -x "${sums}.minisig" 2>/dev/null); then
        verified=$k
        break
    fi
done
[ -n "$verified" ] || die "$tag's SHA256SUMS signature doesn't verify with any key in packaging/release_key.pub"
case "$comment" in
    "aule ${version} SHA256SUMS "*) ;;
    *) die "unexpected trusted comment: $comment" ;;
esac
say "SHA256SUMS verified with $verified"

# ---------------------------------------------------------------- packages

src="$work/src"
mkdir "$src"
git -C "$root" archive --format=tar "$tag" | tar -x -C "$src"
grep -q '^\[package\.metadata\.deb\]' "$src/Cargo.toml" \
    || die "$tag's Cargo.toml has no [package.metadata.deb]: that release predates apt packaging"

# File times in the package come from the tag, not from today, so building
# again on another day makes the same package (publish.sh refuses a
# published version whose bytes changed).
SOURCE_DATE_EPOCH=$(git -C "$root" log -1 --format=%ct "$tag") || die "cannot read $tag's commit time"
export SOURCE_DATE_EPOCH

mkdir "$work/debs"
for t in $targets; do
    tarball="aule-${version}-${t}.tar.gz"
    [ -f "$work/dl/$tarball" ] || die "$tag has no $tarball"
    want=$(awk -v f="$tarball" '$2 == f || $2 == "*" f { print $1 }' "$sums")
    [ -n "$want" ] || die "SHA256SUMS has no line for $tarball"
    got=$(shasum -a 256 "$work/dl/$tarball" | awk '{print $1}')
    [ "$got" = "$want" ] || die "$tarball doesn't match SHA256SUMS"

    bin="$src/target/$t/release"
    mkdir -p "$bin"
    tar -xzOf "$work/dl/$tarball" "aule-${version}-${t}/aule" > "$bin/aule" \
        || die "$tarball has no aule-${version}-${t}/aule"
    chmod 755 "$bin/aule"
    out="$work/deb-$t"
    mkdir "$out"
    cargo deb --manifest-path "$src/Cargo.toml" --target "$t" --no-build --no-strip \
        --offline -o "$out/" >/dev/null || die "cargo deb failed for $t"
    set -- "$out"/*.deb
    [ $# -eq 1 ] && [ -f "$1" ] || die "cargo deb made no single package for $t"
    deb=$1
    # The package must hold exactly the released binary.
    inside=$(ar -p "$deb" data.tar.xz | tar -xJOf - ./usr/bin/aule | shasum -a 256 | awk '{print $1}')
    [ "$inside" = "$(shasum -a 256 "$bin/aule" | awk '{print $1}')" ] \
        || die "${deb##*/} doesn't hold the released binary"
    mv "$deb" "$work/debs/"
    say "built ${deb##*/}"
done

"$apt/scripts/publish.sh" "$work/debs"/*.deb
