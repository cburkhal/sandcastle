//! Host firewall: pf rules that keep a box away from everything on this Mac
//! except the relay, and keep the LAN away from the box (CLAUDE.md 2.6).
//!
//! Why it is needed: an "internal" network isolates the box from the internet
//! and the LAN, but not from the Mac. Without rules the box reaches any host
//! service that listens on all addresses, and because the Mac forwards IP, a
//! LAN device with a route could reach the box (spike items 1, 4 and 9).
//!
//! Root is needed to add an anchor line to `/etc/pf.conf` once, and to load
//! the rules of each box. Two ways to get it:
//!
//! - The firewall service (v0.4.2): `sandcastle firewall-service`, run as
//!   root by launchd once the app registered it and the owner allowed it in
//!   System Settings. A session connects to its socket and needs no prompt.
//!   Only admin users can connect (the socket's folder is root:admin), and
//!   the service takes a box's addresses and ports, never rule text: it writes
//!   the rules itself, so a client can only confine a bridge interface.
//! - `sudo` once per session (one `up`, or one run of the app), when the
//!   service is not there. A small root helper is started during the secrets
//!   phase, so the password prompt comes first.
//!
//! Either way the same helper script loads and removes the rules of each box
//! when it is told to, and removes all of them when its input closes, which
//! also happens if sandcastle crashes.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

pub const PF_CONF: &str = "/etc/pf.conf";
const ANCHOR_LINE: &str = r#"anchor "sandcastle/*""#;

/// Whether `/etc/pf.conf` has sandcastle's anchor line. Needs no root.
pub fn anchor_configured() -> Result<bool> {
    let text = std::fs::read_to_string(PF_CONF).with_context(|| format!("could not read {PF_CONF}"))?;
    Ok(has_anchor_line(&text))
}

fn has_anchor_line(pf_conf: &str) -> bool {
    pf_conf.lines().any(|line| line.trim() == ANCHOR_LINE)
}

/// `sudo` with its options, ready for the program and its arguments.
/// `askpass`: ask through that program (`sudo -A`) instead of the terminal.
/// Options must come before the program: after it they are its arguments.
fn sudo(reason: &str, why: &str, askpass: Option<&std::path::Path>) -> Command {
    println!("\n>> macOS login password or Touch ID (sudo, admin rights on this Mac)");
    println!("   Needed to: {reason}");
    println!("   Why: {why}");
    println!("   (No prompt appears if sudo was used in this terminal a moment ago.)");
    let mut command = Command::new("sudo");
    command.args(["-p", "   macOS password for %u: "]);
    if let Some(program) = askpass {
        command.arg("-A").env("SUDO_ASKPASS", program);
    }
    command
}

/// Add the anchor line to `/etc/pf.conf` and load it. Keeps a backup and
/// restores it if pf rejects the new file.
pub fn install_anchor() -> Result<()> {
    if anchor_configured()? {
        return Ok(());
    }
    let status = sudo(
        &format!("add one line to {PF_CONF} and reload it (backup: {PF_CONF}.sandcastle-backup)"),
        "the line gives sandcastle a place for per-box rules; it allows or blocks nothing by itself",
        None,
    )
    .args(["/bin/sh", "-c", &anchor_script()])
    .status()?;
    if !status.success() {
        bail!("could not add the anchor line to {PF_CONF}");
    }
    println!("Added `{ANCHOR_LINE}` to {PF_CONF}.");
    Ok(())
}

/// The root script that adds the anchor line. The file is checked with
/// `pfctl -n` before it replaces the live rules; on failure the backup is
/// restored. Prints nothing on stdout (the helper's channel).
fn anchor_script() -> String {
    format!(
        r#"set -e
cp {PF_CONF} {PF_CONF}.sandcastle-backup
printf '\n# sandcastle: rules for each running box are loaded below this anchor.\n%s\n' '{ANCHOR_LINE}' >> {PF_CONF}
if ! pfctl -nf {PF_CONF} 2>/dev/null; then
  cp {PF_CONF}.sandcastle-backup {PF_CONF}
  echo "pf rejected the new {PF_CONF}; the old file was restored" >&2
  exit 1
fi
pfctl -f {PF_CONF} >/dev/null 2>&1"#
    )
}

/// Where the `sandcastle` command is linked for Terminal: on macOS's default
/// `PATH` (`/etc/paths`), outside Homebrew's own folder.
pub const CLI_LINK: &str = "/usr/local/bin/sandcastle";

/// Whether [`CLI_LINK`] should point at `cli`: nothing is there, or a link
/// into another copy of the app (moved, or an older install). A file or a
/// link that is not sandcastle's own is left alone.
pub fn cli_link_needed(cli: &Path) -> bool {
    cli_link_needed_at(Path::new(CLI_LINK), cli)
}

fn cli_link_needed_at(link: &Path, cli: &Path) -> bool {
    match fs::read_link(link) {
        Ok(target) => target != cli && target.to_string_lossy().ends_with(".app/Contents/MacOS/sandcastle"),
        Err(_) => fs::symlink_metadata(link).is_err(),
    }
}

/// The root script that links [`CLI_LINK`] to `cli`. Checks again as root,
/// with the same rule as [`cli_link_needed`], and never fails the helper:
/// the link is a convenience. Prints nothing on stdout (the helper's channel).
fn cli_link_script(cli: &Path) -> String {
    cli_link_script_at(Path::new(CLI_LINK), cli)
}

fn cli_link_script_at(link: &Path, cli: &Path) -> String {
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"));
    let folder = link.parent().unwrap_or(Path::new("/"));
    format!(
        r#"(
link={link}
if {{ [ ! -e "$link" ] && [ ! -L "$link" ]; }} || {{ [ -L "$link" ] && case "$(readlink "$link")" in *.app/Contents/MacOS/sandcastle) true;; *) false;; esac; }}; then
  mkdir -p {folder} && ln -sfn {cli} "$link"
fi
) >/dev/null 2>&1 || true"#,
        link = quote(link),
        folder = quote(folder),
        cli = quote(cli)
    )
}

/// The rules for one box, by bridge interface so that IPv6 is covered too.
/// Verified in spike item 9.
/// `agent_port`: the agent's web UI in the box, if it has one.
pub fn rules(interface: &str, subnet: &str, gateway: IpAddr, relay_ports: &[u16], agent_port: Option<u16>) -> Vec<String> {
    let ports: Vec<String> = relay_ports.iter().map(u16::to_string).collect();
    let mut rules = vec![
        // The box may talk to the relay, and to nothing else on this Mac.
        format!("pass in quick on {interface} inet proto tcp from {subnet} to {gateway} port {{ {} }}", ports.join(", ")),
    ];
    if let Some(agent_port) = agent_port {
        // Only the Mac itself may talk to the agent; forwarded LAN traffic may not.
        rules.push(format!("pass out quick on {interface} inet proto tcp from {gateway} to {subnet} port {agent_port} keep state"));
    }
    rules.push(format!("block return in quick on {interface} all"));
    rules.push(format!("block return out quick on {interface} all"));
    rules
}

/// What confines one box: its bridge, its network and the ports it may use.
pub struct Confinement {
    pub interface: String,
    pub subnet: String,
    pub gateway: IpAddr,
    pub relay_ports: Vec<u16>,
    /// The agent's web UI in the box, if it has one.
    pub agent_port: Option<u16>,
}

impl Confinement {
    pub fn rules(&self) -> Vec<String> {
        rules(&self.interface, &self.subnet, self.gateway, &self.relay_ports, self.agent_port)
    }

    /// The firewall service's `load` request.
    fn request(&self, box_name: &str) -> String {
        let ports: Vec<String> = self.relay_ports.iter().map(u16::to_string).collect();
        let agent = self.agent_port.map(|port| port.to_string()).unwrap_or_else(|| "-".into());
        format!("load {box_name} {} {} {} {} {agent}", self.interface, self.subnet, self.gateway, ports.join(","))
    }
}

/// Name of the host interface that carries `gateway`, from `ifconfig` output.
pub fn interface_for(gateway: IpAddr) -> Result<String> {
    let output = Command::new("ifconfig").output().context("could not run ifconfig")?;
    parse_interface(&String::from_utf8_lossy(&output.stdout), gateway)
        .ok_or_else(|| anyhow!("no network interface on this Mac has the address {gateway}"))
}

fn parse_interface(ifconfig: &str, gateway: IpAddr) -> Option<String> {
    let wanted = gateway.to_string();
    let mut current = None;
    for line in ifconfig.lines() {
        if !line.starts_with(char::is_whitespace) {
            current = line.split(':').next();
        } else {
            let mut words = line.split_whitespace();
            if words.next() == Some("inet") && words.next() == Some(wanted.as_str()) {
                return current.map(str::to_string);
            }
        }
    }
    None
}

/// The firewall for a session, any number of boxes: a connection to the
/// firewall service, or a root helper started through `sudo`. See the module
/// documentation.
pub struct Firewall {
    /// The helper started through `sudo`; `None` for the service.
    child: Option<Child>,
    input: Option<Box<dyn Write + Send>>,
    output: BufReader<Box<dyn Read + Send>>,
    /// The connection to the service, which takes a box's addresses instead
    /// of rules; `None` for the helper.
    service: Option<UnixStream>,
}

/// Runs as root. Line protocol on stdin:
/// - `load <box> <interface> <count>` followed by that many rules; answers `loaded` or `failed`,
/// - `unload <box>`; answers `unloaded`,
/// - `blocked`; answers the boxes left blocked by an earlier helper, then `end`.
///
/// It answers `ready` first. Signals are ignored so that Ctrl-C in the
/// terminal cannot kill it before the cleanup. Box and interface names are
/// checked here too, because they become part of pf anchor names and rules.
///
/// Fail closed: when stdin closes while a box still has rules (sandcastle
/// crashed, or a box could not be stopped), the box may still be running. Its
/// rules are then replaced by "block everything on its interface", pf stays
/// enabled, and the box name and the pf token are written to `$1` (a
/// root-only directory) so that a later helper can clean up: `unload` or a
/// new `load` for that box removes its entry, and once no entry is left the
/// kept tokens are released.
const HELPER: &str = r#"trap '' INT TERM HUP
blocked="$1/sandcastle-pf-blocked"
tokens="$1/sandcastle-pf-tokens"
# $2, if given, adds the anchor line to /etc/pf.conf first: one prompt for both.
if [ -n "$2" ] && ! sh -c "$2" >/dev/null 2>&1 </dev/null; then echo anchor-failed; exit 0; fi
if pfctl -sr 2>/dev/null </dev/null | grep -q '^anchor "sandcastle/\*"'; then echo ready; else echo no-anchor; exit 0; fi
token=$(pfctl -E 2>&1 </dev/null | awk '/Token/{print $NF}')
boxes=""
valid() { case "$1" in ''|*[!a-z0-9-]*) return 1;; esac; return 0; }
forget() {
  [ -f "$blocked" ] || return 0
  grep -vx "$1" "$blocked" >"$blocked.new"; mv "$blocked.new" "$blocked"
  [ -s "$blocked" ] && return 0
  rm -f "$blocked"
  [ -f "$tokens" ] || return 0
  while IFS= read -r old; do pfctl -X "$old" >/dev/null 2>&1 </dev/null; done <"$tokens"
  rm -f "$tokens"
}
while IFS=' ' read -r command box interface count; do
  case "$command" in
    load)
      rules=""; i=0
      while [ "$i" -lt "${count:-0}" ]; do IFS= read -r rule || break; rules="$rules$rule
"; i=$((i+1)); done
      if valid "$box" && valid "$interface" && printf '%s' "$rules" | pfctl -a "sandcastle/$box" -f - 2>/dev/null; then
        boxes="$boxes $box:$interface"; forget "$box"; echo loaded
      else echo failed; fi;;
    unload)
      if valid "$box"; then
        pfctl -a "sandcastle/$box" -F all >/dev/null 2>&1 </dev/null
        kept=""; for entry in $boxes; do [ "${entry%%:*}" = "$box" ] || kept="$kept $entry"; done; boxes="$kept"
        forget "$box"
      fi
      echo unloaded;;
    blocked)
      [ -f "$blocked" ] && cat "$blocked"
      echo end;;
  esac
done
left=""
for entry in $boxes; do
  box="${entry%%:*}"; interface="${entry#*:}"
  printf 'block return in quick on %s all\nblock return out quick on %s all\n' "$interface" "$interface" \
    | pfctl -a "sandcastle/$box" -f - 2>/dev/null
  echo "$box" >>"$blocked"; left=yes
done
if [ -n "$left" ]; then [ -n "$token" ] && echo "$token" >>"$tokens"
elif [ -n "$token" ]; then pfctl -X "$token" >/dev/null 2>&1 </dev/null; fi
exit 0"#;

/// Where the helper keeps what must survive it. Root-only, cleared at boot,
/// like pf's own state.
const HELPER_STATE_DIR: &str = "/var/run";

/// How `sudo` asks for the password.
pub enum Prompt<'a> {
    /// On the terminal sandcastle runs in.
    Terminal,
    /// For apps without a terminal: Touch ID if it is set up for sudo,
    /// otherwise this program asks (`sudo -A`).
    Askpass(&'a std::path::Path),
}

/// What became of one attempt to start the helper through `sudo`.
enum Started {
    Ready(Firewall),
    /// The helper ran as root and found pf without sandcastle's anchor.
    NoAnchor,
    /// The helper could not add the anchor line to /etc/pf.conf.
    AnchorFailed,
    /// `sudo` did not run the helper: no or wrong authentication.
    Refused,
}

impl Firewall {
    /// Start the helper. This is where the sudo prompt appears. With
    /// `add_anchor` the helper first adds sandcastle's line to /etc/pf.conf,
    /// and with `link_cli` it links the `sandcastle` command for Terminal
    /// ([`CLI_LINK`]), so neither costs a second prompt.
    pub fn start(prompt: Prompt, add_anchor: bool, link_cli: Option<&Path>) -> Result<Self> {
        let mut once = Vec::new();
        if add_anchor {
            once.push(format!("add one line to {PF_CONF}"));
        }
        if link_cli.is_some() {
            once.push(format!("link the sandcastle command to {CLI_LINK}"));
        }
        let reason = if once.is_empty() {
            "load firewall (pf) rules for each box, and remove them when it stops".to_string()
        } else {
            format!("{} (once), then load firewall (pf) rules for each box and remove them when it stops", once.join(" and "))
        };
        let mut scripts = Vec::new();
        if add_anchor {
            scripts.push(anchor_script());
        }
        if let Some(cli) = link_cli {
            scripts.push(cli_link_script(cli));
        }
        let script = scripts.join("\n");
        let command = |askpass| {
            let mut command = sudo(
                &reason,
                "a box may reach only sandcastle's relay on this Mac, and only this Mac may reach the box",
                askpass,
            );
            command.args(["/bin/sh", "-c", HELPER, "sandcastle-firewall", HELPER_STATE_DIR, &script]);
            command
        };
        let started = match prompt {
            Prompt::Terminal => Self::spawn(command(None))?,
            Prompt::Askpass(program) => {
                // `sudo -A` goes straight to the askpass program and never
                // offers Touch ID (checked on macOS 27, 2026-11-13). Plain
                // `sudo` offers it even without a terminal, and fails at once
                // when Touch ID is not set up for sudo or is cancelled. So:
                // Touch ID first, the password dialog second.
                let mut plain = command(None);
                plain.stderr(Stdio::null());
                match Self::spawn(plain)? {
                    Started::Refused => Self::spawn(command(Some(program)))?,
                    other => other,
                }
            }
        };
        match started {
            Started::Ready(firewall) => Ok(firewall),
            Started::NoAnchor => bail!(
                "pf does not have sandcastle's anchor loaded. Run `sandcastle init` (a macOS update may have reset {PF_CONF})"
            ),
            Started::AnchorFailed => bail!(
                "could not add sandcastle's line to {PF_CONF}: pf rejected it, and the old file was restored ({PF_CONF}.sandcastle-backup)"
            ),
            Started::Refused => bail!("sudo did not start the firewall helper (wrong password, cancelled, or no admin rights?)"),
        }
    }

    /// Connect to the firewall service. `None` when it is not installed or
    /// this user may not use it (not an admin): then `sudo` is the way.
    pub fn connect_service() -> Option<Result<Self>> {
        let stream = UnixStream::connect(SERVICE_SOCKET).ok()?;
        Some(Self::from_service(stream))
    }

    fn from_service(stream: UnixStream) -> Result<Self> {
        // The service adds the anchor line before it answers; that is quick.
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let input: Box<dyn Write + Send> = Box::new(stream.try_clone()?);
        let mut output = BufReader::new(Box::new(stream.try_clone()?) as Box<dyn Read + Send>);
        let mut line = String::new();
        output.read_line(&mut line).context("the firewall service did not answer")?;
        if line.trim() != SERVICE_PROTOCOL {
            bail!(
                "the firewall service answered \"{}\" instead of \"{SERVICE_PROTOCOL}\". \
                 It may be from another version of sandcastle: turn it off and on in the app's settings, or restart the Mac",
                line.trim()
            );
        }
        line.clear();
        output.read_line(&mut line).context("the firewall service did not answer")?;
        match line.trim() {
            "ready" => {}
            "no-anchor" | "anchor-failed" => bail!(
                "the firewall service could not add sandcastle's line to {PF_CONF}: pf rejected it, \
                 and the old file was restored ({PF_CONF}.sandcastle-backup)"
            ),
            other => bail!("the firewall service is not ready: {other}"),
        }
        stream.set_read_timeout(None)?;
        Ok(Firewall { child: None, input: Some(input), output, service: Some(stream) })
    }

    fn spawn(mut command: Command) -> Result<Started> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("could not start sudo")?;
        let input: Option<Box<dyn Write + Send>> = child.stdin.take().map(|stdin| Box::new(stdin) as Box<dyn Write + Send>);
        let mut output = BufReader::new(Box::new(child.stdout.take().expect("stdout was piped")) as Box<dyn Read + Send>);
        let mut line = String::new();
        output.read_line(&mut line)?;
        match line.trim() {
            "ready" => Ok(Started::Ready(Firewall { child: Some(child), input, output, service: None })),
            other => {
                let no_anchor = other == "no-anchor";
                let anchor_failed = other == "anchor-failed";
                drop(input);
                let _ = child.wait();
                Ok(if no_anchor {
                    Started::NoAnchor
                } else if anchor_failed {
                    Started::AnchorFailed
                } else {
                    Started::Refused
                })
            }
        }
    }

    fn command(&mut self, lines: &[String]) -> Result<String> {
        let input = self.input.as_mut().ok_or_else(|| anyhow!("the firewall helper is gone"))?;
        for line in lines {
            writeln!(input, "{line}")?;
        }
        input.flush()?;
        let mut answer = String::new();
        self.output.read_line(&mut answer)?;
        Ok(answer.trim().to_string())
    }

    /// Load the rules for a box. Until this returns, the box is not confined.
    /// The helper blocks the box's bridge if sandcastle goes away without
    /// unloading.
    pub fn load(&mut self, box_name: &str, confinement: &Confinement) -> Result<()> {
        if self.service.is_some() {
            if self.command(&[confinement.request(box_name)])? != "loaded" {
                bail!("the firewall service refused or could not load the rules for box {box_name}");
            }
            return Ok(());
        }
        self.load_rules(box_name, &confinement.interface, &confinement.rules())
    }

    /// The helper's `load`: the rules as text.
    fn load_rules(&mut self, box_name: &str, interface: &str, rules: &[String]) -> Result<()> {
        let mut lines = vec![format!("load {box_name} {interface} {}", rules.len())];
        lines.extend(rules.iter().cloned());
        if self.command(&lines)? != "loaded" {
            bail!("pf rejected the firewall rules for box {box_name}");
        }
        Ok(())
    }

    /// Boxes an earlier helper left blocked because sandcastle went away
    /// while they had rules.
    pub fn blocked(&mut self) -> Result<Vec<String>> {
        let mut names = vec![self.command(&["blocked".to_string()])?];
        while names.last().is_some_and(|line| line != "end") {
            let mut line = String::new();
            if self.output.read_line(&mut line)? == 0 {
                bail!("the firewall helper is gone");
            }
            names.push(line.trim().to_string());
        }
        names.pop();
        Ok(names)
    }

    /// Remove the rules of a box that has stopped. Never call this for a box
    /// that may still be running.
    pub fn unload(&mut self, box_name: &str) -> Result<()> {
        if self.command(&[format!("unload {box_name}")])? != "unloaded" {
            bail!("the firewall helper did not remove the rules for box {box_name}");
        }
        Ok(())
    }
}

impl Drop for Firewall {
    /// Closing the helper's input ends it. Boxes that still have rules are
    /// blocked completely (see [`HELPER`]); wait for that.
    fn drop(&mut self) {
        self.input.take();
        match &mut self.child {
            Some(child) => {
                let _ = child.wait();
            }
            // The service's helper does the same once the connection closes.
            // The stream has several handles, so close it for writing
            // explicitly, then wait until the service closes its side.
            None => {
                if let Some(stream) = &self.service {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                let mut rest = String::new();
                let _ = self.output.read_to_string(&mut rest);
            }
        }
    }
}

// --- The firewall service ---------------------------------------------------

/// The service's socket. Its folder is root:admin and 0750, the socket
/// root:admin and 0660: only admin users can connect, enforced by the kernel.
/// Admins could get root through `sudo` anyway; the service saves them the
/// prompt and offers less than root (see [`parse_request`]).
pub const SERVICE_SOCKET: &str = "/var/run/sandcastle/firewall.sock";
/// The service's first line on every connection.
const SERVICE_PROTOCOL: &str = "sandcastle-firewall 1";
/// The `admin` group on macOS.
const ADMIN_GID: u32 = 80;

/// A request to the service, checked.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    /// The box name, its bridge interface and the rules the service wrote.
    Load { box_name: String, interface: String, gateway: Ipv4Addr, rules: Vec<String> },
    Unload(String),
    Blocked,
}

fn valid_box(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_bridge(name: &str) -> bool {
    name.strip_prefix("bridge").is_some_and(|number| !number.is_empty() && number.len() <= 4 && number.bytes().all(|b| b.is_ascii_digit()))
}

fn port(word: &str) -> Option<u16> {
    word.parse::<u16>().ok().filter(|port| *port != 0)
}

/// Check a client's line and, for `load`, write the rules. The rules come
/// only from [`rules`]: the client chooses a bridge, a private IPv4 network
/// on it with its gateway, up to four relay ports and the agent's port; it
/// cannot pass, redirect or open anything else.
fn parse_request(line: &str) -> Result<Request> {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        ["load", box_name, interface, subnet, gateway, ports, agent] => {
            if !valid_box(box_name) {
                bail!("bad box name");
            }
            if !valid_bridge(interface) {
                bail!("not a bridge interface");
            }
            let (network, prefix) = subnet.split_once('/').ok_or_else(|| anyhow!("bad subnet"))?;
            let network: Ipv4Addr = network.parse()?;
            let prefix: u32 = prefix.parse()?;
            if !(16..=30).contains(&prefix) || !network.is_private() {
                bail!("the subnet must be a private IPv4 network from /16 to /30");
            }
            let mask = u32::MAX << (32 - prefix);
            if u32::from(network) & !mask != 0 {
                bail!("the subnet is not a network address");
            }
            let gateway: Ipv4Addr = gateway.parse()?;
            let host = u32::from(gateway) & !mask;
            if u32::from(gateway) & mask != u32::from(network) || host == 0 || host == !mask {
                bail!("the gateway is not an address in the subnet");
            }
            let ports: Vec<u16> = ports.split(',').map(port).collect::<Option<_>>().ok_or_else(|| anyhow!("bad port"))?;
            if ports.is_empty() || ports.len() > 4 {
                bail!("one to four relay ports");
            }
            let agent = match *agent {
                "-" => None,
                agent => Some(port(agent).ok_or_else(|| anyhow!("bad agent port"))?),
            };
            let rules = rules(interface, &format!("{network}/{prefix}"), IpAddr::V4(gateway), &ports, agent);
            Ok(Request::Load { box_name: box_name.to_string(), interface: interface.to_string(), gateway, rules })
        }
        ["unload", box_name] if valid_box(box_name) => Ok(Request::Unload(box_name.to_string())),
        ["blocked"] => Ok(Request::Blocked),
        _ => bail!("unknown request"),
    }
}

/// Serve one connection: start a helper for it, then translate the client's
/// requests. When the client goes away, the helper's input closes and it
/// cleans up or fails closed, as with `sudo`. `on_interface` checks that the
/// gateway is on the interface, so only a box's own bridge can be confined.
fn serve_connection(
    client_in: impl Read,
    mut client_out: impl Write,
    mut helper: Command,
    on_interface: &dyn Fn(Ipv4Addr, &str) -> bool,
) -> Result<()> {
    let mut child = helper.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().context("could not start the helper")?;
    let mut to_helper = child.stdin.take().expect("stdin was piped");
    let mut from_helper = BufReader::new(child.stdout.take().expect("stdout was piped"));
    let read = |from: &mut BufReader<std::process::ChildStdout>| -> Result<String> {
        let mut line = String::new();
        if from.read_line(&mut line)? == 0 {
            bail!("the helper is gone");
        }
        Ok(line.trim().to_string())
    };
    writeln!(client_out, "{SERVICE_PROTOCOL}")?;
    let status = read(&mut from_helper)?;
    writeln!(client_out, "{status}")?;
    client_out.flush()?;
    if status == "ready" {
        for line in BufReader::new(client_in).lines() {
            let Ok(line) = line else { break };
            let answer = match parse_request(&line) {
                Ok(Request::Load { box_name, interface, gateway, rules }) if on_interface(gateway, &interface) => {
                    writeln!(to_helper, "load {box_name} {interface} {}", rules.len())?;
                    for rule in &rules {
                        writeln!(to_helper, "{rule}")?;
                    }
                    to_helper.flush()?;
                    vec![read(&mut from_helper)?]
                }
                Ok(Request::Unload(box_name)) => {
                    writeln!(to_helper, "unload {box_name}")?;
                    to_helper.flush()?;
                    vec![read(&mut from_helper)?]
                }
                Ok(Request::Blocked) => {
                    writeln!(to_helper, "blocked")?;
                    to_helper.flush()?;
                    let mut lines = vec![read(&mut from_helper)?];
                    while lines.last().is_some_and(|line| line != "end") {
                        lines.push(read(&mut from_helper)?);
                    }
                    lines
                }
                // A refused `load` answers like one pf rejected; the client
                // reports it and does not start the box.
                Ok(Request::Load { .. }) | Err(_) => vec!["failed".to_string()],
            };
            for line in answer {
                writeln!(client_out, "{line}")?;
            }
            client_out.flush()?;
        }
    }
    drop(to_helper);
    child.wait()?;
    Ok(())
}

/// The helper as the service starts it, as root: a missing anchor line is
/// added first, and the `sandcastle` command linked to this very program.
fn service_helper() -> Command {
    let mut scripts = Vec::new();
    if !anchor_configured().unwrap_or(false) {
        scripts.push(anchor_script());
    }
    if let Ok(exe) = std::env::current_exe() {
        if cli_link_needed(&exe) {
            scripts.push(cli_link_script(&exe));
        }
    }
    let mut command = Command::new("/bin/sh");
    command.args(["-c", HELPER, "sandcastle-firewall", HELPER_STATE_DIR, &scripts.join("\n")]);
    command
}

/// `sandcastle firewall-service`: run as root by launchd, registered by the
/// app (SMAppService). Serves connections until launchd stops it. When the
/// app was updated in place, it exits once no session is connected, so that
/// launchd starts the new program.
pub fn serve_service() -> Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        bail!("the firewall service runs as root, started by launchd; the app turns it on in its settings");
    }
    let socket = Path::new(SERVICE_SOCKET);
    let folder = socket.parent().expect("the socket is in a folder");
    // Permissions before the socket exists, so there is no moment without them.
    fs::create_dir_all(folder)?;
    std::os::unix::fs::chown(folder, Some(0), Some(ADMIN_GID))?;
    fs::set_permissions(folder, std::os::unix::fs::PermissionsExt::from_mode(0o750))?;
    let _ = fs::remove_file(socket);
    let listener = UnixListener::bind(socket).with_context(|| format!("could not listen on {SERVICE_SOCKET}"))?;
    std::os::unix::fs::chown(socket, Some(0), Some(ADMIN_GID))?;
    fs::set_permissions(socket, std::os::unix::fs::PermissionsExt::from_mode(0o660))?;
    eprintln!("sandcastle firewall service: listening on {SERVICE_SOCKET}");

    let program = std::env::current_exe().ok();
    let started = program.as_ref().and_then(|program| fs::metadata(program).ok()).and_then(|meta| meta.modified().ok());
    let replaced = move || {
        let now = program.as_ref().and_then(|program| fs::metadata(program).ok()).and_then(|meta| meta.modified().ok());
        now != started
    };
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("sandcastle firewall service: {error}");
                continue;
            }
        };
        active.fetch_add(1, Ordering::SeqCst);
        let active = Arc::clone(&active);
        let replaced = replaced.clone();
        std::thread::spawn(move || {
            let result = stream.try_clone().map_err(anyhow::Error::from).and_then(|reader| {
                serve_connection(reader, &stream, service_helper(), &|gateway, interface| {
                    interface_for(IpAddr::V4(gateway)).is_ok_and(|found| found == interface)
                })
            });
            if let Err(error) = result {
                eprintln!("sandcastle firewall service: {error:#}");
            }
            if active.fetch_sub(1, Ordering::SeqCst) == 1 && replaced() {
                eprintln!("sandcastle firewall service: the program was replaced; exiting so launchd starts the new one");
                std::process::exit(0);
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_line_is_recognised_exactly() {
        assert!(has_anchor_line("anchor \"com.apple/*\"\n  anchor \"sandcastle/*\"  \n"));
        assert!(!has_anchor_line("anchor \"com.apple/*\"\n# anchor \"sandcastle/*\"\n"));
        assert!(!has_anchor_line(""));
    }

    #[test]
    fn rules_match_the_set_verified_in_the_spike() {
        let rules = rules("bridge100", "192.168.128.0/24", "192.168.128.1".parse().unwrap(), &[4180, 4181], Some(4096));
        assert_eq!(
            rules,
            [
                "pass in quick on bridge100 inet proto tcp from 192.168.128.0/24 to 192.168.128.1 port { 4180, 4181 }",
                "pass out quick on bridge100 inet proto tcp from 192.168.128.1 to 192.168.128.0/24 port 4096 keep state",
                "block return in quick on bridge100 all",
                "block return out quick on bridge100 all",
            ]
        );
        // An agent without a web UI: nothing goes from the Mac into the box.
        let rules = super::rules("bridge100", "192.168.128.0/24", "192.168.128.1".parse().unwrap(), &[4181, 4182], None);
        assert_eq!(rules.len(), 3);
        assert!(!rules.iter().any(|rule| rule.starts_with("pass out")));
    }

    /// A helper with a fake `pfctl` that records its calls in `<dir>/calls`.
    fn fake_helper(dir: &std::path::Path) -> Firewall {
        std::fs::create_dir_all(dir).unwrap();
        let fake = format!(
            "#!/bin/sh\ncase \"$1\" in -sr) echo 'anchor \"sandcastle/*\" all';; -E) echo 'Token : 42';; \
             -a) if [ \"$3\" = -f ]; then echo \"load $2: $(cat | tr '\\n' '|')\" >>{0}; else echo \"flush $2\" >>{0}; fi;; \
             -X) echo \"release $2\" >>{0};; esac\n",
            dir.join("calls").display()
        );
        std::fs::write(dir.join("pfctl"), fake).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(dir.join("pfctl")).status().unwrap().success());
        let mut command = Command::new("/bin/sh");
        command.args(["-c", HELPER, "sandcastle-firewall"]).arg(dir);
        command.env("PATH", format!("{}:/usr/bin:/bin", dir.display()));
        match Firewall::spawn(command).unwrap() {
            Started::Ready(firewall) => firewall,
            _ => panic!("the fake helper did not start"),
        }
    }

    fn calls(dir: &std::path::Path) -> Vec<String> {
        let text = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
        std::fs::remove_file(dir.join("calls")).ok();
        text.lines().map(str::to_string).collect()
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sandcastle-fw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn helper_adds_the_anchor_line_first_and_reports_when_that_fails() {
        let dir = test_dir("anchor");
        drop(fake_helper(&dir)); // writes the fake pfctl
        let spawn = |script: &str| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", HELPER, "sandcastle-firewall"]).arg(&dir).arg(script);
            command.env("PATH", format!("{}:/usr/bin:/bin", dir.display()));
            Firewall::spawn(command).unwrap()
        };
        let added = dir.join("added");
        match spawn(&format!("echo noise; touch {}", added.display())) {
            Started::Ready(firewall) => drop(firewall),
            _ => panic!("the helper should be ready after adding the line"),
        }
        assert!(added.exists(), "the script ran before the helper said ready");
        assert!(matches!(spawn("exit 1"), Started::AnchorFailed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_loads_and_unloads_and_releases_pf_when_nothing_is_left() {
        let dir = test_dir("orderly");
        let mut firewall = fake_helper(&dir);
        firewall.load_rules("sc-a-1", "bridge100", &["rule one".into(), "rule two".into()]).unwrap();
        firewall.load_rules("sc-b-2", "bridge101", &["rule three".into()]).unwrap();
        // Names that could leave the anchor namespace or the rule are refused,
        // and the helper stays in step with the protocol.
        assert!(firewall.load_rules("../evil", "bridge100", &["rule four".into()]).is_err());
        assert!(firewall.load_rules("sc-c-3", "all; pass", &["rule five".into()]).is_err());
        firewall.unload("sc-a-1").unwrap();
        firewall.unload("sc-b-2").unwrap();
        assert!(firewall.blocked().unwrap().is_empty());
        drop(firewall);

        assert_eq!(
            calls(&dir),
            [
                "load sandcastle/sc-a-1: rule one|rule two|",
                "load sandcastle/sc-b-2: rule three|",
                "flush sandcastle/sc-a-1",
                "flush sandcastle/sc-b-2",
                "release 42",
            ]
        );
        assert!(!dir.join("sandcastle-pf-blocked").exists() && !dir.join("sandcastle-pf-tokens").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn helper_fails_closed_and_a_later_helper_cleans_up() {
        let dir = test_dir("crash");
        let mut firewall = fake_helper(&dir);
        firewall.load_rules("sc-a-1", "bridge100", &["rule one".into()]).unwrap();
        firewall.load_rules("sc-b-2", "bridge101", &["rule two".into()]).unwrap();
        firewall.unload("sc-b-2").unwrap();
        // sandcastle goes away while sc-a-1 still has rules.
        drop(firewall);
        assert_eq!(
            calls(&dir),
            [
                "load sandcastle/sc-a-1: rule one|",
                "load sandcastle/sc-b-2: rule two|",
                "flush sandcastle/sc-b-2",
                "load sandcastle/sc-a-1: block return in quick on bridge100 all|block return out quick on bridge100 all|",
                // No "release": pf must stay enabled for the block rules.
            ]
        );

        // The next session sees the blocked box and removes its rules; only
        // then is the kept token released, and its own at the end.
        let mut firewall = fake_helper(&dir);
        assert_eq!(firewall.blocked().unwrap(), ["sc-a-1"]);
        firewall.unload("sc-a-1").unwrap();
        assert!(firewall.blocked().unwrap().is_empty());
        drop(firewall);
        assert_eq!(calls(&dir), ["flush sandcastle/sc-a-1", "release 42", "release 42"]);
        assert!(!dir.join("sandcastle-pf-blocked").exists() && !dir.join("sandcastle-pf-tokens").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_service_writes_the_rules_itself_from_checked_addresses() {
        let request = Confinement {
            interface: "bridge100".into(),
            subnet: "192.168.128.0/24".into(),
            gateway: "192.168.128.1".parse().unwrap(),
            relay_ports: vec![4180, 4181, 4182],
            agent_port: Some(4096),
        };
        let line = request.request("sc-repo-1a2b");
        assert_eq!(line, "load sc-repo-1a2b bridge100 192.168.128.0/24 192.168.128.1 4180,4181,4182 4096");
        match parse_request(&line).unwrap() {
            Request::Load { box_name, interface, rules, .. } => {
                assert_eq!((box_name.as_str(), interface.as_str()), ("sc-repo-1a2b", "bridge100"));
                assert_eq!(rules, request.rules(), "the same rules as the sudo helper gets");
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_request("load b bridge1 10.0.0.0/16 10.0.0.1 4181,4182 -").unwrap(), Request::Load { rules, .. } if rules.len() == 3));
        assert_eq!(parse_request("unload sc-a-1").unwrap(), Request::Unload("sc-a-1".into()));
        assert_eq!(parse_request("blocked").unwrap(), Request::Blocked);

        let refused = [
            // Not a bridge: a client must not be able to block the Mac's own network.
            "load b en0 192.168.128.0/24 192.168.128.1 4180 -",
            "load b lo0 192.168.128.0/24 192.168.128.1 4180 -",
            "load b bridge 192.168.128.0/24 192.168.128.1 4180 -",
            // Names that would leave the anchor or the rule.
            "load ../x bridge100 192.168.128.0/24 192.168.128.1 4180 -",
            "load B bridge100 192.168.128.0/24 192.168.128.1 4180 -",
            // Networks: public, too wide, not a network address, gateway outside or at the edges.
            "load b bridge100 8.8.8.0/24 8.8.8.1 4180 -",
            "load b bridge100 10.0.0.0/8 10.0.0.1 4180 -",
            "load b bridge100 192.168.128.5/24 192.168.128.1 4180 -",
            "load b bridge100 192.168.128.0/24 192.168.129.1 4180 -",
            "load b bridge100 192.168.128.0/24 192.168.128.0 4180 -",
            "load b bridge100 192.168.128.0/24 192.168.128.255 4180 -",
            "load b bridge100 192.168.128.0/24 ::1 4180 -",
            // Ports.
            "load b bridge100 192.168.128.0/24 192.168.128.1 0 -",
            "load b bridge100 192.168.128.0/24 192.168.128.1 1,2,3,4,5 -",
            "load b bridge100 192.168.128.0/24 192.168.128.1 4180 any",
            "load b bridge100 192.168.128.0/24 192.168.128.1 {80} -",
            // Rule text and anything else.
            "load b bridge100 1",
            "pass in all",
            "unload ../x",
            "",
        ];
        for line in refused {
            assert!(parse_request(line).is_err(), "accepted: {line}");
        }
    }

    /// A service connection over a socket pair, with the helper on the fake `pfctl`.
    fn fake_service(dir: &std::path::Path, on_interface: bool) -> (Firewall, std::thread::JoinHandle<()>) {
        drop(fake_helper(dir)); // writes the fake pfctl
        calls(dir); // and forget what that helper did
        let (client, server) = UnixStream::pair().unwrap();
        let mut helper = Command::new("/bin/sh");
        helper.args(["-c", HELPER, "sandcastle-firewall"]).arg(dir);
        helper.env("PATH", format!("{}:/usr/bin:/bin", dir.display()));
        let served = std::thread::spawn(move || {
            let reader = server.try_clone().unwrap();
            serve_connection(reader, &server, helper, &|_, _| on_interface).unwrap();
        });
        (Firewall::from_service(client).unwrap(), served)
    }

    fn confinement(interface: &str) -> Confinement {
        Confinement {
            interface: interface.into(),
            subnet: "192.168.64.0/24".into(),
            gateway: "192.168.64.1".parse().unwrap(),
            relay_ports: vec![4181, 4182],
            agent_port: None,
        }
    }

    #[test]
    fn the_service_loads_unloads_and_fails_closed_like_the_helper() {
        let dir = test_dir("service");
        let (mut firewall, served) = fake_service(&dir, true);
        firewall.load("sc-a-1", &confinement("bridge100")).unwrap();
        firewall.load("sc-b-2", &confinement("bridge101")).unwrap();
        // A refused request is reported and the connection stays usable.
        assert!(firewall.load("../evil", &confinement("bridge102")).is_err());
        assert!(firewall.load("sc-c-3", &confinement("en0")).is_err());
        firewall.unload("sc-b-2").unwrap();
        assert!(firewall.blocked().unwrap().is_empty());
        // sandcastle goes away while sc-a-1 still has rules.
        drop(firewall);
        served.join().unwrap();
        let first = calls(&dir);
        assert_eq!(first[0], format!("load sandcastle/sc-a-1: {}|", confinement("bridge100").rules().join("|")));
        assert_eq!(first[2], "flush sandcastle/sc-b-2");
        assert_eq!(first[3], "load sandcastle/sc-a-1: block return in quick on bridge100 all|block return out quick on bridge100 all|");
        assert_eq!(first.len(), 4, "no release: pf stays on for the block rules");

        // The next connection sees the blocked box and cleans up.
        let (mut firewall, served) = fake_service(&dir, true);
        assert_eq!(firewall.blocked().unwrap(), ["sc-a-1"]);
        firewall.unload("sc-a-1").unwrap();
        drop(firewall);
        served.join().unwrap();
        assert_eq!(calls(&dir), ["flush sandcastle/sc-a-1", "release 42", "release 42"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_service_confines_only_the_bridge_that_has_the_gateway() {
        let dir = test_dir("service-iface");
        let (mut firewall, served) = fake_service(&dir, false);
        assert!(firewall.load("sc-a-1", &confinement("bridge100")).is_err());
        drop(firewall);
        served.join().unwrap();
        assert_eq!(calls(&dir), ["release 42"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn interface_is_found_by_its_address() {
        let ifconfig = "lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384\n\
            \tinet 127.0.0.1 netmask 0xff000000\n\
            en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\
            \tinet 192.168.1.248 netmask 0xffffff00 broadcast 192.168.1.255\n\
            bridge100: flags=8a63<UP,BROADCAST,SMART,RUNNING,ALLMULTI,SIMPLEX,MULTICAST> mtu 1500\n\
            \tinet6 fe80::50f2:65ff:feae:8b64%bridge100 prefixlen 64 scopeid 0x1a\n\
            \tinet 192.168.128.1 netmask 0xffffff00 broadcast 192.168.128.255\n";
        assert_eq!(parse_interface(ifconfig, "192.168.128.1".parse().unwrap()).as_deref(), Some("bridge100"));
        assert_eq!(parse_interface(ifconfig, "192.168.1.248".parse().unwrap()).as_deref(), Some("en0"));
        assert_eq!(parse_interface(ifconfig, "192.168.128.10".parse().unwrap()), None);
    }

    #[test]
    fn the_cli_link_replaces_only_sandcastles_own() {
        let dir = std::env::temp_dir().join(format!("sandcastle-link-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("New Place/sandcastle.app/Contents/MacOS/sandcastle");
        let link = dir.join("bin/sandcastle");
        let run = || {
            let status = std::process::Command::new("/bin/sh").arg("-c").arg(cli_link_script_at(&link, &cli)).status().unwrap();
            assert!(status.success(), "the link script must never fail the helper");
        };
        // Nothing there: linked.
        assert!(cli_link_needed_at(&link, &cli));
        run();
        assert_eq!(fs::read_link(&link).unwrap(), cli);
        assert!(!cli_link_needed_at(&link, &cli));
        // A link into an older copy of the app: replaced.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/Old/sandcastle.app/Contents/MacOS/sandcastle", &link).unwrap();
        assert!(cli_link_needed_at(&link, &cli));
        run();
        assert_eq!(fs::read_link(&link).unwrap(), cli);
        // Someone else's link or a file: left alone.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("/opt/homebrew/Cellar/sandcastle/0.4.0/bin/sandcastle", &link).unwrap();
        assert!(!cli_link_needed_at(&link, &cli));
        run();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("/opt/homebrew/Cellar/sandcastle/0.4.0/bin/sandcastle"));
        fs::remove_file(&link).unwrap();
        fs::write(&link, "#!/bin/sh\n").unwrap();
        assert!(!cli_link_needed_at(&link, &cli));
        run();
        assert!(fs::read_link(&link).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
