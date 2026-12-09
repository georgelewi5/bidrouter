# Router reference

See the [README](../README.md) for setup and [SPEC.md](../SPEC.md) for the provider contract.

## Configuration

The default config is `bidrouter.toml`. Pass a different file as the binary's
first argument:

```sh
cargo run --locked -- bidrouter.provider.example.toml
```

The [ordinary inference example](../bidrouter.example.toml) uses OpenRouter.
Every model needs finite, non-negative input and output token prices for shadow
estimates and direct requests. A model can override the shared `upstream` and
`api_key_env` settings.

For example, add this entry if you already run Ollama with this model installed:

```toml
[[model]]
id = "llama3.1:8b"
upstream = "http://localhost:11434/v1"
api_key_env = ""
input_per_mtok = 0.0
output_per_mtok = 0.0
```

An empty `api_key_env` disables the execution bearer header for that model.
The example provider addresses must be replaced before using its configuration.
Release builds produce `target/release/bidrouter` and `target/release/eval`.

## HTTP API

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

## Python client

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install openai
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

## Provider configuration

Each configured model has a `bid_url` for quotes and an `upstream` for execution.
The router queries bid endpoints concurrently, compares their offers and sends
the winning token to that provider's `/chat/completions` endpoint. Providers
control how they estimate confidence and which execution options they offer.

[bidrouter.provider.example.toml](../bidrouter.provider.example.toml) is a complete
configuration template. Replace its placeholder addresses and model id with
those supplied by a cooperating provider:

```toml
[[model]]
id = "provider/model-x"
bid_url = "https://provider.example/bid"
upstream = "https://provider.example/v1"
api_key_env = "PROVIDER_API_KEY"
input_per_mtok = 1.00
output_per_mtok = 3.00
```

The token rates above are illustrative and used only for shadow estimates and
direct requests; a native offer supplies its own total price for the job.
`PROVIDER_API_KEY` authenticates execution. Bid requests currently send no
authentication header, so an authenticated quote API needs an agreed extension.
The example domains are placeholders; copying this configuration alone does
not connect a real bidder.

A provider needs to implement:

1. **Quote:** accept `POST {bid_url}` with the prompt and token estimates; return
   one offer, an array of offers or HTTP 204 to decline.
2. **Execute:** accept the normal chat request with `x-bid-quote`, recognise the
   selected execution option and honour its quoted price and expiry.

The router receives the buyer's rating through `/v1/feedback` and adjusts its
local reputation for that model. It does not send ratings back to the provider
or settle payments. See [SPEC.md](../SPEC.md) for exact payloads and open questions.

## Offer selection

All offers compete using their feedback-adjusted confidence. Among qualifying
offers, the cheapest wins; equal prices prefer higher confidence. If none
qualifies, the highest-confidence offer wins. The router retains the best-ranked
offer per model for fallback, trying at most three different models. Other
offers from the same model are not executed or rated.

The threshold is a selection preference, not a guaranteed result: a request
can proceed even when every offer is below it.

## Feedback and reputation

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

## Shadow estimates

A shadow bidder estimates a price and confidence locally when no provider quote
is available. This is a compatibility mechanism: these are the router's
estimates and carry no provider price commitment. Models with a `bid_url`
also use it when quoting fails or the provider declines, so the
current implementation does not enforce a mode requiring provider quotes.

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

## Extending the router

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

## Limitations

- The provider protocol is a draft. Bid requests currently include messages,
  a hashed vector and token estimates, but omit other chat settings such as
  tools and response format. Authenticated quoting, a complete request binding
  and explicit success criteria need agreement before a provider can make
  enforceable quotes for arbitrary chat requests.
- The in-memory index scans and sorts labelled records for each shadow bid.
  Memory and lookup work grow with the labelled history; no throughput or
  deployment-size limit has been benchmarked.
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
