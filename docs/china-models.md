# Models from China: DeepSeek, Qwen, Kimi, GLM, MiniMax

Research and status as of 2026-12-09.

**What the router does today.** The five vendors have an adapter (`src/provider/compat.rs`, on top of
the OpenAI adapter). Their models are served **with the caller's own key only** (BYOK): a key stored
in the console, or sent in `x-graphrt-provider-key`. The router holds no key for them, they are in no
tier of `graphrt-auto`, and billing has no price for them, so nothing here is sold as hosted. A
request on credit that names one of these models is refused with `400 model_byok_only` before
billing is asked for anything.

**What is not verified.** No key was available, so no real call was made. Every rule below comes
from the vendors' own documents (linked at the end) and is covered by tests against a fake
upstream. Anything a document did not settle is marked *unverified*.

## The vendors

Prices are the vendor's own list price in USD per million tokens, read on the vendor's pricing page
on 2026-12-09.

| Provider id | Vendor, API address (international) | Models in the catalog | Input | Output | Cache read | Notes |
|---|---|---|---|---|---|---|
| `deepseek` | DeepSeek, `https://api.deepseek.com` | `deepseek-flash` (V4.1 Flash) | 0.30 (0.15 off-peak) | 1.20 (0.60) | 0.006 (0.003) | 1M context, vision, thinking on by default |
| | | `deepseek-v4-pro` | 1.32 (0.66) | 3.96 (1.98) | 0.044 (0.022) | 1M context, text only |
| `qwen` | Alibaba Cloud Model Studio, Singapore, `https://dashscope-intl.aliyuncs.com/compatible-mode/v1` | `qwen4-max` | 1.50 | 4.50 | 20% of input (implicit), 10% (explicit) | 1M context, vision |
| | | `qwen3.8-max` | 2.00 | 6.00 | same rule | vision |
| | | `qwen3.7-plus` | 0.40 (1.20 above 256K input) | 1.60 (4.80) | same rule | vision; a 20% discount is running |
| | | `qwen3.8-flash` | 0.15 | 0.47 | same rule | vision |
| `moonshot` | Moonshot AI (Kimi), `https://api.moonshot.ai/v1` | `kimi-k3.1-pro` | 2.00 | 10.00 | 0.20 | 1M context, vision, always reasons; cache write 2.00 (5 min) or 4.00 (1 h) |
| | | `kimi-k3.1-pro-highspeed` | 4.00 | 20.00 | *unverified* | same model, 2 to 3 times the speed |
| | | `kimi-k3` | 3.00 | 15.00 | 0.30 | open weights, vision |
| `zhipu` | Zhipu (Z.ai), `https://api.z.ai/api/paas/v4` | `glm-5.4` | 1.40 | 4.40 | 0.26 | 1M context, vision and video |
| | | `glm-5.3` | 1.40 | 4.40 | 0.26 | text only |
| | | `glm-5.3-flash` | 0.15 | 0.50 | 0.03 | vision |
| | | `glm-5.3-flashx` | 0.37 | 1.25 | 0.075 | |
| `minimax` | MiniMax, `https://api.minimax.io/v1` | `MiniMax-M4` | 0.80 | 3.10 | 0.05 | 1M context, vision |
| | | `MiniMax-M3.1-Flash` | 0.15 | 0.60 | 0.015 | vision |
| | | `MiniMax-M3` | *not read* | | | vision |

DeepSeek's peak hours are 01:00 to 04:00 and 06:00 to 10:00 UTC on weekdays; every other hour is half
price. The Kimi K3 and highspeed figures were read out of the page's table data and their column order
is inferred, so check them before they go into a price book.

The versions the vendors' own APIs serve have moved past DeepSeek V3 and R1, Qwen 3, Kimi K2, GLM 4
and MiniMax M2: Kimi K2 is closed to new accounts and retires at the end of December 2026, MiniMax M2.5
and M2.7 retired on 2026-11-18, and DeepSeek serves its old names with V4.1 Flash. Those older open
weight versions are what the cloud providers host (see "Through AWS and Azure").

| | Streaming | Tool calls | Vision | Reasoning | Prompt cache |
|---|---|---|---|---|---|
| DeepSeek | yes, with usage | yes | `deepseek-flash` only | on by default; `thinking`, `reasoning_effort` | automatic, reported as `prompt_cache_hit_tokens` and `cached_tokens` |
| Qwen | yes, with usage | yes (`tool_choice: required` is not documented) | the 3.5 to 3.8 series, `qwen4-max`, `-vl` models | on by default; `enable_thinking` | implicit (automatic) and explicit (`cache_creation_input_tokens`) |
| Kimi | yes, with usage | yes | K3, K3.1 | K3 always reasons; `reasoning_effort` low, high, max | automatic, cache writes billed apart (`cache_write_tokens`) |
| GLM | yes | yes (`tool_choice: auto` only) | `glm-5.4`, `glm-5.3-flash`, the `v` models | on by default; `thinking` | automatic, `cached_tokens` |
| MiniMax | yes, with usage | yes | M3, M3.1 Flash, M4 | always; `reasoning_effort` | automatic, `cached_tokens` |

All five also offer an Anthropic Messages compatible address. The router uses the OpenAI one only.

## How to use them

- **Own key in the header.** `x-graphrt-provider-key: <the vendor's key>` and `"model": "deepseek-flash"`.
  Nothing is charged, as with any own key.
- **Stored key (console BYOK).** `PUT /v1/byok/keys/deepseek` with `{"api_key": "..."}`, then put the
  model in the pool of a tier (`PUT /v1/byok/settings`). `GET /v1/byok` lists the vendors under
  `providers` and their models in `catalog` with `tier: null`: the person decides which tier a model
  serves. A model name newer than the catalog is accepted when it has the vendor's prefix
  (`deepseek-`, `qwen`, `qwq-`, `qvq-`, `kimi-`, `moonshot-`, `glm-`, `minimax-`), because these lists
  change every few weeks; a name the vendor does not know is the vendor's own 404.
- **`GET /v1/models`** lists the catalog models with `"byok_only": true`.
- A key is for the vendor's **international** platform. Keys of the mainland platforms (and Model Studio
  keys of another region) are refused by these addresses with a 401, which the caller sees as
  `401 invalid_provider_key`.

Environment, for a deployment that does hold a key (see "Hosted: options"):
`DEEPSEEK_API_KEY`, `DASHSCOPE_API_KEY`, `MOONSHOT_API_KEY`, `ZAI_API_KEY`, `MINIMAX_API_KEY`, each
with a `<NAME>_BASE_URL` to replace the address (Model Studio recommends the workspace address
`https://<WorkspaceId>.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1`).
`ROUTER_DISABLE_PROVIDERS=deepseek,...` takes a vendor out completely.

## What the adapter changes in a request

The body is the OpenAI Chat Completions body, then:

| | Change | Why |
|---|---|---|
| DeepSeek, Qwen, GLM | `max_completion_tokens` is sent as `max_tokens` | the name they document |
| Kimi, MiniMax | `temperature` and `top_p` are left out | Kimi refuses any value but its own; MiniMax ignores them |
| all but Qwen | `seed` and `parallel_tool_calls` are left out | not documented |
| GLM | only the first `stop` word is sent | it takes one |
| DeepSeek | `thinking: disabled` for every request with tools | see below |
| Qwen | `tool_choice: required` becomes `auto`; `enable_thinking: false` with `response_format` | `required` is not documented (*unverified*); JSON output is refused while thinking (*unverified* for the newest models) |
| Kimi | `tool_choice: required` becomes `auto` for the K2 models | they answer an error for it |
| GLM | a forced `tool_choice` becomes `auto`; `none` drops the tools | only `auto` is supported |
| MiniMax | a forced `tool_choice` becomes `auto`; `reasoning_split: true` | *unverified*; reasoning must not arrive as `<think>` text inside the answer |
| all | `json_schema` becomes `json_object` plus the schema as a system instruction (Kimi keeps `json_schema`); the instruction is also added when the prompt never says "json" | DeepSeek and Model Studio require the word |
| all | the `detail` of a picture is kept only when it is `low` or `high` | `auto` is OpenAI's |

`reasoning_effort` of the request (`none`, `minimal`, `low`, `medium`, `high`) is mapped: DeepSeek takes
it as it is (`none` and `minimal` switch thinking off), Qwen gets `enable_thinking: false` for `none`
and `minimal` (Qwen 3.5 and later and Qwen 4 only: a model without the switch refuses the field), Kimi K3 gets `low` or `high`, GLM gets `thinking: disabled` for `none` and `minimal`
(not the Flash models, which cannot switch it off), MiniMax gets the value (`low` at the least).

### Limits to know

- **Reasoning text is not passed on.** The router gives the client the answer only, as for Claude. A
  stream's reasoning counts as the provider being at work, so a long think before the first token is
  not a timeout. Reasoning tokens are billed and reported as `reasoning_tokens`.
- **DeepSeek does not think in a tool conversation.** Its API answers 400 when a request with tools
  does not carry the `reasoning_content` of every earlier turn, and the client never got that text.
  So requests with tools run in non-thinking mode. Passing reasoning text through the router's API
  (out, and back in) would lift this.
- **Kimi K3 always reasons and asks for the same pass back.** Its documents say to send
  `reasoning_content` back in multi turn and tool conversations but not what happens otherwise.
  *Unverified*: a K3 tool loop may lose quality or be refused. Try it with a real key first.
- A forced tool call that a vendor does not support becomes `auto`; the model may then answer in text.

## Errors

The usual meanings hold (401 and 403 a refused key, 429 a rate limit, 5xx unavailable, 400 the
caller's to fix). An **account with no credit left** is the provider being unavailable
(`unavailable/billing`): a hosted chain goes on to its next model, and a caller's own key gets
`402 provider_key_out_of_credit`. Each vendor says it differently:

| | Out of credit | Other vendor codes |
|---|---|---|
| DeepSeek | `402` Insufficient Balance | |
| Qwen | `400` code `Arrearage` ("make sure your account is in good standing"), `403` `AllocationQuota.FreeTierOnly` | |
| Kimi | `429` type `exceeded_current_quota_error` | `429` `engine_overloaded_error` is unavailable, not a rate limit |
| GLM | `429` code `1113`; plan used up or expired: `1308` to `1321` | `1305` (overloaded) is unavailable; `1302` is a rate limit |
| MiniMax | `base_resp.status_code` `1008`, also inside a `200` | `1004` a refused key, `1002` and `1039` rate limits, `1000`, `1001`, `1013`, `1024`, `1033` unavailable |

## Through AWS and Azure

**Amazon Bedrock**, as our account lists it (`aws bedrock list-foundation-models`, 2026-12-09). These
are the open weight versions, run by AWS; prompts do not go to the vendor.

| Region | In the region (on demand) | Through a global inference profile only |
|---|---|---|
| `ap-southeast-1` Singapore | none | Kimi K3, Kimi K3.1, GLM 5.3, GLM 5.4 |
| `ap-southeast-3` Jakarta | DeepSeek V3 and V3.2; Qwen3 235B, 32B, Coder 30B, Coder 480B; Kimi K2.5; GLM 4.7, 4.7 Flash, 5; MiniMax M2.1, M2.5 | Kimi K3, K3.1, GLM 5.3, 5.4 |
| `ap-southeast-2` Sydney, `ap-northeast-1` Tokyo | the Jakarta list plus Qwen3 Next 80B, Qwen3 VL 235B, Kimi K2 Thinking, MiniMax M2 | the same four |
| `us-east-1`, `us-west-2` | about the same as Sydney | the same four |

A global profile may run the request in any commercial region. Bedrock list prices in Jakarta (AWS
Price List API, standard tier, USD per million tokens, input and output): DeepSeek V3.2 0.74 and 2.22;
Qwen3 235B 0.23 and 0.91; Qwen3 32B 0.16 and 0.62; Qwen3 Coder 480B 0.47 and 1.87; Kimi K2.5 0.72 and
3.60; GLM 4.7 0.72 and 2.64; GLM 4.7 Flash 0.08 and 0.48; GLM 5 1.20 and 3.84; MiniMax M2.5 0.36 and
1.44; Kimi K3 3.30 and 16.50 (3.00 and 15.00 through the global profile, cache read 0.30).

Bedrock has an OpenAI compatible address (`https://bedrock-runtime.<region>.amazonaws.com/openai/v1`,
with a Bedrock API key), so serving these through Bedrock is one more entry in `compat.rs`, not a new
adapter. Whether our AWS credits cover these models has to be confirmed with AWS (third party models
sold through the Marketplace are often outside credits; the open weight ones run by AWS usually are
not).

**Azure AI Foundry** sells DeepSeek V3.2, V4 Flash and V4 Pro and Kimi K2.5, K2.6 and K2.7 Code
directly (Microsoft's region page, 2026-12-09), as Global Standard deployments in most regions and
DeepSeek V4 also as Data Zone; Qwen is not there, and GLM, MiniMax and Kimi K3 appear as partner
hosted ("FW", Fireworks) offers. Global Standard processes a request in any Azure region. The exact
regions and prices were not read cell by cell; check them in the portal for the resource in question.
A Foundry deployment is reached like an Azure OpenAI one (`azure/<deployment>`), *unverified* for
these models.

## Where the data goes

This is not legal advice. Indonesia's personal data law (UU 27/2022, Article 56) allows a transfer
abroad when the receiving country protects personal data at least as well, or else under adequate
and binding safeguards, or else with the consent of the person. Prompts can contain personal data.

| Path | Who sees the prompt | Where |
|---|---|---|
| DeepSeek's own API | DeepSeek | its privacy policy: collected, processed and stored in the People's Republic of China |
| Model Studio, Singapore, "International" scope | Alibaba Cloud | access point and storage in Singapore; inference scheduled within the scope chosen for the workspace ("Global" is wider) |
| Kimi, Z.ai, MiniMax international platforms | the vendor | *not verified here*: read each privacy policy and data processing terms before any hosted use |
| Bedrock, in a region | AWS only | that region (Jakarta has the models listed above) |
| Bedrock global profile, Azure Global Standard | AWS or Microsoft only | any of their regions |

With BYOK the person brings their own account at the vendor and chooses to send their prompts there;
the router is the pipe. With a hosted key, Graphrt is the one sending its users' prompts to that
vendor, under Graphrt's terms and privacy notice. That is the difference that makes hosting a
decision of its own.

## Hosted: open weights on Bedrock in Jakarta (decided 2026-12-09)

The owner chose option 1 below: an open weight model on Amazon Bedrock in Jakarta
(`ap-southeast-3`) as a **backup of the lite tier**, after the lite models that were there. Not a
first model, not in standard or pro.

- **Provider.** `bedrock` (`BEDROCK_REGION=ap-southeast-3`): Bedrock's OpenAI compatible endpoint,
  in-region and on demand (no global profile), signed with SigV4 as the router's ECS task role. The
  role may invoke the chosen model only. No access key exists anywhere. A caller's own key is never
  used with this provider (`400`), and it is not a BYOK provider: it is Graphrt's own AWS account.
- **Model.** `bedrock/qwen.qwen3-235b-a22b-2507-v1:0` (Qwen3 235B A22B, Alibaba's open weights run
  by AWS). 0.23 input and 0.91 output per million tokens in Jakarta, under both lite models before
  it; 256K context; tool calling and streaming; lifecycle Active. The others looked at: GLM 4.7 Flash
  is cheaper (0.08 and 0.48) but is marked Legacy with an end of life on 2027-03-30; Qwen3 32B (0.16
  and 0.62) has a 32K context, which a long lite request would not fit.
- **What the adapter changes.** `max_completion_tokens` is sent as `max_tokens` and capped at 8,000
  (the model gives 8K of output; asking for more is a 400); `seed` and `parallel_tool_calls` are left
  out. The model reads no pictures.
- **Data.** Prompts stay inside AWS in Indonesia. Alibaba does not see them.

## Hosted: the options that were on the table

1. **Open weights on Bedrock in Jakarta** (recommended for a first hosted step). No prompt leaves
   AWS or the country, the bill is AWS's, and the candidates fit the lite tier as backups: GLM 4.7
   Flash (0.08 and 0.48), Qwen3 32B (0.16 and 0.62), Qwen3 235B (0.23 and 0.91), then DeepSeek V3.2
   for standard. They are a generation behind the vendors' own APIs. Work: a `bedrock` entry in
   `compat.rs`, prices in billing's price book, a place in `routing.hosted.json`.
2. **The vendors' own APIs with a Graphrt key.** The newest models at the lowest prices
   (`deepseek-flash` at 0.30 and 1.20 with a 0.006 cache read is far under every lite model we sell),
   but the prompts of every hosted user go to the vendor. Needs the privacy notice and terms to say
   so, and a look at each vendor's data terms. Work: set the key, add prices, add to routing. The
   code is done.
3. **Azure AI Foundry** for DeepSeek V4: newer than Bedrock's, inside Microsoft, but Global Standard
   has no fixed region.
4. **Stay BYOK only** (today).

A price book entry, if option 2 is chosen for DeepSeek (micro USD per million tokens, peak rate so an
off-peak call is never under-priced):

```json
{"provider": "deepseek", "model": "deepseek-flash", "tier": "lite",
 "input": 300000, "output": 1200000, "cache_read": 6000}
```

## Sources

Read 2026-12-09.

- DeepSeek: `api-docs.deepseek.com` (Models & Pricing, Thinking Mode, Tool Calls, Context Caching,
  Error Codes, Create Chat Completion), and its privacy policy.
- Alibaba Cloud Model Studio: `alibabacloud.com/help/en/model-studio` (model pricing, OpenAI
  compatibility, deep thinking, context cache, error codes, regions, vision).
- Moonshot: `platform.kimi.ai/docs` (pricing, model list, API overview, chat, model parameters,
  thinking models, context caching, errors).
- Z.ai: `docs.z.ai` (pricing, chat completion reference, errors, GLM-5.4).
- MiniMax: `platform.minimax.io/docs` (pricing, model list, OpenAI SDK, chat completion reference,
  error codes).
- AWS: `aws bedrock list-foundation-models` and `list-inference-profiles` in our account, the Price
  List API, and the Bedrock user guide page on the OpenAI compatible endpoints.
- Microsoft: "Region availability for Foundry Models sold by Azure".
