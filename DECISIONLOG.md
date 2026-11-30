# Decision log

Why aulë is the way it is: each decision, when it was made, and why. It
sits beside the history of changes, so a contributor, a user, or an AI
pointed at this repository can find the reason for a choice here before
having to guess it from the code. The design itself is in
[SPEC.md](SPEC.md). This log holds everything else, newest first. Add an
entry whenever a choice is made that a reader might later ask about, in the
same pull request that makes it.

Each entry says what was decided, why, and what it costs or rules out.

## 2026-11-30: choices made while building `aule init`'s host steps

Each came up in review of the pull requests that built SPEC §6 (#20 to #26).

- **A service binary others can change is a failed check.** doctor fails
  it, so init won't start or restart aulë on it. Why: whoever can change
  that file runs as root at the next start. Cost: on an Intel Mac with
  Homebrew, `/usr/local/bin` belongs to the admin, so init can't make its
  copy there and the admin has to install aulë somewhere root-only by hand.
- **init edits a service definition in place, or not at all.** It changes
  only the program path, keeps a backup next to the config, and refuses a
  definition it can't read that way. Why: writing the shipped definition
  over an admin's own would drop their settings. It moves only a service
  that runs a file named `aule` by its full path.
- **A reused token is copied, not shared.** A second pool for the same
  organization gets its own token file. Why: pools stay independent, and a
  pool can be removed without breaking another. Cost: rotating the token
  means replacing each copy.
- **The LFS filter is set only for the git on the default PATH.** Why: that
  is the git a pool made by init uses. A pool whose `path_prepend` leads to
  another git gets doctor's by-hand advice.
- **A child run as the sudo user has no supplementary groups.** Setting them
  needs `unsafe` code, which the crate forbids. Cost: an admin who can write
  Homebrew's prefix only through the `admin` group can't have init set the
  LFS filter there; init says so and carries on.
- **On macOS init never runs `/usr/bin/git` as root without looking behind
  it.** It is a shim for the git of the selected Xcode, and an Xcode can
  belong to the admin.
- **doctor reads which developer tools are selected; it doesn't ask.**
  `xcode-select -p` and the stubs can open an install dialog on a Mac that
  has none.

## 2026-11-30: `aule init` is the one host setup command

- **Decision:** the single setup command Ray asked for (one command that does
  what the Mac mini's move from the bash fleet to aulë took by hand) is
  `aule init`, not a new `aule setup`. init gains host steps and a
  `--repair` mode (SPEC §6):
  - a root-owned copy at `/usr/local/bin/aule`;
  - pointing the service at that copy;
  - the Git LFS filter;
  - token reuse.

  doctor reports; init fixes. Ray's choices:
  - There's no built-in tool to retire bare-metal-gha-autoscaler. Both
    hosts have moved, so SPEC §14 is a checklist.
  - init offers the root-owned copy, and re-pointing the service at it,
    with Yes as the default. On macOS the re-point reloads launchd, which
    waits for running jobs to finish.
  - When the jobs' git is Homebrew's, init sets the LFS filter by running
    `git config --system` as the user who ran sudo, rather than printing
    the command.
- **Why:**
  - init already does most of the work: it asks the questions, checks the
    token, shows a plan before writing, runs doctor and installs the
    service. A second orchestrator would duplicate all of that.
  - The steps done by hand on the Mac mini each cost a separate sudo step
    and two script bugs.
  - The LFS filter is set with `git config` rather than
    `git lfs install --system`. Homebrew's git-lfs belongs to the admin, and
    root never runs a binary anyone but root could change.
  - Three designs were compared (extend init, a new `setup`, risk-first).
    The risk-first one was chosen, with details from the other two.
- **Cost:**
  - init gets bigger.
  - Installing tools (Homebrew, git-lfs, Docker) stays manual, because root
    can't run brew and apt is the admin's choice.
  - A launchd re-point can wait a long time for jobs to finish.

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
