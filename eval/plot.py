"""Plot an evaluation run; requires matplotlib."""
import csv
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

directory = Path(__file__).resolve().parent
with (directory / "results.csv").open(newline="") as source:
    rows = list(csv.DictReader(source))
if not rows:
    raise ValueError("results.csv has no results")

figure, axes = plt.subplots(figsize=(8, 5))
for row in rows:
    cost = float(row["avg_cost_usd"])
    accuracy = float(row["accuracy"])
    axes.scatter(cost, accuracy, s=45, label=row["strategy"])
axes.set(xlabel="Average recorded cost per request (USD)", ylabel="Exact-match accuracy", ylim=(-0.02, 1.08))
axes.legend(loc="lower right", fontsize=8)
axes.grid(alpha=0.2)
figure.tight_layout()
figure.savefig(directory / "chart.png", dpi=160)
