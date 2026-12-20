"""Run one paced LoRA epoch on a local Nemotron Nano checkpoint."""

import argparse
import hashlib
import json
import math
import os
import random
import subprocess
import time
from pathlib import Path

import torch
from export_sft import CONTEXT_LIMIT, records
from peft import LoraConfig, TaskType, get_peft_model
from transformers import AutoModelForCausalLM, AutoTokenizer

MODEL = "nvidia/Llama-3.1-Nemotron-Nano-4B-v1.1"
REVISION = "d552708a9d575fa8d4a690b988fd870d65279f98"
SEED = 42
ACCUM = 4


def temperature():
    return int(
        subprocess.check_output(
            [
                "nvidia-smi",
                "-i",
                "0",
                "--query-gpu=temperature.gpu",
                "--format=csv,noheader,nounits",
            ],
            text=True,
        ).strip()
    )


def pace(start):
    torch.cuda.synchronize()
    elapsed = time.monotonic() - start
    time.sleep(max(0.15, 2 * elapsed))
    for _ in range(30):
        if temperature() < 68:
            return
        time.sleep(2)
    raise RuntimeError("GPU still warm after cooldown")


def encode(tokenizer, row):
    messages = row["messages"]
    prompt = tokenizer.apply_chat_template(messages[:-1], add_generation_prompt=True)
    action = tokenizer.encode(messages[-1]["content"], add_special_tokens=False)
    if messages[0]["content"] == "detailed thinking on":
        prompt += tokenizer.encode("<think>\n\n</think>\n\n", add_special_tokens=False)
    if len(prompt) + len(action) + 1 > CONTEXT_LIMIT:
        raise ValueError("Example exceeds pilot context budget")
    return prompt, action + [tokenizer.eos_token_id], row["kind"]


def action_loss(model, prompt, target):
    ids = torch.tensor([prompt + target[:-1]], device="cuda")
    # Only assistant tokens contribute to the objective.
    logits = model(ids, use_cache=False, logits_to_keep=len(target)).logits[0]
    return torch.nn.functional.cross_entropy(
        logits.float(), torch.tensor(target, device="cuda")
    )


@torch.no_grad()
def evaluate(model, tokenizer, data, destination):
    model.eval()
    total = tokens = votes = valid = matches = 0
    with destination.open("w") as predictions:
        for prompt, target, kind in data:
            start = time.monotonic()
            total += action_loss(model, prompt, target).item() * len(target)
            tokens += len(target)
            pace(start)
            if kind != "vote":
                continue
            start = time.monotonic()
            votes += 1
            ids = torch.tensor([prompt], device="cuda")
            output = model.generate(
                ids,
                attention_mask=torch.ones_like(ids),
                max_new_tokens=40,
                do_sample=False,
                pad_token_id=tokenizer.eos_token_id,
            )
            text = tokenizer.decode(output[0, len(prompt) :], skip_special_tokens=True)
            gold = json.loads(tokenizer.decode(target[:-1]))
            try:
                answer = json.loads(text)
            except ValueError:
                answer = None
            args = answer.get("arguments") if isinstance(answer, dict) else None
            if isinstance(args, dict) and set(answer) == {"tool", "arguments"}:
                passed = answer["tool"] == "pass_vote" and not args
                voted = (
                    answer["tool"] == "vote"
                    and set(args) == {"nominee", "support"}
                    and type(args["nominee"]) is int
                    and type(args["support"]) is bool
                )
                valid += int(passed or voted)
                matches += int((passed or voted) and answer == gold)
            print(json.dumps({"generated": text, "expected": gold}), file=predictions)
            pace(start)
    return {
        "action_nll": total / tokens,
        "tokens": tokens,
        "votes": votes,
        "vote_format": valid,
        "vote_matches": matches,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model", type=Path, default=Path(".sft/nano"))
    parser.add_argument("--data", type=Path, default=Path(".sft/data"))
    parser.add_argument("--output", type=Path, default=Path(".sft/pilot"))
    args = parser.parse_args()
    os.umask(0o077)
    random.seed(SEED)
    torch.manual_seed(SEED)
    tokenizer = AutoTokenizer.from_pretrained(args.model, local_files_only=True)
    splits = {}
    runs = {}
    hashes = {}
    for name in ("train", "eval"):
        path = args.data / f"{name}.jsonl"
        hashes[name] = hashlib.sha256(path.read_bytes()).hexdigest()
        rows = list(records(path))
        runs[name] = sorted({r["run"] for r in rows})
        splits[name] = [encode(tokenizer, r) for r in rows]
        print(
            name,
            len(rows),
            "examples,",
            sum(len(t) for _, t, _ in splits[name]),
            "targets",
        )
    if not all(runs.values()) or set(runs["train"]) & set(runs["eval"]):
        raise ValueError("Need distinct nonempty game splits")
    if temperature() >= 65 or torch.cuda.mem_get_info()[0] < 9700 * 2**20:
        raise RuntimeError("Wait for a cool GPU with at least 9700 MiB available")
    torch.cuda.set_per_process_memory_fraction(0.79)
    base = AutoModelForCausalLM.from_pretrained(
        args.model,
        local_files_only=True,
        dtype=torch.bfloat16,
        device_map={"": 0},
    )
    model = get_peft_model(
        base,
        LoraConfig(
            task_type=TaskType.CAUSAL_LM,
            r=8,
            lora_alpha=16,
            target_modules=["q_proj", "v_proj"],
            layers_to_transform=list(range(24, 32)),
            revision=REVISION,
        ),
    )
    model.peft_config["default"].base_model_name_or_path = MODEL
    base.gradient_checkpointing_enable(
        gradient_checkpointing_kwargs={"use_reentrant": False}
    )
    model.print_trainable_parameters()
    model.train()
    longest = max(
        splits["train"], key=lambda example: len(example[0]) + len(example[1])
    )
    action_loss(model, *longest[:2]).backward()
    model.zero_grad(set_to_none=True)
    print("Memory check passed", torch.cuda.max_memory_allocated() // 2**20, "MiB")
    args.output.mkdir(parents=True)
    baseline = evaluate(model, tokenizer, splits["eval"], args.output / "base.jsonl")
    print("baseline", baseline)
    optimizer = torch.optim.AdamW(
        [p for p in model.parameters() if p.requires_grad], lr=0.0004
    )
    model.train()
    train = splits["train"]
    random.shuffle(train)
    for i in range(0, len(train), ACCUM):
        batch = train[i : i + ACCUM]
        optimizer.zero_grad(set_to_none=True)
        for prompt, target, _ in batch:
            start = time.monotonic()
            loss = action_loss(model, prompt, target)
            if not math.isfinite(loss.item()):
                raise ArithmeticError("Nonfinite loss")
            (loss / len(batch)).backward()
            pace(start)
        torch.nn.utils.clip_grad_norm_(model.parameters(), 1.0, error_if_nonfinite=True)
        optimizer.step()
        if i % 20 == 0:
            print("trained", i + len(batch), "GPU °C", temperature())
    model.save_pretrained(args.output / "adapter", save_embedding_layers=False)
    tuned = evaluate(model, tokenizer, splits["eval"], args.output / "tuned.jsonl")
    print("tuned", tuned)
    summary = {
        "model": MODEL,
        "revision": REVISION,
        "runs": runs,
        "sha256": hashes,
        "seed": SEED,
        "baseline": baseline,
        "tuned": tuned,
        "peak_mib": torch.cuda.max_memory_allocated() // 2**20,
    }
    (args.output / "metrics.json").write_text(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
