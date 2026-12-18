"""Run with python3 -B scripts/test_rate_models.py."""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import publish_leaderboard as publisher
from rate_models import build_contests, load_game_ends


class RatingTests(unittest.TestCase):
    def test_missing_log_preserves_ratings(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "missing.jsonl"
            ratings = Path(tmp) / "ratings.json"
            ratings.write_text('{"ratings": ["existing"]}')
            result = subprocess.run(
                [sys.executable, "-B", Path(__file__).with_name("rate_models.py"),
                 "--log", log, "--out", ratings],
                capture_output=True, text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(str(log), result.stderr)
            self.assertEqual(ratings.read_text(), '{"ratings": ["existing"]}')

    def test_failed_rating_cycle_skips_publication(self):
        failure = subprocess.CalledProcessError(1, "rate_models.py")
        args = ["publish_leaderboard.py", "--url", "https://example.invalid",
                "--token", "test", "--once"]
        with (
            patch.object(sys, "argv", args),
            patch.object(publisher, "_load_dotenv"),
            patch.object(publisher, "recompute", side_effect=failure),
            patch.object(publisher, "build_payload") as build_payload,
            patch.object(publisher, "publish") as publish,
            patch("builtins.print"),
            self.assertRaises(SystemExit) as exit_status,
        ):
            publisher.main()
        self.assertEqual(exit_status.exception.code, 1)
        build_payload.assert_not_called()
        publish.assert_not_called()

    def test_legacy_conversion_matches_run_and_seat(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "games.jsonl"
            log.write_text(
                '{"event":"game_start","run_id":"a","seats":[{"seat":2,"character_type":"Minion"}]}\n'
                '{"event":"game_start","run_id":"b","seats":[{"seat":2,"character_type":"Demon"}]}\n'
                '{"event":"game_end","run_id":"a","seats":[{"seat":2,"character_type":"Demon"}]}\n'
            )
            seat = load_game_ends(log)[0]["seats"][0]
            self.assertEqual(seat["starting_character_type"], "Minion")
            self.assertEqual(seat["character_type"], "Demon")

    def test_matrix_uses_assignments_with_legacy_fallback(self):
        _, _, _, matrix = build_contests([{"seats": [
            {"model": "converted", "starting_character_type": "Minion", "character_type": "Demon"},
            {"model": "legacy", "character_type": "Demon"},
        ]}])
        self.assertEqual(matrix["converted"]["Minion"], 1)
        self.assertEqual(matrix["converted"]["Demon"], 0)
        self.assertEqual(matrix["legacy"]["Demon"], 1)


if __name__ == "__main__":
    unittest.main()
