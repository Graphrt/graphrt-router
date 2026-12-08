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
| `GET /v1/usage/summary?days=` | Totals per day and per model, today and this month, the route fee and the free allowance left (the dashboard) |
| `GET /v1/byok` | BYOK: mode, model pool, stored provider keys (last 4 characters only) and the models on offer |
| `PUT /v1/byok/keys/{provider}` `{api_key, label?, endpoint?, workspace_id?}` | Store the key of `anthropic`, `openai`, `gemini` or `azure` (Azure also needs `endpoint`, an Anthropic key that is not scoped to one workspace needs `workspace_id`). The key is never returned |
| `DELETE /v1/byok/keys/{provider}` | Remove it for good. Removing the last key puts the account back in `credit` mode |
| `PUT /v1/byok/settings` `{mode, pool}` | `mode` is `credit` or `byok`. `pool` is `{"lite": [models], "standard": [...], "pro": [...]}` |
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

## Bring your own key (BYOK)

A person stores their own provider keys and chooses the models. Their API keys (`grt_`) and account
token then use those keys: the provider is paid by the person, no token credit is held or spent, and
Graphrt charges only the **route fee** (the routing, the Jev scoring, the fallback), decided by billing
(`BILLING_BYOK_ROUTE_FEE_CREDITS`, `BILLING_BYOK_FREE_REQUESTS`, both 0 until the owner sets them).

- Only a signed in person manages keys, models and mode. A service token or an API key is `401`, so a leaked
  `grt_` key cannot read or replace the provider keys. The keys live encrypted in billing; the router asks
  for them with the service token, keeps them in memory for 15 seconds at most and never logs them.
- `mode: "byok"` needs a key for the provider of every model in the pool (`400 byok_key_missing`).
- **Pool.** Models come from the routing config (`GET /v1/byok` lists them as `catalog`), and an Azure
  deployment of the person's own resource as `azure/<deployment>`. The order is the order they are tried.
- **Which model answers.** `graphrt-auto`: the scorer picks the tier as usual, then the first model of the
  person's list for that tier that has a key; a model that fails passes the request to the next one of the
  list. A tier with no usable model uses the nearest tier above, then below (`x-graphrt-tier` says which).
  One escalation goes to the list of the tier above when the cheap answer fails the simple check. A named
  model must be in the pool (`404 model_not_in_pool`) and has no fallback.
- **Azure.** `endpoint` is only `https://<name>.openai.azure.com` or `https://<name>.cognitiveservices.azure.com`,
  nothing else (`400 invalid_endpoint`): the router connects to it with the key.
- The answer carries `x-graphrt-byok: true`. A provider that refuses the key is `401 invalid_provider_key`
  and is not charged. `402 insufficient_credit` when the wallet cannot pay the route fee.
- Team wallets (`x-graphrt-team`), service tokens and `x-graphrt-provider-key` are not affected.
