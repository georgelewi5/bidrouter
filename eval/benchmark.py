"""Measure live models, then replay their outcomes through shadow thresholds."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import csv
from datetime import datetime, timezone
from decimal import Decimal, InvalidOperation
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import math
from pathlib import Path
import re
import socket
import sqlite3
import subprocess
import threading
import time
import tomllib
import urllib.error
import urllib.request


INSTRUCTION = "\nReturn only the final numeric answer, without units or explanation."
THRESHOLDS = "0.5,0.6,0.7,0.8,0.85,0.9,0.95,0.99"


def now():
    return datetime.now(timezone.utc).isoformat()


def grade(answer, expected):
    cleaned = answer.strip().replace(",", "")
    numbers = re.findall(r"[+-]?(?:\d+(?:\.\d*)?|\.\d+)", cleaned)
    if not numbers:
        return False
    try:
        return Decimal(numbers[-1]) == Decimal(expected)
    except InvalidOperation:
        return False


def percentile(values, fraction):
    ordered = sorted(values)
    position = (len(ordered) - 1) * fraction
    left = math.floor(position)
    right = math.ceil(position)
    return ordered[left] + (ordered[right] - ordered[left]) * (position - left)


def summary(strategy, trials):
    n = len(trials)
    correct = sum(row["correct"] for row in trials)
    accuracy = correct / n
    z = 1.959963984540054
    centre = (accuracy + z * z / (2 * n)) / (1 + z * z / n)
    radius = z * math.sqrt(accuracy * (1 - accuracy) / n + z * z / (4 * n * n)) / (1 + z * z / n)
    winners = {}
    for row in trials:
        winner = row["winner"] or "no winner"
        winners[winner] = winners.get(winner, 0) + 1
    total = sum(row["cost_usd"] for row in trials)
    latencies = [row["latency_s"] for row in trials if row["latency_s"] is not None]
    return {
        "strategy": strategy, "measurement": trials[0]["measurement"],
        "accuracy": accuracy, "correct": correct, "n": n,
        "ci95_low": centre - radius, "ci95_high": centre + radius,
        "total_cost_usd": total, "avg_cost_usd": total / n,
        "median_latency_s": percentile(latencies, 0.5) if latencies else None,
        "p95_latency_s": percentile(latencies, 0.95) if latencies else None,
        "errors": sum(row["error"] is not None for row in trials),
        "truncated": sum(row["finish_reason"] == "length" for row in trials),
        "numeric_only": sum(row["numeric_only"] for row in trials),
        "retries": sum(row["retries"] for row in trials),
        "fallbacks": sum(row["fallback"] for row in trials), "winners": winners,
    }


class Budget:
    def __init__(self, limit):
        self.limit = limit
        self.spent = 0.0
        self.reserved = 0.0
        self.lock = threading.Lock()

    def reserve(self, amount):
        with self.lock:
            if self.spent + self.reserved + amount > self.limit:
                raise RuntimeError("evaluation spending guard reached; incomplete results must not be published")
            self.reserved += amount

    def settle(self, reserved, cost):
        with self.lock:
            self.reserved -= reserved
            self.spent += cost


def http_json(url, body=None):
    encoded = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(url, data=encoded, headers={"Content-Type": "application/json"})
    try:
        response = urllib.request.urlopen(request, timeout=185)
    except urllib.error.HTTPError as error:
        response = error
    with response:
        raw = response.read()
        try:
            payload = json.loads(raw)
        except (ValueError, UnicodeDecodeError):
            payload = {}
        return response.status, response.headers, payload


@contextmanager
def replay_server(records, test):
    indices = {row["prompt"] + INSTRUCTION: index for index, row in enumerate(test)}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            index = indices[request["messages"][0]["content"]]
            trial = records[(request["model"], index)]
            status = trial["http_statuses"][-1]
            body = {"error": {"message": "replayed model failure"}}
            if status == 200:
                answer = test[index]["answer"] if trial["correct"] else "incorrect"
                body = {"choices": [{"message": {"content": answer if trial["error"] is None else None},
                                     "finish_reason": trial["finish_reason"]}]}
            if trial["completion_tokens"] is not None:
                body["usage"] = {"prompt_tokens": trial["prompt_tokens"],
                                 "completion_tokens": trial["completion_tokens"]}
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}/v1"
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


@contextmanager
def router(binary, config_text, directory, seed=None):
    directory.mkdir()
    database = directory / "attempts.db"
    if seed is not None:
        with sqlite3.connect(seed) as source, sqlite3.connect(database) as target:
            source.backup(target)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        port = listener.getsockname()[1]
    config_text = re.sub(r"^listen\s*=.*$", f'listen = "127.0.0.1:{port}"', config_text, count=1, flags=re.M)
    config_text = re.sub(r"^db\s*=.*$", f"db = {json.dumps(str(database))}", config_text, count=1, flags=re.M)
    config = directory / "router.toml"
    config.write_text(config_text)
    url = f"http://127.0.0.1:{port}"
    with (directory / "router.log").open("w") as log:
        process = subprocess.Popen([str(binary), str(config)], stdout=log, stderr=subprocess.STDOUT)
        try:
            for _ in range(100):
                if process.poll() is not None:
                    raise RuntimeError("router exited; inspect its local log")
                try:
                    if http_json(url + "/v1/models")[0] == 200:
                        break
                except urllib.error.URLError:
                    time.sleep(0.05)
            else:
                raise RuntimeError("router did not become ready")
            yield url, database
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=Path("eval/expanded/benchmark.toml"))
    parser.add_argument("--train-data", type=Path, default=Path("eval/expanded/train.jsonl"))
    parser.add_argument("--test-data", type=Path, default=Path("eval/expanded/test.jsonl"))
    parser.add_argument("--output", type=Path, default=Path("eval/expanded"))
    parser.add_argument("--work-dir", type=Path, required=True, help="new directory for private databases and logs")
    parser.add_argument("--binary", type=Path, default=Path("target/release/bidrouter"))
    parser.add_argument("--thresholds", default=THRESHOLDS)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--max-spend-usd", type=float, default=0.85)
    parser.add_argument("--max-tokens", type=int, default=256)
    args = parser.parse_args()
    thresholds = [float(value) for value in args.thresholds.split(",")]
    if not thresholds or any(not 0 < value <= 1 for value in thresholds) or len(set(thresholds)) != len(thresholds):
        parser.error("thresholds must be unique values greater than 0 and at most 1")
    if args.workers < 1 or args.max_tokens < 1 or not 0 < args.max_spend_usd < float("inf"):
        parser.error("workers, token limit and spending limit must be positive")
    config_text = args.config.read_text()
    config = tomllib.loads(config_text)
    if config["explore"] or any(model.get("bid_url") or model.get("upstream") for model in config["model"]):
        parser.error("this comparison requires shadow bids, one shared upstream and explore = false")
    models = [model["id"] for model in config["model"]]
    train = [json.loads(line) for line in args.train_data.read_text().splitlines() if line.strip()]
    test = [json.loads(line) for line in args.test_data.read_text().splitlines() if line.strip()]
    if not train or not test:
        parser.error("training and test data must be non-empty")
    for row in train + test:
        Decimal(row["answer"])
    args.output.mkdir(parents=True, exist_ok=True)
    if any((args.output / name).exists() for name in ("run.json", "trials.jsonl", "warmup.jsonl", "results.csv")):
        parser.error("output already contains a run; choose a fresh output directory")
    args.work_dir = args.work_dir.resolve()
    args.work_dir.mkdir()
    budget = Budget(args.max_spend_usd)
    write_lock = threading.Lock()
    binary = args.binary.resolve()
    strategies = ["always:" + model for model in models] + [f"bid:{value:g}" for value in thresholds]
    metadata = {
        "status": "running", "started_at_utc": now(),
        "runtime_source_commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
        "router_binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "runner_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        "config_sha256": hashlib.sha256(args.config.read_bytes()).hexdigest(),
        "datasets": {name: {"rows": len(rows), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
                     for name, rows, path in [("train", train, args.train_data), ("test", test, args.test_data)]},
        "models": config["model"], "strategies": strategies, "workers": args.workers,
        "max_spend_usd": args.max_spend_usd, "max_tokens": args.max_tokens, "temperature": 0,
        "instruction": INSTRUCTION.strip(), "native_provider_quotes_used": False,
        "state": "each strategy starts from an independent copy of the same labelled training database",
        "test_feedback": "after every auction answer; no feedback for direct baseline answers",
        "explore": False, "grading": "last numeric value equals the reference; commas ignored; truncated responses fail",
        "measurement": "direct baselines use live inference; auction thresholds replay their measured outcomes and token usage",
        "replay": "cached correctness and usage, without response text; no extra paid inference or live routing latency",
        "cost_method": "sum of router cost headers across attempts and retries at configured token rates",
        "latency_method": "wall time including HTTP retries, backoff and feedback; excludes router startup",
        "confidence_interval": "95% Wilson interval per strategy; not a paired significance test",
    }
    (args.output / "run.json").write_text(json.dumps(metadata, indent=2) + "\n")

    def evaluate(url, strategy, rows, phase, feedback, replay=None):
        trials = []
        model = strategy.removeprefix("always:")
        for index, row in enumerate(rows):
            started = time.monotonic()
            cost, retries, attempts = 0.0, 0, 0
            fallback = False
            statuses = []
            request = {"model": model, "max_tokens": args.max_tokens, "temperature": 0,
                       "messages": [{"role": "user", "content": row["prompt"] + INSTRUCTION}]}
            bounds = sorted(
                [(len(json.dumps(request).encode()) + 256) * item["input_per_mtok"] / 1e6
                 + args.max_tokens * item["output_per_mtok"] / 1e6
                 for item in config["model"] if model.startswith("bid:") or item["id"] == model],
                reverse=True,
            )
            reserve = sum(bounds[:3] if model.startswith("bid:") else bounds[:1])
            while True:
                if replay is None:
                    budget.reserve(reserve)
                request_cost, provider_cost = 0.0, 0.0
                try:
                    status, headers, body = http_json(url + "/v1/chat/completions", request)
                    request_cost = float(headers.get("x-bid-cost-usd", "0"))
                    provider_cost = body.get("usage", {}).get("cost") or 0.0
                    cost += request_cost
                    request_attempts = int(headers.get("x-bid-attempts", "0"))
                    attempts += request_attempts
                    fallback = fallback or request_attempts > 1
                    statuses.append(status)
                finally:
                    if replay is None:
                        budget.settle(reserve, max(request_cost, provider_cost))
                if status != 429 or retries == 5 or replay is not None:
                    break
                time.sleep(2 ** (retries + 1))
                retries += 1
            choices = body.get("choices") or [{}]
            content = choices[0].get("message", {}).get("content")
            error = None
            if status != 200:
                error = f"http_{status}"
            elif not isinstance(content, str) or not content.strip():
                error = "missing_answer"
            finish_reason = choices[0].get("finish_reason")
            ok = error is None and finish_reason != "length" and grade(content, row["answer"])
            numeric_only = isinstance(content, str) and bool(
                re.fullmatch(r"[+-]?(?:\d+(?:\.\d*)?|\.\d+)", content.strip().replace(",", "")))
            winner = headers.get("x-bid-winner")
            if replay is not None and winner:
                numeric_only = replay[(winner, index)]["numeric_only"]
            request_id = headers.get("x-bid-id")
            if feedback and request_id:
                if http_json(url + "/v1/feedback", {"id": request_id, "ok": ok})[0] != 204:
                    raise RuntimeError("feedback was not accepted")
            trial = {
                "strategy": strategy, "index": index, "source_index": row["source_index"],
                "measurement": "live" if replay is None else "replay",
                "correct": ok, "cost_usd": cost,
                "latency_s": time.monotonic() - started if replay is None else None,
                "winner": winner, "attempts": attempts, "fallback": fallback,
                "retries": retries, "http_statuses": statuses, "error": error,
                "finish_reason": finish_reason, "numeric_only": numeric_only,
                "prompt_tokens": body.get("usage", {}).get("prompt_tokens"),
                "completion_tokens": body.get("usage", {}).get("completion_tokens"),
            }
            trials.append(trial)
            with write_lock:
                with (args.output / ("warmup.jsonl" if phase == "train" else "trials.jsonl")).open("a") as output:
                    output.write(json.dumps(trial) + "\n")
                if (index + 1) % 20 == 0 or index + 1 == len(rows):
                    print(json.dumps({"phase": phase, "strategy": strategy, "completed": index + 1,
                                      "total": len(rows), "recorded_spend_usd": round(budget.spent, 6)}), flush=True)
        return trials

    try:
        with router(binary, config_text, args.work_dir / "training") as (url, seed):
            with ThreadPoolExecutor(max_workers=args.workers) as pool:
                futures = [pool.submit(evaluate, url, "always:" + model, train, "train", True) for model in models]
                training_results = [future.result() for future in futures]
        metadata["training_cost_usd"] = sum(row["cost_usd"] for trials in training_results for row in trials)
        metadata["training_results"] = [summary("always:" + model, rows) for model, rows in zip(models, training_results)]

        def run_strategy(item, strategy_config=config_text, replay=None):
            index, strategy = item
            with router(binary, strategy_config, args.work_dir / f"strategy-{index:02d}", seed) as (url, _):
                return summary(strategy, evaluate(url, strategy, test, "test", strategy.startswith("bid:"), replay))

        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            results = list(pool.map(run_strategy, enumerate(strategies[:len(models)])))
        measured = [json.loads(line) for line in (args.output / "trials.jsonl").read_text().splitlines()]
        records = {(row["strategy"].removeprefix("always:"), row["index"]): row for row in measured}
        with replay_server(records, test) as upstream:
            replay_config = re.sub(r"^upstream\s*=.*$", f"upstream = {json.dumps(upstream)}",
                                   config_text, count=1, flags=re.M)
            with ThreadPoolExecutor(max_workers=args.workers) as pool:
                futures = [pool.submit(run_strategy, (index, strategy), replay_config, records)
                           for index, strategy in enumerate(strategies[len(models):], start=len(models))]
                results.extend(future.result() for future in futures)
        metadata.update(status="complete", finished_at_utc=now(), results=results,
                        live_evaluation_cost_usd=sum(row["total_cost_usd"] for row in results if row["measurement"] == "live"),
                        replayed_evaluation_cost_usd=sum(row["total_cost_usd"] for row in results if row["measurement"] == "replay"),
                        spending_guard_accounted_usd=budget.spent)
        with (args.output / "results.csv").open("w", newline="") as output:
            fields = [field for field in results[0] if field != "winners"]
            writer = csv.DictWriter(output, fieldnames=fields)
            writer.writeheader()
            writer.writerows({field: row[field] for field in fields} for row in results)
    except BaseException:
        metadata.update(status="incomplete", finished_at_utc=now(), spending_guard_accounted_usd=budget.spent)
        raise
    finally:
        (args.output / "run.json").write_text(json.dumps(metadata, indent=2) + "\n")


if __name__ == "__main__":
    main()
