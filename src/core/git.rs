//! Git between the host repo and the box: clone-and-fetch (CLAUDE.md 2.5).
//!
//! The box never gets write access to the host repo. It clones from a
//! read-only mount of the host's `.git` directory, and the host pulls the
//! box's commits out with `git fetch`, running Git's server side inside the
//! box. Nothing the agent puts into its own `.git` (hooks, config keys) can
//! therefore run on the Mac. Verified in spike item 7.
//!
//! A box's folder is either one repo, or a plain folder that holds repos one
//! level down (owner decision 2026-12-06). Then each of them is mounted and
//! cloned to a folder of the same name, and fetch and push work per repo.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use super::lifecycle::App;
use super::state;
use crate::runtime::{BoxState, ExecOutput};

/// Where the host's `.git` directory is mounted in the box, read-only.
pub const SOURCE_MOUNT: &str = "/source.git";
/// What the push helper sends for the box's only repo.
pub const ONE_REPO: &str = "origin";

/// A host repo the box clones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// `None`: the box's folder is this repo. `Some`: a repo directly inside
    /// the box's folder, by its folder name.
    pub name: Option<String>,
    /// Its `.git` directory on the host.
    pub git_dir: PathBuf,
}

impl Source {
    /// The repo's root on the host.
    pub fn host_repo(&self) -> &Path {
        self.git_dir.parent().expect("a .git directory has a parent")
    }

    /// Where its `.git` is mounted in the box.
    pub fn mount(&self) -> String {
        match &self.name {
            None => SOURCE_MOUNT.to_string(),
            // At the top like the single mount: a mount point on the read-only
            // root is proven there, a nested one is not.
            Some(name) => format!("/source-{name}.git"),
        }
    }

    /// The box's clone, given the agent's working directory.
    pub fn clone_dir(&self, repo_dir: &str) -> String {
        match &self.name {
            None => repo_dir.to_string(),
            Some(name) => format!("{repo_dir}/{name}"),
        }
    }

    /// Push URL of `origin` in the clone: Git's remote helper
    /// `git-remote-sandcastle` gets the part after `::` and sends it with the
    /// branch, so the Mac knows which repo the push is for.
    fn push_url(&self) -> String {
        format!("sandcastle::{}", self.name.as_deref().unwrap_or(ONE_REPO))
    }
}

/// A repo folder name sandcastle mounts: it ends up in paths, mount options
/// and the push request.
pub fn valid_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !name.starts_with(['.', '-'])
}

/// The repos a box clones from its folder `root`: the folder itself if it is
/// a repo, else every repo directly inside it. The second list says which
/// repos were left out and why; they do not stop the box.
pub fn sources(root: &Path) -> Result<(Vec<Source>, Vec<String>)> {
    if state::is_repo(root) {
        return Ok((vec![Source { name: None, git_dir: source_dir(root)? }], Vec::new()));
    }
    let mut entries: Vec<_> = fs::read_dir(root)
        .with_context(|| format!("could not read {}", root.display()))?
        .filter_map(|entry| entry.ok())
        // Not followed: a link could point anywhere on the Mac.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.'))
        .collect();
    entries.sort();
    let (mut found, mut skipped) = (Vec::new(), Vec::new());
    for name in entries {
        let path = root.join(&name);
        if !state::is_repo(&path) {
            continue;
        }
        if !valid_repo_name(&name) {
            skipped.push(format!("{name}: left out, use only letters, digits, '.', '_' and '-' in its folder name"));
            continue;
        }
        match source_dir(&path) {
            Ok(git_dir) => found.push(Source { name: Some(name), git_dir }),
            Err(error) => skipped.push(format!("{name}: left out: {error:#}")),
        }
    }
    Ok((found, skipped))
}
/// Remote-tracking namespace for the box's branches in the host repo.
pub const REMOTE: &str = "sandcastle";

/// The host repo's `.git` directory, after checking that mounting it into the
/// box gives nothing away.
pub fn source_dir(repo: &Path) -> Result<PathBuf> {
    let git_dir = repo.join(".git");
    if !git_dir.is_dir() {
        // Linked worktrees and submodules have a `.git` file that points elsewhere.
        bail!("{} is a linked worktree or submodule; run sandcastle in the main checkout", repo.display());
    }
    let config = fs::read_to_string(git_dir.join("config")).unwrap_or_default();
    if let Some(reason) = config_leak(&config) {
        bail!(
            "{}/config {reason}. The box could read it through the source mount; \
             move the credential to a credential helper first",
            git_dir.display()
        );
    }
    Ok(git_dir)
}

/// Why a `.git/config` must not be shown to the box, if there is a reason.
fn config_leak(config: &str) -> Option<&'static str> {
    for line in config.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        if key == "extraheader" {
            return Some("sets an HTTP extra header, which usually carries a token");
        }
        if url_has_credentials(value) {
            return Some("has a URL with a user name or token in it");
        }
    }
    None
}

/// `https://user:token@host/...` and `https://token@host/...`. SSH URLs such
/// as `ssh://git@host/...` carry a user name but no secret.
fn url_has_credentials(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else { return false };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    rest.split('/').next().is_some_and(|authority| authority.contains('@'))
}

/// Make sure the box has its clones, and bring them up to date with the
/// host. Runs inside the box before the agent starts. Without a host repo
/// (`sources` empty) the box gets an empty folder to start in; the agent
/// can create or clone a repository there.
pub fn seed(cx: &App, box_name: &str, sources: &[Source]) -> Result<()> {
    let repo_dir = cx.box_agent(box_name)?.repo_dir();
    let exec = |args: &[&str]| -> Result<ExecOutput> {
        let command: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        cx.runtime.exec(box_name, &command, None)
    };
    let run = |args: &[&str]| -> Result<bool> { Ok(exec(args)?.success) };
    let must = |args: &[&str], what: &str| -> Result<()> {
        let output = exec(args)?;
        if !output.success {
            bail!("{what} failed in the box: {}", output.stderr.trim());
        }
        Ok(())
    };

    if !run(&["git", "config", "--global", "user.name"])? {
        must(&["git", "config", "--global", "user.name", "sandcastle agent"], "git config user.name")?;
        must(&["git", "config", "--global", "user.email", "agent@sandcastle.invalid"], "git config user.email")?;
    }
    let several = sources.iter().any(|source| source.name.is_some());
    if sources.is_empty() || several {
        must(&["mkdir", "-p", &repo_dir], "creating the workspace folder")?;
    }

    // The mounts show up as owned by root; Git refuses them without this
    // (spike item 7). Cleared first, so the list matches this start's mounts.
    run(&["git", "config", "--global", "--unset-all", "safe.directory"])?;
    for source in sources {
        must(&["git", "config", "--global", "--add", "safe.directory", &source.mount()], "git config safe.directory")?;
    }

    for source in sources {
        let dir = source.clone_dir(&repo_dir);
        let label = source.name.as_deref().map(|name| format!(" {name}")).unwrap_or_default();
        if run(&["test", "-d", &format!("{dir}/.git")])? {
            // New host commits become visible as origin/*; the agent's branches are left alone.
            if !run(&["git", "-C", &dir, "fetch", "--quiet", "origin"])? {
                eprintln!("Note: the box could not fetch new host commits{label}; its clone is unchanged.");
            }
        } else {
            println!("First start for this repo{label}: cloning it into the box.");
            let output = exec(&["git", "clone", "--quiet", &source.mount(), &dir])?;
            if !output.success {
                if !several {
                    bail!("git clone failed in the box: {}", output.stderr.trim());
                }
                // One repo that cannot be cloned (say, the agent made a folder
                // of that name) must not keep the others out.
                eprintln!("Note: could not clone{label} into the box: {}", output.stderr.trim());
                continue;
            }
        }
        // The owner's remote as the Mac last fetched it, as `upstream/*`
        // (`sandcastle-fetch` makes the Mac fetch it). Read from the same
        // read-only source; refreshed each start.
        run(&["git", "-C", &dir, "config", "--unset-all", "remote.origin.fetch", "^\\+refs/remotes/"])?;
        if let Ok(remote) = super::push::remote(source.host_repo()) {
            let refspec = format!("+refs/remotes/{remote}/*:refs/remotes/upstream/*");
            if run(&["git", "-C", &dir, "config", "--add", "remote.origin.fetch", &refspec])? {
                run(&["git", "-C", &dir, "fetch", "--quiet", "origin"])?;
            }
        }
        // `git push origin <branch>` goes to sandcastle's helper, which asks the
        // owner's Mac to publish the branch (see `core::push`). Convenience, not
        // a control: the agent can change its own Git config, and gains nothing.
        if !run(&["git", "-C", &dir, "config", "remote.origin.pushurl", &source.push_url()])? {
            eprintln!("Note: could not set up `git push`{label} in the box; `sandcastle fetch` still works.");
        }
    }
    Ok(())
}

/// `sandcastle fetch`: bring the box's commits into the host repo under
/// `refs/remotes/sandcastle/*`. Nothing is checked out or merged.
pub fn fetch(cx: &App, path: &Path) -> Result<()> {
    let listing = fetch_refs(cx, path)?;
    if listing.is_empty() {
        println!("The box has no branches yet.");
        return Ok(());
    }
    println!("Branches from the box, now in the host repo (by name, when there are several):");
    for line in &listing {
        println!("  {line}");
    }
    println!("Nothing was checked out or merged. Treat these like a pull request from a stranger:");
    println!("  git log -p HEAD..{REMOTE}/<branch>     review");
    println!("  git merge {REMOTE}/<branch>            take the changes");
    Ok(())
}

/// The command line that runs Git's server side in the box for `source`,
/// for the `ext` transport. Plain data, so code without access to the
/// runtime (the relay's push handler) can fetch too.
pub fn upload_pack_command(cx: &App, box_name: &str, source: &Source) -> Vec<String> {
    let repo_dir = cx.box_agent(box_name).unwrap_or(cx.default_agent()).repo_dir();
    cx.runtime.exec_argv(box_name, &["git", "upload-pack", &source.clone_dir(&repo_dir)])
}

/// Fetch every branch of the box into `refs/remotes/sandcastle/*` of `repo`.
/// Git runs `server` and speaks its protocol over stdin/stdout, so the server
/// side (`upload-pack`) runs in the box and the host only reads a pack.
pub fn fetch_with(repo: &Path, server: &[String]) -> Result<()> {
    if server.iter().any(|word| word.contains(' ') || word.contains('%')) {
        bail!("cannot build the fetch command: an argument contains a space");
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        // The `ext` transport is off by default; it is enabled for this one command only.
        .args(["-c", "protocol.ext.allow=always", "fetch", "--prune", "--quiet"])
        .arg(format!("ext::{}", server.join(" ")))
        .arg(format!("+refs/heads/*:refs/remotes/{REMOTE}/*"))
        .stdin(Stdio::null())
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!("git fetch from the box failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// The fetch itself. Returns one line per branch of the box:
/// `sandcastle/<branch>  <commit>  <subject>`, after `<repo>: ` when the
/// box holds several repos. A path inside one of them finds the box too.
pub fn fetch_refs(cx: &App, path: &Path) -> Result<Vec<String>> {
    let (root, _) = state::find_box(cx.home, path)?;
    let name = state::box_name(&root);
    let (sources, _) = sources(&root)?;
    if sources.is_empty() {
        bail!(
            "{} is not a Git repository and holds none, so there is nowhere to fetch into. \
             Run `git init` there first, then fetch again",
            root.display()
        );
    }
    if cx.runtime.inspect(&name)?.state != BoxState::Running {
        // The workspace volume can only be read through the running box.
        bail!("box {name} is not running; start it with `sandcastle up`, then fetch from another terminal");
    }

    let repo_dir = cx.box_agent(&name)?.repo_dir();
    let mut lines = Vec::new();
    for source in &sources {
        let dir = source.clone_dir(&repo_dir);
        let has_repo = cx.runtime.exec(&name, &["test".into(), "-d".into(), format!("{dir}/.git")], None)?.success;
        let prefix = source.name.as_deref().map(|name| format!("{name}: ")).unwrap_or_default();
        if !has_repo {
            if source.name.is_none() {
                bail!("the agent has no Git repository in {dir} yet, so there is nothing to fetch");
            }
            lines.push(format!("{prefix}no clone in the box yet (it is made when the box starts)"));
            continue;
        }
        let repo = source.host_repo();
        fetch_with(repo, &upload_pack_command(cx, &name, source))?;
        let branches = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["for-each-ref", "--format=%(refname:short)  %(objectname:short)  %(subject)"])
            .arg(format!("refs/remotes/{REMOTE}/"))
            .output()?;
        lines.extend(String::from_utf8_lossy(&branches.stdout).lines().map(|line| format!("{prefix}{line}")));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_in_urls_are_detected() {
        for url in ["https://user:tok@github.com/o/r.git", "https://ghp_abc@github.com/o/r.git", "HTTP://u:p@host/x"] {
            assert!(url_has_credentials(url), "{url}");
        }
        for url in [
            "https://github.com/o/r.git",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r.git",
            "/local/path",
            "https://host/path@with-at",
            "",
        ] {
            assert!(!url_has_credentials(url), "{url}");
        }
    }

    #[test]
    fn leaky_configs_are_refused() {
        assert!(config_leak("[remote \"origin\"]\n\turl = https://github.com/o/r.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n").is_none());
        assert!(config_leak("[remote \"origin\"]\n\turl = https://x:y@github.com/o/r.git\n").is_some());
        assert!(config_leak("[remote \"origin\"]\n\tpushurl = https://tok@github.com/o/r.git\n").is_some());
        assert!(config_leak("[http \"https://github.com/\"]\n\textraheader = AUTHORIZATION: basic abc\n").is_some());
    }

    #[test]
    fn a_folder_of_repos_gives_one_source_each() {
        let base = std::env::temp_dir().join(format!("sandcastle-sources-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        for repo in ["b-repo/.git", "a.repo/.git", ".hidden/.git", "has space/.git", "leaky/.git", "plain", "deep/x/.git"] {
            fs::create_dir_all(base.join(repo)).unwrap();
        }
        fs::write(base.join("leaky/.git/config"), "[remote \"o\"]\n\turl = https://a:b@h/r\n").unwrap();
        fs::create_dir_all(base.join("tree")).unwrap();
        fs::write(base.join("tree/.git"), "gitdir: /elsewhere\n").unwrap();
        std::os::unix::fs::symlink(base.join("b-repo"), base.join("link")).unwrap();

        let (found, skipped) = sources(&base).unwrap();
        let names: Vec<_> = found.iter().map(|source| source.name.clone().unwrap()).collect();
        assert_eq!(names, ["a.repo", "b-repo"]);
        assert_eq!(found[0].mount(), "/source-a.repo.git");
        assert_eq!(found[0].clone_dir("/workspace/repo"), "/workspace/repo/a.repo");
        assert_eq!(found[0].push_url(), "sandcastle::a.repo");
        assert_eq!(found[0].host_repo(), base.join("a.repo"));
        assert_eq!(skipped.len(), 3, "{skipped:?}");
        assert!(skipped[0].starts_with("has space: "), "{skipped:?}");
        assert!(skipped[1].starts_with("leaky: "), "{skipped:?}");
        assert!(skipped[2].starts_with("tree: "), "{skipped:?}");

        // A repo is its own only source, whatever it holds.
        fs::create_dir_all(base.join(".git")).unwrap();
        let (found, skipped) = sources(&base).unwrap();
        assert_eq!(found, [Source { name: None, git_dir: base.join(".git") }]);
        assert_eq!(found[0].mount(), SOURCE_MOUNT);
        assert_eq!(found[0].clone_dir("/workspace/repo"), "/workspace/repo");
        assert_eq!(found[0].push_url(), "sandcastle::origin");
        assert!(skipped.is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn repo_names_are_plain() {
        for good in ["seashells-stack", "a.b_c", "x1"] {
            assert!(valid_repo_name(good), "{good}");
        }
        for bad in ["", ".git", "-x", "a b", "a,b", "a:b", "ü", &"x".repeat(101)] {
            assert!(!valid_repo_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn worktrees_are_refused_and_plain_repos_accepted() {
        let base = std::env::temp_dir().join(format!("sandcastle-git-test-{}", std::process::id()));
        fs::create_dir_all(base.join("plain/.git")).unwrap();
        fs::create_dir_all(base.join("worktree")).unwrap();
        fs::write(base.join("worktree/.git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(source_dir(&base.join("plain")).unwrap(), base.join("plain/.git"));
        assert!(source_dir(&base.join("worktree")).is_err());
        fs::write(base.join("plain/.git/config"), "[remote \"o\"]\n\turl = https://a:b@h/r\n").unwrap();
        assert!(source_dir(&base.join("plain")).is_err());
        fs::remove_dir_all(&base).unwrap();
    }
}
