//! Box lifecycle apart from `up`: init, down, ls, reset.

use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{anyhow, bail, Context, Result};

use super::config;
use super::state::{self, BoxRecord};
use crate::agent::Agent;
use crate::firewall;
use crate::runtime::{BoxSpec, BoxState, Mount, SandboxRuntime};

/// What every command needs: where the user's files are, the runtime, and
/// the agents a box can run (the default first).
pub struct App<'a> {
    pub home: &'a Path,
    pub runtime: &'a dyn SandboxRuntime,
    pub agents: &'a [&'a dyn Agent],
}

impl App<'_> {
    /// The agent of boxes that name none.
    pub fn default_agent(&self) -> &dyn Agent {
        self.agents[0]
    }

    /// The agent of that kind; `None` means the default.
    pub fn agent(&self, kind: Option<&str>) -> Result<&dyn Agent> {
        let Some(kind) = kind else { return Ok(self.default_agent()) };
        self.agents.iter().copied().find(|agent| agent.kind() == kind).ok_or_else(|| {
            let known: Vec<&str> = self.agents.iter().map(|agent| agent.kind()).collect();
            anyhow!("unknown agent \"{kind}\" (known: {})", known.join(", "))
        })
    }

    /// The agent the box with this name runs.
    pub fn box_agent(&self, name: &str) -> Result<&dyn Agent> {
        let record = state::load(self.home, name)?;
        self.agent(record.as_ref().and_then(|record| record.agent.as_deref()))
    }
}

/// `sandcastle init`: write the default config, prepare pf and build the image.
pub fn init(cx: &App, with_firewall: bool) -> Result<()> {
    if config::write_default(cx.home)? {
        println!("Wrote {}", config::path(cx.home).display());
    }
    config::load(cx.home)?;
    if with_firewall {
        firewall::install_anchor()?;
    }
    build_image(cx, cx.default_agent())?;
    Ok(())
}

/// Build the box image and return its digest. Starts the runtime if needed.
pub fn build_image(cx: &App, agent: &dyn Agent) -> Result<String> {
    cx.runtime.ensure_started()?;
    let image = agent.image();
    let build_dir = state::dir(cx.home).join("build").join(agent.kind());
    // Start empty, so no file from another build ends up in this one.
    let _ = fs::remove_dir_all(&build_dir);
    fs::create_dir_all(&build_dir)?;
    let containerfile = build_dir.join("Containerfile");
    fs::write(&containerfile, image.containerfile)?;
    for (name, content) in &image.files {
        fs::write(build_dir.join(name), content)?;
    }

    println!("Building image {} ...", image.tag);
    cx.runtime.image_build(&image.tag, &containerfile, &build_dir)?;
    let digest = cx
        .runtime
        .image_digest(&image.tag)?
        .ok_or_else(|| anyhow!("image {} is missing after the build", image.tag))?;
    println!("Image {} ready ({digest})", image.tag);
    Ok(digest)
}

/// `sandcastle doctor`: check what `up` relies on. Prompts for nothing.
pub fn doctor(cx: &App) -> Result<()> {
    let mut problems = 0;
    let mut check = |ok: bool, good: String, bad: String| {
        if ok {
            println!("ok       {good}");
        } else {
            println!("PROBLEM  {bad}");
            problems += 1;
        }
    };

    let config = config::load(cx.home);
    check(
        config.is_ok(),
        format!("config {}", config::path(cx.home).display()),
        config.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default(),
    );
    if let Ok(config) = &config {
        let vendors = config.vendors();
        check(
            !vendors.is_empty(),
            format!("vendors: {}", vendors.keys().cloned().collect::<Vec<_>>().join(", ")),
            "no vendor (LLM gateway) in the config: `up` cannot start".into(),
        );
    }

    let image = cx.default_agent().image();
    match cx.runtime.image_digest(&image.tag) {
        Ok(digest) => check(
            digest.is_some(),
            format!("box image {}", image.tag),
            format!("box image {} is not built; run `sandcastle init`", image.tag),
        ),
        Err(error) => check(false, String::new(), format!("the sandbox runtime does not work: {error:#}")),
    }

    // A macOS update may replace /etc/pf.conf and drop the line.
    let anchor = firewall::anchor_configured().unwrap_or(false);
    check(
        anchor,
        format!("pf anchor line in {}", firewall::PF_CONF),
        format!("{} has no sandcastle anchor line; run `sandcastle init`", firewall::PF_CONF),
    );
    // Not a problem when off: `up` then asks for sudo.
    if std::path::Path::new(firewall::SERVICE_SOCKET).exists() {
        println!("ok       firewall service is on: `up` needs no sudo prompt");
    } else {
        println!("note     firewall service is off: `up` asks for sudo. The app turns it on in its settings");
    }

    if problems > 0 {
        bail!("{problems} problem(s) found");
    }
    println!("Everything `sandcastle up` relies on is in place.");
    Ok(())
}

/// Create the box's home and workspace volumes if they are missing.
pub fn prepare_volumes(cx: &App, agent: &dyn Agent, record: &BoxRecord, image: &str) -> Result<()> {
    for (volume, target) in [(record.home_volume(), agent.home()), (record.workspace_volume(), agent.workspace())] {
        if cx.runtime.volume_create(&volume)? {
            hand_volume_to_agent(cx, agent.uid(), image, &volume).with_context(|| format!("preparing the volume for {target}"))?;
        }
    }
    Ok(())
}

/// New volumes belong to root, so the agent's user could not write them
/// (spike item 5). A one-off root box with no network and only CAP_CHOWN
/// fixes the owner. It must run before the real box: a volume attaches to
/// one running box only (spike item 8).
fn hand_volume_to_agent(cx: &App, uid: u32, image: &str, volume: &str) -> Result<()> {
    let mut spec = BoxSpec::new(format!("{volume}-init"), image);
    spec.user = Some("0".into());
    spec.cap_drop = vec!["ALL".into()];
    spec.cap_add = vec!["CAP_CHOWN".into()];
    spec.mounts = vec![Mount::Volume { name: volume.into(), target: "/volume".into() }];
    spec.command = vec!["chown".into(), format!("{uid}:{uid}"), "/volume".into()];
    let output = cx.runtime.run_once(&spec)?;
    if !output.success {
        bail!("could not change the owner of volume {volume}: {}", output.stderr.trim());
    }
    Ok(())
}

/// `sandcastle down`: stop and remove the box; network and volumes stay.
pub fn down(cx: &App, path: &Path) -> Result<()> {
    let name = state::box_name(&state::box_root(path)?);
    stop(cx, &name)
}

pub fn stop(cx: &App, name: &str) -> Result<()> {
    if cx.runtime.inspect(name)?.state == BoxState::Missing {
        println!("Box {name} is not running.");
        return Ok(());
    }
    cx.runtime.remove(name)?;
    println!("Stopped box {name}. Its volumes are kept; `sandcastle reset` deletes them.");
    Ok(())
}

/// `sandcastle ls`.
pub fn list(cx: &App) -> Result<()> {
    let records = state::list(cx.home)?;
    if records.is_empty() {
        println!("No boxes. Start one with `sandcastle up` inside a Git repository.");
        return Ok(());
    }
    println!("{:<40} {:<9} {:<12} {:<16} REPO", "BOX", "STATUS", "AGENT", "ADDRESS");
    for record in records {
        let status = cx.runtime.inspect(&record.name)?;
        let state = match status.state {
            BoxState::Running => "running",
            BoxState::Stopped | BoxState::Missing => "stopped",
        };
        println!(
            "{:<40} {:<9} {:<12} {:<16} {}",
            record.name,
            state,
            record.agent.as_deref().unwrap_or(cx.default_agent().kind()),
            status.ipv4.unwrap_or_else(|| "-".into()),
            record.repo.display()
        );
    }
    Ok(())
}

/// `sandcastle reset`: delete the box, its network, both volumes and its
/// state. The host repo is not touched.
pub fn reset(cx: &App, path: &Path, assume_yes: bool) -> Result<()> {
    let repo = state::box_root(path)?;
    let name = state::box_name(&repo);
    let Some(record) = state::load(cx.home, &name)? else {
        println!("No box exists for {}.", repo.display());
        return Ok(());
    };

    if !assume_yes {
        println!("This deletes box {name} with its home and workspace volumes.");
        println!("Everything the agent did in the box is lost, including commits not yet fetched.");
        print!("Type the box name to confirm: ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != name {
            bail!("not confirmed; nothing was deleted");
        }
    }

    delete(cx, &record)?;
    println!("Deleted box {name}, its network and its volumes.");
    Ok(())
}

/// Delete a box with its network, both volumes and its state, without
/// asking. Everything the agent did in the box is lost. The host folder is
/// not touched.
pub fn delete(cx: &App, record: &BoxRecord) -> Result<()> {
    cx.runtime.remove(&record.name)?;
    cx.runtime.volume_remove(&record.home_volume())?;
    cx.runtime.volume_remove(&record.workspace_volume())?;
    cx.runtime.network_remove(&record.network())?;
    state::remove(cx.home, &record.name)
}
