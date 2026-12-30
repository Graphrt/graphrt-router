# Providers, fallback and circuit breakers

Ten providers are built in: the four in the table, DeepSeek, Qwen, Kimi, GLM and MiniMax (see
[china-models.md](china-models.md)), and Amazon Bedrock. Each is an adapter behind the same `Provider` trait and reports
usage as separate numbers (input, output, cache read, cache write, reasoning) so billing never
counts a token twice.

| Provider | Key | Models | Notes |
|---|---|---|---|
| `anthropic` | `ANTHROPIC_API_KEY` | `claude-*` | `output_tokens` includes thinking. Where Anthropic says how much of it was thinking (`output_tokens_details.thinking_tokens`, in the last usage of a stream) that part is split out as reasoning, see [Claude thinking tokens](#claude-thinking-tokens). `temperature` and `top_p` are not sent to Claude 4.7 and later, Fable, Mythos or a Claude the router does not know yet: they accept only `temperature` 1 or `top_p` 0.99 and answer 400 to anything else. Claude 4.5 and 4.6 refuse the two together, so they get `temperature` alone. Older models get both as they came. A forced tool choice is never sent to a model that refuses it, see [tools.md](tools.md) |
| `openai` | `OPENAI_API_KEY` (`OPENAI_BASE_URL`) | `gpt-*`, `chatgpt-*`, `o1*`, `o3*`, `o4*` | `prompt_tokens` includes cached tokens and `completion_tokens` includes reasoning, so both are split out. `temperature`, `top_p` and `stop` are not sent to reasoning models (`o*`, `gpt-5*`): they answer 400 to them |
| `azure` | `AZURE_OPENAI_API_KEY` (`AZURE_OPENAI_ENDPOINT`, `AZURE_OPENAI_API_VERSION`) | `azure/<deployment>` | Azure OpenAI, same Chat Completions shape as `openai`. The part after `azure/` is the name of the deployment in the resource, so the model list of the routing config has to match the deployments you made. Tokens and prices are those of the deployed model |
| `gemini` | `VERTEX_PROJECT` (Vertex AI, see [vertex.md](vertex.md)), else `GEMINI_API_KEY` (`GEMINI_BASE_URL`) | `gemini-*` | The router's own calls go to Vertex AI when `VERTEX_PROJECT` is set, signed in as a service account, and to the Gemini API with `GEMINI_API_KEY` otherwise. A caller's own key always goes to the Gemini API, in a header, not the URL. Thinking tokens are reported apart from the answer, and are billed as `reasoning`. A Gemini API key has to be from a **paid** project: on the free tier Google reads and learns from prompts |

Model ids are sent to the provider as they are, so they have to be ids the provider lists. The built in config uses
`gemini-3.1-pro-preview` (Google lists that one, `gemini-3.1-pro` does not exist yet): while it is a preview its price and
availability can change, so check the provider's list before a release. OpenAI shuts `gpt-4o-mini` down on
14 January 2027. The built in `lite` tier has no OpenAI model any more. If your own config has `gpt-4o-mini`, replace it before that date. `gemini-2.5-flash-lite` was removed from the built in lite tier: Google answers 404 "no longer available to new users". The
newer cheap models (`gemini-3.5-flash-lite` at 0.30 / 2.50 USD, `gpt-5.6-luna` at 0.20 / 1.20) cost more per input token than Haiku sells for
under the guard below, so they cannot be backups of a tier that starts with Haiku. The `lite` tier now starts with `gemini-3.5-flash-lite`
itself, in the config that ships and in the hosted one (see [routing.md](routing.md)). A backup you add has to
stay under the `pricing_guard` limit of the tier it backs up in price per token, see below.

The router's own account at a provider running out of credit counts as the provider being unavailable too, for every provider: a 402, or a
400 whose message says so (Anthropic: the credit balance is too low, billing, a spend limit; Google AI Studio: "Your prepayment credits are
depleted"; OpenAI: "exceeded your current quota"). The caller did nothing wrong, so a routed request goes to the next provider of its tier
without a retry, the circuit breaker pauses that provider after a few of them (the log shows `passed_over: <model>:unavailable/billing`), and
the provider's billing text never reaches the caller (they get `provider_unavailable` if nobody else answers). With the caller's own key
(`x-graphrt-provider-key`) it is the caller's account: they get 402 `provider_key_out_of_credit`.

A provider without a key is still there; its turn in a fallback list is just skipped.

## Fallback

Only a routed request (`graphrt-auto`) falls back. Each tier lists its models in the routing
config: `[first choice, backup 1, backup 2]`. A request that names a model is never moved to
another one.

A provider is passed over when it times out, cannot be reached, answers 429 or 5xx/529, sends
something unreadable, or the router's own key for it is refused. Before that, a 429 (when its
`Retry-After` is at most one second) or an upstream error is **tried once more on the same
provider** after a short random wait (`ROUTER_FALLBACK_RETRY_MS`, 150 ms, up to half as much
again is added). A `4xx` that is the caller's doing (bad input) is the answer, it is not sent
elsewhere, unless a provider has already failed, or the first choice is being left alone for the
conversation (see below), in which case it may be that backup's own objection and the next one is
tried. If nobody answers the client gets the error of the first failure.

A timeout is **not** retried on the same provider (the retry would wait as long again, 30 s
for a first token, before the next provider got its turn); 5xx and short 429 still are. The
response says what happened: see "What the answer says" in `routing.md`, and the log `passed_over`
now reads `model:reason/detail`.

Every provider that does not answer leaves one `WARN` line (`provider did not answer`, target
`graphrt_router::fallback`) with `request_id` (the one of the request line, `:esc` added for the
call one tier up), `provider`, `model`, `reason`, `detail` (`upstream`, `connection`,
`stream`, `billing`, `first_token_timeout`, `thinking_timeout`, `attempt_timeout`, `timeout`), `elapsed_ms`, `retried`,
`input_tokens` and the timeouts in force. The provider's side adds a line with the HTTP `status`,
`error_type` and `provider_request_id` (Anthropic's `request-id`, to ask them about a call). No
prompt text and no provider message is logged.

A call to Anthropic that goes quiet after its headers (a `first_token_timeout`) has no error status,
so it leaves another `WARN` line, `provider stream dropped before its first token` (target
`graphrt_router::provider`), with `provider_request_id` (Anthropic's `request-id`, which comes with the
headers), `model`, `waited_ms` and `bytes_received` (whether Anthropic had sent anything, the
`message_start`, before it went quiet). The same line appears when the client hangs up before the first
token.

That line also carries what Anthropic said in `message_start`, when it said it: `message_start_ms`
(milliseconds after the call opened), `input_tokens`, `cache_read_tokens` and `cache_write_tokens`.
They tell a call that Anthropic accepted and read from its cache apart from one it was writing to its
cache, or one that said nothing (then `bytes_received` is `false` and the four fields are left out).
Only numbers, a model name and Anthropic's own id are logged: no prompt text, no account, no
conversation or session id.

### Reporting a slow Anthropic call (what to take from CloudWatch, what to send)

1. Log group `/graphrt-gateway/router` (region `ap-southeast-1`). Find the stalls in the time window,
   for example with the AWS CLI:
   `aws logs filter-log-events --log-group-name /graphrt-gateway/router --start-time <ms> --end-time <ms>
   --filter-pattern '"stream dropped before its first token"'`
   (or Logs Insights: `filter message = "provider stream dropped before its first token"`; the fields
   are under `fields.`).
2. From each line keep `fields.provider_request_id` (`req_...`), `fields.model`, the line's `timestamp`
   (UTC), `fields.waited_ms`, `fields.message_start_ms` and the three token counts. The line right
   before it, `provider did not answer`, adds `elapsed_ms`, `input_tokens` (our estimate) and the
   timeout in force.
3. Send Anthropic support: the request ids, the model, the UTC time of each call, that the streaming
   response (`/v1/messages`, `stream: true`) sent `message_start` (or nothing, if `bytes_received` is
   `false`) and then no content for `waited_ms`, and the cache numbers of `message_start`. Say how many
   of the calls in the window stalled and how many answered (count the `request done` lines of
   provider `anthropic` in the same window). Do not send prompt text, API keys or account ids: the
   request id is enough for them to find the call.

### A slow model is left alone for a while

A model that times out (`first_token_timeout`, `thinking_timeout` or `attempt_timeout`) is remembered for that **conversation**
of a routed request (the `x-graphrt-session` the client sent, or the derived one, see `docs/routing.md`)
for `ROUTER_SKIP_SLOW_MODEL_SECS` (300; 0 = never). While it lasts, that conversation's calls put the model
at the end of the line: the backup answers at once instead of every call waiting for the same timeout again.
Other conversations are not told, and it is only a timeout that starts it (a 503 is the breaker's business).
The model is still the last resort: when nothing before it answers it is tried, so it is never the reason a
request fails. When the time is up the next call tries it again. The answer says it like any fallback:
`x-graphrt-fallback-reason: <model>:skipped/slow_recently`. Billing is unchanged: held as the tier's model,
charged as the cheaper of the tier's model and the one that answered.

Three `graphrt_router::fallback` lines tell the story (the conversation id is never logged): `model will be
left alone for this conversation` (WARN, with `skip_secs`, when it starts), `model left alone for this
conversation, it was too slow a moment ago` (INFO, with `remaining_secs`, at each call that goes to the
backup because of it) and `model tried again for this conversation` (INFO, when the time is up). The memory is
per router task and is lost on a restart, which only means the model is tried again.

A model that reasons before it answers is not quiet. Claude Opus 5.5 and Sonnet 5.5 reason by default
and leave the reasoning text out, so for a hard request nothing but the opening of a `thinking` block
comes for a long time (round 21: 35 to 40 s on every builder call, each one counted as a
`first_token_timeout` although Anthropic had accepted the call). The Anthropic adapter passes that
opening on as a sign of life, and a stream that gave one gets `ROUTER_ATTEMPT_TIMEOUT_SECS` (120),
counted from the start of the call, for its first token. Past that it is a `thinking_timeout` and the
next provider is tried. Nothing of the reasoning goes to the client. The log line `provider reasoned
before its first token` (target `graphrt_router::provider`) has `thinking_started_ms` and
`first_token_ms` for each such call, and `provider stream dropped before its first token` has
`thinking_started_ms` when the model was reasoning when it was dropped.

The request line (`request done`, target `graphrt_router::request`) of **every stream** has
`first_token_ms`: from the moment the provider that answered was asked to its first token (text, a
tool call, or the end of an empty answer), whichever provider it was. `thinking_started_ms` is
there too when the model said it was reasoning before that token, and `request_first_token_ms` is
the same moment counted from the arrival of the request, so it holds the time spent on the
providers that were passed over: it is what the caller waited. A normal (not streamed) call has
none of the three. The same two provider times are in `x_graphrt` of the usage chunk (see
`routing.md`).

What the second run of round 21 showed (9 Dec 2026, 15 builder calls): the reasoning is counted in
`max_tokens`, and it is most of the wait. Sonnet 5.5 took 111 and 118 s to its first token on the
two calls that then stopped at `max_tokens` 16,000 one second later (nearly all of the 16,000 went
to reasoning, about 135 tokens per second), and 83 and 90 s on the two that followed. Opus 5.5 said
it was reasoning at 0 ms on both first drafts (28,000 input tokens) and had no token at 120 s, so
both were a `thinking_timeout` and the backup answered. The marker is recognised; the model needs
longer than the wait. Waiting longer or asking for less reasoning changes price and quality. A
caller asks for less with `reasoning_effort` (below). Without it Opus runs at its default `medium`
and Sonnet at `high`.

The wait for a first token is `ROUTER_FIRST_TOKEN_TIMEOUT_SECS` plus one second per 2,000 input
tokens above 16,000, at most twice the base (a 50,000 token prompt waits 47 s of 30 s).

A normal call gets `ROUTER_ATTEMPT_TIMEOUT_SECS` (120). Past it the call counts as a timeout, so
a provider that accepts the connection and then says nothing does not hold the request for
minutes. A very long answer (tens of thousands of tokens) can need more: raise it.

A stream is read up to its first token inside the router. An error, an end or a silence of more
than `ROUTER_FIRST_TOKEN_TIMEOUT_SECS` (30) before that goes to the next provider, nothing
having reached the client. After the first token the stream stays with its provider: if it
breaks, the client gets the terminal error event and what was delivered is charged. Another
model is never joined into the middle of a sentence.

**Gemini 3 thinking.** `maxOutputTokens` counts the model's thoughts. A Gemini 3 request with an
output limit under 16,384 tokens is sent with `thinkingLevel: low` unless the caller set
`reasoning_effort` (see [Reasoning effort](#reasoning-effort)). Without it a request with
`max_tokens` 8192 spent 7,866 tokens thinking, answered 322 and took a minute and a half.

## Reasoning effort

`reasoning_effort` of the request (`none`, `minimal`, `low`, `medium`, `high`, as OpenAI names it)
says how much the model should reason before it answers. It is the same for a named model, for
`graphrt-auto` and for a caller's own key, and it goes with the request to every model of the
tier's list, each in its own words. A model that has no such setting is not sent the field (it
would answer 400), so asking for it never makes a call fail. Not sent by the caller, nothing is
sent and the model's own default applies (Claude Opus 5.5 `medium`, Sonnet 5.5 `high`).

| Provider | Sent as | Notes |
|---|---|---|
| Anthropic | `output_config.effort`, and `thinking` for `none` | `none`, `minimal`, `low` -> `low` (there is no lower level); `medium`; `high`. For Opus from 4.5, Sonnet from 4.6, Haiku from 5, Fable and Mythos; older models are not sent it. `none` also sends `thinking: {"type": "disabled"}` to the models that take it (below) |
| OpenAI, Azure OpenAI | `reasoning_effort` | as sent, for reasoning models (`o1`, `o3`, `o4`, `gpt-5*`) only |
| Gemini | `generationConfig.thinkingConfig.thinkingLevel` | Gemini 3 only: `none` and `minimal` are `minimal` on Flash-Lite and `low` on the others. `low`, `medium` and `high` are sent as they are (see "Gemini 3 thinking" above for the default) |
| DeepSeek, Qwen, Kimi, GLM, MiniMax | each vendor's field | see [china-models.md](china-models.md) |
| Amazon Bedrock | not sent | the open weight models served there have no setting we know to be accepted |

**Claude and `none`.** From the thinking types table of the Claude docs
(platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration, read 2026-12-26),
for the models that think when `thinking` is left out:

| Model | `thinking: {"type": "disabled"}` | What `none` sends |
|---|---|---|
| Haiku 5.5, Opus 5 | accepted at `high` effort or lower, 400 at `xhigh` and `max` | `low` effort and thinking off |
| Sonnet 5 | accepted | `low` effort and thinking off |
| Sonnet 5.5 | 400 (it takes `between_tools` instead, which still thinks between tool calls) | `low` effort |
| Opus 5.5, Opus 5.6, Sonnet 5.6, Fable 5 to 5.2, Mythos | 400, these always think | `low` effort |
| Opus 4.5 to 4.8, Sonnet 4.6, Haiku 4.5 | accepted, but they do not think unless asked and the router never asks | `low` effort where the model takes it, no `thinking` |

A model not in the table (a newer one included) is not sent `thinking`, so `none` never makes a
call fail. `minimal` stays `low` effort with thinking as the model's default. With thinking off
Claude may write some of its working into the answer instead (a test call to Haiku 5.5 on
2026-12-26: 53 output tokens of which 50 thinking with thinking on, 62 output tokens and no
thinking with it off, on a small arithmetic question), so the saving depends on the prompt.

### Claude thinking tokens

Anthropic bills thinking as output and counts it inside `output_tokens`. Its answer also carries
`usage.output_tokens_details.thinking_tokens` (seen on `anthropic-version: 2023-06-01`, the one
the router sends, in the full answer and in the `message_delta` of a stream; not in
`message_start`). The router moves that number from `output` to `reasoning`, so
`completion_tokens` stays what Anthropic billed and
`completion_tokens_details.reasoning_tokens` and the log's `reasoning_tokens` say how much of
it was thinking.

What can and cannot be reported:

- An answer without the field, or one that did not think: `reasoning_tokens` is 0 and all of it
  is output. Nothing is estimated.
- Anthropic's docs say the count "may differ from the model's exact generation count by a small
  number of tokens" and is never more than `output_tokens`; the router caps it at
  `output_tokens` too.
- A stream cut off before its `message_delta` has no thinking count; what was produced is all
  output, as before.
- The thinking text itself is not returned (Claude leaves it out by default), only the count.
- Billing: the commit carries `output` and `reasoning` apart. No price book row prices
  `reasoning` for a Claude model, and billing prices reasoning without its own price at the
  output price (long context output price included), so the charge for the same tokens is the
  same as before.
- `POST /v1/messages` (Claude Code) passes Anthropic's answer through as it came, with
  `output_tokens_details` in it; its own usage report to billing and its log still count all of
  it as output (`reasoning` 0).

The reasoning counts in `max_tokens` and is most of the wait before a first token (round 21:
Sonnet 5.5 at its default spent nearly all of 16,000 tokens and 111 to 118 s reasoning). The
request line has `reasoning_effort` as the caller sent it, next to `first_token_ms` and
`reasoning_tokens`, so the effect can be read from the log.

## What the user pays

**The user pays the cheaper of two models: the tier's own and the one that answered.** The hold
is made for the first model of the tier (the first one that takes the request, when it has pictures or forces a tool). The commit names that model as `primary`, with the token
counts of whoever answered, and adds `served_by` (the provider and model that really answered).
Billing prices both with the real tokens and charges the lower amount (a tie keeps the tier's
model). So a fallback never raises the price, a cheaper backup lowers it, and the hold is an upper
bound as it always was. Which model the charge was priced as is in `x_graphrt.priced_model` (and
`x-graphrt-priced-model`), see [routing.md](routing.md). `docs/billing-contract.md` has the detail.

**Guard.** The config refuses, when it is loaded, a backup that would lose money. Billing sells a
tier at `provider cost / (1 - margin - fee - ppn)`; `pricing_guard` in the routing config holds
those shares (basis points, default 3000, 150, 991 as in the plan) and each backup's price per
million input and output tokens has to be at or under the tier model's price divided by what is
left (about 1.71 times). The error names the tier, the backup, the price and the limit. Keep
`pricing_guard` equal to what billing really uses. The guard compares prices per token only: it
does not know how many tokens another provider counts for the same text, nor the cost of Jev.

What follows from that: when a backup is more expensive than the model it replaces, the
user still pays the tier's price and the difference is ours. Keep backups at about the same price (the default config does), and watch
`fallback_hops` in the logs and `served_by` in billing.

## Circuit breaker

One per provider. After `ROUTER_BREAKER_FAILURES` (5) failed calls in a row, all inside
`ROUTER_BREAKER_WINDOW_SECS` (30), the provider is paused: its calls are not made for
`ROUTER_BREAKER_OPEN_SECS` (20), so a dead provider costs no time and the next provider is tried
at once. Then **one** request is let through as a probe. If it works the breaker closes, if it
fails the pause starts over. A success resets the count.

- What counts as a failure: timeout, connection error, 429, 5xx, an unreadable answer, a
  refused router key. A 4xx for a bad request means the provider is alive and counts as a
  success. A missing key counts as nothing.
- A stream that breaks after its first token counts as a failure too.
- A request with its own provider key (`x-graphrt-provider-key`) never touches a breaker: their
  key being wrong says nothing about the provider.
- A request that names a model and finds its provider paused is answered at once with
  `503 provider_unavailable` and a `Retry-After`. A routed request just goes on to the next
  provider; if all are paused it gets the same 503.

The log line of a routed request has `fallback_hops` (0 = first choice) and `passed_over` (why
each earlier provider was skipped: `unavailable`, `rate_limited`, `circuit_open`, `auth`,
`protocol`, `not_configured`). Breaker changes are logged at `info` and `warn` with the provider
name.

## Many keys per provider (platform keys)

Billing can hold more than one key of the platform for a provider, each with a label and a weight
(1 to 1000), managed from Catalyst Labs HQ (contract: `docs/platform-keys.md` of graphrt-billing).
The router reads the active ones from `GET /v1/service/platform-keys` with its billing token, at
start and then every `ROUTER_PLATFORM_KEYS_REFRESH_SECS` (60), with `If-None-Match`, so an
unchanged list is a cheap 304. The list lives in memory only.

- **Per provider.** A provider with at least one key in the list uses those keys and not its
  environment variable (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, ...). A provider with none uses the
  environment variable as before. An empty list is a real answer: every provider is back on its
  environment key.
- **Billing not answering** (not reachable, 5xx, 403, 404, `503 not_configured`, an unreadable
  answer) changes nothing: the last good list stays, and before the first good answer the
  environment keys are used. A billing outage never leaves a provider without a key. The failure
  is logged once when it starts (`platform keys could not be read from billing`), and once when
  billing answers again.
- **Pick.** Each try takes one key at random by weight, among the keys of the provider that are
  not paused. A key with weight 300 gets three times the calls of one with weight 100.
- **A breaker per key.** A key the provider refuses (401/403), rate limits (429), says is out of
  credit, or says is set up wrong is paused at once and the same request goes to another key of
  the same provider, without a wait and without the usual retry. When no key of the provider is
  left, the provider's environment key is the last try (see below), and only then does the
  request go to the next provider of its list. A key failing does not count against the provider's
  breaker; a timeout, a 5xx or an unreadable answer still does, whichever key it came with.
  "Set up wrong" is an Anthropic 400, 403 or 404 that speaks of the workspace (an
  `anthropic-workspace-id` the key does not belong to, or one that does not exist): reason
  `key_config`. A 400 about the request itself (a bad field, too many tokens) never names the
  workspace; it stays the caller's error and is not failed over. With the caller's own key the
  same answer is theirs to fix: 400 `provider_key_misconfigured`.
  A refused, out of credit or wrongly set up key is paused for 5 minutes, a rate limited one for
  `ROUTER_BREAKER_OPEN_SECS` (20), or longer when `Retry-After` asks for it (at most 5 minutes).
  When the pause is over one call probes the key; a success puts it back.
  A paused key is only probed when no key of the provider is free, so a key that was paused
  because of its settings is not tried again while another key works. When a new list from billing
  changes a key's value, endpoint or Anthropic workspace (an edit in HQ), that key starts closed
  again (log `platform key changed, its breaker starts closed again`, with the names of the
  changed fields, never their values). A new weight or label keeps the breaker as it is.
- **The environment key as the last try.** When every platform key of a provider failed for this
  request or is paused, and the router has the provider's environment key (`ANTHROPIC_API_KEY`,
  ... from Parameter Store), that key is tried once, at once, before the next provider of the
  list. It is never used while a platform key of the provider is healthy. The switch is logged
  once per request and provider (`no platform key of the provider can serve, its environment key
  is used`, with `provider`, `source: "env"` and `reason`: `keys_failed` or `keys_paused`), never
  a key's value. A call with the environment key commits no `platform_key_id`. If it fails too it
  is handled like any call of the provider (its breaker counts it, a refusal of the request goes
  back to the caller), and the next provider gets its turn.
- **Every key paused and no environment key:** the provider is skipped like an open breaker
  (`passed_over: circuit_open`, detail `keys_paused`); a request that names its model gets `503
  provider_unavailable`.
- Anthropic counts rate limits per organization (and per workspace when one has its own), not per
  key: keys of the same organization share one limit, so more keys there are a spare when a key is
  revoked rather than more room.
- Gemini with `VERTEX_PROJECT` set: the router's own calls go to Vertex AI with cloud
  credentials, so Gemini keys from billing are not used (`key_source: "cloud"` in the admin API).
- Azure keys carry the address of their resource; the `azure` provider is there only when
  `AZURE_OPENAI_ENDPOINT` is set.
- A request with the caller's own key (`x-graphrt-provider-key`, or BYOK stored in the console)
  never takes a platform key.
- The value of a key is never logged and never in the admin API. The request log names the key
  that served it by its id (`platform_key_id`), and so do the lines of a call that failed
  (`platform key paused` with its `reason`, `provider did not answer` with `reason` and
  `detail`); the admin API lists each key's id, label, weight, last four characters and breaker
  state.
- **Usage per key.** The commit of a hold (`POST /v1/holds/{id}/commit`) names the key that
  answered: `platform_key_id`, its id from billing (a UUID), only when the key came from billing.
  After a failover between keys it is the key that answered, after a fallback the backup
  provider's. Left out for an environment key, cloud credentials, the caller's own key, and an id
  that is not a UUID. Billing keeps it per usage row (billing's `docs/platform-key-usage.md`); an
  older billing ignores the field.

## Not here yet

Breakers per model (they are per provider; platform keys have one per key).
