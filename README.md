# sandcastle

Run an AI coding agent on your Mac without handing it your Mac. Each folder you add gets its own box: a small Linux VM made with Apple `container`, with an agent inside that works on its own copy of your code. You chat with it in the browser (OpenCode) or in the Claude app (Claude Code with your subscription).

The agent may do anything inside its box, without asking. The box decides what it can reach:

- **No keys inside.** Your LLM key stays on the Mac; a relay adds it to the agent's requests on the way out. Git credentials never enter the box.
- **One way out.** The box has no internet and no DNS. Everything goes through the relay, which lets through only the hosts you allow and logs the rest. A firewall rule keeps the box away from other services on your Mac and your network.
- **Your repo is read-only to it.** The agent works on its own clone. Its commits reach your repo only when you fetch them, or when you let it push a `sandcastle/<branch>`, which your Mac publishes for it.
- **Nothing of yours mounted.** No home folder, no SSH agent, no Keychain. Reset deletes the box and leaves your folder as it was.

What it does not protect against: an agent sending your code to a host you allowed (keep the list short), code you merge without reading it, and malware already on your Mac.

Status: v0.5, used daily by its author on one Mac. The design and its reasons are in [CLAUDE.md](CLAUDE.md).

## Install

You need an Apple silicon Mac with macOS 26 or newer, and admin rights on it.

```bash
brew install --cask cburkhal/tap/sandcastle
```

Or download the `.dmg` from the [latest release](https://github.com/cburkhal/sandcastle/releases/latest). The app is signed and notarized, and contains the `sandcastle` command-line tool.

## First start

Open sandcastle. Until everything is in place it shows a setup list; each step says what it found and offers the fix:

1. **Apple container**: Download and install fetches Apple's signed installer (the version sandcastle is tested with, checked against a pinned SHA-256) and opens macOS Installer, which asks for your admin password.
2. **Box image**: builds by itself once `container` is installed. It takes a few minutes and needs no password.
3. **LLM gateway**: optional. OpenCode boxes need a vendor: add one under Settings (the gear button) and paste its key (see below). With only a Claude subscription, skip it and use [Claude Code boxes](#claude-code-boxes).

Then press **Unlock**. macOS asks for Touch ID or your password once, to load the firewall rules. To skip even that, turn on the firewall service once in Settings, Unlocking (see [Admin prompts](#admin-prompts)).

### Vendors and keys

A vendor is where the agent's model requests go: any OpenAI-compatible gateway, for example LiteLLM, Requesty or OpenRouter. In Settings, Vendors, give it a name, its URL (`https://...`, with or without `/v1`) and its key. The key goes into the macOS Keychain, never into the config file and never into a box. The agent can use every model the gateway lists.

Give sandcastle its own key, with a monthly budget and an expiry if your gateway supports them: while a box runs, the agent spends from it.

Several vendors are fine, for example one for work and one private. Each box uses one, chosen when you add the box.

Keys can also come from Bitwarden instead of the Keychain; see [Keys in Bitwarden](#keys-in-bitwarden).

## Everyday use

- **Add a folder** with `+`. A Git repository is cloned into its box (only what is committed: untracked files such as `.env` stay on your Mac). A folder that holds repositories one level down gets all of them. Any other folder gets an empty box.
- **Open chat** opens OpenCode in your browser, already logged in.
- **Start and Stop** in the list. A stopped box keeps its files and chats.
- **Lock** (or quitting the app) stops every box and forgets the keys until the next unlock.

### Getting the agent's work out

The agent commits in its box. Three ways to get the commits, from most to least control:

1. **Fetch** (Work tab, or `sandcastle fetch`): the agent's branches appear in your repo as `sandcastle/<branch>`. Nothing is checked out or merged; review them like a pull request from a stranger, then merge with Git as usual.
2. **Let it push** (box Settings, "When the agent pushes"): `git push` in the box sends the branch name to your Mac, which pushes it to your remote as `sandcastle/<branch>` with your own Git setup. The agent cannot touch `main` or any other branch. Choose from safest to least safe: never, ask me each time (default), publish at once but hold back changes to CI and rewritten history, or publish everything.
3. **Let GitHub merge** (box Settings, "After publishing"): after each publish your Mac opens a pull request and either lets GitHub merge it once the required checks pass, or merges it at once. Needs the GitHub CLI logged in (`brew install gh`, `gh auth login`). Either way the agent's code reaches your default branch without your review; use it for repositories where that is fine.

Once a branch is on your remote, CI that runs on pushes runs the agent's code with the secrets those workflows have. sandcastle holds back pushes that change CI configuration (except at the least safe level), but it cannot tell what your existing workflows run.

### Hosts a box may reach

Settings, Network lists the hosts every box may reach (by default the npm registry and GitHub). A box's own Settings tab adds hosts for that box only. Each host is a way out for your code, so add only what the agent needs.

- `example.org` means port 443; `example.org:8443` allows that port.
- The box reaches hosts through an encrypted tunnel only: plain `http://` is not supported.
- Hosts on your own network (a Raspberry Pi on your LAN or tailnet) go in the separate "own network" list. Every other entry must resolve to a public address, so a box cannot reach your network through a name.

The Work tab shows the hosts a box was recently refused, so you can see what it tried. The full log is `~/Library/Application Support/sandcastle/boxes/<box>/relay.log`.

### Claude Code boxes

A box can run Claude Code with your Claude Pro or Max subscription instead of OpenCode. In the app: `+`, then "Claude (subscription)". You talk to it from the Claude app or claude.ai/code through Remote Control; there is no chat page on the Mac. It runs in Claude Code's auto mode: lower-risk actions are approved by Claude Code, the rest blocked; bypass mode is off.

The first start shows **Log in to Claude**, which opens Terminal:

1. Sign in with your subscription (open the link, paste the code back).
2. Remote Control starts once: answer `y` to trust the folder and `y` to enable it.
3. When it shows its link, press Ctrl-C and close the window. The box starts Remote Control by itself from now on.

**Open in Claude app** goes to the box's session; it is listed under the folder name.

Unlike every other secret in sandcastle, this login lives in the box (Remote Control accepts no other kind), until you delete the box. If it leaked, someone could use your subscription until you revoke it in your Claude account settings. Keep two-step login on your Claude account. The box may also reach `api.anthropic.com` and `platform.claude.com`; your claude.ai connectors stay blocked. A box keeps its agent: to switch, delete it and add the folder again.

## The command line

The app installs `sandcastle` in Terminal. It does everything the app does, one box per terminal:

```bash
sandcastle up            # in a repository: unlock, start its box, open the chat; Ctrl-C stops it
```

| Command | What it does |
| --- | --- |
| `sandcastle up [path] [--vendor name] [--agent claude-code]` | Start the box for a folder (the current one by default) and keep it running until Ctrl-C |
| `sandcastle down [path]` | Stop a box from another terminal; its files stay |
| `sandcastle ls` | All boxes and their state |
| `sandcastle fetch` | The agent's branches as `sandcastle/<branch>` in your repo |
| `sandcastle push [branch] [--review\|--deny] [--repo name]` | What the agent asked to publish; review, publish or drop it |
| `sandcastle push-mode [off\|ask\|always\|all]` | What `git push` in the box leads to |
| `sandcastle merge [off\|checks\|always]` | What follows a publish |
| `sandcastle hosts [add\|remove <host>...] [--private]` | The box's extra hosts |
| `sandcastle key set <vendor> [--url u]` / `key remove <vendor>` | A vendor's key in the macOS Keychain (asked for without echo, or read from a pipe) |
| `sandcastle claude-login` / `sandcastle claude` | Log a Claude Code box in; Claude Code on this terminal, inside the box |
| `sandcastle doctor` | Check the setup |
| `sandcastle reset [path]` | Delete a box with its files; your folder stays |

Commands that act on a box find it from the current folder; `--path` names another. `up --no-firewall` starts without the firewall rules, for testing only: the box can then reach services on your Mac.

## Keys in Bitwarden

If you keep secrets in Bitwarden, a vendor's key can stay there. Settings, Vendors, "Key kept in: Bitwarden" takes a reference such as `bitwarden://<item name>/password` instead of the key (field `password`, `username`, `uri` or `notes`). Settings, Unlocking, Keys makes Bitwarden the default for new vendors.

This needs the Bitwarden CLI (`brew install bitwarden-cli`). The setup list then also checks that it is logged in, and can log it in for you (bitwarden.com, bitwarden.eu or your own server, with a two-step code if asked). A new-device verification code can only be typed into `bw` in Terminal: run `bw login` there and click Check again.

Unlocking needs your Bitwarden master password only when a key is not in the macOS Keychain yet: sandcastle keeps a copy of each key it read (Keychain service "sandcastle key cache"), never the master password. Bitwarden stays the source: a key the gateway refuses is dropped from the Keychain and read from the vault again. Settings, Unlocking, Keys, Remove saved keys (or `sandcastle forget-keys`) removes the copies.

In the config file a vendor then looks like this:

```toml
[vendors.work]
base_url = "https://<gateway-host>"
api_key  = "bitwarden://<item name>/password"
```

A Login item works well: the key in the password field, the gateway URL in the website field (`base_url = "bitwarden://<item name>/uri"`).

## Admin prompts

The firewall rules that confine each box need root. Two ways:

- **Firewall service** (Settings, Unlocking, Turn on, then allow it in System Settings, General, Login Items & Extensions): macOS runs sandcastle's firewall part as root, and nothing asks again. Only admin users of the Mac can talk to it, and it takes only a box's addresses, never rules: it writes the rules itself, so it can confine a box and nothing else. Log: `/var/log/sandcastle-firewall.log`.
- **Otherwise** unlocking and `sandcastle up` ask once through `sudo`. To make that a fingerprint, enable Touch ID for `sudo` (applies to every terminal on the Mac):

  ```bash
  sed 's/^#auth/auth/' /etc/pam.d/sudo_local.template | sudo tee /etc/pam.d/sudo_local
  ```

  Undo with `sudo rm /etc/pam.d/sudo_local`.

The first unlock also adds one line, `anchor "sandcastle/*"`, to `/etc/pf.conf` (a place for the rules; it allows or blocks nothing by itself) and links `/usr/local/bin/sandcastle` to the tool inside the app.

## What stays on your Mac, and removing it

- Config: `~/.config/sandcastle/config.toml` (no secrets).
- State and logs: `~/Library/Application Support/sandcastle/`.
- Keys: Keychain services "sandcastle keys" and "sandcastle key cache".
- In `container`: the box images (`sandcastle-opencode`, `sandcastle-claude-code`), and per box one network and two volumes.
- The line in `/etc/pf.conf` (backup in `/etc/pf.conf.sandcastle-backup`) and the link `/usr/local/bin/sandcastle`.

To remove everything: delete each box in the app (or `sandcastle reset`), run `sandcastle key remove <vendor>` for each vendor and `sandcastle forget-keys`, turn off the firewall service, then `brew uninstall --zap --cask sandcastle` (or move the app to the Bin). Remove the `/etc/pf.conf` line and the link by hand.

## Development

```bash
cargo build --release                 # the command-line tool
cargo run -p sandcastle-ui            # the app, from the source tree
packaging/bundle.sh                   # sandcastle.app with the tool inside
```

- `packaging/bundle.sh` needs the Tauri bundler (`cargo install tauri-cli --version "^2" --locked`). A local build is signed only when `APPLE_SIGNING_IDENTITY` is set; see [packaging/RELEASE.md](packaging/RELEASE.md) for releases.
- Start a locally built app with `open`, not from a shell: an app started from Finder gets a different `PATH`.
- `sandcastle-ui --no-firewall` runs the app without root and without firewall rules.
- Without the app, `sandcastle init` writes the config, builds the image and adds the `/etc/pf.conf` line.

### Pins

- Apple `container`: tested with 1.7.1. Its flags change between releases; after an update, run the end-to-end check.
- OpenCode: v2.2.7 from the GitHub release (2.x is not on npm), checked against its SHA-256 at image build. Change `OPENCODE_VERSION` and `OPENCODE_SHA256` together; do not go below 2.2.6.
- Claude Code: an exact npm version, installed from a lock file with integrity hashes.

### End-to-end check

```bash
e2e/run.sh              # no root, no prompts
e2e/run.sh --firewall   # also checks the firewall rules
e2e/unlock-check.sh     # the firewall service and the Keychain, on a Mac with the app installed
```

`e2e/run.sh` drives the real binary with its own home folder, a fake gateway and a key from an environment variable, so your config, boxes and keys are not touched. It checks what the design promises from outside: the chat login and its Host and Origin checks, the hardened box, the clone without untracked files, the allowlist, the key swap, fetch and push, plain folders and folders of repositories, and that stop and reset leave nothing behind. It needs the box image and internet access. Without Rust it checks the installed app's tool, or `SANDCASTLE_BIN=/path/to/sandcastle`. Run it before every release and after every update of `container` or OpenCode.

### The spike

The shell spike in [spike/](spike/NOTES.md) checked the assumptions the design rests on before any Rust was written. It needs `brew install tinyproxy` for items 3 and 6, and loads its own pf rules into `com.apple/sandcastle-spike` without editing `/etc/pf.conf`.
