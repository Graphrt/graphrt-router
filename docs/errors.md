# Errors: the code words

Every error has `error.code`, and **`error.message` starts with the same word followed by `: `**:

```json
{"error": {"code": "insufficient_credit", "type": "billing_error",
           "message": "insufficient_credit: not enough credit for this request", "resumable": true}}
```

A client that only gets the message text (a library that turns the error into a string, an error inside
a stream) can read the word before the first `: ` and does not have to match prose. The code words
below are a stable contract: a word is never reused for another meaning, new words may be added, the
prose after the word may change. Errors inside a stream have the same shape (`data: {"error": ...}`).

## Credit

| Code word | Status | Meaning | Extra fields |
|---|---|---|---|
| `insufficient_credit` | 402 | Not enough credit for this request | `requested_micro`, `available_micro`, `resumable` (true: top up and send the same step again) |
| `trial_hold_limit_exceeded` | 402 | Bigger than the per request limit of the free credit (12.000 credits). Topping up lifts it | `requested_micro`, `limit_micro`, `resumable: false` |
| `member_cap_exceeded` | 402 | The team owner's monthly limit for this member is reached | `requested_micro`, `used_micro`, `cap_micro`, `resumable: false` |
| `key_limit_exceeded` | 429 | A daily, weekly or monthly limit the owner set on this API key is used up, or this request may cost more than what is left of it (`reason`: `used_up`, `too_large`). Type `billing_error`, `x-should-retry: false` and `Retry-After` until the period resets (00.00 WIB; a week starts on Monday, a month on the 1st): asking again sooner cannot pass. A lower `max_tokens` may fit a `too_large` | `period`, `reason`, `requested_micro`, `used_micro` (charged in the period), `held_micro`, `limit_micro`, `available_micro`, `resets_at`, `resumable: false` |
| `key_limit_held` | 429 | This request fits what is left of the key's limit, but requests of the key still running hold that room for now. Type `rate_limit_error`, `Retry-After: 5`, no `x-should-retry`: retrying is right | as `key_limit_exceeded` |
| `confirm_required` | 402 | The request is a large part of the balance. Send the same request again with `x-graphrt-confirm: <confirm_token>` | `estimate_micro`, `balance_micro`, `estimate_credits_max`, `estimate_idr_max`, `balance_credits`, `balance_idr` (whole credits and rupiah, 1 credit = Rp 1: the hold rounded up, the balance rounded down; the hold is the worst case, a call usually costs less; no lower figure yet), `threshold_pct`, `confirm_token`, `confirm_expires_in_secs`, `confirm_rejected` (why a token you sent was refused: `invalid`, `expired`, `not_for_this_request`, `already_used`), `run_confirm` (true: the request named a run, so confirming covers the rest of the run), `run_confirm_ended` (why the confirmation of the run no longer covers this call: `exhausted`, `expired`) |
| `wallet_frozen` | 403 | The wallet is frozen (for example a deleted team) | |
| `model_not_available` | 404 | The model has no price, so it is not sold | |
| `billing_unavailable` | 503 | The credit service cannot be reached or did not answer in time. Requests with credit stop and no provider is called. Requests with a provider key stored in the console, and all requests with a `grt_` key, stop too, at the latest after about 15 seconds, because the router asks billing about them. Only a request that sends its key in `x-graphrt-provider-key`, names a model and signs in with another kind of token goes on. Try again in a moment | |
| `billing_error` | 502 | The credit service answered something the router cannot act on | |

## Who you are

| Code word | Status | Meaning |
|---|---|---|
| `invalid_token` | 401 | Missing, wrong, expired or too long lived token |
| `invalid_api_key` | 401 | The Graphrt API key (`grt_...`) does not exist or was revoked. Make a new one in the console |
| `identity_unavailable` | 503 | The sign in service could not confirm the account token. Try again |
| `owner_mismatch` | 403 | An account asked to spend another account's credit |
| `viewer_cannot_call_models` | 403 | A viewer of a team cannot use its credit |
| `team_required` | 403 | A service token bound to a team (`team:<ws_id>=...`) sent no `x-graphrt-team` |
| `team_mismatch` | 403 | A team-bound service token named another team |
| `token_bound_to_team` | 403 | A team-bound service token named a user (`x-graphrt-user`), a personal wallet |
| `team_not_found` | 404 | The account is not a member of that team (or it does not exist) |
| `rate_limit_exceeded` | 429 | Too many requests, with `Retry-After` |
| `invalid_provider_key` | 401 | The provider refused the key sent in `x-graphrt-provider-key` |
| `provider_key_misconfigured` | 400 | The provider says the key you sent (or stored) is not set up for the call (Anthropic: a workspace the key does not belong to). Only with your own key: when it is the router's key, another key or the next provider is tried |
| `provider_key_out_of_credit` | 402 | The provider says the account of the key you sent (or stored) has no credit or billing left. Only with your own key: when it is the router's account, the next provider is tried |

## The request

| Code word | Status | Meaning |
|---|---|---|
| `invalid_body`, `invalid_messages`, `invalid_max_tokens`, `max_tokens_too_large`, `request_too_large` | 400, 413 | The body is not valid |
| `invalid_owner`, `owner_required` (400, see top up), `actor_required`, `ambiguous_owner`, `ambiguous_team` | 400 | The owner headers are missing, wrong or contradict each other |
| `unsupported_parameter` | 400 | A field the router cannot honour and that would change the answer (`presence_penalty`, `frequency_penalty`, `logprobs`, `logit_bias`, ...), or one it does not know. The message names them. Off values (`presence_penalty: 0`, `logprobs: false`, `seed: null`) and `user`, `metadata`, `store` are accepted |
| `invalid_response_format` | 400 | `response_format` is not `text`, `json_object` or `json_schema` with a name and a schema |
| `unsupported_feature`, `unsupported_content`, `unsupported_role` | 400 | Something the router does not serve (the legacy `functions` field, content parts other than `text` and `image_url`, a picture outside a user message, other roles) |
| `invalid_image`, `unsupported_image_type`, `image_too_large`, `too_many_images` | 400 | A picture the router refuses (see `images.md`): not a picture, bad base64, bytes of another type than the data URL says, an address that is not a public `https` host name, a bad `detail`; a type other than png, jpeg, gif, webp; over 5 MiB; over 10 in a request |
| `model_byok_only` | 400 | The model is one of an OpenAI compatible vendor (DeepSeek, Qwen, Moonshot, Zhipu, MiniMax) the router holds no key for. It is served with your own key: stored in the console, or sent in `x-graphrt-provider-key`. Nothing was held ([china-models.md](china-models.md)) |
| `model_no_vision` | 400 | The request has pictures and the model cannot read them (or, for Gemini, cannot take an address). No provider was called and nothing was held. `graphrt-auto` gives this only when no model of any tier can |
| `routing_needs_credit` | 400 | The routed model cannot be used with your own provider key |
| `invalid_tools`, `invalid_tool_choice`, `invalid_tool_calls`, `invalid_tool_message` | 400 | Tool calling input is wrong (see `tools.md`) |
| `model_not_found` | 404 | No such model on this router. The request log line says `model: "not_served"`: the name that was sent is free text and is not logged |
| `model_not_in_pool` | 404 | The account is in BYOK mode and the model is not in its list, or its provider has no key |
| `byok_no_model` | 400 | BYOK mode and none of the chosen models has a key |
| `byok_key_missing` | 400 | Switching to BYOK with a model whose provider has no stored key |
| `invalid_pool`, `invalid_mode`, `unknown_provider`, `invalid_provider_key`, `invalid_endpoint` | 400 | A BYOK setting that is not valid (`invalid_provider_key` is also 401 from a call: the provider refused the stored key) |
| `byok_not_configured` | 503 | This router or its billing has no stored keys |
| `team_keys_not_available` | 503 | The billing behind this router does not know API keys of a team yet |
| `provider_rejected` | 400 | The provider refused the request as invalid. It is not sent to another provider, unless one had already failed |
| `unsupported_tool_choice` | 400 | The request forces a tool (`tool_choice` `required` or a named function) and names a model that refuses that, such as Claude Sonnet 5.5. The model is not called and not swapped. Send `tool_choice` `auto` and ask for the tool in the prompt, or name a model that takes it. With `graphrt-auto` it means no model of any tier takes it (see `tools.md`) |
| `invalid_label`, `invalid_query`, `invalid_device_id`, `invalid_workspace`, `invalid_estimate_request`, `invalid_savings_request` | 400 | A value of a console, estimate or savings call is not valid. The message says which |
| `request_refused` | as billing answered | Billing refused a console call. `reason` has billing's own word |

## Claude Code (`/v1/messages`)

Errors on `POST /v1/messages` come in Anthropic's shape, `{"type": "error", "error": {"type", "code",
"message", ...}, "request_id"}`, with the same code words and fields as above. A `billing_error` carries
`x-should-retry: false`. Anthropic's own errors are passed on as Anthropic sent them. See
[claude-code.md](claude-code.md).

| Code word | Status | Meaning |
|---|---|---|
| `messages_credit_not_enabled` | 403 | The wallet is in credit mode and not allowed to pay `/v1/messages` with credit (`ROUTER_MESSAGES_CREDIT_ALLOW`). Use your own Anthropic key (BYOK) |
| `byok_key_missing` | 400 | Also: the wallet is in BYOK mode and has no Anthropic key. Never charged credit in its place |
| `anthropic_credential_refused` | 401 | An Anthropic API key or a claude.ai login was sent as the router token. It is not passed on to anybody |
| `unsupported_parameter` | 400 | Also: on credit, `speed` other than `standard`, `inference_geo` other than `global`, or `container` (billing cannot charge them yet) |
| `unsupported_tool` | 400 | On credit, a server tool billed per use (`web_search_*`, `code_execution_*`, `advisor_*`). The message names it after `Input tag` |
| `invalid_model`, `invalid_max_tokens` | 400 | No model, or (on credit) no positive `max_tokens` |
| `model_not_found` | 404 | Also: a model that is not a Claude model |
| `count_tokens_not_available` | 404 | `POST /v1/messages/count_tokens` is not served yet |

## Top up

`POST /v1/topups` and `GET /v1/topups/{id}`. The words that are not new keep their meaning: `invalid_token`
(401, also for a service token, which names no account), `team_not_found` (404, not a member of that team),
`rate_limit_exceeded` (429), `ambiguous_team` (400), `invalid_body` (400), `identity_unavailable` (503),
`billing_unavailable` (503), `billing_error` (502).

| Code word | Status | Meaning | Extra fields |
|---|---|---|---|
| `invalid_request` | 400 | A rule about the top up: below the minimum of Rp 50.000, an amount that is not positive, a missing `team_id` or `Idempotency-Key`, a bad `channel_code` | `reason` when billing refused it (`amount_too_small`, `amount_out_of_range`, `unsupported_channel`, ...) |
| `owner_required` | 403 | Only the owner of a team may top up its wallet (the account is an operator or a viewer there). The same word with status 400 means the owner headers of a model call are missing: tell them apart by the status | |
| `idempotency_conflict` | 409 | The `Idempotency-Key` was already used for another request | |
| `topup_not_found` | 404 | No such top up, or it belongs to someone else | |
| `payments_not_configured` | 503 | Billing has no payment gateway set up, so nobody can top up yet | |
| `payment_gateway_unavailable` | 503 | The payment gateway is busy, with `Retry-After`. Send the same request again with the same key | |
| `payment_gateway_rejected` | 502 | The payment gateway refused to create the payment | |

`rate_limit_exceeded` is the word for a 429 here too (a top up asked too often). `invalid_request` is the
word of the top up endpoints only; the model calls keep their more specific words for a bad body.

## The providers

| Code word | Status | Meaning |
|---|---|---|
| `provider_rate_limited` | 429 | The provider is rate limiting |
| `provider_unavailable` | 502, 503 | The provider failed (503 with `Retry-After` when it is paused after repeated failures) |
| `provider_auth_failed`, `provider_not_configured`, `provider_protocol_error` | 502, 503 | The router could not use the provider |
| `stream_timeout`, `stream_truncated` | 504, 502 | A stream ran too long or ended early (sent as an error event) |
| `pricing_unavailable` | 503 | This router has no routing configuration, so it has no prices to estimate with |
| `internal_error` | 500 | A bug on our side |

## When a stream breaks halfway: what you pay

Short version: **you pay for the part of the answer that was delivered, and nothing for the rest.**

- If the provider fails **before the first token**, nothing is charged and the request is released. You can send it again.
- If the stream breaks **after** the first token (`stream_truncated`, `stream_timeout`, or a provider error in the middle),
  the part you already received is charged at the normal price. The router does not retry on another provider
  at that point, because that would repeat text you already have. The rest of the hold is released.
- If **you** close the connection, the same applies: what was produced up to then is charged.
- If the provider did not report its usage for a broken stream, the router counts the delivered text itself. The
  usage record then ends in `+estimated` (for example `partial+estimated`).
- There is no automatic credit back for a broken stream. This is the policy during the closed beta and may be
  reviewed after it. If a broken answer cost you something that looks wrong, write to support with the
  `x-request-id` of the call.

## Confirming an expensive request

**The token is also at the end of `error.message`**, for clients that only keep the message text:

```
confirm_required: <prose> confirm_token=<token>
```

The token is whatever follows the last ` confirm_token=` (a space, the key, `=`) up to the end of the
message. It has no whitespace in it and nothing comes after it. This format is a stable contract, like the
code words; the prose before it may change. The same value is in the JSON field `error.confirm_token`,
which stays. No `confirm_token=` part means no token could be issued. Send the token as
`x-graphrt-confirm`. The other errors with numbers (`requested_micro`, `limit_micro` and so on) stay in
their JSON fields only; no client reads them from the message.

The 402 `confirm_required` has a `confirm_token`. Send the **same request** again with the header
`x-graphrt-confirm: <confirm_token>`. The token is bound to the wallet, to the actor (the member that
asked) and to the request (a fingerprint of the model, the messages, the tools and the limits), lives
`ROUTER_CONFIRM_TTL_SECS` (120) and works once. It is signed, so whoever relays it (a Studio server for its
web users) keeps nothing per token. A refused token gets a fresh 402 with a new token and the reason in
`confirm_rejected`. See `src/confirm.rs`. The old `x-graphrt-confirm: true` still works unless
`ROUTER_CONFIRM_REQUIRE_TOKEN=1`; with it any request is confirmed by anyone who sends the word, so turn it
off (require tokens) when the clients send the token. With several router tasks set the same
`ROUTER_CONFIRM_SECRET` (16+ characters) on all of them.

### Confirming once per run

An agent run makes many calls; asking at every one is noise. A client that names its run with
**`x-graphrt-run-id`** (any printable ASCII, up to 128 characters, the same on every call of the run)
confirms **once**:

1. The first expensive call gets the 402 `confirm_required` as above, with `run_confirm: true`.
2. The client sends it again with `x-graphrt-confirm: <confirm_token>` (nothing different from a
   per-call confirmation), and the run id on both.
3. The router accepts the token and opens an **allowance** for that run. The answer carries
   `x-graphrt-run-confirmed: <seconds left>`. The later calls of the same run are not asked while the
   allowance lasts, whatever the request, and they carry the same header.

The allowance is not a second token: it is what a valid token buys for the run, so it works the same
with `ROUTER_CONFIRM_REQUIRE_TOKEN` on or off (the bare `x-graphrt-confirm: true`, where it is still
accepted, confirms that one call and **never** opens an allowance). The limits:

- It is kept for `(wallet kind, wallet, actor, run id)`. Another member, another wallet or another
  run id finds nothing and is asked as usual; a run id cannot be borrowed.
- It lasts `ROUTER_CONFIRM_RUN_TTL_SECS` (1800) from the confirmation. It is not renewed.
- It has a total, `ROUTER_CONFIRM_RUN_CAP_PCT` (50) percent of the balance at the confirmation. The
  confirmed call counts, a covered call counts as its hold while it runs and as what it was charged
  once it settles (as its hold if billing does not say). A call starts while the run is under its
  total; the call that crosses the total is covered too, because a hold is a worst case that can be
  several times the real charge and a hold bigger than what is left must not end the run. So a run can go
  over its total by at most one call. The next call is asked again (`run_confirm_ended: exhausted`); so is
  one after the time is over (`expired`). Confirming again opens a new allowance.
- It does not lift any other limit: every call still has its own hold, and billing refuses a hold the
  balance cannot cover (`insufficient_credit`), so a run cannot take the balance below zero. The
  trial limit and the member cap apply as before.
- It lives in the memory of the router task that confirmed. A call that lands on another task is
  asked again, which is the safe direction. `ROUTER_CONFIRM_RUN_TTL_SECS=0` (or `..._CAP_PCT=0`)
  turns it off: every expensive call is confirmed on its own.

A client that does not send a run id behaves exactly as before.

### A smaller hold instead of a refusal

`insufficient_credit`, `trial_hold_limit_exceeded` and `key_limit_exceeded` (`too_large`) come from the hold, which is the worst case of the
request (all of `max_tokens` at the price of the model). A client that sends `x-graphrt-fit-output: balance`
(or a deployment with `ROUTER_FIT_OUTPUT_DEFAULT=1`; a client can send `none` to refuse it) is not refused
for that: the router asks billing for the same hold with a lower `max_tokens`, up to three more times,
using what the refusal says (`requested_micro` and what fits), and runs the request with the limit that was
held. It stays a refusal when no limit of at least `ROUTER_FIT_OUTPUT_MIN_TOKENS` (1024) fits. The answer
carries `x-graphrt-max-tokens`, `x-graphrt-max-tokens-asked`, `x-graphrt-max-tokens-limited-by` and
`x_graphrt.max_tokens`; `confirm_required` carries `max_tokens_granted` and `max_tokens_asked`. The answer
can end at the limit (`finish_reason: length`).

`seed` and `reasoning_effort` (`none`, `minimal`, `low`, `medium`, `high`; else 400 `invalid_reasoning_effort`) are accepted as hints. `seed` goes to OpenAI, Azure and Gemini. `reasoning_effort` is put in each provider's own words (table in [fallback.md](fallback.md), "Reasoning effort"); a model that has no such setting answers as it would without it.
