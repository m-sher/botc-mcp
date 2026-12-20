"""Export accepted Trouble Brewing actions from winning seats."""

import argparse
import json
import os
import subprocess
from collections import Counter
from functools import cache
from pathlib import Path

ACTIONS = {
    "discuss": ("say", "nominate"),
    "nominate": ("nominate", "say"),
    "morning_guesses": ("submit_role_guesses",),
    "night_action": ("night_action",),
    "vote": ("vote", "pass_vote"),
}
CONTEXT_LIMIT = 16384


def nano_messages(messages, thinking=True):
    system, user = messages
    return [
        {
            "role": "system",
            "content": "detailed thinking " + ("on" if thinking else "off"),
        },
        {"role": "user", "content": system["content"] + "\n\n" + user["content"]},
    ]


@cache
def renderer():
    root = Path(__file__).resolve().parents[1]
    build = subprocess.run(
        ["cargo", "build", "--bin", "botc-agent-mcp", "--message-format=json"],
        cwd=root,
        check=False,
        capture_output=True,
        text=True,
    )
    if build.returncode:
        raise RuntimeError(build.stderr + build.stdout)
    return next(
        row["executable"]
        for row in map(json.loads, build.stdout.splitlines())
        if row.get("executable") and row["target"]["name"] == "botc-agent-mcp"
    )


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def records(path):
    with path.open() as source:
        for line in source:
            yield json.loads(line)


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
            if req["request"]["messages"][0]["content"] not in (
                "detailed thinking on",
                "detailed thinking off",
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


def render(turns):
    if not turns:
        return
    result = subprocess.run(
        [renderer(), "render-player-prompts"],
        input=compact(turns),
        capture_output=True,
        text=True,
        check=True,
    )
    for turn, messages in zip(turns, json.loads(result.stdout), strict=True):
        action = {k: turn[k] for k in ("tool", "arguments")}
        yield {
            "run": turn["run"],
            "seat": turn["actor"],
            "seq": turn["seq"],
            "kind": turn["wake"]["kind"],
            "messages": nano_messages(messages)
            + [{"role": "assistant", "content": compact(action)}],
        }


def examples(rows, count=5):
    private = wake = None
    turns = []
    for row in rows:
        if row["event"] == "session_start":
            yield from render(turns)
            turns = []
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
            private = {
                k: v
                for k, v in data.items()
                if k
                in (
                    "name",
                    "seat",
                    "alive",
                    "character_label",
                    "team_label",
                    "rules_path",
                    "private_messages_since",
                    "awaiting_action",
                    "awaiting",
                )
            }
        elif name == "await_turn" and data.get("status") == "wake":
            wake = data
        elif wake and name in ACTIONS.get(wake.get("kind"), ()):
            task, wake = wake, None
            if not private or not private.get("character_label"):
                continue
            turns.append(
                {
                    "run": row["run_id"],
                    "actor": row["actor"],
                    "seq": row["seq"],
                    "game": row.get("game_id", 1),
                    "count": count,
                    "wake": task,
                    "state": {"seat": int(row["actor"][1:]), **private},
                    "tool": name,
                    "arguments": arguments(row),
                    "result": data,
                }
            )
    yield from render(turns)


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
        samples.extend(
            local_examples(rows, seat["model"])
            if local
            else examples(rows, len(result["seats"]))
        )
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
