# Keys let past the per address limit (`ROUTER_IP_EXEMPT_KEYS`)

Every call to `/v1` is first limited per client address (`ROUTER_IP_RATE_PER_MIN` 300 a minute,
`ROUTER_IP_RATE_BURST` 60 at once, per IPv4 address or IPv6 /64, from `cf-connecting-ip`), before any
token is looked at. Then a key of a team is limited as its team (`ROUTER_TEAM_RATE_PER_MIN` 600,
`ROUTER_TEAM_RATE_BURST` 100, shared by every key and service call of that team), a personal key as
its account (120, 30).

A customer whose server makes all its calls from one address (an event backend) reaches the address
limit long before its team's. `ROUTER_IP_EXEMPT_KEYS` lists the API keys (billing's key ids) that
skip the address limit. A key is let past only when all of these hold:

- its id is in the list;
- billing checked the key within the last `KEY_TTL` (15 s): only the router's cache is read, so text
  sent from one address never makes the router ask billing;
- it is a key of a team (`team_id` on `keys/verify`);
- it has a daily, weekly or monthly spending limit (`has_limit` on `keys/verify`, graphrt-billing).

Its team's limit (600 and 100) still applies, so a leaked key can spend at most that fast, and no
more than its spending limit. Revoked, its limits taken off, or not a team's: within `KEY_TTL` (at
once when it is done through this router's console calls) the address limit applies again. A
billing that does not send `has_limit` lets nobody past.

Who sets it: staff only. The value is in graphrt-billing `infra/aws/services.yaml` (router
container), empty by default. Adding an id is a pull request there with the reason, after the owner's
yes, and a billing release through CI. To end it, empty the value and release again. Customers
cannot change it.

## Logs

- `request done` with `api_key_id` of the key: its requests, `http_status`, `error_code`
  (`rate_limit_exceeded` is the router's own limit, `provider_rate_limited` Anthropic's).
- `requests refused before a request line` (once a minute, target `graphrt_router::refusals`):
  `counts` per cause, `rate_limit_exceeded` included. A refusal by the address or team limit is
  counted here, not on a request line.
- `provider answered with an error` (target `graphrt_router::provider`): `status`, `error_type`,
  and `error_code` from Anthropic (`ramp_limit_exceeded` for a ramp limit,
  `enforced_spend_limit_reached` for the organization's spend cap), `provider_request_id`.
- `provider did not answer` (target `graphrt_router::fallback`): `request_id` (on router releases
  that have it), `reason`, `detail`, `status`.
