"""Run with python3 -B scripts/test_rate_models.py."""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import publish_leaderboard as publisher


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


if __name__ == "__main__":
    unittest.main()
