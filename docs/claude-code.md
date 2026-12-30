# Claude Code (`POST /v1/messages`)

The router serves the Anthropic Messages API at `POST /v1/messages`, so Claude Code can run through
it with a Graphrt key: usage is recorded per wallet and per key like any other request. Code:
`src/messages.rs`. Tests: `tests/messages.rs`, `tests/messages_log.rs`. Checked by hand with Claude
Code 2.1.355 against a fake Anthropic (no paid model).

Claude Code's gateway guide asks a gateway to pass requests on unchanged
(<https://code.claude.com/docs/en/llm-gateway-protocol>): the body, `anthropic-beta` and
`anthropic-version` as sent, the event stream as Anthropic sends it, Anthropic's error bodies as
they are (Claude Code reads their wording to recover, for example `Prompt is too long` starts a
compaction). This endpoint therefore does not go through the chat completions flow. It reads the
model, `max_tokens`, `stream` and the fields billing cannot price, and forwards the rest.
`/v1/chat/completions` is not changed by any of this.

## Set up (for a person)

1. Store your Anthropic key in the console (BYOK, provider `anthropic`) and switch the wallet to
   `byok` mode.
2. Make a Graphrt API key (`grt_...`) in the console.
3. In `~/.claude/settings.json` (not the project's `.claude/settings.json`, which is committed):

```json
{
  "env": {
    "ANTHROPIC_BASE_URL": "https://api.graphrt.com",
    "ANTHROPIC_AUTH_TOKEN": "grt_...",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-5-5"
  }
}
```

`ANTHROPIC_AUTH_TOKEN` (a bearer token), not `ANTHROPIC_API_KEY`: the router reads the
`Authorization` header only. `ANTHROPIC_DEFAULT_HAIKU_MODEL` keeps Claude Code's small background
requests (session titles and the like) on Haiku; with a bearer token Claude Code otherwise sends them
to the main model. Run `/status` in Claude Code: it shows the base URL and `ANTHROPIC_AUTH_TOKEN`.

## Who pays

In this order, and never one in place of another:

| How | When | Charged |
|---|---|---|
| Own key in the header | `x-graphrt-provider-key: sk-ant-...` (for Claude Code: `ANTHROPIC_CUSTOM_HEADERS`) | nothing, nothing recorded |
| Hosted BYOK | the wallet is in `byok` mode and has an Anthropic key | the route fee, as for any BYOK request (`source: claude_code` on the report) |
| Credit | the wallet is in credit mode **and** is listed in `ROUTER_MESSAGES_CREDIT_ALLOW` | a hold and a commit, as for chat (`source: claude_code`) |

- A wallet in `byok` mode without an Anthropic key gets `400 byok_key_missing`. It is not charged credit.
- A wallet in credit mode that is not listed gets `403 messages_credit_not_enabled`, whose message says
  to use BYOK. `ROUTER_MESSAGES_CREDIT_ALLOW` is empty by default: credit on this endpoint is for
  internal tests only until Anthropic has answered about reselling (owner decision 2026-12-23). An entry
  is `acct:<account id>` (a personal wallet) or `team:<ws_id>` (a team wallet), comma separated; a
  malformed entry stops the router at start.
- Anthropic refusing the caller's own key (BYOK) is passed on as Anthropic said it (`401`). It is never
  retried with the router's key.
- Any model whose name starts with `claude-` may be sent with the caller's own key. On credit the model
  needs a price in billing (`404 model_not_available` otherwise), like on chat.

## What is passed on

To Anthropic, `POST {ANTHROPIC_BASE_URL}/v1/messages` (with `?beta=true` when Claude Code sent it):

- the body, byte for byte for BYOK. On credit it is the same JSON with the changes below (it is
  serialized again, with its keys in sorted order, the same way for every request of a conversation);
- on every path, `temperature`, `top_p` and `top_k` are left out where the model refuses them, which
  Anthropic would answer with 400: on Claude 4.7 and later and on a Claude the router does not know yet,
  all three, on Claude 4.5 and 4.6 `top_p` when `temperature` is sent too, and on every model with
  `anthropic-version` `2026-10-21` or later. Only then is the body written anew, and only those
  fields go: every other value keeps its bytes, the top level fields may come in another order.
  With thinking on, Claude Opus 4.5, Haiku 4.5, Opus 4.6 and Sonnet 4.6 also refuse a temperature
  other than 1, a top_p outside 0.95 to 1 and any top_k. The router does not remove those, so
  Anthropic's 400 comes back.
- `anthropic-version` (default `2023-06-01`) and every `anthropic-beta` value as sent;
- `x-api-key` with the key chosen above, and `anthropic-workspace-id` for a key that has one.

Nothing else: not the caller's `Authorization`, not `x-claude-code-*`, not `x-graphrt-*`. A credential of
Anthropic's sent to the router (`sk-ant-...`, an API key or a claude.ai login, in `Authorization` or
`x-api-key`) is refused at once with `401 anthropic_credential_refused` and goes nowhere, not even to
the sign in service.

Back to the client: Anthropic's status and body as they came, and of its headers only `content-type`,
`retry-after`, `x-should-retry` and `request-id` (nothing about the router's own account, such as its
rate limits). The router adds `x-request-id`, `x-graphrt-byok: true` for BYOK, and the
`x-graphrt-max-tokens*` headers when a hold was lowered.

## On credit

What billing cannot charge yet is refused before any hold (`400`):

| Field | Why |
|---|---|
| `speed` other than `standard` | fast mode is billed at a higher rate |
| `inference_geo` other than `global` | billed at a higher rate |
| a tool whose `type` starts with `web_search_`, `code_execution_` or `advisor_`, and `container` | billed per use or per container hour, or another model (the advisor). The message names the type after `Input tag`, which Claude Code recognizes for the advisor and then goes on without it |

And the request is made to fit:

- a `cache_control.ttl` other than `5m` is removed, so the 5 minute cache is written (the price book
  prices that one; the 1 hour cache costs twice the input);
- `max_tokens` above `ROUTER_MAX_OUTPUT_TOKENS` (32,000) is lowered to it. Claude Code sends 128,000;
- `confirm_required` is never asked: Claude Code cannot answer it. The hold is lowered to what the
  wallet can hold instead (`x-graphrt-fit-output: balance` is always on here), down to
  `ROUTER_FIT_OUTPUT_MIN_TOKENS`; below that the request is refused (`402`).

For BYOK all of these go to Anthropic as they are: the person pays Anthropic directly.

The hold is the worst case, as on chat: every character of the system prompt, messages and tools at
half a token, a picture at 4,800 tokens, a PDF at a tenth of its bytes, plus 20 percent, all at the
input price, plus `max_tokens` at the output price. The commit is what Anthropic reported in
`message_start` and `message_delta` (input, output, cache read, cache write). A stream that breaks is
committed with what was known, the router's own count of delivered text being the floor
(`+estimated`); a client that hangs up cancels the upstream call at once.

## Platform keys stick to a session

The router's own Anthropic keys (`docs/fallback.md`, "Many keys per provider") are picked by a hash of
`x-claude-code-session-id`, so one Claude Code session stays on one key and one Anthropic workspace:
prompt caches are kept per workspace, and thinking blocks are bound to the organization. A key that is
refused, rate limited or out of credit is paused and the next key of the session is tried, up to four.

## Errors

Every error the router makes on this endpoint is in Anthropic's shape, with the code word kept first in
the message and as `error.code` (`docs/errors.md`):

```json
{"type": "error", "error": {"type": "billing_error", "code": "insufficient_credit",
 "message": "insufficient_credit: not enough credit for this request", "resumable": true},
 "request_id": "req_..."}
```

`error.type` follows the status (`402` billing, `403` permission, `404` not found, `429` rate limit,
`5xx` api_error), keeping `billing_error` where the router said so (a frozen wallet, a spending limit).
A `billing_error` carries `x-should-retry: false`, so Claude Code shows it at once. What Claude Code
2.1.355 showed in the manual run:

| Case | Claude Code |
|---|---|
| not enough credit (`402`) | `API Error: 402 insufficient_credit: ...`, one request, no retry |
| credit not enabled (`403`) | `API Error: 403 messages_credit_not_enabled: ...`, one request |
| the router's key rate limited (`429` with `retry-after`) | retried (3 requests with `CLAUDE_CODE_MAX_RETRIES=2`), then `API Error: Request rejected (429) · provider_rate_limited: ...` |
| a `429` `billing_error` with `x-should-retry: false` (the shape a spending limit of a key will have) | `API Error: Request rejected (429) · <message>`, one request |

`POST /v1/messages/count_tokens` answers `404 count_tokens_not_available` for now; Claude Code then
counts from characters by itself.

## Not done yet

- `x-api-key` with a `grt_` key (`ANTHROPIC_API_KEY`): answered `401` with a message that names
  `ANTHROPIC_AUTH_TOKEN`.
- Token counting, a hold that knows the prompt cache (the hold is far above what a cached turn costs),
  prices for the 1 hour cache, web search and fast mode on credit.
