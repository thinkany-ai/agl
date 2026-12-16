# agl — AgentLink

English | [简体中文](README.zh-CN.md)

agl is a single Rust binary (about 4 MB) that operates on local resources and drives installed coding agents: Claude Code, Codex, Gemini, Antigravity, Kiro, Kimi, OpenCode, Grok, Cursor and more.

- **Use your own cloud model:** built-in `read`, `write`, `edit` and `exec` tools operate on local resources with no coding agent installed. Your app owns the model calls and agent loop; writes and commands can wait for the person's approval.
- **Run agents well:** persistent warm sessions, concurrency and queueing, approvals, mid-turn steering, interrupts, model lists and automatic garbage collection.
- **Reach them from the web:** one `curl … | sh` links any machine to your web app, so the web page and the agents on that machine talk both ways.

The design draws on [botiverse/oar](https://github.com/botiverse/oar) and on the local runtimes of two existing products, douchat and Fleet. For how the integration options compare, with measured numbers, see [docs/comparison.md](docs/comparison.md) (in Chinese).

```
 browser ──> your backend / agl hub <──wss (machine dials out)── agl daemon ─┬─ claude   (stream-json + control protocol)
 terminal / desktop app / runtime ──ws://127.0.0.1───────────────────────────┤─ codex    (app-server JSON-RPC)
 Rust app ──in-process agl::session::Manager─────────────────────────────────┤─ gemini · kimi · opencode · grok · … (ACP)
                                                                             └─ cursor · pi (one process per turn, native resume)
```

## Features

| | |
|---|---|
| **Built-in local tools** | Discoverable tools for cloud agent loops, independent of installed agents. Exact text edits, paged reads, cancellable commands, incremental output and execution-ID deduplication. On macOS, `computer_*` tools operate apps in the background through accessibility, with screenshots and per-app approval, once the person turns it on for a link (`agl computer-use on`). |
| **One protocol, 11+ agents** | Each agent is driven through its best first-party interface. Any ACP-speaking CLI can be added through config. |
| **Warm sessions, reused context** | The agent process stays alive between turns. After it is suspended, or after a daemon restart, native resume continues the same conversation. Measured: Claude's time to first token drops from about 6s to about 1s per turn. |
| **Reusable sessions** | Sessions can be reused by name (`-s name`). The CLI, desktop apps and the web share the same sessions, so one can pick up where another left off. History is persisted, with a resume cursor. |
| **Concurrency, queueing, steering** | Different sessions run in parallel. Within a session, prompts either queue or are injected into the running turn (claude, codex). |
| **Computer use & browser use** | Codex's computer-use and browser-use plugins work through agl as they do in the Codex app: their screenshots arrive as `images` on `tool_end`, and the per-app confirmations as `permission_request` (`allow_session` remembers the app for the session). |
| **Approvals** | Four access levels: `full`, `edit`, `ask`, `read_only`. Permission requests from claude, codex and ACP agents all arrive as `permission_request` events, and are denied automatically if nobody answers in time. |
| **Automatic GC** | A hard cap on live processes (least recently used idle sessions are evicted first). Idle processes are suspended and expired sessions removed. Processes orphaned by a crash are reaped on the next start. |
| **Reliability** | Heartbeats and stall detection. A turn that hasn't stopped 10s after an interrupt is killed. Claude falls back to its own login when an exported API key is rejected. PATH and API keys are imported from the login shell. |
| **Remote linking** | One-time pairing codes and a per-machine token that can be revoked. The installer is HTTPS-only, verifies a sha256 checksum, and sets up launchd/systemd autostart. |
| **Behind proxies and NAT** | The machine dials out; the hub link honours `HTTPS_PROXY` / `NO_PROXY` (also when started by launchd/systemd). |
| **Any backend** | The hub link runs over one WebSocket, or over plain HTTP long polling (`--transport http`) for backends with several stateless instances, a WAF or a serverless host. |
| **Several web apps per machine** | A machine can link to several hubs. Each one sees only the sessions it created, plus local ones unless linked `--private`; a session created with `visibility: "local"` is never shown to any hub. Remote sessions default to `ask`. |
| **Integration options** | A local WebSocket API, a zero-dependency TypeScript client, a Rust crate, and an integration skill for coding agents. |

## Install

```bash
# Prebuilt binary (macOS / Linux) into ~/.agl/bin, checksum verified
curl -fsSL https://github.com/thinkany-ai/agl/releases/latest/download/install.sh | sh

# From source (needs a recent stable Rust)
cargo install --git https://github.com/thinkany-ai/agl

# Or clone and build
git clone https://github.com/thinkany-ai/agl.git && cd agl
cargo build --release          # binary: target/release/agl
```

Supported on macOS (Apple silicon and Intel) and Linux (x64 and arm64). Windows is not supported yet.

## CLI

```bash
agl agents                                   # detect installed agents and what each supports
agl agents --json --check-updates            # the same as JSON, with install source, update command, latest version
agl models codex                             # list models (does not create a conversation)
agl run claude "What does this repo do?"     # one turn (the daemon starts in the background)
agl run claude -s proj --access ask "Fix the failing test"   # named session; ask mode prompts in the terminal
agl send proj "Run the tests again"          # continue a session
agl send proj --steer "Also fix lint"        # inject into the running turn
agl chat kimi -s k                           # interactive chat (ACP agent)
agl configure proj -m opus --access edit     # change model or access, keep the conversation
agl approve proj <request_id> allow          # answer an approval from another terminal
agl sessions | history proj | attach         # list / transcript / follow all sessions live
agl abort proj | close proj | gc --idle
agl status [--json] | start | stop
agl update [--check] [--if-idle] [--to <version>]   # newest release, verified, daemon restarted on it
```

## Integrating agl into your product

There is a skill for coding agents in [skills/agl-integration](skills/agl-integration/SKILL.md). Copy that directory into `~/.claude/skills/` (or your agent's skills directory), then ask your agent to "integrate local agents with agl".

How each kind of product uses agl:

| Product | How | Guide |
|---|---|---|
| Desktop app (Electron, native), agents only needed while it's open | Bundle agl as a sidecar: `agl daemon --port 0 --parent-pid <pid>` with its own `AGL_HOME` | [desktop-app.md](skills/agl-integration/references/desktop-app.md) |
| Rust desktop app (Tauri, GPUI) | Link the `agl` crate and use `Manager` in-process | [desktop-app.md#rust-in-process](skills/agl-integration/references/desktop-app.md#rust-in-process) |
| Product shipping agl under its own name (own CLI, daemon inside its app, own computer-use helper) | `agl::brand::set`, then `agl::cli::run()` or `agl::daemon::spawn_embedded` | [desktop-app.md#embedding-and-branding-agl-0317](skills/agl-integration/references/desktop-app.md#embedding-and-branding-agl-0317) |
| Cloud app with its own model / agent loop | Install agl and call `tools.list` / `tools.call`; no agent session or local model key | [local-tools.md](skills/agl-integration/references/local-tools.md) |
| Web product | The user runs `curl …/install.sh?code=… \| sh`; the machine dials out to your backend | [web-product.md](skills/agl-integration/references/web-product.md) |
| Any product that only needs the list of installed agents | `agl agents --json` (no daemon), or `agents.list` | [discovery.md](skills/agl-integration/references/discovery.md) |
| Existing runtime or daemon | Keep your own pairing and transport; replace only the execution layer with agl | [existing-runtime.md](skills/agl-integration/references/existing-runtime.md) |

The full wire protocol is in [protocol.md](skills/agl-integration/references/protocol.md). The client is [clients/typescript/agl.ts](clients/typescript/agl.ts).

### Reference hub

```bash
agl hub --listen 0.0.0.0:8787 --public-url https://hub.example.com
```

Open `https://hub.example.com/?token=<admin>` and click "连接电脑" (Connect computer; the hub UI is in Chinese). Each time, the hub generates an install command carrying a one-time pairing code. You can also copy setup instructions for an agent to run.

The hub web UI supports:
- creating sessions with a chosen agent, model and access level;
- streaming chat;
- approving permission requests in the browser;
- steering and stopping a running turn;
- showing time to first token and total time;
- revoking machines.

The hub serves `agl-<os>-<arch>` binaries and their `.sha256` files from `--dist <dir>`. The binary for the hub's own platform is served without any setup, and anything else redirects to the latest GitHub release (`--release-url`).

## Configuration

Settings live in `~/.agl/config.json`. All fields are listed in [protocol.md](skills/agl-integration/references/protocol.md#configuration-aglhomeconfigjson).

```json
{ "default_access": "full", "max_live": 8, "idle_timeout_secs": 3600, "approval_timeout_secs": 600,
  "extra_paths": ["~/my-tools/bin"],
  "custom_agents": [{ "id": "goose", "command": "goose", "args": ["acp"], "protocol": "acp" }] }
```

Other files in `~/.agl/`:

| File | Contents |
|---|---|
| `daemon.json` | Port and local token (mode 0600) |
| `daemon.lock` | Held by the running daemon: one daemon per home, even when two start at once (released when it exits) |
| `sessions.json` | Session list |
| `history/` | Per-session event history (not for sessions created with `history: false`) |
| `daemon.log` | Daemon log |

## Repository layout

| Path | Contents |
|---|---|
| `src/agents/` | Agent drivers: `claude.rs`, `codex.rs`, `acp.rs`, `oneshot.rs` |
| `src/session.rs` | Session manager: warm sessions, queueing, steering, approvals, GC, process budget |
| `src/daemon.rs`, `src/link.rs` | Local daemon and the machine link to a hub |
| `src/hub.rs`, `assets/` | Reference hub, web UI, install script, agent icons (`assets/agent-icons/`) |
| `clients/typescript/` | Zero-dependency TypeScript client |
| `skills/agl-integration/` | Integration skill for coding agents |
| `docs/` | Comparison and benchmarks |

## Security

- `full` access lets the agent run any command as you. Sessions created by a hub default to `ask` (per link: `agl connect … --access`), so remote use asks before acting unless you opt in.
- The local daemon listens on 127.0.0.1 only, and every connection must present the token from `daemon.json`.
- Launch settings that can change how an agent runs (`extra_args`, `instructions`, `ephemeral`) are accepted from local connections only, never from a hub. The one exception is `instructions`, from a hub the person allows on this computer (the link's `instructions`).
- A hub's Claude Code, Codex, Pi, OMP, OpenCode, Antigravity and Kiro sessions can keep their conversations out of the person's own history and apps: with the link's `isolated_agents`, Claude Code and Codex run with data homes of their own under `$AGL_HOME/agents/`, signed in with the person's login (Codex's isolated home links back the person's auth locks, config, skills and plugins so bundled browser/computer-use plugins keep working while sessions and SQLite state stay separate), and Pi, OMP, OpenCode, Antigravity and Kiro keep only their sessions there (Kiro's home links back the person's settings, agents and steering).
- A hub's file calls (`fs.read`, `fs.write`, `fs.edit`) never reach `$AGL_HOME` (links' tokens, other hubs' sessions, history and isolated agent homes), and a Claude Code session's `instructions` go through a 0600 file, not the command line other users can see.
- On macOS, the launcher modes that run under a product's own privacy grants (`__hold`, `__held`, a helper's `__computer --responsible`) start only from this home's daemon or the same executable.
- The hub stores only hashes of machine tokens, and each machine can be revoked individually. Pairing codes are single-use and expire after 10 minutes.

## License

[MIT](LICENSE) © 2026 ThinkAny, LLC
