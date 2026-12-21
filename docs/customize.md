# Customize the dashboard

The hub serves the dashboard, so you change it by putting files on the hub. Two files are optional. Both go in the folder on the hub that holds conflux's `config.toml`, which is usually `~/.config/conflux/`.

| File | Effect |
| --- | --- |
| `dashboard.css` | The hub adds it to the built-in page, after the built-in styles, so it wins over a built-in rule with the same selector. |
| `dashboard.html` | The hub serves it in place of the built-in page. When it exists, the hub ignores `dashboard.css`. |

The hub reads both files on every page load. Save a file and reload the page. There is no restart.

Open Machines and expand "Customize this dashboard". Click the button to copy a prompt with your hub's name filled in. Paste it into Claude Code, Codex, or another coding agent, then tell it what you want.

## What the built-in page offers

Read the built-in page at `http://<hub>:8317/?default`. Its `:root` block sets the colors as CSS variables, such as `--bg`, `--fg`, `--accent`, and one per provider, like `--claude`. A second block sets the dark mode values. Cards use `--card-bg` for the background, `--card-line` for the border and `--card-edge` for the shadow. `--r-card` sets the corner radius of cards and `--r-ctl` sets it for controls. Overriding these variables is the safest way to change the look of the page.

For layout changes, Overview uses `#view-overview`, Activity groups `#view-usage` and `#view-requests`, and Machines opens in the `#drawer` dialog.

A page of your own can read the same JSON the built-in page polls:

| Endpoint | What it returns |
| --- | --- |
| `GET /conflux/api/dashboard` | The hub, accounts with their quota, and machines. |
| `GET /conflux/api/dashboard/history` | Recent quota readings for each account. |
| `GET /conflux/api/dashboard/requests` | The latest requests. Owner only. |
| `GET /conflux/api/usage` | Usage and cost over time, for the Activity tab. Owner only. |

conflux does not promise a stable layout, class names, or JSON. Any release can change them. When an update breaks your page, have your agent compare it with `/?default` again. A `dashboard.css` that only sets the variables rarely breaks. A full `dashboard.html` breaks more often.

## Rules

- Everyone who opens the dashboard gets the custom page, guests too, so keep private notes out of it. For a guest, `/conflux/api/dashboard` has `"guest": true` and no account emails, and the owner-only endpoints return 403.
- Keep scripts inline, and load no code from other sites, because a script on the dashboard can do anything you can, such as remove accounts. The hub sends a content security policy that refuses `<script src>` from other sites. Fonts, styles, and images from other sites still load.
- A [hub move](commands.md#moving-the-hub) gives the new hub the same files as the old one.

## Undo a change

Open `http://<hub>:8317/?default` to get the built-in page without either file. To go back for good, delete `dashboard.css` and `dashboard.html` from the hub.
