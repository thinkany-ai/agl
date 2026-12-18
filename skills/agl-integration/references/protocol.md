# agl protocol reference

This is the one place the wire protocol is defined. The local daemon socket
and the hub link both use it. The hub UI socket uses it too, with one extra
field, `machine_id`, on each request.

## Transport

| Endpoint | Who connects | Auth |
|---|---|---|
| `ws://127.0.0.1:<port>/ws` | CLI, desktop apps, local runtimes | `?token=` or `Authorization: Bearer`. The token comes from `$AGL_HOME/daemon.json` (`{pid, port, token, version}`, mode 0600). |
| `<hub>/ws/machine?machine_id=…&code=…\|token=…` | the agl daemon, dialing out | One-time pairing code, then the machine's own token |
| `POST <hub>/machine/{pair,send,poll}` | the agl daemon, dialing out (`agl connect --transport http`) | The same, over HTTP: see [HTTP link](#http-link) |
| `<hub>/ws/ui?token=…` (reference hub) | browsers | Hub admin token. In your product, use your own auth. |

Framing:
- One JSON object per WebSocket text frame.
- `type` discriminates the message:
  - `request {id, method, params}`: client → daemon.
  - `response {id, result?, error?}`: daemon → client. `error` is a string.
  - `event {session_id, seq, ts, event}`: daemon → subscribers.
  - `hello {machine}`: machine → hub, the first frame of a link.
  - `paired {token}`: hub → machine, sent after a pairing-code connect.
- `id` is a string you choose. Responses can arrive in any order.

**Versioning.** `hello.machine.protocol` and `ping` carry the wire protocol
version (currently `1`; agl ≤0.1 sends none, read it as `0`). New fields,
methods and event kinds are additive within a version, so clients must
ignore what they do not know. Only an incompatible change bumps the version.

## HTTP link

From agl 0.3.0, the machine link can also run over plain HTTPS requests, for
backends that cannot hold one WebSocket per machine (several stateless instances, a WAF, a
serverless host). The machine chooses it with `agl connect <hub> --transport
http`; the hub's install command can pass that flag in `__CONNECT_ARGS__`.
The messages are exactly the WebSocket link's; only how they travel differs.

Every call is a `POST` with a JSON body. After pairing, each carries
`Authorization: Bearer <machine token>` and `X-Agl-Machine-Id: <machine_id>`.

| call | body | answer |
|---|---|---|
| `<hub>/machine/pair` | `{machine_id, code}` | `{token, max_body?}`: the machine's own token, and the largest request body you accept. 401 for an invalid or used code. |
| `<hub>/machine/send` | `{messages: [...]}` | 2xx. `hello` first after every (re)connect, then `response` and `event` messages in the order they happened. |
| `<hub>/machine/poll` | `{ack, wait_ms}` | `{messages: [request…], cursor, max_body?}`. Held open up to `wait_ms` (25 000) until there is a request; empty `messages` on timeout. |

Delivery:
- **Requests, hub → machine.** Give each queued request a cursor that
  increases per machine. `poll` returns the oldest unacknowledged ones and
  `cursor`, the last cursor returned (or `ack` when there are none). The
  machine sends that back as `ack` on its next poll so `poll` only returns
  cursors above `ack`; retain a request until its `response` arrives (and
  re-queue unanswered requests above `ack` when a reconnect `hello` reports
  the same `started_at`) so a link drop between `poll` and `send` never
  strands an in-flight step. The machine answers a request id it has already
  run from a cache instead of running it twice, so redelivering is always safe.
- **Size limit and framing.** If something in front of you refuses large
  bodies, say so with `max_body` (bytes, 1024 to 262144) when pairing and on
  polls; until `pair` or `poll` announces one, the machine defaults to 6 KiB.
  The machine keeps every `/machine/send` request under the limit and wraps
  every message as `part {id, index, count, data}` (`count: 1` when it fits in
  one request) so raw code or paths in payloads never trip content-filtering
  proxies: `data` is base64 of the message JSON's bytes from `index` of
  `count` slices. When `count === 1`, decode `data` directly in memory; when
  `count > 1`, keep the parts of an `id` (they can reach different instances),
  join them in `index` order once all are there, and read the result as the
  message it is. Responses to the machine are not limited.
- **Messages, machine → hub.** Batches of up to 500 messages or `max_body`
  (256 KiB when unset); unsent frames and responses survive reconnects and are
  drained only after `/machine/send` returns 2xx. A multi-frame batch rejected
  with a permanent 4xx is split and sent frame-by-frame; a `413` halves the
  effective body limit (down to 1 KiB) and re-slices the message in place; a
  single frame still rejected with a permanent 4xx is handled without tearing
  down the link (rejected events are dropped, and rejected responses are
  replaced in cache and on the wire with a compact error response). Drop a
  `response` whose `id` you no longer wait for, and an `event` whose `seq` is
  not above the last one you have for its `session_id`.
- **Presence.** A machine is online from its `hello` while it keeps polling.
  It polls again as soon as a poll returns, so mark it offline when no poll
  has been open for about 60 s.
- **Errors.** 401 on any call means the token is revoked: the machine
  stops retrying and reports `unauthorized … run agl connect again`; on `pair`,
  401 and 403 both refuse the code for good. 409 on `poll` or `send` means you
  have no `hello` for it (for instance after a restart): the machine
  immediately reconnects and sends `hello` again. Other permanent 4xx responses
  on `send` (400, 403, 413, 422, …) keep the link open and degrade only the
  offending frame as above. Network errors, 5xx, 408 and 429 retry in place and
  then reconnect with backoff up to 30 s, starting over at 1 s once a link that
  was up drops.

The state this needs (the request queue with cursors, the last `seq` per
session, the last poll time) fits in a database or Redis, so any instance
can answer any call: a request created on one instance can be handed out by
the poll another instance is holding.

## Visibility: one machine, several hubs

A machine can link to several hubs (`agl connect` once per hub). Every
session records its `origin`: `local` (CLI, apps on the machine), or the URL
of the hub that created it.

| caller | sees and can drive |
|---|---|
| local clients | every session |
| a hub | the sessions it created, plus `local` ones if it was linked with `share_local` (the default; `agl connect --private` turns it off) |

Sessions a hub may not see do not exist for it: methods answer `no session`,
`session.list` leaves them out, and their events are never sent on that
hub's link. Sessions a hub creates without naming `access` get the link's
access (default `ask`).

**The link's access is a ceiling** (from the release after 0.3.31). The person sets it on
the computer (`agl connect <hub> --access …`) and no hub can change it. A hub
request is refused (`… access `full` is above this link's `ask` …`) when it
would give or use more access than that:

- `session.create`, `session.turn` or `session.configure` naming higher
  `access`, or `session.create` / `session.turn` naming (by `name`) an
  existing session that runs above it;
- `session.prompt`, `session.warm`, `session.configure` or an `allow` /
  `allow_session` answer through `session.approve` on a session that runs
  above the ceiling: one of the person's own local sessions (`share_local`),
  or one created before the person lowered the link.

`session.configure` may bring such a session down to the ceiling while it is
idle, after which the hub can drive it; while a turn runs or is queued it is
refused (`… is busy …`), since the new access only applies when the agent
relaunches after those turns. A denial (`deny`, `reject`, `decline`, `no`) is
always accepted. Local clients have no ceiling. Built-in tools and machine
methods have their own checks (below).

Not covered: turns already running or queued when the person lowers the link
keep the access they started with; and `session.abort` / `session.close` are
not limited by the ceiling (a hub that can see a session can still stop or
close it).

**Local-only sessions** (from agl 0.3.12). A local client can create a session
with `visibility: "local"`: no hub link ever sees it, whatever `share_local`
says. It is left out of `session.list` and `daemon.status` counts, its events
are never sent on any link, and every hub request naming it (by id, name or
prefix) answers `no session` exactly like an unknown one; a hub that tries to
create a session under its name gets `session name … is in use`, as for any
session it may not see. The visibility is stored with the session (it
survives a daemon restart) and cannot be changed later. A hub cannot create
one: `visibility: "local"` from a hub link is rejected (`a hub cannot create a
local session: it would be hidden from that hub too`), since the session would
vanish for its own creator; `"shared"` (the default) is accepted.

## Local-only methods

| method | params | result |
|---|---|---|
| `subscribe` / `unsubscribe` | `{session_id}` or `{all: true}` | Start or stop receiving that session's events. `session.prompt` subscribes you automatically. |
| `daemon.shutdown` | – | Stops the daemon and every agent process. |
| `hub.reload` | – | Re-reads `config.json` and reconciles the hub links. |
| `env.reload` | – | From agl 0.3.12. Re-reads `config.json` (like `hub.reload`, including `extra_paths` and `custom_agents`) and asks the login shell for its environment again, without a restart: `{ok, path}`, `path` being the directories now searched, in order. Call it after installing an agent CLI (or changing `extra_paths`) so `agents.list` and new sessions find it. Takes up to a few seconds; running agents keep their environment. |
| `gc.run` | `{idle?}` | `{suspended[], removed[]}` |

## Methods

| method | params | result / notes |
|---|---|---|
| `ping` | – | `{pong, version, protocol, started_at}`. `started_at` (0.3.12) as in `machine.info`: a new value means the daemon restarted. |
| `machine.info` | – | `{machine_id, hostname, os, arch, version, protocol, agents[], tools[], home, started_at}`. `home` is the user's home directory; `started_at` (unix ms) changes when the daemon restarts, which ends every running turn: a hub that sees a new value in `hello` can fail the turns it was waiting for. Both are absent before agl 0.3.0. From 0.3.17, a product shipping agl under its own name adds `product: {name, version}` ([Embedding and branding](desktop-app.md#embedding-and-branding-agl-0317)); `version` stays agl's. From 0.3.18, `computer_name` (the name the person gave the computer, macOS only) and `model` (`"MacBook Pro"`, `"Mac mini"`; macOS only) when known — a hub can name a new computer by them. |
| `agents.list` | `{check_updates?}` | `AgentInfo[]`: `{id, name, protocol, available, path, version, features[], status, desktop_app?, install?, latest_version?, update?, capabilities?}`. See [Agent discovery](#agent-discovery). |
| `agents.models` | `{agent}` | `{agent, models: [{id, name, description?, default?, efforts?[]}]}`. Never starts a conversation the user would see. From 0.3.19, an ACP agent with a `thought_level` option (antigravity: `low`/`medium`/`high`/`xhigh`) lists its levels as `efforts` and takes `effort` (`max` = its highest). |
| `daemon.status` | – | Version, protocol, pid, `started_at` (0.3.12), port, `hubs: [{url, status, access, share_local}]` (a hub sees only its own entry), visible sessions, `busy` (sessions with a turn running or queued, from agl 0.3.2; includes built-in executions from 0.3.14), `executions` (0.3.14, caller-visible running commands), `managed` (started by the autostart service, which restarts it; from 0.3.8), live processes, defaults |
| `daemon.update` | `{if_idle?}` | From agl 0.3.2. Updates agl to the newest release (checked against its sha256) and restarts the daemon on it: `{updated, current, latest, busy?, busy_elsewhere?}`. With `if_idle`, nothing happens while a session runs a turn (`busy`). A restart ends running turns, so a hub never ends another's: while a session the hub did not create (another hub's, or a local one) runs a turn, nothing happens even without `if_idle` (`busy_elsewhere`, also counted in `busy`). Any hub link may call it (from agl 0.3.5; before, `full` only): it installs only the official release, never a binary the hub picks. Below `full`, the update always behaves as `if_idle`; the link comes back by itself. The new daemon is started by the autostart service when it runs this daemon, otherwise by agl itself (before 0.3.8 an installed but idle service unit made agl skip that, and the daemon stayed down). Under launchd agl also kickstarts the job, since launchd may defer a KeepAlive respawn, and even a RunAtLoad start after `agl service install`, indefinitely (0.3.9 / 0.3.10). An agl inside an app bundle is updated with the app instead. |
| `session.create` | `{agent, cwd?, model?, effort?, access?, name?, resume?, warm?, visibility?, history?, extra_args?, instructions?, ephemeral?, app_name?}` | `SessionMeta`. Details: |
| | | `name`: if a session with that name exists (and is visible to the caller), it is reused. |
| | | `access`: when omitted, the config's `default_access` for local callers, the link's `access` (default `ask`) for a hub. A hub may name less than its link's access, never more ([ceiling](#visibility-one-machine-several-hubs)). |
| | | `resume`: attaches a native id. |
| | | `warm`: starts the process now (only takes a free slot). |
| | | `cwd` defaults to the home directory, and `~/` is expanded. |
| | | `visibility` (0.3.12): `shared` (default) or `local`, which hides the session from every hub link; see [Visibility](#visibility-one-machine-several-hubs). Local clients only. |
| | | `history` (0.3.12): `false` keeps the session's events out of `$AGL_HOME/history`; see [History](#history). Default `true`. |
| | | `extra_args`, `instructions`, `ephemeral` (0.3.12): [launch settings](#launch-settings-local-only), local clients only. |
| | | `app_name` (0.3.13): the product the session runs for; macOS privacy prompts name it instead of agl. A hub's sessions default to the link's `app_name`. See [App name](#app-name-macos-privacy-prompts). |
| | | Settings apply when the session is created; reusing a session by `name` keeps its own. |
| `session.turn` | `{...session.create, mkdir?, mkdir_subdirs?, text, fresh_prefix?, reused_prefix?, mode?, turn_id?}` | From agl 0.3.31: single-roundtrip turn setup and prompt (`{session, session_id, turn_id}`, where `session` is the `SessionMeta` before enqueuing the turn). When `mkdir` is `true`, creates `cwd` and any single-segment relative `mkdir_subdirs` (requires `fs.write` access and respects the hub path boundary). Creates or reuses the session, applies `model` / `effort` changes in place when reusing, prepends `fresh_prefix` (`turns == 0`) or `reused_prefix` (`turns > 0`) to `text`, and queues the reply ahead of the turn's events. |
| `session.prompt` | `{session_id, text, mode?, turn_id?}` | `{session_id, turn_id}`, returned as soon as the prompt is accepted. `mode`: |
| | | `queue` (default): run after the current turn. |
| | | `steer`: inject into the running turn (claude, codex); otherwise falls back to queue. |
| | | `interrupt`: stop the current turn, then run this one. |
| | | `turn_id`: your own id, max 64 chars. |
| `session.approve` | `{session_id, request_id, decision}` | `decision` is `allow`, `allow_session` or `deny`. `allow_session` (from agl 0.3.4) allows every later request of the session too: agl answers them itself until the session's access changes (`session.get` → `allow_session: true`). |
| `session.abort` | `{session_id}` | Interrupts the running turn and cancels queued prompts. If the runtime has not ended the turn after 10s, the process tree is killed. |
| `session.warm` | `{session_id}` | Pre-starts the agent process. |
| `session.configure` | `{session_id, model?, effort?, access?, name?}` | `SessionMeta`. Changing model, effort or access restarts the process before the next turn and resumes the conversation natively, so context is kept. |
| `session.get` / `session.list` | `{session_id}` / – | `SessionMeta` / `SessionMeta[]`, most recent first |
| `session.history` | `{session_id, after_seq?, limit?}` | `EventEnvelope[]`. Consecutive `text_delta` events are merged. History is persisted, so it survives a daemon restart, unless the session was created with `history: false` ([History](#history)). |
| `session.close` | `{session_id}` | Kills the process and deletes the session. |
| `tools.list` | `{approvals?}` | From 0.3.14. Built-in tool schemas `{name, description, input_schema}`, filtered by link access: `read`, `write`, `edit`, `exec`, and from 0.3.17 on macOS, on links where the person turned computer use on, the ten `computer_*` tools ([Computer use](local-tools.md#computer-use-macos-agl-0317)). No installed agent needed. With `approvals: true` (0.3.15) it also lists the tools that wait for the person's approval on this link. See [Local tools](local-tools.md). |
| `tools.call` | `{name, arguments, approvals?, session?, images?, app_name?, image_upload?}` | From 0.3.14. Execute a built-in tool for an application that owns its own model/agent loop. From 0.3.17, `images: true` returns computer-use screenshots as base64 `images` (without it they are `omitted`), and computer tools also take `image_upload: {url}` (screenshots are PUT there and come back `uploaded`), skip a screenshot identical to the last one sent for that window (`unchanged`), and take `app_name`, the product the helper runs under when the link has none ([Computer use](local-tools.md#computer-use-macos-agl-0317)). Returns the result directly, or, with `approvals: true` (0.3.15), `{status: "approval_required", approval_id, tool, title, options, expires_at}` for a call the person must approve first. `session` scopes `allow_session`. See [Local tools](local-tools.md#approvals). |
| `tools.approve` | `{approval_id, decision}` | From 0.3.15. Answers a held call: `allow` / `allow_session` run it and return its result, `deny` fails it. Only the hub that made the call may answer. |
| `computer.permissions` | `{request?, app_name?}` | From 0.3.17 (macOS). `{accessibility, screen_recording, app_name}`, each `granted` / `denied`, for the link's product (`app_name`, else the caller's `app_name`). `request: true` asks macOS and opens System Settings at what is missing. |
| `tools.call` `turn` (computer tools) | string | From 0.3.18. The hub's turn. A Stop the person presses on the on-screen indicator holds for that `session` and `turn`; a call with another `turn` lifts it. Without `turn` a Stop lasts 10 minutes. A foreground action while the person is using the Mac fails with `person_active`. |
| `computer.stop` / `computer.reset` | `{session}` | From 0.3.17. The person pressed stop: computer tools in that `session` fail with `stopped_by_user` until `computer.reset`, which also forgets which screenshots were sent. |
| `fs.edit` | `{path, old_text, new_text}` | From 0.3.14. Exact UTF-8 replacement; fails without writing unless the nonempty old text matches once. `{size, replacements: 1}`. |
| `exec.start` | `{argv? or command?, cwd?, timeout_ms?, env?, stdin?, app_name?, execution_id?}` | From 0.3.14. Starts a bounded, caller-owned execution and returns `{execution_id}`. Stable IDs deduplicate retries within retention. |
| `exec.read` | `{execution_id, stdout_offset?, stderr_offset?, limit?, wait_ms?}` | From 0.3.14. Incremental output and execution status; byte cursors, long polling, no event subscription. See [Local tools](local-tools.md). |
| `exec.cancel` | `{execution_id}` | From 0.3.14. Requests process-tree cancellation; poll `exec.read` until completed. |
| `session.upload_file` | `{session_id, path, upload_url}` | `{size}`. From 0.3.16. Streams a regular file (up to 400 MiB) from the visible session's working directory to an HTTPS PUT URL, without credentials or redirects. The session path is relative, and hidden files and paths outside the working directory are excluded. Requires a full-access link. |
| `fs.read` | `{path, encoding?, offset?, limit?}` | `{content_base64, size}`. `path` is absolute or `~/…`; up to 100 MB. From 0.3.14, `encoding: "utf8"` returns paged text (1-based line `offset`, `limit`) instead of base64. |
| `fs.write` | `{path, content_base64? or content?}` | `{size}`. Creates parent directories and replaces the file atomically. From 0.3.14, accepts UTF-8 `content` instead of base64 (exactly one). |
| `exec` | `{argv?, command?, cwd?, timeout_ms?, env?, stdin?, app_name?, execution_id?}` | `{stdout, stderr, exit_code, timed_out, truncated}`. `app_name` (0.3.13) as for `session.create`, defaulting to the link's. Runs `argv` without a shell (from 0.3.14, alternatively `command` via `/bin/sh -c`, and an optional `execution_id` to deduplicate retries), with the agents' environment (login-shell PATH), in its own process group; on timeout (default 10 min, max 30) the whole tree is killed. Output is kept up to 16 MiB per stream. |

`fs.*` and `exec` exist from agl 0.3.0. A hub gets them only as far as its
link's access allows, since nobody is asked first: any link may `fs.read`,
`edit` and `full` links may `fs.write` / `fs.edit`, and only `full` links may `exec` / `exec.*`. Built-in tools use the same checks; from 0.3.15 a hub that passes `approvals: true` may also have calls above that held for the person's approval (`tools.approve`), never above `read_only`. From 0.3.14 a machine's `tools` field advertises its built-in tool names independently of `agents`. See [Local tools](local-tools.md) for schemas, execution retention, reconnects, limits and examples.

`session_id` accepts any of: the id, the session name, or an id prefix of at
least 4 characters.

### Reference hub UI methods

Hub-level methods take no `machine_id`:

| method | result |
|---|---|
| `machines.list` | Machine list, including offline paired machines |
| `pairing.create` | `{code, expires_at}`: a one-time code, valid 10 minutes |
| `machines.revoke {machine_id}` | Deletes the machine's token and disconnects it |

## SessionMeta

```json
{
  "id": "8b6d5cf21266", "name": "web-demo", "agent": "claude", "cwd": "/Users/me/proj",
  "model": "haiku", "current_model": "claude-haiku-5-5", "effort": null, "access": "ask",
  "native_id": "6f0c…", "origin": "local", "visibility": "shared",
  "status": "idle", "created_at": 1792559001027, "last_active_at": 1792559009456,
  "turns": 3, "queued": 0, "live": true, "pending_approvals": 0, "history": true, "last_seq": 42,
  "features": ["warm", "approvals", "steer", "interrupt", "models", "effort"]
}
```

`model` is what was asked for (null = the agent's default); `current_model`
is what the runtime reported running. `origin` is `local` or a hub URL.
`visibility` is `shared` or `local` (from 0.3.12; absent before, read it as
`shared`). `history` is whether events are written to disk, and `last_seq` the
`seq` of the session's newest event (both from 0.3.12). `extra_args`,
`instructions` and `ephemeral` appear when set (local clients only; a hub
never sees `extra_args` or `instructions`). `app_name` appears when set
(0.3.13).

## App name (macOS privacy prompts)

From agl 0.3.13. When an agent opens a protected folder (Downloads,
Documents, Desktop), records the screen or controls other apps, macOS asks
the user on behalf of the agent's *responsible process*. That is the agl
daemon, so without an app name the prompt reads "agl wants to access …",
which users of your product do not recognize.

Give the session an `app_name` and the prompt names your product instead:
"Sumus wants to access …". Each product keeps its own name and its own
grants, even when several share one agl daemon. Sessions without one keep
showing "agl".

| where | how |
|---|---|
| a hub's sessions | `agl connect <hub> --app-name Sumus` stores it on the link; every session and `exec` the hub starts uses it. The install script passes the `__APP_NAME__` placeholder, which the hub fills in, as `--app-name` (deliberately not an environment variable: a name exported in the user's shell would leak into every other product's link). Re-running `agl connect` without the flag keeps it; `--app-name ""` clears it. |
| one session | `session.create {app_name}` (any caller); it overrides the link's. Stored with the session, so restarts and resumes keep it. |
| `exec` | `exec {app_name}`, defaulting to the link's. |
| CLI | `agl run <agent> --app-name Sumus …` |

The name is trimmed, at most 48 characters, without `/`, `:` or control
characters, and cannot start with `.`; anything else is refused. An empty
name or `agl` means none. A hub filling `__APP_NAME__` puts it inside double
quotes in a shell script, so it must not contain `"`, `$`, `` ` `` or `\`.

How it works: agl builds `$AGL_HOME/apps/<app_name>.app`, a bundle named
after the product (ad-hoc signed, `run.agl.app.<slug>`), whose executable is a
copy of agl acting as a launcher. The agent is started through it; the
launcher disclaims responsibility (as Terminal does for its shells), so macOS
attributes the agent and everything it starts to that bundle. The launcher is
only rebuilt when its own protocol changes, not on agl updates, so the user's
grants for the product survive agl updates. Renaming creates a new bundle,
and macOS asks again.

Limits: macOS only (elsewhere `app_name` is accepted and has no effect).
`fs.read` / `fs.write` run inside the daemon and stay attributed to agl. An
app that embeds agl's session manager (`agl::session::Manager`) gets this
only if its `main` calls `agl::app::hold_from_args()` first thing, since the
launcher is a copy of the running executable. A desktop app that starts the
agl daemon as its own child process is already the responsible process, so
its prompts name the app without an `app_name`.

## Launch settings (local only)

From agl 0.3.12, a **local** client can tune how a session's agent is
launched. These fields are never accepted from a hub link: a hub request
that sets any of them (a non-empty `extra_args`, a non-blank `instructions`,
`ephemeral: true`, or a value of another type) fails with
`` `<field>` is accepted from local connections only (`extra_args`, `instructions`, `ephemeral`) ``.
They are stored with the session (in `sessions.json`, 0600) and used every
time its process starts, including after suspension or a daemon restart.

Exception (agl 0.3.18): a hub may set `instructions` when the person allows
it on this computer — the link's `instructions: true` in `config.json`, or a
branded build's `hub_instructions_default`. `extra_args` and `ephemeral` stay
local only. A hub never sees `instructions` back in session metadata.

| field | effect | agents |
|---|---|---|
| `extra_args: string[]` | Appended to the agent's launch arguments, after agl's own. | every agent (`extra_args` feature): claude after its flags; codex after `app-server …`; ACP after the agent's own args; cursor before the `--` that precedes the prompt; pi at the end |
| `instructions: string` | Extra system / developer instructions, on top of the agent's own (not replacing them). | claude (`--append-system-prompt`), codex (`developerInstructions`, on `thread/start` and `thread/resume`); from 0.3.18 also pi and omp (`--append-system-prompt`, on every launch) and grok (ACP `_meta.rules` on `session/new`, `session/load` and `session/resume`); from 0.3.19 antigravity (ACP `_meta.antigravity.systemPrompt.append`, the same way): the `instructions` feature. Other agents have no native way and reject it: `` agent `<id>` does not support `instructions` ``. Blank text is ignored. |
| `ephemeral: true` | The agent keeps no conversation of its own on disk. | claude (`--no-session-persistence`), codex (ephemeral thread, no rollout): the `ephemeral` feature. Others reject it: `` agent `<id>` does not support `ephemeral` ``. |

Limits: at most 64 `extra_args` of at most 4096 bytes each, `instructions`
up to 32 KiB, no NUL bytes; anything over is rejected
(`` `extra_args` takes at most 64 arguments ``,
`` an `extra_args` entry is <n> bytes; the limit is 4096 ``,
`` `instructions` is <n> bytes; the limit is 32768 ``).

An ephemeral session cannot be resumed natively, so `resume` together with
`ephemeral` is rejected, and whenever its process stops (idle suspension after
`idle_timeout_secs`, eviction by `max_live`, `session.configure` of model /
effort / access, a daemon restart) the next turn starts a new conversation
without the earlier context, after an `error` event (`ephemeral session: the
agent restarted without its earlier context`). Keep the session warm, or
raise `idle_timeout_secs`, if that matters. `ephemeral` is about the agent's
own store; `history: false` is about agl's.

**Security.** `extra_args` reach the agent as separate argv entries, never
through a shell, so there is no shell injection; but agl does not interpret
them, and they come after agl's own flags, so they can change anything the
agent's CLI allows, including what `access` set up (for example claude
`--permission-mode`, codex `-c sandbox_mode=…`, MCP servers, the model). That
is why only local clients, which hold the daemon token and could run any
command anyway, may set them; never build them from text a remote user or a
model controls. `instructions` on claude is a command-line argument, so other
local users can read it in the process list (`ps`); don't put secrets in it.

## History

Every event except `heartbeat` is kept per session, up to `history_limit`
events (consecutive `text_delta`s merged), for `session.history`. By default
the history is also written to `$AGL_HOME/history/<id>.json` (0600) at the end
of every turn and when the daemon stops, so it survives a restart.

A session created with `history: false` (from 0.3.12):
- has nothing written to `$AGL_HOME/history`, ever;
- still streams every event live, and keeps the same in-memory history while
  the daemon runs: `session.history` answers from it as usual;
- after a daemon restart (or for an embedding app, a new `Manager`), starts
  with an empty history: `session.history` returns `[]` until new events
  arrive. `seq` numbering continues where it was (`last_seq` is kept in
  `sessions.json`), so a client's `after_seq` stays valid.

`sessions.json` holds session metadata only (`SessionMeta`, including the
[launch settings](#launch-settings-local-only) a session needs to restart, such
as `instructions`), never prompts or replies, for every session. Prompts and replies live only in the history,
and in the agent's own conversation store (`~/.claude`, `~/.codex`, …), which
agl does not manage.

`status` values:

| status | meaning |
|---|---|
| `idle` | Process alive, no turn running |
| `starting` | Launching the process |
| `running` | A turn is in progress |
| `waiting` | Blocked on a permission request, or waiting for a process slot |
| `suspended` | No process. The next prompt resumes the conversation natively. |
| `closed` | The session was closed |

## Events (`event.kind`)

| kind | fields | notes |
|---|---|---|
| `user_message` | `turn_id, text` | Every accepted input, from any client |
| `queued` | `turn_id, position` | |
| `steered` | `turn_id, into_turn_id` | This input was injected into a running turn; it gets no turn of its own |
| `turn_started` | `turn_id` | |
| `text_delta` | `text`, `phase?` | Append in order. `"\n\n"` separates the agent's messages. `phase: "commentary"` (Codex, from agl 0.3.1) marks an interim update the agent gives while it keeps working, e.g. what it will do first; show it as progress, not as part of the answer. |
| `reasoning` | `text` | Thinking, where the runtime exposes it |
| `tool_start` | `call_id, name, input` | |
| `tool_end` | `call_id, ok, output, images?` | `output` is the tool's text, capped at `tool_output_limit` (16KB). `images` are the images it returned, e.g. Codex computer-use screenshots: `[{mime_type, data (base64), omitted?}]`. Images over 4MB, and images beyond the newest `history_image_limit` in `session.history`, arrive with `omitted: true` and no data. |
| `plan` | `entries` | ACP plan, or claude TodoWrite `[{content, status}]` |
| `tasks` | `tasks` | Background tasks (claude: commands and subagents run in the background), whole on every change: running first, then up to 20 that ended. Each `{id, kind: bash\|agent\|…, description, status: running\|completed\|failed\|stopped, started_at, ended_at?, summary?, output_file?}`. The session is busy while one runs (not suspended, not evicted); when its process goes, running ones become `stopped`. Also in the session's `tasks` (0.3.26+) |
| `permission_request` | `request_id, tool, title, input, options[], expires_at, decided_by?` | Answer with `session.approve`. With `decided_by` (`policy`: the session's access; `session`: an earlier `allow_session`, from agl 0.3.4) agl answers it itself and `permission_resolved` follows at once: show it as a log line, don't ask the user. |
| `permission_resolved` | `request_id, decision, by` | `by` is one of `client`, `policy`, `session`, `timeout`, `cancelled` |
| `heartbeat` | `turn_id, elapsed_ms, idle_ms, stalled` | Every 15s while running. `stalled` means no output for 60s. Heartbeats are not stored in history. |
| `retrying` | `message` | The runtime is retrying a model call, or agl switched credentials |
| `turn_ended` | `turn_id, outcome, error?, usage?, timing?, text?` | `outcome` is `completed`, `failed` or `aborted`. `timing` is `{warm, launch_ms, first_event_ms, first_text_ms, total_ms}`. `text` (0.3.12): the turn's [final answer](#final-answer). |
| `status` | `status` | |
| `info` | `native_id?, model?` | |
| `error` | `message` | Non-fatal |

A typical turn emits events in this order:

```
user_message → [queued] → [status starting] → turn_started → status running
  → text_delta… / tool_start → tool_end … / permission_request → permission_resolved
  → turn_ended → status idle
```

Rules for clients:
- Group events by `session_id`. Only one turn runs per session, so every event
  between `turn_started` and `turn_ended` belongs to that turn.
- `seq` increases monotonically per session and survives restarts. To
  reconnect without losing events, call `session.history {after_seq: lastSeen}`
  and then resume handling live events.
- Do not treat `text_delta` as final until `turn_ended`. On `aborted`, the text
  streamed so far is partial.

### Reconnects and daemon restarts

A turn runs inside the daemon process, so a daemon restart (`agl update`,
`daemon.update`, `agl stop`/`start`, a crash, a reboot) ends it. What a
client sees, from agl 0.3.12:

- **Clean stop** (signal, `daemon.shutdown`, an update): every running and
  queued turn gets `turn_ended {outcome: "aborted", error: "the agl daemon
  stopped"}`. It goes to connected clients and hub links if they are still
  connected, and always into the history. `session.close` does the same with
  `error: "the session was closed"`.
- **Crash or kill -9**: nothing can be sent. The next daemon adds
  `turn_ended {outcome: "aborted", error: "the agl daemon stopped during this
  turn"}` to the history of every turn it finds started (or accepted) and
  never ended. Sessions created with `history: false` have no history to
  repair.
- Either way **a client must not wait for a live `turn_ended` across a
  reconnect.** After reconnecting, compare `started_at` (`ping`, or `pid` from
  `daemon.status` before 0.3.12) with the value you had: if it changed, every
  turn you were waiting for is gone, fail it. If it did not, only your
  socket dropped: read what you missed with `session.history {after_seq}`
  (which includes a `turn_ended` that happened meanwhile) and carry on.
- The local daemon's port and token change across restarts (unless fixed by
  `--port` and `AGL_LOCAL_TOKEN`): re-read `$AGL_HOME/daemon.json` before
  every reconnect.

`clients/typescript/agl.ts` does all of this: `AglClient.local()` re-reads
`daemon.json` on every reconnect, `onConnection` reports `disconnected` and
`reconnected {restarted}`, and `runTurn` resolves `{outcome: "aborted",
restarted: true}` instead of hanging when the daemon restarted, or catches up
from the history when it did not.

### Final answer

From agl 0.3.12, `turn_ended.text` is the agent's final answer for a
`completed` turn: what it would say if it were only allowed one message, with
interim progress and commentary left out. Use it for notifications, summaries,
or as a turn's result in an API, instead of stitching `text_delta`s together.
The streamed `text_delta`s are unchanged and still hold everything the agent
wrote.

| agent | `text` is |
|---|---|
| claude | the `result` of its stream-json `result` message (the last assistant message's text) |
| codex | the turn's `agentMessage` items that are not `phase: "commentary"` and completed after its last tool call, joined by a blank line (normally one `final_answer` message) |
| ACP agents | the `agent_message_chunk`s after the turn's last `tool_call`, concatenated. ACP has no notion of a final message, so this is the closest generic definition: text before a tool call is the agent narrating its work. |
| cursor, pi | likewise, the text streamed after the last tool call (cursor's and pi's final message) |

Any agent: when the runtime reports nothing usable, agl falls back to the
non-commentary `text_delta`s after the turn's last `tool_start`. Leading and
trailing whitespace is trimmed. `text` is absent when that leaves nothing, for
`failed` and `aborted` turns (the text so far is partial), and from agl
before 0.3.12.

## Access levels

| access | claude | codex app-server | ACP agents | cursor |
|---|---|---|---|---|
| `full` | `--dangerously-skip-permissions` | `danger-full-access`, granular approvals: none asked except MCP elicitations (from 0.3.7; before, `never`) | mode `yolo` / `bypassPermissions`; any request is auto-allowed | `--force` |
| `edit` | `acceptEdits` + approvals forwarded | `workspace-write`, `on-request` | mode `autoEdit` / `acceptEdits` + forwarded | prompts are not interactive |
| `ask` | `default` + approvals forwarded | `workspace-write`, `untrusted` | mode `default` + forwarded | – |
| `read_only` | `dontAsk` + read-only tool allowlist | `read-only`, approvals `never` | mode `plan`; requests are auto-denied | `--mode ask` |

How approval requests are handled:
- Forwarded requests time out after `approval_timeout_secs` (default 600s) and
  are then denied.
- Under `full` they are auto-allowed, and under `read_only` auto-denied. In
  both cases `permission_resolved` reports `by: "policy"`.
- Codex Computer Use (native apps and browsers, MCP server `cua_repl`) asks
  before using each app: a `permission_request` with tool `mcp:cua_repl` and
  the app in its title. `allow_session` keeps the grant for that app for the
  session. Under `full` it is auto-allowed; with Codex's `never` policy
  (agl < 0.3.7) Codex declined it itself, so Computer Use never worked there.
  macOS must also grant Codex Screen Recording and Accessibility.

## Agents

| id | interface | warm process | approvals | steer | models |
|---|---|---|---|---|---|
| claude | `claude -p` stream-json + control protocol | ✓ | ✓ | ✓ | ✓ (via `initialize`) |
| codex | `codex app-server` JSON-RPC | ✓ | ✓ | ✓ (`turn/steer`) | ✓ (`model/list`) |
| gemini, antigravity, kiro, opencode, kimi, grok, droid, openclaw, hermes, omp | ACP (first-party) | ✓ | ✓ | – (queued) | ✓ (session config) |
| cursor, pi | one process per turn, native resume | – | – | – | cursor ✓ |
| custom | `custom_agents` in config, any ACP CLI | ✓ | ✓ | – | ✓ |

## Agent discovery

How to use this in a product: [discovery.md](discovery.md).

`agents.list` (or `agl agents --json`, which needs no daemon) reports every built-in and custom agent:

| field | meaning |
|---|---|
| `available`, `path`, `version` | The executable agl runs (`extra_paths`, then the login-shell PATH; `AGL_<ID>_BIN` overrides) and the first line of `--version` |
| `status` | `ready`, `desktop-only` (no CLI, but its macOS desktop app is installed), `not-found` |
| `desktop_app` | The desktop app that ships the agent, e.g. `/Applications/Cursor.app` |
| `install.source` | How the found binary was installed: `npm` (with `package`, `prefix`), `bun`, `brew`, `native` (self-updating install), `app-bundle` (the Codex inside Codex.app/ChatGPT.app, updated with the app; from 0.3.11 also the `Contents/Resources/codex-cli` layout of current apps), `winget` (0.3.24), `unknown` |
| `install.install_command` / `update_command` | A shell command for a missing / installed agent, e.g. `npm install --global --prefix '<prefix>' @openai/codex@latest`. Show it to the user to confirm; agl never runs it. From 0.3.24 the commands fit the machine: POSIX shell on macOS and Linux, PowerShell on Windows (the vendor's PowerShell installer, WinGet, or `npm.cmd`); an agent with no installer for the platform has only `guide`. |
| `install.uninstall_command` | From 0.3.24: the command that removes an installed agent (`npm`, `bun`, `brew`, `winget`, and Claude Code's native install). Absent where agl knows no documented removal. |
| `install.guide` | The agent's install docs |
| `capabilities` | From agl 0.3.6: what the agent can do beyond code on this machine — `image_generation` (Codex with its `image_generation` feature on), `browser` (Codex `browser_use`), `computer_use` (Codex `computer_use`, from 0.3.7), `web_search` (Claude Code). From 0.3.11, `browser` and `computer_use` also need their plugin (`browser`/`chrome`, `computer-use`) enabled and installed in CODEX_HOME: the Codex desktop app installs them, so a CLI-only machine reports neither. A capability means the tool is loaded, not that macOS granted Screen Recording / Accessibility. Omitted when none or unknown (custom agents). A hub can offer matching actions, e.g. image generation only where an agent reports it. |
| `latest_version`, `update` | Only with `check_updates: true` (`agl agents --check-updates`): the newest published version (npm, GitHub releases, the vendor's channel) and `available`, `current` or `unknown`. Unparseable versions are `unknown`, never `current`. Takes a few seconds and goes through the user's proxy. |

Custom agents carry no `install` or update fields. Detection only reads; nothing is installed or launched other than `<agent> --version` (and `codex features list`).

## Configuration (`$AGL_HOME/config.json`)

```json
{
  "port": 7799, "default_access": "full", "max_live": 8,
  "idle_timeout_secs": 3600, "session_ttl_secs": 604800,
  "approval_timeout_secs": 600, "stall_timeout_secs": 120, "turn_timeout_secs": 0,
  "tool_output_limit": 16384, "history_limit": 2000, "history_image_limit": 16,
  "custom_agents": [{"id": "goose", "command": "goose", "args": ["acp"], "protocol": "acp", "icon": "<svg …>…</svg>"}],
  "extra_paths": ["~/Library/Application Support/MyApp/bin"],
  "hubs": [{"url": "https://app.example.com/agl", "token": "aglm_…", "access": "ask", "share_local": true, "app_name": "Sumus"}]
}
```

`custom_agents[].protocol`: `acp` (the default), `claude` or `codex`; from
0.3.23 also `cursor` and `pi`, so an entry with a built-in agent's id can move
that agent's executable or add to its environment whatever drives it.

`custom_agents[].icon` (from 0.3.19): SVG markup for the agent's `icon` in
`agents.list`. agl passes it on only as plain SVG under 32 KiB, with no
scripts, event handlers, `javascript:` or external references, `<use>` or
`foreignObject`; otherwise it logs why and keeps the built-in icon for that id,
if any.

`hubs` is written by `agl connect` / `agl disconnect`; the single
`hub_url` / `hub_token` fields of agl ≤0.1 are migrated into it on load.

`extra_paths` (from 0.3.12): directories searched for agent executables
before everything else, and put first on the PATH agents, `exec` and
`--version` probes run with. Entries are absolute or `~/…`; others are
ignored. The search order is `AGL_<ID>_BIN`, then `extra_paths`, the login
shell's PATH, the daemon's own PATH, and common install directories. On
Windows (0.3.24) the registry's machine and user PATH stand in for the login
shell, so `env.reload` sees a CLI installed since the daemon started; a
command without an extension is looked up as `.exe`, `.cmd`, then `.bat`;
and the install directories are `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin`,
WinGet's `Links` and `%APPDATA%\npm`. The
daemon reads it at start, on `hub.reload` and on `env.reload`.

Environment variables:

| variable | effect |
|---|---|
| `AGL_HOME` | Data directory (default `~/.agl`) |
| `AGL_PORT` | Daemon port |
| `AGL_<ID>_BIN` | Executable for agent `<ID>` |
| `AGL_LOCAL_TOKEN` | Fixed local token |
| `AGL_NO_LOGIN_SHELL` | Do not import the login shell's environment |
| `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY`, `NO_PROXY` | The hub link tunnels through an `http://[user:pass@]host:port` proxy (CONNECT). These are read from the process or the login shell, so a launchd/systemd daemon uses the user's proxy too. localhost is never proxied. |
