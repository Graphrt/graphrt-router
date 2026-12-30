# Images (vision)

A user message may carry pictures as OpenAI `image_url` content parts. This is the shape `graphrt-llm`
sends for the screenshot a tool returned (a `user` message after the `tool` messages):

```json
{"role": "user", "content": [
  {"type": "text", "text": "Images returned by tool `screenshot` (call c1):"},
  {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBOR...", "detail": "low"}},
  {"type": "image_url", "image_url": {"url": "https://cdn.example.com/b.png"}}
]}
```

`image_url` may also be the plain URL string. `detail` is `low`, `high` or `auto` and only OpenAI and
Azure act on it. Text and pictures keep their order for every provider.

## What is accepted

| | |
|---|---|
| Where | `user` messages only. A picture in a `system`, `assistant` or `tool` message is `unsupported_content` |
| Type | `image/png`, `image/jpeg`, `image/gif`, `image/webp`. The bytes must really be that type (checked from the first bytes), an SVG or a lying type is refused |
| Size | 5 MiB per picture after base64 decoding (`ROUTER_MAX_IMAGE_BYTES`), the limit of Anthropic |
| Count | 10 per request, over all its messages (`ROUTER_MAX_IMAGES`) |
| Body | The request body may be 8 MiB (`ROUTER_MAX_BODY_BYTES`, it was 2 MiB; a base64 screenshot is 0.3 to 2 MiB. The router task has 512 MB of memory and holds a request several times over, so the limit is not raised further. The edge (nginx `client_max_body_size`) must allow the same) |
| Address | `https` only, port 443, a host name. No IP number (so no `169.254.169.254`, loopback or private network, in any spelling), no `localhost`, no name ending in `.local`, `.internal`, `.localhost`, `.lan`, a name without a dot, no user name or password in it, at most 2048 bytes |

### Why an address is not downloaded

**The router never fetches a picture**, so there is no server side request that a client could aim at
an internal service. A data URL is sent inline; an `https` address is handed to the provider, which
fetches it from its own network. The address checks above are a second layer, not the protection. The
price of this choice: a provider that cannot fetch addresses cannot be sent one (below), and an address
the provider cannot reach (private, needs a login) fails there, with the provider's own error.

## What each provider receives

| | Data URL | `https` address |
|---|---|---|
| OpenAI, Azure | `image_url` part as sent (`detail` too) | the same |
| Anthropic | `image` block, `source: {type: base64, media_type, data}` | `image` block, `source: {type: url, url}` |
| Gemini | `inlineData {mimeType, data}` | **refused**: Gemini documents public addresses, but they fail for some models (403, 429) in practice, and the router does not download. Send a data URL |

## Models

A model that cannot read pictures is refused with 400 `model_no_vision` **before any provider call and
before a hold**. The answer is by model name: Claude 3 and later, `gpt-4o*`, `gpt-4.1*`, `gpt-4.5*`,
`gpt-4-turbo`, `gpt-5*`, `o1`, `o3`, `o4*`, `gemini-*` read pictures; `gpt-3.5*`, `gpt-4`, `o1-mini`,
`o1-preview`, `o3-mini`, audio and tts models, `claude-1/2/instant`, `gemini-pro` and the embedding
models do not. An Azure deployment (`azure/<name>`) can be named anything, so it is passed on and Azure
answers if the deployment cannot see (that 400 is passed on as `provider_rejected`).

`graphrt-auto` (routing) only chooses a model that can read the pictures when the request has some.
Inside a tier the first model that can is used (and priced as the tier's model), a tier with none is
skipped for the nearest one that has one (up first), and with none anywhere the answer is 400
`model_no_vision`. The routing config may set `"vision": true|false` on a model to override the name
rule (`routing.md`). A request without pictures routes exactly as before. A forced tool choice is
handled the same way, see [tools.md](tools.md).

`GET /v1/models` marks every model with `"vision": true|false` and `"input_modalities": ["text", "image"]`
(or `["text"]`). `graphrt-auto` is `true`.

## Billing

There is no price for a picture. Every provider counts a picture as **input tokens** in the usage it
reports (Anthropic `usage.input_tokens`, OpenAI `usage.prompt_tokens`, Gemini
`usageMetadata.promptTokenCount`), the router passes that usage to billing as usual, and billing prices
input tokens. Nothing changes in the price book.

The **hold** is made before the answer, when the size of a picture is not known (the router does not
decode pictures). It reserves, per picture, what a picture can cost at most:

| Model | Held per picture | Why |
|---|---|---|
| `claude-*` | 4,800 tokens | about width x height / 750, 1.6 thousand for a normal screenshot, more for the largest pictures of the newest models |
| `gemini-*` | 4,000 | 258 per 768 px tile, 1,120 on the newest |
| `gpt-4o-mini*`, `azure/*` | 50,000 | a tile counts 33 times more there: a 1280x800 screenshot is 36,835 |
| other OpenAI | 8,000 | 85 + 170 per 512 px tile, 1.4 thousand at most for gpt-4o |

The part of the hold that was not used is released at commit, so a high bound costs a brief
reservation, not money. The estimate used for routing and for the charge when a provider reports no
usage counts a typical screenshot (1,600 / 1,100 / 37,000 / 1,100).

## Errors

All 400, with the code word of `errors.md`: `invalid_image` (not a picture, bad base64, bytes of another
type, an address that is not allowed, a bad `detail`), `unsupported_image_type`, `image_too_large`,
`too_many_images`, `model_no_vision`, `unsupported_content` (a part type that is not `text` or
`image_url`, or a picture in a role other than user).

## Logs

A picture, its base64 and its address (a signed address is a credential) are never logged: the request
types print sizes only, an `Image` prints its type only, error messages never quote the input, and a
test (`tests/images_log.rs`) fails if a canary of either reaches the log.
