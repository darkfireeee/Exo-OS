#!/usr/bin/env python3
"""Trains the model of ExoShield on real traces, says how good it is, and writes it as Rust.

    python3 tools/ngav/train.py tools/ngav/traces.csv servers/exo_shield/src/learned.rs

Needs scikit-learn, here only: the server has whole numbers and comparisons. What matters is said for commands that the model has
never seen, and for families of attacks that it has never seen at all: each one is left out in its turn.
"""
from __future__ import annotations

import csv
import sys
from collections import Counter
from pathlib import Path

import numpy as np
from sklearn.ensemble import GradientBoostingClassifier
from sklearn.model_selection import StratifiedKFold

COLUMNS = ("folders", "start", "read", "read_kib", "make", "change", "spoil", "convert", "noise", "remove", "rename", "send_kib", "connect", "erase")
TREES, DEPTH, SCALE = 40, 3, 1000


def load(path: Path) -> tuple[np.ndarray, np.ndarray, np.ndarray, np.ndarray]:
    """What was counted, whether it was an attack, its name, and whether the rules have held it."""
    rows = [row for row in csv.reader(path.open()) if row]
    # The age is left out: a machine that is emulated says nothing about time.
    counts = np.array([[float(cell) for cell in row[4:]] for row in rows])
    return counts, np.array([row[0] == "bad" for row in rows]), np.array([row[1] for row in rows]), np.array([row[2] == "1" for row in rows])


def is_worth_asking(rows: np.ndarray) -> np.ndarray:
    """`Seen::has_done_harm`, in the server: whatever the model says, nobody is held for less than this."""
    count = {name: rows[:, i] for i, name in enumerate(COLUMNS)}
    in_one = np.where((count["noise"] > 0) & (count["read"] >= count["remove"]), count["remove"], 0)
    lost = count["spoil"] + count["convert"] + count["erase"] + np.maximum(np.minimum(count["noise"], count["remove"]), in_one)
    return (lost >= 6) | (count["send_kib"] >= 32) & (count["read"] >= 8)


def model() -> GradientBoostingClassifier:
    return GradientBoostingClassifier(n_estimators=TREES, max_depth=DEPTH, learning_rate=0.25, subsample=0.8, min_samples_leaf=8, random_state=1)


def as_numbers(trained: GradientBoostingClassifier) -> tuple[int, list[list[tuple[int, int, int]]]]:
    """Each tree as 7 questions (column, most, -) and 8 answers, whole: the order is that of a heap."""
    first = float(trained.init_.class_prior_[1])
    start = round(np.log(first / (1 - first)) * SCALE)
    trees = []
    for (stage,) in trained.estimators_:
        tree, nodes = stage.tree_, [(0, 0, 0)] * (2 ** (DEPTH + 1) - 1)

        def fill(at: int, node: int, depth: int) -> None:
            value = round(float(tree.value[node][0][0]) * trained.learning_rate * SCALE)
            if depth == DEPTH:
                nodes[at] = (0, 0, value)
                return
            is_leaf = tree.children_left[node] < 0
            nodes[at] = (0, 2**32 - 1, 0) if is_leaf else (int(tree.feature[node]), int(np.floor(tree.threshold[node])), 0)
            fill(2 * at + 1, node if is_leaf else tree.children_left[node], depth + 1)
            fill(2 * at + 2, node if is_leaf else tree.children_right[node], depth + 1)

        fill(0, 0, 0)
        trees.append(nodes)
    return start, trees


def score(start: int, trees: list, row: np.ndarray) -> int:
    """What the server computes, to the last digit."""
    total = start
    for nodes in trees:
        at = 0
        for _ in range(DEPTH):
            column, most, _value = nodes[at]
            at = 2 * at + (1 if row[column] <= most else 2)
        total += nodes[at][2]
    return total


def scores(start: int, trees: list, rows: np.ndarray) -> np.ndarray:
    found = np.array([score(start, trees, row) for row in rows])
    return np.where(is_worth_asking(rows), found, np.minimum(found, 0))


def main() -> int:
    traces, out = Path(sys.argv[1]), Path(sys.argv[2])
    x, bad, names, ruled = load(traces)
    print(f"{len(x)} commands, {bad.sum()} attacks: {dict(Counter(names[bad].tolist()))}")

    # Commands never seen.
    seen_out = np.zeros(len(x))
    for train, test in StratifiedKFold(5, shuffle=True, random_state=1).split(x, bad):
        seen_out[test] = scores(*as_numbers(model().fit(x[train], bad[train])), x[test])
    # Families never seen: their own score, and what the good ones get from the same model.
    family_out: dict[str, np.ndarray] = {}
    for name in sorted(set(names[bad])):
        train = ~((names == name) & bad)
        family_out[name] = scores(*as_numbers(model().fit(x[train], bad[train])), x[(names == name) & bad])
    # Nobody who did nothing wrong is held: a good margin above the worst score that a good command ever gets.
    worst = int(max(seen_out[~bad]))
    limit = max(worst + 1000, 2000)
    print(f"the worst good command never seen has {worst}; an attack has {limit} or more")
    print("found by:          rules  model  model that never saw the family  rules or that model")
    everything = []
    for name in sorted(set(names[bad])):
        of_it = (names == name) & bad
        unseen = family_out[name] >= limit
        row = np.array([ruled[of_it], seen_out[of_it] >= limit, unseen, unseen | ruled[of_it]])
        everything.append(row)
        print(f"  {name:18}" + " ".join(f"{share:6.0%}" for share in row.mean(axis=1)) + f"  of {of_it.sum()}")
    print("  all               " + " ".join(f"{share:6.0%}" for share in np.concatenate(everything, axis=1).mean(axis=1)))
    print(f"good commands held by mistake, by the rules: {int(ruled[~bad].sum())}")
    print(f"by the model: {int((seen_out[~bad] >= limit).sum())} of {(~bad).sum()}")

    start, trees = as_numbers(model().fit(x, bad))
    lines = [
        "//! The model of ExoShield, written by `tools/ngav/train.py` from real traces: not to be changed by hand.",
        "",
        f"/// Learned from {len(x)} commands that have run in Exo-OS, {bad.sum()} of them attacks.",
        f"pub const COLUMNS: usize = {x.shape[1]};",
        f"pub const DEPTH: usize = {DEPTH};",
        f"pub const START: i32 = {start};",
        "/// No good command that the model had not seen came near it.",
        f"pub const LIMIT: i32 = {limit};",
        "/// For each tree, questions (a column, and the most that goes to the left), then answers.",
        "#[rustfmt::skip]",
        f"pub const TREES: [([(u8, u32); {2**DEPTH - 1}], [i16; {2**DEPTH}]); {len(trees)}] = [",
    ]
    for nodes in trees:
        questions = ", ".join(f"({column}, {most})" for column, most, _ in nodes[: 2**DEPTH - 1])
        lines.append(f"    ([{questions}], [{', '.join(str(value) for *_, value in nodes[2**DEPTH - 1:])}]),")
    lines += ["];", ""]
    # A few examples, so that the test of the server finds the same numbers.
    rng = np.random.default_rng(1)
    lines += ["#[cfg(test)]", "#[rustfmt::skip]", f"pub const EXAMPLES: [([u32; {x.shape[1]}], i32); 40] = ["]
    lines += [f"    ([{', '.join(str(int(cell)) for cell in x[i])}], {score(start, trees, x[i])})," for i in rng.choice(len(x), 40, replace=False)]
    lines += ["];", ""]
    out.write_text("\n".join(lines))
    print(f"{out}: {len(trees)} trees")
    return 0


if __name__ == "__main__":
    sys.exit(main())
