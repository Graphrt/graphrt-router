# Billing contract

The router asks a billing service about credit through three calls: reserve (a *hold*), commit and
release. The router never sees a price. It sends token counts, billing answers with amounts.
Anyone can run their own meter by implementing this contract, or run the router with no meter at all.

The machine readable version is [`billing-contract.openapi.yaml`](billing-contract.openapi.yaml).

## Auth and keys

- Every `/v1` call carries `Authorization: Bearer <service token>` (a static token for now).
- Every write carries `Idempotency-Key`. The router derives them from the request id:
  `hold:<request_id>`, `commit:<request_id>`, `release:<request_id>`. The same key with the same
  body returns the first answer, so every call may be retried.

## Who pays

Every hold names the wallet owner and the member that caused the request, so a multi tenant
server only changes who signs the token:

| Field | Team request | Personal request |
|---|---|---|
| `owner_kind` | `team` | `user` |
| `owner_ref` | team workspace id (`ws_...`) | account id |
| `actor_account_id` | required, the member | the owner (default) |
| `context_team_id` | the team (must equal `owner_ref`) | absent |

A team hold without an actor is a 400 `actor_required`. A `context_team_id` that differs from the
wallet team is a 400 `team_mismatch`.

## Calls

### `POST /v1/holds`

Body: owner fields above, `request_id`, optional `run_id`, optional `ttl_seconds`, and the worst
case of the request: `estimate: {provider, model, input_tokens, max_output_tokens}`.

- `201`: `{hold_id, wallet_id, held_micro, expires_at, price_book_version, available_micro}`.
  `available_micro` is what the wallet can spend right after the hold, so the balance the request
  started with is `available_micro + held_micro`.
- `402 insufficient_credit`: `{requested_micro, available_micro, resumable: true}`.
- `402 trial_hold_limit_exceeded`: `{requested_micro, limit_micro, resumable: false}`.
- `422 model_not_priced`: nothing is sold without a price.
- `403 wallet_frozen`, `400`, `409 idempotency_conflict`.

### `POST /v1/holds/{id}/commit`

Body: `primary: {provider, model, tokens: {input, output, cache_read, cache_write, reasoning}}`,
optional `auxiliary` lines, `route_tier`, `outcome`, `price_book_version`.

`outcome` is `ok`, `partial` (the provider broke off after tokens were delivered) or
`client_disconnected`. The router appends `+estimated` when the token counts are its own estimate
and not the provider's report.

Answer `200`: `{hold_id, wallet_id, charged_micro, collected_micro, shortfall_micro,
released_micro, available_micro}`. A hold past its TTL can still be committed until the billing
service sweeps it; a swept hold answers `409 hold_not_open`, and the router logs it (the provider
already answered; this is the accepted risk of a hold that expired before the stream ended).

### Routed requests

A request routed by tier (`docs/routing.md`) uses the same three calls:

- `estimate.model` is the model that was chosen, and `route_tier` on the commit says which tier.
- The hosted scorer (Jev) is sent as an `auxiliary` line: `provider: typesafe`, `model` as Jev
  reports it, `tokens.input` as Jev reports it. If billing answers `422 model_not_priced`, the
  router commits again without the line under the key `commit:<request_id>:noaux`, and the
  Jev cost is not charged.
- When a cheap answer fails the simple check and is redone one tier up, the second attempt is a
  separate hold with the request id `<request_id>:esc` (keys `hold:<id>:esc`, `commit:<id>:esc`).
  The first hold is committed for what the cheap attempt used.

### Fallback between providers

When the first provider of a tier is down and a backup answers, the commit is **priced as the
tier's own model**: `primary.provider` and `primary.model` are the first model of the tier (the
one the hold was made for), with the token counts the backup reported. The user pays the same
whoever served the request, and the hold is an upper bound by construction. The commit adds
`served_by: {provider, model}` with who really answered, so the real cost can be reported; a
billing service that does not know the field can ignore it.

### `POST /v1/holds/{id}/release`

For a provider failure before any token. `200 {hold_id, status}`, repeatable.

## What the router does when billing misbehaves

| Billing says | Router does |
|---|---|
| unreachable, timeout, 5xx on hold | 503 `billing_unavailable`, no provider call (fail closed) |
| 5xx or timeout on commit or release | retries a few times with backoff (the key makes it safe), then logs and leaves the hold to expire |
| 409 `hold_not_open` on commit | logs `hold_closed`, the answer is still delivered |
| 402 on hold | 402 to the client with the same fields |
