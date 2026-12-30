# Prompt caching

Cached input is billed at the cache read price (a twentieth of the input price on Claude Sonnet 5.5
and Opus 5.5, a tenth on Claude Haiku 5.5 and on the Gemini and Azure models of the price book), so a
long prompt that repeats costs little after the first call.

## Anthropic

Anthropic caches only where a request says so, with `cache_control`. The router forwards what the
client sends and adds its own when the client sends none.

**From the client.** `cache_control: {"type": "ephemeral"}` is read on a content part of any
message, on a message itself, and on a tool (`tools[i].cache_control` or
`tools[i].function.cache_control`). The breakpoint goes after that part (system) or after that
message. A `ttl` is accepted and ignored: only the 5 minute cache is sent, the one the price book
has a cache write price for (1.25 x input; the 1 hour cache would cost 2 x). Anything other than
`ephemeral` is a 400 `invalid_cache_control`. Anthropic allows 4 breakpoints per request; with more
the router keeps the last four in prefix order (tools, system, messages). Other providers ignore
`cache_control`.

**Automatic.** A request with no `cache_control` at all gets breakpoints on the tool definitions
(after the last tool) and on the system prompt (after its last message), when that prefix is
at least `ROUTER_ANTHROPIC_CACHE_MIN_TOKENS` (default 4096, the highest cache minimum of the
Claude models; shorter prefixes are not cached by Anthropic anyway) in estimated tokens (bytes / 3,
which leans high). A conversation that goes on (at least user, assistant, user, which includes a tool loop) also gets a
rolling mark on its last message and on the user message of the turn before. The call writes the
cache up to its last message and the next call reads it, exactly where the last call put its second
mark. Together with tools and system that is at most 4 breakpoints. Nothing but `cache_control`
differs between two calls of a conversation (no timestamps or ids are added, JSON keys come out in
one fixed order), so each call starts with the bytes of the one before. `ROUTER_ANTHROPIC_AUTO_CACHE=0`
turns this off. The first call of a prefix pays the cache write (1.25 x input) on it, every call
within 5 minutes after that pays the cache read (0.05 x input on Sonnet 5.5 and Opus 5.5, 0.1 x on
Haiku 5.5).

## Gemini and Azure OpenAI

Both cache by themselves (implicit caching) when the prompt prefix is long enough and repeats, so there
is nothing to send. The router reads what they report (`cachedContentTokenCount`,
`prompt_tokens_details.cached_tokens`), takes it out of `input` and bills it as `cache_read`.

## What the client sees

`usage.prompt_tokens` is input + cache read + cache write. `usage.prompt_tokens_details.cached_tokens`
is the cache read, `usage.prompt_tokens_details.cache_write_tokens` (also `usage.cache_write_tokens`) the
cache write. Billing gets the same numbers as `cache_read` and `cache_write`.
