"""Generate per-call timing and a run report from saved protocol and panel logs."""
import collections
import json
from pathlib import Path
import re
import sys


def jsonlines(path):
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text().splitlines() if line.strip()]


def union(intervals):
    total = 0
    last = 0
    for start, end in sorted(intervals):
        total += max(0, end - max(last, start))
        last = max(end, last)
    return total


def recovery_timing(rows, stages):
    calls = [(row["start_ns"], row["end_ns"]) for row in rows]
    inside = union(calls)
    span = max(end for _, end in calls) - min(start for start, _ in calls) if calls else 0
    waits = [(row["start_ns"] // 1000, row["end_ns"] // 1000)
             for row in rows if row["tool"] == "wait_for_control"]
    handoffs = []
    requests = collections.defaultdict(list)
    for stage in stages:
        if stage["label"] not in ("local control handoff wait", "control already available"):
            continue
        end = stage["end_us"]
        start = end - stage["duration_us"]
        requests[stage["request"]].append((start, end, stage["label"]))

    observed = []
    for spans in requests.values():
        start = min(start for start, _, _ in spans)
        end = max(end for _, end, _ in spans)
        if any(begin <= start and end <= finish for begin, finish in waits):
            observed.append((start, end))
            handoffs.extend((a, b) for a, b, label in spans if label == "local control handoff wait")

    complete = len(observed) == len(waits)
    # Match each traced request to a distinct call, even when calls overlap.
    # The latest eligible start leaves the most options for earlier replies.
    for start, end in sorted(observed, key=lambda span: span[1], reverse=True):
        match = max((wait for wait in waits if wait[0] <= start and end <= wait[1]), default=None)
        if match is None:
            complete = False
            break
        waits.remove(match)
    return {
        "call_seconds": round(inside / 1e9, 3),
        "between_calls_seconds": round((span - inside) / 1e9, 3),
        "handoff_wait_seconds": round(union(handoffs) / 1e6, 3) if complete else None,
    }


def analyze(directory):
    r = json.loads((directory / "result.json").read_text())
    rows = jsonlines(directory / "mcp.jsonl")
    events = jsonlines(directory / "events.jsonl")
    stages = []
    raw = (directory / "panel.log").read_text(errors="replace")
    for match in re.finditer(r"desktop-mcp trace (\d+) end (.*?) elapsed_ms=\d+ request=(\d+) unix_us=(\d+) elapsed_us=(\d+)", raw):
        span, label, request, end, elapsed = match.groups()
        stages.append({"span":int(span), "label":label, "request":int(request),
                       "end_us":int(end), "duration_us":int(elapsed)})
    r["fixture_test_passed"] = "test result: ok. 1 passed;" in raw
    r["cleanup_warning"] = "rm: cannot remove" in raw
    counters = re.search(r"workflow counters captures=(\d+) inference=(\d+)",raw)
    r["captures"], r["inference"] = map(int,counters.groups()) if counters else (None,None)
    t0 = r["start_ns"]
    r["timeline"] = []
    for c in rows:
        stage_rows = [s for s in stages if c["start_ns"]//1000 <= s["end_us"] <= c["end_ns"]//1000]
        r["timeline"].append({"tool":c["tool"],"at_s":round((c["start_ns"]-t0)/1e9,3),
                              "duration_ms":round(c["duration_ms"],2),"bytes":c["response_bytes"],
                              "error":c["error"],"status":c["fields"].get("status"),
                              "reason":c["fields"].get("message") or c["fields"].get("reason"),
                              "input_dispatch":c["fields"].get("input_dispatch"),"panel":stage_rows})
    keyboard_tokens = {
        row["fields"]["keyboard_frame_id"] for row in rows
        if row["fields"].get("keyboard_frame_id")
        and (row["tool"] == "inspect_window"
             or row["fields"].get("verification", {}).get("status") == "verified")
    }
    r["semantic_keyboard_actions"] = sum(
        row["tool"] in ("type_text", "press_key", "press_shortcut")
        and row["fields"].get("status") == "sent"
        and (bool(row["arguments"].get("target_ref")) or row["arguments"].get("frame_id") in keyboard_tokens)
        for row in rows
    )
    r["calls"] = len(rows)
    r["screenshots"] = sum(c["tool"] == "screenshot" for c in rows)
    r["errors"] = sum(c["error"] for c in rows)
    r.update(recovery_timing(rows, stages))
    r["outside_seconds"] = round(r["wall_s"]-r["call_seconds"],3)
    r["tool_counts"] = dict(collections.Counter(c["tool"] for c in rows))
    r["stage_ms"] = {k:round(sum(s["duration_us"] for s in stages if s["label"]==k)/1000,1)
                     for k in sorted({s["label"] for s in stages})}
    r["agent_last_message"] = next((e.get("message") for e in reversed(events) if e.get("message")),None)
    r["failure_reasons"] = dict(collections.Counter(c["fields"].get("reason") or c["fields"].get("message")
                                                    or c["fields"].get("status","unknown")
                                                    for c in rows if c["error"]))
    return r


def main():
    out = Path(sys.argv[1]).resolve()
    cases = json.loads((Path(__file__).with_name("cases.json")).read_text())
    results = [analyze(out/c["id"]) for c in cases if (out/c["id"]/"result.json").exists()]
    (out/"summary.json").write_text(json.dumps(results,indent=2))
    report = ["# Desktop workflow benchmark", "",
        f"{sum(r['passed'] for r in results)} of {len(results)} completed runs passed all application checks. "
        + (f"{len(cases)-len(results)} of the ten cases have no completed result." if len(results)<len(cases) else "All ten fixtures ran."), "",
        "| Fixture | Result | Wall s | Inside MCP s | Handoff wait s | Between calls s | Calls | Tool errors | Screenshot calls | All captures | Local model calls |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"]
    for r in results:
        handoff = r["handoff_wait_seconds"]
        handoff_cell = f"{handoff:.3f}" if handoff is not None else "unavailable"
        report.append(f"| {r['case']} | {'Pass' if r['passed'] else 'Fail'} | {r['wall_s']:.1f} | {r['call_seconds']:.3f} | {handoff_cell} | {r['between_calls_seconds']:.3f} | {r['calls']} | {r['errors']} | {r['screenshots']} | {r['captures']} | {r['inference']} |")
    if results:
        wall = sum(r["wall_s"] for r in results)
        inside = sum(r["call_seconds"] for r in results)
        calls = [c for r in results for c in r["timeline"]]
        report += ["","## Where the time went","",
                   f"Across {len(results)} timed runs, clients took {wall:.1f} seconds. "
                   f"{inside:.1f} seconds ({100*inside/wall:.1f}%) fell inside a public MCP call and "
                   f"{wall-inside:.1f} seconds fell outside. There were {len(calls)} calls and "
                   f"{sum(c['error'] for c in calls)} error replies.",
                   "", "| Public tool | Calls | Error replies | Total s | Returned MiB |",
                   "|---|---:|---:|---:|---:|"]
        tools = {}
        for call in calls:
            entry = tools.setdefault(call["tool"], [0,0,0,0])
            entry[0] += 1
            entry[1] += call["error"]
            entry[2] += call["duration_ms"]/1000
            entry[3] += call["bytes"]/(1024*1024)
        for tool, (n, errors, seconds, mib) in sorted(tools.items(),key=lambda entry:-entry[1][2]):
            report.append(f"| {tool} | {n} | {errors} | {seconds:.2f} | {mib:.2f} |")
        n_screens, _, sec_screens, mib_screens = tools.get("screenshot", [0,0,0,0])
        report += ["", f"Clients requested {n_screens} screenshots, taking {sec_screens:.2f} seconds inside the tool and returning {mib_screens:.2f} MiB across stdio. "
                   f"They called `click` {tools.get('click',[0])[0]} times and `move_and_click` {tools.get('move_and_click',[0])[0]} times."]
        for name in ("inspect_window", "click_accessible"):
            attempts, errors, _, _ = tools.get(name, [0, 0, 0, 0])
            report.append(f"`{name}` returned without a tool error in {attempts-errors} of {attempts} calls.")
        report.append(f"{sum(r['semantic_keyboard_actions'] for r in results)} keyboard calls reported sent using a target reference or a frame from accessibility evidence.")
        if all(r["captures"] is not None and r["inference"] is not None for r in results):
            report.append(f"The panel recorded {sum(r['captures'] for r in results)} captures across all paths and {sum(r['inference'] for r in results)} local model calls.")
        report += ["", "| Selected panel stage (inclusive) | Total s |", "|---|---:|"]
        for stage in ["X11 frame", "compare target pixels", "provider traversal", "provider reference check",
                      "shell inventory","shell reference check","X11 window inventory","X11 display geometry"]:
            seconds = sum(r["stage_ms"].get(stage,0) for r in results)/1000
            report.append(f"| {stage} | {seconds:.3f} |")
        common = collections.Counter()
        for r in results:
            common.update(r["failure_reasons"])
        report += ["","## Most frequent error replies",""]
        for reason,count in common.most_common(6):
            report.append(f"- {count} × {reason}")
        report += ["", "## Individual checks"]
    for r in results:
        report += ["",f"### {r['case']}","",r["goal"],"",
                   "The fixture checked "+", ".join(f"{k} ({'pass' if v else 'fail'})" for k,v in r["checks"].items())+".",
                   "",f"Client exit {r['exit']}. Shell provider configured {r['shell']}.",
                   "",f"[Public calls]({r['case']}/mcp.jsonl) · [Panel trace]({r['case']}/panel.log) · [Client events]({r['case']}/events.jsonl) · [Application checks]({r['case']}/result.json)"]
        if r["cleanup_warning"]:
            report.append("\nThe application checks and native test completed; temporary-directory cleanup reported a race with a desktop helper.")
        if r.get("timed_out"): report.append("\nThe 180-second client deadline expired.")
    enabled_cases = [r["case"] for r in results if r.get("accessibility_pre_enabled")]
    if enabled_cases:
        report += ["", "The private session enabled desktop accessibility before launching applications in " + ", ".join(enabled_cases) + "."]
    report += ["","## Measurement","",
        "One independent live Codex client per fixture, a fresh private Cinnamon X11 desktop at 1024 × 768, Natural (Fast) input, and local vision off. The fixture starts the production sharing controller and public stdio adapter with a test grant. Consent UI and physical user takeover are outside these tests. The last two cases omit the Cinnamon extension. Applications and test documents use a temporary home.",
        "", "Wall time starts at client launch and ends at exit. Inside MCP counts overlapping public requests once. Handoff wait is the union of panel intervals spent waiting for local input to stop during wait_for_control calls. It is included in MCP time. A wait call without matching trace data makes this value unavailable. Between calls counts gaps with no pending request from the first request to the last response. Outside includes client startup, inference, time between calls, tool-result handling and exit. It cannot be attributed exclusively to reasoning or screenshot processing. Native capture counts include internal verification. Stage durations overlap nested spans and should not be added. One run per task is descriptive and cannot establish a latency distribution.",
        "", "[Machine-readable timings and outcomes](summary.json)"]
    (out/"report.md").write_text("\n".join(report)+"\n")
    for r in results:
        print(r['case'],r['passed'],r['calls'],r['errors'],r['screenshots'],r['captures'],r['wall_s'])


if __name__ == "__main__":
    main()
