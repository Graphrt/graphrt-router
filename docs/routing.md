# Routing

A request with `"model": "graphrt-auto"` is routed. A request that names any other model
goes to that model: nothing is chosen for it. Sampling fields the model refuses are left out
([fallback.md](fallback.md)), and a forced tool it refuses is a 400 ([tools.md](tools.md)). A request with its own provider key
(`x-graphrt-provider-key`) cannot use `graphrt-auto`, because there is no way to know whose key
it would be (400 `routing_needs_credit`).

## How a tier is chosen

1. A scorer gives each tier a weight and a confidence.
   - **Jev** (hosted, optional, `JEV_API_KEY`): see [jev-privacy.md](jev-privacy.md).
   - **Rules** (offline, always there): the `x-graphrt-task` hint first, else words at the start
     of the last user message, else `rules.default_tier`. A `lite` choice with an input bigger
     than `rules.lite_max_input_tokens` becomes `standard`.
2. The router, not the scorer, decides: the heaviest tier wins; if Jev's confidence is under
   `jev.confidence_floor` (0.6) the tier goes up one.
3. If `max_request_cost_usd_micro` is set and the worst case of the tier (estimated input plus
   `max_tokens`, at the provider's own price) is above it, the tier goes down until it fits.
4. If Jev is missing or fails, step 1 uses the rules. This is never an error for the client.

The answer carries `x-graphrt-tier`. The log line carries `tier`, `scored_by`, `route_fallback`
(why Jev did not answer), `tier_raised`, `cost_capped`, `escalation`, `routing_version` and
`scorer_input_tokens`. No prompt text.

## Keeping the tier steady in one conversation

Jev answers per request, and two requests of the same kind of work can get different weights
(round 16: `pro, standard, pro, standard, standard` for one builder session). So the router keeps
the tier of a conversation:

- The conversation is named by `x-graphrt-session` if the client sends one, else derived: the
  wallet owner, the task hint, the system prompt and the first user message, hashed (no prompt text
  is kept). A conversation that grows keeps its first user message, so it keeps its key.
- The first request is scored as usual and its tier is remembered for `stickiness.ttl_secs`
  (1800 by default, renewed by every request).
- The next requests are still scored, but the tier only moves **up**, and only when Jev gives the
  higher tier at least `stickiness.promote_weight` (0.8) with confidence at or above
  `jev.confidence_floor`. A lean, or a lower answer, changes nothing. If Jev fails, the remembered
  tier stays.
- The log line carries `sticky`: `new`, `held`, `promoted` or `pinned`.
- Off with `"stickiness": {"enabled": false}`. Not used without Jev: the rules already give the
  same tier for the same hint.

A client that knows its kind of work sends `x-graphrt-pin-tier: lite|standard|pro`. The scorer is
not asked, the cost ceiling, the pictures check and the forced tool check still apply, and the pin is not remembered.
This is the surest way to a stable tier (and price): a builder that writes documents can pin
`standard` for all its calls.

`lite` is the cheap tier. In the config that ships, and in the hosted one, it is Gemini 3.5 Flash-Lite
(on Vertex AI, $0.30 in, $2.50 out per million tokens), so a builder's saving mode pins `lite` for its
repair turns. Behind it the config that ships has Claude Haiku 5.5, and no OpenAI model. The hosted one
has Azure OpenAI and then Qwen3 235B on Amazon Bedrock. Gemini 3.8 Flash ($1.50 in, $7.50 out) is in the price
table but in no tier: a client that wants it for a first draft names it as the model. With either one,
send `reasoning_effort` (`none` for next to no thinking): see [vertex.md](vertex.md#thinking).

## What the answer says about how it was served

Every routed answer has headers, and the JSON body (or the usage chunk of a stream) has
`x_graphrt` with the same facts:

| Header | `x_graphrt` field | Meaning |
|---|---|---|
| `x-graphrt-tier` | `tier` | the tier the request was stamped with |
| `x-graphrt-served-model` / `-provider` | `served_model`, `served_provider` | who really answered |
| `x-graphrt-priced-model` | `priced_model` | the model the charge is priced as. After a fallback this is the cheaper of the tier's model and the one that answered (billing decides, with the real tokens). **A stream** sends its headers before the answer is charged, so the header names the tier's model (the ceiling, what the hold is for); the usage chunk at the end (`stream_options.include_usage`) has the final `priced_model` |
| (none) | `tier_model` | the model the request is stamped with (first model of the tier that takes the request) and the hold is for. Only in the body or the last chunk |
| `x-graphrt-fallback: true` | `fallback` | a backup answered |
| `x-graphrt-fallback-reason` | `fallback_reason` | `model:reason[/detail]`, comma separated, e.g. `claude-sonnet-5-5:unavailable/timeout` |
| `x-graphrt-escalated: true` | `escalated` | redone one tier up |
| (none) | `first_token_ms` | **a stream only**, in the usage chunk: milliseconds from the moment the provider that answered was asked to its first token (text, a tool call, or the end of an empty answer). The providers passed over before it are not in this number |
| (none) | `thinking_started_ms` | a stream whose model said it was reasoning before that token: when it said so, counted the same way. Absent when it did not |

## Leaning Jev's weights for a task hint

`jev.hint_bias` maps a task hint (`x-graphrt-task`) to a number per tier, between -1 and 1, **added**
to the weights Jev gives that tier before the heaviest tier is chosen. It is how a finding such as
"the `extract` node is served as well by the lite tier" ([savings.md](savings.md)) reaches routing
without replacing Jev: Jev still weighs every request, a clear answer for another tier is not
overruled, and the confidence floor, the cost ceiling and the escalation apply as before. It does
nothing when Jev is not the scorer. The log line carries `hint_bias` (true when it was applied).

## Escalation

When a non streaming answer from `lite` or `standard` fails a simple check, it is redone once on
the next tier. The check is mechanical: empty text, a refusal (`content_filter`), or text that
is not JSON when the client sent `response_format` `json_object` or `json_schema`. No model
judges the answer.

- The cheap attempt keeps its own hold and is charged for what it used. The second attempt gets
  a **new hold at the higher tier's model** (request id `<id>:esc`), so it follows the same
  rules as any request: not enough credit, a hold over `ROUTER_CONFIRM_THRESHOLD_PCT` that the
  confirmation does not cover (see "Confirming once per run" in [errors.md](errors.md)), or the
  provider failing all mean the first answer is delivered as it is, and the second hold is
  released. Nothing is spent unasked.
- Jev, the hosted scorer, is never billed: see below.
- Once. A bad second answer is delivered.
- Never on the model that just answered. When the tier above starts with that model (with a
  forced tool both `standard` and `pro` can), the answer is delivered as it is. When that model is
  one of its backups, the redo leaves it out, so it is never asked or charged twice.
- Streams are never escalated: tokens are already with the client. The answer then carries
  `x-graphrt-escalated: true` if it was redone.
- `escalation.enabled: false` turns it off.

## What routing costs us, and what the user pays

- **The hosted scorer (Jev) is paid by Graphrt and is never charged to the user.** Its tokens are not
  in any commit. Each call that Jev answered leaves one log line, `event=helper_cost_absorbed`,
  with `request_id`, `provider`, `model`, `input_tokens`, `cost_usd_micro` (at
  `JEV_USD_MICRO_PER_MTOK`, $0.042 per million, rounded up) and `process_total_usd_micro` (the sum
  for this process since it started). Add the lines up (or take the largest total per task) to see
  what routing costs us.
- **A fallback is priced as the cheaper of the tier's model and the model that answered**, with the
  real tokens; the hold stays at the tier's model, so it is an upper bound ([fallback.md](fallback.md)).

## Retries with the same key

A client that sends `Idempotency-Key` and retries gets the tier it got the first time: the router
remembers it for an hour (up to 10,000 keys) and does not ask Jev again. The key is only used for
this: it is never the request id or a billing key, so each retry is a new request with its own hold
and its own charge. A request with no key is decided afresh.

## Limits that stay

Routing only chooses the model. The hold, the trial limit of the billing service
(`trial_hold_limit_exceeded`) and `confirm_required` work on the chosen model exactly as for a
named one. A routed request is never stepped down to fit a limit: it is refused like any other. When a
backup provider answers, the price is the cheaper of the tier's model and the backup, so the hold
(for the tier's model) is still an upper bound.

## The configuration file

`ROUTER_ROUTING_CONFIG` points at a JSON file. Without it the router uses the file that ships in
[`config/routing.default.json`](../config/routing.default.json). The file
is checked every `ROUTER_ROUTING_RELOAD_SECS` (30; 0 = never) and picked up without a restart.

```json
{
  "version": 3,
  "auto_model": "graphrt-auto",
  "models": {
    "claude-haiku-5-5": { "provider": "anthropic", "input_usd_micro_per_mtok": 100000, "output_usd_micro_per_mtok": 500000 }
  },
  "tiers": { "lite": { "models": ["claude-haiku-5-5"] }, "standard": { "models": ["..."] }, "pro": { "models": ["..."] } },
  "rules": { "default_tier": "standard", "lite_max_input_tokens": 8000,
             "hints": { "extract": "lite", "analyze": "pro" },
             "keywords": { "lite": ["translate"], "pro": ["architecture"] } },
  "jev": { "confidence_floor": 0.6, "hint_bias": { "extract": { "lite": 0.25 } } },
  "escalation": { "enabled": true },
  "max_request_cost_usd_micro": 500000
}
```

- `models` is the table of **provider** prices, integer micro USD per million tokens. It is used
  to refuse a model with no price, to keep the tiers in price order and for the cost ceiling. It
  never charges anybody: billing prices every commit from its own price book.
- `models.<name>.vision` (optional `true`/`false`) says whether the model reads pictures. Left out, the
  provider adapter decides from the model name. A request with pictures routes only to models that read
  them ([images.md](images.md)). A request that forces a tool routes only to models that take that
  ([tools.md](tools.md)), which no setting changes.
- `tiers.*.models` are in order of preference; the first one is the tier's model and prices the
  tier (for a request with pictures or a forced tool, the first one that takes it). Later ones are backups for when its provider is down ([fallback.md](fallback.md)). Keep
  them at about the same price: the user pays the tier's price, or the backup's when that is lower.
- Everything is checked when it is loaded, and all problems are reported together: unknown
  fields; a model in a tier that has no price; a model whose provider is not the one named, or is
  not served by this router; a backup whose price is above what the tier sells for
  (`pricing_guard`, see [fallback.md](fallback.md)); `auto_model` equal to a real model; tiers that get cheaper going up;
  a confidence floor outside 0 to 1; bad hints.
- At start the file has to be valid or the router does not start. While running, a file that is
  invalid, or whose `version` is not higher than the running one, is **refused**, an error is
  logged, and the configuration in use stays. To roll back, publish the old content under a new
  higher version.

## Cost estimates

`pricing_guard` (`idr_per_usd_micro`, `fx_buffer_bp` and the shares, with billing's own names and
defaults) gives the sell price that [`/v1/estimate` and the savings calls](savings.md) show. It is
an estimate; the final charge follows billing.

## Not here yet

Shadow mode for Jev (log what it would pick, let the rules decide), a cache of Jev decisions across different keys,
and a tier ceiling per wallet kind (a trial wallet cannot know it is one: the billing service
enforces the trial limit on the hold).
