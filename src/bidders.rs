use crate::{
    embed::{embed, Vector},
    store::Store,
    ChatRequest, Model,
};
use anyhow::Result;
use rand::{rngs::StdRng, SeedableRng};
use rand_distr::{Beta, Distribution};
use serde_json::Value;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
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
        for message in items
            .iter()
            .filter(|message| message["role"] == "system")
            .chain(last_user)
        {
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

type BidFuture<'a> = Pin<Box<dyn Future<Output = Result<Bid>> + Send + 'a>>;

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
            let output = self
                .store
                .median_output(self.model())?
                .unwrap_or(request.max_tokens);
            Ok(Bid {
                model: self.model.id.clone(),
                confidence,
                cost_usd: (request.in_tokens as f64 * self.model.input_per_mtok.unwrap()
                    + output as f64 * self.model.output_per_mtok.unwrap())
                    / 1_000_000.0,
                quote: None,
                reported_conf: None,
            })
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
        let model: Model =
            toml::from_str("id='test'\ninput_per_mtok=1.0\noutput_per_mtok=2.0").unwrap();
        let bidder = ShadowBidder {
            model,
            store: store.clone(),
            explore: false,
            seed: AtomicU64::new(42),
        };
        let request =
            BidRequest::new(&json!({"messages":[{"role":"user","content":"two plus two"}]}));
        assert_eq!(bidder.bid(&request).await.unwrap().confidence, 0.5);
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
        assert!(bidder.bid(&request).await.unwrap().confidence > 0.6);
        assert!(store.feedback("feedback", false).unwrap());
        assert!(bidder.bid(&request).await.unwrap().confidence < 0.4);
        assert_eq!(store.neighbours("test", &request.vector, 20).len(), 1);
        let sampled = ShadowBidder {
            explore: true,
            ..bidder
        };
        let first = sampled.bid(&request).await.unwrap().confidence;
        sampled.seed.store(42, Ordering::Relaxed);
        assert_eq!(first, sampled.bid(&request).await.unwrap().confidence);
    }
}
