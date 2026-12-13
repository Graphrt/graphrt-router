#!/usr/bin/env bash
# Tests of the decisions in scripts/ci-deploy.sh, with `aws` replaced by a stub. Nothing here calls AWS.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=ci-deploy.sh
source "$here/ci-deploy.sh"

failures=0
check() { # <name> <expected> <actual>
  if [[ "$2" == "$3" ]]; then echo "ok   $1"; else echo "FAIL $1: expected [$2] got [$3]"; failures=$((failures + 1)); fi
}

check "sha of a hosted tag" a85212ba1462 "$(sha_of_tag 1.dkr.ecr.r.amazonaws.com/graphrt-router:a85212ba1462-hosted-556e2bfc)"
check "hosted suffix" 556e2bfc "$(hosted_suffix 1.dkr.ecr.r.amazonaws.com/graphrt-router:a85212ba1462-hosted-556e2bfc)"
check "a plain tag is not hosted" no "$(hosted_suffix x/graphrt-router:a85212ba1462 || echo no)"

# parameter_args: the new image for RouterImageUri, the previous value for every other parameter.
aws() { printf 'BillingImageUri\tRouterImageUri\tEdgeImageUri\tBillingTopupClosed\n'; }
check "parameter args" \
  $'ParameterKey=BillingImageUri,UsePreviousValue=true\nParameterKey=RouterImageUri,ParameterValue=img:new\nParameterKey=EdgeImageUri,UsePreviousValue=true\nParameterKey=BillingTopupClosed,UsePreviousValue=true' \
  "$(parameter_args img:new)"
unset -f aws

# cmd_plan against a throwaway repository.
repo="$(mktemp -d)"
trap 'rm -rf "$repo"' EXIT
git -C "$repo" init -q
git -C "$repo" config user.email t@example.com; git -C "$repo" config user.name t
mkdir -p "$repo/src" "$repo/docs"
echo a > "$repo/src/a.rs"; echo a > "$repo/docs/a.md"
git -C "$repo" add -A; git -C "$repo" commit -q -m one
first="$(git -C "$repo" rev-parse --short=12 HEAD)"; current="$first"
echo b > "$repo/docs/a.md"; git -C "$repo" commit -qam docs
docs_only="$(git -C "$repo" rev-parse HEAD)"
echo b > "$repo/src/a.rs"; git -C "$repo" commit -qam code
code="$(git -C "$repo" rev-parse HEAD)"
stack_param() { echo "1.dkr.ecr.r.amazonaws.com/graphrt-router:${current}-hosted-556e2bfc"; }
plan() { # <commit> <event>
  local out; out="$(mktemp)"
  (cd "$repo" && GITHUB_OUTPUT="$out" GITHUB_STEP_SUMMARY=/dev/null COMMIT="$1" EVENT="$2" cmd_plan 2>&1 >/dev/null | head -3 >&2)
  sed -n 's/^deploy=//p' "$out"; rm -f "$out"
}
check "a code change deploys" true "$(plan "$code" push)"
check "a docs only change does not" false "$(plan "$docs_only" push)"
check "the running commit does not" false "$(plan "$(git -C "$repo" rev-parse "$first")" push)"
current="$(git -C "$repo" rev-parse --short=12 "$code")"
check "an older commit never deploys by itself" false "$(plan "$docs_only" push)"
current="$first"
check "a manual run may go to any commit that is not running" true "$(plan "$docs_only" workflow_dispatch)"

exit "$failures"
