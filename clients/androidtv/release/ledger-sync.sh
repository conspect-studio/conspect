#!/usr/bin/env bash
# Make one ledger write durable: commit and push the android-release-ledger worktree (cwd = ledger checkout).
# A non-fast-forward push fails the run: another publisher moved the ledger, so this run must stop and re-read.
set -euo pipefail
msg="ledger: $1"
git add -A ledger
git diff --cached --quiet && exit 0
git -c user.name="github-actions[bot]" -c user.email="41898282+github-actions[bot]@users.noreply.github.com" commit -q -m "$msg"
git push -q origin HEAD:android-release-ledger
