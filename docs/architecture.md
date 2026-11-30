# Architecture

> [!IMPORTANT]
> For agents: do not rely on this document for architecture decisions. It is a map, and it can be out of date. Read the code before you change anything.

conflux is one Rust binary. One machine, the hub, holds the Claude, Codex, Grok, and Muse subscription accounts and talks to the providers. Every other machine runs conflux as a node and forwards its traffic to the hub. Machines find each other over Tailscale.

## Roles

`config.toml` has a `role` field with one of three values. The worker reads it at start and runs the matching server.

- A hub runs `app::serve` (`src/app.rs`). It holds the accounts, routes requests, and serves the dashboard. It listens on `127.0.0.1:<port>` and on each tailnet IP it finds. The default port is 8317.
- A node runs `node::serve` (`src/node.rs`). It listens only on loopback and forwards requests to `<hub>`.
- A waiting machine runs `link::serve` (`src/link.rs`). It listens on loopback and the tailnet. It accepts a link from a hub, or finds a hub and links to it when asked on loopback.

A machine gets its role in one of these ways:

- `conflux join <hub>` sets the role to node. If `<hub>` names this machine, it sets the role to hub instead.
- `conflux wait` sets the role to waiting. It leaves the role alone if the machine has already joined or holds accounts.
- A hub links a waiting machine, or a waiting machine links itself to a hub. It then becomes a node. See "Linking waiting machines".
- A hub move makes one of the hub's nodes the hub. See "Hub move".
- With no `config.toml`, the role defaults to hub.

## Process model

`conflux serve` is a supervisor (`src/supervisor.rs`). It starts the hidden `conflux worker` subcommand and gives it a pipe on stdin as a lifeline. Every worker inherits that pipe. When the last worker exits, the pipe closes, and the supervisor starts a new worker 3 seconds later. The installed service (`src/service.rs`) runs `conflux serve` as a systemd user unit, a launchd agent, or a Windows Run key entry. On Windows, the supervisor of an installed service also opens the tray app when it starts on a signed-in desktop, unless `CONFLUX_HOME` is set. Install and the tray app write a `conflux.lnk` Start menu shortcut that starts the tray app, and uninstall deletes it.

A hub takes an exclusive file lock on `hub.lock` in the data directory, so two hubs cannot share one account store.

### Zero-downtime update

`src/update.rs` and `src/lifecycle.rs` replace a running worker without dropping requests.

1. The updater downloads the release asset next to the binary and checks that it answers `--version`.
2. It moves the old binary aside and puts the new one in its place.
3. The old worker starts the new binary as `conflux worker`. The `CONFLUX_HANDOFF` variable tells it a loopback port, a token, and the listening sockets it may inherit.
4. The new worker connects back and proves the token. The old worker pauses token refresh and usage polling, then sends its in-memory state. That state is the routing state, usage snapshots and their history, the request log, and the machine list.
5. The new worker imports the state, serves on the inherited sockets, and replies that it is ready.
6. The old worker stops accepting connections and finishes the requests it already has, for up to an hour. It forwards late changes, such as finished request records, to the new worker.

If any step fails, the old worker resumes and puts the old binary back. A node runs the same handoff with no state to send. Routing state, usage, and the request log live only in memory. An update keeps them. A plain restart loses them.

The hub and a waiting machine ask the release page for the latest version when they start and every 5 minutes after. The refresh button at the bottom of the dashboard's sidebar and Check for updates in the Mac menu call `/conflux/api/update/check` to ask at once.

`conflux update` calls `/conflux/api/update` on the hub. The hub sends an update command to each outdated node over its control socket, then updates itself.

## Request flow

Claude Code, Codex, Grok Build, and Muse Code on every machine point at `http://127.0.0.1:<port>`. On the hub, that is the hub itself. On a node, it is the node's own conflux.

A tool points at conflux only while the hub holds an account for its provider. The hub sends that list of providers to each node over its control socket when the node connects and whenever the list changes. Each machine then rewrites its tools' settings to match, in `setup::set_providers`.

```
Claude Code / Codex / Grok Build / Muse Code
        |
        v
  node (127.0.0.1)  --- adds x-conflux-node header --->  hub (tailnet IP)
                                                           |
                                         access guard, hub state guard
                                                           |
                                          router picks an account
                                                           |
                                                           v
                                        Anthropic API / ChatGPT Codex API / xAI / Meta
```

A node does not route or hold credentials. `src/node.rs` copies each HTTP request and WebSocket session to the hub, minus hop-by-hop headers, and streams the reply back. On proxy paths it also drops the client's own `authorization`, `x-api-key`, and `cookie`, because a Grok Build with its own login sends its real xAI token. It adds an `x-conflux-node` header so the hub can log which machine sent the request. If the hub is unreachable, the node returns an error in the provider's format. `GET /` on a node redirects to the hub's dashboard.

On the hub, `src/proxy.rs` handles `/v1/*`, `/backend-api/*`, `/grok/v1/*`, `/muse/v1/*`, and `/muse-code/*`.

- `/v1/messages` is Claude. `/backend-api/codex/*` is Codex. Other `/v1/*` paths are Claude when the user agent is Claude Code, and Codex otherwise.
- `/grok/v1/*` is Grok Build. Grok Build and Codex both call `/responses`, so Grok gets its own prefix. The hub sends `/grok/v1/<rest>` to `https://cli-chat-proxy.grok.com/v1/<rest>`.
- `/muse/v1/responses` and `/muse-code/*` are Muse Code. The hub sends `/muse/v1/responses` to `https://api.meta.ai/v1/responses`, and `/muse-code/<rest>` to `https://api.meta.ai/muse-code/<rest>`, because Muse Code calls its model list at the root of its base URL's host.
- By default, the hub only serves Claude requests that come from Claude Code. The `claude_code_only` setting controls this.
- The hub reads the model and a session id from the request. It asks the router for an account, removes the client's credentials, and adds the account's OAuth token.
- It streams the response back and scans it for token usage. The in-memory request log (`src/requests.rs`) keeps recent requests for the dashboard. It does not record every failure.

Codex WebSocket sessions arrive on the same paths with an `Upgrade` header and go to `src/ws.rs`. The hub reads the first client frame to get the model and session. It then opens the upstream socket with the chosen account and relays frames both ways. Claude does not use WebSockets.

## Routing and failover

`src/router.rs` picks an account for each request. It skips accounts that are disabled, need a new login, are cooling down, or are billing-blocked.

- Stickiness. A session id stays pinned to its account for an hour after its last request.
- Ranking. Without a pin, the router prefers accounts with fresh usage data, then the account whose longest usage window resets soonest.
- Overage. The router picks an account that has used up its usage only if overage is on for it and no other account is free.

The proxy fails over to another account before any response bytes reach the client:

- A 429 sets a cooldown. `src/proxy.rs` reads the provider's headers or error body to decide whether it applies to the whole account or one model, and when it ends. A reset more than about a week away becomes a billing block.
- A 401 triggers one token refresh and a retry. If that fails, the account cools down for a minute.
- A failed connection moves on to the next account.

When no account is left, the client gets the last upstream rejection, or a 429 or 503 from conflux. Once a response starts streaming, there is no failover. For WebSockets, failover happens only during the handshake. If a quota error arrives mid-session, the hub forwards it and closes the socket.

A cooldown or billing block lifts early when a usage reading taken after it shows room again.

## Usage and token refresh

`src/usage.rs` keeps a usage snapshot per account. It updates the snapshot from the rate-limit headers on each response. It also polls each provider's usage endpoint every 5 minutes for every account, busy or idle, and within a minute for an account with no data. It keeps up to 7 days of readings per account, at most one every 15 minutes, for the dashboard's pool chart. It saves them to `usage-history.json` in the data folder, so they survive a restart. Rate-limit headers carry no model-scoped window, so a model-scoped window such as Fable weekly enters this history only from a poll.

The Claude poll asks for `/api/oauth/usage?cedar_ember=1&skip_spend=1`, which adds the account's limit resets to the usage answer. When the Codex usage answer counts reset credits, the poll also reads `/wham/rate-limit-reset-credits`. `src/resets.rs` turns both into the same list on the snapshot, so the dashboard, `/conflux/api/status`, and `conflux status` show them the same way. If a Codex credit list cannot be read, the poll still saves the usage and marks the account's resets as unread.

`POST /conflux/api/accounts/<id>/reset` uses one reset. Only the owner can call it. It accepts only a reset ID from the account's last poll, and only one spend per account at a time. A T3 Code consume through `/v0/management/api-call` takes the same per-account turn. The spend client follows no redirects and never retries on its own.

Before the request leaves, the hub writes an attempt to `spend-<hash>.json` in the account's journal folder: the reset ID, a request ID, the count the owner saw, and the time. It sends Anthropic's `reset_rate_limits` call with that `request_id`, or OpenAI's `rate-limit-reset-credits/consume` call with it as `redeem_request_id`. Both providers treat the ID as one logical attempt. Claude Code resends it for the same grant after an unclear outcome, and codex-rs documents `idempotencyKey` as "reuse the same value when retrying that attempt". The file lives with the account, so a restart, an update and a hub move all keep it. A spend that cannot read the file sends nothing.

On a first try, an answer conflux understands deletes the file, and that includes a 4xx. A connection that never opened sent nothing, so it deletes the file too. A timeout, a connection dropped after sending, a redirect, a 5xx, an answer conflux cannot read, or Anthropic's `unavailable` keeps the file, and the reset shows as `unconfirmed`.

Using the reset again within 10 minutes of the first try resends the same ID, which is how long Claude Code reuses one. A retry answered `already_used` or `already_redeemed` counts as used and deletes the file. Any other retry answer counts as unconfirmed and keeps the file, because the first try may still have used the reset. That covers Claude's `cooldown`, a 4xx, a 429, or a connection that never opened. A spend that finds a file older than 10 minutes sends nothing. It deletes the file only if a poll ran after the first try. Otherwise it keeps the file, so the owner cannot start a new request against a count from before the first try. A spend of a reset still listed as unconfirmed, whose file is gone, sends nothing and asks the owner to check usage first.

A poll deletes the file when it lists the reset with a lower count, when its grant or credit list no longer has the reset, or when the file is 10 minutes old. A Claude answer counts as a full list only when every grant in it has a valid ID and a count. A Codex credit list counts as read only when every row has an ID and a status. A Claude or Codex poll saves nothing while the hub is handing off, so an old process cannot delete a new process's attempt. After a spend that was not confirmed, the hub reports the reset as used only when the follow-up poll succeeded and read the reset list, the file is gone, and the count went down or the reset is gone. A file that only aged out does not count.

After a used reset, the hub clears the account's account-wide cooldown and empties its listed resets before it lets the next spend in. Model cooldowns and billing blocks stay. After any answer, it polls usage again. A poll commits under the account's lock and is dropped if a spend started or finished while it ran.

T3 Code's consume runs in its own task under the account's lock, so a client that disconnects does not end it early. Afterwards the hub forgets the account's listed credits, marks its usage reading stale and polls the account again. If that poll fails, the poller retries within a minute.

Removing an account waits for a running spend. It is refused while the account has an attempt younger than 10 minutes, or one it cannot read, because removal deletes the journal folder and with it the request ID. Removal also drops the account's usage reading, and a poll still running for the removed entry saves nothing, so an account added again starts from a fresh poll.

Before an update starts the new process, and before a hub move hands off, the hub refuses new spends and waits for running ones.

`src/refresh.rs` refreshes OAuth tokens before they expire. Claude and Grok tokens refresh an hour ahead, and Codex tokens a few days ahead. Refresh tokens are single use, so each refresh writes a claim and then a receipt to a per-account journal before and after the call. After a crash, the store replays a finished receipt. If the outcome is unknown, conflux does not retry with a token that may already be spent. The account needs a new login once its access token expires. Logins (`src/oauth.rs`, `src/api.rs`) use a pasted redirect URL for Claude and a device code for Codex, Grok, and Muse.

A Muse account holds two credentials. The OAuth token from the Meta login is stored as the refresh token. The API key that Muse Code sends is stored as the access token. A "refresh" posts the OAuth token to `/muse-code/key`, which returns the same API key and the account's usage. conflux treats the key as good for 7 days and mints again after 1. Minting twice does no harm, so unlike the other providers, conflux retries a mint whose outcome it does not know, even after a crash. After 6 days of failed mints the dashboard asks for a new login, and the account comes back by itself if a later mint succeeds. Meta rejecting the OAuth token with a 401 also asks for a new login. A 429 from the mint waits at least 2 minutes, or as long as its `Retry-After` asks, up to a day. Only the `/muse-code/` paths that Muse Code calls (`models`, `search`, `browser_open`, `feedback`) are forwarded, so the pooled key never reaches the mint endpoint.

Grok sends no quota headers. The poll reads `creditUsagePercent` and the current weekly period from `/v1/billing?format=credits` on the Grok Build API.

Muse sends no quota headers either. Its response stream ends with a `response.subscription_usage` event that carries the 5 hour and weekly windows, and the poll reads the same windows from `/muse-code/key`.

## Hub move

`src/hubmove.rs` moves the accounts to one of the hub's nodes. The hub drives the move.

1. The dashboard's Make hub item and `conflux hub move <machine>` call `POST /conflux/api/hub/move`. Only the owner can call it.
2. The hub checks the move before it changes anything. The hub must be active and not updating. The target must be an owner machine that is online, not updating, and on the hub's version. It must report no battery, unless the request sets `force`. The node computes `has_battery` once at start and sends it in each report.
3. The hub enters the moving state. It saves the target's tailnet name and the address of its control connection in `hub-state.json`. It stops refresh and usage polling and closes WebSocket sessions. It sends `become_hub` with its account files, management key, and guest approvals over that exact control connection. If the move does not finish in 2 minutes, the hub goes back into service.
4. The node handles `become_hub` before it reads the next command. It refuses, and calls `/conflux/move/abort`, if the hub belongs to another Tailscale user, if the node is updating, if it already holds accounts, or if it cannot store the files. Otherwise it stores them under `incoming/` and calls `/conflux/move/commit`, retrying until it gets an answer.
5. On commit, the old hub becomes retired. It moves its account store aside and tells every connected node about the new hub.
6. The node moves the accounts into place, deletes `hub-state.json`, and saves its role as hub. It then hands its listener to a new conflux process, as an update does, and finishes the requests it was running. The new process starts as the hub.
7. The old hub polls the new hub's `/conflux/api/status`. Once it answers with the hub role, the old hub saves its role as node, deletes `hub-state.json`, and hands off to a new process, which starts as a node. The old process closes its tailnet listeners and finishes its running requests.

Commit and abort accept only the target's saved address and the move's id. Neither machine edits the coding tools' settings, so routing stays as it was on both.

A restart in the middle resumes where the move was. A hub that restarts while moving starts the 2 minute timer again. A retired hub starts polling the new hub again. A node that restarts with `incoming/` calls commit again, then finishes the move or drops the files. While moving or retired, the hub refuses proxy traffic with a clear error. A node follows a new hub address only if it resolves to a tailnet IP and does not name the node itself. `conflux hub resume`, or Cancel on the dashboard, cancels a move.

## Linking waiting machines

1. On the hub dashboard, Find machines calls `/conflux/api/discover`. The hub lists peers owned by the same Tailscale user and probes `GET /conflux/link` on each one.
2. Link calls `/conflux/api/link`. The hub sends `POST /conflux/link` to the peer.
3. The waiting machine checks with Tailscale that the caller belongs to the same user. It then points its clients at conflux and saves its role as node, with the caller's address as the hub.
4. The worker loop reads the new config and starts the node server.
5. The hub answers `/conflux/api/link` once the node's control channel connects from one of the peer's tailnet addresses. If it does not connect within 20 seconds, the hub answers 504.

The hub can also install conflux first. `POST /conflux/api/install` takes a peer's address. If nothing answers on the peer, the hub runs `ssh` to the peer's tailnet name, pinned to that address, as the user that runs the hub's service and without prompts. A node answers only on loopback, so the remote command first checks loopback and stops if conflux runs there. Otherwise it runs the installer, which ends with `conflux wait`. `wait` never changes the role of a machine that already has one. The hub takes one install per machine at a time. The hub then probes the peer until it answers, and links it as in step 2. The dashboard's Install button and `conflux add` both call this route.

A waiting machine can also start the link itself. `conflux join` with no name and the Mac menu bar app both use these two routes, which answer only on loopback.

1. `GET /conflux/api/hubs` probes `GET /conflux/api/status` on every online peer. A peer that answers with the hub role is a hub. Nodes listen only on loopback, so they never answer. A hub owned by another Tailscale user, or a tagged hub, comes back with `guest: true` and, if it has one, the owner's login name in `owner`.
2. `POST /conflux/api/join` takes a hub's address. The waiting machine checks that the address is an online peer that answers as a hub. It then becomes a node the same way as in step 3 above, with that address as the hub. If the hub is a guest hub, the machine leaves its clients alone and sets `route_once_approved`. It points them at conflux once the hub approves it.

## Control channel

Each node keeps a WebSocket open to `/conflux/control` on the hub (`src/machines.rs`). The node reports its hostname, version, routing setting (`conflux on` or `off`), and update status every 20 seconds. The node also reports whether it has a battery. The hub uses the socket to send four commands: "the hub moved", "update to version X", "turn routing on or off", and "become the hub", which carries the accounts during a hub move. The node reports again right after each command. The dashboard's machine list comes from these reports.

The dashboard's routing switch calls `PATCH /conflux/api/machines/<hostname>`. For the hub's own row, the hub edits its own client config. For a node, the hub sends the routing command and waits up to 5 seconds for a report with the new setting. A node older than this command reports no routing setting, so the hub refuses the request and asks for an update.

## Usage analytics

The hub appends one line to `analytics/<UTC date>.jsonl` in the data folder for each successful request that reports tokens. The line holds the time, machine, provider, account and its email, model, session, and token counts. A Codex WebSocket writes one line per turn when the turn's final event arrives, including a failed or cancelled turn that still reports tokens, because those tokens were used. HTTP error responses, failover attempts, and requests with no token counts, such as Claude's `count_tokens`, are not written. Because a line keeps the email, a removed account keeps its label on the Usage page until its lines age out. The process that streams the response writes the line, so a request that spans a zero-downtime update is written once, by the old worker. Files older than 92 days are deleted when a new day's file is created.

`src/pricing.rs` downloads LiteLLM's public price list once a day and keeps the Anthropic, OpenAI, xAI, and Meta entries, by their `litellm_provider`, in `prices.json` in the data folder. A model name matches the entry of its provider's vendor (Anthropic, OpenAI, xAI, or Meta) with the same name, or the same name without a date suffix or `-build`. A request pays the rates of the largest context tier its prompt exceeds. Fast mode pays the provider's `priority` or `ultrafast` rates, or Claude's `fast` multiplier. A 1 hour cache write pays the 1 hour rate.

`/conflux/api/usage` takes the start of each chart bucket as Unix times, so the browser picks local hours or days, up to 400 buckets within the last 92 days. It reads the files from the first start, prices each request with today's price list, and returns totals by provider, model, account, machine, and bucket. The dashboard's Usage view draws them. Only the owner can call it. The history stays on the old hub after a hub move.

## HTTP API and dashboard

- `/conflux/api/*` is the API that the CLI and the dashboard use (`src/api.rs`, `src/link.rs`, `src/hubmove.rs`). The CLI calls it on `127.0.0.1`. `conflux status` reads `/conflux/api/status`.
- `/` serves `src/dashboard.html`, a single page with no external assets. Its typeface, a Latin subset of Sofia Sans in `src/dashboard.woff2`, comes from the hub at `/conflux/api/dashboard/font.woff2`. The file carries the SIL Open Font License text in its name table, and `src/dashboard.woff2.LICENSE` holds the same text. To rebuild it, instantiate Sofia Sans 4.101 at weights 400 to 800 with fontTools, subset it to U+0020 to U+007E, U+00A0 to U+017F, U+2013, U+2014, U+2018, U+2019, U+201C, U+201D, U+2022, U+2026, U+2039, U+203A, U+2190 to U+2193, U+2212, U+2248 and U+20AC, keep the layout features `kern`, `mark`, `mkmk`, `ccmp`, `locl`, `calt`, `liga`, `tnum`, `pnum`, `case`, `ss01` and `ss02`, and write the license text into name ID 13. It answers with an `ETag` and `Cache-Control: no-cache`, so a reload of the same build gets a 304. While its tab is visible, the page polls every 3 seconds, and every second on Requests. A hidden tab does not poll.
- `/conflux/api/dashboard` holds the hub's state, accounts, and machines. Every page of the dashboard polls it, and so do the Mac menu bar app, the Windows tray app, and `conflux update`. With `?usage=1` it also holds `usage_written_at`, the last time the usage ledger changed, which the Usage view uses to decide when to refetch. Usage check times are cut to the minute, so most requests leave this answer unchanged.
- `/conflux/api/dashboard/history` holds the quota history for the pool graph. The dashboard fetches it when you open Overview, then at most once a minute. `/conflux/api/dashboard/requests` holds the newest 500 rows of the request log, the last hour's stats, and a `cursor`. The dashboard polls it only on Requests, and only the owner can read it. With `?after=<cursor>` it returns only the rows added or changed since that answer, with `full: false`. A cursor from before a hub restart or handoff gets the whole list with `full: true`, because the new hub process counts changes from zero.
- Each of these three answers with an `ETag`. A client that sends it back in `If-None-Match` gets a 304 with no body while nothing has changed. The hub gzips these and the other `/conflux/api` JSON answers for clients that accept it. It serves the font as it is, because WOFF2 is already compressed.
- `/v0/management/*` is a small API for T3 Code (`src/management.rs`). It needs the management key as a bearer token. It only allows a fixed list of usage and reset-credit calls. The hub gzips its answers too.

`src/access.rs` guards every route. The `Host` header must be loopback or one of the hub's tailnet names or addresses. Proxy and machine routes refuse browser requests. Other state-changing requests must be same-origin JSON.

## Files on disk

| Location | Contents |
| --- | --- |
| Config dir | `config.toml`, `management-key`, `joined.json`, `hub-state.json` |
| Data dir | `accounts/`, `analytics/`, `prices.json`, `hub.lock`, `usage-history.json`, and `incoming/` or `retired-<id>/` during a hub move |
| `accounts/` | `<id>.json` credentials, `<id>.settings.json`, and a `<id>.journal/` directory for refresh claims and receipts |

The config dir is `$XDG_CONFIG_HOME/conflux`, or `~/.config/conflux`. The data dir is `$XDG_DATA_HOME/conflux`, or `~/.local/share/conflux`. `CONFLUX_HOME` moves both under `<home>/config` and `<home>/data`. `src/config.rs` has the details.

`src/setup.rs` points each client at conflux while the hub holds an account for its provider. In Claude Code's `settings.json`, it sets `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, and `CLAUDE_CODE_PROMPT_CACHE_TTL=1h` under `env`. The last one keeps the main conversation on the 1 hour cache a subscription gets, because Claude Code treats the token as an API key. In Codex's `config.toml`, it adds a `conflux` model provider and selects it. If `~/.grok` exists, it sets `[endpoints] cli_chat_proxy_base_url` in Grok Build's `config.toml`. It adds an `[auth] auth_provider_command` that prints a dummy token only when Grok Build has no login of its own, because Grok Build writes that token over its saved login. If `~/.config/muse` exists, it sets `endpoint_transport` in Muse Code's `settings.json` to conflux with `auth = "none"`, so Muse Code sends no key and never needs a login of its own. It records the old values in `joined.json`, and `conflux off` or `conflux leave` puts them back. `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, and `XDG_CONFIG_HOME` change where it looks.

## Module map

| File | Purpose |
| --- | --- |
| `src/cli.rs` | Command definitions and the client side of each command |
| `src/supervisor.rs` | `serve`, which keeps a worker running |
| `src/app.rs` | Hub server, routes, background tasks, update state export |
| `src/node.rs` | Node server, forwarding, control socket client |
| `src/link.rs` | Waiting role, discovery, and linking |
| `src/proxy.rs` | HTTP proxy, header handling, 429 classification |
| `src/ws.rs` | Codex WebSocket relay |
| `src/router.rs` | Account choice, pins, cooldowns, billing blocks |
| `src/usage.rs` | Usage snapshots from headers and polling |
| `src/resets.rs` | Claude limit resets and Codex reset credits |
| `src/accounts.rs` | Account store, credentials, refresh journal |
| `src/refresh.rs` | Token refresh scheduling and crash-safe refresh |
| `src/oauth.rs` | Login and refresh calls to the providers |
| `src/requests.rs` | Request log and token usage scanning |
| `src/analytics.rs` | Usage history on disk and `/conflux/api/usage` |
| `src/pricing.rs` | API price list and per-request cost |
| `src/api.rs` | `/conflux/api` handlers for status, logins, accounts, update |
| `src/dashboard.rs`, `src/dashboard.html`, `src/dashboard.woff2` | Dashboard page, its typeface, and its data |
| `src/management.rs` | Key-protected `/v0/management` API |
| `src/machines.rs` | Node registry and the hub side of the control socket |
| `src/hubmove.rs`, `src/hubstate.rs` | Hub move protocol and its saved state |
| `src/update.rs` | Release checks, download, binary swap |
| `src/lifecycle.rs` | Listener handoff and draining between workers |
| `src/setup.rs` | Edits to Claude Code, Codex, Grok Build, and Muse Code config |
| `src/service.rs` | systemd, launchd, and Windows service install |
| `src/tray.rs`, `src/tray.html` | Windows tray app |
| `src/tailnet.rs` | Tailscale status, peers, and addresses |
| `src/access.rs` | Host and origin checks |
| `src/config.rs` | Paths, `config.toml`, upstream endpoints |
| `src/fsutil.rs` | Private directories and durable writes |

## Tests

Integration tests live in `tests/`, one file per area: `proxy.rs`, `ws.rs`, `node.rs`, `hubmove.rs`, `link.rs`, `management.rs`, and `update.rs`. Unit tests sit in `#[cfg(test)]` modules next to parsers and other logic that is hard to reach from outside.

`tests/common/mod.rs` has the shared test setup, the `Harness` type. It starts a fake upstream on a random loopback port and a hub `App` in the same process. The hub uses a temp directory for its paths and `Endpoints::all_at` to send every provider call to the fake. The fake picks its reply by the bearer token in the request, so each test queues replies per account. It also answers token refreshes, scripts WebSocket sessions, and records what it received. `tests/update.rs` runs the built binary with `CONFLUX_HOME` and the `CONFLUX_*` endpoint variables set to the fake.
