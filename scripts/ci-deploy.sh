#!/usr/bin/env bash
# Deploy of the hosted router from CI (.github/workflows/deploy.yml). Never run it from a laptop: the AWS role
# that may do this is assumable by that workflow only (Graphrt/graphrt-landing-page deploy/aws/ci/README.md).
#
# What it changes: ONE parameter of the CloudFormation stack graphrt-gateway-services, RouterImageUri. The stack
# is updated with its own previous template and the previous value of every other parameter, so billing, the edge
# image, the switches and the infra stay as they run. It builds nothing for billing and never migrates.
#
#   plan      what the commit would change against what runs (writes outputs for the workflow)
#   build     the router image and the hosted router image in ECR (an existing tag is reused, never pushed again)
#   deploy    update-stack with the new RouterImageUri, wait; CloudFormation puts the old task definition back by
#             itself when the update fails (and the ECS circuit breaker when the new task does not become healthy)
#   verify    what runs is the image, nothing else changed, the task is healthy, https://api.graphrt.com/healthz is up
#   rollback  update-stack with the previous RouterImageUri (the step the workflow runs when verify fails)
#
# The hosted image is the router image plus the routing file of this deployment, which lives in graphrt-billing
# (infra/router). The file is taken from the hosted image that runs now, so a deploy from here carries the routing
# config over unchanged and needs no access to the billing repository. A routing change is still a billing deploy.
#
# Environment: COMMIT (full sha, plan and build), EVENT (plan: push or workflow_dispatch), GITHUB_OUTPUT,
# GITHUB_STEP_SUMMARY, EXPECT_IMAGE / PREVIOUS_IMAGE (verify, rollback), CFN_ROLE_ARN (deploy, rollback),
# AWS_REGION (default ap-southeast-1). Sourced by the test (scripts/test-ci-deploy.sh) without running a command.
set -euo pipefail

STACK=graphrt-gateway-services
CLUSTER=graphrt-studio
SERVICE=graphrt-gateway-router
REGISTRY_REPO=graphrt-router
HEALTH_URL=${HEALTH_URL:-https://api.graphrt.com/healthz}
export AWS_REGION="${AWS_REGION:-ap-southeast-1}"
export AWS_DEFAULT_REGION="$AWS_REGION"
# What goes into the image: a commit that changes none of these needs no new router.
IMAGE_PATHS=(src config Cargo.toml Cargo.lock build.rs Dockerfile)

log() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*" >&2; }
fail() { printf '::error::%s\n' "$*" >&2; exit 1; }
summary() { printf '%s\n' "$*" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}" >&2; }
output() { printf '%s=%s\n' "$1" "$2" >> "${GITHUB_OUTPUT:-/dev/null}"; }

stack_param() { # <key>
  aws cloudformation describe-stacks --stack-name "$STACK" \
    --query "Stacks[0].Parameters[?ParameterKey=='$1'].ParameterValue | [0]" --output text
}

# `<sha12>` or `<sha12>-hosted-<hash>` of an image URI.
tag_of() { printf '%s' "${1##*:}"; }
sha_of_tag() { local t; t="$(tag_of "$1")"; printf '%s' "${t%%-*}"; }
hosted_suffix() { local t; t="$(tag_of "$1")"; [[ "$t" == *-hosted-* ]] || return 1; printf '%s' "${t#*-hosted-}"; }

registry() { printf '%s.dkr.ecr.%s.amazonaws.com' "$(aws sts get-caller-identity --query Account --output text)" "$AWS_REGION"; }

# The `--parameters` of update-stack: the previous value of every parameter, the new image for RouterImageUri.
parameter_args() { # <new router image>
  local key
  for key in $(aws cloudformation describe-stacks --stack-name "$STACK" --query 'Stacks[0].Parameters[].ParameterKey' --output text); do
    if [[ "$key" == RouterImageUri ]]; then
      printf 'ParameterKey=%s,ParameterValue=%s\n' "$key" "$1"
    else
      printf 'ParameterKey=%s,UsePreviousValue=true\n' "$key"
    fi
  done
}

image_exists() { # <repository> <tag>
  local err
  err="$(mktemp)"
  if aws ecr describe-images --repository-name "$1" --image-ids "imageTag=$2" --query 'imageDetails[0].imageDigest' --output text >/dev/null 2>"$err"; then
    rm -f "$err"; return 0
  elif grep -q ImageNotFoundException "$err"; then
    rm -f "$err"; return 1
  fi
  cat "$err" >&2; rm -f "$err"
  fail "cannot look up $1:$2 in ECR"
}

cmd_plan() {
  : "${COMMIT:?}" "${EVENT:?}"
  local sha12 running running_sha suffix
  sha12="${COMMIT:0:12}"
  running="$(stack_param RouterImageUri)"
  [[ -n "$running" && "$running" != None ]] || fail "the stack has no RouterImageUri"
  running_sha="$(sha_of_tag "$running")"
  suffix="$(hosted_suffix "$running")" || fail "the running router image $running is not a hosted image (<sha>-hosted-<hash>)"
  output previous_image "$running"
  output sha12 "$sha12"
  output base_tag "$sha12"
  output hosted_tag "${sha12}-hosted-${suffix}"
  local why=""
  if [[ "$running_sha" == "$sha12" ]]; then
    why="$sha12 is what runs now"
  elif [[ "$EVENT" != workflow_dispatch ]]; then
    # An automatic run never goes back or sideways: a newer commit may have been deployed while this one waited.
    if git cat-file -e "${running_sha}^{commit}" 2>/dev/null; then
      if ! git merge-base --is-ancestor "$running_sha" "$COMMIT"; then
        why="the running commit $running_sha is not an ancestor of $sha12 (a newer deploy came first); a rollback is a manual run"
      elif git diff --quiet "$running_sha" "$COMMIT" -- "${IMAGE_PATHS[@]}"; then
        why="nothing that goes into the image changed since $running_sha"
      fi
    fi
  fi
  if [[ -n "$why" ]]; then
    summary "No deploy: $why."
    output deploy false
  else
    summary "Deploy router $sha12 (running: $running_sha). Previous image, for a rollback: \`$running\`."
    output deploy true
  fi
}

# A file out of an image, without running it (the image is arm64, the runner is not).
copy_from_image() { # <image> <path in the image> <destination>
  local cid
  cid="$(docker create --platform linux/arm64 "$1")"
  docker cp "$cid:$2" "$3" || { docker rm -f "$cid" >/dev/null; return 1; }
  docker rm -f "$cid" >/dev/null
}

# The binary in the image says the commit it was built from (build.rs, marker `graphrt-build-sha=<sha>;`).
check_binary() { # <image> <sha12>
  local dir
  dir="$(mktemp -d)"
  copy_from_image "$1" /usr/local/bin/graphrt-router "$dir/graphrt-router"
  grep -aq "graphrt-build-sha=$2;" "$dir/graphrt-router" || { rm -rf "$dir"; fail "the binary in $1 does not carry the commit $2"; }
  rm -rf "$dir"
  log "ok: the binary in $1 is $2"
}

cmd_build() {
  : "${COMMIT:?}" "${BASE_TAG:?}" "${HOSTED_TAG:?}" "${PREVIOUS_IMAGE:?}"
  local reg base hosted work
  reg="$(registry)"
  base="$reg/$REGISTRY_REPO:$BASE_TAG"
  hosted="$reg/$REGISTRY_REPO:$HOSTED_TAG"
  aws ecr get-login-password | docker login --username AWS --password-stdin "$reg" >/dev/null
  # An existing tag is a commit that was built before (a rollback to it, or a rerun): it is used as it is, never replaced.
  if image_exists "$REGISTRY_REPO" "$BASE_TAG"; then
    log "$base exists, not built again"
  else
    log "build $base (linux/arm64, cross compiled by the Dockerfile on this amd64 runner)"
    docker buildx build --platform linux/arm64 --provenance=false --build-arg "GIT_SHA=$BASE_TAG" -t "$base" --push .
  fi
  docker pull -q --platform linux/arm64 "$base" >/dev/null
  check_binary "$base" "$BASE_TAG"
  if image_exists "$REGISTRY_REPO" "$HOSTED_TAG"; then
    log "$hosted exists, not built again"
  else
    work="$(mktemp -d)"
    log "take the routing file of the hosted image that runs now ($PREVIOUS_IMAGE)"
    docker pull -q --platform linux/arm64 "$PREVIOUS_IMAGE" >/dev/null
    copy_from_image "$PREVIOUS_IMAGE" /etc/graphrt-router/routing.hosted.json "$work/routing.hosted.json"
    [[ -s "$work/routing.hosted.json" ]] || fail "no routing file in $PREVIOUS_IMAGE"
    # The same two lines as infra/router/Dockerfile of graphrt-billing.
    cat > "$work/Dockerfile" <<'DOCKERFILE'
ARG BASE_IMAGE
FROM ${BASE_IMAGE}
COPY routing.hosted.json /etc/graphrt-router/routing.hosted.json
ENV ROUTER_ROUTING_CONFIG=/etc/graphrt-router/routing.hosted.json
DOCKERFILE
    docker buildx build --platform linux/arm64 --provenance=false --build-arg "BASE_IMAGE=$base" -t "$hosted" --push "$work"
    docker pull -q --platform linux/arm64 "$hosted" >/dev/null
    local copy="$work/check.json"
    copy_from_image "$hosted" /etc/graphrt-router/routing.hosted.json "$copy"
    [[ "$(sha256sum < "$copy")" == "$(sha256sum < "$work/routing.hosted.json")" ]] || fail "the routing file in $hosted is not the one that runs"
    rm -rf "$work"
  fi
  docker pull -q --platform linux/arm64 "$hosted" >/dev/null
  check_binary "$hosted" "$BASE_TAG"
  output image "$hosted"
}

update_router_image() { # <new image>
  : "${CFN_ROLE_ARN:?}"
  local -a args
  mapfile -t args < <(parameter_args "$1")
  local err
  err="$(mktemp)"
  log "update-stack $STACK: RouterImageUri=$1, every other parameter as it runs"
  if aws cloudformation update-stack --stack-name "$STACK" --use-previous-template --role-arn "$CFN_ROLE_ARN" \
      --parameters "${args[@]}" >/dev/null 2>"$err"; then
    rm -f "$err"
  elif grep -q "No updates are to be performed" "$err"; then
    rm -f "$err"; log "the stack already has this image"; return 0
  else
    cat "$err" >&2; rm -f "$err"; return 1
  fi
  if ! aws cloudformation wait stack-update-complete --stack-name "$STACK"; then
    log "the update did not complete; the stack is $(aws cloudformation describe-stacks --stack-name "$STACK" --query 'Stacks[0].StackStatus' --output text)"
    aws cloudformation describe-stack-events --stack-name "$STACK" --max-items 40 \
      --query "StackEvents[?contains(ResourceStatus,'FAILED')].[LogicalResourceId,ResourceStatusReason]" --output text >&2 || true
    return 1
  fi
}

cmd_deploy() {
  : "${EXPECT_IMAGE:?}" "${PREVIOUS_IMAGE:?}"
  local billing edge
  billing="$(stack_param BillingImageUri)"; edge="$(stack_param EdgeImageUri)"
  update_router_image "$EXPECT_IMAGE" || fail "the router update failed; CloudFormation put the previous task definition back ($PREVIOUS_IMAGE keeps running)"
  [[ "$(stack_param BillingImageUri)" == "$billing" && "$(stack_param EdgeImageUri)" == "$edge" ]] \
    || fail "billing or edge image of the stack changed, this must not happen"
  output billing_image "$billing"
  output edge_image "$edge"
}

# Fails (exit 1) with the reason when what runs is not the expected image or is not healthy.
cmd_verify() {
  : "${EXPECT_IMAGE:?}"
  local edge deployments tasks rows bad digest repo tag actual
  edge="$(stack_param EdgeImageUri)"
  log "wait for the service to settle"
  # One wait is 10 minutes at most; the old task drains for up to 2 minutes after the new one is healthy.
  aws ecs wait services-stable --cluster "$CLUSTER" --services "$SERVICE" \
    || aws ecs wait services-stable --cluster "$CLUSTER" --services "$SERVICE" \
    || fail "the router service did not become stable"
  deployments="$(aws ecs describe-services --cluster "$CLUSTER" --services "$SERVICE" \
    --query 'services[0].{n:length(deployments),running:runningCount,desired:desiredCount,state:deployments[0].rolloutState}' --output json)"
  [[ "$(jq -r '.n' <<<"$deployments")" == 1 && "$(jq -r '.state' <<<"$deployments")" == COMPLETED \
     && "$(jq -r '.running' <<<"$deployments")" == "$(jq -r '.desired' <<<"$deployments")" ]] \
    || fail "the router service is not on a single completed deployment: $deployments"
  tasks="$(aws ecs list-tasks --cluster "$CLUSTER" --service-name "$SERVICE" --desired-status RUNNING --query 'taskArns' --output text)"
  [[ -n "$tasks" && "$tasks" != None ]] || fail "the router service has no running task"
  # shellcheck disable=SC2086
  rows="$(aws ecs describe-tasks --cluster "$CLUSTER" --tasks $tasks --output json)"
  bad="$(jq -r --arg want "$EXPECT_IMAGE" --arg edge "$edge" '
    (.tasks[] | select(.lastStatus != "RUNNING" or .healthStatus != "HEALTHY") | "task \(.taskArn) is \(.lastStatus) / \(.healthStatus)"),
    (.tasks[].containers[] | select((.name == "router" and .image != $want) or (.name == "edge" and .image != $edge)) | "\(.name) runs \(.image)")' <<<"$rows")"
  [[ -z "$bad" ]] || fail "not what was deployed: $bad"
  # Each running image is the one its tag has in ECR now (a tag pushed again would show here).
  while IFS=$'\t' read -r name image digest; do
    [[ "$name" == router || "$name" == edge ]] || continue
    repo="${image#*/}"; repo="${repo%%:*}"; tag="${image##*:}"
    actual="$(aws ecr describe-images --repository-name "$repo" --image-ids "imageTag=$tag" --query 'imageDetails[0].imageDigest' --output text)"
    [[ "$actual" == "$digest" ]] || fail "$name runs digest $digest but $repo:$tag is $actual in ECR"
    log "ok $name $image $digest"
  done < <(jq -r '.tasks[].containers[] | [.name, .image, .imageDigest] | @tsv' <<<"$rows")
  local i
  for i in 1 2 3 4 5 6 7 8 9 10; do
    if curl -fsS --max-time 10 "$HEALTH_URL" >/dev/null 2>&1; then
      summary "Router healthy: \`$EXPECT_IMAGE\` runs (digest checked against ECR), service stable, $HEALTH_URL answers."
      return 0
    fi
    log "$HEALTH_URL does not answer yet ($i/10)"; sleep 6
  done
  fail "$HEALTH_URL does not answer"
}

cmd_rollback() {
  : "${PREVIOUS_IMAGE:?}"
  summary "Rolling back to \`$PREVIOUS_IMAGE\`."
  update_router_image "$PREVIOUS_IMAGE" || fail "the rollback itself failed; the router needs a look: $STACK"
  EXPECT_IMAGE="$PREVIOUS_IMAGE" cmd_verify
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  case "${1:-}" in
    plan) cmd_plan ;;
    build) cmd_build ;;
    deploy) cmd_deploy ;;
    verify) cmd_verify ;;
    rollback) cmd_rollback ;;
    *) echo "usage: ci-deploy.sh plan|build|deploy|verify|rollback" >&2; exit 2 ;;
  esac
fi
