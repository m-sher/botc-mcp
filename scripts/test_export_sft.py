import json
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from export_sft import eligible, examples, split


def tool(name, data, ok=True, **args):
    return {
        "event": "tool",
        "actor": "P2",
        "run_id": "run",
        "seq": 1,
        "name": name,
        "ok": ok,
        "result": {"structuredContent": data},
        "arguments": args,
    }


class DatasetTest(unittest.TestCase):
    def test_seat_observations_precede_only_one_accepted_action(self):
        state = tool(
            "get_private_state",
            {"seat": 2, "character_label": "Chef", "true_character": "Drunk"},
        )
        wake = tool(
            "await_turn",
            {
                "status": "wake",
                "kind": "discuss",
                "prompt": "Speak",
                "public_summary": "Dawn",
            },
        )
        accepted = tool("say", {}, text="Hello", game_id=1, token="secret")
        rows = [
            state,
            wake,
            tool("say", {}, False, text="failed"),
            tool("vote", {}, support=True),
            accepted,
            accepted,
            tool("get_private_state", {"character_label": "future"}),
        ]
        (sample,) = examples(rows)
        messages = sample["messages"]
        self.assertEqual(
            json.loads(messages[-1]["content"]),
            {"tool": "say", "arguments": {"text": "Hello"}},
        )
        self.assertIn("Chef", messages[1]["content"])
        for hidden in ["Drunk", "failed", "secret", "future", "Hello"]:
            self.assertNotIn(hidden, str(messages[:-1]))

    def test_full_wake_rules_and_prior_actions_only(self):
        prompt = "Speak. " + "x" * 2000 + " End of wake."
        wake = tool(
            "await_turn", {"status": "wake", "kind": "discuss", "prompt": prompt}
        )
        first, second = examples(
            [
                tool(
                    "get_private_state",
                    {"seat": 2, "character_label": "Chef", "alive": True},
                ),
                wake,
                tool("say", {}, text="Earlier claim"),
                wake,
                tool("say", {}, text="Future claim"),
            ],
            7,
        )
        system, user, _ = second["messages"]
        self.assertEqual(system["content"], "detailed thinking on")
        for text in [
            prompt,
            "Players at table: 7",
            "Tool descriptors:",
            '"alive":true',
            "Your role rules:",
            "docs/roles/townsfolk/chef.md",
            "Earlier claim",
        ]:
            self.assertIn(text, user["content"])
        self.assertNotIn("Earlier claim", first["messages"][1]["content"])
        self.assertNotIn("Future claim", user["content"])

    def test_reconnect_and_idle_clear_wakes(self):
        state = tool("get_private_state", {"character_label": "Empath"})
        wake = tool("await_turn", {"status": "wake", "kind": "vote", "prompt": "Vote"})
        for reset in [
            {"event": "session_start"},
            tool("await_turn", {"status": "idle"}),
        ]:
            self.assertFalse(list(examples([state, wake, reset, tool("vote", {})])))

    def test_select_winners_and_reject_forced_results(self):
        with TemporaryDirectory() as tmp:
            run = Path(tmp) / "run"
            run.mkdir()
            end = {
                "event": "game_end",
                "winner": "Evil",
                "ts_unix_ms": 1,
                "run_id": run.name,
                "seats": [
                    {"seat": 0, "backend": "claude", "won": False},
                    {"seat": 1, "backend": "openrouter", "won": True},
                    {"seat": 2, "backend": "claude", "won": True},
                ],
            }
            game = run / "game.jsonl"
            game.write_text(json.dumps(end) + "\n")
            rows = [
                tool("get_private_state", {"character_label": "Imp"}),
                tool(
                    "await_turn", {"status": "wake", "kind": "vote", "prompt": "Vote"}
                ),
                tool("vote", {}, nominee=0, support=True),
            ]
            (run / "P2.jsonl").write_text("\n".join(map(json.dumps, rows)))
            self.assertEqual(len(eligible(run)[2]), 1)
            with game.open("a") as out:
                print(json.dumps({"event": "benchmark_fallback"}), file=out)
            self.assertIsNone(eligible(run))

    def test_holdout_keeps_whole_games(self):
        games = {
            str(i): (i, side, [str(i)] * 2)
            for i, side in enumerate(["Good", "Evil", "Good", "Evil"])
        }
        self.assertEqual(
            split(games), {"train": ["0", "0", "1", "1"], "eval": ["2", "2", "3", "3"]}
        )


if __name__ == "__main__":
    unittest.main()
