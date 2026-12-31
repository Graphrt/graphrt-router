# Gemini on Vertex AI

Google serves the same Gemini models at two addresses:

| | Gemini API (AI Studio) | Vertex AI (Google Cloud) |
|---|---|---|
| Address | `generativelanguage.googleapis.com` | `aiplatform.googleapis.com` (or `<region>-aiplatform.googleapis.com`) |
| Sign in | an API key | a Google Cloud identity (an access token) |
| Billed to | the key's project, prepaid | the Google Cloud project, on its billing account |

With `VERTEX_PROJECT` set, the calls the router makes on its own account go to Vertex AI. Nothing
else changes: the provider is still `gemini`, the models are still named `gemini-*`, the routing
config and the prices are the same, and the request and the answer have the same shape (the router
uses one adapter for both).

A caller's own key (`x-graphrt-provider-key`, or a saved one) is a Gemini API key. It still goes to
the Gemini API, and the router's project is not billed for it.

## Variables

| Variable | Meaning |
|---|---|
| `VERTEX_PROJECT` | The Google Cloud project id. Turns Vertex AI on |
| `VERTEX_LOCATION` | `global` (default) or a region such as `asia-southeast1`. `global` lets Google pick the region and has the newest models first |
| `VERTEX_WIF_AUDIENCE` | On AWS: the workload identity pool provider that trusts the ECS task role |
| `VERTEX_SERVICE_ACCOUNT` | On AWS: the service account whose token is used. Without it the federated identity itself needs `roles/aiplatform.user` |
| `VERTEX_ACCESS_TOKEN` | A local run: a token as it is, for example `gcloud auth print-access-token --impersonate-service-account=<account>`. It lasts an hour |
| `VERTEX_BASE_URL` | Another address than Google's (a test server) |

`VERTEX_PROJECT` with neither `VERTEX_WIF_AUDIENCE` nor `VERTEX_ACCESS_TOKEN` is refused at start.
`GEMINI_API_KEY` may stay set next to it; it is not used for the router's own calls while
`VERTEX_PROJECT` is set, and it is not a silent way around a Vertex AI that does not answer.

## Signing in from AWS without a key

The router runs on ECS, so its task role is its proof (workload identity federation). There is no
service account key file and no secret to store or rotate:

1. The router signs an AWS `GetCallerIdentity` request with the task role's credentials (SigV4) and
   does not send it. The pool provider's name is one of the signed headers.
2. It hands that request to Google's security token service (`sts.googleapis.com`), which sends it
   to AWS, reads the role from the answer, checks it against the pool's condition and answers with
   a federated token.
3. With `VERTEX_SERVICE_ACCOUNT`, the federated token is traded for a token of that service
   account (`iamcredentials.googleapis.com`), which is what Vertex AI is called with.

The token is kept for a little under an hour and asked again before it ends, or at once when
Vertex AI answers 401. When no token can be had (outside ECS, a role the pool does not trust),
Gemini is unavailable and the next model of the tier is tried; the log line
`no Google access token for Vertex AI` names the step, Google's error code and its sentence.

Setting it up once, in the Google Cloud project:

```sh
gcloud services enable aiplatform.googleapis.com iamcredentials.googleapis.com sts.googleapis.com
gcloud iam service-accounts create <name>
gcloud projects add-iam-policy-binding <project> \
  --member=serviceAccount:<name>@<project>.iam.gserviceaccount.com --role=roles/aiplatform.user
gcloud iam workload-identity-pools create <pool> --location=global
gcloud iam workload-identity-pools providers create-aws <provider> --location=global \
  --workload-identity-pool=<pool> --account-id=<aws account id> \
  --attribute-mapping="google.subject=assertion.arn,attribute.aws_role=assertion.arn.contains('assumed-role') ? assertion.arn.extract('{account_arn}assumed-role/') + 'assumed-role/' + assertion.arn.extract('assumed-role/{role_name}/') : assertion.arn" \
  --attribute-condition="attribute.aws_role == 'arn:aws:sts::<aws account id>:assumed-role/<task role name>'"
gcloud iam service-accounts add-iam-policy-binding <name>@<project>.iam.gserviceaccount.com \
  --role=roles/iam.workloadIdentityUser \
  --member="principalSet://iam.googleapis.com/projects/<project number>/locations/global/workloadIdentityPools/<pool>/attribute.aws_role/arn:aws:sts::<aws account id>:assumed-role/<task role name>"
```

The condition names one role, so no other identity of the AWS account gets a token.

## What differs from the Gemini API

- An out of credit Gemini API project answers 402 ("prepayment credits are depleted"). Vertex AI
  bills the project's billing account and has no prepaid balance.
- A model that is new on the Gemini API may come to Vertex AI later, or under `global` first.
  `GET https://aiplatform.googleapis.com/v1beta1/publishers/google/models` lists what the project
  can call.

## Models and prices

What the router knows of, at Vertex AI's list prices (Cloud Billing Catalog, service Vertex AI, SKU
`global`, online; read 2026-12-11), in USD per million tokens:

| Model | Tier (shipped and hosted config) | Input | Output | Cache read |
|---|---|---|---|---|
| `gemini-3.5-flash-lite` | `lite`, first. Behind it: Haiku 5.5 in the shipped config, Azure OpenAI and then Qwen3 235B on Amazon Bedrock in the hosted one | 0.30 | 2.50 | 0.03 |
| `gemini-3.8-flash` | none: named by the client | 1.50 | 7.50 | 0.15 |
| `gemini-3.1-pro-preview` | backup of `standard`, in the hosted config also of `pro`. On these two tiers it answers first when a request forces a tool, which Claude Sonnet 5.5 and Opus 5.5 refuse | 2.00 | 12.00 | 0.20 |

The routing config holds the input and output prices (`*_usd_micro_per_mtok`); the cache read price
lives in billing's price book, which charges. Thinking tokens (`thoughtsTokenCount`) are reported as
`reasoning`, apart from `output`, and billed as output.

## Thinking

`reasoning_effort` of the request becomes `generationConfig.thinkingConfig.thinkingLevel` (Gemini 3
models only; an older model answers 400 to the field):

| `reasoning_effort` | Flash-Lite | Flash, Pro |
|---|---|---|
| `none`, `minimal` | `minimal` | `low` (Vertex AI refuses `minimal` for gemini-3.8-flash) |
| `low`, `medium`, `high` | the same word | the same word |
| absent | `low` when `max_tokens` is under 16,384, else the model's default | the same |

Gemini 3.8 Flash thinks by default, and a grader call with a 4,000 token limit was cut off by its
own thoughts in item 373: send `reasoning_effort` for short structured answers.

## Quota

The project's quota for these models in `global` is the shared one (Cloud Console, IAM & Admin >
Quotas, service Vertex AI; `serviceusage` `consumerQuotaMetrics`): input tokens per minute and per day
per base model are unlimited (`-1`) for `gemini-3.5-flash-lite` and `gemini-3.8-flash`, with no request
per minute cap of the project's own. A 429 there means Google's shared capacity is busy at that
moment, and the next model of the tier answers. Gemini 4 and Claude on Vertex AI have a quota of 0 in
the project (429 at every call); they need a quota request before they can be listed.

