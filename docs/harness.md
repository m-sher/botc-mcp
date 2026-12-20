# Multi-agent TUI harness

`botc-tui` is a **monitoring + orchestration** front-end for multi-model Trouble Brewing runs.

It:

1. Creates one shared in-process game (Storyteller authority).
2. Exposes that game over a **Unix-socket tool RPC**.
3. Runs one agent per player. Standard games use a host agent. [Benchmark mode](#benchmark-mode) uses the engine as host.
4. Routes each agent's tools through its own token-bound `botc-agent-mcp` process.
5. Opens the live Table with a public conversation, vote tracker and operator Grimoire. The Board, Calls, Agent and Split tabs provide more detail.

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

Build the TUI, its `botc-agent-mcp` proxy and the benchmark CLI together.

```bash
cargo build --bins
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

### Ollama

Run a local server on `127.0.0.1:11434`. If Ollama is already running, use
the existing server. Otherwise run this in a separate terminal.

```sh
OLLAMA_NO_CLOUD=1 OLLAMA_NUM_PARALLEL=1 ollama serve
```

If WSL exposes the same GPU through both Vulkan and CUDA, set
`OLLAMA_VULKAN=0 VK_DRIVER_FILES=/dev/null` on the server command to select CUDA.

```sh
ollama pull qwen3.5:9b
cargo build --bins
BOTC_OLLAMA_MODEL=qwen3.5:9b ./target/debug/botc-tui
```

The preset takes precedence over OpenRouter presets for every seat, including
the Storyteller. Use the exact name from `ollama list`. Press `+` to add players
and Enter to launch. For a mixed game, select a seat, choose **Ollama** and
press `/` to refresh the installed model list. Check assignments after using
`s`, which can select hosted models from game history.

When Ollama hosts, the engine uses seeded defaults for Storyteller night
decisions. This keeps free-text model responses from revealing hidden
conditions to players. The local host still manages day progression.

Local seats use the same scheduled turns and tool permissions as OpenRouter.
They send prompts to the loopback server directly, without a provider key.
The runner requests JSON with thinking disabled, a context of 24,576 tokens,
a batch size of 128 and up to 512 generated tokens per action. It asks Ollama
to unload the model after 30 seconds of inactivity. Use a model that supports JSON output
and fits in local memory. The stream panel displays action text and the usage
log records the server's prompt and completion counts. Morning guesses stay
private. Local models have their own rating keys such as `ollama:qwen3.5:9b`.

#### GPU load

All local game seats under the same Linux account share one inference slot
through `~/.cache/botc-mcp/ollama.lock`. Each request sets a cooldown of twice its
duration, bounded between 3 and 15 seconds. Idle time counts toward the
cooldown. The previous seat can submit its action immediately.
Long queues can use up the 120-second morning window.

Before each request the runner checks the highest GPU temperature reported
by `nvidia-smi` when available. At 70°C or above it waits for a reading of
65°C or below, checking every five seconds while the turn is current.
If the initial reading is unavailable, time limits still apply. These checks
leave running requests, other apps, power settings and fan controls alone.
GPU power and fan speed can still spike during a request.

### OpenRouter

Build both binaries, then set `OPENROUTER_API_KEY` in the environment of the TUI.
For an all-OpenRouter table, set `OPENROUTER_MODEL` before launch. For example, in Bash:

```bash
read -rs -p 'OpenRouter API key: ' OPENROUTER_API_KEY
export OPENROUTER_API_KEY
OPENROUTER_MODEL=openrouter/auto ./target/debug/botc-tui
```

Click a seat, choose **OpenRouter** in the editor and click **Choose model** or press `/`.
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

Click the **reasoning** control or press **Shift+T** to choose a budget directly. Press **`t` during setup** to cycle the [reasoning setting](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens)
for every OpenRouter seat, including the host, and [local Nano seats](sft.md#compare-the-adapter-with-the-base-model). Set `OPENROUTER_REASONING` to choose a startup value.

| Value | Request per completion |
| --- | --- |
| `auto` (default) | Let the provider choose the reasoning budget |
| `low`, `medium`, `high` | Request an effort level |
| `1024`, `2048`, `4096` | Request that many reasoning tokens via `reasoning.max_tokens` |
| `off` | Ask the provider to disable reasoning |

Providers vary in which controls they honor. A wake may take several completions.
The budget applies to each one separately. During a game, `t` toggles automatic agent recovery.

Press **`h`** to see the selected agent's reasoning or summary if supplied.
For a separate OpenRouter reasoning file, set `BOTC_REASONING_DIR` to an existing
private directory before launch. The TUI creates one owner-only `<run-id>-<game-id>.jsonl`
file there. These files can reveal hidden roles. Keep them private and outside the repository.
The [private trajectories](#private-trajectories) also include available reasoning by default.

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

Select a seat from the roster. The editor appears alongside it or underneath on a
small terminal. Click a backend and choose a model. Click a result to use it, or
type a search and press Enter to accept the highlighted result. Changes apply to
the selected seat immediately. Choose **Players only** to keep a separate host
model or **All seats** to give the whole table the same backend and model.

| Control | Action |
| --- | --- |
| `+` / `-` | Set the player count between 5 and 15 |
| `↑` / `↓`, Tab / Shift+Tab or wheel | Move between seats and the count row |
| `←` / `→` | Cycle models or change the player count on the count row |
| `b` / `/` | Cycle backends / search the current backend |
| `B` | Open [Benchmark mode](#benchmark-mode) |
| `a` / `p` | Copy to all seats / players only |
| `t` / Shift+T | Cycle the OpenRouter and Nano reasoning preset / open the menu |
| `r` / `s` | Reroll roles / suggest models for fixed roles in an unranked game |
| Enter | Launch with the displayed roles and models |
| `?` | Show shortcuts, backend paths and log locations |
| `q` / Esc | Quit setup |

Grok choices come from `grok models`. At startup, the Claude picker reads the
newest usable Claude Code catalog in `~/.claude/cache/model-catalog/` or
`$CLAUDE_CONFIG_DIR/cache/model-catalog/` when configured. It skips disabled
and deprecated entries and defaults to the first listed Opus model, or the
first available model if Opus is absent. The picker labels the built-in
fallback when the cache is missing or unreadable.

For an unlisted Claude model, press `/`, type or paste a full versioned ID
such as `claude-opus-5-5`, then press Tab. The ID stays in the picker for this
session. Claude Code determines access when the agent runs.

For a Claude subscription, sign in with `claude auth login --claudeai`.
On Linux the harness checks the login in `$CLAUDE_CONFIG_DIR` or
`~/.claude` before launching any players. When the access token has less
than five minutes left, the harness asks Claude Code to refresh it once
for the table. The same check runs on reconnect. Each Claude process gets
the access token and a separate configuration directory. The refresh
token stays out of seat directories.

If refresh fails, sign in again and retry the launch. Setting
`ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` bypasses stored login
refresh. Replace expired environment credentials before restarting the TUI.
See [Claude Code authentication](https://code.claude.com/docs/en/authentication)
and [OAuth environment variables](https://code.claude.com/docs/en/env-vars).

OpenRouter supports its catalog and exact IDs. Each agent keeps its selection across reconnects.

### Benchmark mode

For the [local Nemotron comparison](sft.md#compare-the-adapter-with-the-base-model),
press `B` then lowercase `n` in setup to add the pilot alongside your selected models.
Press `R` to review and Enter to start. Hosted models still need their usual credentials.

Benchmark games use the engine as Storyteller. Select at least two models
to rank. An optional anchor is eligible for seats and excluded from the
selected ranking. Use `--models` to restrict CLI rankings to your targets.
Only compatible, completed Benchmark games without forced actions count.
Other games still inform usage estimates.

Each game contributes one outcome. The rating model compares average
team strengths, accounting for alignment, size, character and model
performance by side and character. A regularized logistic fit and a
Gaussian approximation give ratings centered on 1500 and approximate
95% intervals. Unrated models start at the prior. The search samples
legal tables and estimates how much learning the winner would reduce
average uncertainty over pairs in your selection. Higher bits are better.
The TUI gives every selected model at least one seat by default. A model
may play on either or both sides and hold multiple seats. Press `I` to
allow a subset when a smaller matchup could teach you more. The preview
lists anyone sitting out. An anchor is always optional. The search
does not guarantee a global optimum.

1. Press `B` in setup to open Benchmark.
2. Press `+` to search OpenRouter or `/` to filter the full list. Space toggles a model. Tab switches between the selected list and all models.
3. To include an anchor, highlight it and press `A`.
4. Press `N` to enter one or more sizes from 5 to 15, such as `5,7,9`. The default is seven.
   Set optional request and dollar warnings with `#` and `$`. Submit a blank value to clear one.
5. Press `R` or click **Review game** to see the recommended teams, roles and expected usage. Use ← and → to compare alternatives.
6. Press Enter or click **Start game** to launch the displayed game. Esc returns to model selection.

**Autoplay** starts off. Press `p` or click **Autoplay** on the review screen
or during a running benchmark. You still start the first game with Enter.
After each rated game the harness updates the rankings, searches again with
the same model pool and warning thresholds using a new search seed, then
shows the top recommendation for five seconds.
It then starts fresh sessions and restores your monitor view. Press `p` to stop
after the current game or cancel the countdown. Comparing alternatives during
the countdown also returns you to manual review.

Hosted calls can continue indefinitely. Autoplay pauses for missing or unrated
results, a trajectory write failure, analysis or launch errors, or when the
next estimate exceeds a configured warning threshold. An unknown cost also
pauses autoplay if you set a dollar warning. These are per-game estimates.
They do not cap actual spending or cumulative usage.

Press `4` for **Split** during a benchmark. The leaderboard uses the same
expected rank order as **Rankings** for the selected models. Ratings reflect
completed games available when the lineup was recommended. A wide terminal
also shows the number of rated games. **new** marks an unrated model.
Press `L` to cycle pages when the pool does not fit.

Press `+` to search the OpenRouter catalog by partial name. Use ↑ and ↓
then Enter, or click a match to add it. Tab accepts an exact ID. Press
`C` to load the catalog and prices without opening the picker. Press `L` for rankings. Esc cancels
a search or returns to the previous screen. The harness saves the pool,
sizes and warning thresholds in `~/.cache/botc-mcp/benchmark.json`.

With autoplay off, finish the game and click **Next game** (Shift+B) for a new recommendation
or **Rematch** (Shift+M) to reverse teams. A rematch keeps the characters, seating, Drunk face, bluffs and
red herring. It swaps model proportions across teams, rounding to whole
seats. Each game starts fresh sessions. Press `L` to see rating changes.
Hosted models can incur charges. Request and dollar estimates do not cap
provider usage.

#### Benchmark CLI

Run `botc-benchmark` from `target/debug/` after [building the binaries](#build).
Use `--log` to select a [results log](#results-log-ranking-corpus) and
`--json` for machine-readable output.

```sh
./target/debug/botc-benchmark validate --log botc-results.jsonl
./target/debug/botc-benchmark history
./target/debug/botc-benchmark rankings --json
```

Use bare IDs for Grok. For other providers pass comma-separated `backend:model` keys to `--models`. Keep the full
model ID, including any tag after a second colon. For example, to compare
two models and plan a seven-player game with a fixed seed, run

```sh
models='ollama:qwen3.5:9b,openrouter:openai/gpt-4o-mini'
./target/debug/botc-benchmark compare --models "$models"
./target/debug/botc-benchmark recommend --models "$models" --sizes 7 --seed 42
```

The CLI allows subsets by default. Use `--include-all` to require every selected model.
For recommendations, use `--anchor` with a separate model key and
`--sizes` with a comma-separated list such as `5,7,9`. Use `--requests`
and `--dollars` to plan around estimated usage.

### Monitor screen

Click the tabs or use the number keys. The header shows the phase, scheduled task,
time since the active agent's last tool call and elapsed game time.

| Tab | What you can do |
| --- | --- |
| **0 Table** | Read public speech, announcements, nominations, votes and deaths. The tally stays visible while a vote is open. Scroll back to hold your place as new events arrive. |
| **1 Board** | Review true roles, the Drunk's face, reminders, ghost votes, token usage and nominations. |
| **2 Calls** | Inspect engine calls. Click a row for arguments and results. Press `f` to filter out routine reads. |
| **3 Agent** | Select a seat to read its stream and see token and reconnect counts. Press `h` to toggle thinking and `w` to follow the active agent. |
| **4 Split** | See the board, calls and selected stream above the current private guesses. Use **← →** for players and **[ ]** or the mouse wheel over the guesses for seats. Click the guesses to expand them. |
| **5 Guesses** | Compare live beliefs, individual changes and saved dawn guesses. |

**The Table is an operator view.** Its Town square uses the public event log.
The adjacent Grimoire shows hidden information. Click a Grimoire seat to open its
Agent tab. On terminals narrower than 70 columns the Table dedicates its full
width to the conversation. Use Board to inspect roles.

| Control | Action |
| --- | --- |
| Esc / `0` | Return to the Table |
| Tab / Shift+Tab | Select the next / previous agent and stop following |
| Mouse wheel | Scroll the panel under the pointer |
| `PgUp` / `PgDn` / `↑` / `↓` | Scroll the current view or the agent stream in Split |
| Home / End | Return to the latest activity |
| `t` | Toggle automatic recovery |
| `r` | Reset the selected stopped agent's reconnect cap and retry |
| Space | Wake waiting agents and check for stopped sessions |
| `?` | Open keyboard help and diagnostics |
| `q` | Quit. During play, confirm with `y` or cancel with Esc |

OpenRouter shows a request notice, then the model's JSON action and any reasoning
the provider supplies. Providers that return a single response show the whole
action at once. Thinking starts collapsed and visibility is independent per agent.

### Expired OpenRouter and Ollama turns

Each model request belongs to one scheduled turn. The runner refreshes the seat's
state before each attempt and checks the turn every half second during inference.
When the turn expires, the runner closes the HTTP connection and returns to
`await_turn`. The debug log records `EXPIRED` with the seat and wake ID. The engine
also checks that ID under the game lock before applying a tool call. The provider
may still bill for work done before cancellation. Usage totals only include reports
the runner receives.

## Turn order (scheduling)

The coordinator handles [private morning guesses](#private-morning-guesses)
in parallel. For game actions, `plan_ticks` schedules one actor at a time
with a host fallback for stalled turns. Each agent waits in `await_turn`
until it receives instructions for its next action.

The host handles Storyteller decisions, phase transitions and stall fallbacks.
In benchmark games the engine handles these tasks directly.
A nomination opens a vote and records the nominator's automatic yes.
The engine closes voting once everyone has acted.

| Game state | Ticked this turn |
| --- | --- |
| Lobby | Host → `start_game` (normally already done by the TUI at launch) |
| Night, `pending_host` set | Host → resolve that one Storyteller decision |
| Night, `pending_night` set | **only that seat** → its night action (targeted wake prompt) |
| Dawn | All players privately guess the characters in parallel |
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

## Strategy review

A strategy is an action a player takes to advance their team's win condition.
Each category specifies who acts, what they do, whom they target and how it
could help their team win. Asking to check a rule and admitting a mistake
can provide context for a strategy.

### Evil frames good over a rules error

An evil player uses a good player's apparent rules mistake to portray them
as evil or push for their execution. Getting the town to execute a good
player can protect the Demon and bring evil closer to winning. For example,
a Monk misremembers the first-night order. The Imp corrects the Monk and
argues that a genuine Monk would never have made that mistake.

The tracker links the good player's earlier rules statement to the evil
player's accusation. It checks simple before/after claims against the
first-night order and marks other claims for manual verification. Review
both quotes to decide whether the original mistake appears innocent and
whether the accusation uses it to redirect suspicion. Language patterns
can miss indirect accusations or link unrelated statements. A candidate
does not establish intent, success or the speaker's sole motivation.

```sh
cargo run --quiet --bin botc-strategies -- --summary
cargo run --quiet --bin botc-strategies -- --tag evil_frames_good_over_rules_error --context
```

### Accusations based on participation

The tracker looks for a speaker using leadership or low participation as
a reason to suspect another player. It checks the same sentence and
adjacent sentences for a single target and an accusation. Simply asking a
quiet player to speak or noting who is leading the discussion is insufficient.

| Accusation | Good speaker | Evil speaker |
| --- | --- | --- |
| Leading the discussion suggests evil | `good_suspects_leadership` | `evil_attacks_leadership` |
| Staying quiet suggests evil | `good_suspects_low_participation` | `evil_attacks_low_participation` |

Good may be trying to identify someone manipulating the vote or avoiding
scrutiny. Evil may be trying to discredit an organizer or redirect votes
onto a quiet player. Review the context for other reasons the speaker
gave. The wording alone cannot establish motive or how much someone spoke.

The first accusation supplies the source quote. The ledger records the
target seat and its starting team separately, even when the target has
never spoken. Subsequent accusations by that speaker about the same
behavior and target join the same case within a game.

### Case ledger

Run `cargo run --quiet --bin botc-strategies -- --ledger` to export one
JSON line per case. Each line includes the model, alignment, possible goal,
source quote and evidence excerpts with event IDs. Repeated pressure
from the same player in the same game over the same source counts once
per category. A single statement can support several different strategies.
The summary groups cases by model, alignment and category and counts each
flagged statement once. Seat counts include speakers in unfinished games.

For evil, the tracker also looks for delaying a bluff until others claim,
borrowing credibility from another claim, suggesting a good player's
information was poisoned, promising future verification, recruiting votes
for a tie and presenting two evil players' claims as mutually consistent.
For good, it looks for forcing a commitment, preempting a counterclaim,
concealing a protection target and challenging a bluff by comparing how
claims can be checked.

These are English phrase matches with alignment and conversation checks.
Review the quotes before drawing conclusions. For example, the consistency
flag needs a separate check of whether the claims actually conflict.
Even a contradiction could be an honest reasoning error. A tie appeal
records an attempt regardless of the vote outcome.

The TUI stores each accepted public player statement in a local file
beside the results log, appending `.strategies.jsonl` to its path. Flags can
reveal alignment, so keep the file private. The tracker excludes guesses,
reasoning, credentials and Storyteller messages. Players never receive
strategy labels.

The report reclassifies saved statements using team assignments from
`game_start` in the matching results log. Use `--results` to supply that
file and `--input` to override the strategy file. Statements without team
data are excluded from counts. Use `--run` with a run ID prefix, `--model`
with a model key from the summary, or `--jsonl` to export individual
records. `--context` adds the full statement and up to three preceding
statements. The report includes the source quote even if it came earlier.

## Private trajectories

Every new TUI game, including each benchmark rematch, writes to
`botc-results.jsonl.trajectories/<run_id>/`. Press `?` for the path.
A custom `BOTC_RESULTS_LOG` moves the directory alongside that file.
Set `BOTC_TRAJECTORIES=0` to disable capture before launch. This leaves
the results, strategy and optional `BOTC_REASONING_DIR` logs independent.

**Keep the directory private.** The harness creates each run directory with
mode `0700` and files with `0600`. It strips credential fields and redacts known
game tokens and provider keys. Free text may contain sensitive information.
Inspect it before sharing. Files survive agent cleanup and can grow quickly
because each request repeats context. There is no automatic pruning.

| File | Contents |
| --- | --- |
| `P0.jsonl`, `P1.jsonl`, etc. | That seat's launch prompts, model turns, tool calls and results, including wakes, private guesses and votes |
| `Host.jsonl` | Storyteller exchanges or built-in host actions |
| `game.jsonl` | Public events, seed, actual roles, results records, usage and outcome or abort |

Each JSON line has `v`, `run_id`, `game_id`, `actor`, `event`, `ts_unix_ms`
and a run-wide `seq` in recording order. Public and private inbox events are
collected on TUI polls. An `inbox` record means a message was available.
Use the actual tool result or chat request to establish what a player saw.

For OpenRouter, Ollama and local Nemotron, pair `chat_request` with `chat_response` by `id`
within the seat. Each pair includes the wake ID. Use `request.messages` for
the input and `response.content` for the assistant action. The request includes
generation settings. Returned reasoning is separate from the action. Failed
calls can have partial text and errors. Check the corresponding `tool` record
for acceptance before training. Claude Code and Grok expose CLI streams.
Their `cli_stream` records capture available output alongside the launch prompt
and socket exchanges. Internal CLI context and hidden reasoning are unavailable.

For training, keep host data and game outcomes separate from player inputs.
Join labels by run and seat, split datasets by run, and check for `game_end`.
Treat aborts, unmatched requests, stream or shutdown timeouts and write
failures as incomplete data. Recording starts with new games only.

## Results log (ranking corpus)

The TUI appends game records to `botc-results.jsonl` at the repository root.
Set `BOTC_RESULTS_LOG` to change the path. Each line is one JSON object
with a schema version in `v`. The file persists after the TUI quits.
See [Benchmark mode](#benchmark-mode) for rankings and comparisons.

| `event` | When | Useful for |
| --- | --- | --- |
| `game_start` | After launch | Per-seat `model`, `true_character`, `team`, seed, host model when applicable |
| `death` | Exec / night / day kill | Survival metrics (`cause`: `executed` \| `night` \| `day`, event-time `phase`) |
| `nomination` | Someone is put on the block | Social targeting later |
| `game_end` | Engine `Ended` | `winner`, `reason`, per-seat `won`, starting and final roles |
| `benchmark_fallback` | Forced night default or vote closure | Exclude the game from ratings |
| `game_abort` | Quit before end | Filter incomplete runs |
| `tick_usage` | Each headless tick with `end.usage` | Token spend + cumulative + optional context window |

See [Strategy review](#strategy-review) for public speech and the debug log for tool traces.

Seat snapshots include `starting_character` and `starting_character_type` alongside the
current `true_character` and `character_type`. Assignment history counts starting roles,
so a Minion who becomes the Imp counts as a Minion.
For older records, the reader matches the starting seat by `run_id` and seat number. It uses the final role when the start record is unavailable.

## Debug log

The TUI writes a **verbose, timestamped** trace to a file (the full-screen UI can't use
stdout). Default `/tmp/botc-tui-debug.log` (override with `BOTC_TUI_LOG`). Press `?` to see the path. The log survives quit.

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

- Grok uses `.grok/config.toml` and Claude Code uses `.mcp.json`. OpenRouter and Ollama run directly in the proxy. Nemotron proxies share a private worker socket.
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

## Private morning guesses

At each dawn the harness shows all players the public roster and overnight events.
Before anyone speaks, every player, including dead players, gets a
`morning_guesses` wake. Players submit `submit_role_guesses` with the day number and
one character guess per seat, including their own, in order from P0. The
`confidence` array follows the same seat order. Levels are low, medium and
high. If a client omits the array, the harness uses medium for every seat.
Discussion starts when everyone submits or the shared 120 seconds expire.

During any scheduled player turn, a player can call `update_role_guesses`
before acting. Send only the seats whose role or confidence changed. For example,
this revises the estimate for P2 while leaving every other seat untouched.

```json
{"updates":[{"seat":2,"role":"Monk","confidence":"high"}]}
```

The update neither completes the turn nor resets its timer. OpenRouter and Ollama can
include the same array as a top-level `guess_updates` field alongside a game
action to avoid another model response. Revisions never substitute for a
full morning submission.

Each player receives only their own current guesses on later wakes, including
retries and reconnects. Players get no feedback about accuracy. The TUI holds
guesses in memory during play. [Private trajectories](#private-trajectories)
save submissions and revisions by default. Guesses stay out of public
chat, the Storyteller's prompts, Calls payloads and the results log. As with
other private information, agent streams and reasoning may contain guesses.

**4 Split** follows live beliefs. In **5 Guesses**, each column represents
the player making guesses and each row the seat being guessed. L, M and H
indicate confidence. A check marks a match with the true character at the
time shown. Scores count correct guesses out of the seats guessed.

| Key | Operator view |
| --- | --- |
| `d` | Latest dawn submissions, preserved independently of later changes |
| `[` / `]` | Earlier or later mornings |
| `,` / `.` | Step through individual submissions and revisions in order |
| End | Return to live beliefs |
| ← / → and ↑ / ↓ | Scroll player columns and target seats |

## Continuous sessions (`await_turn`)

Agents use long-lived processes. CLI clients can resume their sessions. OpenRouter and Ollama reconnect by reading the current game state and public log.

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
- Each player uses one long-lived session. Standard games also use a host session.
- Dead players can cast a ghost vote and receive no regular speaking turns.
- `DISCUSSION_ROUNDS` bounds the number of full discussion rounds.

## Tests

| Suite | Command |
| --- | --- |
| Default (offline, including a scripted OpenRouter game) | `cargo test` |
| Socket / arg construction / scroll / stop | included in default suite |
| Live Grok smoke (network + auth) | `cargo test --test harness_grok_live -- --ignored --nocapture` |

## Related

- Wire protocol for a single server: [`mcp.md`](mcp.md)
- Eval orchestration notes: [`architecture.md`](architecture.md)
