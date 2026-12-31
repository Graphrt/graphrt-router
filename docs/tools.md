# Tool calls

The router speaks the OpenAI shape in and out and maps it to each provider. The request shape is the
one `graphrt-llm` sends (checked against `crates/graphrt-llm/src/openai.rs` of Graphrt/graphrt): tools
as `{"type": "function", "function": {name, description, parameters}}`, an assistant message with
`content: null` and `tool_calls` (arguments as a JSON **string**), `role: tool` messages with
`tool_call_id`, `tool_choice` as `auto`, `none`, `required` or `{"type":"function","function":{"name"}}`,
`stream_options.include_usage`.

## What the router checks (400, before any provider call)

| Code | When |
|---|---|
| `invalid_tools` | not a list, over 128 tools, a type other than `function`, a name that is not 1 to 64 of letters, digits, `_`, `-`, a duplicate name, `parameters` that is not an object |
| `invalid_tool_choice` | an unknown value, a tool that is not in `tools`, `required` or a name without `tools` (a plain `auto` or `none` without tools is dropped) |
| `invalid_tool_calls` | an assistant call without id or name, a duplicate id, arguments that are not a JSON object (an empty string means `{}`) |
| `invalid_tool_message` | a `role: tool` message without `tool_call_id`, or one that answers no call made earlier in the conversation |
| `unsupported_feature` | the legacy `functions` field |

Images (`image_url` parts, which graphrt-llm puts in a `user` message after tool results that carry
pictures) are served: see [images.md](images.md).

## Mapping

| | Anthropic | OpenAI | Gemini |
|---|---|---|---|
| tools | `tools[].input_schema` | `tools[]` as sent | `tools[0].functionDeclarations` (schema keys Gemini refuses are removed; a tool without arguments has no `parameters`) |
| `tool_choice` | `auto` (default), `none`, `any`, `tool` | as sent | `toolConfig.functionCallingConfig` `NONE`, `ANY` (+ `allowedFunctionNames`) |
| `parallel_tool_calls: false` | `disable_parallel_tool_use` | as sent | not available, ignored |
| assistant calls | `tool_use` blocks | `tool_calls` | `functionCall` parts |
| tool results | `tool_result` blocks, **all answers of parallel calls in one user turn**, before the user's text | one `role: tool` message each | `functionResponse` parts in one user turn (the name is looked up from the call id; a result that is not a JSON object goes under `result`) |
| call ids | made valid for Anthropic (`[a-zA-Z0-9_-]`), the same rule on the call and its result | as sent | Gemini has none: the router makes `gm_<uuid>` |

### A forced choice on Claude

Claude Opus 5.5 and 5.6, Sonnet 5.5 and 5.6, Fable 5.1 and 5.2 and Mythos 5.1 and 5.2 refuse a forced
choice (`required` or a named function), Anthropic answers 400 to it. Other Claude models take it,
Haiku 5.5 among them. What the router does:

- **A named model that refuses it**: the answer is `400 unsupported_tool_choice` before any hold or
  call, with what to do instead. The model is never swapped for another. Send `auto` and ask for the
  tool in the prompt, or name a model that takes a forced choice, such as `claude-haiku-5-5`.
- **`graphrt-auto`**: the models that refuse it are left out of the chain, so the tier is served by its
  next model that takes it. A tier with none is skipped for the nearest tier that has one, up first, as
  for pictures. The backups after a fallback are chosen the same way. The hold, the price and the
  usage record are those of the model that is chosen, and `x-graphrt-tier` names the tier that served.
  With the built in tiers, `standard` is served by Gemini 3.1 Pro instead of Claude Sonnet 5.5, and
  `pro`, which has Claude Opus 5.5 only, is served by `standard`. A Claude newer than the ones listed
  here is not chosen for a forced choice either. When no model of any tier takes it the answer is
  `400 unsupported_tool_choice`. A conversation keeps the tier it would have had without the forced
  choice, so its next requests are routed as before.
  A forced tool on `standard` and `pro` is served by a model that thinks, and its thinking counts
  against the output limit, so give it at least several hundred output tokens.
- `auto` and `none` work on every model and route as always.

Gemini 3 wants the `thoughtSignature` of a call back in the next turn, and the OpenAI shape has no field for
it. The router puts the signature in the call id after a dot (`gm_<uuid>.<signature>`) and takes it out again
when the client sends the call back. A client must therefore return ids unchanged (graphrt-llm does).
A signature has no size limit, so these ids are not held to the 256 characters of other ids, and
any other provider gets the id without the signature, in the call and in its result alike. A call
made by another model has no signature: the first call of such a message goes to Gemini 3 with the
value Google documents for that, `skip_thought_signature_validator`.

Answers: a finished answer with calls has `finish_reason: "tool_calls"` and `content: null` when there was no
text. Streamed, the calls arrive as `delta.tool_calls` pieces with a dense `index` from 0 (Anthropic counts
its text block too, the router renumbers), the first piece of a call has `id`, `type` and `name`, the rest
more `arguments`. A call that streamed no arguments at all gets a final `{}` piece, so a client can always parse the
arguments. A provider that says `stop` after streaming calls ends with `tool_calls`. Gemini sends each call whole in
one piece.

## Usage, billing and the hold

Tool definitions, earlier calls and their results are all sent to the model every turn, so they count in the
hold's input estimate. The charge is the provider's own usage report (tool tokens included); when a stream
breaks before the report, the router's own count of the delivered text, call names and arguments is the floor.
Nothing in the request or in the calls is logged.

## Escalation and fallback with tools

- **An answer that is tool calls is a whole answer.** It passes the simple check (no text expected, JSON
  check skipped) and is never redone one tier up. The router does not run tools; the client does, so a tool
  the model asked for is asked for once and the client decides.
- A routed request whose cheap answer **has no tool calls and fails the check** (empty, refused, not JSON) is
  still redone once one tier up, as before. The retry sends the same conversation: calls made in earlier turns
  are history the client already ran and are sent again only as history, never as new calls. The discarded
  first answer was never delivered, so nothing it said can have had an effect.
- Streams are not escalated (as before). Fallback between providers works as before: it happens before the
  first piece (text or tool call) reaches the client; after that a failure is a terminal error and no other
  provider continues the call.

## Structured output

`response_format` of `json_object` or `json_schema` is passed to the provider: OpenAI and Azure get it as sent, Gemini gets `responseMimeType` and `responseSchema` (keys it refuses are dropped), and Claude, which has no switch for it, is asked in words by a last system block. The answer is not validated against the schema by the router; with `graphrt-auto` a reply that is not JSON at all still moves up a tier.

A forced tool (`tool_choice` `required` or a named function) together with `response_format`: Google refuses JSON output with a forced function call, so Gemini gets the forced tool without `responseMimeType` and `responseSchema`. The answer is the tool call, as with every other provider. An answer that is a tool call is a whole answer: it is not checked for JSON and never redone one tier up. With `auto` or `none` Gemini gets both settings as before, and the other providers get `response_format` as always.
