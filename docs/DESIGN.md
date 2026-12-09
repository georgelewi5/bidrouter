# Design notes

## Buying an acceptable answer

The idea is to let a buyer state how much uncertainty they will accept, then
compare providers' prices for that job. A provider might offer a cheap attempt
with a 50% predicted chance of satisfying the prompt, or a more expensive
execution option with a 95% prediction.

That prediction belongs to the provider. It could come from its own evaluator,
historical outcomes or knowledge of its execution options. The protocol leaves
the estimator to the provider and requires a price, confidence and redeemable
quote token.

## Feedback is the evidence

The buyer decides whether the completed answer was satisfactory. The router
records that rating alongside the selected offer's original confidence.
Providers whose claims exceed their observed success receive a lower effective
confidence on future bids.

The reference implementation uses a simple correction shared across a model's
offers. It makes the feedback loop inspectable, but leaves several problems open:

- A provider's reliability can vary by task and execution option.
- A new provider initially receives trust without a feedback history.
- Only selected offers receive outcomes, so the router has limited evidence
  about alternatives it rarely chooses.
- Buyer ratings can be inconsistent or adversarial.

The correction is an empirical reputation rule. It does not establish that
truthful bidding is a provider's best strategy.

## Quote prices and execution

A token price alone cannot express a provider's choice between execution
options for one prompt. A quote supplies a total job price and a token that
identifies the selected option when the router submits the chat request.

This needs cooperation from the provider. A quote is useful only if the
provider recognises its token and serves the agreed execution option and
price. The draft still needs a complete binding to the execution request,
authenticated quoting and settlement rules.

## What the experiment showed

The compatibility path estimates bids locally for ordinary inference endpoints.
It provides a way to exercise routing and feedback while the provider protocol
is being explored.

In the [published replay](RESULTS.md), thresholds from 0.7 through 0.99 all
selected Sonnet for every question. Two lower thresholds produced different
cost and accuracy combinations. This exposes a limit of the current shadow
estimator: adding threshold settings did not produce a useful range of
behaviour at the upper end.

Those results describe the local estimator on one maths dataset. They leave
the central provider quoting idea untested.

## Next useful experiment

Connect one cooperating provider with at least two execution options. Agree on
the supported request fields and what counts as success, then collect:

- The price and confidence of each offer.
- The selected quote and execution option actually delivered.
- The buyer's rating and the provider's billed amount.
- How selections change as feedback accumulates.

The useful questions are whether confidence predicts acceptance, whether prices
are honoured, and whether a lower acceptance threshold consistently permits
cheaper work. More shadow benchmark rows cannot answer those questions.

## Related work

- [RouteLLM](https://github.com/lm-sys/RouteLLM): preference-based model routing.
- [Liquid Inference](https://liquidinference.ai/): provider price competition.
- [Error-Aware Reverse Auction Mechanism for Large Language Model Routing](https://arxiv.org/abs/2608.12719).
- [Truthful Reverse Auctions for Adaptive Selection via Contextual Multi-Armed Bandits](https://arxiv.org/abs/2602.14476).
