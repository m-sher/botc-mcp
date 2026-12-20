"""Serve one Benchmark table through a private Unix socket."""

import hashlib
import json
import os
import re
import select
import socket
import sys
import threading
from contextlib import nullcontext
from pathlib import Path

from export_sft import CONTEXT_LIMIT, compact, nano_messages

BASE = "base-4b"
WEIGHTS = Path(".sft/nano")
ADAPTER = Path(".sft/pilot/adapter")


def catalog():
    if not (WEIGHTS / "config.json").is_file():
        return []
    names = [BASE]
    path = ADAPTER / "adapter_model.safetensors"
    if path.is_file() and (ADAPTER / "adapter_config.json").is_file():
        with path.open("rb") as f:
            digest = hashlib.file_digest(f, "sha256").hexdigest()
        names.append("pilot-4b-" + digest[:8])
    return names


def choices(values):
    return "(" + "|".join(re.escape(compact(value)) for value in values) + ")"


def grammar(wake, state, roles):
    kind = wake["kind"]
    count = wake["player_count"]
    if kind == "morning_guesses":

        def array(values):
            return r"\[" + ",".join([choices(values)] * count) + r"\]"

        return (
            re.escape(
                '{"tool":"submit_role_guesses","arguments":{"day":'
                + str(wake["day"])
                + ',"roles":'
            )
            + array(roles)
            + ',"confidence":'
            + array(["low", "medium", "high"])
            + r"\}\}"
        )
    if kind == "vote":
        actions = [
            {
                "tool": "vote",
                "arguments": {"nominee": wake["nominee"], "support": support},
            }
            for support in ([False] if state.get("rejected_yes") else [True, False])
        ]
        if wake["can_pass"]:
            actions.append({"tool": "pass_vote", "arguments": {}})
        return choices(actions)
    if kind in ("discuss", "nominate"):
        target = choices(range(count))
        speech = (
            r'\{"tool":"say","arguments":\{"text":"([^"\\\x00-\x1f]|\\["\\nrt])+"(,"to":'
            + target
            + r")?\}\}"
        )
        nominations = [
            {"tool": "nominate", "arguments": {"target": i}}
            for i in wake["nomination_targets"]
        ]
        return speech + "|" + choices(nominations) if nominations else speech
    if kind != "night_action":
        raise ValueError("Unknown wake")
    schema = state["awaiting"]["schema"]
    if schema["kind"] == "pick_one":
        seats = wake["living"] if schema["living_only"] else range(count)
        payloads = [
            {"target": i}
            for i in seats
            if not schema["exclude_self"] or state["seat"] != i
        ]
    elif schema["kind"] == "pick_two":
        payloads = [
            {"a": i, "b": j} for i in range(count) for j in range(count) if i != j
        ]
    elif schema["kind"] == "ack":
        payloads = [{"kind": "ack"}]
    else:
        raise ValueError("Unknown night choice")
    return choices(
        {"tool": "night_action", "arguments": {"payload": p}} for p in payloads
    )


def extra_actions(wake, roles):
    tools = [
        {"tool": name, "arguments": {}}
        for name in (
            "get_public_state",
            "get_public_log",
            "get_private_state",
            "list_characters",
            "list_rules_topics",
        )
    ]
    extras = [
        choices(tools),
        r'\{"tool":"get_rules_topic","arguments":\{"topic":"[a-z_]+"\}\}',
    ]
    if roles:
        extras.append(
            r'\{"tool":"get_character_rules","arguments":\{"character":'
            + choices(roles)
            + r"\}\}"
        )
        if wake["kind"] != "morning_guesses":
            update = (
                r'\{"seat":'
                + choices(range(wake["player_count"]))
                + ',"role":'
                + choices(roles)
                + r',"confidence":"(low|medium|high)"\}'
            )
            extras.append(
                r'\{"tool":"update_role_guesses","arguments":\{"updates":\['
                + update
                + "(,"
                + update
                + r")*\]\}\}"
            )
    if wake["kind"] in ("discuss", "nominate"):
        extras.append(
            r'\{"tool":"day_action","arguments":\{"payload":\{"action":"slay","target":'
            + choices(range(wake["player_count"]))
            + r"\}\}\}"
        )
    return "|".join(extras)


def prepare(request):
    wake, state, roles = request["wake"], request["state"], request["roles"]
    effort = request["reasoning"]
    budget = {
        "off": 0,
        "auto": 128,
        "low": 128,
        "medium": 256,
        "high": 512,
        "1024": 1024,
        "2048": 2048,
        "4096": 4096,
    }[effort]
    return {
        "model": request["model"],
        "messages": nano_messages(request["messages"], budget > 0),
        "regex": grammar(wake, state, roles) + "|" + extra_actions(wake, roles),
        "do_sample": False,
        "reasoning_budget": budget,
        "max_new_tokens": 768,
    }


def load(ids):
    import torch
    from llguidance import LLMatcher
    from llguidance.hf import from_tokenizer
    from peft import PeftModel
    from train_sft import temperature
    from transformers import AutoModelForCausalLM, AutoTokenizer

    if temperature() >= 68 or torch.cuda.mem_get_info()[0] < 9700 * 2**20:
        raise RuntimeError(
            "Nemotron needs 9700 MiB free and GPU below 68 C. Close GPU workloads."
        )
    torch.cuda.set_per_process_memory_fraction(0.79)
    tokenizer = AutoTokenizer.from_pretrained(WEIGHTS, local_files_only=True)
    constraint_tokenizer = from_tokenizer(tokenizer)
    model = AutoModelForCausalLM.from_pretrained(
        WEIGHTS, dtype=torch.bfloat16, device_map={"": 0}, local_files_only=True
    )
    adapter = ids != {BASE}
    if adapter:
        model = PeftModel.from_pretrained(model, str(ADAPTER), local_files_only=True)
    model.eval()

    @torch.inference_mode()
    def generate(req, conn):
        tokens = tokenizer.apply_chat_template(
            req["messages"], add_generation_prompt=True
        )
        if (
            len(tokens) + req["reasoning_budget"] + req["max_new_tokens"]
            > CONTEXT_LIMIT
        ):
            raise ValueError("Observation too long")
        matcher = LLMatcher(
            constraint_tokenizer, LLMatcher.grammar_from_regex(req["regex"])
        )
        generated = []
        past = None
        pending = tokens
        ctx = (
            model.disable_adapter()
            if adapter and req["model"] == BASE
            else nullcontext()
        )

        steps = 0

        def step():
            nonlocal past, pending, steps
            while pending:
                if select.select([conn], [], [], 0)[0]:
                    raise ConnectionAbortedError()
                steps += 1
                if steps % 128 == 0:
                    while temperature() >= 68:
                        if select.select([conn], [], [], 2)[0]:
                            raise ConnectionAbortedError()
                chunk, pending = pending[:512], pending[512:]
                out = model(
                    torch.tensor([chunk], device="cuda"),
                    past_key_values=past,
                    use_cache=True,
                    logits_to_keep=1,
                )
                past = out.past_key_values
            return out.logits[0, -1]

        with ctx:
            thoughts = []
            if req["reasoning_budget"]:
                pending = pending + tokenizer.encode(
                    "<think>\n", add_special_tokens=False
                )
                for _ in range(req["reasoning_budget"]):
                    token = step().argmax().item()
                    if token == tokenizer.eos_token_id:
                        break
                    thoughts.append(token)
                    pending = [token]
                    if "</think>" in tokenizer.decode(thoughts[-8:]):
                        break
                if "</think>" not in tokenizer.decode(thoughts[-8:]):
                    pending += tokenizer.encode("\n</think>", add_special_tokens=False)
                pending += tokenizer.encode("\n\n", add_special_tokens=False)
            while not matcher.is_accepting():
                if select.select([conn], [], [], 0)[0]:
                    raise ConnectionAbortedError()
                if len(generated) >= req["max_new_tokens"]:
                    raise ValueError("Incomplete action")
                forced = matcher.compute_ff_tokens()
                if forced:
                    for token in forced:
                        if not matcher.consume_token(token):
                            raise ValueError("Invalid forced token")
                    generated.extend(forced)
                    pending = pending + forced
                    continue
                logits = step()
                mask = torch.frombuffer(
                    bytearray(matcher.compute_logit_bias()), dtype=torch.uint8
                ).to("cuda")
                logits = logits.masked_fill(mask == 0, float("-inf"))
                token = logits.argmax().item()
                if not matcher.consume_token(token):
                    raise ValueError("Invalid token")
                pending = [token]
                generated.append(token)
        text = tokenizer.decode(
            generated, skip_special_tokens=True, clean_up_tokenization_spaces=False
        )
        json.loads(text)
        return {
            "model": req["model"],
            "choices": [{"message": {"content": text}}],
            "usage": {
                "prompt_tokens": len(tokens),
                "completion_tokens": len(generated) + len(thoughts),
                "completion_tokens_details": {"reasoning_tokens": len(thoughts)},
            },
        }

    return generate


def serve(path, ids):
    if not ids or not ids.issubset(catalog()):
        raise ValueError(
            "The saved Nemotron model changed. Re-select the installed models in Benchmark."
        )

    def exit_with_parent():
        sys.stdin.buffer.read()
        os._exit(0)

    threading.Thread(target=exit_with_parent, daemon=True).start()
    generate = load(ids)
    with socket.socket(socket.AF_UNIX) as server:
        server.bind(path + ".loading")
        server.listen(16)
        os.rename(path + ".loading", path)
        while True:
            conn, _ = server.accept()
            with conn:
                try:
                    conn.settimeout(10)
                    with conn.makefile("rb") as src:
                        data = json.loads(src.readline(2**20))
                    if data["model"] not in ids:
                        raise ValueError("Wrong model")
                    req = prepare(data)
                    conn.sendall((compact(req) + "\n").encode())
                    result = generate(req, conn)
                    conn.sendall((compact(result) + "\n").encode())
                except OSError:
                    continue
                except (ValueError, KeyError, TypeError, RuntimeError) as exc:
                    try:
                        conn.sendall(
                            (
                                compact(
                                    {
                                        "error": "Nemotron generation failed: "
                                        + type(exc).__name__
                                    }
                                )
                                + "\n"
                            ).encode()
                        )
                    except OSError:
                        continue


if __name__ == "__main__":
    os.umask(0o077)
    if sys.argv[1:] == ["--catalog"]:
        print(compact(catalog()))
    else:
        try:
            serve(sys.argv[1], set(sys.argv[2:]))
        except (ValueError, RuntimeError, ImportError, OSError) as exc:
            print(f"Nemotron startup failed: {exc}", flush=True)
            sys.exit(1)
