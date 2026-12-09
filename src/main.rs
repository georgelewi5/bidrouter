use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashSet, sync::Arc};

mod auction;
mod bidders;
mod embed;
mod store;

type ChatRequest = Value;

#[derive(Clone, Deserialize)]
struct Model {
    id: String,
    upstream: Option<String>,
    api_key_env: Option<String>,
    input_per_mtok: Option<f64>,
    output_per_mtok: Option<f64>,
    #[serde(default = "default_prior")]
    prior: [f64; 2],
    bid_url: Option<String>,
}

impl Model {
    fn cost(&self, input: u64, output: u64) -> f64 {
        (input as f64 * self.input_per_mtok.unwrap()
            + output as f64 * self.output_per_mtok.unwrap())
            / 1_000_000.0
    }
}

fn default_prior() -> [f64; 2] {
    [1.0, 1.0]
}

#[derive(Deserialize)]
struct Config {
    listen: String,
    upstream: String,
    api_key_env: String,
    db: String,
    default_threshold: f64,
    explore: bool,
    model: Vec<Model>,
}

struct Ctx {
    config: Config,
    client: reqwest::Client,
    store: Arc<store::Store>,
    bidders: Vec<Box<dyn bidders::Bidder>>,
}

impl Config {
    fn validate(&self) -> Result<()> {
        if !(0.0 < self.default_threshold && self.default_threshold <= 1.0) {
            bail!("default_threshold must be greater than 0 and at most 1");
        }
        let mut ids = HashSet::new();
        if self.model.is_empty() {
            bail!("configure at least one model");
        }
        for model in &self.model {
            if model.id.is_empty()
                || model.id == "bid"
                || model.id.starts_with("bid:")
                || !ids.insert(&model.id)
            {
                bail!(
                    "model id must be unique, non-empty and not reserved: {}",
                    model.id
                );
            }
            for (name, price) in [
                ("input_per_mtok", model.input_per_mtok),
                ("output_per_mtok", model.output_per_mtok),
            ] {
                if !price.is_some_and(|price| price.is_finite() && price >= 0.0) {
                    bail!(
                        "model {}: {name} must be a finite, non-negative price",
                        model.id
                    );
                }
            }
            if model
                .prior
                .iter()
                .any(|value| !value.is_finite() || *value <= 0.0)
            {
                bail!(
                    "model {}: prior values must be finite and positive",
                    model.id
                );
            }
            for url in [
                Some(model.upstream.as_deref().unwrap_or(&self.upstream)),
                model.bid_url.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let parsed = reqwest::Url::parse(url).context("invalid upstream or bid url")?;
                if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                    bail!("upstream and bid urls must use http or https");
                }
            }
            let variable = model.api_key_env.as_deref().unwrap_or(&self.api_key_env);
            if !variable.is_empty() {
                std::env::var(variable).with_context(|| {
                    format!(
                        "model {}: missing environment variable {variable}",
                        model.id
                    )
                })?;
            }
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "bidrouter.toml".into());
    let config: Config = toml::from_str(
        &std::fs::read_to_string(&path).with_context(|| format!("cannot read config {path}"))?,
    )
    .context("invalid config")?;
    config.validate()?;
    tracing::info!(listen = config.listen, "configuration loaded");
    Ok(())
}
