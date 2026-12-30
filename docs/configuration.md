# Configuration

Most people never need this page. `conflux join` and the installer set everything up. This page lists the files conflux keeps, the settings you can change by hand, and the environment variables it reads.

## Files

conflux uses the same paths on Linux, macOS, and Windows. On Windows, `~` is your user profile folder.

| Path | What it holds |
| --- | --- |
| `~/.config/conflux/config.toml` | This machine's settings. See below. |
| `~/.config/conflux/joined.json` | The Claude Code, Codex, Grok Build, and Muse Code settings that `join` replaced, so `off` and `leave` can restore them, and the providers the hub holds accounts for. |
| `~/.config/conflux/guests.json` | The guests the hub's owner approved or turned down. Hub only. |
| `~/.config/conflux/hub-state.json` | Whether the hub is moving or has moved to another machine. |
| `~/.config/conflux/management-key` | The key that `conflux t3-key` prints. Hub only. |
| `~/.config/conflux/dashboard.css`, `~/.config/conflux/dashboard.html` | Optional changes to the dashboard's look or the whole page. Hub only. See [Customize the dashboard](customize.md). |
| `~/.local/share/conflux/accounts/` | One set of files per account, with its OAuth tokens in plain text. Hub only. |
| `~/.local/share/conflux/analytics/` | The requests your hubs served, with each request's machine, account email, model, and token counts, for the Activity tab. Each hub writes its own file per day. While your machines are connected to the hub, they copy each other's files every few seconds, so the tab shows your total usage whichever machine is the hub. Guests get no copies. Kept for at least 90 days. |
| `~/.local/share/conflux/usage-history.json` | Each account's past usage, for the dashboard's quota chart. Hub only. |
| `~/.local/share/conflux/incoming/` | The accounts a new hub received, until the move finishes. |
| `~/.local/share/conflux/prices.json` | Public API prices from LiteLLM, refreshed daily, for the Activity tab's cost estimate. Hub only. |
| `~/.local/share/conflux/retired-*/` | The accounts an old hub kept after a hub move, or a machine kept after it stopped being the backup. Delete it once you don't need them. |
| `~/.local/share/conflux/conflux.log`, `~/.local/share/conflux/conflux.log.old` | The service's logs. Windows only. |

If `XDG_CONFIG_HOME` or `XDG_DATA_HOME` is set, conflux uses it in place of `~/.config` or `~/.local/share`.

conflux also edits files that belong to the coding tools. See [`conflux join`](commands.md#conflux-join-hub).

| Path | Changed by |
| --- | --- |
| `~/.claude/settings.json`, or `$CLAUDE_CONFIG_DIR/settings.json` | `join`, `on`, `off`, `leave`, and linking a waiting machine |
| `~/.codex/config.toml`, or `$CODEX_HOME/config.toml` | the same commands |
| `~/.grok/config.toml`, or `$GROK_HOME/config.toml` | the same commands, if that folder exists |
| `~/.config/muse/settings.json`, or `$XDG_CONFIG_HOME/muse/settings.json` | the same commands, if that folder exists |

## config.toml

conflux writes this file itself. You can edit it, then restart the background service to apply the change. See [Logs and the background service](troubleshooting.md#logs-and-the-background-service).

```toml
role = "node"
hub = "<hub>"
port = 8317
claude_code_only = true
```

| Key | Default | Meaning |
| --- | --- | --- |
| `role` | `"hub"` | `"hub"`, `"node"`, or `"waiting"`. Use `conflux join` or `conflux wait` to change it. |
| `hub` | none | The hub's tailnet name or IP address, on a node. A node updates it on its own after a hub move. |
| `backup` | none | The backup hub's address, on a node. The hub sets it. See [Backup hub](commands.md#backup-hub). |
| `term` | `0` | Rises whenever a backup is chosen, dropped or takes over. The hub with the higher number is the current one, so a returning hub can tell it was replaced. Don't change it. |
| `pair` | none | The backup, on a hub, or the hub, on a backup. Use `conflux hub backup` to change it. |
| `port` | `8317` | The port conflux listens on. Port 80 does not work. A node expects the hub on the same port, so every machine must use the same value. After you change it, run `conflux on` on that machine so the coding tools use the new port, then restart their sessions. |
| `claude_code_only` | `true` | When true, the hub refuses requests for Claude accounts that don't come from Claude Code. |

## Environment variables

### For everyone

| Variable | Effect |
| --- | --- |
| `CONFLUX_LOG` | The log level, such as `debug` or `conflux=debug`. It uses the `tracing` filter syntax. The default is `info`. |
| `CLAUDE_CONFIG_DIR` | Where conflux finds Claude Code's `settings.json`. |
| `CODEX_HOME` | Where conflux finds Codex's `config.toml`. |
| `GROK_HOME` | Where conflux finds Grok Build's `config.toml`. |

`conflux join` warns you if your shell sets `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `OPENAI_BASE_URL`, `GROK_HOME`, `GROK_CLI_CHAT_PROXY_BASE_URL`, or `XDG_CONFIG_HOME` when it is not `~/.config`. These can make a coding tool skip the settings conflux wrote.

### For development and tests

| Variable | Effect |
| --- | --- |
| `CONFLUX_HOME` | Puts the config in `$CONFLUX_HOME/config` and the data in `$CONFLUX_HOME/data`. |
| `CONFLUX_ANTHROPIC_API` | The Claude API. Default `https://api.anthropic.com`. |
| `CONFLUX_CLAUDE_AUTHORIZE` | The Claude login page. |
| `CONFLUX_CLAUDE_TOKEN` | The Claude OAuth token endpoint. |
| `CONFLUX_CODEX_API` | The Codex API. Default `https://chatgpt.com/backend-api/codex`. |
| `CONFLUX_CHATGPT_BACKEND` | The ChatGPT backend that conflux reads usage from. |
| `CONFLUX_OPENAI_AUTH` | The OpenAI login server. |
| `CONFLUX_GROK_API` | The Grok Build API. Default `https://cli-chat-proxy.grok.com/v1`. |
| `CONFLUX_XAI_AUTH` | The xAI login server. Default `https://auth.x.ai`. |
| `CONFLUX_META_API` | The Muse Code API. Default `https://api.meta.ai`. |
| `CONFLUX_META_AUTH` | The Meta login server. Default `https://auth.meta.com`. |
| `CONFLUX_RELEASES` | Where `conflux update` looks for releases. |
| `CONFLUX_PRICES` | Where the hub downloads API prices. Default is LiteLLM's `model_prices_and_context_window.json` on GitHub. |
| `CONFLUX_HUB_PORT` | The port a node finds its hub on, and a waiting machine looks for one on. Default is the machine's own `port`. It lets a hub and a node run on one machine. |
| `CONFLUX_HOSTNAME` | Override the machine name shown by conflux. By default, the hub and nodes follow their short Tailscale names, falling back to the local hostname. The hub checks for renames every 30 seconds. |
| `CONFLUX_SSH` | The program the hub runs in place of `ssh` to install conflux on another machine. |
| `CONFLUX_TAILSCALE` | The program conflux runs in place of `tailscale`. |

Only the hub reads the endpoint variables, because a node sends everything to the hub. The exception is `CONFLUX_RELEASES`, which every machine reads when it updates.

`CONFLUX_HOME` does not isolate everything. `join`, `on`, `off`, `leave`, and `wait` still edit the real Claude Code, Codex, Grok Build, and Muse Code settings and the real background service.

The Mac menu bar app and the Windows tray app read `CONFLUX_HOME` too. With it set, the app leaves the real background service alone. It hides Restart and refuses Set up.

conflux sets `CONFLUX_HANDOFF` itself when it hands over to a new version. Don't set it.
