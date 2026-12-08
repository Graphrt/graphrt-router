# Routing

A request with `"model": "graphrt-auto"` is routed. A request that names any other model is
sent to that model as it is: nothing is chosen for it. A request with its own provider key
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
  rules as any request: not enough credit, a hold over `ROUTER_CONFIRM_THRESHOLD_PCT` without
  `x-graphrt-confirm: true`, or the provider failing all mean the first answer is delivered as
  it is, and the second hold is released. Nothing is spent unasked.
- The helper line for Jev is billed with the first commit only.
- Once. A bad second answer is delivered.
- Streams are never escalated: tokens are already with the client. The answer then carries
  `x-graphrt-escalated: true` if it was redone.
- `escalation.enabled: false` turns it off.

## Retries with the same key

A client that sends `Idempotency-Key` and retries gets the tier it got the first time: the router
remembers it for an hour (up to 10,000 keys) and does not ask Jev again. The key is only used for
this: it is never the request id or a billing key, so each retry is a new request with its own hold
and its own charge. A request with no key is decided afresh.

## Limits that stay

Routing only chooses the model. The hold, the trial limit of the billing service
(`trial_hold_limit_exceeded`) and `confirm_required` work on the chosen model exactly as for a
named one. A routed request is never stepped down to fit a limit: it is refused like any other. When a
backup provider answers, the price is the tier's own, so the hold is still an upper bound.

## The configuration file

`ROUTER_ROUTING_CONFIG` points at a JSON file. Without it the router uses the file that ships in
[`config/routing.default.json`](../config/routing.default.json) (the Anthropic models). The file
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
  them ([images.md](images.md)).
- `tiers.*.models` are in order of preference; the first one is the tier's model and prices the
  tier. Later ones are backups for when its provider is down ([fallback.md](fallback.md)). Keep
  them at about the same price: the user pays the tier's price whoever answers.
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

Shadow mode for Jev (log what it would pick, let the rules decide), a cache of Jev decisions across different keys, a
and a tier ceiling per wallet kind (a trial wallet cannot know it is one: the billing service
enforces the trial limit on the hold).
