# Earlier live smoke evaluation

Commands below run from the repository root.

### Live evaluation of the shadow compatibility path

Measured on **9 December 2026** using real OpenRouter inference with shadow
bids. OpenRouter's standard chat endpoints do not supply native `/bid` quotes.
Provider offer arrays, threshold-dependent prices and feedback changing future
winners were verified separately in local HTTP integration tests with controlled
quotes.

| Strategy | Exact-match accuracy | Total USD | Average USD | n | Flash Lite / Sonnet answers |
| --- | --- | --- | --- | --- | --- |
| Always Claude Sonnet 4.6 | 100% | 0.0043170 | 0.0001439000 | 30 | 0 / 30 |
| Always Gemini 2.5 Flash Lite | 100% | 0.0000747 | 0.0000024900 | 30 | 30 / 0 |
| `bid:0.7` | 100% | 0.0009182 | 0.0000306067 | 30 | 24 / 6 |
| `bid:0.8` | 100% | 0.0002671 | 0.0000089033 | 30 | 29 / 1 |
| `bid:0.9` | 100% | 0.0003566 | 0.0000118867 | 30 | 28 / 2 |

![Exact-match accuracy against average recorded cost for five strategies](chart.png)

The 150 completed answers cost **$0.0059336** at the configured token rates.
All live testing, including four Python OpenAI SDK checks and an interrupted
earlier run, cost **$0.0088483**, matching provider-reported key usage. The SDK
checks passed for direct requests, auction routing, streaming and feedback.

All strategies answered the same 30 easy questions correctly. Direct Flash Lite
was cheapest on this dataset. This checks live operation; it does not establish
general answer quality, confidence calibration or a routing advantage.

The run started with a fresh database, no warmup and random exploration enabled.
Strategies shared state in the listed order, so repeated prompts could benefit
from earlier feedback. Seven rate-limited Sonnet requests were retried; they
were recorded as failures and affected later shadow confidence. There was no
independent holdout.

See the [CSV](results.csv), [run details](run.json) and
[configuration](benchmark.toml). To repeat, export `OPENROUTER_API_KEY` and
choose an unused database path in the configuration so the run starts fresh.
Start the router:

```sh
cargo run --release --bin bidrouter -- eval/benchmark.toml
```

In another terminal, run all five strategies and generate the chart:

```sh
cargo run --release --bin eval -- --url http://127.0.0.1:18080 \
  --strongest anthropic/claude-sonnet-4.6 --cheapest google/gemini-2.5-flash-lite \
  --warmup 0 --data eval/sample.jsonl
python eval/plot.py
```

The tool writes `eval/results.csv` and prints an aligned table. These commands
replace the local CSV and chart. Random exploration and shared feedback mean
model selections and costs can differ between runs.

By default, strongest and cheapest are proxies chosen by the largest and
smallest sum of configured input and output rates; price is not a quality
measurement. Here, Sonnet is the selected premium baseline, not a demonstrated
quality ranking. The first N warmup rows send feedback but are excluded from each
strategy's results. Every measured `bid:*` row also sends grader feedback.
All strategies use the same router and accumulate learning in the listed order.
Use fresh databases and separate runs for isolated comparisons.

On a 429 response, the evaluator retries the same row up to five times, waiting
2, 4, 8, 16 and 32 seconds. Other HTTP errors stop the run. Retried requests
remain logged by the router and can affect its learned confidence; the final
successful response supplies the row's accuracy and recorded cost.

The grader matches the final number, or a short answer after normalising
whitespace, punctuation and case. Thirty tiny examples check the workflow;
they cannot establish routing quality. To use
[GSM8K](https://github.com/openai/grade-school-math), obtain its JSONL and convert
the question and final answer:

```python
import json
with open("gsm8k.jsonl") as source, open("eval/gsm8k.jsonl", "w") as target:
    for line in source:
        row = json.loads(line)
        answer = row["answer"].rsplit("####", 1)[-1].strip()
        target.write(json.dumps({"prompt": row["question"], "answer": answer}) + "\n")
```

Record the config, dataset, database starting state, model versions and run
order alongside any published results. Hosted models without a `/bid` endpoint
exercise the shadow path. Live testing of provider estimates requires providers
that supply quotes and outcomes that can be rated.
