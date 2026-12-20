# Local action fine-tuning pilot

Run from the repository root. The exporter reads private TUI trajectories
and writes sensitive data to the Git-ignored `.sft/` directory. Keep the
data, generations and adapter private.

```bash
python3 -B scripts/export_sft.py
python3 -B scripts/test_export_sft.py
```

The exporter requires one game end per run and skips recorded aborts or
benchmark fallbacks. It selects Claude seats on the winning team. It holds out the most recent eligible win for each
side. At least two wins per side are required. Re-exporting after more games
can change the holdout. Preserve a fixed snapshot for repeated comparisons.

Each example pairs a seat's previous private state and abbreviated wake with
its first successful matching action. The input includes up to 850 characters
of the wake instructions and the last 1,500 characters of public events.
These are reconstructed observations. The CLI's internal context is unavailable.
Only the action JSON and end token receive training loss. Winning seats can
still make mistakes.

## Training

The pilot uses one NVIDIA GPU with BF16 support, a Linux Python 3.12 environment,
and [Nemotron Nano 4B](https://huggingface.co/nvidia/Llama-3.1-Nemotron-Nano-4B-v1.1).
The following downloads the base weights and Python dependencies.

```bash
umask 077
uv venv .sft/env --python 3.12
uv pip install --python .sft/env/bin/python torch==2.8.0 transformers==4.57.3 peft==0.18.0 \
  --index https://download.pytorch.org/whl/cu128 --index-strategy unsafe-best-match
.sft/env/bin/hf download nvidia/Llama-3.1-Nemotron-Nano-4B-v1.1 \
  --revision d552708a9d575fa8d4a690b988fd870d65279f98 \
  --include '*.json' '*.safetensors' --local-dir .sft/nano
HF_HUB_OFFLINE=1 PYTORCH_CUDA_ALLOC_CONF=expandable_segments:True \
  .sft/env/bin/python -uB scripts/train_sft.py
```

The trainer checks GPU 0, limits its allocator to 79% of device memory,
pauses between examples and waits for cooldown at 68°C. These are process
controls. Power and fan settings stay unchanged. Use a fresh `--output`
directory for each run.

One epoch updates rank-8 LoRA adapters on query and value projections in
the last eight layers. The default output is `.sft/pilot/adapter/`.
`metrics.json` compares average negative log likelihood per held-out action
token before and after training. Lower values mean higher probability for
the reference actions. The vote probe generates up to 40 tokens greedily.
It counts JSON format compliance and exact matches to the recorded decision.
It does not adjudicate game legality or measure win rate. Review `base.jsonl`
and `tuned.jsonl` beside the metrics. Use fresh Benchmark games to evaluate gameplay.

## Compare the adapter with the base model

The TUI looks for `.sft/env/bin/python`, the base checkpoint under
`.sft/nano/` and the adapter under `.sft/pilot/adapter/`. Install the decoder
in that same environment and build the TUI and proxy together.

```bash
uv pip install --python .sft/env/bin/python llguidance==1.11.0
cargo build --bins
./target/debug/botc-tui
```

Press `B`, then lowercase `n` for **Add pilot**. This adds the trained Nano 4B
to your existing pool. To compare it with the original checkpoint, select
`nemotron:base-4b` separately. With subsets enabled, any model can sit out
a game. Press uppercase `N` to change table sizes, `R` to review, and Enter
to launch. The first load
can take several seconds. Use `4` for Split or `p` to toggle autoplay.
Individual models also appear under the `nemotron:` prefix in the pool.
The pilot ID includes the first eight hexadecimal digits of the adapter
weights' SHA-256 digest so new weights receive a separate rating.

One offline Python worker loads the checkpoint and switches the adapter
on or off per seat. It uses a fresh attention cache for each action.
The worker requires 9,700 MiB free and a temperature below 68°C at startup.
The harness releases it when the game ends or closes. Local requests share
the [GPU pacing controls](harness.md#gpu-load). Keep Ollama out of the same
lineup so two model servers do not compete for device memory.

Both models receive the same prompt format as the exporter. Greedy decoding
constrains the JSON to the current task. In particular, a vote uses the
actual nominee. The model chooses support or opposition, and can pass when
eligible. Invalid yes votes are excluded on retry. Speech uses up to 320
characters without double quotes or backslashes. The local models can speak,
nominate, vote, make night choices and submit morning guesses. They do not
request additional tools, direct replies or mid-day guess updates. These
conditions differ from the unconstrained offline vote probe.

## Collect training examples

Private trajectories are enabled by default. Leave `BOTC_TRAJECTORIES`
unset when collecting games. Keep Claude demonstrations separate by running
the default export. To also include winning Nemotron players, run

```bash
python3 -B scripts/export_sft.py --include-nemotron
```

This writes `.sft/mixed/train.jsonl` and `.sft/mixed/eval.jsonl`. Each
local sample includes a `source` model key. Its request and response must
match the same model, wake and request ID and the engine must accept the
matching action. Inspect generated examples before using them as targets.
Keep the original evaluation games fixed for longitudinal comparisons.
Playing a game does not automatically retrain or overwrite the adapter.
