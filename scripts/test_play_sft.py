import json
import re
import unittest

from export_sft import compact, local_examples
from play_sft import grammar, prepare


class PlayTest(unittest.TestCase):
    def choices(self, kind, **extra):
        return {"player_count": 5, "kind": kind, "prompt": "Your turn", **extra}

    def test_vote_uses_public_nominee(self):
        wake = self.choices("vote", nominee=2, can_pass=False)
        pattern = grammar(wake, {}, [])

        def vote(n, support):
            return compact(
                {"tool": "vote", "arguments": {"nominee": n, "support": support}}
            )

        for support in (True, False):
            self.assertIsNotNone(re.fullmatch(pattern, vote(2, support)))
            self.assertIsNone(re.fullmatch(pattern, vote(4, support)))
        self.assertIsNone(
            re.fullmatch(grammar(wake, {"rejected_yes": True}, []), vote(2, True))
        )
        abstain = compact({"tool": "pass_vote", "arguments": {}})
        self.assertIsNone(re.fullmatch(pattern, abstain))
        self.assertIsNotNone(
            re.fullmatch(grammar(dict(wake, can_pass=True), {}, []), abstain)
        )

    def test_night_choices(self):
        wake = self.choices("night_action", living=[0, 1, 2, 3])
        state = {
            "seat": 0,
            "awaiting": {
                "schema": {
                    "kind": "pick_one",
                    "living_only": True,
                    "exclude_self": True,
                }
            },
        }

        def allowed(**payload):
            return re.fullmatch(
                grammar(wake, state, []),
                compact({"tool": "night_action", "arguments": {"payload": payload}}),
            )

        self.assertIsNone(allowed(target=0))
        self.assertIsNone(allowed(target=4))
        self.assertIsNotNone(allowed(target=2))
        state["awaiting"]["schema"] = {"kind": "pick_two"}
        self.assertIsNotNone(allowed(a=0, b=4))
        self.assertIsNone(allowed(a=2, b=2))

    def test_public_choices_and_guesses(self):
        wake = self.choices("nominate", nomination_targets=[1, 2])
        pattern = grammar(wake, {}, [])
        self.assertIsNone(
            re.fullmatch(
                pattern, compact({"tool": "nominate", "arguments": {"target": 3}})
            )
        )
        self.assertIsNotNone(
            re.fullmatch(
                pattern, compact({"tool": "say", "arguments": {"text": "I trust P1"}})
            )
        )
        wake = self.choices("morning_guesses", day=1)
        pattern = grammar(wake, {}, ["Empath", "Imp"])
        guesses = {
            "tool": "submit_role_guesses",
            "arguments": {"day": 1, "roles": ["Imp"] * 5, "confidence": ["low"] * 5},
        }
        self.assertIsNotNone(re.fullmatch(pattern, compact(guesses)))
        guesses["arguments"]["roles"].pop()
        self.assertIsNone(re.fullmatch(pattern, compact(guesses)))

    def test_export_matches_exact_turn_and_accepted_action(self):
        wake = self.choices(
            "vote", nominee=1, can_pass=False, wake_id="w", status="wake"
        )
        state = {"character_label": "Chef", "true_character": "Drunk"}
        req = prepare({"wake": wake, "state": state, "model": "base-4b", "roles": []})
        self.assertNotIn("Drunk", json.dumps(req))
        self.assertIn("say takes text only", req["messages"][0]["content"])
        content = compact(
            {"tool": "vote", "arguments": {"nominee": 1, "support": True}}
        )
        rows = [
            {
                "event": "tool",
                "name": "await_turn",
                "ok": True,
                "result": {"structuredContent": wake},
            },
            {"event": "chat_request", "wake_id": "w", "id": "1", "request": req},
            {
                "event": "chat_response",
                "wake_id": "w",
                "id": "1",
                "response": {"model": "base-4b", "content": content},
            },
            {
                "event": "tool",
                "name": "vote",
                "ok": True,
                "wake_id": "w",
                "arguments": {"game_id": 2, "nominee": 1, "support": True},
                "actor": "P1",
                "seq": 4,
                "run_id": "r",
            },
        ]
        (sample,) = local_examples(rows, "base-4b")
        self.assertEqual(sample["messages"][:-1], req["messages"])
        self.assertEqual(sample["messages"][-1]["content"], content)
        self.assertEqual(sample["source"], "nemotron:base-4b")
        for patch in [
            {"ok": False},
            {"wake_id": "old"},
            {"arguments": {"nominee": 2, "support": True}},
        ]:
            self.assertFalse(
                list(local_examples(rows[:-1] + [{**rows[-1], **patch}], "base-4b"))
            )


if __name__ == "__main__":
    unittest.main()
