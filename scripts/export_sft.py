"""Export accepted Trouble Brewing actions from winning seats."""

import argparse
import json
import os
from collections import Counter
from pathlib import Path

ACTIONS = {
    "discuss": ("say", "nominate"),
    "nominate": ("nominate", "say"),
    "morning_guesses": ("submit_role_guesses",),
    "night_action": ("night_action",),
    "vote": ("vote", "pass_vote"),
}
SYSTEM = """detailed thinking off
Play Trouble Brewing to win for your team. Return one JSON action {"tool":"name","arguments":{}} without commentary or game_id. Use integer seat IDs. say takes %s. nominate takes target. vote takes nominee and boolean support. pass_vote takes no arguments. night_action takes payload. submit_role_guesses takes day, roles and confidence arrays in seat order with low, medium or high confidence."""


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def records(path):
    with path.open() as source:
        for line in source:
            yield json.loads(line)


def prompt_messages(task, data, *, directed=True):
    private = {
        key: data[key]
        for key in (
            "seat",
            "character_label",
            "team_label",
            "private_messages_since",
        )
        if key in data
    }
    brief = task["prompt"].split("## How to check", 1)[0][:850]
    public = task.get("public_summary", "")
    roster, _, events = public.partition("recent public events:")
    question = "\n".join(
        [
            "Private state " + compact(private),
            brief,
            roster,
            "Recent public events",
            events[-1500:],
            "Allowed tools " + ", ".join(ACTIONS[task["kind"]]),
        ]
    )
    return [
        {
            "role": "system",
            "content": SYSTEM % ("text and optional to" if directed else "text only"),
        },
        {"role": "user", "content": question},
    ]


def arguments(row):
    return {
        k: v
        for k, v in row["arguments"].items()
        if k not in ("game_id", "token", "player_token", "host_token")
    }


def local_examples(rows, model):
    request = response = wake = None
    for row in rows:
        event = row["event"]
        if event == "session_start":
            request = response = wake = None
        elif event == "tool" and row["name"] == "await_turn":
            request = response = None
            wake = row["result"]["structuredContent"] if row["ok"] else None
        elif event == "chat_request":
            request = row
            response = None
        elif event == "chat_response":
            response = row
        elif event == "tool" and request and response and wake:
            req, reply = request, response
            request = response = None
            if not row["ok"] or row["name"] not in ACTIONS.get(wake.get("kind"), ()):
                continue
            if not (
                req["id"] == reply["id"]
                and req["wake_id"]
                == reply["wake_id"]
                == row["wake_id"]
                == wake["wake_id"]
                and req["request"]["model"] == reply["response"].get("model") == model
            ):
                continue
            content = reply["response"].get("content")
            if not content:
                continue
            try:
                action = json.loads(content)
            except json.JSONDecodeError:
                continue
            if action != {
                "tool": row["name"],
                "arguments": arguments(row),
            }:
                continue
            yield {
                "run": row["run_id"],
                "seat": row["actor"],
                "seq": row["seq"],
                "kind": wake["kind"],
                "source": "nemotron:" + model,
                "messages": req["request"]["messages"]
                + [{"role": "assistant", "content": content}],
            }
            wake = None


def examples(rows):
    private = wake = None
    for row in rows:
        if row["event"] == "session_start":
            private = wake = None
        if row["event"] != "tool":
            continue
        name = row["name"]
        if name == "await_turn":
            wake = None
        if not row["ok"]:
            continue
        data = row["result"].get("structuredContent", {})
        if name == "get_private_state":
            private = data
        elif name == "await_turn" and data.get("status") == "wake":
            wake = data
        elif wake and name in ACTIONS.get(wake.get("kind"), ()):
            task, wake = wake, None
            if not private or "character_label" not in private:
                continue
            args = arguments(row)
            yield {
                "run": row["run_id"],
                "seat": row["actor"],
                "seq": row["seq"],
                "kind": task["kind"],
                "messages": prompt_messages(task, private)
                + [
                    {
                        "role": "assistant",
                        "content": compact({"tool": name, "arguments": args}),
                    },
                ],
            }


def eligible(directory, include_nemotron=False):
    game = list(records(directory / "game.jsonl"))
    end = [r for r in game if r["event"] == "game_end"]
    if len(end) != 1 or any(
        r["event"] in ("game_abort", "benchmark_fallback") for r in game
    ):
        return None
    result = end[0]
    if result["run_id"] != directory.name:
        raise ValueError(f"Wrong outcome in {directory.name}")
    samples = []
    for seat in result["seats"]:
        local = include_nemotron and seat["backend"] == "nemotron"
        if not seat["won"] or (seat["backend"] != "claude" and not local):
            continue
        actor = f"P{seat['seat']}"
        rows = list(records(directory / f"{actor}.jsonl"))
        if any(r["run_id"] != directory.name or r["actor"] != actor for r in rows):
            raise ValueError(f"Mixed seat or run in {directory.name}/{actor}")
        if any(
            r["event"] in ("stream_timeout", "shutdown_timeout", "spawn_error")
            for r in rows
        ):
            continue
        samples.extend(local_examples(rows, seat["model"]) if local else examples(rows))
    if samples:
        return result["ts_unix_ms"], result["winner"], samples
    return None


def split(games):
    held = set()
    for side in ("Good", "Evil"):
        ids = [k for k, (_, winner, _) in games.items() if winner == side]
        if len(ids) < 2:
            raise ValueError(f"Need at least two eligible {side} wins")
        held.add(max(ids, key=lambda k: (games[k][0], k)))
    datasets = {"train": [], "eval": []}
    for key, (_, _, rows) in games.items():
        datasets["eval" if key in held else "train"].extend(rows)
    return datasets


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(
            os.environ.get("BOTC_RESULTS_LOG", "botc-results.jsonl") + ".trajectories"
        ),
    )
    parser.add_argument("--output", type=Path, default=Path(".sft/data"))
    parser.add_argument(
        "--include-nemotron",
        action="store_true",
        help="Also include accepted actions from local Nemotron winners",
    )
    args = parser.parse_args()
    os.umask(0o077)
    games = {}
    for path in sorted(args.root.glob("*/game.jsonl")):
        game = eligible(path.parent, args.include_nemotron)
        if game:
            games[path.parent.name] = game
    datasets = split(games)
    if args.include_nemotron and args.output == Path(".sft/data"):
        args.output = Path(".sft/mixed")
    args.output.mkdir(parents=True, exist_ok=True)
    for name, rows in datasets.items():
        with (args.output / f"{name}.jsonl").open("w") as dest:
            for row in rows:
                print(compact(row), file=dest)
        print(
            name,
            len(rows),
            dict(Counter(r["kind"] for r in rows)),
            len({r["run"] for r in rows}),
            "games",
        )


if __name__ == "__main__":
    main()
