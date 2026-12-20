# botc-mcp

Rust **MCP server** for model agents to play **Blood on the Clocktower** —
**Trouble Brewing** only. Authoritative Storyteller state, public table chat,
token-scoped private ST→player info.

## Status

**Implemented:** full TB engine + tool surface + line-delimited JSON-RPC MCP
stdio transport (thin stub; full `rmcp` SDK deferred). See design status in the
spec linked below.

## Docs

| Doc | Purpose |
| --- | --- |
| [`AGENTS.md`](AGENTS.md) | Implementer rules (Drunk face, auth, no whispers) |
| [`docs/architecture.md`](docs/architecture.md) | Architecture & module map |
| [`docs/mcp.md`](docs/mcp.md) | MCP JSON-RPC wire protocol & tools |
| [Benchmark mode](docs/harness.md#benchmark-mode) | Compare models, plan a game and review local rankings |
| [`docs/superpowers/specs/2026-07-08-botc-mcp-engine-design.md`](docs/superpowers/specs/2026-07-08-botc-mcp-engine-design.md) | Engine design spec |
| [`docs/superpowers/plans/2026-07-08-botc-mcp-engine.md`](docs/superpowers/plans/2026-07-08-botc-mcp-engine.md) | Implementation plan |
| [`docs/README.md`](docs/README.md) | Simulation rules index (roles, night order, …) |

## Development

Requires a recent stable Rust toolchain (`rustfmt` + `clippy` components).

```bash
# Build library + binaries
cargo build --bins

# Unit + integration tests (scenarios under tests/)
cargo test

# Format + lint (same checks as pre-commit)
cargo fmt --all
cargo clippy --all-targets -- -D warnings

# MCP server on stdin/stdout (line-delimited JSON-RPC 2.0)
cargo run --bin botc-mcp

# Monitor Grok, Claude Code, OpenRouter and Ollama agents
cargo run --bin botc-tui
```

For a [local Ollama table](docs/harness.md#ollama), pull the model, build both
binaries with `cargo build --bins` and run
`BOTC_OLLAMA_MODEL=qwen3.5:9b ./target/debug/botc-tui`.

For [OpenRouter setup](docs/harness.md#openrouter), export `OPENROUTER_API_KEY` and
start the TUI with `OPENROUTER_MODEL=openrouter/auto ./target/debug/botc-tui`.
Use `/` on an OpenRouter row to search the live catalog or enter an exact chat model ID.

The TUI saves [private trajectories](docs/harness.md#private-trajectories) by default.
These include hidden roles, private guesses and available reasoning. Set
`BOTC_TRAJECTORIES=0` before launch to disable them.

For the [local Nemotron LoRA pilot](docs/sft.md#compare-the-adapter-with-the-base-model),
press `B` then `n` to select the installed base and adapter in Benchmark mode.
The [training guide](docs/sft.md) covers setup and private dataset export.

Press `?` in the [TUI](docs/harness.md#monitor-screen) for shortcuts and log locations.
Start on **Table** to follow conversation and voting. Click a seat to inspect the agent,
or press `w` to follow the current turn. Press `4` for Split and Esc to return to Table.

To [benchmark models](docs/harness.md#benchmark-mode), press `B` in setup,
select at least two models with Space and press `R` to review teams.
Use ← and → to compare alternatives. Press Enter to start the displayed game.
Press `p` on the review screen or during play to toggle autoplay of the next
recommended games. Hosted calls may incur charges. Split (`4`) shows the
current leaderboard. Run `./target/debug/botc-benchmark rankings` to review the results.

### Pre-commit hook

Hooks live in [`.githooks/`](.githooks/) (tracked). Enable once per clone:

```bash
git config core.hooksPath .githooks
```

On each commit, the hook runs `cargo fmt --all -- --check` and
`cargo clippy --all-targets -- -D warnings` (fails the commit if either fails).

See [`docs/harness.md`](docs/harness.md) for the multi-agent harness architecture.

Protocol and tool arguments: [`docs/mcp.md`](docs/mcp.md).

In-process smoke (no stdio):

```bash
cargo run --example harness_smoke
```

Rust modules: `src/` — `auth`, `comms`, `game`, `roles`, `tools`, `store`,
`mcp_server`, `rng`, `error`.

## License

Code: MIT OR Apache-2.0 (see `Cargo.toml`).  
Rules text: paraphrased reference; game © The Pandemonium Institute.
