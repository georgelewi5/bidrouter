# Bid protocol v0

## Why

Inference is usually priced per token. A buyer needs a job done at a stated
confidence, with a price for that job. This protocol lets a provider quote both
before execution. It describes an experiment, including a promise about price;
it does not supply a payment or enforcement system.

## Bid request

The buyer sends `POST {bid_url}` with JSON:

```json
{
  "messages": [{"role": "user", "content": "What is 17 times 3?"}],
  "prompt_vec": [0.0, 0.12, -0.03],
  "in_tokens": 12,
  "max_tokens": 128
}
```

`messages` and `prompt_vec` are optional protocol fields. The example vector is
abbreviated: bidrouter sends all 512 L2-normalised, signed hashed n-gram values,
along with the original messages. Token counts are estimates. Each endpoint
represents one configured model. A provider may decline with HTTP 204.

Bidrouter waits at most 300 ms, including reading the response body. A declined,
unavailable, malformed or expired quote becomes a shadow bid for the same model.

## Bid response

The provider returns HTTP 200 and JSON:

```json
{
  "confidence": 0.88,
  "price_usd": 0.00042,
  "quote_token": "quote-7c6a",
  "expires_at": 1796832000000
}
```

`confidence` is a finite probability from 0 to 1 that the answer will satisfy the
buyer's evaluation. `price_usd` is a finite, non-negative total in US dollars.
`quote_token` is a non-empty opaque string that is safe in an HTTP header.
`expires_at` is Unix time in milliseconds. Use a future value when implementing
the example.

The quote commits the provider to serve this request at `price_usd` if redeemed
before `expires_at`. It must cover the supplied output limit. The token should
bind the quoted request, model, price and expiry; how the provider signs or
stores that commitment is its choice.

## Redeeming

The buyer sends the normal OpenAI chat request to the model's configured
upstream, with `x-bid-quote: <quote_token>`. Every body field is preserved except
`model`, which becomes the configured model id. The provider must recognise its
token and honour the quoted price.

Bidrouter checks expiry when accepting a bid. There is currently no reservation,
renewal or atomic settlement step; a quote could expire while another model is
being tried.

## Honesty

Buyers calibrate each configured model from attempts with known outcomes and
native reported confidence. Bidrouter uses
`ratio = (sum(outcome) + 1) / (sum(reported_confidence) + 1)`, then
`effective_confidence = clamp(reported_confidence * ratio, 0, 1)`.
Overclaiming therefore lowers future effective confidence. Feedback overwrites
replace the old observation.

The Brier score is the mean of `(reported_confidence - outcome)^2`; lower is
better. Bidrouter reports it in startup logs once labelled observations exist.
These are empirical reputation measures, not a proof of truthful bidding.
Reputation belongs to a configured model id; aliases do not share it.

## Open questions

Sending messages to multiple bidders exposes them to multiple providers. A
hashed vector can also reveal information; it is not encryption. A deployment
needs its own rules about which bidders may see which requests.

Collusion and provider identity changes can undermine reputation. The 300 ms
budget favours nearby, responsive providers and has no latency pricing. Price
verification, payment settlement, refunds, quote expiry during fallback, and
disagreements about an evaluator's judgement remain open.
