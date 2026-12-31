# Console API

What the Graphrt console (a browser app) calls on the router. The caller is a signed in person,
shown to the sign in service like any account token. A service token or an API key is refused
(`401 invalid_token`): a leaked key must not be able to make more keys.

| Call | What |
|---|---|
| `GET /v1/wallet` | Balance and trial status (also works with an API key) |
| `POST /v1/keys` `{label}` | Make a key. `201` with `key` shown once |
| `GET /v1/keys` | The keys of the account, no secrets, and `team_id`, `role`, `can_manage`, `can_set_limits`. Each key has `limits` and `usage` (today, this week, this month; `null` for a viewer of a team), see [Limits per key](#limits-per-key) |
| `DELETE /v1/keys/{id}` | Revoke. `204` |
| `PUT /v1/keys/{id}/limits` `{daily_micro, weekly_micro, monthly_micro}` | Replace the limits of a key (each micro credits or `null` for none). `200 {key_id, limits}` |
| the four above with `x-graphrt-team` | The API keys of a team, see [API keys of a team](#api-keys-of-a-team) |
| `GET /v1/usage?before=&limit=` | Requests of the personal wallet, newest first. `next_before` continues |
| `GET /v1/usage/summary?days=` | Totals per day and per model, today and this month, the route fee and the free allowance left (the dashboard) |
| `GET /v1/byok` | BYOK: mode, model pool, stored provider keys (last 4 characters only) and the models on offer |
| `PUT /v1/byok/keys/{provider}` `{api_key, label?, endpoint?, workspace_id?}` | Store the key of `anthropic`, `openai`, `gemini`, `azure`, `deepseek`, `qwen`, `moonshot`, `zhipu` or `minimax` (Azure also needs `endpoint`, an Anthropic key that is not scoped to one workspace needs `workspace_id`). The key is never returned |
| `DELETE /v1/byok/keys/{provider}` | Remove it for good. Removing the last key puts the account back in `credit` mode |
| `PUT /v1/byok/settings` `{mode, pool}` | `mode` is `credit` or `byok`. `pool` is `{"lite": [models], "standard": [...], "pro": [...]}` |
| `POST /v1/trial/claim` `{device_id}` | Claim the trial credit. Needs `Idempotency-Key`. Billing decides |
| `POST /v1/topups`, `GET /v1/topups/{id}` | See [`billing-contract.md`](billing-contract.md) |

The trial claim passes the person's own token to billing (it needs the verified email) and the client
address in `x-client-ip`. Set `BILLING_CLIENT_IP_HEADER=x-client-ip` on billing, or every claim looks
like it comes from the router.

## API keys on model calls

`Authorization: Bearer grt_...` works on `/v1/chat/completions`, `/v1/messages` (Claude Code, see
[claude-code.md](claude-code.md)), `/v1/models`, `/v1/wallet`, and `/v1/estimate` and `/v1/savings/*` (see
[savings.md](savings.md)). A personal key is the
personal wallet of its account. It cannot use a team wallet (`x-graphrt-team` answers 404), manage
keys, top up or claim the trial.

### API keys of a team

`POST`, `GET` and `DELETE /v1/keys` with `x-graphrt-team: ws_...` (or a token scoped to the team) are about
the API keys of that team. Such a key **is the team's**: a request sent with it needs no header, is paid from
the team wallet (with credit: the tokens; with the team's own provider keys: the team's free requests of the
month, then the route fee) and is written in the team's usage with the member who made the key as the actor.

| Who | May |
|---|---|
| owner, operator | make and revoke the team's keys (any of them, whoever made it), read the list |
| viewer | read the list (`can_manage: false`). Making or revoking is `403 forbidden_role` |
| not a member | `404`, like a team that does not exist |

- The router refuses first; billing checks the role again from the person's own token, so the router is not
  believed about roles. A `grt_` key (personal or of a team) and a service token manage no keys (`401`).
- At most 10 active keys per team, apart from the personal keys of its members (`400` from billing).
- `GET /v1/keys` of a team carries `created_by` on each key, with `created_by_name` and `created_by_email`
  from collab (`null` when collab does not say), like the members of the usage summary.
- A team key spends its own team and nothing else: `x-graphrt-team` naming another team is
  `400 ambiguous_team`, `x-graphrt-user` is `400 ambiguous_owner`. `GET /v1/wallet` with it shows the team
  wallet only, never the personal wallet of the member who made it. It acts as an operator: it calls models
  and cannot top up.
- It stays good until an operator or the owner revokes it, also after the member who made it left the team
  or became a viewer. Revoke the keys of a member who leaves.
- Against a billing that does not know team keys yet the answer is `503 team_keys_not_available`, never a
  personal key in the team's place (deploy billing first).

### Limits per key

An optional daily, weekly and monthly limit per key, in micro credits (1 credit = Rp 1), kept and enforced
by billing (its `docs/api-key-limits.md`). Periods are WIB calendar periods: a day from 00.00, a week from
Monday, a month from the 1st. What counts is what the key's requests were charged; requests still running
hold room but never use it up. The first limit reached stops the key: `429 key_limit_exceeded` with
`x-should-retry: false` and `Retry-After` until the reset, also for a request on the caller's own provider
key; room only held by running requests is `429 key_limit_held` with a short `Retry-After`.

- A person sets the limits of their own keys. For a team's keys only its **owner** may (`can_set_limits`);
  an operator or a viewer is `403 forbidden_role`, and billing checks the role again. A viewer sees the
  limits but not the usage (`usage: null`), as with the usage summary.
- A field the router does not know is `400` (a misspelt limit must not clear the others); `0` or a negative
  value is `400 invalid_limit`. An API key or a service token cannot set limits (`401`).
- The router forgets the keys it knows after a change, so a raised limit works at once on this task, on
  others within 15 seconds.
- `ROUTER_CONSOLE_URL` (optional) is named in the message of `key_limit_exceeded` (`.../keys`).

## CORS

`ROUTER_CORS_ORIGINS` is a comma separated list of exact origins, for example
`https://console.graphrt.com`. Those origins get `Access-Control-Allow-*` headers and a preflight
answer. Any other origin gets none. Empty (the default) means no CORS headers at all.
Tokens travel in the `Authorization` header, not in cookies.

## Bring your own key (BYOK)

A person stores their own provider keys and chooses the models. Their API keys (`grt_`) and account
token then use those keys: the provider is paid by the person, no token credit is held or spent, and
Graphrt charges only the **route fee** (the routing, the Jev scoring, the fallback), decided by billing
(`BILLING_BYOK_ROUTE_FEE_CREDITS` and `BILLING_BYOK_FREE_REQUESTS`, 8 and 1000 on the hosted router, 0 by default).

- Only a signed in person manages keys, models and mode. A service token or an API key is `401`, so a leaked
  `grt_` key cannot read or replace the provider keys. The keys live encrypted in billing; the router asks
  for them with the service token, keeps them in memory for 15 seconds at most and never logs them.
- `mode: "byok"` needs a key for the provider of every model in the pool (`400 byok_key_missing`).
- **Pool.** Models come from the routing config (`GET /v1/byok` lists them as `catalog`), and an Azure
  deployment of the person's own resource as `azure/<deployment>`. The order is the order they are tried.
  The models of DeepSeek, Qwen, Moonshot, Zhipu and MiniMax are in the catalog with `tier: null` (they are
  in no hosted tier; the person chooses the tier they serve), and a newer name of one of these vendors is
  accepted before the catalog lists it ([china-models.md](china-models.md)).
- **Which model answers.** `graphrt-auto`: the scorer picks the tier as usual, then the first model of the
  person's list for that tier that has a key and, when the request forces a tool, takes that
  (`400 unsupported_tool_choice` when no model of the whole list does). A model that fails passes the
  request to the next one of the list. A tier with no usable model uses the nearest tier above, then below (`x-graphrt-tier` says which).
  One escalation goes to the list of the tier above when the cheap answer fails the simple check. A named
  model must be in the pool (`404 model_not_in_pool`) and has no fallback.
- **Azure.** `endpoint` is only `https://<name>.openai.azure.com` or `https://<name>.cognitiveservices.azure.com`,
  nothing else (`400 invalid_endpoint`): the router connects to it with the key.
- The answer carries `x-graphrt-byok: true`. A provider that refuses the key is `401 invalid_provider_key`
  and is not charged. `402 insufficient_credit` when the wallet cannot pay the route fee.
- `x-graphrt-provider-key` is not affected (the request is the caller's own, nothing is stored).

### BYOK of a team

The same calls serve a team wallet when the request names the team (`x-graphrt-team: ws_...`, or a token
scoped to it). Keys, mode and pool then belong to the team wallet; the route fee and its free allowance
(on the hosted router 1,000 requests per calendar month, WIB) are counted and charged per **wallet**,
whoever in the team sent the request.

| Who | May |
|---|---|
| owner | store or remove keys, change mode and pool, read everything |
| operator | call models with the team's keys, read the page and the team's usage (`GET /v1/byok` shows `can_manage: false`) |
| viewer | read the page (last 4 only). No model calls (`403 viewer_cannot_call_models`), no usage (`403 forbidden_role`) |
| not a member | `404 team_not_found`, like a team that does not exist |

- A change by a non-owner is `403 forbidden_role`. The router refuses it first; billing checks the role again
  from the person's own token, so the router is not believed about roles.
- `GET /v1/teams` lists the teams of the signed in person with `name`, `role`, `can_manage` and `can_use`, for a context picker. `name` is the name collab holds for the workspace (`GET /v1/workspaces/{id}`, asked with the person's own token, kept 10 minutes) and `null` when it cannot be had; never a reason to refuse a call.
- `GET /v1/usage/summary` of a team carries `name` and `email` on each of its `members`, next to `actor`. They are what collab holds for the members of the workspace (`members_list` of `GET /v1/workspaces/{id}`, asked with the person's own token, kept 10 minutes per workspace) and `null` when collab does not say; the summary itself never fails for it.
- A request with the team's service token (`team:<ws_id>=...` in `ROUTER_SERVICE_TOKENS`, what Studio uses for the
  `graphrt` provider) and `x-graphrt-actor` uses the team's keys and pool when the team is in `byok` mode, with no
  hold. The actor is recorded on the usage row. The token itself is the proof billing is shown (billing holds the
  same `team:` entries, `BILLING_TEAM_TOKENS`). A token that is bound to no team never uses a team's keys.
- A member's own token with `x-graphrt-team` does the same for operators and owners. A personal `grt_` key has no team;
  an API key of the team uses the team's keys and pool, and the key itself is the proof billing is shown.
- The browser sends `x-graphrt-team` (allowed by CORS).
