# Install

Everything the [quick start](../README.md#quick-start) leaves out: [linking by name](#link-a-machine-by-name), [guests](#join-as-a-guest), [other ways to install](#other-ways-to-install), [the Mac menu bar app](#the-mac-menu-bar-app), [the Windows tray app](#the-windows-tray-app), [updates](#update), and [uninstalling](#uninstall). For installing over ssh and linking from the hub, see [`conflux add`](commands.md#conflux-add-machine).

## Requirements

See [Before you start](../README.md#before-you-start). On Linux, conflux keeps running after you log out only if lingering is on for your user. `conflux join` tries to turn it on. See [Troubleshooting](troubleshooting.md#conflux-stops-when-you-log-out-of-linux).

## Link a machine by name

If `conflux join` lists more than one hub, or finds none, name the hub yourself: `conflux join <hub>`. You can also end the install command with the hub's name, `sh -s -- <hub>` instead of `sh`, to install and link in one step. On the dashboard, open Machines and expand "Add a machine" to see these commands with your hub's name filled in.

## Join as a guest

A machine signed in to Tailscale as another user can join as a guest. On that machine, run `conflux join` to list the hubs, then `conflux join <hub>`. Or in the Mac menu bar app or the Windows tray app, click "Join <owner>'s hub as a guest". The hub's owner then approves it on the dashboard or with [`conflux guest approve`](commands.md#conflux-guest-approvedenyremove-machine). Until then, the guest keeps using its own logins.

## Other ways to install

### Mac without the menu bar app

This command installs only `conflux`, without Conflux.app. Use it in place of the install command in the quick start.

```sh
curl -fsSL https://raw.githubusercontent.com/Byntham/conflux/main/install.sh | sh -s -- --no-app
```

To add the menu bar app to an existing Mac install later, run the install command from the quick start. It keeps the machine's role.

### Build from source

On a system without a prebuilt binary, install with Rust:

```sh
cargo install --git https://github.com/Byntham/conflux
```

Then run `conflux join self` on the hub, or `conflux wait` on other machines, and continue with the quick start. The background service needs systemd on Linux.

## The Mac menu bar app

Conflux.app adds an icon to the menu bar. It shows each provider's limits, pooled across its accounts, and lets you update machines, turn routing on or off for this Mac, and open the dashboard. A dot on the icon means something needs you, such as an account that needs a new login.

Quitting the app doesn't stop conflux. The app opens again at your next login.

If you set `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`, or `XDG_CONFIG_HOME`, use `conflux on` and `conflux off` instead of the app's routing switch. The app edits only the default folders.

## The Windows tray app

On Windows, conflux adds an icon to the notification area. Click it to see each provider's limits, pooled across its accounts, update machines, turn routing on or off for this PC, and open the dashboard. Right-click it to open the panel or the dashboard, or to exit. A dot on the icon means something needs you, such as an account that needs a new login. Windows 11 puts new icons behind the arrow next to the clock. To keep the icon on the taskbar, drag it there.

The background service opens the tray app when you sign in. Exiting the app doesn't stop conflux. To open it again, search for conflux in the Start menu or run `conflux tray`.

The tray app needs the Microsoft Edge WebView2 runtime. Windows 11 includes it, and most Windows 10 PCs have it. Without it, the app doesn't open at sign-in. Run `conflux tray` to see why, then install the runtime from Microsoft.

## Update

When a machine is behind, open Machines and click "Update all", or run:

```sh
conflux update              # all your online machines
conflux update <machine>    # one machine
```

The hub skips guests. Once a guest connects to the hub and is approved, click "Check for updates" in its Windows tray or Mac menu bar, then "Update". You can also run `conflux update` on the guest. Either way, only that machine updates.

Requests already running finish on the old version. A machine that is off stays on its old version, and the dashboard marks it until you update it. A system without a prebuilt binary can't update this way. Run `cargo install` again.

## Uninstall

`conflux leave` stops conflux on a machine and gives the coding tools their old settings back. It keeps the binary and any account tokens. On the hub, run `conflux remove <account>` for each account first. See [`conflux leave`](commands.md#conflux-leave).

After a hub move, the old hub keeps a copy of the account tokens in a `retired-*` folder under `~/.local/share/conflux`. Delete it once the move has worked.
