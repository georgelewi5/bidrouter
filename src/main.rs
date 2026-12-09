use anyhow::{bail, Context, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    sync::{atomic::AtomicU64, Arc},
    time::Duration,
};

mod auction;
mod bidders;
mod embed;
mod judges;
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
    judges: Vec<Box<dyn judges::Judge>>,
}

impl Ctx {
    fn new(config: Config) -> Result<Arc<Self>> {
        config.validate()?;
        let store = Arc::new(store::Store::open(&config.db)?);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .context("cannot create upstream client")?;
        let bidders = config
            .model
            .iter()
            .map(|model| {
                let shadow = bidders::ShadowBidder {
                    model: model.clone(),
                    store: store.clone(),
                    explore: config.explore,
                    seed: AtomicU64::new(rand::random()),
                };
                let (calibration_ratio, brier) = store.reputation(&model.id);
                tracing::info!(
                    model = model.id,
                    calibration_ratio,
                    ?brier,
                    "bidder reputation"
                );
                if model.bid_url.is_some() {
                    Box::new(bidders::NativeBidder {
                        shadow,
                        client: client.clone(),
                    }) as Box<dyn bidders::Bidder>
                } else {
                    Box::new(shadow) as Box<dyn bidders::Bidder>
                }
            })
            .collect();
        Ok(Arc::new(Self {
            config,
            client,
            store,
            bidders,
            judges: vec![Box::new(judges::JsonValid)],
        }))
    }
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
    let ctx = Ctx::new(config)?;
    let listener = tokio::net::TcpListener::bind(&ctx.config.listen)
        .await
        .context("cannot bind listen address")?;
    tracing::info!(listen = %listener.local_addr()?, "bidrouter listening");
    axum::serve(listener, app(ctx))
        .await
        .context("server failed")?;
    Ok(())
}

fn app(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/feedback", post(feedback))
        .route("/v1/models", get(models))
        .with_state(ctx)
}

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({"error":{"message":message,"type":"bidrouter_error"}})),
    )
        .into_response()
}

async fn chat(State(ctx): State<Arc<Ctx>>, Json(request): Json<ChatRequest>) -> Response {
    let Some(model) = request["model"].as_str() else {
        return error(StatusCode::BAD_REQUEST, "model must be a string");
    };
    if !request["messages"]
        .as_array()
        .is_some_and(|messages| !messages.is_empty())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "messages must be a non-empty array",
        );
    }
    if request
        .get("stream")
        .is_some_and(|stream| !stream.is_boolean())
    {
        return error(StatusCode::BAD_REQUEST, "stream must be a boolean");
    }
    let threshold = if model == "bid" {
        ctx.config.default_threshold
    } else if let Some(value) = model.strip_prefix("bid:") {
        match value.parse::<f64>() {
            Ok(value) if value > 0.0 && value <= 1.0 => value,
            _ => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "bid threshold must be greater than 0 and at most 1",
                )
            }
        }
    } else if ctx
        .config
        .model
        .iter()
        .any(|configured| configured.id == model)
    {
        1.0
    } else {
        return error(StatusCode::BAD_REQUEST, "unknown model");
    };
    match auction::run(&request, threshold, &ctx).await {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "chat request failed");
            self::error(StatusCode::BAD_GATEWAY, "routing failed")
        }
    }
}

#[derive(Deserialize)]
struct Feedback {
    id: String,
    ok: bool,
}

async fn feedback(State(ctx): State<Arc<Ctx>>, Json(feedback): Json<Feedback>) -> Response {
    match ctx.store.feedback(&feedback.id, feedback.ok) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "unknown request id"),
        Err(error) => {
            tracing::error!(%error, "feedback failed");
            self::error(StatusCode::INTERNAL_SERVER_ERROR, "cannot save feedback")
        }
    }
}

async fn models(State(ctx): State<Arc<Ctx>>) -> Json<Value> {
    let mut models: Vec<_> = ctx.config.model.iter().map(|model| json!({
        "id":model.id, "object":"model", "created":0, "owned_by":"bidrouter",
        "pricing":{"input_per_mtok":model.input_per_mtok,"output_per_mtok":model.output_per_mtok}
    })).collect();
    models.push(json!({"id":"bid","object":"model","created":0,"owned_by":"bidrouter"}));
    Json(json!({"object":"list","data":models}))
}
