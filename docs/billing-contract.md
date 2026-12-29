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
- `403 wallet_frozen`, `400`, `409 idempotency_conflict`. A frozen wallet is refused for a new hold only: commit and release still work on a hold that was open when it froze.

### `POST /v1/holds/{id}/commit`

Body: `primary: {provider, model, tokens: {input, output, cache_read, cache_write, reasoning}}`,
optional `auxiliary` lines, `route_tier`, `outcome`, `price_book_version`.

`outcome` is `ok`, `partial` (the provider broke off after tokens were delivered) or
`client_disconnected`. The router appends `+estimated` when the token counts are its own estimate
and not the provider's report.

Answer `200`: `{hold_id, wallet_id, charged_micro, collected_micro, shortfall_micro,
released_micro, available_micro}`, and after a fallback `priced_provider` and `priced_model`
(optional to read). The router uses `charged_micro` to count a run's spending. A hold past its TTL can still be committed until the billing
service sweeps it; a swept hold answers `409 hold_not_open`, and the router logs it (the provider
already answered; this is the accepted risk of a hold that expired before the stream ended).

### Routed requests

A request routed by tier (`docs/routing.md`) uses the same three calls:

- `estimate.model` is the model that was chosen, and `route_tier` on the commit says which tier.
- The hosted scorer (Jev) is **never** part of the commit and never charged: what routing costs is
  carried by Graphrt. The router records it in its own log (`event=helper_cost_absorbed`, see
  `docs/jev-privacy.md`). Older routers sent it as an `auxiliary` line; a billing service must not
  charge such a line and must not refuse a commit because of it.
- When a cheap answer fails the simple check and is redone one tier up, the second attempt is a
  separate hold with the request id `<request_id>:esc` (keys `hold:<id>:esc`, `commit:<id>:esc`).
  The first hold is committed for what the cheap attempt used.
- A hold may carry `run_id` (the client's `x-graphrt-run-id`). Billing only records it; the
  router decides what a run is confirmed for (`docs/errors.md`, "Confirming once per run").

### Which product a request came from (`source`)

A hold carries `source`, so the operator can see usage per product:

| `source` | The caller |
|---|---|
| `studio` | A service token (a Studio server) |
| `desktop` | A person's sign in without a browser `Origin` header (the Desktop app) |
| `api_key` | A `grt_` API key |
| `console` | A person's sign in from a browser (an `Origin` header): the web console |
| `claude_code` | `POST /v1/messages` (Claude Code), whatever the token. Billing migration 0017 |

It is optional in the contract: a billing that does not know it ignores it, and a router that
does not send it is still served (the usage record has no source). Billing refuses a value
outside the list with a `400`. A commit may carry `source` too; billing keeps the hold's when both
have one. The BYOK usage report carries it the same way.

### Which API key a request came with (`api_key_id`)

A request with a `grt_` key carries the key's id (`key_id` of `keys/verify`) as `api_key_id` on the
hold and on the BYOK usage report, so billing keeps usage per key and enforces the daily, weekly and
monthly limits the owner set on it (billing's `docs/api-key-limits.md`). Optional: a billing that does
not know it ignores it. A refused hold is `429`:

| `code` | `reason` | The router answers |
|---|---|---|
| `key_limit_exceeded` | `used_up`, `too_large` | `429 billing_error`, `x-should-retry: false`, `Retry-After` until the reset |
| `key_limit_held` | `held` | `429 rate_limit_error`, `Retry-After: 5`, no `x-should-retry` |

`keys/verify` carries `limit_reached` when a limit of the key is used up; the router then stops the
key's requests that hold nothing (on the caller's own provider key) before any provider is called.
`PUT /v1/service/keys/{id}/limits` `{account_id, team_id?, daily_micro, weekly_micro, monthly_micro}`
sets them (for a team only its owner, checked by billing from `x-graphrt-proof`).

### Fallback between providers

When the first provider of a tier is down and a backup answers, the commit still names the
tier's own model as `primary` (the one the hold was made for) with the token counts the backup
reported, and adds `served_by: {provider, model}` with who really answered.

**The user pays the cheaper of the two.** Billing prices `primary` and `served_by` with the real
tokens and charges the lower amount (a tie keeps `primary`). A cheaper backup is therefore passed
on to the user; a dearer one costs the user nothing extra, the difference is ours. The hold is made
for the tier's model, so it is still an upper bound: the charge never goes past it. The commit
answer carries `priced_provider` and `priced_model`, the model the charge was priced as; the
router shows it to the client as `priced_model` (see `docs/routing.md`). A billing service that
does not know `served_by` just prices `primary`, which is the old behaviour.

### `POST /v1/holds/{id}/release`

For a provider failure before any token. `200 {hold_id, status}`, repeatable.

## What the router does when billing misbehaves

| Billing says | Router does |
|---|---|
| unreachable, timeout, 5xx on hold | 503 `billing_unavailable`, no provider call (fail closed) |
| 5xx or timeout on commit or release | retries a few times with backoff (the key makes it safe), then keeps trying in the background for minutes with the same key, then logs `commit_failed` and releases the hold |
| 409 `hold_not_open` on commit | logs `hold_closed`, the answer is still delivered |
| 402 on hold | 402 to the client with the same fields |

## Top ups (optional)

A billing service that sells credit also answers two calls for the router's `POST /v1/topups` and
`GET /v1/topups/{id}`. They carry the service token, because the router, not billing, confirmed the
account with the sign in service. The router never holds a payment key and never sees the payment gateway.

- `POST /v1/service/topups` with `Idempotency-Key`. Body: `account_id` (the verified account), `wallet`
  (`personal` or `team`), for a team `team_id` and `team_role` (the role of the account in it, as the sign in
  service said; only `owner` may), `amount_idr`, optional `channel_code`. The same key returns the same top up
  and never a second payment; the same key with another body is `409 idempotency_conflict`.
  - `201`: `{topup_id, status, amount_idr, fee_idr, total_idr, expires_at, payment_url, channel_code, actions,
    account_id, owner_kind, owner_ref}`. Without `channel_code` the payer gets one hosted page
    (`payment_url`), without a fixed fee. With one, `actions` say how to pay, `fee_idr` may be a fixed fee, and
    `payment_url` is the `WEB_URL` action when there is one. `channel_code` is `PAYMENT_SESSION` for the hosted page.
    A billing with BorderPay (0.1.16) adds `customer_paid_idr`, `gateway_fee_idr`, `fee_borne_by` (`customer`
    or `merchant`), `payment_method` (`qris`, `va`, `ewallet`), all `null` until paid, and `test_mode` (a test
    key: never credited). The router passes them on as they are, `null` and `false` from a billing without them.
  - `400` (`amount_too_small`, `amount_out_of_range`, `unsupported_channel`, `invalid_request`, ...),
    `400 too_many_open_topups` with `open_topups` in `error` (the account's own unpaid pages: `topup_id`,
    `amount_idr`, `expires_at`, `payment_url`), `403 forbidden_role`, `404 team_not_found`,
    `429 rate_limited` or `429 topup_rate_limited` (pages asked for too fast) with `Retry-After`,
    `502 payment_gateway_rejected`, `503 payment_gateway_unavailable`,
    **`503 payments_not_configured`** when billing has no payment gateway (it is not retried by the router).
- `GET /v1/service/topups/{id}`: the same body. Billing asks the gateway while it is pending. It says whose it
  is (`account_id`, `owner_kind`, `owner_ref`) and the router decides who may look.
  `404 topup_not_found`, `503 payments_not_configured`.

A router with no billing, or with a billing that has no top up, answers `503 payments_not_configured` itself.

## API keys and usage (optional)

The hosted router lets a signed in person make API keys and read what they used. Billing owns both,
the router keeps no state. All calls carry the service token, because the router, not billing,
confirmed the account with the sign in service.

- `POST /v1/service/keys` `{account_id, label}`: `201 {id, account_id, label, prefix, created_at,
  revoked_at, key}`. `key` is the secret (`grt_` and 64 hex characters) and is shown **once**; billing
  keeps its SHA-256. At most 10 active keys per account (`400`).
- `GET /v1/service/keys?account_id=`: `{keys: [...]}` without secrets, newest first, revoked ones included.
- `DELETE /v1/service/keys/{id}?account_id=`: `204`, or `404 key_not_found` when the account has no such key.
  Repeating it is fine.
- `POST /v1/service/keys/verify` `{key}`: `200 {account_id, key_id}`, or `404 invalid_key` for an unknown or
  revoked key. The router remembers an answer for 15 seconds (5 for a refusal), so a revoked key stops
  working within 15 seconds, at once on the router that handled the revoke.
- **Keys of a team.** The three calls above take `team_id` (`ws_...`, in the body of the `POST`, in the query of
  the others) and are then about the keys of that team wallet. The router sends the person's own sign in token
  in `X-Graphrt-Proof` and billing checks the role with the sign in service itself: an operator or the owner
  makes and revokes (`403 forbidden_role` for a viewer), every member reads the list, and somebody outside the
  team gets `404 team_not_found`. A team key has `account_id: "team:<ws id>"` and `created_by` (the member who
  made it); the limit of 10 active keys is per team. `verify` of a team key answers
  `{account_id: "team:<ws id>", key_id, team_id, created_by}`: the router charges the team wallet
  (`owner_kind: team`) with `created_by` as the actor, and shows the key itself as the proof of
  `byok/resolve` for that team. A key stays good until an operator or the owner revokes it, also after the
  member who made it left the team. A personal key has no `team_id` and no `created_by`, as before.
- `GET /v1/service/usage?account_id=&before=&limit=`: `{usage: [...], next_before}` for the personal wallet,
  newest first, `limit` 1 to 200. A row has the request id, provider, model, `route_tier`, the five token
  counts, `charged_micro`, `collected_micro`, `outcome` and `created_at`. It never carries what the request
  cost the operator.

A router with no billing, or a billing without these calls, answers the console endpoints with
`503 console_not_configured` and treats every `grt_` token as invalid.

## Bring your own key (optional)

A billing service that stores provider keys answers these calls (service token). The router never keeps a key.

- `PUT /v1/service/byok/keys` `{account_id, provider, label, api_key, endpoint?, workspace_id?}`: `200 {provider, label, last4,
  endpoint, workspace_id, updated_at}`. Stored encrypted. `GET /v1/service/byok/keys?account_id=` lists them the same way,
  `DELETE /v1/service/byok/keys/{provider}?account_id=` removes one (`204`, `404 key_not_found`).
- `GET` and `PUT /v1/service/byok/settings` `{account_id, mode, pool}`: `mode` is `credit` or `byok`, `pool` is
  models per tier (`lite`, `standard`, `pro`). `byok` needs a stored key and one model.
- `POST /v1/service/byok/resolve` `{account_id}`: `{mode, pool, keys: [{provider, api_key, endpoint, workspace_id}],
  route_fee_micro, can_pay_route}`. `keys` carries plaintext and is filled only in `byok` mode. `route_fee_micro`
  is what the next request would pay (0 inside a free allowance), `can_pay_route` false when the wallet cannot
  cover it. The router remembers the answer for 15 seconds. The call must carry `X-Graphrt-Proof: <the credential the
  end user presented>` (collab access token or `grt_` key): billing checks it belongs to `account_id` and answers 403
  `proof_required` or `proof_mismatch` otherwise, so the service token alone cannot read stored keys.
- `POST /v1/service/byok/usage` with `Idempotency-Key` (`byok:<request_id>`): `{account_id, request_id, provider,
  model, route_tier, tokens_in, tokens_out, tokens_cache_read, tokens_cache_write, tokens_reasoning, outcome, source,
  api_key_id, run_id}`, sent after an answered request. `run_id` is the request's `x-graphrt-run-id` (null without one),
  kept on the usage record like the `run_id` of a hold (billing 0.1.10; an older billing ignores it). Billing records it and charges the route fee, `{fee_micro, collected_micro,
  free_requests_left}`. It never refuses an answered request. The router sends token counts, never amounts.
- `GET /v1/service/usage/summary?account_id=&days=`: `{days, models, today, month, free_requests_left, route_fee_micro, free_requests_per_month}` for the
  console dashboard. Rows of `GET /v1/service/usage` carry `byok`.

**Team wallets.** Every call above takes an optional `team_id` (`ws_...`) next to `account_id` (the member). Rows,
ciphertext (AAD `team:<id>` plus provider), mode, pool, free allowance and route fee are then those of the team
wallet; `usage` records the member as actor and sets `context_team_id`. The calls that read or change a team
(`keys`, `settings`, `usage/summary`) need the person's own collab token in `x-graphrt-proof`: billing asks collab
for the role itself. Owner: everything. Operator: `resolve`, `usage/summary`, reads. Viewer: reads only (`keys`,
`settings`). Anybody else `404 team_not_found`; too low a role `403 forbidden_role` (audited as `denied`). `resolve`
for a team is proven by the team's service token (`BILLING_TEAM_TOKENS`), by an API key of that team made by the
member in `account_id`, or by that member's own token when they are an operator or owner. A personal `grt_` key is
no proof for a team. `usage/summary` of a team adds `members` (what each actor used this month).

A billing without the master key answers `503 not_configured`; the router then says `503 byok_not_configured`
for the console calls and treats every account as `credit`.
