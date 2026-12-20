# Admin API (preview)

A read only view of what only this process knows, for the operator's internal dashboard: whether
each provider is being skipped after repeated failures (the circuit breaker of
[`fallback.md`](fallback.md)), the build that is running, and a few summary numbers. Usage,
API keys and keys a team brought are not here: they live in the billing service.

**Off by default.** Without `ROUTER_ADMIN_KEY` no admin port is opened at all. With it, the API
listens on `ROUTER_ADMIN_BIND` (default `127.0.0.1:8090`), a port of its own, apart from the public
API. Put that port on a private network only: in the hosted deployment it is reachable from the
dashboard's security group and nothing else, and never goes through the public edge. The design
does not rely on this code being secret; it relies on the key and the network.

This is a preview: fields may still change before it is called stable.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `ROUTER_ADMIN_KEY` | none | The shared key, at least 32 characters. Two keys, comma separated, are both accepted while one replaces the other. Unset or blank: no admin API |
| `ROUTER_ADMIN_BIND` | `127.0.0.1:8090` | Listen address. Must be another port than `ROUTER_BIND` |
| `ROUTER_ADMIN_CLIENT` | `hq` | The only client id accepted in `x-admin-client` |

## Signed requests (`hmac-v1`)

There is no bearer token. Every request is signed with the key and says when and for whom it
was made. The scheme is the one of the collaboration server's admin API (`docs/collab.md` in
Graphrt/graphrt), so one client signs for both.

```text
x-admin-client:     <the client id>
x-admin-timestamp:  <seconds since 1970>          (refused when more than 5 minutes off)
x-admin-actor:      <who at the operator asks, an email>
x-admin-request-id: <the caller's id of this request, 1 to 128 printable characters>
x-admin-reason:     <why; empty for a read; percent encoded UTF-8, signed as sent>
x-admin-signature:  hex(HMAC-SHA256(key, message))

message = "v1\n" timestamp "\n" METHOD "\n" path-and-query "\n" actor "\n" request-id "\n"
          reason "\n" hex(SHA-256(body))
```

`path-and-query` is the path as sent, with its query (`/admin/v1/resources/providers?limit=50`).
The key is used as text with surrounding spaces trimmed.

Test vectors, with the key `an-admin-key-of-at-least-32-characters-0001`:

| timestamp | method | path and query | actor | request id | reason | body | signature |
|---|---|---|---|---|---|---|---|
| 1797500000 | GET | `/v1/admin/accounts?limit=2` | `ops@operator.example` | `req-1` | `weekly review` | empty | `ab88a2a5449470ca37cfe4a35628978033048f70a81babc0daaeafcbceaaff6b` |
| 1797500000 | POST | `/v1/admin/x` | `ops@operator.example` | `req-2` | empty | `{"status":"frozen"}` | `9912240ee709ea6eeeba0fc41e5ee8ceb9b58a0f2c185b0269311f17d3fc6ea1` |

Every call, accepted or refused, is logged (`graphrt_router::admin`) with its actor, request id
and route. Answers never hold a key, a token or the text of a prompt.

## Errors

`{ "code", "message" }`:

| Status | Code | When |
|---|---|---|
| 400 | `malformed_request` | A header is missing or unusable |
| 401 | `unauthorized` | Wrong signature, another client id, or a timestamp more than 5 minutes off. One answer for all three |
| 404 | `not_found`, `unknown_resource` | No such route or resource kind (only after the signature is accepted) |
| 413 | `body_too_large` | Body over 64 KiB |

## Routes

All under `/admin/v1`, all `GET`.

### `GET /admin/v1/health`

```json
{ "status": "ok", "version": "0.1.0", "commit": "4f27288" }
```

`status` is `draining` once the process was told to stop.

### `GET /admin/v1/summary`

```json
{
  "as_of_ms": 1797500000000,
  "started_at_ms": 1797400000000,
  "metrics": {
    "providers": 9,
    "providers_paused": 1,
    "providers_without_key": 3,
    "provider_failures": 42
  },
  "platform_keys": {
    "revision": "4be1f0c2a9d37e15",
    "last_ok_at_ms": 1797499980000,
    "last_error": null,
    "last_error_at_ms": null
  }
}
```

- `providers`: providers this router serves.
- `providers_paused`: providers whose breaker is open or half open right now.
- `providers_without_key`: providers the router has no key of its own for (only a caller who
  brings a key is served by them).
- `provider_failures`: failed calls to providers since the process started.
- `platform_keys`: how the last asks of billing for the platform keys went (see
  [`fallback.md`](fallback.md), "Many keys per provider"): `revision` of the list in use (`null`
  before the first good answer), `last_ok_at_ms`, and `last_error` / `last_error_at_ms` while
  billing is not answering (`unreachable`, `unauthorized`, `forbidden`, `not_found`,
  `not_configured`, `unavailable`, `refused`, `unreadable`; `null` once it answers again).

Times are milliseconds since 1970. The numbers live in memory: they start again from zero when the
process restarts (`started_at_ms`), and with more than one router process each answers for
itself.

### `GET /admin/v1/resources/providers`

```json
{
  "items": [
    {
      "id": "anthropic",
      "has_key": true,
      "key_source": "billing",
      "keys": [
        {
          "id": "0f8e3c1a-7f2b-4d55-9a51-3b8a3f0c2d11",
          "label": "anthropic-prod-2",
          "weight": 100,
          "last4": "w9Xz",
          "state": "open",
          "last_reason": "rate_limited",
          "failures_total": 3,
          "last_failure_at_ms": 1797499990000,
          "retry_after_secs": 14
        }
      ],
      "state": "open",
      "recent_failures": 0,
      "failures_total": 7,
      "last_failure_at_ms": 1797499990000,
      "opened_at_ms": 1797499990000,
      "retry_after_secs": 14
    }
  ],
  "next_cursor": null
}
```

- `state`: `closed` (called as usual), `open` (skipped until `retry_after_secs` is up) or
  `half_open` (one trial call decides).
- `recent_failures`: failures of the current streak while closed.
- `last_failure_at_ms`, `opened_at_ms`: `null` when it never happened since the process started.
- `has_key`: the router has a key of its own for the provider, in its environment or from billing.
- `key_source`: where that key comes from now: `billing` (platform keys), `env` (the environment
  variable, or none) or `cloud` (Gemini on Vertex AI: billing's Gemini keys are not used).
- `keys`: the platform keys of the provider, empty unless `key_source` is `billing`. `state` is
  the key's own breaker (same words as above), `last_reason` why it was last paused (`auth`, `key_config`,
  `rate_limited`, `billing`). `last4` is the last four characters of the value, as HQ shows them;
  the value itself is never here.

The list is short, so it is one page: `next_cursor` is always `null`. Any other resource kind is a
404 `unknown_resource`.
