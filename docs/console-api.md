# Console API

What the Graphrt console (a browser app) calls on the router. The caller is a signed in person,
shown to the sign in service like any account token. A service token or an API key is refused
(`401 invalid_token`): a leaked key must not be able to make more keys.

| Call | What |
|---|---|
| `GET /v1/wallet` | Balance and trial status (also works with an API key) |
| `POST /v1/keys` `{label}` | Make a key. `201` with `key` shown once |
| `GET /v1/keys` | The keys of the account, no secrets |
| `DELETE /v1/keys/{id}` | Revoke. `204` |
| `GET /v1/usage?before=&limit=` | Requests of the personal wallet, newest first. `next_before` continues |
| `POST /v1/trial/claim` `{device_id}` | Claim the trial credit. Needs `Idempotency-Key`. Billing decides |
| `POST /v1/topups`, `GET /v1/topups/{id}` | See [`billing-contract.md`](billing-contract.md) |

The trial claim passes the person's own token to billing (it needs the verified email) and the client
address in `x-client-ip`. Set `BILLING_CLIENT_IP_HEADER=x-client-ip` on billing, or every claim looks
like it comes from the router.

## API keys on model calls

`Authorization: Bearer grt_...` works on `/v1/chat/completions` and `/v1/wallet`. The key is the
personal wallet of its account. It cannot use a team wallet (`x-graphrt-team` answers 404), manage
keys, top up or claim the trial.

## CORS

`ROUTER_CORS_ORIGINS` is a comma separated list of exact origins, for example
`https://console.graphrt.com`. Those origins get `Access-Control-Allow-*` headers and a preflight
answer. Any other origin gets none. Empty (the default) means no CORS headers at all.
Tokens travel in the `Authorization` header, not in cookies.
