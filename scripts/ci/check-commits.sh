#!/usr/bin/env bash
# Checks the commits of a push or a pull request: `type(scope): summary`
# subjects, no co-author or tool attribution lines, and author addresses
# that are not personal (GitHub's noreply addresses or bots).
#
#   scripts/ci/check-commits.sh BASE HEAD
set -euo pipefail
base=$1
head=$2
types='feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert'
bad=0
for c in $(git rev-list --no-merges "$base..$head"); do
    subject=$(git log -1 --format=%s "$c")
    email=$(git log -1 --format=%ae "$c")
    body=$(git log -1 --format=%B "$c")
    short=$(git rev-parse --short "$c")
    if ! [[ $subject =~ ^($types)(\([a-z0-9_,/-]+\))?!?:\ .+ ]]; then
        echo "$short: subject is not 'type(scope): summary': $subject"
        bad=1
    fi
    if grep -qiE '^(co-authored-by|generated with|🤖)' <<<"$body"; then
        echo "$short: has a co-author or attribution line"
        bad=1
    fi
    if ! [[ $email == *@users.noreply.github.com ]]; then
        echo "$short: author address $email is not a GitHub noreply address"
        bad=1
    fi
done
[ $bad = 0 ] && echo "commits: ok ($(git rev-list --count --no-merges "$base..$head"))"
exit $bad
