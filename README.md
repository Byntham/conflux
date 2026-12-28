<p align="center">
  <img src="assets/icon.svg" width="80" height="80" alt="conflux logo">
</p>

<h1 align="center">conflux</h1>

<p align="center">Pool your Claude Code, Codex, Grok Build, and Muse Code subscriptions across all of your computers.</p>

<p align="center">
  <a href="#quick-start"><strong>Quick start</strong></a> ·
  <a href="docs/install.md">Install guide</a> ·
  <a href="docs/commands.md">Commands</a> ·
  <a href="docs/troubleshooting.md">Troubleshooting</a>
</p>

With more than one subscription or computer, one account often hits its limit while another sits unused. conflux puts them in one pool.

One always-on machine, the **hub**, holds your Claude, ChatGPT, Grok, and Muse logins. Claude Code, Codex, Grok Build, and Muse Code on each of your machines send their requests to it over [Tailscale](https://tailscale.com), and the hub picks an account with room.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/dashboard-dark.png">
  <img src="assets/dashboard-light.png" alt="Weekly quota left across six accounts. Claude has 53% left, Codex 93%, Grok 75%, and Muse 60%.">
</picture>

<p align="center"><sub>The dots to the left of Now show how much quota remained over the past week. The lighter dots project the next week from the last three hours of use. A jump marks a refill.</sub></p>

## What you get

- **Less wasted quota.** New sessions start on the available account whose weekly limit resets soonest.
- **Automatic failover.** When an account runs out, conflux moves new requests to one that still has room.
- **Stable sessions.** An active session stays on one account while it has room, so its prompt cache keeps working.
- **One dashboard.** From any device signed in to Tailscale as you, see pooled quota, connected machines, recent requests, and 90 days of token usage with estimated costs at API prices.

> [!WARNING]
> Pooling subscriptions may break your providers' terms and could get your accounts banned. conflux is unofficial. It logs in through each coding tool's own OAuth client, so any provider can break it at any time. Use it only for your own work on your own machines, and use Claude subscriptions only from Claude Code.

## Quick start

Working on one machine only? Skip step 3.

### Before you start

- One or more Claude, ChatGPT, Grok, or Muse Code subscriptions. Codex uses a ChatGPT subscription. Grok Build uses a Grok subscription from xAI. Muse Code uses a Muse Code subscription from Meta.
- [Tailscale](https://tailscale.com) on every machine, signed in to the same tailnet. MagicDNS must be on, which is the default.
- [Claude Code](https://claude.com/product/claude-code), [Codex](https://developers.openai.com/codex/cli), Grok Build, or Muse Code on each machine you work from.
- A hub that stays on at home. Linux is best, because a macOS or Windows hub runs only while you're signed in.
- Keep the hub off VPNs and exit nodes, so the providers see one home IP address.
- Linux x64 or ARM64 with systemd, macOS on Apple silicon, or Windows x64. On anything else, [build from source](docs/install.md#build-from-source).

### 1. Set up the hub

Run the installer on the hub.

macOS and Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/Byntham/conflux/main/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/Byntham/conflux/main/install.ps1 | iex
```

conflux now runs as a background service and waits. On a Mac, you also get a [menu bar app](docs/install.md#the-mac-menu-bar-app), and on Windows a [tray app](docs/install.md#the-windows-tray-app). If the installer says it changed your PATH, open a new terminal.

Then make this machine the hub:

```sh
conflux join self
```

The last line it prints is the dashboard's address. The last line of `conflux` shows it again.

### 2. Add your accounts

On the hub, run the command for each subscription you have. Run it again for each extra account.

```sh
conflux login claude    # a Claude subscription
conflux login codex     # a ChatGPT subscription
conflux login grok      # a Grok subscription
conflux login muse      # a Muse Code subscription
```

Each one prints a link. Open it in a browser signed in to that account, on any machine.

- For Claude, the browser then shows a connection error. That is expected. Paste the whole URL from the address bar into the terminal.
- For ChatGPT, Grok, and Muse, type the code from the terminal into the page. The command finishes on its own.

Your accounts now show on the dashboard. Its "Add account" button does the same as these commands.

By default, conflux skips accounts that have reached a known plan limit. The account menu lets you change this for [Claude extra usage](docs/commands.md#conflux-overage-account-onoff) and [Codex or Grok credits](docs/commands.md#conflux-credits-account-offpoolaccount). Check your spending settings with each provider, since some requests can use credits even before you reach a limit.

### 3. Add your other machines

Pick one way for each machine.

**From the dashboard.** Open Machines, expand "Add a machine" and click "Find machines". Click "Install" for a Mac or Linux machine the hub can reach over ssh without a password or passphrase. If you already ran the installer on the machine, click "Link".

**From the machine.** Run the installer from step 1 there, then:

```sh
conflux join
```

It finds your hub and links to it. If it lists more than one hub, or finds none, run `conflux join <hub>` with your hub's name from `tailscale status`.

The machine now appears under Machines. Each coding tool uses the hub only if you added an account for its provider. Otherwise it keeps its own login. `conflux leave` restores the tools' settings.

If one of your other machines also stays on, [make it the backup](docs/commands.md#backup-hub). Your machines then keep working when the hub is down.

### 4. Restart and check

Restart your coding tools on every machine that runs them, including the hub. Send a message. It shows up on the dashboard under Activity → Recent requests. If it doesn't, see [Troubleshooting](docs/troubleshooting.md) or [open an issue](https://github.com/Byntham/conflux/issues).

The [install guide](docs/install.md) covers guests, the Mac menu bar app, updates, and uninstalling.

## Everyday commands

| Command | What it does |
| --- | --- |
| `conflux status` | Show accounts, usage, and cooldowns |
| `conflux disable <account>` | Stop using an account. `enable` brings it back |
| `conflux off` | Use this machine's own logins, for example when the hub is down. `on` undoes it |
| `conflux update` | Update your online machines. [Guests update separately](docs/install.md#update) |
| `conflux leave` | Stop conflux on this machine and restore the coding tools' settings |

`<account>` is an ID from `conflux status`. Account commands work from any linked machine signed in to Tailscale as you. [Commands](docs/commands.md) explains every command, including how to move the hub to another machine.

## Security

- Every machine signed in to Tailscale as you can use and manage your accounts. So can any program on the hub itself.
- Machines of other Tailscale users, and tagged machines, join as guests. They can send requests only after you approve them.
- The hub stores account tokens unencrypted. Protect it like a password manager.
- `conflux leave` keeps the tokens. Before you retire a hub, follow [Uninstall](docs/install.md#uninstall).

## Documentation

- [Install guide](docs/install.md)
- [Commands](docs/commands.md)
- [Configuration](docs/configuration.md)
- [Customize the dashboard](docs/customize.md)
- [Troubleshooting](docs/troubleshooting.md)

## License

[MIT](LICENSE)
