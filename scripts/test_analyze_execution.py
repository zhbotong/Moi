import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("execution_analysis", Path(__file__).with_name("analyze-execution.py"))
analysis = importlib.util.module_from_spec(spec)
spec.loader.exec_module(analysis)


class ExecutionAnalysisTest(unittest.TestCase):
    def start(self, intent):
        return {"data": {"IntentStarted": {"intent": intent, "kind": "open#0", "margin_bp": 12,
                                          "threshold_bp": 11, "limit_tolerance_bp": 1}}}

    def send(self, intent, side, fresh=True):
        return {"data": {"Execution": {"intent": intent, "lane": 0, "leg": 0, "attempt": 0,
                "venue": "hyperliquid", "stage": "send", "side": side, "qty": 2, "limit_px": 100,
                "book_fresh": fresh, "touch_px": 100.015 if side == "buy" else 99.985,
                "qty_at_limit_top20": 0,
                "books": {"hyperliquid": {"asks": [[100.015, 5]], "bids": [[99.985, 5]]}}}}}

    def test_candidates_move_buy_and_sell_limits_in_opposite_directions(self):
        events = [self.start(1), self.start(2), self.send(1, "buy"), self.send(2, "sell")]
        result = analysis.analyze(events, [1, 3])
        self.assertEqual(result["candidates"][0]["with_visible_match"], 0)
        self.assertEqual(result["candidates"][1]["with_visible_full_qty"], 2)
        self.assertEqual(result["open_attempts_with_fill"], 0, "visible depth cannot invent exchange fills")

    def test_stale_books_and_missing_telemetry_do_not_support_tuning(self):
        result = analysis.analyze([self.start(1), self.start(2), self.send(1, "buy", False)], [1, 3])
        self.assertEqual(result["diagnostics"]["missing_send"], 1)
        self.assertEqual(result["candidates"][1]["eligible_send_snapshots"], 0)
        self.assertIn("No eligible", result["assessment"])

    def test_paper_close_arrival_is_classified_without_inventing_fills(self):
        start = {"data":{"IntentStarted":{"intent":3,"kind":"close:take-profit"}}}
        send = self.send(3, "sell")
        arrival = {"data":{"Execution":dict(send["data"]["Execution"], stage="arrival", source="paper", elapsed_ms=950)}}
        response = {"data":{"Execution":dict(send["data"]["Execution"], stage="response", source="paper", outcome="price_outside_limit", filled_qty=0)}}
        abort = {"data":{"IntentAborted":{"intent":3,"reason":"第一腿未成交"}}}
        r = analysis.analyze([start, send, arrival, response, abort], [1])
        c = r["execution_by_intent_kind"]["close"]
        self.assertEqual((r["open_attempts"], c["attempts"], c["attempts_with_fill"]), (0, 1, 0))
        self.assertEqual(c["response_outcomes"], {"price_outside_limit":1})
        self.assertEqual(c["arrival_elapsed_ms"]["median"], 950)
        self.assertEqual(r["close_by_reason"]["close:take-profit"]["aborted"], 1)


if __name__ == "__main__":
    unittest.main()
