# sandcastle

One OpenCode instance per Git repo, each in its own Apple `container` VM on macOS. The LLM key and Git credentials never enter the VM.

Status: v0.1. The design is verified by a shell spike and an end-to-end check. The CLI starts a hardened box and the relay: you can chat with OpenCode in the browser, and the box reaches only the LLM gateway and the allowlisted hosts. The design lives in [CLAUDE.md](CLAUDE.md), the spike results in [spike/NOTES.md](spike/NOTES.md).

## Requirements

- Apple silicon Mac, macOS 26 or newer (tested on macOS 27.0.1).
- Apple `container` (tested with 1.7.1).
- Bitwarden CLI `bw` (tested with 2026.10.1).
- Homebrew, for `bw`, Rust and the spike's proxy.
- Rust, to build sandcastle (`brew install rust`; tested with 1.99.1).
- Admin rights: the firewall (pf) rules that keep the box away from other services on the Mac need root. Either turn on the firewall service once in the app's settings (then nothing asks), or `sudo` asks once in `init` and once per `up`. With Touch ID for `sudo` (below) that is a fingerprint, not a typed password.

## Install Apple `container`

`container` is Apple's open-source tool that runs each Linux container in its own lightweight VM. Source and releases: https://github.com/apple/container

1. Download the signed installer package (`container-<version>-installer-signed.pkg`) from the [releases page](https://github.com/apple/container/releases). Use the version above or newer.
2. Open the package and follow the installer. It asks for an admin password and installs under `/usr/local`.
3. Check it:

   ```
   container --version
   ```

There is no need to run `container system start`: sandcastle starts the service when it is down (after a reboot, for example) and lets it download the default Linux kernel on first start.

Later:

- Update: `/usr/local/bin/update-container.sh` (latest release), or `-v <version>` for a specific one.
- Remove: `/usr/local/bin/uninstall-container.sh -d` deletes the tool and its data, `-k` keeps the data.

`container` flags change between releases. sandcastle is tested against the version listed above; after an update, re-run the spike scripts before trusting it.

## Touch ID for sudo (optional)

`sandcastle up` needs root once, to load the firewall rules. To confirm with a fingerprint instead of typing the macOS password, enable Touch ID for `sudo` once. macOS keeps this file across updates:

```
sed 's/^#auth/auth/' /etc/pam.d/sudo_local.template | sudo tee /etc/pam.d/sudo_local
```

The file must then contain the line `auth       sufficient     pam_tid.so`. To undo it: `sudo rm /etc/pam.d/sudo_local`. This changes `sudo` for every terminal on the Mac, not only for sandcastle. With the lid closed or over SSH, `sudo` falls back to the password.

## Install the Bitwarden CLI

sandcastle reads secrets from Bitwarden through `bw`. Nothing secret is written to disk or to config files.

```
brew install bitwarden-cli
bw --version
```

Log in once. Only if your vault is not on bitwarden.com (EU cloud or self-hosted), set the server first with `bw config server https://<bitwarden-host>`.

Either log in interactively with `bw login`, or with a personal API key kept in the macOS Keychain (create the key in the Bitwarden web vault under Settings > Security > Keys, and store the two values once with `security add-generic-password -a "$USER" -s bitwarden-client-id -w` and the same for `bitwarden-client-secret`):

```
export BW_CLIENTID=$(security find-generic-password -a "$USER" -s "bitwarden-client-id" -w)
export BW_CLIENTSECRET=$(security find-generic-password -a "$USER" -s "bitwarden-client-secret" -w)
bw login --apikey
unset BW_CLIENTID BW_CLIENTSECRET
```

### Without Bitwarden (v0.5)

Bitwarden is optional. By default (`[secrets] default = "keychain"`) a vendor's key lives only in the macOS Keychain: paste it in the app's settings, or

```
sandcastle key set work --url https://<gateway-host>
```

which asks for the key without showing it (or reads it from a pipe), stores it under the Keychain service "sandcastle keys" and writes `api_key = "keychain://work"` into the config. Nothing else to install, and no password at unlock. Settings > Key storage picks the default for new vendors; each vendor can use the other one. The Bitwarden steps below apply only if you choose Bitwarden.

### Login, unlock and the master password

Bitwarden has two separate steps:

- **Login** proves who you are and downloads the vault to `~/Library/Application Support/Bitwarden CLI/`, still encrypted. The API key is enough for this, and it lasts until `bw logout`.
- **Unlock** decrypts the vault. That needs your **master password**: the one you type to open your Bitwarden vault in the browser or app. The API key cannot do this, by design, so the API key in the Keychain is not a copy of your secrets.

So a master password prompt appears whenever something needs a secret and the vault is locked. `bw unlock` returns a session key; whoever holds it can read the vault until `bw lock` or until the shell that holds it closes.

How often you type it:

- Default: once per command that needs secrets, for example once per `sandcastle up`. The session key lives only in that process.
- Once per terminal: `export BW_SESSION="$(bw unlock --raw)"`. Everything started from that terminal can then read the vault without asking. Convenient, but that includes any other program you run there.
- Never: possible only by storing the master password itself (Keychain plus `bw unlock --passwordenv`). Not recommended and not used here: it puts the key to the whole vault on disk, which the design avoids.

What sandcastle does instead (v0.4.2): it keeps the LLM keys it read, not the master password, in the macOS Keychain (service "sandcastle key cache", one item per reference). The next `up` or unlock takes them from there and needs neither `bw` nor the master password. Bitwarden stays the source: a key is read from the vault when the Keychain has none, and a key the gateway refuses (401 or 403) is removed from the Keychain, so the next start reads the current one. `sandcastle forget-keys`, or Remove saved keys in the app's settings, removes them all. The Keychain lets the program that stored a key read it silently; the other one (the CLI reading what the app stored, or the reverse) gets macOS's "allow access" question once. `SANDCASTLE_NO_KEYCHAIN=1` turns the cache off for one command.

## Put the LiteLLM key into Bitwarden

1. In LiteLLM, create a virtual key for sandcastle with all three limits, so a leaked key stays cheap:
   - a monthly budget,
   - a model allowlist,
   - an expiry date.
2. In Bitwarden, create an item of type **Login** (for example "sandcastle LiteLLM") and put the key into the **password** field and the gateway URL into the **website** field. Leave the username empty. Not a secure note: the password field is masked in the apps and is what `bw get password` and the `bitwarden://<item-id>/password` reference read.
3. Note the item ID:

   ```
   export BW_SESSION="$(bw unlock --raw)"
   bw list items --search "sandcastle LiteLLM" | python3 -c 'import json,sys; [print(i["id"], i["name"]) for i in json.load(sys.stdin)]'
   ```

The config will reference the key as `bitwarden://<item-id>/password`. Never commit the item ID, the key or the LiteLLM hostname; the repo uses the placeholders `<item-id>` and `<litellm-host>`.

To use the key in one command without it touching disk or shell history:

```
LITELLM_KEY="$(bw get password <item-id>)" some-command
```

## OpenCode version

OpenCode is pinned to an exact version and taken from the GitHub release, not from npm: **v2.2.7** (https://github.com/anomalyco/opencode/releases/tag/v2.2.7).

- OpenCode 2.x is not published to npm. `opencode-ai` on npm stops at 1.19.5, and GitHub still marks v1.19.5 as "latest".
- The image build downloads `opencode-linux-arm64.tar.gz` and fails unless its SHA-256 matches the pinned value from the release's `SHA256SUMS` file. See `spike/Containerfile`.
- To move to another release, change `OPENCODE_VERSION` and `OPENCODE_SHA256` together and re-run the spike. Do not go below 2.2.6 (it added origin checks on the server API).

## Install with Homebrew

```
brew install cburkhal/tap/sandcastle
```

This builds the command-line tool from the latest release tag and installs the Bitwarden CLI with it. Apple `container` is still the separate installer above. Then continue with `sandcastle init` below, without the `./target/release/` prefix.

## Build and use

To build from a checkout instead, run these in the repository root:

```
cargo build --release
./target/release/sandcastle init
```

`init` writes `~/.config/sandcastle/config.toml`, adds one line (`anchor "sandcastle/*"`) to `/etc/pf.conf` and builds the box image. It asks for your macOS password for the `/etc/pf.conf` change and keeps a backup next to it. If the line is missing later (a macOS update can remove it), `up` and unlocking in the app add it again under the admin prompt they ask for anyway.

Edit `~/.config/sandcastle/config.toml`:

```toml
[vendors.work]
base_url = "https://<litellm-host>"
api_key  = "bitwarden://<item name or id>/password"
```

Each `[vendors.<name>]` is one OpenAI-compatible gateway (LiteLLM, Requesty, ...). Add several if you like; each box uses one. With more than one, choose it once with `sandcastle up --vendor <name>`; the box remembers it. A config with the older single `[llm]` section still works and counts as the vendor `default`.

Then, in any Git repository (use the full path to the binary, or put it on your `PATH`):

```
sandcastle up
```

`up` asks for up to two passwords at the start and says which is which:

- your **macOS login password** or Touch ID (sudo), to load the firewall rules for the box. Not when the firewall service is on (the app's settings, once),
- your **Bitwarden master password**, to read the key. Not when the key is already in the macOS Keychain from an earlier start.

After that nothing prompts. It checks the gateway and the key, starts the box and the relay, and opens the browser on a one-time login link. OpenCode offers only the models your gateway lists; its built-in providers are switched off. Ctrl-C stops the box and removes the firewall rules.

```
sandcastle up --no-browser            # print the login link instead of opening it
sandcastle ls                         # boxes, status, address
sandcastle down                       # stop the box from another terminal; volumes are kept
sandcastle reset                      # delete the box with its network and volumes
sandcastle doctor                     # check config, image and the pf anchor line
sandcastle forget-keys                # remove the keys kept in the macOS Keychain
```

### The app (early)

A window on top of the same code as the CLI: unlock once, then start, stop, open the chat and fetch for any number of repositories. Quitting or "Lock and stop all" stops every box, drops the secrets and removes the firewall rules.

```
cargo run -p sandcastle-ui                # run it from the source tree
packaging/bundle.sh                       # build sandcastle.app with the CLI inside
```

- Until everything is in place, the app shows a setup list instead of the unlock form: Apple `container` and the Bitwarden CLI installed, the CLI logged in, the config file, the firewall line in `/etc/pf.conf`, the box image, and the LLM gateway. Each step says what was found and how to fix it. For Apple `container`, Download and install fetches Apple's signed installer for the tested version (the link and its SHA-256 are shown, so you can check them), verifies the checksum and opens macOS Installer. Other tools come as a command with Copy and Copy and open Terminal. Logging the Bitwarden CLI in happens in the app: pick bitwarden.com, bitwarden.eu or a self-hosted server, then email and master password, and a two-step code if asked. Bitwarden's new-device verification code can only be typed into `bw` in a terminal: run `bw login` there (the app has already set the server) and click Check again. The rest of `init` happens in the app: the box image builds by itself in the background once Apple `container` is installed (no password needed), and a missing firewall line is added when you unlock, under the same Touch ID or password prompt. The default config (no secrets) is written when there is none. So the app needs no terminal apart from installing `bw`, and `bw login` when Bitwarden asks for a new-device code.
- Settings (the gear button): the vendors (each a gateway URL and a key reference; add, edit, remove), the hosts boxes may reach, and CPU and memory per box. Saving changes only those values in `~/.config/sandcastle/config.toml`; comments and other lines stay. The key must be a reference such as `bitwarden://<item>/password`, never the key itself. A newly added host is flagged before you save: every box can send data to it. Changes apply to boxes started after saving; a new or changed vendor at the next unlock, or after Retry.
- Each box has its own vendor and its own extra hosts, in its detail pane. A new box asks for its vendor when there are several. The vendor can be changed while the box is stopped; extra hosts add to the list in Settings, only for that box, from its next start.
- Unlocking reads every vendor's key. If one fails, the window lists it with the reason: Continue works without it (boxes that use it cannot start), Retry reads the vendors and keys again after you fix the reference. Retry asks for the master password again.
- Unlocking asks for the Bitwarden master password in the app's own field, because the Bitwarden CLI can only prompt on a terminal, and only when a key is not in the macOS Keychain yet (see "Login, unlock and the master password"). The app hands it to `bw unlock` once and does not keep it. The Bitwarden CLI must already be logged in (in the app's setup list, with `bw login`, or with the API key in the Keychain). A key the gateway refuses when a box starts is removed from the Keychain and the vendor shows up with Retry, which reads it from the vault.
- Firewall service (Settings, Unlocking, Turn on): registers sandcastle's firewall part with macOS, which asks you to allow it in System Settings, General, Login Items & Extensions. macOS then runs it as root (`Contents/MacOS/sandcastle firewall-service`, log in `/var/log/sandcastle-firewall.log`), and unlocking and `up` need no admin prompt. Only admin users of the Mac can talk to it, and it takes only a box's addresses and ports, never firewall rules: it writes the rules itself, the same ones as before, so it can confine a box and nothing else. It also adds a missing line to `/etc/pf.conf` and links `/usr/local/bin/sandcastle`. Turn off removes it. Needs a signed release of the app.
- Without the service, `sudo` asks through Touch ID if you enabled it, otherwise through a macOS password dialog.
- The first unlock also links `/usr/local/bin/sandcastle` to the command-line tool inside the app, under the same prompt, so `sandcastle` works in Terminal after a `.dmg` install. It leaves a `sandcastle` from somewhere else (such as the Homebrew formula) alone, and fixes the link when the app has moved.
- The chat opens in your default browser, as with the CLI.
- `packaging/bundle.sh` needs the Tauri bundler: `cargo install tauri-cli --version "^2" --locked` (the release workflow downloads the prebuilt binary instead). A local build is signed only when `APPLE_SIGNING_IDENTITY` is set (see `packaging/RELEASE.md`); otherwise open it with right-click > Open.
- Planned install of the app, once signed releases exist: `brew install --cask cburkhal/tap/sandcastle` (template in `packaging/homebrew/`).

### Claude Code boxes (your Claude subscription)

A box can run Claude Code instead of OpenCode, with your Claude Pro or Max subscription. You talk to it from the Claude app or claude.ai/code through Remote Control; there is no chat page on the Mac. Sessions run in Claude Code's auto mode: it approves lower-risk actions itself and blocks the rest; bypass mode is off.

```
sandcastle up --agent claude-code          # first start builds its image (a few minutes)
sandcastle claude-login                    # in another terminal, once per box
sandcastle claude                          # optional: Claude Code on this terminal, in the box
```

In the app: `+`, then "Claude (subscription)". The box shows "Log in to Claude"; the button opens a Terminal window with the login, and the box pane shows the steps and which one you are at:

1. Sign in with your subscription (open the link, paste the code back).
2. Remote Control starts once: answer `y` to trust the folder and `y` to enable it.
3. When it shows its link, press Ctrl-C. The box then starts Remote Control by itself; close the window.

"Open in Claude app" opens the box's session; it is listed under the folder name.

What is different from an OpenCode box:

- The login stays in the box's home volume, so it is not needed again after a restart. It is gone after delete or `reset`. It is a full login: if it leaked, someone could use your subscription until you revoke it in your Claude account settings. Keep two-step login on your Claude account: whoever controls the account can drive the box.
- The box may also reach `api.anthropic.com` and `platform.claude.com`. Your claude.ai connectors (`mcp-proxy.anthropic.com`) stay blocked.
- A box keeps its agent. To switch, delete the box and start it again.
- Claude Code is pinned and updates only with sandcastle.

### Getting the agent's work

The agent never writes to your repo. It works on its own clone inside the box, made from your repo's committed history; untracked files such as `.env` stay on your Mac. While the box is running, from another terminal in the repo:

```
sandcastle fetch                      # the agent's branches appear as sandcastle/<branch>
git log -p HEAD..sandcastle/<branch>  # review
git merge sandcastle/<branch>         # take the changes
```

`fetch` checks nothing out and merges nothing. Review before you merge: treat the commits like a pull request from a stranger. Work the agent has not committed stays in the box. New commits of yours reach the box at the next `up`, or when the agent runs `git fetch origin`.

`up` refuses a repo whose `.git/config` contains a token in a remote URL, because the box can read that file.

### Hosts for one box

Every box may reach the hosts in `[egress] allow`. A box can get more, only for itself, from its next start:

```
sandcastle hosts                      # both lists
sandcastle hosts add pypi.org files.pythonhosted.org
sandcastle hosts remove pypi.org
sandcastle hosts add api.example.org:8843   # a port other than 443
```

Each added host is a way out for data from that box. An entry without a port means 443; `host:port` allows that one port (v0.4.2), here and in `[egress] allow`. The box reaches every entry through the relay as an opaque tunnel, so the service must speak HTTPS (or another protocol over TLS) for the traffic to be encrypted; plain `http://` is not proxied.

Hosts on your own network, such as a Raspberry Pi on your LAN or tailnet, need the private list. Every other entry must resolve to a public address, so a box cannot reach your network through a name. Entries on the private list may resolve to LAN or Tailscale addresses (never to the Mac itself):

```
sandcastle hosts add --private pi.<tailnet>.ts.net:8443   # this box
```

For every box, add them in Settings under "Hosts on your own network", or as `private = [...]` under `[egress]` in the config. The agent can then reach those devices and send data to them.

### Letting the agent push

The agent can also run `git push origin <branch>` in the box. The box has no credentials and pushes nothing itself: the request goes to your Mac, which fetches the branch and pushes it with your own Git setup, always as `sandcastle/<branch>` on your remote. The agent cannot touch `main` or any other branch, and cannot delete.

What a push leads to is set per box, on your Mac:

```
sandcastle push-mode            # show it
sandcastle push-mode ask        # default: every push waits for you
sandcastle push-mode always     # published at once; CI changes and rewrites still wait for you
sandcastle push-mode all        # everything published at once, nothing held back
sandcastle push-mode off        # refused; you use `sandcastle fetch`
```

With `ask`, look at what waits and decide:

```
sandcastle push                       # what the agent asked to publish
sandcastle push <branch> --review     # commits and a diffstat, nothing is published
sandcastle push <branch>              # publish it
sandcastle push <branch> --deny       # drop the request
```

The app has the same in a box's detail pane. `sandcastle push <branch>` also works without a request from the agent.

Be careful with `always`: once a branch is on your remote, CI that runs on pushes runs the agent's code with the secrets its workflows have. Pushes that change CI configuration (`.github`, `.gitlab-ci.yml` and similar) still wait for you, but sandcastle cannot tell what your existing workflows execute. Without merging (below), no pull request is opened for you; the output of a push usually has the link.

`sandcastle/<branch>` belongs to the box: when the agent rebases, the next push replaces it, but only if nobody else pushed to it since (`--force-with-lease`). The review says how many published commits a rewrite drops, and `always` waits for you on every rewrite. In the box, `sandcastle-fetch` makes your Mac fetch your remote (read-only, at most every 30 seconds); the agent sees it as `upstream/<branch>`. A failed push tells the agent Git's error, without credentials.

### Merging the agent's work

With `always`, the least manual way is to let GitHub merge:

```
sandcastle merge checks   # pull request, merged by GitHub once the required checks pass
sandcastle merge always   # pull request, merged at once
sandcastle merge off      # default: the branch stays as sandcastle/<branch>
```

After each publish your Mac opens a pull request from `sandcastle/<branch>` to the default branch (or reuses the open one). It needs the GitHub CLI logged in on your Mac (`brew install gh`, `gh auth login`). With `checks` it turns on GitHub's auto-merge; that needs "Allow auto-merge" in the repository's settings and required status checks on the default branch, which private repositories on GitHub Free cannot have. Without them the pull request waits for you. With `always` it merges at once, checks or not, also on GitHub Free. Setting a mode tells you whether it can work for each repository. Either way the agent's code reaches your default branch without your review. The app has these under "After publishing", listed from safest to least safe.

A box does not need a Git repository. In a folder that is not inside one, `up` starts a box with an empty workspace; nothing from the folder is in it. The agent can create a repository there or clone a public one. To get its commits out, run `git init` in the folder on your Mac, then `sandcastle fetch`.

A folder that holds repositories one level down, for example `code/lowtide` with `seashells-stack` and `seashells-test` in it, gets all of them in one box: the agent sees `seashells-stack/` and `seashells-test/`, each its own clone. `sandcastle fetch` brings the commits into each of them. Push requests name the repository (`seashells-test: fix-login`); publish with `sandcastle push fix-login --repo seashells-test`, or run `sandcastle push fix-login` inside that repository. Deeper repositories, hidden folders and links are not included.

While a box runs, hosts it tried to reach but was refused are printed once in the `up` terminal. The full relay log is `~/Library/Application Support/sandcastle/boxes/<box>/relay.log`.

`up --no-firewall` starts without root and without firewall rules. The box can then reach other services on your Mac; use it for testing only.

What exists on the Mac afterwards: the config file, state under `~/Library/Application Support/sandcastle/`, the image `sandcastle-opencode:<version>`, and per repo one network and two volumes named after the box. `reset` removes the per-repo parts.

## End-to-end check

```
e2e/run.sh              # no root, no prompts
e2e/run.sh --firewall   # also checks the pf rules; asks for sudo once
```

It builds the checkout with `cargo`. Without Rust it checks the CLI of the installed app (`/Applications/sandcastle.app`), or any binary given as `SANDCASTLE_BIN=/path/to/sandcastle e2e/run.sh`; the script still needs this checkout for its fake gateway.

It builds the binary, starts a box for a throwaway repo and checks from outside what the design promises: the UI login and its Host and Origin checks, the hardened box, the clone without untracked files, the egress allowlist, the key swap in the LLM relay, `fetch` and push, a plain folder and a folder of repositories, and that stop and `reset` leave nothing behind. It runs with its own home folder, a local fake gateway and a key from an environment variable, so your config, boxes and vault are not touched. It needs the box image (`sandcastle init`) and internet access for the npm check. Run it after every update of `container` or OpenCode.

## Running the spike

The spike checks the assumptions the design rests on. See [spike/NOTES.md](spike/NOTES.md) for what each script tests, how to run it and the results so far.

Extra requirement for the spike only: `brew install tinyproxy` (items 3 and 6). Remove it afterwards with `brew uninstall tinyproxy`.

Item 9 loads pf rules with `sudo` into the anchor `com.apple/sandcastle-spike` and removes them on exit. It does not edit `/etc/pf.conf`.
