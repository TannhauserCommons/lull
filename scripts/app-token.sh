# Sourced by ship.sh and merge.sh, never run. Pull requests are opened and merged only with the App's installation
# token (GH_TOKEN): GitHub stamps a person's account time zone on the commits it writes for them (the test-merge
# commit of an open pull request, and the commits a merge puts on main), and the repository is public. An App's
# installation token can list its installation's repositories; a person's token can't.
require_app_token() {
  gh api installation/repositories --jq .total_count >/dev/null 2>&1 \
    || die "$1 with the App's token (GH_TOKEN), never a person's: see docs/context/quality.md, Landing a change"
}
