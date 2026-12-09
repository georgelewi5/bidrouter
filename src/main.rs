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
        (input as f64 * self.input_per_mtok.unwrap() + output as f64 * self.output_per_mtok.unwrap()) / 1_000_000.0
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
        let mut bidders: Vec<Box<dyn bidders::Bidder>> = Vec::new();
        for model in &config.model {
            let shadow = bidders::ShadowBidder {
                model: model.clone(),
                store: store.clone(),
                explore: config.explore,
                seed: AtomicU64::new(rand::random()),
            };
            let (calibration_ratio, brier) = store.reputation(&model.id);
            tracing::info!(model = model.id, calibration_ratio, ?brier, "bidder reputation");
            if model.bid_url.is_some() {
                bidders.push(Box::new(bidders::NativeBidder { shadow, client: client.clone() }));
            } else {
                bidders.push(Box::new(shadow));
            }
        }
        Ok(Arc::new(Self { config, client, store, bidders, judges: vec![Box::new(judges::JsonValid)] }))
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
                || model.id.bytes().any(|byte| !byte.is_ascii_graphic() || b";=".contains(&byte))
                || model.id == "bid"
                || model.id.starts_with("bid:")
                || !ids.insert(&model.id)
            {
                bail!("model id must be unique, header-safe and not reserved: {}", model.id);
            }
            for (name, price) in [("input_per_mtok", model.input_per_mtok), ("output_per_mtok", model.output_per_mtok)]
            {
                if !price.is_some_and(|price| price.is_finite() && price >= 0.0) {
                    bail!("model {}: {name} must be a finite, non-negative price", model.id);
                }
            }
            if model.prior.iter().any(|value| !value.is_finite() || *value <= 0.0) {
                bail!("model {}: prior values must be finite and positive", model.id);
            }
        }
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let path = std::env::args().nth(1).unwrap_or_else(|| "bidrouter.toml".into());
    let config: Config =
        toml::from_str(&std::fs::read_to_string(&path).with_context(|| format!("cannot read config {path}"))?)
            .context("invalid config")?;
    let ctx = Ctx::new(config)?;
    let listener = tokio::net::TcpListener::bind(&ctx.config.listen).await.context("cannot bind listen address")?;
    tracing::info!(listen = %listener.local_addr()?, "bidrouter listening");
    axum::serve(listener, app(ctx)).await.context("server failed")
}

fn app(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/feedback", post(feedback))
        .route("/v1/models", get(models))
        .with_state(ctx)
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":{"message":message,"type":"bidrouter_error"}}))).into_response()
}

async fn chat(State(ctx): State<Arc<Ctx>>, Json(request): Json<ChatRequest>) -> Response {
    let Some(model) = request["model"].as_str() else {
        return error(StatusCode::BAD_REQUEST, "model must be a string");
    };
    if !request["messages"].as_array().is_some_and(|messages| !messages.is_empty()) {
        return error(StatusCode::BAD_REQUEST, "messages must be a non-empty array");
    }
    if request.get("stream").is_some_and(|stream| !stream.is_boolean()) {
        return error(StatusCode::BAD_REQUEST, "stream must be a boolean");
    }
    let threshold = if model == "bid" {
        ctx.config.default_threshold
    } else if let Some(value) = model.strip_prefix("bid:") {
        match value.parse::<f64>() {
            Ok(value) if value > 0.0 && value <= 1.0 => value,
            _ => return error(StatusCode::BAD_REQUEST, "bid threshold must be greater than 0 and at most 1"),
        }
    } else if ctx.config.model.iter().any(|configured| configured.id == model) {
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
    let mut models = Vec::new();
    for model in &ctx.config.model {
        models.push(json!({
            "id":model.id, "object":"model", "created":0, "owned_by":"bidrouter",
            "pricing":{"input_per_mtok":model.input_per_mtok,"output_per_mtok":model.output_per_mtok}
        }));
    }
    models.push(json!({"id":"bid","object":"model","created":0,"owned_by":"bidrouter"}));
    Json(json!({"object":"list","data":models}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Path, http::HeaderMap};
    use std::sync::Mutex;

    const SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"42\"}}]}\n\ndata: [DONE]\n\n";

    async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (url, task)
    }

    fn config(upstream: &str, models: &[(&str, f64)]) -> Config {
        let model = models
            .iter()
            .map(|(id, price)| Model {
                id: id.to_string(),
                upstream: None,
                api_key_env: None,
                input_per_mtok: Some(*price),
                output_per_mtok: Some(*price),
                prior: [9.0, 1.0],
                bid_url: None,
            })
            .collect();
        Config {
            listen: "127.0.0.1:0".into(),
            upstream: format!("{upstream}/v1"),
            api_key_env: String::new(),
            db: ":memory:".into(),
            default_threshold: 0.8,
            explore: false,
            model,
        }
    }

    #[tokio::test]
    async fn http_fallback_headers_streaming_and_feedback() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = seen.clone();
        let upstream = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().push(body.clone());
                let status = if body["model"] == "cheap" { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::OK };
                if body["stream"] == true {
                    return (status, [("content-type", "text/event-stream")], SSE).into_response();
                }
                let content = if body["model"] == "badjson" { "broken" } else { "{\"answer\":42}" };
                (status, Json(json!({"choices":[{"message":{"content":content}}],"usage":{"prompt_tokens":10,"completion_tokens":4}}))).into_response()
            }
        }));
        let (upstream_url, upstream_task) = serve(upstream).await;
        let ctx = Ctx::new(config(&upstream_url, &[("cheap", 0.1), ("badjson", 1.0), ("strong", 2.0)])).unwrap();
        let (url, task) = serve(app(ctx.clone())).await;
        let client = reqwest::Client::new();
        let request = json!({
            "model":"bid:0.8", "messages":[{"role":"system","content":"Be precise."},{"role":"user","content":"six times seven"}],
            "response_format":{"type":"json_object"}, "temperature":0.25, "max_tokens":128, "seed":7,
            "custom_field":{"must":"survive"}
        });
        let response = client.post(format!("{url}/v1/chat/completions")).json(&request).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-bid-winner"], "strong");
        assert_eq!(response.headers()["x-bid-attempts"], "3");
        let table = response.headers()["x-bid-table"].to_str().unwrap();
        assert!(table.starts_with("cheap=0.90/"));
        assert!(table.contains(";badjson=0.90/"));
        assert!(table.contains(";strong=0.90/"));
        assert!(
            (response.headers()["x-bid-cost-usd"].to_str().unwrap().parse::<f64>().unwrap() - 0.0000434).abs() < 1e-10
        );
        let id = response.headers()["x-bid-id"].to_str().unwrap().to_string();
        uuid::Uuid::parse_str(&id).unwrap();
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], "{\"answer\":42}");
        for (index, model) in ["cheap", "badjson", "strong"].iter().enumerate() {
            let mut expected = request.clone();
            expected["model"] = json!(model);
            assert_eq!(seen.lock().unwrap()[index], expected);
        }
        let bid_request = bidders::BidRequest::new(&request);
        let before = ctx.bidders[2].bid(&bid_request).await.unwrap()[0].confidence;
        for ok in [false, true] {
            let response =
                client.post(format!("{url}/v1/feedback")).json(&json!({"id":id,"ok":ok})).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let after = ctx.bidders[2].bid(&bid_request).await.unwrap()[0].confidence;
            if !ok {
                assert!(after < before);
            }
            assert_eq!(ctx.store.neighbours("strong", &bid_request.vector, 20).len(), 1);
        }
        let response =
            client.post(format!("{url}/v1/feedback")).json(&json!({"id":"unknown","ok":true})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        for model in ["bid:0", "bid:1.01", "bid:NaN", "bid:inf", "bid:garbage", "unknown"] {
            let mut invalid = request.clone();
            invalid["model"] = json!(model);
            assert_eq!(
                client.post(format!("{url}/v1/chat/completions")).json(&invalid).send().await.unwrap().status(),
                StatusCode::BAD_REQUEST
            );
        }
        let list: Value = client.get(format!("{url}/v1/models")).send().await.unwrap().json().await.unwrap();
        assert_eq!(list["object"], "list");
        assert_eq!(list["data"].as_array().unwrap().len(), 4);
        assert!(list["data"].as_array().unwrap().iter().any(|model| model["id"] == "bid"));
        for model in ["cheap", "strong"] {
            let mut stream = request.clone();
            stream["model"] = json!(model);
            stream["stream"] = json!(true);
            let response = client.post(format!("{url}/v1/chat/completions")).json(&stream).send().await.unwrap();
            assert_eq!(response.headers()["x-bid-attempts"], "1");
            assert_eq!(response.headers()["content-type"], "text/event-stream");
            let id = response.headers()["x-bid-id"].to_str().unwrap().to_string();
            let count = ctx.store.neighbours(model, &bid_request.vector, 20).len();
            assert_eq!(response.text().await.unwrap(), SSE);
            assert!(ctx.store.feedback(&id, true).unwrap());
            assert_eq!(ctx.store.neighbours(model, &bid_request.vector, 20).len(), count + 1);
        }
        task.abort();
        upstream_task.abort();
    }

    #[tokio::test]
    async fn native_quotes_calibration_and_unavailable_bid_fallback() {
        let quotes = Arc::new(Mutex::new(Vec::new()));
        let captured = quotes.clone();
        let provider = Router::new()
            .route("/bid/{kind}", post(|Path(kind): Path<String>, Json(body): Json<Value>| async move {
                assert_eq!(body["prompt_vec"].as_array().unwrap().len(), 512);
                assert!(body["messages"].is_array());
                match kind.as_str() {
                    "slow" => std::future::pending::<Response>().await,
                    "decline" => StatusCode::NO_CONTENT.into_response(),
                    "bad" => (StatusCode::OK, "not json").into_response(),
                    "expired" => Json(json!({"confidence":0.9,"price_usd":0.000001,"quote_token":"expired","expires_at":0})).into_response(),
                    "invalid" => Json(json!({"confidence":1.5,"price_usd":-1.0,"quote_token":"invalid","expires_at":u64::MAX})).into_response(),
                    "empty" => Json(json!([])).into_response(),
                    "duplicate" => Json(json!([
                        {"confidence":0.5,"price_usd":0.000001,"quote_token":"same","expires_at":u64::MAX},
                        {"confidence":0.9,"price_usd":0.000003,"quote_token":"same","expires_at":u64::MAX}
                    ])).into_response(),
                    "mixed" => Json(json!([
                        {"confidence":0.5,"price_usd":0.000001,"quote_token":"valid","expires_at":u64::MAX},
                        {"confidence":0.9,"price_usd":0.000003,"quote_token":"expired","expires_at":0}
                    ])).into_response(),
                    _ => Json(json!({"confidence":0.9,"price_usd":0.000001,"quote_token":"committed","expires_at":u64::MAX})).into_response(),
                }
            }))
            .route("/v1/chat/completions", post(move |headers: HeaderMap, Json(_body): Json<Value>| {
                captured.lock().unwrap().push(headers.get("x-bid-quote").cloned());
                async { Json(json!({"choices":[{"message":{"content":"42"}}],"usage":{"prompt_tokens":5,"completion_tokens":1}})) }
            }));
        let (url, task) = serve(provider).await;
        let request = json!({"model":"bid:0.8","messages":[{"role":"user","content":"six times seven"}]});
        let bid_request = bidders::BidRequest::new(&request);
        for kind in ["good", "slow", "decline", "bad", "expired", "invalid", "empty", "duplicate", "mixed"] {
            let mut config = config(&url, &[("native", 1.0)]);
            config.model[0].bid_url = Some(format!("{url}/bid/{kind}"));
            let ctx = Ctx::new(config).unwrap();
            let response = auction::run(&request, 0.8, &ctx).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-bid-attempts"], "1");
            let redeemed = quotes.lock().unwrap().last().unwrap().clone();
            if kind == "good" {
                assert_eq!(redeemed.unwrap(), "committed");
                let id = response.headers()["x-bid-id"].to_str().unwrap();
                assert!(ctx.store.feedback(id, false).unwrap());
                let bid = ctx.bidders[0].bid(&bid_request).await.unwrap().remove(0);
                assert!(bid.confidence < 0.9);
                assert_eq!(bid.reported_conf, Some(0.9));
                let (_, brier) = ctx.store.reputation("native");
                assert!((brier.unwrap() - 0.81).abs() < 1e-12);
                ctx.store.feedback(id, true).unwrap();
                assert!(ctx.bidders[0].bid(&bid_request).await.unwrap()[0].confidence > bid.confidence);
            } else {
                assert!(redeemed.is_none());
            }
        }
        task.abort();
    }

    #[tokio::test]
    async fn provider_offers_follow_threshold_feedback_and_model_fallback() {
        let redeemed = Arc::new(Mutex::new(Vec::new()));
        let captured = redeemed.clone();
        let provider = Router::new()
            .route(
                "/bid/{kind}",
                post(|Path(kind): Path<String>| async move {
                    let offers = if kind == "native" {
                        json!([
                            {"confidence":0.9,"price_usd":0.000003,"quote_token":"careful","expires_at":u64::MAX},
                            {"confidence":0.5,"price_usd":0.000001,"quote_token":"budget","expires_at":u64::MAX}
                        ])
                    } else {
                        json!({"confidence":0.85,"price_usd":0.000004,"quote_token":"steady","expires_at":u64::MAX})
                    };
                    Json(offers)
                }),
            )
            .route(
                "/v1/chat/completions",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    captured.lock().unwrap().push(headers["x-bid-quote"].to_str().unwrap().to_string());
                    async move {
                        if body["force_failure"] == true && body["model"] == "native" {
                            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":"failed"})))
                                .into_response();
                        }
                        Json(json!({"choices":[{"message":{"content":"42"}}],
                        "usage":{"prompt_tokens":5,"completion_tokens":1}}))
                        .into_response()
                    }
                }),
            );
        let (provider_url, provider_task) = serve(provider).await;
        let mut settings = config(&provider_url, &[("native", 1.0), ("steady", 1.0)]);
        for model in &mut settings.model {
            model.bid_url = Some(format!("{provider_url}/bid/{}", model.id));
        }
        let ctx = Ctx::new(settings).unwrap();
        let (url, task) = serve(app(ctx.clone())).await;
        let client = reqwest::Client::new();
        let mut request = json!({"model":"bid:0.5","messages":[{"role":"user","content":"six times seven"}]});
        let response = client.post(format!("{url}/v1/chat/completions")).json(&request).send().await.unwrap();
        assert_eq!(response.headers()["x-bid-winner"], "native");
        assert_eq!(response.headers()["x-bid-cost-usd"], "0.0000010000");
        assert_eq!(redeemed.lock().unwrap().last().unwrap(), "budget");
        let table = response.headers()["x-bid-table"].to_str().unwrap();
        assert!(table.starts_with("native=0.50/0.000001;native=0.90/0.000003;"));

        request["model"] = json!("bid:0.8");
        let response = client.post(format!("{url}/v1/chat/completions")).json(&request).send().await.unwrap();
        assert_eq!(response.headers()["x-bid-cost-usd"], "0.0000030000");
        assert_eq!(redeemed.lock().unwrap().last().unwrap(), "careful");
        let id = response.headers()["x-bid-id"].to_str().unwrap().to_string();
        let vector = bidders::BidRequest::new(&request).vector;
        assert_eq!(ctx.store.reputation("native"), (1.0, None));
        assert!(ctx.store.neighbours("native", &vector, 20).is_empty());

        for (ok, expected) in [(false, "steady"), (true, "native")] {
            let feedback =
                client.post(format!("{url}/v1/feedback")).json(&json!({"id":id,"ok":ok})).send().await.unwrap();
            assert_eq!(feedback.status(), StatusCode::NO_CONTENT);
            let response = client.post(format!("{url}/v1/chat/completions")).json(&request).send().await.unwrap();
            assert_eq!(response.headers()["x-bid-winner"], expected);
            assert_eq!(ctx.store.neighbours("native", &vector, 20).len(), 1);
            let brier = ctx.store.reputation("native").1.unwrap();
            assert!((brier - if ok { 0.01 } else { 0.81 }).abs() < 1e-12);
        }

        request["model"] = json!("bid:0.5");
        request["force_failure"] = json!(true);
        redeemed.lock().unwrap().clear();
        let response = client.post(format!("{url}/v1/chat/completions")).json(&request).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-bid-winner"], "steady");
        assert_eq!(response.headers()["x-bid-attempts"], "2");
        assert_eq!(response.headers()["x-bid-cost-usd"], "0.0000040000");
        assert_eq!(*redeemed.lock().unwrap(), ["budget", "steady"]);
        task.abort();
        provider_task.abort();
    }
}
