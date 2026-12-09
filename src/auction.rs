use crate::{
    bidders::{Bid, BidRequest},
    store::Record,
    ChatRequest, Ctx,
};
use anyhow::{Context, Result};
use axum::{
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::future::join_all;
use serde_json::json;
use uuid::Uuid;

pub fn rank(mut bids: Vec<Bid>, threshold: f64) -> Vec<Bid> {
    bids.sort_by(|left, right| {
        let (left_ok, right_ok) = (left.confidence >= threshold, right.confidence >= threshold);
        right_ok
            .cmp(&left_ok)
            .then_with(|| {
                if left_ok {
                    left.cost_usd
                        .total_cmp(&right.cost_usd)
                        .then_with(|| right.confidence.total_cmp(&left.confidence))
                } else {
                    right
                        .confidence
                        .total_cmp(&left.confidence)
                        .then_with(|| left.cost_usd.total_cmp(&right.cost_usd))
                }
            })
            .then_with(|| left.model.cmp(&right.model))
    });
    bids
}

fn headers(id: &str, winner: &str, table: &str, attempts: usize) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-bid-id", id),
        ("x-bid-winner", winner),
        ("x-bid-table", table),
        ("x-bid-attempts", &attempts.to_string()),
    ] {
        headers.insert(
            name,
            HeaderValue::from_str(value).context("invalid bid response header")?,
        );
    }
    Ok(headers)
}

pub async fn run(request: &ChatRequest, threshold: f64, ctx: &Ctx) -> Result<Response> {
    let bid_request = BidRequest::new(request);
    let requested = request["model"].as_str().context("missing model")?;
    let bids = if requested == "bid" || requested.starts_with("bid:") {
        let results = join_all(ctx.bidders.iter().map(|bidder| bidder.bid(&bid_request))).await;
        let mut bids = Vec::new();
        for result in results {
            match result {
                Ok(bid) => bids.push(bid),
                Err(error) => tracing::warn!(%error, "bid unavailable"),
            }
        }
        bids
    } else {
        let model = ctx
            .config
            .model
            .iter()
            .find(|model| model.id == requested)
            .context("unknown model")?;
        vec![Bid {
            model: requested.into(),
            confidence: 1.0,
            cost_usd: model.cost(
                bid_request.in_tokens,
                ctx.store
                    .median_output(requested)?
                    .unwrap_or(bid_request.max_tokens),
            ),
            quote: None,
            reported_conf: None,
        }]
    };
    let mut by_price: Vec<_> = bids.iter().collect();
    by_price.sort_by(|left, right| {
        left.cost_usd
            .total_cmp(&right.cost_usd)
            .then_with(|| left.model.cmp(&right.model))
    });
    let table = by_price
        .iter()
        .map(|bid| format!("{}={:.2}/{:.6}", bid.model, bid.confidence, bid.cost_usd))
        .collect::<Vec<_>>()
        .join(";");
    let bids = rank(bids, threshold);
    let id = Uuid::new_v4().to_string();
    let streaming = request["stream"] == true;
    let mut last = None;
    for (index, bid) in bids.iter().take(if streaming { 1 } else { 3 }).enumerate() {
        let model = ctx
            .config
            .model
            .iter()
            .find(|model| model.id == bid.model)
            .context("bid references unknown model")?;
        let mut body = request.clone();
        body["model"] = json!(bid.model);
        let url = format!(
            "{}/chat/completions",
            model
                .upstream
                .as_deref()
                .unwrap_or(&ctx.config.upstream)
                .trim_end_matches('/')
        );
        let mut forward = ctx.client.post(url).json(&body);
        let variable = model
            .api_key_env
            .as_deref()
            .unwrap_or(&ctx.config.api_key_env);
        if !variable.is_empty() {
            forward = forward
                .bearer_auth(std::env::var(variable).context("upstream api key unavailable")?);
        }
        if let Some(quote) = &bid.quote {
            forward = forward.header("x-bid-quote", quote);
        }
        let received = match forward.send().await {
            Ok(response) if streaming => {
                ctx.store.record(Record {
                    id: id.clone(),
                    model: bid.model.clone(),
                    vector: bid_request.vector,
                    in_tokens: bid_request.in_tokens,
                    out_tokens: None,
                    cost_usd: bid.cost_usd,
                    reported_conf: bid.reported_conf,
                    outcome: None,
                })?;
                let mut headers = headers(&id, &bid.model, &table, 1)?;
                if let Some(content_type) = response.headers().get("content-type") {
                    headers.insert("content-type", content_type.clone());
                }
                return Ok((
                    response.status(),
                    headers,
                    axum::body::Body::from_stream(response.bytes_stream()),
                )
                    .into_response());
            }
            Ok(response) => {
                let status = response.status();
                response
                    .json::<ChatRequest>()
                    .await
                    .map(|body| (status, body))
                    .context("upstream returned invalid json")
            }
            Err(error) => Err(error).context("upstream request failed"),
        };
        let (status, body, outcome) = match received {
            Ok((status, body)) => {
                let outcome = if status.is_server_error() || status.is_client_error() {
                    Some(false)
                } else {
                    ctx.judges
                        .iter()
                        .filter_map(|judge| judge.judge(request, &body))
                        .reduce(|left, right| left && right)
                };
                (status, body, outcome)
            }
            Err(error) => {
                tracing::debug!(model = bid.model, %error, "upstream attempt failed");
                (
                    StatusCode::BAD_GATEWAY,
                    json!({"error":{"message":"upstream request failed","type":"upstream_error"}}),
                    if streaming { None } else { Some(false) },
                )
            }
        };
        let input = body["usage"]["prompt_tokens"]
            .as_u64()
            .unwrap_or(bid_request.in_tokens);
        let output = body["usage"]["completion_tokens"].as_u64();
        let cost = if status.is_success() || output.is_some() {
            if bid.quote.is_some() {
                bid.cost_usd
            } else {
                model.cost(input, output.unwrap_or(bid_request.max_tokens))
            }
        } else {
            0.0
        };
        ctx.store.record(Record {
            id: id.clone(),
            model: bid.model.clone(),
            vector: bid_request.vector,
            in_tokens: input,
            out_tokens: output,
            cost_usd: cost,
            reported_conf: bid.reported_conf,
            outcome,
        })?;
        let retry = status.is_server_error() || (status.is_success() && outcome == Some(false));
        last = Some(
            (
                status,
                headers(&id, &bid.model, &table, index + 1)?,
                Json(body),
            )
                .into_response(),
        );
        if !retry {
            break;
        }
    }
    last.context("no bids available")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bid(model: &str, confidence: f64, cost_usd: f64) -> Bid {
        Bid {
            model: model.into(),
            confidence,
            cost_usd,
            quote: None,
            reported_conf: None,
        }
    }

    #[test]
    fn threshold_price_ties_and_no_qualifying_bids() {
        let bids = rank(
            vec![
                bid("weak", 0.6, 0.01),
                bid("expensive", 0.99, 1.0),
                bid("cheap", 0.8, 0.1),
                bid("tie", 0.9, 0.1),
            ],
            0.8,
        );
        assert_eq!(
            bids.iter()
                .map(|bid| bid.model.as_str())
                .collect::<Vec<_>>(),
            ["tie", "cheap", "expensive", "weak"]
        );
        let bids = rank(vec![bid("cheap", 0.2, 0.01), bid("strong", 0.7, 2.0)], 0.9);
        assert_eq!(bids[0].model, "strong");
    }
}
