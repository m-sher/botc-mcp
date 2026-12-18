# Multi-agent TUI harness

`botc-tui` is a **monitoring + orchestration** front-end for multi-model Trouble Brewing runs.

It:

1. Creates one shared in-process game (Storyteller authority).
2. Exposes that game over a **Unix-socket tool RPC**.
3. Runs a host and one agent per player. Each can use Grok, Claude Code or OpenRouter.
4. Routes every seat's tools through its own token-bound `botc-agent-mcp` process.
5. Shows a **ratatui** board: fused agents+grimoire panel (with live noms), a live **action feed** (every agent tool call, game actions highlighted), and the selected agent's stream.

```
┌────────────────────────────────────────────────────────────┐
│ botc-tui (ratatui)                                         │
│  · SharedStore (one game)                                  │
│  · SocketServer ── engine.sock                             │
│  · polls grimoire / public log for display                 │
└───────────────┬────────────────────────────────────────────┘
                │ Unix socket tool RPC
     ┌──────────┼──────────┬──────────┐
     ▼          ▼          ▼          ▼
 botc-agent-mcp processes (one per session)
     ▲          ▲          ▲          ▲
  Claude    OpenRouter    Grok    OpenRouter
  (host)       (P0)       (P1)       (P2)
```

## Build

**Both binaries are required.** The TUI checks for `botc-agent-mcp` before launching the agents.

```bash
cargo build --bins
# produces: target/debug/botc-tui  target/debug/botc-agent-mcp  target/debug/botc-mcp
```

Only install and authenticate the backends you select. Grok uses the `grok` CLI and Claude Code uses `claude`. An all-OpenRouter table needs neither CLI.

## Run

```bash
# Preferred: build all bins, then run the TUI
cargo build --bins
cargo run --bin botc-tui

# Or run the built binary directly (so sibling botc-agent-mcp is found next to it):
./target/debug/botc-tui
```

`cargo run --bin botc-tui` alone only ensures `botc-tui` is built. The TUI checks that `botc-agent-mcp` exists at launch and refuses to spawn agents with a clear error if it does not.

### OpenRouter

Build both binaries, then set `OPENROUTER_API_KEY` in the environment of the TUI.
For an all-OpenRouter table, set `OPENROUTER_MODEL` before launch. For example, in Bash:

```bash
read -rs -p 'OpenRouter API key: ' OPENROUTER_API_KEY
export OPENROUTER_API_KEY
OPENROUTER_MODEL=openrouter/auto ./target/debug/botc-tui
```

Select a Host or player row, press `b` until it shows `openrouter`, then press `/`.
The [chat model catalog](https://openrouter.ai/models) loads in the background.
Type a search term, use the arrow keys to highlight a result and press Enter.
To use an exact `provider/model` ID, paste it and press Tab. This works even when the
catalog is unavailable and preserves suffixes such as `:free`. Esc cancels the picker.
Press `a` to copy a selection to the whole table. Press Enter on the setup screen to launch.

`OPENROUTER_MODELS` accepts comma-separated IDs for the arrow-key picker. When
`OPENROUTER_MODEL` is unset, the first preset becomes the initial selection for all sessions.
Without presets, switching to OpenRouter selects `openrouter/auto`. The results log stores
the requested ID, including any routing suffix. For comparisons between specific models,
choose explicit IDs since an automatic router may select different models across requests.

Press **`t` during setup** to cycle the [reasoning setting](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens)
for every OpenRouter seat, including the host. Set `OPENROUTER_REASONING` to choose a startup value.

| Value | Request per completion |
| --- | --- |
| `auto` (default) | Let the provider choose the reasoning budget |
| `low`, `medium`, `high` | Request an effort level |
| `1024`, `2048`, `4096` | Request that many reasoning tokens via `reasoning.max_tokens` |
| `off` | Ask the provider to disable reasoning |

Providers vary in which controls they honor. A wake may take several completions.
The budget applies to each one separately. During a game, `t` toggles automatic agent recovery.

Press **`h`** to see the selected agent's reasoning or summary if supplied.
To save completed responses' reasoning for review, set `BOTC_REASONING_DIR` to an existing
private directory before launch. The TUI creates one owner-only `<run-id>-<game-id>.jsonl`
file there. These files can reveal hidden roles. Keep them private and outside the repository.
By default the TUI keeps reasoning text in memory only.

The proxy waits locally for a turn. On a wake it sends the prompt, recent interaction history
and that seat's authorized game information to the [Chat Completions API](https://openrouter.ai/docs/api/reference/overview).
**An OpenRouter host sends the Grimoire to the provider.** Player requests use the player's
private view. The proxy adds the game token locally and checks the tool allowlist before
calling the engine. The API key goes in the HTTP authorization header.

A chat model must be able to return a JSON action in text. Native tool calling is optional.
Idle polls do not call the provider. Multiple completions per wake can incur charges.
If the model cannot follow the format, the runner limits retries. Provider or context errors
end the process and the normal per-agent reconnect budget applies.

### Setup screen

The setup screen is a roster: the player-count row on top, then **one model row per
session** (Host, P0, P1, …).

| Key | Action |
| --- | --- |
| `↑` / `↓` | Move between rows (count row / Host / P0 / P1 / …) |
| `←` / `→` or `m` / `M` | Change the focused row: player count 5–15, or that **session's model** |
| `b` | Cycle the current session through Grok, Claude Code and OpenRouter |
| `t` | Cycle reasoning for all OpenRouter seats |
| `/` | Search the OpenRouter catalog or enter a model ID on an OpenRouter row |
| `a` | Apply the focused backend and model to every session |
| `Enter` | Create the game and launch the selected agents |
| `q` | Quit and remove the session workdirs |

Grok choices come from `grok models`. Claude Code uses a curated list. Each session keeps its selected backend and model across restarts.

### Monitor screen

Three columns — **left: board** (agents + grimoire + noms) · **center: action feed** · **right: selected agent stream**. The top bar shows live progress: `phase · turn <who> · auto Ns / manual · running: <who>`.

**Board (left).** Per agent, fused status + host grimoire — not a separate grimoire pane:

| Line | Content |
| --- | --- |
| Host | `●/○` running, model, phase, `pending_host` / night wake |
| Seat | `●/○`, true role (Drunk shows face), model; second line: alive/DEAD, team, poison, monk, butler master, ghost/slayer/virgin flags; third line: **token usage** |

**Usage** shows cumulative and recent token counts. Grok and Claude Code can also report context usage. OpenRouter reports tokens per completion when supplied by the provider.

Team colours match setup (Townsfolk green, Outsider yellow, Minion/Demon red). Below the roster, a **live noms tracker**: closed nominations with yes totals (and `≥½` when they meet threshold) plus the open vote with a running tally (`P0✓ P3✗ P1–` for pass).

| Key / mouse | Action |
| --- | --- |
| `Tab` / `Shift+Tab` / **click board row** | Select agent stream (resets to live tail) |
| `Space` | Nudge waiters and respawn stopped sessions within their reconnect budget |
| `t` | Toggle automatic respawning of stopped sessions |
| `r` | Reset the selected stopped agent's reconnect cap and retry it |
| `f` | Feed filter: **all actions ↔ game-only** |
| `h` / **click stream** | Expand/collapse **thinking** for the selected agent (default: collapsed) |
| **click feed row** | Expand/collapse that action: full args (tokens redacted) + result/error |
| **wheel on feed** | Scroll the action feed history |
| `PgUp`/`PgDn`/`↑`/`↓` / **wheel on stream** | Scroll selected agent log |
| `Home` | Jump to live tail |
| `q` | Kill agents, remove workdirs, stop socket, quit |

**Action feed (center).** Always the action feed — no grimoire toggle. Every agent tool RPC, newest last, colour-coded by caller. **Game actions** highlighted (`▶` + cyan summary); info reads dimmed; errors red. **`f`** filters to game-only. **`say` / `st_announce`** show the full quote. **Click** a row to expand args/result.

**Stream pane.** OpenRouter shows a request notice, then streams the model’s JSON action and any reasoning the provider sends. Providers that return a single response show the whole action at once. The action feed shows which calls reached the engine.
Model thinking is **collapsed by default** (a one-line `· thinking… N line(s) …` stand-in) so
you see game-facing output first; **`h`** or **left-click the stream** expands that agent's
full thinking; again collapses. Expansion is **per agent**; the title shows `·think▾`/`·think▸`.
**Mouse wheel over the stream** scrolls history (same as PgUp/PgDn); wheel elsewhere is ignored.

## Turn order (scheduling)

Trouble Brewing is strictly **sequential**. `plan_ticks` (`src/harness/scheduler.rs`) still
picks **exactly one** actor (plus, rarely, a host fallback). That plan is consumed by
**`await_turn`** long-polls rather than by spawning a new headless process per turn: each
agent stays blocked in `await_turn` until it is their turn, then receives a wake payload
with why they were woken and which actions are legal.

The host is **minimal**: it is woken only for genuine Storyteller decisions and stall
fallbacks. The engine self-drives the rest — a player's `nominate` auto-opens the vote
(and records the nominator as an automatic yes so they are not offered a Vote turn),
`vote` auto-closes once everyone has acted, and the day auto-ends into night.

| Game state | Ticked this turn |
| --- | --- |
| Lobby | Host → `start_game` (normally already done by the TUI at launch) |
| Night, `pending_host` set | Host → resolve that one Storyteller decision |
| Night, `pending_night` set | **only that seat** → its night action (targeted wake prompt) |
| Day / Discussion | **one living player at a time**, seat order, `DISCUSSION_ROUNDS` (2) full table rounds — no host. A public `say.to` inserts an immediate extra wake for the target (does not consume a RR slot; directed send/receive cap 6 each) |
| Day / Discussion, rounds spent | Host → `open_nominations` |
| Day / Nominations, no open vote | Offer each eligible living player a turn. After a full pass without a nomination, the host calls `end_nominations`. |
| Day / Nominations, vote open | **one voter at a time, clockwise from the nominee**, shown the tally so far |
| Ended | nobody — auto-tick disarms |

**Stall escalation.** Each 45-second interval without progress adds a stall tick. Repeated
polling preserves the timer. After three ticks the host can skip a stuck night action.
Discussion and nomination offers advance after three ticks or eight unanswered deliveries.
Each timed-out nomination offer counts for that seat alone. A stalled vote moves to the next
pending voter each tick. Once every pending voter has had an opportunity and at least three
ticks have elapsed, the host can close voting.

The harness checks the host's delivered wake against the current game while holding the
same lock used to perform the action. If a player has already acted, the host must call
`await_turn` again. Requests supplying different values for `token`, `host_token` or
`player_token` are rejected.

The one-time **kickoff** still fans out to every agent (orientation only — the first night has
no talking); ongoing play is one turn at a time, so every speaker sees everything said before
them and votes are cast in clockwise order like the tabletop game.

## Results log (ranking corpus)

Alongside the debug log, the TUI **appends** ranking-relevant outcomes to a JSONL file
(default `botc-results.jsonl` at the repo root, override with `BOTC_RESULTS_LOG`). One JSON object per
line, schema field `v` (currently `1`). Survives quit; not under the deleted work root.

| `event` | When | Useful for |
| --- | --- | --- |
| `game_start` | After launch | Per-seat `model`, `true_character`, `team`, seed, host model |
| `death` | Exec / night / day kill | Survival metrics (`cause`: `executed` \| `night` \| `day`, event-time `phase`) |
| `nomination` | Someone is put on the block | Social targeting later |
| `game_end` | Engine `Ended` | `winner`, `reason`, per-seat `won`, starting and final roles |
| `game_abort` | Quit before end | Filter incomplete runs |
| `tick_usage` | Each headless tick with `end.usage` | Token spend + cumulative + optional context window |

Chat and full tool traces are **not** in this file (see the debug log / action feed for those).

Seat snapshots include `starting_character` and `starting_character_type` alongside the
current `true_character` and `character_type`. Assignment history and the leaderboard's role
distribution count starting roles so a minion who becomes the Imp is counted as a minion.
For older records, the reader matches the starting seat by `run_id` and seat number. It uses the final role when the start record is unavailable.

## Debug log

The TUI writes a **verbose, timestamped** trace to a file (the full-screen UI can't use
stdout). Default `/tmp/botc-tui-debug.log` (override with `BOTC_TUI_LOG`); the path is shown
in the status line at launch, and it survives quit (it is **not** under the deleted work root).

Each line is `[HH:MM:SS.mmm +elapsedms] …`. It records the state machine end to end:

- `LAUNCH` — game id, player count, ST mode, token count.
- `TICK` — every scheduler cycle: `sig` (what the engine waits on), `stall`, live `phase` /
  `pending_host` / `pending_night` / nomination state, and the routed `plan=[…]`.
- `SPAWN` / `EXIT` — per agent: resume-vs-fresh, session id, first prompt line, full argv;
  and on exit the code, whether the session was `established`, and any id regeneration.
  (`SPAWN … SKIPPED` is a defensive no-op that should not appear now that ticks only fire when idle.)
- `RPC` — every tool call through the socket: `actor tool args=… -> ok/ERR`.

So a stuck host shows up plainly: a `SPAWN Host` with no following `EXIT Host` for a long time
means the tick hung (the game waits for it — it is never skipped); repeated `TICK … plan=[Host]`
with no `RPC Host …` between them means the host agent isn't calling any tools.

## Workdirs

Each agent gets `/tmp/botc-harness-<uuid>/{host,seat0,…}/`:

- Grok uses `.grok/config.toml` and Claude Code uses `.mcp.json`. OpenRouter runs directly in the proxy.
- `agent.token` contains the local seat or host credential. The harness creates it with owner-only permissions.
- `prompt.txt` contains the latest kickoff or reconnect prompt.

On normal shutdown the harness stops the agent processes and removes the work root.

## Security notes

- Tokens are **never** put in another agent’s prompt or MCP config.
- Player proxies always inject their own token; they cannot escalate to host unless given the host token file.
- Role ACL in `botc-agent-mcp` denies host-only tools for player agents (JSON-RPC `-32602`).
- The TUI owns the game state. Only the host and authorized abilities can read the Grimoire.
- **Agents are confined to *playing*, not exploring.** `grok-build` is a software-engineering
  agent by default — given a shell it will `find`/`read` the filesystem to locate the game's
  source or *other seats' `agent.token` files*. So each headless agent is launched with the
  built-in **file/shell tools removed** (`--disallowed-tools run_terminal_command,read_file,
  list_dir,search_replace,grep,…`), leaving only the MCP dispatch tools (`search_tool`/`use_tool`)
  and planning — the game is played entirely through the `botc` MCP server, so nothing is lost.
  It also runs with `--no-memory` (don't inherit the user's global `~/.grok/AGENTS.md` / skills /
  MCP coding context) and `--sandbox` (fs/network confinement, defense in depth). All three are
  fields on `HarnessConfig` (`disallowed_tools`, `no_memory`, `grok_sandbox`). Removals must be
  self-consistent — `search_replace` (edit) requires `read_file`, so both are removed together or
  grok refuses to start.

## Continuous sessions (`await_turn`)

Agents use long-lived processes. CLI clients can resume their sessions. OpenRouter reconnects by reading the current game state and public log.

| `status` | Meaning | Agent should |
| --- | --- | --- |
| `wake` | It is this seat/host's turn; `prompt` has full instructions | Act, then `await_turn` again |
| `idle` | Server long-poll budget ended (soft; not an error) | Call `await_turn` immediately |
| tool timeout / error | Client cancelled the call | Call `await_turn` again (same seq) |
| `game_over` | Engine finished | Stop |

Each agent has its own wake sequence. A retry returns the same `wake_id` while the offer remains current. Completing an action, timing out an offer or moving to a new phase can retire the wake.

Timeouts (defaults):

- Server poll budget: **300s** (`AWAIT_SERVER_BUDGET_SECS`)
- Grok client `tool_timeouts.await_turn`: **3600s** (written into per-agent MCP config)
- Socket read timeout for `await_turn`: budget + 60s (other tools stay at 120s)

Turn routing still uses [`plan_ticks`](../src/harness/scheduler.rs); the coordinator lives in [`wake.rs`](../src/harness/wake.rs). Stall escalation uses wall-clock bumps while agents long-poll. Space in the TUI **nudges** waiters / respawns; `t` toggles auto-respawn of dead processes.

## Limitations (v1)

- Headless processes still **exit** if the model stops calling tools without `await_turn`; the TUI **respawns** with a reconnect prompt when auto-respawn is on.
- Grok auto-approval uses a **single** flag (`--yolo`). Do not also pass `--always-approve` (same clap option → CLI error).
- CLI clients use stream events to determine whether a session can resume.
- The host resolves Storyteller decisions or accepts engine defaults, regardless of backend.
- Cost: N+1 concurrent long-lived sessions (each mostly blocked in `await_turn`).
- Progression is player/engine-driven; the host is only needed for `pending_host` decisions and stall fallbacks. Dead players don't get speaking turns (they still vote with their ghost vote); day length is bounded by `DISCUSSION_ROUNDS`.

## Tests

| Suite | Command |
| --- | --- |
| Default (offline, including a scripted OpenRouter game) | `cargo test` |
| Socket / arg construction / scroll / stop | included in default suite |
| Live Grok smoke (network + auth) | `cargo test --test harness_grok_live -- --ignored --nocapture` |

## Related

- Wire protocol for a single server: [`mcp.md`](mcp.md)
- Eval orchestration notes: [`architecture.md`](architecture.md)
