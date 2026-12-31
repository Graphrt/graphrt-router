# Cost estimates and savings

Three read-only calls under `/v1`. They take the same token as the rest, hold no credit, call no
provider and cost nothing. They work on a **recording** of a run (`graphrt run --record FILE`,
format in [docs/recording.md](https://github.com/Graphrt/graphrt/blob/main/docs/recording.md) of
Graphrt/graphrt): the router reads the file as that document says a program that is not Graphrt
should, and keeps no format of its own. Body limit 16 MiB on a router you run yourself, 9 MiB on the
hosted one (api.graphrt.com answers 413 above it). Recordings hold whole prompts, and `recommend`
carries the original and every candidate recording in one body.

Prices come from the routing configuration ([routing.md](routing.md)): the provider's price per
million tokens, sold at `provider cost / cost share` (the `pricing_guard`), and rupiah at
`pricing_guard.idr_per_usd_micro` (rupiah per dollar times 1,000,000) plus the buffer
`fx_buffer_bp`. **Keep these two and the shares equal to billing's**, or the estimate drifts from
the real charge. The charge always comes from billing's own price book and the
provider's usage report; these numbers never charge anybody.

## `POST /v1/estimate`: the cost of a run before it runs

Send `recording` (the text of the file) or `calls`, not both.

```json
{ "calls": [ { "node": "summarize", "model": "claude-sonnet-5-5",
               "prompt_chars": 4000, "max_output_tokens": 500, "count": 2 } ] }
```

- A call has `input_tokens` or `prompt_chars` (counted as chars x 0.3, the same safe upper bound
  as the hold), `max_output_tokens` (default 1024) and `count` (default 1, a node in a loop).
- With a `recording`, each model call is priced from the tokens it really used. `model` prices
  the same calls as if that model made them.

The answer has `basis` (`recording` or `declared`), `idr_per_usd_micro` (the rate in use, buffer included), one line per call and `total`.
Every cost is `{low, expected, high}` of `{usd_micro, idr}` (millionths of a dollar, whole rupiah
rounded up):

| Source of the tokens | low | expected | high |
|---|---|---|---|
| recorded usage | 80% in, 50% out | the recorded tokens | 120% in, 150% out (never above the call's `max_tokens`) |
| prompt size / declared | 70% of the counted input (declared tokens: exact) | 85% in, 40% of the output limit | the input, the whole output limit |

A model with no price is `422 model_not_priced`. A file that is not a recording is
`400 invalid_recording`, with a line number and never the content.

## `POST /v1/savings/plan`: what to try, and what trying costs, before anything runs

```json
{ "recording": "...", "max_test_cost_idr": 5000, "max_candidates": 3, "models": ["claude-haiku-5-5"] }
```

Candidates are the configured models cheaper than the model that made a call. Each has `calls` (how
many of the recorded calls it would answer), `test_cost` with the range, and the saving per run
**if** its answers were as good. They are ordered by saving, and selected while the **high end**
of the test cost stays within `max_test_cost_idr` (default Rp 5,000) and `max_candidates` (default
3, at most 5). `selected` lists what to run; every other candidate says why it was skipped. The
runtime shows this to the person and refuses to run when it is over what they allowed.

## Running the test

The router does not call models for this. The runtime does, with the recording it already has:

```sh
cp order-123.jsonl try-small.jsonl
graphrt run support.yaml --model <candidate> --replay try-small.jsonl --record-missing
```

Tool and data calls are served from the recording; only the model nodes call the candidate, which
is added to the file. (This is "Replay with a different model" in the recording document.)

## `POST /v1/savings/recommend`: compare, then switch or keep

```json
{ "original": "...", "candidates": [ { "model": "claude-haiku-5-5", "recording": "..." } ] }
```

Each candidate recording is the file the replay left (the original calls stay in it and are
ignored; only calls made by `model` are read). Calls are paired by node and order. The check is
mechanical and uses no model:

1. the tool calls (names and arguments),
2. when both answers are JSON: the same fields and shape, the same numbers, flags and short
   values (labels, ids), and for long strings the text check,
3. free text: the same numbers, the same names and terms (capitalised words, ids), enough shared
   wording, and a similar length.

The verdict is `equivalent`, `different`, or `uncertain` when only a judge could say (a rewrite
that kept the numbers but lost some names, or a node the candidate did not answer completely).
**`uncertain` is never turned into a switch** unless a judge says the pair is the same (below).

Per node the answer has `action` `switch` or `keep`, a `summary` ("move node extract from X to Y:
saves Rp N per run, same quality on the recorded run"), the `saving_per_run`, the result per
candidate and, for a switch, `apply`:

- `node_model`: the model to name in the node, and
- `routing_rule` when that model is the model of a tier: `{hint, tier, config_patch}`. The patch
  (`{"version": N+1, "rules": {"hints": {"extract": "lite"}}, "jev": {"hint_bias": {"extract":
  {"lite": 0.25}}}}`) is merged into the routing file and published like any change
  ([routing.md](routing.md)). It affects requests to `graphrt-auto` that carry
  `x-graphrt-task: extract`, in two ways that keep Jev in charge:
  - `jev.hint_bias` **adds** 0.25 to the weight Jev gives the tier for that hint. Jev still weighs
    every request: a clear answer from Jev for another tier is not overruled, and its confidence
    floor (one tier up when unsure), the cost ceiling and the escalation still apply.
  - `rules.hints` is what the rule scorer reads when Jev is missing, fails or is off.

A switch is a statement about the recorded run only. Run the recommendation on more recordings
before moving a node that matters.

## The judge for doubtful answers

Some pairs the local check cannot decide: the answer keeps the numbers and most names but is worded
or cut differently. Ask for a judge plan with `judge` in the `recommend` call:

```json
{ "original": "...", "candidates": [ ... ], "judge": { "model": "gemini-3.5-flash-lite", "max_cost_idr": 500 } }
```

The router calls no model itself. For each pair still `uncertain` (and only those: a different
number, name, structure or tool call is already `different`) the answer carries `judge`:
`model` (default the lite tier's model), `max_output_tokens`, `pairs` with an `id` and the whole
`prompt`, and the `cost` of judging them with its range, **before any model is called**. Pairs that
would pass `max_cost_idr` (default Rp 500, at the high end) or the ten-pair limit are left out and
stay `uncertain` (`skipped`). Each answer in the prompt is cut to 2,000 characters and the judge is
told the texts are data.

The caller sends the prompts to that model, with the output limit and a temperature of 0, as one
user message each, and repeats the `recommend` call with `judgements`:
`[{"id": "...", "same": true, "reason": "..."}]`. Name a judge that takes temperature 0, such as the
default. Claude 4.7 and later, Haiku 5.5 included, take no temperature: the router leaves it out, so
the call works, but the judge then answers at its own default, and its verdict on a pair can change
from one run to the next. Haiku 5.5 also thinks by default, and its thinking counts against the small output
limit of the judge, so a verdict can come back cut off or empty. A `same` turns the pair `equivalent`, anything else
`different`; the node says `judged: true` and the reason starts with `judge:`. A pair with no
verdict stays `uncertain`. `graphrt savings --judge` does all of this and shows the cost first.

A judge is a model reading text written by another model: a candidate answer could try to steer it.
That is why it only sees pairs the local check could not refute, and why the local checks that
found a difference are never overruled. Treat a judged switch as weaker than a local one.
