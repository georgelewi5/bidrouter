# Development

Install stable Rust with the `rustfmt` and `clippy` components. Run these checks
from the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --release
```

The [CI workflow](../.github/workflows/ci.yml) runs these checks on pushes to
`main` and pull requests. It also checks Python syntax. CI uses local HTTP
fixtures and requires no provider credentials or paid inference.

## Tests

The integration tests bind ephemeral localhost ports. They exercise provider
offer arrays, quote forwarding, confidence correction, threshold selection,
feedback changing future winners, fallback, field preservation and streaming.
Other tests cover SQLite persistence, embeddings, sampling and grading.

To run the provider quote and feedback example alone:

```sh
cargo test --locked provider_offers_follow_threshold_feedback_and_model_fallback
```

The fixture offers a budget and careful option, then checks that changing the
threshold and submitting feedback changes which offer or provider wins.

## Source layout

| File | Responsibility |
| --- | --- |
| `src/main.rs` | Configuration, HTTP routes and integration tests |
| `src/auction.rs` | Ranking offers, forwarding requests and fallback |
| `src/bidders.rs` | Provider quotes and local shadow estimates |
| `src/store.rs` | SQLite records, feedback and reputation |
| `src/embed.rs` | Hashed text vectors |
| `src/judges.rs` | Optional response checks |
| `src/bin/eval.rs` | Small live evaluation tool |
| `eval/benchmark.py` | Larger comparison with independent histories and replay |

## Evaluations

Python 3.11 or later runs `eval/benchmark.py` using the standard library.
Plotting needs `matplotlib`; the optional Python client example needs `openai`.
Use a virtual environment for these dependencies.

The [evaluation guide](../eval/expanded/README.md) includes the dataset,
grading rules, spending guard and reproduction commands. The benchmark sends
paid requests when given provider credentials. Use fresh result and work
directories to preserve published measurements.

Keep local credentials, logs and databases out of commits. The example
configurations use environment variable names for credentials.
