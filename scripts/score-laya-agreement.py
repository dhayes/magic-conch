#!/usr/bin/env python3
"""Replay abstention policies on paired, frozen observations without running a model."""

import argparse
import collections
import json
from pathlib import Path


def specialist_picks(path):
    if path is None:
        return {}, None
    picks = {}
    digest = None
    for line in path.read_text().splitlines():
        row = json.loads(line)
        if row["type"] == "run":
            digest = row["cases_sha256"]
        if row["type"] != "case":
            continue
        key = row["case"], row["order"]
        if key in picks:
            raise ValueError(f"duplicate specialist result for {key}")
        picks[key] = row["target"], row["expected"]
    return picks, digest


def evaluate(path, specialist_path=None):
    specialist, specialist_digest = specialist_picks(specialist_path)
    dataset_digest = None
    paired = collections.defaultdict(dict)
    for line in path.read_text().splitlines():
        row = json.loads(line)
        if row.get("type") == "run":
            dataset_digest = row.get("dataset_sha256")
        if row.get("type") != "case":
            continue
        key = row["case"]
        if row["order"] in paired[key]:
            raise ValueError(f"duplicate ordering for {key}")
        if "policies" in row:
            model = row["policies"]["set"]["pick"]
            lexical = row["policies"]["lexical"]["pick"]
        else:
            model, lexical = row["laya"], row["lexical"]
        paired[key][row["order"]] = model, lexical, row["expected"]

    outcomes = collections.defaultdict(collections.Counter)
    if not paired:
        raise ValueError("no scored cases")
    if specialist_path is not None:
        keys = {(case, order) for case, orders in paired.items() for order in orders}
        if (
            not dataset_digest
            or dataset_digest != specialist_digest
            or keys != set(specialist)
        ):
            raise ValueError(
                "the specialist recording must cover the same dataset and orderings"
            )
    for key, orders in paired.items():
        if set(orders) != {"original", "reversed"}:
            raise ValueError(f"expected original and reversed observations for {key}")
        first, lexical, expected = orders["original"]
        reverse, alt_lexical, alt_expected = orders["reversed"]
        if lexical != alt_lexical or expected != alt_expected:
            raise ValueError(f"inconsistent baseline or expected answer for {key}")
        picks = {
            "set": first,
            "lexical": lexical,
            "stable_set": first if first == reverse else None,
            "set_plus_lexical": first if first == lexical else None,
            "stable_set_plus_lexical": first if first == reverse == lexical else None,
        }
        if specialist:
            browser_first, gold = specialist[key, "original"]
            browser_reverse, reverse_gold = specialist[key, "reversed"]
            if expected != gold or expected != reverse_gold:
                raise ValueError(f"inconsistent specialist labels for {key}")
            # Corroboration policies can veto a concrete proposal. They do not judge task completion.
            picks["browser_both_orders_agree"] = (
                browser_first if browser_first == browser_reverse else None
            )
            picks["browser_and_lexical_agree"] = (
                browser_first if browser_first == lexical else None
            )
            picks["browser_both_orders_and_lexical_agree"] = (
                browser_first if browser_first == browser_reverse == lexical else None
            )
        for policy, pick in picks.items():
            if pick is None:
                outcome = "correct_refusal" if expected is None else "miss"
            else:
                outcome = "correct_selection" if expected == pick else "wrong_selection"
            outcomes[policy][outcome] += 1
    return dict(outcomes)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", type=Path)
    parser.add_argument(
        "--specialist",
        type=Path,
        help="paired specialist recording of the same frozen cases",
    )
    args = parser.parse_args()
    print(json.dumps(evaluate(args.results, args.specialist), indent=2))
