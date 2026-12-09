# Bid protocol v0

**Status: draft proposal with a buyer-side reference implementation.** Native
quoting and redemption have been tested with controlled HTTP providers. The
published live inference run used router-generated shadow estimates; it did
not use a provider implementing this protocol.

## Why

Inference is usually priced per token. A buyer needs a job done at a stated
confidence, with a price for that job. The provider estimates its chance of
satisfying the prompt and can offer several execution options at different
prices and confidence levels. Buyer ratings of completed answers then adjust
the trust placed in future estimates. This protocol includes a price commitment;
payment and enforcement are open.

## Participants and endpoints

- **Provider:** operates a quote endpoint at the configured `bid_url` and an
  OpenAI-compatible inference endpoint at `{upstream}/chat/completions`.
  Both must recognise the same quote tokens and execution options.
- **Router:** queries configured providers, adjusts confidence from its own
  feedback history, selects an offer and redeems it with the provider.
- **Buyer:** supplies the prompt and acceptable confidence, then rates the
  result through the router's `/v1/feedback` endpoint.

`/bid` is a suggested provider path; `bid_url` can name any URL. It is not an
endpoint hosted by the buyer's router. Provider discovery is manual through
configuration. Implementing ordinary chat completions alone does not implement
this protocol.

Buyer ratings currently stay in the router's local store. There is no provider
feedback webhook, shared reputation service or payment API in this draft.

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

`max_tokens` uses the chat request's `max_completion_tokens`, then `max_tokens`,
then a default of 500. This default is a quote estimate; the router does not add
an output limit to the execution body when the buyer omitted one. The provider
must enforce the agreed output allowance when redeeming its token.

The current router sends no authentication header to `bid_url`. The configured
API key is used only for inference. Providers requiring authenticated quoting
need an agreed protocol extension.

The payload does not yet include the full chat request: fields such as tools,
response format, temperature and stream settings are omitted. The provider must
agree on supported request types and acceptance criteria with the buyer; the
current protocol has no dedicated evaluation-rubric field. A general integration
needs a complete request representation or binding before quotes can cover
arbitrary execution settings.

Bidrouter waits at most 300 ms, including reading the response body. A declined,
unavailable, malformed or expired quote becomes a shadow bid for the same model.
Models without `bid_url` always use shadow estimates. These estimates are made
by the router and carry no provider price commitment. The implementation does
not currently offer a mode requiring native quotes.

## Bid response

The provider returns HTTP 200 with one quote or a non-empty array of quotes:

```json
[
  {
    "confidence": 0.5,
    "price_usd": 0.0001,
    "quote_token": "budget-7c6a",
    "expires_at": 1796947200000
  },
  {
    "confidence": 0.9,
    "price_usd": 0.0008,
    "quote_token": "careful-7c6a",
    "expires_at": 1796947200000
  }
]
```

`confidence` is the provider's estimate, as a finite probability from 0 to 1,
that the completed answer will satisfy the buyer's evaluation. A 0.5 offer
predicts a 50% chance of a satisfactory answer for this prompt. `price_usd` is a
finite, non-negative total in US dollars. `quote_token` is a non-empty opaque
string safe in an HTTP header and unique within this response. `expires_at` is
Unix time in milliseconds. Set a future expiry when implementing the example.

Each quote token identifies its execution option, for example a different model
configuration or compute allowance. The router compares every offer using
confidence adjusted by feedback. It selects the cheapest qualifying offer,
breaking price ties by confidence; if none qualifies, it selects the highest
confidence. A lower buyer threshold can admit cheaper options. An empty array
or any invalid, duplicated or expired offer rejects the whole response and
uses that model's shadow bid.

The threshold is a selection preference; the highest-confidence fallback can
execute below it. Neither the provider's estimate nor the router's correction
guarantees a satisfactory answer.

The quote commits the provider to serve this request at `price_usd` if redeemed
before `expires_at`. It must cover the supplied output limit. The token should
bind the quoted request, model, execution option, price and expiry; how the
provider signs or stores that commitment is its choice.

## Redeeming

The buyer sends the normal OpenAI chat request to the model's configured
upstream, with `x-bid-quote: <quote_token>`. Every body field is preserved except
`model`, which becomes the configured model id. The provider must recognise its
token and honour the quoted price.

For fallback, bidrouter retains only the highest-ranked offer from each
configured model and tries at most three models. It does not redeem another
offer from a model already attempted. Only executed offers can receive outcomes.

Bidrouter checks expiry when accepting a bid. There is currently no reservation,
renewal or atomic settlement step; a quote could expire while another model is
being tried.

## Feedback and honesty

The buyer rates the completed answer with
`POST /v1/feedback {"id": "<x-bid-id>", "ok": true|false}`. A satisfactory answer
counts as 1 and an unsatisfactory answer as 0. Feedback updates the last
executed attempt for that request. Unrated offers and unexecuted alternatives
do not affect reputation.

Buyers calibrate each configured model using its original reported confidence
and known outcomes. Bidrouter uses
`ratio = (sum(outcome) + 1) / (sum(reported_confidence) + 1)`, then
`effective_confidence = clamp(reported_confidence * ratio, 0, 1)`.
Overclaiming therefore lowers future effective confidence. Feedback overwrites
replace the old observation. With no observations the ratio is 1, so a new
provider's estimate is initially used as given.

The Brier score is the mean of `(reported_confidence - outcome)^2`; lower is
better. Bidrouter reports it in startup logs once labelled observations exist.
These are empirical reputation measures, not a proof of truthful bidding.
Reputation belongs to a configured model id and is shared across its offers;
aliases do not share it. This version has no separate calibration by offer
level or prompt category.

## Open questions

Sending messages to multiple bidders exposes them to multiple providers. A
hashed vector can also reveal information; it is not encryption. A deployment
needs its own rules about which bidders may see which requests.

Collusion and provider identity changes can undermine reputation. The 300 ms
budget favours nearby, responsive providers and has no latency pricing. Price
verification, payment settlement, refunds, quote expiry during fallback, and
disagreements about an evaluator's judgement remain open.

## Next validation

Agree on quoting authentication, supported execution settings and success
criteria with a cooperating provider. Run real quote requests and redemption,
collect buyer feedback, and compare reported confidence with observed acceptance
and quoted prices with billed amounts. A controlled provider test establishes
protocol plumbing; this validation is needed to assess the proposed mechanism.
