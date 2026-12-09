# bidrouter

An OpenAI-compatible Rust proxy that routes chat requests through confidence–price reverse auctions.

Providers estimate their chance of satisfying a prompt and quote a price, with
several price/confidence options if they choose. The buyer sets an acceptable
confidence, and the router selects the cheapest qualifying offer. Ratings of
completed answers adjust how much the router trusts each provider's future claims.

```mermaid
flowchart LR
    Request --> Providers["Providers quote price + confidence"]
    Providers --> Scores["Adjust confidence using feedback"]
    Scores --> Auction["Cheapest qualifying offer"]
    Auction --> Upstream["Redeem selected quote"]
    Upstream --> Judge["Optional judge"]
    Judge --> Response
    Response --> Feedback["Buyer rating"]
    Feedback --> Store["Stored outcomes + reputation"]
    Judge --> Store
    Store --> Scores
    Judge -->|failure, at most 3 models| Auction
    Upstream -->|SSE bytes| Response
```

## Quickstart

Install stable Rust, then:

```sh
cp bidrouter.example.toml bidrouter.toml
export OPENROUTER_API_KEY="your-key"
cargo run
```

This quickstart uses shadow estimates for ordinary hosted models. For provider
quotes, configure a model's `bid_url` and its OpenAI-compatible `upstream`; the
native provider entry shows the required fields. Remove the Ollama model entry
if you do not run Ollama locally. Every model needs both token prices for its
shadow fallback. Those fallback prices are configured manually.

The default config is `bidrouter.toml`; pass a different path as the binary's
first argument. `cargo build --release` builds `target/release/bidrouter` and the
separate `target/release/eval` tool.

For the Python examples and plotting:

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install openai matplotlib
```

```python
from openai import OpenAI
client = OpenAI(base_url="http://localhost:8080/v1", api_key="unused")
response = client.chat.completions.with_raw_response.create(
    model="bid:0.9", messages=[{"role": "user", "content": "What is 17 times 3?"}])
print(response.parse().choices[0].message.content)
print(response.headers["x-bid-id"])
```

Submit feedback using the printed id:

```sh
curl -i http://localhost:8080/v1/feedback \
  -H 'content-type: application/json' \
  -d '{"id":"replace-with-x-bid-id","ok":true}'
```

### HTTP behaviour

`POST /v1/chat/completions` accepts the OpenAI chat body. Every field passes
through unchanged except `model`. Use `bid` for the configured threshold,
`bid:0.9` for an explicit threshold, or a configured model id for a direct,
logged request. Explicit thresholds must satisfy `0 < t <= 1`; invalid values
and unknown models return 400. `GET /v1/models` lists the configured models and
the synthetic `bid` model, with extra pricing metadata for evaluation.

Non-streaming replies preserve the upstream JSON body and status. Response
headers are:

| Header | Meaning |
| --- | --- |
| `x-bid-id` | Request UUID for feedback |
| `x-bid-winner` | Last model tried, including when all attempts failed |
| `x-bid-table` | All offers, cheapest first: `model=effective_confidence/cost;...`; a model may appear several times |
| `x-bid-attempts` | Number of models tried |
| `x-bid-cost-usd` | Total recorded cost across attempts, used by `eval` |

Costs use returned token usage and configured rates, or the native quote. If
usage is absent, the bid's estimate is used. Errors without usage have recorded
cost zero; an upstream could still have charged for work that was not reported.
For direct requests the table contains a single entry with confidence `1.00`,
indicating the caller's explicit choice.

On a 5xx, transport failure, invalid upstream JSON or failed JSON judgement,
the router tries the next model's selected offer, up to three attempts. Other
HTTP errors are returned directly when their bodies are valid JSON. After exhaustion, the last
response is returned, including a 200 body if the last answer failed a judge.
Transport and JSON decoding errors produce a 502 JSON error.

`stream: true` forwards the first selected response's bytes and content type
directly. Streams have no judging or fallback, including on a 5xx; their
outcome remains unknown until feedback and their cost remains an estimate.
`POST /v1/feedback` updates only the last attempt for the id, returns 204, and
returns 404 for an unknown id. Repeating feedback overwrites its previous value.

## How bidding works

### Provider offers

A provider receives the prompt and estimates how likely its answer is to
satisfy the buyer. That confidence is its prediction for this job. It can
return one quote or an array of alternatives, such as:

| Offer | Provider confidence | Price for this job |
| --- | ---: | ---: |
| Budget | 50% | $0.0001 |
| Standard | 80% | $0.0003 |
| Careful | 95% | $0.0008 |

These are illustrative offers. For a new provider, `bid:0.5` selects Budget,
`bid:0.8` selects Standard, and `bid:0.9` selects Careful, assuming no competing
provider has a cheaper qualifying offer. A lower threshold permits cheaper
options when providers offer them. Each quote token identifies the execution
option the provider must deliver.

Here 50% means an estimated chance that the completed answer will be rated
acceptable. The buyer's feedback supplies that judgement.

A model with `bid_url` receives the original messages, hashed vector and token
estimates concurrently with the other bidders. Its 300 ms quote deadline
includes the response body. A response can be a single quote or a non-empty
array. Declines, timeouts and any invalid offer cause a shadow fallback for that
model. A winning quote is forwarded as `x-bid-quote`.
See [Bid protocol v0](SPEC.md) for the JSON format.

All offers compete using their feedback-adjusted confidence. Among qualifying
offers, the cheapest wins; equal prices prefer higher confidence. If none
qualifies, the highest-confidence offer wins. The router retains the best-ranked
offer per model for fallback, trying at most three different models. Other
offers from the same model are not executed or rated.

### Feedback and provider reputation

After receiving an answer, the buyer rates it through `/v1/feedback`:
`ok: true` means satisfactory and `ok: false` means unsatisfactory. This binary
rating updates the provider's reputation immediately. The selected offer's
original confidence is stored alongside the outcome, so the router can compare
what the provider predicted with what the buyer experienced.

For provider attempts with known outcomes:

```text
ratio = (sum(outcome) + 1) / (sum(reported_confidence) + 1)
effective_confidence = clamp(reported_confidence * ratio, 0, 1)
```

The Brier score is `mean((reported_confidence - outcome)^2)`. As an arithmetic
illustration, ten reports of 0.9 with four successes give a ratio of 0.5, an
effective next confidence of 0.45, and a Brier score of 0.49. The startup log
would include `model=provider/model calibration_ratio=0.5 brier=Some(0.49)`.
An unlabelled model logs `brier=None`. Feedback overwrites also correct its
reputation totals. With no rated outcomes, the correction ratio is 1, so the
router initially uses the provider's estimate as given. Reputation is currently
shared across all offers for a configured model id.

### Shadow bids for providers without a bid endpoint

A shadow bidder estimates a price and confidence locally when no provider quote
is available. This lets ordinary OpenAI-compatible endpoints participate.

The last user message and system messages, truncated together to 4,000 Unicode
characters, become signed FNV-1a word unigram and bigram counts in 512 buckets,
then are L2-normalised. Text content from multimodal messages is included;
images are not embedded. Only the 2,048 little-endian vector bytes and attempt
data reach SQLite. Raw prompts and response text are never stored there.

Each model takes its 20 nearest labelled neighbours, keeping similarities above
0.1. With its configured Beta prior, default `[1, 1]`, it computes:

```text
alpha = prior_successes + sum(similarity * outcome)
beta  = prior_failures  + sum(similarity * (1 - outcome))
```

With `explore = true`, shadow confidence is one Thompson sample from
`Beta(alpha, beta)`. Otherwise it is the posterior mean `alpha / (alpha + beta)`.
The RNG seed is injectable for tests. This exploration setting applies only to
shadow bids; provider estimates use the reputation correction above.

Input tokens are approximated as the character count of the serialised
messages divided by four. Expected output is the median known output length
among the model's last 200 successful attempts, rounded down for an even-sized
median; it defaults to `max_completion_tokens`, `max_tokens`, or 500. These
counts are multiplied by the configured prices per million tokens.

## Extending

Add a struct in `bidders.rs` implementing the existing boxed-future trait:

```rust
struct FixedBidder;
impl Bidder for FixedBidder {
    fn model(&self) -> &str { "local/model" }
    fn bid<'a>(&'a self, _request: &'a BidRequest) -> BidFuture<'a> {
        Box::pin(async { Ok(vec![Bid {
            model: "local/model".into(), confidence: 0.85, cost_usd: 0.0002,
            quote: None, reported_conf: None,
        }]) })
    }
}
```

Register it in `Ctx::new` with `bidders.push(Box::new(FixedBidder))`, replacing
the default bidder for that configured model id. Upstream settings and prices
still come from the model's config. A bidder returns a vector so it can offer
several price/confidence options.

Add a judge in `judges.rs`, then one entry in the `judges` vector in `main.rs`:

```rust
struct NonEmpty;
impl Judge for NonEmpty {
    fn judge(&self, _request: &ChatRequest, response: &Value) -> Option<bool> {
        response["choices"][0]["message"]["content"].as_str()
            .map(|content| !content.trim().is_empty())
    }
}
```

The built-in `JsonValid` activates for `json_object` and `json_schema` response
formats and checks that each choice's text parses as JSON. It checks syntax;
it does not validate the supplied JSON Schema. Other requests remain unlabelled
until thumbs feedback. Any judge returning `Some(false)` triggers fallback.

## Results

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

![Exact-match accuracy against average recorded cost for five strategies](eval/chart.png)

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

See the [CSV](eval/results.csv), [run details](eval/run.json) and
[configuration](eval/benchmark.toml). To repeat, export `OPENROUTER_API_KEY` and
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

## Limitations

- The in-memory index scans and sorts labelled records. Roughly 100,000 records
  is a reasonable small-deployment ceiling, rather than a measured guarantee;
  vectors alone occupy about 200 MB. Replace `Store::neighbours` with an ANN
  index keyed by model and update it on feedback to grow beyond this.
- The token estimate ignores tokeniser differences, image costs, cache rates
  and reasoning-token pricing. Recorded costs are estimates, not invoices.
- Streams have no fallback or judging, and the upstream timeout is 60 seconds
  for the whole response, including a stream.
- Providers start with their own confidence claims; feedback supplies the
  evidence used to adjust them. The correction is an aggregate per model,
  without separate calibration by prompt type or offer level. Shadow bidders
  start from configured priors. Neither path guarantees achieved accuracy.
- SQLite and index work run synchronously under short locks. This reference
  favours clarity over high request throughput.
- Native bidders see the messages before they win. Hashing is lossy and is not
  a privacy guarantee. Reputation is per model id, and settlement is open.
- The proxy has no authentication. The default listener is local.

## Development

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

The integration tests bind ephemeral localhost ports. Tests cover selection,
vectors, seeded sampling, feedback learning, SQLite restart and median output,
JSON judging, fallback, response headers, field preservation, SSE, provider
offer arrays, threshold-dependent prices and feedback changing future winners.
Formatting uses 120 columns with ordinary small Rust literals kept together.

## Related work

- [RouteLLM (LMSYS)](https://github.com/lm-sys/RouteLLM) learns preference-based
  routers; bidrouter compares providers' per-job price/confidence quotes and
  adjusts trust using buyer feedback.
- [Liquid Inference (Architect)](https://liquidinference.ai/) runs provider price
  competition for inference; bidrouter adds an explicit success-confidence
  threshold across configured models and provider-independent shadow bids.
- [Error-Aware Reverse Auction Mechanism for Large Language Model Routing
  (2026)](https://arxiv.org/abs/2608.12719) analyses prediction and evaluation
  errors and incentive properties; bidrouter uses a smaller empirical selection
  and calibration rule.
- [Truthful Reverse Auctions for Adaptive Selection via Contextual Multi-Armed
  Bandits (AAMAS 2026)](https://arxiv.org/abs/2602.14476) develops truthful mechanisms
  with contextual online learning; bidrouter provides a runnable HTTP reference
  with a simple reputation correction and open settlement questions.
