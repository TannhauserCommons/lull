#!/bin/sh
# Nothing in the repository or its history points to the owner (AGENTS.md, Boundaries): every commit's time is UTC, and
# no file or commit message names what PRIVATE_PATTERNS lists (the secret of that name: extended regexes, one a line,
# matched without case). The list lives only in the secret: kept here, it would publish what it guards. Prints where,
# never what. Run by check.yml's `privacy` on every pull request and on main; `PRIVATE_PATTERNS=... sh scripts/privacy-check.sh` locally.
# PRIVACY_REQUIRE_PATTERNS=true (main's and the nightly's runs) fails when the list is missing; a pull request from a
# fork never receives secrets, so a pull request's run only says it skipped the words.
set -eu
fail=0

# A commit's time zone says where its author's clock was. Commits the owner accepted as already published
# (scripts/privacy-accepted.txt) are skipped; an id there that isn't a commit of this history is a mistake.
accepted=$(sed -e 's/#.*//' -e 's/[[:space:]]//g' scripts/privacy-accepted.txt | grep . || true)
for id in $accepted; do
  echo "$id" | grep -Eq '^[0-9a-f]{40}$' || { echo "scripts/privacy-accepted.txt: not a full commit id: $id"; exit 2; }
  [ "$(git cat-file -t "$id" 2>/dev/null)" = commit ] && git merge-base --is-ancestor "$id" HEAD \
    || { echo "scripts/privacy-accepted.txt: $id isn't in this history"; exit 2; }
done
bad=$(git log --format='%H %h %ai %ci' | awk -v accepted="$(printf '%s ' $accepted)" '
  BEGIN { n = split(accepted, ids); for (i = 1; i <= n; i++) ok[ids[i]] = 1 }
  ($5 != "+0000" || $8 != "+0000") && !($1 in ok) { print $2 }')
if [ -n "$bad" ]; then
  echo "Commits not in UTC (make them again with TZ=UTC):"; echo "$bad"; fail=1
fi

if [ -z "${PRIVATE_PATTERNS:-}" ]; then
  if [ "${PRIVACY_REQUIRE_PATTERNS:-}" = true ]; then
    echo "PRIVATE_PATTERNS isn't set, and this run needs it: set the repository secret (docs/context/quality.md, Privacy)"; exit 1
  fi
  echo "PRIVATE_PATTERNS isn't set: files and messages not checked"; exit "$fail"
fi
# each line is one -e pattern (no temporary file: a native git on Windows can't open a POSIX temp path)
set --
while IFS= read -r p; do
  case "$p" in *[![:space:]]*) set -- "$@" -e "$p" ;; esac
done <<PATTERNS
$PRIVATE_PATTERNS
PATTERNS
[ "$#" -gt 0 ] || { echo "PRIVATE_PATTERNS holds no patterns"; exit 1; }

# grep's status 1 is "nothing found"; anything above it is a failure to look, which must not pass as clean
files=$(git grep -I -l -i -E "$@" HEAD -- .) || [ "$?" = 1 ] || { echo "git grep failed"; exit 2; }
if [ -n "$files" ]; then
  echo "Files naming something private:"; echo "$files" | sed 's/^HEAD://'; fail=1
fi
log=$(git log -z --format='%h %B' | tr '\n' ' ' | tr '\0' '\n')
msgs=$(printf '%s\n' "$log" | grep -i -E "$@") || [ "$?" = 1 ] || { echo "grep failed"; exit 2; }
if [ -n "$msgs" ]; then
  echo "Commit messages naming something private:"; printf '%s\n' "$msgs" | cut -d' ' -f1; fail=1
fi
[ "$fail" = 0 ] && echo "Nothing private in $(git ls-files | wc -l) files and $(git rev-list --count HEAD) commits"
exit "$fail"
