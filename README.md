# Prelude

**A native macOS launcher and agent control plane, built on a Rex-style client–server architecture.** Press `Cmd+Shift+Space`, type a few letters, get the thing you were after in under a millisecond — a skill, a past agent conversation, an app, a file, a clipboard screenshot, a calculation, or a unit conversion. Commands land on your clipboard and the panel vanishes instantly so `Cmd+V` goes straight where you were working; files, folders, apps, and links open directly.

## Architecture: Client–Server, Zero Ghostty Required

Inspired by [Superlogical's Rex](https://superlogical.com) client–server design, Prelude separates the hot indexing engine from every UI surface:

- **`prelude server`** — a lightweight persistent Rust daemon listening on `~/.local/share/prelude/server.sock`. It keeps your entire catalogue and file/folder index hot in RAM (using a cache-friendly 64-bit ASCII character-bitmask index), answering queries over a persistent Unix socket in **0.13–0.25 ms** with zero per-keystroke process forks.
- **`PreludePanel.app`** — a native macOS Swift AppKit floating HUD (`NSPanel`) compiled locally with `swiftc`. It connects to `prelude server` over the Unix socket, renders Retina clipboard images natively, and registers `Cmd+Shift+Space` via Carbon `RegisterEventHotKey` — requiring **no Ghostty installation and no Accessibility permissions**.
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

## Built-in speed & everyday tools

- **Instant file & folder search (`f:`, `dir:`)**: Indexed in under a second with build/dependency noise (`node_modules`, `.git`, `target`, `.venv`, etc.) automatically excluded.
  - `Cmd+Enter` / `Ctrl+Enter`: Reveal in Finder
  - `Cmd+Shift+Enter` / `Ctrl+Shift+Enter`: Open folder in your terminal — terminal-agnostic, auto-detecting **Rex** (`rex run`/`rex new`), Ghostty, iTerm2, WezTerm, Kitty, Warp, Alacritty, or macOS Terminal (override with `PRELUDE_TERMINAL`)
  - `Cmd+Option+Enter` / `Ctrl+Option+Enter`: Copy exact absolute path
- **Clipboard history (`c:`)**: Text, files, and screenshots with an automatic native Retina preview pane.
- **Zero-subprocess calculator, units, bases & utilities**:
  - Math: `2^10 + sqrt(144)`, `15% of 240`, `200 + 15%`, `1,200 × 3`
  - Units & currency: `10kg to lb`, `100c to f`, `1gb to mb`, `100 usd to cny`
  - Bases: `0xff`, `0b101010`, `255 to hex`, `0xff to bin`
  - Dates & tools: `now`, `today`, `utc`, `timestamp`, `now + 3d`, `uuid`, `en: 你好` / `zh: hello`
- **Scriptable server CLI**:
  ```sh
  prelude query "f: prelude" --json   # sub-millisecond structured query
  prelude server status               # check hot in-memory server
  prelude global open                 # summon the floating panel from CLI
  ```
- **Everything else**: Apps (`app:`), shell history (`h:` or `Ctrl+R`), listening ports (`port:`), processes (`proc:`), SSH hosts (`ssh:`), snippets (`snip:`), quicklinks (`ql:`), live settings (`set:` with `←`/`→`), and `:` to list every scope.

## Boundaries

- macOS only. The global launcher uses a locally compiled native AppKit `PreludePanel.app` talking to `prelude server` over a `0600` Unix socket — no Ghostty required, no Accessibility permissions required. Optional `Ctrl+R` shell integration uses zsh + `fzf`.
- Everything Prelude keeps lives in its XDG directories (`~/.config/prelude`, `~/.local/share/prelude`, `~/.cache/prelude`). Outside them it writes the LaunchAgent (`~/Library/LaunchAgents/app.prelude.hotkey.plist`), the `prelude://` handler (`~/Applications/Prelude Link.app`), and an optional managed block in `~/.zshrc`. `prelude global uninstall` removes them cleanly.
- The network is reached only when asked (web search, currency rates). The one exception is the update check: at most twelve times an hour, unauthenticated, sending no identifier, and switched off in `set:` like everything else.
- Secret-looking history, clipboard text, messages, tags, and exported transcripts are filtered or redacted.
- Deletion goes through the Trash and says where it put things. Irreversible termination confirms first. A failed source degrades to an empty or cached result rather than blocking the launcher.

## Documentation

- [Search scopes and query grammar](docs/SEARCH.md)
- [Defaults, actions, and safety](docs/ACTIONS.md)
- [Global panel architecture and lifecycle](docs/GLOBAL-HOTKEY.md)
- [Agent control plane model and support matrix](docs/AGENT-CONTROL-PLANE.md)
- [Build from source and contribute](CONTRIBUTING.md)

Prelude is licensed under [Apache-2.0](LICENSE).
