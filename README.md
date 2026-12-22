# bidrouter

A draft provider bid protocol and an OpenAI-compatible reference router in Rust.

Check out the explainer: https://georgeclewis.substack.com/p/what-if-ai-models-had-to-bid-for

The idea: providers quote a price and their predicted chance of satisfying a
prompt. Buyers choose how much uncertainty they will accept. The router selects
the cheapest qualifying offer, and buyer ratings adjust how much it trusts
future predictions.

**Experimental.** Quote selection and feedback work against local test
providers. Ordinary inference has been tested live through OpenRouter. A live
integration with a provider implementing the bid protocol is the next step.

## How it would work

A provider can return several options for the same prompt:

| Execution option | Predicted chance of an acceptable answer | Price for the job |
| --- | ---: | ---: |
| Budget | 50% | $0.0001 |
| Standard | 80% | $0.0003 |
| Careful | 95% | $0.0008 |

These are illustrative offers. With no feedback history or competing offers,
`bid:0.5` selects Budget, `bid:0.8` selects Standard and `bid:0.9` selects Careful.
Each quote includes a token identifying the option the provider must deliver.

```mermaid
flowchart LR
    Prompt --> Quotes[Provider price + confidence offers]
    Quotes --> Selection[Adjust confidence and select an offer]
    Selection --> Answer[Redeem quote and return answer]
    Answer --> Rating[Buyer rating]
    Rating --> History[Stored feedback]
    History --> Selection
```

Confidence is the provider's prediction that the buyer will find the answer
acceptable. An unsatisfactory rating reduces trust in that provider's future
claims. The current correction is shared across all offers for a model.

If no offer reaches the threshold, the router uses the highest confidence
available. The threshold is a selection preference; achieved accuracy depends
on the providers and feedback.

The [protocol](SPEC.md) defines quote requests, offer arrays and redemption.
The [design notes](docs/DESIGN.md) explain the choices and unresolved questions.

## Try the reference router

Install stable Rust. To exercise provider offers and feedback using a local
HTTP fixture, with no API key:

```sh
git clone https://github.com/georgelewi5/bidrouter.git
cd bidrouter
cargo test --locked provider_offers_follow_threshold_feedback_and_model_fallback
```

### Use ordinary inference endpoints

The compatibility path generates **shadow estimates locally** for providers
without a bid endpoint. These estimates carry no provider price commitment.

```sh
cp bidrouter.example.toml bidrouter.toml
export OPENROUTER_API_KEY="your-key"
cargo run --locked
```

The example config uses two hosted models. Requests spend provider credit;
check model availability and update the manually configured token prices before
use. Credentials come from the named environment variable.

In another terminal:

```sh
curl -i http://127.0.0.1:8080/v1/chat/completions \
  -H 'content-type: application/json' \
  -d '{"model":"bid:0.8","messages":[{"role":"user","content":"What is 17 times 3?"}]}'
```

The response headers identify the winner and the request's `x-bid-id`. Use that
id to rate the answer:

```sh
curl -i http://127.0.0.1:8080/v1/feedback \
  -H 'content-type: application/json' \
  -d '{"id":"replace-with-x-bid-id","ok":true}'
```

You can also select a configured model directly by its id or use an OpenAI SDK
with `base_url="http://127.0.0.1:8080/v1"`. See the
[router reference](docs/REFERENCE.md) for configuration, headers, streaming and
Python examples. A cooperating provider can start with the
[provider configuration template](bidrouter.provider.example.toml).

## Results

Seven models answered 200 GSM8K test questions each, after 40 training questions
per model. The model baselines used live inference; auction rows replayed those
measured outcomes through the Rust router with feedback after each answer.

| Strategy | Final-number exact match | Average USD | Measurement |
| --- | ---: | ---: | --- |
| Always Gemini 2.5 Flash Lite | 31.0% | 0.0000090320 | Live |
| Always Qwen3 30B A3B Instruct | 62.0% | 0.0000201080 | Live |
| `bid:0.5` | 66.5% | 0.0000715597 | Replay |
| `bid:0.6` | 86.0% | 0.0007654714 | Replay |
| Always Claude Sonnet 4.6 | 97.5% | 0.0012436350 | Live |
| `bid:0.7` through `bid:0.99` (six tested thresholds) | 97.5% | 0.0012436350 | Replay |

Costs use configured token rates; replay costs are projections. These are
selected rows from the [full results](docs/RESULTS.md), which include all seven
baselines, eight thresholds, confidence intervals, latency, reliability and
reproduction links.

**The upper six thresholds selected Sonnet for every question.** The current
shadow estimator did not produce additional cost/accuracy choices there.
This benchmark covers one maths dataset under a 256-token output limit and
does not validate provider confidence claims or live quote prices.

## Boundaries

- The provider protocol needs a cooperating provider. Authenticated quoting,
  complete request binding, price enforcement and settlement remain open.
- The proxy has no authentication and listens on localhost by default.
- Streaming forwards bytes with no judging or fallback. Feedback supplies its
  outcome; recorded stream costs remain estimates.
- Bid endpoints receive prompt messages before selection. Hashed vectors are
  lossy representations and provide no privacy guarantee.

See the [reference](docs/REFERENCE.md#limitations) for implementation limits and
[design notes](docs/DESIGN.md#next-useful-experiment) for the next validation.

## Development and licence

[Development guide](docs/DEVELOPMENT.md) · [Provider protocol](SPEC.md) ·
[Full evaluation](docs/RESULTS.md)

[MIT licensed](LICENSE). The bundled GSM8K questions retain their
[original licence](eval/expanded/GSM8K-LICENSE).
