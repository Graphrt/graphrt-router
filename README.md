# graphrt-router

An OpenAI compatible chat completions endpoint in front of model providers, with usage
metering. Apache-2.0.

The router does three things: it takes a `POST /v1/chat/completions` request, calls a provider,
and reports exactly what was used (input, output, cache read, cache write, reasoning tokens).
It knows nothing about money. Whether a request is paid for is decided by a `Meter`:

- `NoopMeter` charges nobody. This is the default, so the router runs on its own.
- `BillingMeter` is a thin HTTP client for a billing service that implements
  [`docs/billing-contract.md`](docs/billing-contract.md). The billing service is not part of this repo.

## Accounts and limits

Two kinds of caller. A **service** sends a static token and names the owner and the actor itself. An
**account** (Desktop, a browser) sends its collab access token. The router never holds collab's
signing key: it is public and open source, and a key that could forge tokens for all of collab must not
live in it. So the token is shown to collab (`GET /v1/me`), which answers with the account id and the role in
each workspace. The answer is cached for at most `ROUTER_COLLAB_CACHE_SECS` and never past the token's own
expiry; a refused token is remembered for 5 seconds; when collab cannot answer the request is a 503
`identity_unavailable`, never a pass. A token that lives longer than `ROUTER_COLLAB_MAX_TOKEN_SECS` is refused.
Moving to asymmetric tokens checked locally against a JWKS later means one new `AccountVerifier`.

For an account caller the owner comes from collab, not from headers: `x-graphrt-user` may only be the
caller's own id (else 403 `owner_mismatch`), `x-graphrt-actor` is ignored, and `x-graphrt-team` only works for a
team where the account is operator or owner (viewer: 403 `viewer_cannot_call_models`, stranger: 404).

**Top up** (`POST /v1/topups`, `GET /v1/topups/{id}`, account tokens only): the router checks with collab who asks (a
personal wallet is the account's own, a team wallet only the team's owner) and passes the request to billing with the
service token; billing talks to the payment gateway. Without `channel_code` the answer has one `payment_url`, a hosted
page where the payer picks the method. `Idempotency-Key` is required. With no billing, or billing without a payment
gateway, the answer is 503 `payments_not_configured`. See [`docs/billing-contract.md`](docs/billing-contract.md) and
[`docs/errors.md`](docs/errors.md).

**Bring your own key (hosted):** a person stores their own provider keys in the console, chooses the models, and
their model calls then go to the provider with their key. No token credit is spent. On the hosted router the first 1,000 of
these requests of an account each month are free, then a route fee of Rp 8 per request is charged. The keys live encrypted in billing, never in this repo or in a response.
See [`docs/console-api.md`](docs/console-api.md#bring-your-own-key-byok).

API keys (`grt_...`), usage and the trial claim for the console are in [`docs/console-api.md`](docs/console-api.md). `ROUTER_CORS_ORIGINS` lets a browser app call the API.

Rate limits are token buckets in memory per process: per client address first (so junk tokens never reach
collab), then per account, or per team for a service caller. 429 `rate_limit_exceeded` with `Retry-After`. The coarse
per IP limit also belongs at the edge (Cloudflare). Not yet: a lower limit for trial accounts and a cap on
concurrent streams (the router does not know whether a wallet is on trial).

## Status

Phase 3: one provider (Anthropic) behind the `Provider` trait, a scriptable mock provider for
tests, streaming, full usage, logging without prompts, `NoopMeter`.

Phase 4: `BillingMeter`. Reserve before the provider call, commit after, release on failure,
402 when credit is short, expired holds, a stream that breaks halfway, retries that charge once.

Phase 6: routing by tier. `"model": "graphrt-auto"` is scored (Jev if a key is set, otherwise or
when Jev fails, a rule scorer) and sent to the `lite`, `standard` or `pro` model of a
configuration that reloads without a deploy. One escalation when a cheap answer fails a simple
check. See [`docs/routing.md`](docs/routing.md) and what goes to Jev in
[`docs/jev-privacy.md`](docs/jev-privacy.md).

Phase 7: OpenAI and Gemini behind the same `Provider` trait, a circuit breaker per provider and
fallback between providers for a routed request (price locked per tier). See
[`docs/fallback.md`](docs/fallback.md).

Claude Code: `POST /v1/messages`, the Anthropic Messages API passed on to Claude, without `temperature`,
`top_p` and `top_k` where the model refuses them, with the caller's own Anthropic key (BYOK) and, for
listed wallets only, credit. See
[`docs/claude-code.md`](docs/claude-code.md).

Tool calls (phase 8b): `tools`, `tool_choice`, `parallel_tool_calls`, assistant `tool_calls`, `role: tool`
messages, streamed or not, through Anthropic, OpenAI and Gemini. See [`docs/tools.md`](docs/tools.md).

Images: `image_url` parts in user messages work with models that can read pictures. Gemini takes data URLs only. See [docs/images.md](docs/images.md). Not there yet: a lower limit for trial accounts.

## Run it

```sh
export ROUTER_SERVICE_TOKENS=change-me          # comma separated bearer tokens
export ANTHROPIC_API_KEY=sk-ant-...              # the router's own provider key
cargo run --release
```

```sh
curl -s localhost:8080/v1/chat/completions \
  -H 'authorization: Bearer change-me' -H 'content-type: application/json' \
  -d '{"model":"claude-haiku-5-5","messages":[{"role":"user","content":"hi"}],"stream":false}'
```

For local development without a provider key, `ROUTER_ENABLE_MOCK=1` serves models named
`mock-*` that answer with a fixed text, and `ROUTER_INSECURE_NO_AUTH=1` switches the token check
off (never use it on a public address).

| Variable | Default | Meaning |
|---|---|---|
| `ROUTER_BIND` | `127.0.0.1:8080` | Listen address |
| `ROUTER_ADMIN_KEY`, `ROUTER_ADMIN_BIND`, `ROUTER_ADMIN_CLIENT` | none, `127.0.0.1:8090`, `hq` | The signed, read only admin API for the operator's dashboard (provider health, build). No key: no admin port. See [docs/admin-api.md](docs/admin-api.md) |
| `ROUTER_SERVICE_TOKENS` | none | Static bearer tokens of services (a Studio server) that may call `/v1` and name the owner and actor in headers. An entry `team:<ws_id>=<token>` is bound to one team (see "Who may name an owner"); a plain `<token>` is not, and may name any owner. The router refuses to start with no way to authenticate (this, `ROUTER_COLLAB_URL`) unless `ROUTER_INSECURE_NO_AUTH=1` |
| `ROUTER_COLLAB_URL` | none | Collab base URL. Turns on **account tokens**: the router has a person's collab access token confirmed by `GET /v1/me` (cached, never past the token's expiry; fail closed). See "Accounts and limits" |
| `ROUTER_COLLAB_TIMEOUT_MS`, `ROUTER_COLLAB_CACHE_SECS`, `ROUTER_COLLAB_MAX_TOKEN_SECS` | 2000, 60, 900 | Wait for collab, how long a confirmed token is remembered, longest token lifetime accepted |
| `ROUTER_RATE_PER_MIN`, `ROUTER_RATE_BURST` | 120, 30 | Token bucket per account (and per user named by a service). 0 per minute = off |
| `ROUTER_TEAM_RATE_PER_MIN`, `ROUTER_TEAM_RATE_BURST` | 600, 100 | Per team named by a service caller |
| `ROUTER_IP_RATE_PER_MIN`, `ROUTER_IP_RATE_BURST` | 300, 60 | Per client address, checked before any token |
| `ROUTER_IP_EXEMPT_KEYS` | none | API key ids (comma separated UUIDs) let past the per address limit, set by staff only: a key of a team, with a spending limit, that billing checked within the last 15 s. Its team's limit still applies. A value that is not a key id stops the start. See [docs/ip-exempt-keys.md](docs/ip-exempt-keys.md) |
| `ROUTER_LOG_BYOK_OWNER` | off | Name the owner and actor in the log line of **every** request paid with the caller's own provider key (stored in the console or sent in `x-graphrt-provider-key`), on every path, and the known owners (at most 20 a minute) in the summary of refused requests. Off, such a line names its owner only where it did before (see "Logs": a team or user a service names on chat, and the wallet on `/v1/messages` with the key stored in the console), and no such line carries `api_key_id` or `run_id`, whether it names an owner or not. A request on credit names its owner (and carries both) whatever this says. Personal data: turn it on only once the privacy page says the router records it. See "Logs" |
| `ROUTER_CLIENT_IP_HEADER` | none | Header the edge sets with the client address (`cf-connecting-ip`). Set it only when every request comes through an edge that overwrites it; otherwise the peer address is used |
| `ANTHROPIC_API_KEY` | none | Provider key. Without it only requests that bring their own key work |
| `ANTHROPIC_WORKSPACE_ID` | none | Sent as `anthropic-workspace-id` on calls made with the router's own key. A key that is not tied to one workspace needs it (Anthropic answers 400 without). Not sent with a key the caller brings |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | |
| `ROUTER_ENABLE_MOCK` | off | Serve `mock-*` models |
| `ROUTER_MAX_BODY_BYTES` | 8 MiB | Largest request body (room for base64 pictures) |
| `ROUTER_MAX_IMAGES`, `ROUTER_MAX_IMAGE_BYTES` | 10, 5 MiB | Most pictures per request, largest picture after decoding. See [docs/images.md](docs/images.md) |
| `ROUTER_DEFAULT_MAX_TOKENS` | 4096 | Used when the request has no `max_tokens` |
| `ROUTER_MAX_OUTPUT_TOKENS` | 32000 | Larger `max_tokens` is a 400 |
| `ROUTER_MAX_STREAM_SECS` | 600 | A stream running longer is cut |
| `ROUTER_DRAIN_SECS` | 100 | After SIGTERM (or Ctrl-C) the router stops accepting connections, `/healthz` answers 503, and running requests get this long to finish before the process exits. Keep it under the container stop timeout (ECS Fargate allows at most 120 s) |
| `ROUTER_KEEPALIVE_SECS` | 15 | SSE keepalive comment interval |
| `ROUTER_CONFIRM_THRESHOLD_PCT` | 25 | See "Expensive requests" |
| `ROUTER_CONFIRM_RUN_TTL_SECS`, `ROUTER_CONFIRM_RUN_CAP_PCT` | 1800, 50 | One confirmation covers the rest of a run (`x-graphrt-run-id`) for this long, up to this percent of the balance at the confirmation. 0 turns it off. See [docs/errors.md](docs/errors.md) |
| `ROUTER_MESSAGES_CREDIT_ALLOW` | none | The wallets that may pay `POST /v1/messages` (Claude Code) with credit: comma separated `acct:<account id>` and `team:<ws_id>`. Empty: that endpoint serves the caller's own Anthropic key only (BYOK). A malformed entry stops the router at start. See [docs/claude-code.md](docs/claude-code.md) |
| `ROUTER_FIT_OUTPUT_DEFAULT`, `ROUTER_FIT_OUTPUT_MIN_TOKENS` | off, 1024 | Make `x-graphrt-fit-output: balance` the default: a hold the wallet cannot cover is held again with a lower `max_tokens` instead of refused. The answer can be cut short, so it is off unless chosen. Under the minimum the request is refused as before. See "Expensive requests" |
| `BILLING_URL` | none | Base URL of a billing service. Setting it turns on `BillingMeter`; without it the router uses `NoopMeter` |
| `BILLING_SERVICE_TOKEN` | none | Bearer token for the billing service. Required with `BILLING_URL` |
| `ROUTER_COMMIT_RETRY_DELAYS_MS` | 2000,5000,15000,30000,60000,120000 | Waits between the background tries of a commit billing could not take. Empty = no background retry |
| `ROUTER_HOLD_TTL_SECS` | 900 | How long an unsettled hold lives. Must be longer than `ROUTER_MAX_STREAM_SECS` |
| `ROUTER_PLATFORM_KEYS_REFRESH_SECS` | 60 | With `BILLING_URL`: how often the platform keys (many keys per provider, picked by weight) are read from billing. A provider with keys there uses them first, and its environment key only when every one of them failed or is paused. 0 turns this off; otherwise at least 5. See [docs/fallback.md](docs/fallback.md), "Many keys per provider" |
| `OPENAI_API_KEY` | none | The router's own OpenAI key. `OPENAI_BASE_URL` (default `https://api.openai.com`) |
| `AZURE_OPENAI_ENDPOINT` | none | Address of an Azure OpenAI resource (`https://<resource>.cognitiveservices.azure.com`). Setting it adds the `azure` provider (Chat Completions, tool calls and streaming included). Its models are named `azure/<deployment>`, for example `azure/gpt-5.4-nano`, and the routing config lists them with `"provider": "azure"` |
| `AZURE_OPENAI_API_KEY`, `AZURE_OPENAI_API_VERSION` | none, `2025-04-01-preview` | The resource key (sent as `api-key`) and the `api-version` of the calls |
| `VERTEX_PROJECT` | none | Setting it sends the router's own Gemini calls to **Vertex AI** in that Google Cloud project (which is billed for them), not to the Gemini API. `VERTEX_LOCATION` (default `global`, or a region such as `asia-southeast1`). The model names stay the same (`gemini-*`, `"provider": "gemini"`). A caller's own key is a Gemini API key and still goes to the Gemini API. See [docs/vertex.md](docs/vertex.md) |
| `VERTEX_WIF_AUDIENCE`, `VERTEX_SERVICE_ACCOUNT` | none | How the router signs in to Google Cloud from AWS without a key: the workload identity pool provider (`//iam.googleapis.com/projects/<number>/locations/global/workloadIdentityPools/<pool>/providers/<provider>`) that trusts the ECS task role, and the service account (`roles/aiplatform.user`) whose token is used. For a local run `VERTEX_ACCESS_TOKEN` takes a token as it is (it lasts an hour). `VERTEX_PROJECT` without one of the two is refused at start |
| `GEMINI_API_KEY` | none | The router's own Gemini API (AI Studio) key, from a paid project. Used for the router's own calls only when `VERTEX_PROJECT` is not set. `GEMINI_BASE_URL` (default `https://generativelanguage.googleapis.com`) |
| `DEEPSEEK_API_KEY`, `DASHSCOPE_API_KEY`, `MOONSHOT_API_KEY`, `ZAI_API_KEY`, `MINIMAX_API_KEY` | none | The router's own key for DeepSeek, Qwen (Alibaba Cloud Model Studio, international), Moonshot (Kimi), Zhipu (Z.ai, GLM) and MiniMax. Without one, the vendor's models are served with a caller's own key only (`400 model_byok_only` otherwise). `<NAME>_BASE_URL` replaces the vendor's international address. See [docs/china-models.md](docs/china-models.md) |
| `BEDROCK_REGION` | none | Setting it adds the `bedrock` provider: Amazon Bedrock's OpenAI compatible endpoint in that region (`https://bedrock-runtime.<region>.amazonaws.com/openai/v1`), in-region and on demand. Its models are named `bedrock/<model id>`, for example `bedrock/qwen.qwen3-235b-a22b-2507-v1:0`, and the routing config lists them with `"provider": "bedrock"`. Calls are signed (SigV4) as the ECS task role, which needs `bedrock:InvokeModel` and `bedrock:InvokeModelWithResponseStream` on the model; there is no variable for an access key. A caller's own key is never used with it. `BEDROCK_BASE_URL` replaces the address. See [docs/china-models.md](docs/china-models.md) |
| `ROUTER_DISABLE_PROVIDERS` | none | Comma separated ids out of `deepseek`, `qwen`, `moonshot`, `zhipu`, `minimax`: a vendor named here is not served at all, not even with a caller's key |
| `ROUTER_BREAKER_FAILURES` | 5 | Failed calls in a row that pause a provider |
| `ROUTER_BREAKER_WINDOW_SECS` | 30 | The failures have to fall inside this long a stretch |
| `ROUTER_BREAKER_OPEN_SECS` | 20 | How long a paused provider is left alone before one request probes it |
| `ROUTER_FALLBACK_RETRY_MS` | 150 | Wait before the one retry on the same provider after a 429 or 5xx |
| `ROUTER_ATTEMPT_TIMEOUT_SECS` | 120 | One normal (not streamed) provider call gets this long, then it counts as failed and the next provider is tried |
| `ROUTER_FIRST_TOKEN_TIMEOUT_SECS` | 30 | A stream with no first token by then goes to the next provider |
| `ROUTER_SKIP_SLOW_MODEL_SECS` | 300 | A model that timed out (first token or attempt) is left alone this long for the same conversation of a routed request: its next calls go to the backup at once. Tried again when the time is up. 0 turns it off. See [docs/fallback.md](docs/fallback.md) |
| `ROUTER_ROUTING_CONFIG` | built in | Path of the routing JSON (tiers, models, provider prices, rules). Read again while running |
| `ROUTER_ROUTING_RELOAD_SECS` | 30 | How often that file is checked. 0 never |
| `JEV_API_KEY` | none | Turns on the hosted scorer (Jev). Without it only the rules score |
| `JEV_BASE_URL` | `https://api.typesafe.ai` | |
| `JEV_MODEL` | `jev-latest` | |
| `ROUTER_JEV_TIMEOUT_MS` | 400 | Time Jev gets before the rules answer instead |
| `ROUTER_JEV_EXCERPT_CHARS` | 2000 | Characters of the last user message sent to Jev (max 4000, 0 = none) |

## Who is asking

Every request carries who pays and who caused it, so a multi tenant setup later only changes who
signs the token, not the API shape:

| Header | Meaning |
|---|---|
| `x-graphrt-team: ws_...` | Charge the team wallet. Needs `x-graphrt-actor` |
| `x-graphrt-actor: <account id>` | The member that caused the request |
| `x-graphrt-user: <account id>` | Charge the personal wallet of this user (the user is the actor) |
| `x-graphrt-run-id` | Optional, groups the steps of one agent run. With it, one confirmation of an expensive step covers the rest of the run (below) |
| `x-graphrt-provider-key` | Bring your own provider key. The request is **not charged** and needs no owner. The key is used for this call only and never logged |
| `x-graphrt-fit-output: balance\|none` | `balance`: when the wallet cannot cover the hold of the full `max_tokens`, hold and run with a lower `max_tokens` that fits instead of a 402 (below). `none` refuses as before whatever the deployment default |
| `x-graphrt-confirm: <confirm_token>` | Go ahead with an expensive request: the token from the 402 `confirm_required` (below). The old `true` still works unless tokens are required |
| `x-graphrt-task` | Optional hint for routing (`extract`, `summarize`, `analyze`...). Only read when the model is `graphrt-auto` |
| `idempotency-key` | Optional. It only makes a retry get the same routing tier (`graphrt-auto`). It is never the request id or a billing key: every request gets a fresh id of its own, returned as `x-request-id`, and every request is charged for its own answer |

With `NoopMeter` no owner is needed. With a charging meter a request without an owner is a 400.

## Responses

Normal OpenAI chat completion bodies. `usage` has `prompt_tokens`, `completion_tokens`,
`total_tokens`, `prompt_tokens_details.cached_tokens`,
`prompt_tokens_details.cache_write_tokens`, `completion_tokens_details.reasoning_tokens`, plus
`cache_write_tokens` (same number as the one in `prompt_tokens_details`). See [docs/caching.md](docs/caching.md). `prompt_tokens` includes
cache reads and writes, like OpenAI. Anthropic counts thinking inside `output_tokens`. When it says
how much of it was thinking, that number is `reasoning_tokens`, else `reasoning_tokens` is 0 (see
[docs/fallback.md](docs/fallback.md#claude-thinking-tokens)).

A routed request (`graphrt-auto`) also answers with `x-graphrt-tier` (`lite`, `standard` or `pro`),
and `x-graphrt-escalated: true` when a failed first answer was redone one tier up. `model` in the
body is the model that really answered.

When a meter is charging, the response has `x-graphrt-balance`: the balance in micro credits
(1 credit = 1,000,000 micro). For a normal response it is the balance after the charge. A stream
sends headers first, so there it is the balance the request started with, and the final usage chunk
(when `stream_options.include_usage` is set) carries `x_graphrt.balance_micro` after the charge.

Errors use the OpenAI envelope `{"error": {"message", "type", "code", ...}}`.

| Status | `code` | When |
|---|---|---|
| 401 | `invalid_token`, `invalid_api_key` | Missing or wrong router token, or a Graphrt API key that does not exist or was revoked |
| 400 | `owner_required`, `actor_required`, `ambiguous_owner`, `invalid_body`, `invalid_messages`, `unsupported_feature`, `max_tokens_too_large`, `routing_needs_credit`, ... | Bad request. `routing_needs_credit`: `graphrt-auto` with `x-graphrt-provider-key` |
| 402 | `insufficient_credit` | Not enough credit. Has `resumable: true` (top up, then send the same step again), `requested_micro`, `available_micro` |
| 402 | `trial_hold_limit_exceeded` | Too big for the free credit. `resumable: false`, `limit_micro` |
| 402 | `confirm_required` | Expensive request, see below. `estimate_micro`, `balance_micro`, and in whole credits / rupiah `estimate_credits_max`, `balance_credits` (the message says them too) |
| 404 | `model_not_found` / `model_not_available` | Unknown model, or no price for it |
| 429 | `provider_rate_limited` | With `Retry-After` |
| 502 | `provider_unavailable`, `provider_auth_failed`, `provider_protocol_error`, `billing_error` | Upstream trouble |
| 503 | `provider_unavailable` | The provider failed repeatedly and is paused for a moment. Has `Retry-After`. A routed request only gets this when every provider of its tier is paused |
| 503 | `billing_unavailable` | The meter cannot be reached. Requests with credit stop (fail closed). Requests with a provider key stored in the console, and all requests with a `grt_` key, stop too, at the latest after about 15 seconds. Only a request that sends its key in `x-graphrt-provider-key`, names a model and signs in with another kind of token goes on, see [docs/errors.md](docs/errors.md) |

### Expensive requests

When a request would hold more than `ROUTER_CONFIRM_THRESHOLD_PCT` percent of the balance (25 by
default), the router releases the hold and answers 402 `confirm_required` with the estimate. The
client shows it and sends the same request again with `x-graphrt-confirm: <confirm_token>`, the token
that came with the 402. The token is bound to the wallet, the actor and the exact request, lives two
minutes and works once ([`docs/errors.md`](docs/errors.md)). Setting the threshold to 100 switches this off.

A client that names its run (`x-graphrt-run-id`) confirms **once per run**: the answer to a confirmed
call carries `x-graphrt-run-confirmed`, and the later calls of that run (same wallet and actor) are not
asked while the run's allowance lasts (30 minutes, half of the balance at the confirmation, by default).
It does not change the balance rules: every call still has its own hold.

A hold is the worst case: the input plus the whole `max_tokens` at the price of the model. A client that
asks for 32,000 output tokens at the price of the dearest model needs about Rp 29,000 in the wallet for a
call that usually costs Rp 3,000 to 12,000. By default such a call is refused (`insufficient_credit`, or
`trial_hold_limit_exceeded` on the free credit). A client that sends `x-graphrt-fit-output: balance` (or
a deployment with `ROUTER_FIT_OUTPUT_DEFAULT=1`) gets the same request held and run with the largest
`max_tokens` the wallet can hold instead. The answer then carries `x-graphrt-max-tokens` (what ran),
`x-graphrt-max-tokens-asked` and `x-graphrt-max-tokens-limited-by` (`balance` or `trial_limit`), and the
`max_tokens` object in `x_graphrt`; a 402 `confirm_required` carries `max_tokens_granted` before the person
agrees. The answer can end early (`finish_reason: length`), which is why this is a choice and not the
default. The balance cannot go negative: the smaller hold is a real hold.

## Balance

`GET /v1/wallet` answers what the caller has, so an app can show it without a model call:

```json
{"account_id": "acct_1",
 "personal": {"wallet_id": "...", "available_micro": 8000000000, "paid_micro": 8000000000,
              "trial_micro": 0, "held_micro": 0,
              "trial": {"status": "active", "expires_at": "2027-01-06T00:00:00Z"}},
 "team": {"team_id": "ws_acme", "role": "viewer", "can_use": false, "can_top_up": false,
          "wallet": {"wallet_id": "...", "available_micro": 50000000000, "paid_micro": 50000000000,
                     "trial_micro": 0, "held_micro": 0, "low_balance": true}}}
```

The router asks billing and keeps nothing. An account token always gets its own personal wallet; a team
is added when the token is scoped to a workspace (`ws` claim) or `x-graphrt-team` names one, and only
if the account is a member (else 404). A viewer sees the team balance but `can_use` is false. A service
token names the owner itself (`x-graphrt-user`, `x-graphrt-team`) and gets no role. `trial.status` is
`unclaimed`, `active`, `used_up` or `expired`. 503 `billing_unavailable` when there is no credit service.

## Errors

Every error message starts with its code word and `: `, so a client that only sees the text can tell
cases apart. The list is in [`docs/errors.md`](docs/errors.md) and is a stable contract.

## Who may name an owner

A **service token** (`ROUTER_SERVICE_TOKENS`) is for server to server calls: a Studio server speaking for its
members, an operator script. It is trusted to name the owner and the actor in headers. An **account token**
(collab) is never believed about itself: the account id and the roles come from collab, so
`x-graphrt-user` can only be your own id (403 `owner_mismatch`), `x-graphrt-actor` is ignored and
`x-graphrt-team` only works for a team you belong to (404 / 403). Do not put a service token in a
browser or a desktop app.

A service token can be **bound to one team**: write the entry as `team:<ws_id>=<token>` (comma separated
with the others, e.g. `ROUTER_SERVICE_TOKENS=old-token,team:ws_core=<random>`). That token can only spend the wallet of
`ws_id`; anything else is a 403 with a code word first in the message: `team_required` (no `x-graphrt-team`),
`team_mismatch` (another team), `token_bound_to_team` (`x-graphrt-user`, a personal wallet). `x-graphrt-actor`
is still required for a model call, as for any team request. Entries without the label keep working as before.
A `team:` entry that is not well formed makes the router refuse to start; it is never read as an unlabeled token,
which would widen it. To revoke a token, remove its entry and redeploy the router. Tested in `tests/team_tokens.rs`, `tests/wallet_confirm.rs` and `tests/accounts.rs`.

## Routing

Name a model and the router uses it. Send `graphrt-auto` and it picks the model by tier. The
choice, the escalation, the config file and the limits that still apply are in
[`docs/routing.md`](docs/routing.md). Jev is optional and sees only a hint, sizes and the start
of the last user message ([`docs/jev-privacy.md`](docs/jev-privacy.md)); if it times out, errors
or is out of quota, the rules answer and the request carries on. The reason is in the log line
(`route_fallback`), without any prompt text.

The hold, the commit, the trial limit and `confirm_required` are the same for a routed request,
on the model that was chosen. The commit carries `route_tier`, and the tokens Jev used as an
`auxiliary` line.

## Cost estimates and savings

`POST /v1/estimate` gives the cost of a run before it runs, in rupiah and dollars with a range,
from the tokens of a recording or from declared calls. `POST /v1/savings/plan` and
`/v1/savings/recommend` find cheaper models worth testing on a recording and say, node by node,
switch or keep, with the routing rule to apply. They are read only and call no model. See
[`docs/savings.md`](docs/savings.md).

## How a charged request settles

1. Reserve with the meter (worst case: estimated input plus `max_tokens`). Refused means no provider call.
2. Call the provider.
3. The provider fails before any token: release. Done: commit the provider's usage.
4. A stream that breaks after tokens went out: commit what is known. The router's own count of
   delivered text is the floor for output, and the commit is marked as estimated.
5. The client hangs up: the provider call is cancelled at once and the known usage is committed.
6. A hold nobody settles (router crash) expires in the billing service.

## Billing

With `BILLING_URL` set the router calls the billing service for every request that is not BYOK:

- Every call carries `Idempotency-Key`: `hold:<request id>`, `commit:<request id>`, `release:<request id>`.
  A call that fails on the network or with a 5xx is tried again (3 tries, 100 ms then 200 ms), and the
  key makes a retry after a lost answer charge once. The request id is always made by the router, never taken from the
  client. A client that repeats an `Idempotency-Key` gets a new hold and a new charge each time, so a
  fixed key cannot give free answers. If billing says a hold is no longer open (409 `hold_not_open`)
  the request is refused before any provider is called.
- If billing cannot be reached for the hold, the answer is 503 `billing_unavailable` and no provider
  is called. If it cannot be reached for the commit, the answer is still delivered and the commit
  goes on in the background with the same key, after each wait of `ROUTER_COMMIT_RETRY_DELAYS_MS`
  (about 3.5 minutes in all). When every try failed the router logs one `commit_failed` line (target
  `graphrt_router::billing`, with `request_id`, `owner`, `actor`, model and token counts) and
  releases the hold, so the credit is not locked for 15 minutes. That answer was not charged:
  `scripts/reconcile-commits.py` lists those lines (and `--sql` checks them against
  `usage_records`). Alarm on `commit_failed`.
- Billing takes a commit on a frozen wallet (the provider already ran); freezing only stops new holds.
- A hold the billing service already expired answers 409 on commit. The router logs it and the
  answer is not touched.
- The commit `outcome` is `ok`, `partial` or `client_disconnected`, with `+estimated` when the
  numbers are the router's own count. The router sends token counts only, never amounts.

Try it against the real billing API with a throw away database (the `dev_seed` example in
graphrt-billing seeds prices and two wallets):

```sh
# in graphrt-billing
export DATABASE_URL=postgres://...
cargo run -p graphrt-billing-api --example dev_seed
BILLING_SERVICE_TOKEN=dev-svc cargo run -p graphrt-billing-api
# in graphrt-router
BILLING_URL=http://127.0.0.1:8081 BILLING_SERVICE_TOKEN=dev-svc \
  ROUTER_ENABLE_MOCK=1 ROUTER_SERVICE_TOKENS=t cargo run
curl -si localhost:8080/v1/chat/completions -H 'authorization: Bearer t' -H 'x-graphrt-user: alice' \
  -H 'content-type: application/json' \
  -d '{"model":"mock-small","messages":[{"role":"user","content":"hi"}]}'
```

## Logs

One line per request (`request done`), metadata only: request id, owner and actor ids, provider, model, token
counts, latency, outcome, error code. No message text, no answer text, no keys. The request types
print sizes only in `Debug`, and a test captures all log output at TRACE level while real
requests (with canary text in the prompt, the answer, an error and the key) run through, and
fails if any canary shows up. An owner, actor or run id that looks like an email is written as
`[email-redacted]`. Catalyst HQ reads these fields with Logs Insights: a field may be added, never
renamed or removed.

Fields that say where a request came from and how it was paid:

| Field | Type | When | Meaning |
|---|---|---|---|
| `source` | string | every line | `studio`, `desktop`, `api_key`, `console`, `claude_code`: the same word billing is told |
| `paid_with` | string | once known: a `/v1/messages` request refused before billing said how its wallet pays (a model that is not Claude, billing not answering) has none, unless it sent a key | `credit`, `stored_key` (the wallet is in `byok` mode, with keys stored in the console; also on a refusal for its route fee or a missing Anthropic key), `header_key` (`x-graphrt-provider-key`) |
| `api_key_id` | string | a request with a `grt_` key paid with credit; on any other line only with `ROUTER_LOG_BYOK_OWNER` on | The key's id from billing, never the key |
| `run_id` | string | a request with `x-graphrt-run-id` (chat and `/v1/messages`) paid with credit; on any other line only with `ROUTER_LOG_BYOK_OWNER` on | The agent run. Billing gets it on the hold and on the BYOK report either way |
| `http_status` | number | every line | What the caller got; 200 for a stream that started |

Who a line names (`owner`, `actor`):

- **Paid with credit**: the owner billing is told, whatever `ROUTER_LOG_BYOK_OWNER` says. On chat
  that includes a request refused before its hold (`model_not_found`, `model_byok_only`): it names
  the owner the hold would have been for.
- **Paid with the caller's own key**, `ROUTER_LOG_BYOK_OWNER` on: the owner and actor, on every path.
- **Paid with the caller's own key**, off: only where they were named before the switch existed:
  - chat: a team or user that a service token names (`x-graphrt-team`, `x-graphrt-user`);
  - `/v1/messages` with the key stored in the console, once its payer is worked out: the wallet
    of the BYOK report (the team, or `acct_...` for a personal account) and the member who made
    the request.

  Everywhere else nobody is named.
- **Payer not known yet** (a `/v1/messages` request refused before billing said how the wallet
  pays): treated as an own key line, so named only with the switch on.

With `ROUTER_LOG_BYOK_OWNER` off, `api_key_id` and `run_id` are left out of every line that is not
paid with credit (own key, or payer not known yet), also one that names its owner for one of the
older reasons above. Billing still gets both on the BYOK report. The `request_id` of a request on the key stored in the
console is also on the BYOK report billing keeps for the route fee. The `provider did not answer`
line of a failed attempt says `byok` (true when the attempt used the caller's key) and names nobody.

Requests turned away before they have a line (at the token check and rate limits, an Anthropic
credential on `/v1/messages`, and a request on the caller's own key refused before its line: route
fee not covered, key limit used up) are counted in memory and written as **one line per minute**,
`requests refused before a request line` (target `graphrt_router::refusals`): `total`, `counts`
(`code:count`, comma separated), and with `ROUTER_LOG_BYOK_OWNER` on `owners` (known owners only, at
most 20) and `owners_left_out`. No address is counted or written.

## Layout

- `src/provider/`: `Provider` trait, Anthropic, OpenAI and Gemini adapters, the OpenAI compatible vendors (`compat.rs`), AWS signing for Bedrock (`aws.rs`), Google sign-in for Vertex AI (`google.rs`), circuit breaker, fallback, SSE decoder, mock provider.
- `src/meter/`: `Meter` trait, `NoopMeter`, `BillingMeter`.
- `src/byok.rs`, `src/byok_console.rs`: hosted BYOK (which models may serve a tier, key and Azure address checks, the console calls).
- `src/routing/`: tiers, the rule scorer, `JevScorer`, the planner, the config store, the answer check.
- `config/routing.default.json`: the routing configuration that ships with the router.
- `src/app.rs`: routes, token check, the request flow.
- `src/messages.rs`: `POST /v1/messages` for Claude Code (Anthropic format, passed on without the sampling fields the model refuses).
- `docs/`: API contracts (OpenAPI) for the router and for a billing service.

## Develop

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```

No test calls a real provider, a paid model or Jev (a mock server stands in for it). The billing tests run the router against an in-memory
fake of the contract (`tests/common/billing_fake.rs`) over real HTTP; this repo never imports billing code.

## License

Apache-2.0, see [LICENSE](LICENSE).
