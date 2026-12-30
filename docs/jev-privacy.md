# What goes to Jev

Jev is a hosted decision model from TypeSafe AI. When `JEV_API_KEY` is set, the router asks it
which tier (`lite`, `standard`, `pro`) suits a request. This page says exactly what leaves the
router for that. It is what to put in a privacy policy: TypeSafe is a sub processor for this
one call, next to the model provider that answers the request.

Without `JEV_API_KEY` nothing is sent to TypeSafe and the rule scorer does the scoring.

## What is sent

One `POST {JEV_BASE_URL}/v1/systemone` per routed request, `Authorization: Bearer <JEV_API_KEY>`,
with a `state` of these fields and nothing else:

| Field | What it is |
|---|---|
| `task_hint` | The `x-graphrt-task` header (`extract`, `analyze`...), if the client sent a valid one |
| `input_tokens` | The router's own estimate of the request size |
| `wants_json` | Whether the client asked for a JSON answer |
| `has_system_prompt` | Whether there is a system message. Its text is **not** sent |
| `conversation_turns` | Number of messages |
| `prompt_excerpt` | The first `ROUTER_JEV_EXCERPT_CHARS` characters (default 2,000, at most 4,000, about 1,000 tokens) of the **last user message** |

Plus the question (fixed text asking for a tier) and the model name (`JEV_MODEL`).

## What is not sent

- The system prompt, earlier turns, assistant messages, tool data.
- The rest of the last user message past the excerpt.
- The answer of the model.
- Who the user is: no owner, actor, team, run id or request id.
- Any key (the user's own provider key, the router token, the billing token).

`ROUTER_JEV_EXCERPT_CHARS=0` sends no prompt text at all: Jev then only sees the hint, the sizes
and the flags. Scoring is less accurate that way.

## What comes back and what is kept

Jev answers with a weight per tier and a confidence. The router uses them for that one request,
logs the tier, the confidence floor decision and the number of tokens it sent, and drops the rest.
Of the decision only the chosen tier is remembered, in memory: per conversation until 30 minutes
after its last request (the default), under a hash that holds no prompt text, and for one hour per
`Idempotency-Key` if the client sends one (see [routing.md](routing.md)). The router does not store
the request body or the answer.

The per request log line never has prompt text, the excerpt or the Jev key. `tests/routing.rs`
checks that Jev receives nothing beyond the list above (canary text in the system prompt, in
earlier turns and past the excerpt must not arrive) and `tests/routing_logging.rs` checks the logs.

## Cost and billing

Jev charges per input token (the plan counts $0.042 per million). **That cost is Graphrt's, never the
user's**: the tokens Jev reports are not sent to billing and are not in any charge. The router records
them in its own log, one line per call Jev answered:

```
event="helper_cost_absorbed" request_id=... provider="typesafe" model="jev-..." input_tokens=120
cost_usd_micro=6 process_total_usd_micro=...
```

`cost_usd_micro` is `input_tokens` at `JEV_USD_MICRO_PER_MTOK` (42,000 micro USD per million, rounded
up) and `process_total_usd_micro` the running sum since the process started, so what routing costs us
can be read from the logs without a metrics system. Change the constant when TypeSafe changes its price.

## When Jev is not available

A timeout (`ROUTER_JEV_TIMEOUT_MS`, default 400 ms), a connection error, 401/403, 402 (out of
quota), 429, 5xx, 529 or an answer that cannot be read all do the same thing: the rule scorer
answers, the request goes on, and the log line carries the cause in `route_fallback`
(`timeout`, `rate_limited`, `quota_exceeded`, `overloaded`, `unavailable`, `unauthorized`,
`rejected`, `bad_response`). Redirects are not followed, so the key only ever goes to
`JEV_BASE_URL`.

TypeSafe's own terms (retention, zero data retention for enterprise) are theirs, see
https://docs.typesafe.ai/legal.md. Check them against your own policy before turning Jev on.
