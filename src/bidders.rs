use crate::{
    embed::{embed, Vector},
    store::Store,
    ChatRequest, Model,
};
use anyhow::{ensure, Context, Result};
use rand::{rngs::StdRng, SeedableRng};
use rand_distr::{Beta, Distribution};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub struct Bid {
    pub model: String,
    pub confidence: f64,
    pub cost_usd: f64,
    pub quote: Option<String>,
    pub reported_conf: Option<f64>,
}

pub struct BidRequest {
    pub vector: Vector,
    pub messages: Value,
    pub in_tokens: u64,
    pub max_tokens: u64,
}

impl BidRequest {
    pub fn new(request: &ChatRequest) -> Self {
        let messages = request["messages"].clone();
        let items = messages.as_array().expect("messages validated");
        let last_user = items.iter().rfind(|message| message["role"] == "user");
        let mut text = String::new();
        for message in items.iter().filter(|message| message["role"] == "system").chain(last_user) {
            match &message["content"] {
                Value::String(content) => text.push_str(content),
                Value::Array(parts) => {
                    for part in parts {
                        if let Some(content) = part["text"].as_str() {
                            text.push_str(content);
                        }
                    }
                }
                _ => {}
            }
            text.push('\n');
        }
        Self {
            vector: embed(&text.chars().take(4000).collect::<String>()),
            in_tokens: messages.to_string().chars().count() as u64 / 4,
            max_tokens: request["max_completion_tokens"]
                .as_u64()
                .or_else(|| request["max_tokens"].as_u64())
                .unwrap_or(500),
            messages,
        }
    }
}

type BidFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<Bid>>> + Send + 'a>>;

pub trait Bidder: Send + Sync {
    fn model(&self) -> &str;
    fn bid<'a>(&'a self, request: &'a BidRequest) -> BidFuture<'a>;
}

pub struct ShadowBidder {
    pub model: Model,
    pub store: Arc<Store>,
    pub explore: bool,
    pub seed: AtomicU64,
}

impl Bidder for ShadowBidder {
    fn model(&self) -> &str {
        &self.model.id
    }

    fn bid<'a>(&'a self, request: &'a BidRequest) -> BidFuture<'a> {
        Box::pin(async move {
            let [mut alpha, mut beta] = self.model.prior;
            for (similarity, ok) in self.store.neighbours(self.model(), &request.vector, 20) {
                if similarity > 0.1 {
                    if ok {
                        alpha += similarity;
                    } else {
                        beta += similarity;
                    }
                }
            }
            let confidence = if self.explore {
                let mut rng = StdRng::seed_from_u64(self.seed.fetch_add(1, Ordering::Relaxed));
                Beta::new(alpha, beta)?.sample(&mut rng)
            } else {
                alpha / (alpha + beta)
            };
            let output = self.store.median_output(self.model())?.unwrap_or(request.max_tokens);
            Ok(vec![Bid {
                model: self.model.id.clone(),
                confidence,
                cost_usd: self.model.cost(request.in_tokens, output),
                quote: None,
                reported_conf: None,
            }])
        })
    }
}

pub struct NativeBidder {
    pub shadow: ShadowBidder,
    pub client: reqwest::Client,
}

#[derive(Deserialize)]
struct Quote {
    confidence: f64,
    price_usd: f64,
    quote_token: String,
    expires_at: u64,
}

impl Bidder for NativeBidder {
    fn model(&self) -> &str {
        self.shadow.model()
    }

    fn bid<'a>(&'a self, request: &'a BidRequest) -> BidFuture<'a> {
        Box::pin(async move {
            let quoted = async {
                let response = self
                    .client
                    .post(self.shadow.model.bid_url.as_ref().context("missing bid url")?)
                    .timeout(Duration::from_millis(300))
                    .json(&json!({
                        "messages": request.messages, "prompt_vec": request.vector.as_slice(),
                        "in_tokens": request.in_tokens, "max_tokens": request.max_tokens
                    }))
                    .send()
                    .await
                    .context("native bid request failed")?
                    .error_for_status()
                    .context("native bidder declined")?;
                let body: Value = response.json().await.context("invalid native bid json")?;
                let quotes: Vec<Quote> = serde_json::from_value(if body.is_array() { body } else { json!([body]) })
                    .context("invalid native offers")?;
                ensure!(!quotes.is_empty(), "no native offers");
                let (ratio, _) = self.shadow.store.reputation(self.model());
                let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
                let mut bids = Vec::new();
                for quote in quotes {
                    ensure!(
                        quote.confidence.is_finite() && (0.0..=1.0).contains(&quote.confidence),
                        "invalid native confidence"
                    );
                    ensure!(quote.price_usd.is_finite() && quote.price_usd >= 0.0, "invalid native price");
                    ensure!(!quote.quote_token.is_empty(), "empty quote token");
                    reqwest::header::HeaderValue::from_str(&quote.quote_token).context("invalid quote token")?;
                    ensure!(u128::from(quote.expires_at) > now, "expired native bid");
                    ensure!(
                        bids.iter().all(|bid: &Bid| bid.quote.as_ref() != Some(&quote.quote_token)),
                        "duplicate quote token"
                    );
                    // Overclaiming lowers trust without requiring another prediction model.
                    bids.push(Bid {
                        model: self.model().into(),
                        confidence: (quote.confidence * ratio).clamp(0.0, 1.0),
                        cost_usd: quote.price_usd,
                        quote: Some(quote.quote_token),
                        reported_conf: Some(quote.confidence),
                    });
                }
                Ok::<_, anyhow::Error>(bids)
            }
            .await;
            match quoted {
                Ok(bids) => Ok(bids),
                Err(error) => {
                    tracing::debug!(model = self.model(), %error, "using shadow bid");
                    self.shadow.bid(request).await
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Record;
    use serde_json::json;

    #[tokio::test]
    async fn feedback_changes_posterior_and_seeded_samples_repeat() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        let model: Model = toml::from_str("id='test'\ninput_per_mtok=1.0\noutput_per_mtok=2.0").unwrap();
        let bidder = ShadowBidder { model, store: store.clone(), explore: false, seed: AtomicU64::new(42) };
        let request = BidRequest::new(&json!({"messages":[{"role":"user","content":"two plus two"}]}));
        assert_eq!(bidder.bid(&request).await.unwrap()[0].confidence, 0.5);
        store
            .record(Record {
                id: "feedback".into(),
                model: "test".into(),
                vector: request.vector,
                in_tokens: 4,
                out_tokens: Some(8),
                cost_usd: 0.0,
                reported_conf: None,
                outcome: None,
            })
            .unwrap();
        assert!(store.feedback("feedback", true).unwrap());
        assert!(bidder.bid(&request).await.unwrap()[0].confidence > 0.6);
        assert!(store.feedback("feedback", false).unwrap());
        assert!(bidder.bid(&request).await.unwrap()[0].confidence < 0.4);
        assert_eq!(store.neighbours("test", &request.vector, 20).len(), 1);
        let sampled = ShadowBidder { explore: true, ..bidder };
        let first = sampled.bid(&request).await.unwrap()[0].confidence;
        sampled.seed.store(42, Ordering::Relaxed);
        assert_eq!(first, sampled.bid(&request).await.unwrap()[0].confidence);
    }
}
