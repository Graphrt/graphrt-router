# Deploying the hosted router

The hosted router (api.graphrt.com, ECS service `graphrt-gateway-router`, cluster `graphrt-studio`, ap-southeast-1)
is deployed by GitHub Actions only: `.github/workflows/deploy.yml` and `scripts/ci-deploy.sh`. There is no deploy
from a laptop.

## When it runs

- After every push to `main` whose `ci` run is green (workflow `Deploy`, event `workflow_run`). A commit that changes
  nothing that goes into the image (`src`, `config`, `Cargo.toml`, `Cargo.lock`, `build.rs`, `Dockerfile`), and a
  commit that is not newer than what runs, deploy nothing: the run says so in its summary.
- By hand: Actions, Deploy, Run workflow, with an optional `ref` (a commit of `main`).
- Never for a pull request. The AWS role trusts `refs/heads/main` of this repository only.

## What it does

1. `plan`: reads the router image that runs from the stack `graphrt-gateway-services` and decides.
2. `build`: builds `graphrt-router:<sha12>` (linux/arm64, cross compiled by the Dockerfile) and the hosted image
   `graphrt-router:<sha12>-hosted-<hash>`: the router image plus the routing file of the hosted image that runs now
   (the file lives in graphrt-billing, `infra/router`; a routing change is still a billing deploy). Both are checked
   (the binary carries the commit). A tag that exists in ECR is reused, never pushed again.
3. `deploy`: `update-stack` with the stack's previous template, the new `RouterImageUri` and the previous value of every
   other parameter. Billing, the edge image, the switches and the infrastructure are not touched, and nothing is
   migrated. CloudFormation runs as `graphrt-router-cfn-exec`, which may change the router task definition and service
   only. The service starts the new task before it stops the old one (minimum healthy 100 percent), so there is no
   downtime, and its circuit breaker puts the old task definition back when the new task does not become healthy.
4. `verify`: one completed deployment, every task `RUNNING` and `HEALTHY`, the router container runs the new image
   and the edge the image it had, each running digest is the one its tag has in ECR, and `/healthz` answers.
5. When `verify` fails after the update went through, the workflow runs `rollback` (the previous image back, the same
   checks) and the run fails.

## Going back

Run Deploy by hand with `ref` set to an earlier commit of `main` (the summary of every deploy names the previous image).
Its images are in ECR already when it ran before, so a rollback does not build.

## Settings this workflow does not change

The router's environment lives in the task definition of the stack, which graphrt-billing writes
(`infra/aws/services.yaml`, router container). A deploy here takes the stack's previous template, so
every variable keeps the value that runs; only the image changes.

- **`ROUTER_LOG_BYOK_OWNER`** is on in the hosted router (`Value: "1"` in that file, not a stack
  parameter: `deploy.sh` keeps a parameter at the value that runs and CI never sets one, so a
  parameter that defaults to off would never turn on). On, the log line of every request paid with
  the caller's own key names its owner and actor, and carries `api_key_id` and `run_id`; the
  summary of refused requests names up to 20 owners a minute. It is on because the privacy line on
  router.graphrt.com says the router records the owner of every request, own keys included (README,
  "Logs"). To turn it off, remove that line in graphrt-billing and release billing's infra through its
  CI, never from a laptop. A router deploy, a router rollback (`ref` set to an earlier commit) or a
  change of the README default does not turn it off. Check what runs with `aws ecs
  describe-task-definition` on the router service's task definition, `containerDefinitions[].environment`.
  While the privacy page does not say it, it has to be off.

## Still manual

- Anything billing: the billing service, migrations, the routing file, the edge image, the stack's switches and
  infrastructure (`graphrt-billing` `infra/scripts/deploy.sh`). That script's `services` step also sets
  `RouterImageUri` to the image it just built, so run `build-images.sh` from a current `main` before it.
- The IAM roles (Graphrt/graphrt-landing-page `deploy/aws/ci`, applied by an operator).
- Settings of the router container (`ROUTER_*` in the environment), for example `ROUTER_LOG_BYOK_OWNER`: they are in
  `graphrt-billing` `infra/aws/services.yaml`. `ROUTER_LOG_BYOK_OWNER=1` is written there straight into the router
  container, so it reaches production with a billing release through its CI; this workflow keeps what the stack has.
  To turn it off: remove that line in graphrt-billing and release billing through CI.
