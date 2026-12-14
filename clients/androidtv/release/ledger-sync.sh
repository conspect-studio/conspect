#!/usr/bin/env bash
# Keep the android-release-ledger checkout authoritative (cwd = its repository root).
#
# The ledger is a separate repository. `ledger-remote.txt` beside this file names it, and every command refuses,
# before any reset, read or push, unless `origin` fetches from and pushes to exactly that URL. No fallback.
#
#   ledger-sync.sh check                        make the checkout equal to the remote branch, or fail
#   ledger-sync.sh list <commit> <pkg>          the `ls-tree` entries of that package's rows in that commit
#   ledger-sync.sh sync "<pkg>/<code> <state>" <sha256>
#                                               commit and push exactly that row, holding exactly those bytes
#
# `sync` succeeds only when a fresh fetch shows the remote branch at the new commit. That also settles a push
# whose acknowledgement was lost. Any step whose result is unknown fails the run. Never force-pushes. After a
# reset to the remote, nothing restores the discarded bytes. On success the only stdout line is the verified HEAD.
set -euo pipefail
export LC_ALL=C
branch=android-release-ledger
remote_ref="refs/remotes/origin/$branch"

die() { echo "ledger-sync: $*" >&2; exit 1; }
g() { git -c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.autocrlf=false "$@"; }

# Inherited GIT_DIR and friends would redirect every command below.
local_vars="$(git rev-parse --local-env-vars)" || die "cannot list git environment variables"
# shellcheck disable=SC2086
unset $local_vars
export GIT_NO_REPLACE_OBJECTS=1  # a local replace ref must not change what a verified commit holds

# The destructive commands below run only in the root of a checkout of the ledger branch.
top="$(g rev-parse --show-toplevel)" || die "not a git checkout"
[[ "$top" == "$(pwd -P)" ]] || die "not at the repository root"
head_ref="$(g symbolic-ref HEAD)" || die "detached HEAD"
[[ "$head_ref" == "refs/heads/$branch" ]] || die "checkout is on $head_ref, not $branch"

require_remote() {
  local pin_file lines=() urls
  [[ "${BASH_SOURCE[0]}" == /* ]] || die "ledger remote: run this helper by its absolute path"
  pin_file="${BASH_SOURCE[0]%/*}/ledger-remote.txt"
  mapfile -t lines <"$pin_file" || die "ledger remote: cannot read $pin_file"
  [[ ${#lines[@]} -eq 1 && -n "${lines[0]}" ]] || die "ledger remote: $pin_file must hold exactly one URL"
  # `get-url` applies insteadOf and pushInsteadOf, so this is where git would really connect.
  urls="$(g remote get-url --all origin)" || die "ledger remote: no origin"
  [[ "$urls" == "${lines[0]}" ]] || die "ledger remote: origin fetches from another repository than ${lines[0]}"
  urls="$(g remote get-url --push --all origin)" || die "ledger remote: no origin push URL"
  [[ "$urls" == "${lines[0]}" ]] || die "ledger remote: origin pushes to another repository than ${lines[0]}"
}
require_remote

fetch() { g fetch --quiet --no-tags origin "+refs/heads/$branch:$remote_ref"; }

status_of_tree() { g status --porcelain --untracked-files=all --ignored; }

require_clean() {
  local out
  out="$(status_of_tree)" || die "status failed"
  [[ -z "$out" ]] || die "checkout is not clean: $out"
}

reset_to_remote() {
  g reset --quiet --hard "$remote_ref" || die "reset failed"
  g clean --quiet -ffdx || die "clean failed"
  require_clean
  local head want
  head="$(g rev-parse --verify HEAD)" || die "cannot read HEAD"
  want="$(g rev-parse --verify "$remote_ref")" || die "cannot read $remote_ref"
  [[ "$head" == "$want" ]] || die "HEAD is not the remote branch after reset"
}

check() {
  fetch || die "fetch failed"
  reset_to_remote
  # Hidden index flags would let a modified row pass `status`; links and submodules are never ledger rows.
  local flags tree
  flags="$(g ls-files -v)" || die "ls-files failed"
  if grep -qv '^H ' <<<"$flags"; then die "index carries hidden or unmerged entries"; fi
  tree="$(g ls-tree -r HEAD)" || die "ls-tree failed"
  if grep -qE '^(120000|160000) ' <<<"$tree"; then die "ledger branch holds a symlink or submodule"; fi
  g rev-parse --verify HEAD || die "cannot read HEAD"
}

sync_row() {
  local msg="$1" want_sha="$2"
  local re='^([a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+)/([0-9]+) (uploading|uploaded|committed)$'
  [[ "$msg" =~ $re ]] || die "unexpected row description: $msg"
  local path="ledger/${BASH_REMATCH[1]}/${BASH_REMATCH[3]}.json"

  fetch || die "fetch failed"
  local base head changes
  base="$(g rev-parse --verify "$remote_ref")" || die "cannot read $remote_ref"
  head="$(g rev-parse --verify HEAD)" || die "cannot read HEAD"
  [[ "$head" == "$base" ]] || die "stale checkout: the remote branch moved"
  changes="$(status_of_tree)" || die "status failed"
  case "$changes" in
    "") [[ "$(blob_sha "$base" "$path")" == "$want_sha" ]] || die "$path does not hold the expected bytes"; echo "$base"; return 0 ;;
    "?? $path" | " M $path") ;;
    *) die "mixed or unexpected changes: $changes" ;;
  esac

  g add -- "$path" || die "add failed"
  g -c user.name="github-actions[bot]" -c user.email="41898282+github-actions[bot]@users.noreply.github.com" \
    -c commit.gpgsign=false commit --quiet -m "ledger: $msg" || die "commit failed"
  local new parent touched entry
  new="$(g rev-parse --verify HEAD)" || die "cannot read HEAD"
  parent="$(g rev-parse --verify "$new^")" || die "cannot read the parent commit"
  [[ "$parent" == "$base" ]] || die "commit does not extend the remote branch"
  touched="$(g diff --name-only --no-renames "$base" "$new")" || die "diff failed"
  [[ "$touched" == "$path" ]] || die "commit touches more than $path: $touched"
  entry="$(g ls-tree "$new" -- "$path")" || die "ls-tree failed"
  [[ "$entry" == "100644 blob "* ]] || die "$path is not a regular file in the commit"
  [[ "$(blob_sha "$new" "$path")" == "$want_sha" ]] || die "$path does not hold the expected bytes"
  require_clean

  local pushed=0 now
  g push --quiet origin "$new:refs/heads/$branch" || pushed=$?
  fetch || die "push result unknown (push exit $pushed, fetch failed)"
  now="$(g rev-parse --verify "$remote_ref")" || die "push result unknown (cannot read $remote_ref)"
  if [[ "$now" == "$new" ]]; then echo "$new"; return 0; fi
  reset_to_remote
  die "push not confirmed (push exit $pushed): the remote branch is not at this commit"
}

list_rows() {
  [[ "$1" =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] || die "unexpected commit: $1"
  [[ "$2" =~ ^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$ ]] || die "unexpected package: $2"
  g ls-tree "$1" -- "ledger/$2/" || die "ls-tree failed"
}

blob_sha() {
  local out
  out="$(g cat-file blob "$1:$2" | sha256sum)" || die "cannot read $2"
  echo "${out%% *}"
}

case "${1:-}" in
  check) [[ $# -eq 1 ]] || die "usage: check"; check ;;
  sync) [[ $# -eq 3 ]] || die "usage: sync '<pkg>/<code> <state>' <sha256>"; sync_row "$2" "$3" ;;
  list) [[ $# -eq 3 ]] || die "usage: list <commit> <pkg>"; list_rows "$2" "$3" ;;
  *) die "usage: ledger-sync.sh check | list | sync" ;;
esac
