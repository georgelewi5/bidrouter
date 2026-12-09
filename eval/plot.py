"""Plot an evaluation run; requires matplotlib."""
import argparse
import csv
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--results", type=Path, default=Path(__file__).resolve().parent / "results.csv")
args = parser.parse_args()
with args.results.open(newline="") as source:
    rows = list(csv.DictReader(source))
if not rows:
    raise ValueError("results.csv has no results")

if "ci95_low" in rows[0]:
    names = {
        "google/gemini-2.5-flash-lite": "Flash Lite",
        "openai/gpt-4.1-nano": "GPT-4.1 nano",
        "openai/gpt-4.1-mini": "GPT-4.1 mini",
        "mistralai/mistral-small-3.2-24b-instruct": "Mistral Small 3.2",
        "qwen/qwen3-30b-a3b-instruct-2507": "Qwen3 30B",
        "deepseek/deepseek-chat-v3-0324": "DeepSeek V3",
        "anthropic/claude-sonnet-4.6": "Sonnet 4.6",
    }
    labels = [
        "Always " + names.get(row["strategy"][7:], row["strategy"][7:])
        if row["strategy"].startswith("always:") else row["strategy"] for row in rows
    ]
    positions = list(range(len(rows)))
    colours = ["#2864a0" if row["strategy"].startswith("always:") else "#b86721" for row in rows]
    accuracy = [float(row["accuracy"]) * 100 for row in rows]
    errors = [
        [value - float(row["ci95_low"]) * 100 for value, row in zip(accuracy, rows)],
        [float(row["ci95_high"]) * 100 - value for value, row in zip(accuracy, rows)],
    ]
    figure, axes = plt.subplots(1, 3, figsize=(15, 8), sharey=True)
    axes[0].barh(positions, accuracy, color=colours, alpha=0.85)
    axes[0].errorbar(accuracy, positions, xerr=errors, fmt="none", ecolor="#222222", capsize=3)
    axes[0].set(yticks=positions, yticklabels=labels, xlim=(0, 100),
                xlabel="Exact-match accuracy (%)", title="Accuracy with 95% Wilson intervals")
    axes[0].invert_yaxis()
    axes[1].scatter([float(row["avg_cost_usd"]) * 1000 for row in rows], positions, c=colours, s=45)
    axes[1].set(xscale="log", xlabel="USD per 1,000 requests (log scale)",
                title="Estimated baseline / projected replay cost")
    measured = [(index, row) for index, row in enumerate(rows) if row["median_latency_s"]]
    axes[2].scatter([float(row["median_latency_s"]) for _, row in measured], [index for index, _ in measured],
                    label="Median", color="#2864a0")
    axes[2].scatter([float(row["p95_latency_s"]) for _, row in measured], [index for index, _ in measured],
                    label="95th percentile", color="#b86721", marker="x")
    axes[2].set(xlabel="Seconds, including retries", title="Live baseline latency")
    axes[2].legend(loc="lower right", fontsize=8)
    for axis in axes:
        axis.grid(axis="x", alpha=0.2)
        axis.set_axisbelow(True)
    figure.suptitle(f"{rows[0]['n']} test questions per strategy; live baselines and shadow routing replay", fontsize=14)
else:
    figure, axes = plt.subplots(figsize=(8, 5))
    for row in rows:
        cost = float(row["avg_cost_usd"])
        accuracy = float(row["accuracy"])
        axes.scatter(cost, accuracy, s=45, label=row["strategy"])
    axes.set(xlabel="Average recorded cost per request (USD)", ylabel="Exact-match accuracy", ylim=(-0.02, 1.08))
    axes.legend(loc="lower right", fontsize=8)
    axes.grid(alpha=0.2)
figure.tight_layout()
figure.savefig(args.results.parent / "chart.png", dpi=160)
