# Prelude

**A native macOS launcher and agent control plane, built on a Rex-style client–server architecture.** Press `Cmd+Shift+Space`, type a few letters, get the thing you were after in under a millisecond — a skill, a past agent conversation, an app, a file, a clipboard screenshot, a calculation, or a unit conversion. Commands land on your clipboard and the panel vanishes instantly so `Cmd+V` goes straight where you were working; files, folders, apps, and links open directly.

## Architecture: Client–Server, Zero Ghostty Required

Inspired by [Superlogical's Rex](https://superlogical.com) client–server design, Prelude separates the hot indexing engine from every UI surface:

- **`prelude server`** — a lightweight persistent Rust daemon listening on `~/.local/share/prelude/server.sock`. It keeps your entire catalogue and file/folder index hot in RAM (using a cache-friendly 64-bit ASCII character-bitmask index), answering queries over a persistent Unix socket in **0.13–0.25 ms** with zero per-keystroke process forks.
- **`PreludePanel.app`** — a native macOS Swift AppKit floating HUD (`NSPanel`) compiled locally with `swiftc`. It connects to `prelude server` over the Unix socket, displays **Live Home Widgets** & **7 dedicated mode tabs** (`Home`, `Agents`, `Skills`, `MCP`, `Sessions`, `Files`, `Clipboard`), renders live color swatches and Retina clipboard images natively, scales UI size (`⌘-` / `⌘0` / `⌘+`), and registers `Cmd+Shift+Space` via Carbon `RegisterEventHotKey` — requiring **no Ghostty installation and no Accessibility permissions**.
- **Built-in Local MCP Server (`prelude mcp serve`)** — exposes Prelude's hot local search index, agents, skills, MCP inventory, sessions, clipboard, and stats to Claude Code, Codex, Cursor, and Gemini over standard stdio JSON-RPC 2.0 (`prelude mcp install claude|codex|cursor|gemini`).
- **Terminal & CLI clients** — `Ctrl+R` in zsh works inside any terminal (Rex, iTerm2, Ghostty, WezTerm, Kitty, Warp, Terminal.app), and `prelude query <text> --json` exposes the same sub-millisecond in-memory search to scripts and coding agents.

## Use any skill, in the agent you already have open

You are talking to Claude Code. The skill you want was written for Gemini, so it sits in a folder Claude has never read. Without leaving that conversation:

1. **`Cmd+Shift+Space`** — the floating panel appears over whatever you are looking at, with your skills and their descriptions already on it.
2. Move to the one you want (or press **`Cmd+1`–`Cmd+9`** to pick directly).
3. **`Enter`** — the text lands on your clipboard and the panel closes immediately (0 ms delay), returning focus to your window.
4. **`Cmd+V`**, then `Enter`.

```text
Use the skill "example-skill": read /Users/you/.gemini/config/skills/example-skill/SKILL.md and follow it.
```

A skill is a `SKILL.md` file, and any agent can read a file — so nothing is installed, nothing is copied, nothing restarts, and it works in the conversation you already had going. Prelude reads the skill folder of every agent CLI it knows about, so every skill on the machine is reachable from every agent on the machine, whoever it was written for.

![Prelude showing skills and recent agent sessions](docs/assets/prelude.png)

## Install

macOS, Apple Silicon or Intel (requires Xcode Command Line Tools for `swiftc`):

```sh
curl -fsSL https://raw.githubusercontent.com/mikewang817/Prelude/main/install.sh | bash
```

No Ghostty download and no Accessibility permission prompt required. The installer installs `prelude`, builds `PreludePanel.app`, starts `prelude server`, and registers `Cmd+Shift+Space` immediately (plus optional `Ctrl+R` in zsh). Run it again to upgrade or repair.

## Resume a conversation

The same shape, for sessions. `s:` lists conversations from Claude Code, Codex, pi, omp, Kimi, and Cursor, newest first, showing the real opening prompt and project directory. `Enter` copies that agent's own resume command — `claude --resume 3f9c1a2e` — so you read it before running it, and `Cmd+K` / `Ctrl+K` offers rename, pin, fork, export to Markdown, reveal, and Trash.

```text
s:agent:claude since:24h  Claude Code, from today
s:project:Prelude         whatever you were doing in this project
a:waiting                 Runs or questions waiting for input
```

Nineteen Agent CLIs are registered in all, and an action is omitted when the owning CLI has no known syntax for it, rather than guessed.

Agents can also ask you things. One that reaches a decision it should not make alone runs `prelude ask` and waits; the question arrives at the top of your panel, and you answer it there.

## Write the prompt in your own language

`p:` turns text into a clear English prompt, faithfully — every constraint,
negation, question and uncertainty preserved, and every path, flag, number and
backticked literal left exactly as written. Copy something and press `p:` with
nothing typed and the clipboard is the subject; type after it and that is. The
result goes on the clipboard, so `Cmd+V` puts it wherever you were going.

```text
p:                        rewrite what you just copied
p: 先运行 npm test，失败再改代码    or whatever you type here
```

It is off in the sense that matters until you choose a model: `set: rewrite`
picks the service, and `→` on the model row asks the endpoint what it has
rather than making you type a name. The default service is Ollama on this
machine, so nothing leaves it. Three styles ship — a faithful multilingual
rewrite, plain American English, and a tightened coding task — plus your own,
and `Cmd+K` / `Ctrl+K` tries another one on the row in front of you without
changing the setting.

Prelude checks the result mechanically before handing it over: a rewrite that
lost `Sources/App.swift`, collapsed to a third of the length, or opened with
"Sure, here is" is copied *and* called out, because once the panel has closed
there is nothing left to compare it against. `prelude rewrite` is the same
engine at a shell, and reads stdin.

## First-class Agent, Skill & MCP Control Center

Switch tabs with **`⌘←` / `⌘→`** (or click) across **Home**, **Agents**, **Skills**, **MCP**, **Sessions**, **Files**, and **Clipboard**:

- **Live Home Widgets**: Glanceable cards right above Home showing running agents, saved sessions, skills/MCP counts, and latest clipboard item — click any card to jump straight in.
- **MCP Server Discovery & Management (`mcp:`)**: Zero-subprocess discovery across Claude Code (global + per-project), Codex (`config.toml`), Cursor, Gemini, Antigravity, Kimi, Copilot, OpenCode, and project `.mcp.json` with strict secret redaction (`env` keys only, never values). Press `Enter` to open the config file, `⌘P` for a portable redacted JSON snippet, or `⌘K` to copy redacted JSON or toggle enabled state in Codex.
- **Prelude as a Local MCP Server**: Let any AI agent query your local Prelude instance directly:
  ```sh
  prelude mcp install claude          # or codex / cursor / gemini
  prelude mcp list                    # inspect all configured MCP servers
  prelude mcp import mcp.json --to codex  # migrate MCP configs between agents
  ```
- **Cross-Agent Skill Sharing**: `skill:agent:claude` filters by agent, and `⌘K` → **Share with all agents** symlinks any agent-specific skill into `~/.agents/skills/` cleanly without duplicating files.

## Built-in speed & everyday tools

- **Instant file, folder & content search (`f:`, `dir:`, `in:`)**: Indexed in under a second with build/dependency noise (`node_modules`, `.git`, `target`, `.venv`, etc.) automatically excluded, plus typo-tolerant root search (`cluade` → `claude`) and bounded full-text document search (`in:<text>` or `f:in:<text>`).
  - `Cmd+Enter` / `Ctrl+Enter`: Reveal in Finder
  - `Cmd+Shift+Enter` / `Ctrl+Shift+Enter`: Open folder in your terminal — terminal-agnostic, auto-detecting **Rex** (`rex run`/`rex new`), Ghostty, iTerm2, WezTerm, Kitty, Warp, Alacritty, or macOS Terminal (override with `PRELUDE_TERMINAL`)
  - `Cmd+Option+Enter` / `Ctrl+Option+Enter`: Copy exact absolute path
- **Clipboard history (`c:`)**: Text, files, and screenshots with an automatic native Retina preview pane.
- **Zero-subprocess calculator, colors, units, bases & utilities**:
  - Math & quick sums: `2^10 + sqrt(144)`, `15% of 240`, `200 + 15%`, `$39.42 $2,035.24`, `12.5 8.5 4`
  - **Color Converter with live swatch**: `#38bdf8`, `rgb(255, 107, 107)`, `hsl(199, 93%, 60%)` → instant HEX / RGB / HSL / OKLCH (`⌘K` copies any format)
  - Units & currency: `10kg to lb`, `100c to f`, `1gb to mb`, `100 usd to cny`
  - Bases: `0xff`, `0b101010`, `255 to hex`, `0xff to bin`
  - Dates & tools: `now`, `today`, `tomorrow`, `wed 5pm`, `tom 7am`, `in 45m`, `next monday`, `utc`, `timestamp`, `uuid`, `stats`, `en: 你好` / `zh: hello`
- **Interface Size Scaling**: Press `⌘-` / `⌘0` / `⌘+` inside the panel to switch between Compact, Default, and Large.
- **Local Activity Stats (`prelude stats` / `stats`)**: 100% local, zero-telemetry summary of launches, most-used commands, agents, skills, MCP servers, and sessions.
- **Scriptable server CLI**:
  ```sh
  prelude query "f: prelude" --json   # sub-millisecond structured query
  prelude server status               # check hot in-memory server
  prelude stats                       # local productivity summary
  prelude global open                 # summon the floating panel from CLI
  ```
- **Everything else**: Apps (`app:`), shell history (`h:` or `Ctrl+R`), listening ports (`port:`), processes (`proc:`), SSH hosts (`ssh:`), snippets (`snip:`), quicklinks (`ql:`), live settings (`set:` with `←`/`→`), and `:` to list every scope.

## Boundaries

- macOS only. The global launcher uses a locally compiled native AppKit `PreludePanel.app` talking to `prelude server` over a `0600` Unix socket — no Ghostty required, no Accessibility permissions required. Optional `Ctrl+R` shell integration uses zsh + `fzf`.
- Everything Prelude keeps lives in its XDG directories (`~/.config/prelude`, `~/.local/share/prelude`, `~/.cache/prelude`). Outside them it writes the LaunchAgent (`~/Library/LaunchAgents/app.prelude.hotkey.plist`), the `prelude://` handler (`~/Applications/Prelude Link.app`), and an optional managed block in `~/.zshrc`. `prelude global uninstall` removes them cleanly.
- The network is reached only when asked (web search, currency rates). The one exception is the update check: at most twelve times an hour, unauthenticated, sending no identifier, and switched off in `set:` like everything else.
- `p:` sends the text you point it at to whichever model you configured, and nowhere else. On the default setting that is Ollama on this machine, so nothing leaves it; pointing `set: rewrite` at an OpenAI-compatible endpoint means your text goes to that endpoint, and the row says so before you press Enter. Text that looks like it holds a credential is refused rather than sent. `off` is a real off switch.
- Secret-looking history, clipboard text, messages, tags, and exported transcripts are filtered or redacted.
- Deletion goes through the Trash and says where it put things. Irreversible termination confirms first. A failed source degrades to an empty or cached result rather than blocking the launcher.

## Documentation

- [Search scopes and query grammar](docs/SEARCH.md)
- [Defaults, actions, and safety](docs/ACTIONS.md)
- [Global panel architecture and lifecycle](docs/GLOBAL-HOTKEY.md)
- [Agent control plane model and support matrix](docs/AGENT-CONTROL-PLANE.md)
- [Build from source and contribute](CONTRIBUTING.md)

Prelude is licensed under [Apache-2.0](LICENSE).
