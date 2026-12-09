use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fmt::Write, time::Duration};

#[derive(Deserialize)]
struct Row {
    prompt: String,
    answer: String,
}

fn grade(actual: &str, expected: &str) -> bool {
    if let Ok(number) = expected.trim().replace(',', "").parse::<f64>() {
        let last = actual
            .rsplit(|c: char| !c.is_ascii_digit() && !".-,".contains(c))
            .find_map(|part| part.trim_end_matches('.').replace(',', "").parse::<f64>().ok());
        return last == Some(number);
    }
    fn normalise(text: &str) -> String {
        text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
    }
    normalise(actual) == normalise(expected)
}

#[tokio::main]
async fn main() -> Result<()> {
    let (mut url, mut data, mut strongest, mut cheapest, mut warmup) =
        ("http://127.0.0.1:8080".to_string(), "eval/sample.jsonl".to_string(), None, None, 0_usize);
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let value = args.next().with_context(|| format!("missing value for {flag}"))?;
        match flag.as_str() {
            "--url" => url = value,
            "--data" => data = value,
            "--strongest" => strongest = Some(value),
            "--cheapest" => cheapest = Some(value),
            "--warmup" => warmup = value.parse().context("warmup must be a non-negative integer")?,
            _ => bail!("unknown option {flag}"),
        }
    }
    let url = url.trim_end_matches('/').trim_end_matches("/v1");
    let client = reqwest::Client::builder().timeout(Duration::from_secs(180)).build()?;
    let models: Value = client
        .get(format!("{url}/v1/models"))
        .send()
        .await
        .context("cannot reach bidrouter")?
        .error_for_status()?
        .json()
        .await?;
    let mut configured: Vec<_> =
        models["data"].as_array().context("invalid model list")?.iter().filter(|model| model["id"] != "bid").collect();
    ensure!(!configured.is_empty(), "no configured models");
    configured.sort_by(|left, right| {
        let price = |model: &Value| {
            model["pricing"]["input_per_mtok"].as_f64().unwrap_or(0.0)
                + model["pricing"]["output_per_mtok"].as_f64().unwrap_or(0.0)
        };
        price(left).total_cmp(&price(right))
    });
    let cheapest = cheapest.unwrap_or_else(|| configured[0]["id"].as_str().unwrap().into());
    let strongest = strongest.unwrap_or_else(|| configured.last().unwrap()["id"].as_str().unwrap().into());
    for model in [&cheapest, &strongest] {
        ensure!(
            configured.iter().any(|configured| configured["id"].as_str() == Some(model.as_str())),
            "unknown baseline model {model}"
        );
    }
    let rows = std::fs::read_to_string(&data)
        .with_context(|| format!("cannot read {data}"))?
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str::<Row>(line).with_context(|| format!("invalid data row {}", index + 1))
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(warmup < rows.len(), "warmup must leave at least one measured row");
    let strategies = [
        format!("always:{strongest}"),
        format!("always:{cheapest}"),
        "bid:0.7".into(),
        "bid:0.8".into(),
        "bid:0.9".into(),
    ];
    let mut csv = String::from("strategy,accuracy,total_cost_usd,avg_cost_usd,n\n");
    println!("{:<40} {:>9} {:>14} {:>14} {:>5}", "strategy", "accuracy", "total USD", "average USD", "n");
    for strategy in strategies {
        let model = strategy.strip_prefix("always:").unwrap_or(&strategy);
        let (mut correct, mut cost, mut n) = (0, 0.0, 0);
        for (index, row) in rows.iter().enumerate() {
            let mut retries = 0;
            let response = loop {
                let response = client
                    .post(format!("{url}/v1/chat/completions"))
                    .json(&json!({
                        "model": model, "max_tokens": 128,
                        "messages": [{"role":"user","content":format!("{}\nReply with only the answer.",row.prompt)}]
                    }))
                    .send()
                    .await
                    .context("evaluation request failed")?;
                if response.status() != reqwest::StatusCode::TOO_MANY_REQUESTS || retries == 5 {
                    break response.error_for_status()?;
                }
                let seconds = 2_u64 << retries;
                eprintln!("rate limited for {strategy}, row {}; retrying in {seconds}s", index + 1);
                drop(response);
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                retries += 1;
            };
            let id = response.headers().get("x-bid-id").context("missing x-bid-id")?.to_str()?.to_string();
            let row_cost: f64 =
                response.headers().get("x-bid-cost-usd").context("missing x-bid-cost-usd")?.to_str()?.parse()?;
            let body: Value = response.json().await.context("invalid chat response")?;
            let answer = body["choices"][0]["message"]["content"].as_str().context("missing answer content")?;
            let ok = grade(answer, &row.answer);
            if strategy.starts_with("bid:") || index < warmup {
                client
                    .post(format!("{url}/v1/feedback"))
                    .json(&json!({"id":id,"ok":ok}))
                    .send()
                    .await
                    .context("feedback request failed")?
                    .error_for_status()?;
            }
            if index >= warmup {
                correct += usize::from(ok);
                cost += row_cost;
                n += 1;
            }
        }
        let accuracy = correct as f64 / n as f64;
        let average = cost / n as f64;
        writeln!(csv, "\"{}\",{accuracy:.6},{cost:.10},{average:.10},{n}", strategy.replace('"', "\"\""))?;
        println!("{strategy:<40} {accuracy:>9.3} {cost:>14.6} {average:>14.6} {n:>5}");
    }
    std::fs::write("eval/results.csv", csv).context("cannot write eval/results.csv")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grades_final_numbers_and_short_answers() {
        assert!(grade("Working: 2 + 3 = 5.", "5"));
        assert!(grade("The total is -1,234.50.", "-1234.5"));
        assert!(grade(" PARIS! ", "Paris"));
        assert!(!grade("5 then 6", "5"));
        assert!(!grade("The answer is Paris", "Paris"));
    }
}
