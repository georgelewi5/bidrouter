# Expanded shadow routing evaluation

This experiment measures seven real inference models, then replays their
outcomes through eight router confidence thresholds. It exercises the shadow
compatibility path. None of these models supplied native price/confidence quotes.

See the [aggregate CSV](results.csv), [run record](run.json),
[test measurements](trials.jsonl), [training measurements](warmup.jsonl) and
[chart](chart.png). The repository [README](../../README.md#results) interprets
the results and distinguishes configured-rate estimates from billed usage.

## Questions and grading

The data comes from [GSM8K](https://github.com/openai/grade-school-math), used
under its [MIT licence](GSM8K-LICENSE). A fixed seed of `20261209` selects
40 questions from its training split and 200 from its test split, without
replacement. The sampled order is preserved.

[dataset.json](dataset.json) records source URLs, source file hashes, selected
indices and subset hashes. [train.jsonl](train.jsonl) and [test.jsonl](test.jsonl)
contain only the selected questions and reference answers, without worked
solutions.

Every live call uses temperature 0, an output limit of 256 tokens and this instruction:

> Return only the final numeric answer, without units or explanation.

The final numeric value must equal the reference answer. Commas are ignored
and numbers are compared as decimals. Explanations and currency symbols do not
invalidate an otherwise correct final number. Numeric-only formatting compliance
is reported separately. Truncated responses, errors and missing answers count
as incorrect and remain in the denominator.

This final-number rule follows the original evaluator. It can mistake a matching
last intermediate number for a final answer, so it is not a semantic judge.
This is a constrained generation evaluation; it does not compare each model
at its best reasoning budget.

A preliminary training-only attempt used whole-response matching. It was
discarded when that rule rejected correct numbers inside explanations. The
published run uses final-number grading throughout and fresh databases.
Preliminary calls and diagnostic checks are excluded from the accuracy tables
and included in the reported cost of the whole expansion.

## Feedback and comparison

Each model first answers the same 40 training questions and receives feedback
for every answer. All models use the same `[1, 1]` prior. Shadow exploration is
disabled, so confidence uses the posterior mean rather than a random sample.

The router then stops and each strategy starts from an independent copy of that
training database. Every strategy receives the same 200 test questions in the
same order. Direct baselines use live inference and receive no test feedback.
The test questions never appear in the initial labelled history.

For each auction threshold, the actual Rust router runs against a local replay
server. When it chooses a model, the server returns that model's measured
correctness, finish reason and token usage for the question. It reconstructs an
answer that preserves correctness; it does not need the original response text.
The router receives feedback after each answer, allowing online learning within
that threshold's own history.

There are **1,400 live test answers**, **280 live training answers** and
**1,600 replayed routing decisions**. Replaying the same outcomes controls
variation between model calls and keeps the experiment within the existing
key limit. Auction costs are projections from measured token usage. They are
not additional charges, and auction latency is not measured. This cannot
demonstrate how fresh provider responses or concurrent live routing would behave.

The training cost is reported separately. Copying a shared training history
represents one preparation cost; deploying independent routers would need an
equivalent history or their own preparation.

## Measurements

- **Accuracy:** correct answers divided by all 200 scheduled test questions.
  The intervals are 95% Wilson intervals for each strategy, without a paired
  significance test or adjustment for multiple comparisons.
- **Cost:** direct baseline costs use router cost headers summed across attempts
  and retries at configured token rates. Replay costs are projections using the
  measured token counts of the models selected. Provider key usage is checked
  separately; cached tokens and provider pricing can differ.
- **Latency:** measured only for live baselines, including retries and backoff.
  Router startup is excluded. Several strategies run concurrently, so these are
  observations under this benchmark's load. No live auction latency is claimed.
- **Retries:** HTTP 429 is retried up to five times with waits of 2, 4, 8, 16 and
  32 seconds. Other HTTP errors are counted as failed answers. Rate-limited and
  failed attempts remain in the router's history. The replay server returns
  the final measured status; historical rate-limit retries are not replayed.
- **Model mix:** the last model tried per question, including failed answers.
  A fallback count records questions that tried more than one model.

Both baseline and auction calls use ordinary hosted inference. A `bid:0.9`
setting is a routing threshold, not a promise of 90% measured accuracy. When no
offer meets the threshold, the current router selects the highest confidence.
The dataset, priors and neighbour estimator limit how well shadow confidence
can predict success.

## Reproduce

From the repository root, install stable Rust and Python 3.11 or later. Export
`OPENROUTER_API_KEY`, build the router, then choose fresh output and work paths:

```sh
cargo build --release
python3 eval/benchmark.py \
  --config eval/expanded/benchmark.toml \
  --train-data eval/expanded/train.jsonl \
  --test-data eval/expanded/test.jsonl \
  --output /tmp/bidrouter-gsm8k-results \
  --work-dir /tmp/bidrouter-gsm8k-databases \
  --max-spend-usd 0.85 --workers 4
python3 -m pip install matplotlib
python3 eval/plot.py --results /tmp/bidrouter-gsm8k-results/results.csv
```

The runner refuses to overwrite results and preserves private SQLite databases
and router logs under the work directory. It writes aggregate results and
question-level measurements without response text under the output directory.
`run.json` is marked complete only when every strategy finishes.

The spending guard reserves a conservative token-cost estimate before sending
requests, including possible fallback attempts. Set an appropriate provider key
limit as well: the runner's guard depends on configured prices and reported
usage, so it cannot enforce a provider's billing.

Hosted inference may vary even at temperature 0. Repeated measurements with
more samples and other prompt formats would be needed for broader conclusions.
