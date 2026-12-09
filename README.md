# bidrouter

An OpenAI-compatible Rust proxy that routes chat requests through confidence–price reverse auctions.

Each configured model bids an expected cost and a probability of a satisfactory answer.
Shadow bidders estimate these from local outcomes, so providers can participate immediately.
Feedback updates future bids, and providers can opt into quoting for themselves.

```mermaid
flowchart LR
    Request --> Bidders["Shadow / native bidders"]
    Bidders --> Auction["Cheapest qualifying bid"]
    Auction --> Upstream
    Upstream --> Judge["JSON judge"]
    Judge --> Response
    Judge --> Feedback["Outcome / thumbs feedback"]
    Feedback --> Store["SQLite + vector index"]
    Store --> Bidders
    Judge -->|failure, at most 3 attempts| Auction
    Upstream -->|SSE bytes| Response
```

## Quickstart

Install stable Rust, then:

```sh
cp bidrouter.example.toml bidrouter.toml
export OPENROUTER_API_KEY="your-key"
cargo run
```

Remove the Ollama model entry if you do not run Ollama locally. The native
provider entry is commented out until you have a real `/bid` endpoint. Every
model, including a native bidder, needs both prices for its shadow fallback.
Prices are configured manually and are not fetched from providers.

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
| `x-bid-table` | All bids, cheapest first: `model=confidence/cost;...` |
| `x-bid-attempts` | Number of models tried |
| `x-bid-cost-usd` | Total recorded cost across attempts, used by `eval` |

Costs use returned token usage and configured rates, or the native quote. If
usage is absent, the bid's estimate is used. Errors without usage have recorded
cost zero; an upstream could still have charged for work that was not reported.
For direct requests the table contains a single entry with confidence `1.00`,
indicating the caller's explicit choice.

On a 5xx, transport failure, invalid upstream JSON or failed JSON judgement,
the router tries the next bid, up to three attempts. Other HTTP errors are
returned directly when their bodies are valid JSON. After exhaustion, the last
response is returned, including a 200 body if the last answer failed a judge.
Transport and JSON decoding errors produce a 502 JSON error.

`stream: true` forwards the first selected response's bytes and content type
directly. Streams have no judging or fallback, including on a 5xx; their
outcome remains unknown until feedback and their cost remains an estimate.
`POST /v1/feedback` updates only the last attempt for the id, returns 204, and
returns 404 for an unknown id. Repeating feedback overwrites its previous value.

## How bidding works

### Shadow bids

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

With `explore = true`, confidence is one Thompson sample from
`Beta(alpha, beta)`. Otherwise it is the posterior mean `alpha / (alpha + beta)`.
The RNG seed is injectable for tests. A sampled confidence is an exploration
score; the threshold does not guarantee an achieved accuracy.

Input tokens are approximated as the character count of the serialised
messages divided by four. Expected output is the median known output length
among the model's last 200 successful attempts, rounded down for an even-sized
median; it defaults to `max_completion_tokens`, `max_tokens`, or 500. These
counts are multiplied by the configured prices per million tokens.

Among bids clearing the threshold, the cheapest wins; equal prices prefer
higher confidence. If none clears it, the highest-confidence bid wins.
Fallbacks apply the same order, with stable model-id ordering for exact ties.

### Native bids and reputation

A model with `bid_url` receives the original messages, hashed vector and token
estimates concurrently with the other bids. Its 300 ms quote deadline includes
the response body. Declines, timeouts, bad JSON, invalid numbers, invalid quote
tokens and expired quotes use that model's shadow bidder. A winning quote is
forwarded as `x-bid-quote`. See [Bid protocol v0](SPEC.md).

For native attempts with known outcomes:

```text
ratio = (sum(outcome) + 1) / (sum(reported_confidence) + 1)
effective_confidence = clamp(reported_confidence * ratio, 0, 1)
```

The Brier score is `mean((reported_confidence - outcome)^2)`. As an arithmetic
illustration, ten reports of 0.9 with four successes give a ratio of 0.5, an
effective next confidence of 0.45, and a Brier score of 0.49. The startup log
would include `model=provider/model calibration_ratio=0.5 brier=Some(0.49)`.
An unlabelled model logs `brier=None`. Feedback overwrites also correct its
reputation totals.

## Extending

Add a struct in `bidders.rs` implementing the existing boxed-future trait:

```rust
struct FixedBidder;
impl Bidder for FixedBidder {
    fn model(&self) -> &str { "local/model" }
    fn bid<'a>(&'a self, _request: &'a BidRequest) -> BidFuture<'a> {
        Box::pin(async { Ok(Bid {
            model: "local/model".into(), confidence: 0.85, cost_usd: 0.0002,
            quote: None, reported_conf: None,
        }) })
    }
}
```

Register it in `Ctx::new` with `bidders.push(Box::new(FixedBidder))`, replacing
the default bidder for that configured model id. Upstream settings and prices
still come from the model's config.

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

Provider benchmarks have not been run. The table and chart below are pending
real measurements.

| Strategy | Accuracy | Total USD | Average USD | n |
| --- | --- | --- | --- | --- |
| Always strongest | pending | pending | pending | — |
| Always cheapest | pending | pending | pending | — |
| `bid:0.7` | pending | pending | pending | — |
| `bid:0.8` | pending | pending | pending | — |
| `bid:0.9` | pending | pending | pending | — |

**Chart:** pending. `eval/plot.py` creates `eval/chart.png` from a real run.

With the router running:

```sh
cargo run --bin eval
python eval/plot.py
```

The tool runs all five strategies over `eval/sample.jsonl`, writes
`eval/results.csv`, and prints an aligned table. Override the baseline models
explicitly when comparing quality:

```sh
cargo run --bin eval -- --url http://127.0.0.1:8080 \
  --strongest anthropic/claude-sonnet-4 --cheapest google/gemini-2.5-flash \
  --warmup 5 --data eval/sample.jsonl
```

By default, strongest and cheapest are proxies chosen by the largest and
smallest sum of configured input and output rates; price is not a quality
measurement. The first N warmup rows send feedback but are excluded from each
strategy's results. Every measured `bid:*` row also sends grader feedback.
All strategies use the same router and accumulate learning in the listed order.
Use fresh databases and separate runs for isolated comparisons.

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
order alongside any published results. The current checks use a fake upstream
to verify the Python client, feedback, CSV and plot pipeline; those outputs are
not provider benchmarks.

## Limitations

- The in-memory index scans and sorts labelled records. Roughly 100,000 records
  is a reasonable small-deployment ceiling, rather than a measured guarantee;
  vectors alone occupy about 200 MB. Replace `Store::neighbours` with an ANN
  index keyed by model and update it on feedback to grow beyond this.
- The token estimate ignores tokeniser differences, image costs, cache rates
  and reasoning-token pricing. Recorded costs are estimates, not invoices.
- Streams have no fallback or judging, and the upstream timeout is 60 seconds
  for the whole response, including a stream.
- Cold-start confidence comes from priors. Outcomes, hashed n-grams and a
  simple Beta posterior do not establish semantic correctness or calibration.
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
JSON judging, fallback, response headers, field preservation, SSE and native
bid calibration and failure cases. Formatting uses 120 columns with ordinary
small Rust literals kept together.

Rust line counts, including blank lines and excluding each final `#[cfg(test)]`
module:

| File | Lines |
| --- | ---: |
| `src/main.rs` | 210 |
| `src/auction.rs` | 174 |
| `src/bidders.rs` | 184 |
| `src/judges.rs` | 25 |
| `src/store.rs` | 148 |
| `src/embed.rs` | 30 |
| `src/bin/eval.rs` | 130 |
| **Total** | **901** |

## Related work

- [RouteLLM (LMSYS)](https://github.com/lm-sys/RouteLLM) learns preference-based
  routers; bidrouter estimates confidence from local neighbour outcomes and
  compares per-job bids.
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
