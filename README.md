# graphrt-router

An OpenAI compatible chat completions endpoint in front of model providers, with usage
metering. Apache-2.0.

The router does three things: it takes a `POST /v1/chat/completions` request, calls a provider,
and reports exactly what was used (input, output, cache read, cache write, reasoning tokens).
It knows nothing about money. Whether a request is paid for is decided by a `Meter`:

- `NoopMeter` charges nobody. This is the default, so the router runs on its own.
- `BillingMeter` (phase 4) is a thin HTTP client for a billing service that implements
  [`docs/billing-contract.md`](docs/billing-contract.md). The billing service is not part of this repo.

## Status

Phase 3: one provider (Anthropic) behind the `Provider` trait, a scriptable mock provider for
tests, streaming, full usage, logging without prompts, `NoopMeter`.

Not there yet: tool calling (answered with 400), images, other providers, model routing by tier,
fallback between providers, rate limits, real accounts and JWT (a static service token guards the
API for now).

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
| `ROUTER_SERVICE_TOKENS` | none | Bearer tokens that may call `/v1`. The router refuses to start with none unless `ROUTER_INSECURE_NO_AUTH=1` |
| `ANTHROPIC_API_KEY` | none | Provider key. Without it only requests that bring their own key work |
| `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` | |
| `ROUTER_ENABLE_MOCK` | off | Serve `mock-*` models |
| `ROUTER_MAX_BODY_BYTES` | 2 MiB | Largest request body |
| `ROUTER_DEFAULT_MAX_TOKENS` | 4096 | Used when the request has no `max_tokens` |
| `ROUTER_MAX_OUTPUT_TOKENS` | 32000 | Larger `max_tokens` is a 400 |
| `ROUTER_MAX_STREAM_SECS` | 600 | A stream running longer is cut |
| `ROUTER_KEEPALIVE_SECS` | 15 | SSE keepalive comment interval |
| `ROUTER_CONFIRM_THRESHOLD_PCT` | 25 | See "Expensive requests" |

## Who is asking

Every request carries who pays and who caused it, so a multi tenant setup later only changes who
signs the token, not the API shape:

| Header | Meaning |
|---|---|
| `x-graphrt-team: ws_...` | Charge the team wallet. Needs `x-graphrt-actor` |
| `x-graphrt-actor: <account id>` | The member that caused the request |
| `x-graphrt-user: <account id>` | Charge the personal wallet of this user (the user is the actor) |
| `x-graphrt-run-id` | Optional, groups the steps of one agent run |
| `x-graphrt-provider-key` | Bring your own provider key. The request is **not charged** and needs no owner. The key is used for this call only and never logged |
| `x-graphrt-confirm: true` | Go ahead with an expensive request (below) |
| `idempotency-key` | Optional. The router uses it as the request id, so a retry reuses the same billing keys. Otherwise a fresh id is made. Returned as `x-request-id` |

With `NoopMeter` no owner is needed. With a charging meter a request without an owner is a 400.

## Responses

Normal OpenAI chat completion bodies. `usage` has `prompt_tokens`, `completion_tokens`,
`total_tokens`, `prompt_tokens_details.cached_tokens`,
`completion_tokens_details.reasoning_tokens`, plus `cache_write_tokens`. `prompt_tokens` includes
cache reads and writes, like OpenAI. Anthropic does not report thinking tokens separately (they
are inside `output_tokens`), so `reasoning_tokens` is 0 for it.

When a meter is charging, the response has `x-graphrt-balance`: the balance in micro credits
(1 credit = 1,000,000 micro). For a normal response it is the balance after the charge. A stream
sends headers first, so there it is the balance the request started with, and the final usage chunk
(when `stream_options.include_usage` is set) carries `x_graphrt.balance_micro` after the charge.

Errors use the OpenAI envelope `{"error": {"message", "type", "code", ...}}`.

| Status | `code` | When |
|---|---|---|
| 401 | `invalid_token` | Missing or wrong router token |
| 400 | `owner_required`, `actor_required`, `ambiguous_owner`, `invalid_body`, `invalid_messages`, `unsupported_feature`, `max_tokens_too_large`, ... | Bad request |
| 402 | `insufficient_credit` | Not enough credit. Has `resumable: true` (top up, then send the same step again), `requested_micro`, `available_micro` |
| 402 | `trial_hold_limit_exceeded` | Too big for the free credit. `resumable: false`, `limit_micro` |
| 402 | `confirm_required` | Expensive request, see below. `estimate_micro`, `balance_micro` |
| 404 | `model_not_found` / `model_not_available` | Unknown model, or no price for it |
| 429 | `provider_rate_limited` | With `Retry-After` |
| 502 | `provider_unavailable`, `provider_auth_failed`, `provider_protocol_error`, `billing_error` | Upstream trouble |
| 503 | `billing_unavailable` | The meter cannot be reached. Requests with credit stop (fail closed). A request with its own key is not affected |

### Expensive requests

When a request would hold more than `ROUTER_CONFIRM_THRESHOLD_PCT` percent of the balance (25 by
default), the router releases the hold and answers 402 `confirm_required` with the estimate. The
client shows it and sends the same request again with `x-graphrt-confirm: true`. Setting the
threshold to 100 switches this off.

## How a charged request settles

1. Reserve with the meter (worst case: estimated input plus `max_tokens`). Refused means no provider call.
2. Call the provider.
3. The provider fails before any token: release. Done: commit the provider's usage.
4. A stream that breaks after tokens went out: commit what is known. The router's own count of
   delivered text is the floor for output, and the commit is marked as estimated.
5. The client hangs up: the provider call is cancelled at once and the known usage is committed.
6. A hold nobody settles (router crash) expires in the billing service.

## Logs

One line per request, metadata only: request id, owner and actor ids, provider, model, token
counts, latency, outcome, error code. No message text, no answer text, no keys. The request types
print sizes only in `Debug`, and a test captures all log output at TRACE level while real
requests (with canary text in the prompt, the answer, an error and the key) run through, and
fails if any canary shows up.

## Layout

- `src/provider/`: `Provider` trait, Anthropic adapter, SSE decoder, mock provider.
- `src/meter/`: `Meter` trait, `NoopMeter`.
- `src/app.rs`: routes, token check, the request flow.
- `docs/`: API contracts (OpenAPI) for the router and for a billing service.

## Develop

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
```

No test calls a real provider or a paid model.

## License

Apache-2.0, see [LICENSE](LICENSE).
