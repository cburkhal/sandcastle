//! sandcastle: one OpenCode instance per Git repo, each in its own VM.

use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};
use clap::{Parser, Subcommand};

use sandcastle::core::git::REMOTE;
use sandcastle::core::lifecycle::{self, App};
use sandcastle::core::state::{self, MergeMode, PushMode};
use sandcastle::core::{config, push};
use sandcastle::core::up::Options;
use sandcastle::runtime::apple_container::AppleContainer;
use sandcastle::secrets::bitwarden::Bitwarden;

#[derive(Parser)]
#[command(name = "sandcastle", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write the default config, add the pf anchor line and build the box image
    Init {
        /// Do not touch /etc/pf.conf (boxes then need `up --no-firewall`)
        #[arg(long)]
        no_firewall: bool,
    },
    /// Check that everything `up` relies on is in place
    Doctor,
    /// Start the box for a repo and keep it running until Ctrl-C
    Up {
        /// A directory inside the repo
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Print the login link instead of opening it in the browser
        #[arg(long)]
        no_browser: bool,
        /// Start without pf rules. Needs no root, but the box can then reach
        /// other services on this Mac. For testing only.
        #[arg(long)]
        no_firewall: bool,
        /// The vendor (LLM gateway from the config) this box uses; remembered
        /// for later starts. Needed once when several vendors are configured.
        #[arg(long)]
        vendor: Option<String>,
        /// The agent of a new box: opencode (default) or claude-code (your
        /// Claude subscription, through Remote Control). Fixed per box
        #[arg(long)]
        agent: Option<String>,
    },
    /// Log a Claude Code box in to your Claude subscription, once per box.
    /// The box must be running
    ClaudeLogin {
        /// A directory inside the repo
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Claude Code on this terminal, inside the running box
    Claude {
        /// A directory inside the repo
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Stop the box for a repo; its volumes are kept
    Down {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List boxes
    Ls,
    /// Bring the box's commits into this repo as sandcastle/<branch> (into
    /// each repo, for a box with several)
    Fetch {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Publish a branch of the box: fetch it and push it from this Mac as
    /// sandcastle/<branch>. Without a branch: list what the agent asked for
    Push {
        /// The agent's branch
        branch: Option<String>,
        /// Show what the branch would publish and do nothing else
        #[arg(long, requires = "branch", conflicts_with = "deny")]
        review: bool,
        /// Drop the agent's request for this branch without publishing
        #[arg(long, requires = "branch")]
        deny: bool,
        /// Which repo, for a box whose folder holds several (its folder name).
        /// Not needed inside that repo, or when only one has a request for
        /// the branch
        #[arg(long, requires = "branch")]
        repo: Option<String>,
        /// A directory inside the repo
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Show or set what `git push` in the box leads to
    PushMode {
        /// off: refused. ask: you approve each push (default). always:
        /// published at once, except CI changes and rewrites. all: everything
        /// published at once
        mode: Option<String>,
        /// A directory inside the repo
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Show or set what follows a publish: nothing, a pull request merged once
    /// its required checks pass, or one merged at once (needs `gh` logged in)
    Merge {
        /// off, checks (merge once required checks pass) or always (merge at
        /// once, no checks). Without: show the setting
        setting: Option<String>,
        /// A directory inside the repo
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Show or change the hosts this box may reach on top of `[egress] allow`.
    /// Changes apply at the next start of the box
    Hosts {
        /// add or remove, followed by host names (`host:port` for a port other than 443). Without: show the lists
        action: Option<String>,
        hosts: Vec<String>,
        /// Hosts on your own network (LAN, Tailscale): they may resolve to
        /// private addresses, which other hosts may not
        #[arg(long)]
        private: bool,
        /// A directory inside the repo
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Remove the LLM keys cached in the macOS Keychain from the vault; the
    /// next start reads them from the vault again. Keys kept only in the
    /// Keychain (`key set`) stay
    ForgetKeys,
    /// Keep a vendor's key in the macOS Keychain (keychain://<vendor>)
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// The firewall service, run as root by launchd once the app turned it on
    #[command(hide = true)]
    FirewallService,
    /// Delete the box for a repo with its network and volumes
    Reset {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum KeyAction {
    /// Store the key (asked for without echo, or read from a pipe) and point
    /// the vendor at it. Adds the vendor when --url is given
    Set {
        vendor: String,
        /// The vendor's gateway URL, for a new vendor or to change it
        #[arg(long)]
        url: Option<String>,
    },
    /// Remove the vendor's key from the macOS Keychain
    Remove { vendor: String },
}

fn main() {
    if let Err(error) = run(Cli::parse()) {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    // Root under launchd: no home folder, no runtime, nothing but pf.
    if matches!(cli.command, Command::FirewallService) {
        return sandcastle::firewall::serve_service();
    }
    if let Command::Key { action } = &cli.command {
        let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
        return key(&home, action);
    }
    if matches!(cli.command, Command::ForgetKeys) {
        let count = sandcastle::secrets::key_cache().forget_all()?;
        println!("Removed {count} key(s) from the macOS Keychain. The next start reads them from the vault.");
        return Ok(());
    }
    let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?);
    // One implementation per module so far; the config names them (`kind`).
    let runtime = AppleContainer::new();
    let agents = sandcastle::agent::all();
    let cx = App { home: &home, runtime: &runtime, agents: &agents };
    // Every command talks to the runtime, and its service is down after a reboot.
    cx.runtime.ensure_started()?;

    match cli.command {
        Command::Init { no_firewall } => lifecycle::init(&cx, !no_firewall),
        Command::Doctor => lifecycle::doctor(&cx),
        Command::Up { path, no_browser, no_firewall, vendor, agent } => {
            up(&cx, &path, Options { open_browser: !no_browser, firewall: !no_firewall, vendor, agent })
        }
        Command::ClaudeLogin { path } => sandcastle::core::up::log_in(&cx, &path),
        Command::Claude { path } => sandcastle::core::up::terminal(&cx, &path),
        Command::Down { path } => lifecycle::down(&cx, &path),
        Command::Ls => lifecycle::list(&cx),
        Command::Fetch { path } => sandcastle::core::git::fetch(&cx, &path),
        Command::Push { branch, review, deny, repo, path } => {
            push(&cx, &path, branch.as_deref(), repo.as_deref(), review, deny)
        }
        Command::PushMode { mode, path } => push_mode(&cx, &path, mode.as_deref()),
        Command::Merge { setting, path } => merge(&cx, &path, setting.as_deref()),
        Command::Hosts { action, hosts, private, path } => box_hosts(&cx, &path, action.as_deref(), &hosts, private),
        Command::Reset { path, yes } => lifecycle::reset(&cx, &path, yes),
        Command::ForgetKeys | Command::FirewallService | Command::Key { .. } => unreachable!("handled above"),
    }
}

fn print_summary(summary: &push::Summary) {
    if summary.drops > 0 {
        println!(
            "REWRITE: publishing replaces {REMOTE}/{} on the remote and drops {} commit(s) published there before.",
            summary.branch, summary.drops
        );
    }
    if summary.commits.is_empty() {
        println!("Branch {}: nothing new; every commit is already in this repo or on its remote.", summary.branch);
        return;
    }
    println!("Branch {} would publish {} commit(s) as {}/{}:", summary.branch, summary.commits.len(), REMOTE, summary.branch);
    for commit in &summary.commits {
        println!("  {commit}");
    }
    println!("{}", summary.stat);
    if summary.touches_ci {
        println!("WARNING: these commits change CI configuration. CI may run them with its secrets once published.");
    }
    println!("Read the changes: git log -p {REMOTE}/{} --not --branches --remotes", summary.branch);
}

/// `sandcastle push`: the owner's side of `git push` in the box.
fn push(cx: &App, path: &std::path::Path, branch: Option<&str>, repo: Option<&str>, review: bool, deny: bool) -> Result<()> {
    let (root, inside) = state::find_box(cx.home, path)?;
    let name = state::box_name(&root);
    let Some(branch) = branch else {
        let requests = push::pending(cx.home, &name)?;
        println!("Push mode of this box: {}", push::mode(cx.home, &name)?.name());
        if requests.is_empty() {
            println!("The agent has not asked to publish anything.");
            return Ok(());
        }
        println!("The agent asks to publish:");
        for request in requests {
            let reason = request.reason.map(|reason| format!("  ({reason})")).unwrap_or_default();
            println!("  {}{reason}", push::label(request.repo.as_deref(), &request.branch));
        }
        println!("Look first:  sandcastle push <branch> --review");
        println!("Publish:     sandcastle push <branch>");
        println!("Drop:        sandcastle push <branch> --deny");
        println!("For a branch shown as \"<repo>: <branch>\", add --repo <repo> when several repos ask for it.");
        return Ok(());
    };
    // The repo: named, the one this command runs in, or the only one whose
    // request is for this branch.
    let requested = || -> Result<Option<String>> {
        let mut repos = push::pending(cx.home, &name)?.into_iter().filter(|r| r.branch == branch).map(|r| r.repo);
        Ok(match (repos.next(), repos.next()) {
            (Some(repo), None) => repo,
            _ => None,
        })
    };
    let repo = match repo.map(str::to_string).or(inside) {
        Some(repo) => Some(repo),
        None => requested()?,
    };
    let repo = repo.as_deref();
    if deny {
        if !push::pending(cx.home, &name)?.iter().any(|r| r.repo.as_deref() == repo && r.branch == branch) {
            bail!("the agent has no request for {}; `sandcastle push` lists them", push::label(repo, branch));
        }
        push::dismiss(cx.home, &name, repo, branch)?;
        println!("Dropped the request for {}. Nothing was published.", push::label(repo, branch));
        return Ok(());
    }
    if review {
        print_summary(&push::review(cx, &root, repo, branch)?);
        return Ok(());
    }
    let published = push::approve(cx, &root, repo, branch)?;
    println!("{}", published.report(&push::label(repo, branch)));
    Ok(())
}

fn merge(cx: &App, path: &std::path::Path, setting: Option<&str>) -> Result<()> {
    let root = state::find_box(cx.home, path)?.0;
    let name = state::box_name(&root);
    let Some(setting) = setting else {
        println!("{}", push::merging(cx.home, &name)?.name());
        return Ok(());
    };
    let mode = MergeMode::parse(setting).ok_or_else(|| anyhow!("unknown setting \"{setting}\" (off, checks, always)"))?;
    let expect = push::set_merging(cx.home, &name, &root, mode)?;
    match mode {
        MergeMode::Off => println!("Published branches stay as {REMOTE}/<branch>; sandcastle opens no pull request."),
        MergeMode::Checks => {
            println!("A published branch gets a pull request to the default branch, merged by GitHub once its required checks pass.");
            println!("WARNING: the agent's code then reaches the default branch without your review; the required checks are the only gate.");
        }
        MergeMode::Always => {
            println!("A published branch gets a pull request to the default branch, merged at once.");
            println!("WARNING: the agent's code reaches the default branch at once, without review or checks.");
        }
    }
    for line in expect {
        println!("{line}");
    }
    Ok(())
}

fn push_mode(cx: &App, path: &std::path::Path, mode: Option<&str>) -> Result<()> {
    let name = state::box_name(&state::find_box(cx.home, path)?.0);
    let Some(mode) = mode else {
        println!("{}", push::mode(cx.home, &name)?.name());
        return Ok(());
    };
    let mode = PushMode::parse(mode).ok_or_else(|| anyhow!("unknown mode \"{mode}\" (off, ask, always, all)"))?;
    push::set_mode(cx.home, &name, mode)?;
    match mode {
        PushMode::Off => println!("`git push` in the box is refused. Take commits with `sandcastle fetch`."),
        PushMode::Ask => println!("`git push` in the box waits for you: `sandcastle push` lists the requests."),
        PushMode::Always => {
            println!("`git push` in the box is published at once as {REMOTE}/<branch>, without review.");
            println!("WARNING: CI that runs on pushes then runs the agent's code with the secrets its workflows have.");
            println!("Pushes that change CI configuration or rewrite a published branch still wait for you.");
        }
        PushMode::All => {
            println!("`git push` in the box is published at once as {REMOTE}/<branch>, everything included:");
            println!("changes to CI configuration and rewrites of published branches no longer wait for you.");
            println!("WARNING: CI that runs on pushes then runs the agent's code, workflows included, with their secrets.");
        }
    }
    Ok(())
}

fn box_hosts(cx: &App, path: &std::path::Path, action: Option<&str>, hosts: &[String], private: bool) -> Result<()> {
    let name = state::box_name(&state::box_root(path)?);
    let record = state::load(cx.home, &name)?
        .ok_or_else(|| anyhow!("no box for this folder yet; `sandcastle up` creates it"))?;
    let Some(action) = action else {
        let egress = config::load(cx.home)?.egress;
        println!("All boxes ([egress] allow):           {}", list_or_none(&egress.allow));
        println!("This box only:                        {}", list_or_none(&record.extra_hosts));
        println!("Your network, all boxes ([egress] private): {}", list_or_none(&egress.private));
        println!("Your network, this box only (--private):    {}", list_or_none(&record.private_hosts));
        return Ok(());
    };
    if hosts.is_empty() {
        bail!("name at least one host after `{action}`");
    }
    let given = config::clean_hosts(hosts)?;
    let old = if private { &record.private_hosts } else { &record.extra_hosts };
    let mut new = old.clone();
    match action {
        "add" => new.extend(given.iter().filter(|host| !old.contains(host)).cloned()),
        "remove" => new.retain(|host| !given.contains(host)),
        other => bail!("unknown action \"{other}\" (add, remove)"),
    }
    let added: Vec<&String> = new.iter().filter(|host| !old.contains(host)).collect();
    state::update(cx.home, &name, |record| {
        if private {
            record.private_hosts = new.clone()
        } else {
            record.extra_hosts = new.clone()
        }
    })?;
    println!("{}: {}", if private { "Your network, this box only" } else { "This box only" }, list_or_none(&new));
    if !added.is_empty() {
        let added: Vec<&str> = added.iter().map(|host| host.as_str()).collect();
        if private {
            println!("WARNING: the agent can reach {} on your network and send data there.", added.join(", "));
        } else {
            println!("WARNING: the agent can send data to {}.", added.join(", "));
        }
    }
    println!("Applies at the next start of the box.");
    Ok(())
}

fn list_or_none(hosts: &[String]) -> String {
    if hosts.is_empty() { "(none)".into() } else { hosts.join(", ") }
}

/// `up` runs in the foreground: the box and its relay live as long as this
/// process.
fn up(cx: &App, path: &std::path::Path, options: Options) -> Result<()> {
    // One secret store exists so far; the config names it (`[secrets] kind`).
    let mut store = Bitwarden::new();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(sandcastle::core::up::run(cx, &mut store, path, options))
}

/// `sandcastle key`: keys that live only in the macOS Keychain.
fn key(home: &std::path::Path, action: &KeyAction) -> Result<()> {
    let stored = sandcastle::secrets::stored_keys();
    match action {
        KeyAction::Set { vendor, url } => {
            if !sandcastle::secrets::is_key_name(vendor) {
                bail!("vendor names use lower-case letters, digits and hyphens, for example work");
            }
            let value = read_hidden(&format!("Key of vendor {vendor} (kept in the macOS Keychain, not shown): "))?;
            if value.is_empty() {
                bail!("no key given");
            }
            config::set_vendor_key(home, vendor, url.as_deref(), config::PastedKey(value), &*stored)?;
            println!("Stored the key of vendor {vendor} in the macOS Keychain; the config refers to it as keychain://{vendor}.");
        }
        KeyAction::Remove { vendor } => {
            stored.forget(vendor);
            println!("Removed the key of vendor {vendor} from the macOS Keychain (if there was one).");
        }
    }
    Ok(())
}

/// One line from the terminal without echo, or from a pipe as it is.
fn read_hidden(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    if terminal {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        // `stty` acts on its standard input, the terminal.
        std::process::Command::new("stty").arg("-echo").status()?;
    }
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if terminal {
        let _ = std::process::Command::new("stty").arg("echo").status();
        eprintln!();
    }
    read?;
    Ok(line.trim().to_string())
}
