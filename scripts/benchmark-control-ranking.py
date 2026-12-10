#!/usr/bin/env python3
"""Evaluate a local lexical shortlist. Offline experiment with synthetic observations only."""
from pathlib import Path
import re
import runpy
import statistics
import time

fixtures = runpy.run_path(str(Path(__file__).with_name("benchmark-accessibility-text.py")))
STOP = frozenset("a an and as at by for from in into of on the this to".split())


def tokens(text):
    return set(re.findall(r"[^\W_]+", text.casefold())) - STOP


def choose(question, nodes):
    wanted = tokens(question)
    scores = []
    for node in nodes:
        if node["state"] != "enabled":
            continue
        label = tokens(node["name"])
        if not label & wanted:
            continue
        score = len(wanted & label), len(wanted & tokens(node["group"] + " " + node["role"]))
        scores.append((score, node["id"]))
    if not scores:
        return None
    highest = max(score for score, _ in scores)
    winners = [ref for score, ref in scores if score == highest]
    return winners[0] if len(winners) == 1 else None


def main():
    for profile in ("compact", "dense"):
        durations = []
        outcomes = []
        for name, question, expected, nodes in fixtures["CASES"]:
            nodes = fixtures["snapshot"](nodes, profile)
            for _ in range(100):
                start = time.perf_counter_ns()
                chosen = choose(question, nodes)
                durations.append(time.perf_counter_ns() - start)
            assert chosen == choose(question, reversed(nodes))
            outcome = ("correct abstention" if expected is None else "correct choice") if chosen == expected else (
                "miss" if chosen is None else "wrong choice")
            outcomes.append(outcome)
            print(profile, name, chosen, outcome)
        print(profile, {key: outcomes.count(key) for key in sorted(set(outcomes))},
              "median_us", round(statistics.median(durations) / 1000, 1))


if __name__ == "__main__":
    main()
