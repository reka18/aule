# Decision log

Why aulë is the way it is: each decision, when it was made, and why. It
sits beside the history of changes, so a contributor, a user, or an AI
pointed at this repository can find the reason for a choice here before
having to guess it from the code. The design itself is in
[SPEC.md](SPEC.md). This log holds everything else, newest first. Add an
entry whenever a choice is made that a reader might later ask about, in the
same pull request that makes it.

Each entry says what was decided, why, and what it costs or rules out.

## 2026-11-29: releases are cut on skeptic-mac and signed with aulë's own key

- **Decision:** aulë releases are built, signed, notarized and shipped on
  skeptic-mac, the Mac that already ships tailbus and tailhop. It uses that
  Mac's Developer ID identity, its `codesmith-notary` notarytool profile,
  its gpg key and its reka18/apt key. Releases are signed with a minisign
  key of aulë's own, `~/.minisign/aule.key`, and its public key is the one
  in `packaging/release_key.pub`. tailhop has its own key the same way.
- **Why:**
  - Every signing key stays on the one Mac that already holds it. Setting
    up the Mac mini instead would have meant copying the Developer ID, the
    apt key and a minisign key to a second machine.
  - The mini still tests aulë on macOS (it runs aulë's launchd service),
    so cutting releases elsewhere costs no macOS coverage.
  - A key per project means a leaked or rotated aulë key doesn't touch
    tailbus's or tailhop's releases. An earlier plan reused tailbus's key,
    with the trusted comment naming aulë to keep the signatures apart. A key
    of aulë's own makes that separation not depend on the comment.
- **Cost:** only skeptic-mac can cut a release, and only with Ray there for
  the passphrases (`ship-release.sh`). One more key to back up offline.
