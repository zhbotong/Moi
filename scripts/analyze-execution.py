#!/usr/bin/env python3
"""Read-only IOC execution analysis; accepts a Moi database or an exported event array.

Example: python3 scripts/analyze-execution.py --db /opt/moi/data/moi.db --bot-id 2
Candidates compare visible send-time depth, NOT exchange fills or profitability.
"""
import argparse
import collections
import json
import math
from pathlib import Path
import sqlite3
import statistics


def percentiles(values):
    values = sorted(x for x in values if isinstance(x, (int, float)) and math.isfinite(x))
    if not values:
        return None
    return {"n": len(values), "median": round(statistics.median(values), 3),
            "p90": round(values[math.ceil(len(values) * .9) - 1], 3)}


def execution_scope(starts, traces, fills, aborted):
    groups = {}
    for trace in traces:
        if trace.get("intent") in starts and trace.get("leg") == 0:
            key = (trace["intent"], trace.get("lane"), trace.get("attempt"), trace.get("venue"))
            groups.setdefault(key, {})[trace.get("stage")] = trace
    arrivals = [g["arrival"] for g in groups.values() if "arrival" in g]
    responses = [g["response"] for g in groups.values() if "response" in g]
    return {
        "attempts": len(starts), "attempts_with_fill": len(set(starts) & fills),
        "aborted": len(set(starts) & aborted.keys()),
        "abort_reasons": dict(collections.Counter(aborted[i] for i in starts if i in aborted)),
        "attempts_with_send": sum("send" in g for g in groups.values()),
        "attempts_with_arrival": len(arrivals),
        "response_outcomes": dict(collections.Counter(t.get("outcome", "unknown") for t in responses)),
        "source_counts": dict(collections.Counter(t.get("source", "live") for t in responses)),
        "arrival_elapsed_ms": percentiles(t.get("elapsed_ms") for t in arrivals),
        "arrival_book_age_ms": percentiles(t.get("book_age_ms") for t in arrivals),
        "note": "Paper arrival telemetry describes the local simulator; live exchange arrival books are not observed. Repeated attempts are not independent opportunities.",
    }


def analyze(events, tolerances):
    starts, fills, aborted, traces = {}, set(), {}, []
    for row in events:
        data = row.get("json", row.get("data", {}))
        if isinstance(data, str):
            data = json.loads(data)
        if "IntentStarted" in data:
            v = data["IntentStarted"]
            starts[v["intent"]] = v
        elif "Fill" in data:
            fills.add(data["Fill"]["intent"])
        elif "IntentAborted" in data:
            v = data["IntentAborted"]
            aborted[v["intent"]] = v["reason"]
        elif "Execution" in data:
            traces.append(data["Execution"])
    opens = {i: s for i, s in starts.items() if s["kind"].startswith("open#") and "maker" not in s["kind"]}
    groups = {}
    for t in traces:
        if t.get("intent") not in opens or t.get("leg") != 0:
            continue
        key = (t["intent"], t["lane"], t["leg"], t["attempt"], t["venue"])
        groups.setdefault(key, {})[t["stage"]] = t
    sends = [g["send"] for g in groups.values() if "send" in g]
    decisions = [g["decision"] for g in groups.values() if "decision" in g]
    responses = [g["response"] for g in groups.values() if "response" in g]
    headrooms = {i: s["margin_bp"] - s["threshold_bp"] for i, s in opens.items()
                 if s.get("margin_bp") is not None and s.get("threshold_bp") is not None}
    high = {i for i, h in headrooms.items() if h >= 10}
    result = {
        "scope": "E1 first-leg opening attempts; repeated attempts are not independent opportunities",
        "intents_all": len(starts), "open_attempts": len(opens),
        "open_attempts_with_fill": len(set(opens) & fills),
        "open_fill_rate": len(set(opens) & fills) / len(opens) if opens else None,
        "abort_reasons_all": dict(collections.Counter(aborted.values())),
        "headroom_bp": percentiles(headrooms.values()),
        "headroom_at_least_10bp": {"attempts": len(high), "aborted": len(high & aborted.keys()), "with_fill": len(high & fills)},
        "diagnostics": {
            "open_attempts_with_send": len({s["intent"] for s in sends}),
            "missing_send": len(set(opens) - {s["intent"] for s in sends}),
            "missing_book_at_send": sum(s.get("touch_px") is None for s in sends),
            "not_fresh_at_send": sum(not s.get("book_fresh", False) for s in sends),
            "no_visible_match_at_decision": sum(d.get("touch_px") is not None and d.get("qty_at_limit_top20", 0) <= 0 for d in decisions),
            "no_visible_match_at_send": sum(s.get("touch_px") is not None and s.get("qty_at_limit_top20", 0) <= 0 for s in sends),
            "queue_ms": percentiles(s.get("queue_ms") for s in sends),
            "http_roundtrip_ms": percentiles(r.get("http_elapsed_ms") for r in responses),
            "send_book_age_ms": percentiles(s.get("book_age_ms") for s in sends),
            "outcomes": dict(collections.Counter(r.get("outcome", "unknown") for r in responses)),
        },
        "candidate_basis": "Fresh LOCAL send-time top-20 depth only; ignores queue competition, subsequent price moves, hedge cost and PnL. Not a predicted fill rate.",
        "candidates": [],
    }
    eligible = [s for s in sends if s.get("book_fresh") and opens[s["intent"]].get("limit_tolerance_bp") is not None]
    for tol in tolerances:
        any_match = full_match = 0
        for s in eligible:
            old_tol = opens[s["intent"]]["limit_tolerance_bp"]
            buy = s["side"] == "buy"
            limit = s["limit_px"] * math.exp((tol - old_tol) / 1e4 * (1 if buy else -1))
            levels = s["books"][s["venue"]]["asks" if buy else "bids"]
            qty = sum(q for px, q in levels if (px <= limit if buy else px >= limit))
            any_match += qty > 0
            full_match += qty + 1e-9 >= s["qty"]
        result["candidates"].append({"tolerance_bp": tol, "eligible_send_snapshots": len(eligible),
                                      "with_visible_match": any_match, "with_visible_full_qty": full_match})
    closes = {i: s for i, s in starts.items() if s["kind"].startswith("close:")}
    result["execution_by_intent_kind"] = {
        "open": execution_scope(opens, traces, fills, aborted),
        "close": execution_scope(closes, traces, fills, aborted),
    }
    result["close_by_reason"] = {
        kind: execution_scope({i: s for i, s in closes.items() if s["kind"] == kind}, traces, fills, aborted)
        for kind in sorted({s["kind"] for s in closes.values()})
    }
    result["close_cost_budgets"] = [t for t in traces if t.get("stage") == "close_budget"]
    result["close_budget_blocked_notices"] = [t for t in traces if t.get("stage") == "close_budget_blocked"]
    result["assessment"] = ("No eligible send-time snapshots; historical no-fill counts cannot identify an effective tolerance. Keep the existing tolerance pending evidence."
                            if not eligible else "Compare candidates with actual outcomes and hedge PnL before changing tolerance; this report does not select a trading parameter automatically.")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--db", type=Path)
    source.add_argument("--events-json", type=Path)
    parser.add_argument("--bot-id", type=int, required=True)
    parser.add_argument("--tolerances", default="1,2,3,5")
    args = parser.parse_args()
    tolerances = [float(v) for v in args.tolerances.split(",")]
    if not all(math.isfinite(v) and 0 <= v <= 20 for v in tolerances):
        parser.error("tolerances must be finite and between 0 and 20 bp")
    if args.db:
        conn = sqlite3.connect(args.db.resolve().as_uri() + "?mode=ro", uri=True)
        conn.row_factory = sqlite3.Row
        rows = [dict(r) for r in conn.execute("SELECT bot_id,ts,kind,json FROM bot_events WHERE bot_id=? ORDER BY id", (args.bot_id,))]
        conn.close()
    else:
        rows = [r for r in json.loads(args.events_json.read_text()) if r.get("bot_id") == args.bot_id]
    print(json.dumps(analyze(rows, tolerances), ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
