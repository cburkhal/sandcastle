//! Publishing the agent's branches: `git push` in the box, done by the Mac.
//!
//! The box has no Git credentials and never talks to the owner's remote.
//! When the agent runs `git push`, a helper in the box asks the relay to
//! publish the branch. Depending on the box's [`PushMode`] the request is
//! refused, queued for the owner, or carried out at once. Carrying it out
//! means: the Mac fetches the branch from the box (as `sandcastle fetch`
//! does) and pushes it with the owner's own Git setup to
//! `sandcastle/<branch>` on the owner's remote. The agent chooses nothing
//! but the name of one of its branches (and, in a box with several repos,
//! which of them); it can never touch another branch of the remote.
//!
//! `sandcastle/*` belongs to the box, so a rebased branch replaces what was
//! published there (`--force-with-lease`, against what the Mac last saw).
//! The owner's review says how many published commits it drops, and
//! `always` mode waits for the owner on every such rewrite.
//!
//! Known limit: once a branch is on the remote, CI that runs on pushes runs
//! the agent's code with the secrets those workflows have. `always` mode
//! therefore queues every push that changes CI configuration, but it cannot
//! tell what an existing workflow will execute.

use std::fs;
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::git::{self, Source, REMOTE};
use super::lifecycle::App;
use super::state::{self, MergeMode, PushMode};
use crate::forge::{self, Proposal};
use crate::relay::log::Log;
use crate::runtime::BoxState;

/// Paths whose change makes a push wait for the owner even in `always` mode.
const CI_PATHS: [&str; 10] = [
    ".github",
    ".gitlab-ci.yml",
    ".gitlab",
    ".circleci",
    ".forgejo",
    ".gitea",
    ".woodpecker",
    ".woodpecker.yml",
    "Jenkinsfile",
    "azure-pipelines.yml",
];

/// A branch the agent asked to publish and the owner has not decided on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The repo, by folder name, in a box that holds several; `None` for
    /// the box's only repo.
    #[serde(default)]
    pub repo: Option<String>,
    pub branch: String,
    /// Seconds since 1970.
    pub requested_at: u64,
    /// Why it waits, when the mode alone would have published it.
    #[serde(default)]
    pub reason: Option<String>,
}

/// What the agent is told. Besides the branch name the agent sent, only a
/// failure's Git output reaches it, trimmed and with credentials removed
/// ([`for_agent`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Published(String),
    Queued(String),
    Refused(String),
    Failed(String),
}

/// What the owner looks at before approving.
#[derive(Debug, Serialize)]
pub struct Summary {
    pub branch: String,
    /// Commits that are on no branch of the host repo yet, newest first.
    pub commits: Vec<String>,
    /// `git diff --stat` of those commits.
    pub stat: String,
    pub touches_ci: bool,
    /// Commits already published as `sandcastle/<branch>` that publishing
    /// would drop: more than 0 means the agent rewrote the branch.
    #[serde(default)]
    pub drops: usize,
}

/// A branch name the agent may ask for. Stricter than Git: it ends up in
/// command lines and in refs on the owner's remote.
pub fn valid_branch(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/');
    !name.is_empty()
        && name.len() <= 200
        && name.chars().all(plain)
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("/.")
        && !name.ends_with(".lock")
        && !name.contains(".lock/")
}

fn requests_path(home: &Path, box_name: &str) -> PathBuf {
    state::box_dir(home, box_name).join("push-requests.json")
}

/// Requests that wait for the owner, oldest first.
pub fn pending(home: &Path, box_name: &str) -> Result<Vec<Request>> {
    let path = requests_path(home, box_name);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)?;
    serde_json::from_str(&text).with_context(|| format!("corrupt file {}", path.display()))
}

fn store(home: &Path, box_name: &str, requests: &[Request]) -> Result<()> {
    let path = requests_path(home, box_name);
    fs::create_dir_all(path.parent().expect("the path has a parent"))?;
    // Written whole and renamed: another sandcastle process may read it.
    let partial = path.with_extension("json.partial");
    fs::write(&partial, serde_json::to_string_pretty(requests)?)?;
    fs::rename(partial, path)?;
    Ok(())
}

impl Request {
    fn is(&self, repo: Option<&str>, branch: &str) -> bool {
        self.repo.as_deref() == repo && self.branch == branch
    }
}

/// A branch as the owner reads it: `<repo>: <branch>` in a box with several repos.
pub fn label(repo: Option<&str>, branch: &str) -> String {
    match repo {
        Some(repo) => format!("{repo}: {branch}"),
        None => branch.to_string(),
    }
}

fn enqueue(home: &Path, box_name: &str, repo: Option<&str>, branch: &str, reason: Option<String>) -> Result<()> {
    let mut requests = pending(home, box_name)?;
    requests.retain(|request| !request.is(repo, branch));
    let requested_at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    requests.push(Request { repo: repo.map(str::to_string), branch: branch.to_string(), requested_at, reason });
    store(home, box_name, &requests)
}

/// Forget a request: the owner denied it, or it was carried out.
pub fn dismiss(home: &Path, box_name: &str, repo: Option<&str>, branch: &str) -> Result<()> {
    let mut requests = pending(home, box_name)?;
    let before = requests.len();
    requests.retain(|request| !request.is(repo, branch));
    if requests.len() != before {
        store(home, box_name, &requests)?;
    }
    Ok(())
}

fn refused_path(home: &Path, box_name: &str) -> PathBuf {
    state::box_dir(home, box_name).join("push-refused.json")
}

/// Branches the agent tried to push since the box started while pushing was
/// off, so a front end can tell the owner that there is work to fetch. Each
/// as a [`label`].
pub fn refused(home: &Path, box_name: &str) -> Vec<String> {
    fs::read_to_string(refused_path(home, box_name))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn note_refused(home: &Path, box_name: &str, branch: &str) -> Result<()> {
    let mut branches = refused(home, box_name);
    if !branches.iter().any(|known| known == branch) {
        branches.push(branch.to_string());
        let path = refused_path(home, box_name);
        fs::create_dir_all(path.parent().expect("the path has a parent"))?;
        fs::write(path, serde_json::to_string(&branches)?)?;
    }
    Ok(())
}

/// The mode of a box. Read from the record each time, so a change applies to
/// a running box at once, also when another sandcastle process made it.
pub fn mode(home: &Path, box_name: &str) -> Result<PushMode> {
    Ok(state::load(home, box_name)?.map(|record| record.push).unwrap_or_default())
}

pub fn set_mode(home: &Path, box_name: &str, mode: PushMode) -> Result<()> {
    let mut record = state::load(home, box_name)?.ok_or_else(|| anyhow!("no box named {box_name} exists"))?;
    record.push = mode;
    state::save(home, &record)
}

/// Handles the agent's requests for one running box. Holds plain data only,
/// so the relay can call it from its own tasks.
pub struct Gate {
    home: PathBuf,
    box_name: String,
    /// The box's repos, each with the command that fetches from its clone
    /// (see [`git::upload_pack_command`]).
    repos: Vec<(Source, Vec<String>)>,
    /// When each repo's remote was last fetched for the box.
    fetched: Mutex<HashMap<String, Instant>>,
    log: Log,
}

/// How often the box may make the Mac fetch one repo's remote.
const FETCH_INTERVAL: Duration = Duration::from_secs(30);

impl Gate {
    pub fn new(cx: &App, box_name: &str, sources: &[Source], log: Log) -> Self {
        // What was refused in an earlier run is old news.
        let _ = fs::remove_file(refused_path(cx.home, box_name));
        Gate {
            home: cx.home.to_path_buf(),
            box_name: box_name.to_string(),
            repos: sources.iter().map(|source| (source.clone(), git::upload_pack_command(cx, box_name, source))).collect(),
            fetched: Mutex::new(HashMap::new()),
            log,
        }
    }

    /// The agent asks to publish a branch. `request` is `<repo>:<branch>`,
    /// as the helper in the box sends it: the repo is `origin` for the box's
    /// only repo, else a folder name. Blocking: in `always` mode this
    /// fetches and pushes.
    pub fn request(&self, request: &str) -> Answer {
        let (repo, branch) = request.split_once(':').unwrap_or((git::ONE_REPO, request));
        if !valid_branch(branch) {
            self.log.refused("push: refused a request with an unusable branch name");
            return Answer::Refused(
                "This is not a branch name sandcastle can publish. Use letters, digits, '.', '_', '-' and '/'.".into(),
            );
        }
        let (source, server) = match self.find(repo, "git push origin <branch>") {
            Ok(found) => found,
            Err(answer) => return answer,
        };
        let repo = source.name.as_deref();
        match self.decide(source, server, branch) {
            Ok(answer) => answer,
            Err(error) => {
                self.log.line(&format!("push: publishing {} failed: {error:#}", label(repo, branch)));
                Answer::Failed(format!(
                    "Publishing {branch} failed on the owner's Mac:\n{}\n                     Fix what you can in the box (for example: run `sandcastle-fetch`, then rebase), then push again. \
                     Otherwise tell the user. Do not retry the same push unchanged.",
                    for_agent(&format!("{error:#}"))
                ))
            }
        }
    }

    /// The repo a request names: `origin` for the box's only one, else a
    /// folder name. `command` is what the agent should run, for the answer.
    fn find(&self, repo: &str, command: &str) -> Result<(&Source, &[String]), Answer> {
        let found = self.repos.iter().find(|(source, _)| match &source.name {
            None => repo == git::ONE_REPO,
            Some(name) => name == repo,
        });
        match found {
            Some((source, server)) => Ok((source, server)),
            None if self.repos.is_empty() => Err(Answer::Refused(
                "The owner's folder is not a Git repository, so there is no remote to reach. Tell the user.".into(),
            )),
            None => {
                self.log.refused("control: refused a request for a repository the box does not have");
                let names: Vec<&str> = self.repos.iter().filter_map(|(source, _)| source.name.as_deref()).collect();
                Err(Answer::Refused(format!(
                    "This box has no such repository. Run `{command}` inside one of: {}.",
                    names.join(", ")
                )))
            }
        }
    }

    /// The agent asks the Mac to fetch the owner's remote for one repo, so
    /// the box sees it as `upstream/*` after its own `git fetch origin`.
    /// Read-only toward the remote; at most once per [`FETCH_INTERVAL`] per
    /// repo, later asks within it reuse the last fetch. Blocking.
    pub fn fetch(&self, repo: &str) -> Answer {
        let (source, _) = match self.find(repo.trim(), "sandcastle-fetch") {
            Ok(found) => found,
            Err(answer) => return answer,
        };
        let key = source.name.clone().unwrap_or_default();
        let what = source.name.as_deref().map(|name| format!(" for {name}")).unwrap_or_default();
        {
            let fetched = self.fetched.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(when) = fetched.get(&key) {
                if when.elapsed() < FETCH_INTERVAL {
                    return Answer::Published(format!(
                        "The owner's Mac fetched the remote{what} {} seconds ago; using that.",
                        when.elapsed().as_secs()
                    ));
                }
            }
        }
        let host = source.host_repo();
        let result = remote(host).and_then(|remote| fetch_remote(host, &remote).map(|()| remote));
        self.fetched.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(key, Instant::now());
        match result {
            Ok(remote) => {
                self.log.line(&format!("fetch: fetched {remote}{what} for the box"));
                Answer::Published(format!("The owner's Mac fetched its remote {remote}{what}."))
            }
            Err(error) => {
                self.log.line(&format!("fetch: fetching the remote{what} failed: {error:#}"));
                Answer::Failed(format!(
                    "Fetching the remote{what} failed on the owner's Mac:\n{}\nTell the user; do not retry right away.",
                    for_agent(&format!("{error:#}"))
                ))
            }
        }
    }

    fn decide(&self, source: &Source, server: &[String], branch: &str) -> Result<Answer> {
        let repo = source.name.as_deref();
        let what = label(repo, branch);
        let host = source.host_repo();
        let wait = |reason: Option<String>| -> Result<Answer> {
            enqueue(&self.home, &self.box_name, repo, branch, reason.clone())?;
            let option = repo.map(|repo| format!(" --repo {repo}")).unwrap_or_default();
            self.log.line(&format!(
                "push: the agent asks to publish branch {what}{}. Review and approve: sandcastle push {branch}{option}",
                reason.map(|reason| format!(" ({reason})")).unwrap_or_default()
            ));
            Ok(Answer::Queued(format!(
                "Not published yet: the owner was asked to publish {branch} as {REMOTE}/{branch} and decides on their Mac. \
                 Do not retry; tell the user that branch {branch} waits for their approval."
            )))
        };
        match mode(&self.home, &self.box_name)? {
            PushMode::Off => {
                self.log.refused(&format!("push: refused branch {what}: publishing is off for this box"));
                note_refused(&self.home, &self.box_name, &what)?;
                Ok(Answer::Refused(
                    "Publishing is off for this box. Commit your work; the owner takes it with `sandcastle fetch`. Do not retry."
                        .into(),
                ))
            }
            PushMode::Ask => wait(None),
            current @ (PushMode::Always | PushMode::All) => {
                git::fetch_with(host, server)?;
                let summary = summarize(host, branch)?;
                // `all`: the owner chose to hold back nothing (owner answer 61).
                let guarded = current == PushMode::Always;
                if guarded && summary.touches_ci {
                    return wait(Some("it changes CI configuration".into()));
                }
                if guarded && summary.drops > 0 {
                    return wait(Some(format!("it rewrites the published branch: {} published commit(s) dropped", summary.drops)));
                }
                let mut published = push_to_remote(host, branch)?;
                dismiss(&self.home, &self.box_name, repo, branch)?;
                self.log.line(&format!("push: published {what} as {} on {}", published.branch, published.remote));
                propose_merge(&self.home, &self.box_name, host, &summary, &mut published);
                let mut answer = format!("Published as {} on the owner's remote.", published.branch);
                if let Some(merge) = &published.merge {
                    self.log.line(&format!("push: {}", merge.note));
                    answer.push(' ');
                    answer.push_str(&merge.note);
                }
                Ok(Answer::Published(answer))
            }
        }
    }
}

/// Longest error text the agent gets, in lines and in bytes.
const AGENT_LINES: usize = 20;
const AGENT_BYTES: usize = 2000;

/// An error from the Mac as the agent may read it: credentials in URLs
/// (`https://user:token@host`) masked, lines that name an authorization
/// header dropped, and cut to [`AGENT_LINES`] lines and [`AGENT_BYTES`].
/// Host paths and the remote's name stay readable: the agent needs them to
/// understand the failure, and they are no secret from it.
pub fn for_agent(error: &str) -> String {
    let mut text = String::new();
    for line in error.lines().filter(|line| !line.to_ascii_lowercase().contains("authorization")).take(AGENT_LINES) {
        let mut line = line.to_string();
        let mut from = 0;
        while let Some(found) = line[from..].find("://") {
            let start = from + found + 3;
            let end = line[start..].find(|c: char| c.is_whitespace() || c == '/').map_or(line.len(), |i| start + i);
            if let Some(at) = line[start..end].rfind('@') {
                line.replace_range(start..start + at, "***");
                from = start + 4;
            } else {
                from = start;
            }
        }
        text.push_str(&line);
        text.push('\n');
    }
    if text.len() > AGENT_BYTES {
        let mut cut = AGENT_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("…\n");
    }
    text.trim_end().to_string()
}

/// Where a branch went.
pub struct Published {
    pub remote: String,
    /// Name of the branch on the remote.
    pub branch: String,
    /// What the remote said, for the owner: it often has a link to open a
    /// pull request.
    pub output: String,
    /// The pull request opened for it, for a box with merging on.
    pub merge: Option<Proposal>,
}

impl Published {
    /// One text for the owner: where it went, what the remote said, and the
    /// pull request.
    pub fn report(&self, what: &str) -> String {
        let mut text = format!("Published {what} as {} on {}.", self.branch, self.remote);
        match &self.merge {
            Some(merge) => text.push_str(&format!("\n{}", merge.note)),
            None if !self.output.is_empty() => text.push_str(&format!("\n{}", self.output)),
            None => {}
        }
        text
    }
}

/// What happens after a branch of the box was published.
pub fn merging(home: &Path, box_name: &str) -> Result<MergeMode> {
    Ok(state::load(home, box_name)?.map(|record| record.merge).unwrap_or_default())
}

/// Set what happens after publishing. Returns, for a mode that merges, what
/// to expect for each of the box's repos (owner answer 62).
pub fn set_merging(home: &Path, box_name: &str, root: &Path, mode: MergeMode) -> Result<Vec<String>> {
    state::update(home, box_name, |record| record.merge = mode)?;
    if mode == MergeMode::Off {
        return Ok(Vec::new());
    }
    let sources = git::sources(root)?.0;
    Ok(sources
        .iter()
        .map(|source| {
            let host = source.host_repo();
            let said = match remote(host).and_then(|remote| git(host, &["remote", "get-url", &remote])) {
                Ok(url) => forge::check(host, url.trim(), mode == MergeMode::Always),
                Err(error) => format!("Nothing to merge into: {error:#}"),
            };
            match &source.name {
                Some(name) => format!("{name}: {said}"),
                None => said,
            }
        })
        .collect())
}

/// For a box with merging on: open the pull request for what was just
/// published and turn on auto-merge. Never fails the publish.
fn propose_merge(home: &Path, box_name: &str, repo: &Path, summary: &Summary, published: &mut Published) {
    let mode = merging(home, box_name).unwrap_or_default();
    if mode == MergeMode::Off {
        return;
    }
    let url = git(repo, &["remote", "get-url", &published.remote]).unwrap_or_default();
    let subjects: Vec<&str> =
        summary.commits.iter().map(|line| line.split_once(' ').map_or(line.as_str(), |(_, subject)| subject)).collect();
    let title = match subjects.as_slice() {
        [only] => only.to_string(),
        _ => summary.branch.clone(),
    };
    let mut body = format!("Published by sandcastle from the agent's branch `{}`.\n", summary.branch);
    if !subjects.is_empty() {
        body.push_str("\nNew commits:\n");
        for subject in subjects.iter().rev() {
            body.push_str(&format!("- {subject}\n"));
        }
    }
    published.merge = Some(forge::propose(repo, url.trim(), &published.branch, &title, &body, mode == MergeMode::Always));
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        // Never wait for a password: the push runs without a terminal.
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!("git {} failed: {}", args.first().copied().unwrap_or_default(), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn tracking_ref(branch: &str) -> String {
    format!("refs/remotes/{REMOTE}/{branch}")
}

/// What `branch` would publish, from what was last fetched: the commits that
/// are on no branch of the host repo and no remote-tracking branch yet.
fn summarize(repo: &Path, branch: &str) -> Result<Summary> {
    let tip = tracking_ref(branch);
    if git(repo, &["rev-parse", "--verify", "--quiet", &format!("{tip}^{{commit}}")]).is_err() {
        bail!("the box has no branch named {branch}");
    }
    // Everything but the box's own branches counts as "already known".
    let exclude = format!("--exclude={REMOTE}/*");
    let range = [tip.as_str(), "--not", "--branches", exclude.as_str(), "--remotes"];

    let mut log = vec!["log", "--format=%h %s"];
    log.extend(range);
    let commits: Vec<String> = git(repo, &log)?.lines().map(str::to_string).collect();

    let mut touched = vec!["log", "--format=", "--name-only"];
    touched.extend(range);
    touched.push("--");
    touched.extend(CI_PATHS);
    let touches_ci = !git(repo, &touched)?.trim().is_empty();

    // The oldest new commit's parent is where the agent started.
    let mut oldest = vec!["rev-list", "--reverse"];
    oldest.extend(range);
    let stat = match git(repo, &oldest)?.lines().next() {
        Some(first) => {
            let base = format!("{first}^");
            let has_parent = git(repo, &["rev-parse", "--verify", "--quiet", &base]).is_ok();
            // Git's empty tree, for a branch that starts without a parent.
            let from = if has_parent { base.as_str() } else { "4b825dc642cb6eb9a060e54bf8d69288fbee4904" };
            git(repo, &["diff", "--stat", "--no-ext-diff", "--no-textconv", from, &tip])?
        }
        None => String::new(),
    };
    let drops = match published_tip(repo, branch) {
        Some(published) if git(repo, &["merge-base", "--is-ancestor", &published, &tip]).is_err() => {
            git(repo, &["rev-list", "--count", &format!("{tip}..{published}")])?.trim().parse().unwrap_or(0)
        }
        _ => 0,
    };
    Ok(Summary { branch: branch.to_string(), commits, stat: stat.trim_end().to_string(), touches_ci, drops })
}

/// The commit `sandcastle/<branch>` had on the owner's remote when the Mac
/// last pushed or fetched it; `None` if it was never published.
fn published_tip(repo: &Path, branch: &str) -> Option<String> {
    let remote = remote(repo).ok()?;
    let tracking = format!("refs/remotes/{remote}/{REMOTE}/{branch}");
    git(repo, &["rev-parse", "--verify", "--quiet", &format!("{tracking}^{{commit}}")]).ok().map(|sha| sha.trim().to_string())
}

/// `git fetch --prune <remote>` in the host repo, with the owner's own Git
/// setup, for the box. It must never wait for a password or passphrase:
/// nothing may prompt after unlock, so a remote that needs one fails.
fn fetch_remote(repo: &Path, remote: &str) -> Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "http.lowSpeedLimit=1000", "-c", "http.lowSpeedTime=30", "fetch", "--prune", "--quiet", remote])
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .output()
        .context("could not run git")?;
    if !output.status.success() {
        bail!("git fetch {remote} failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// The remote a branch is published to: `origin`, or the only one.
pub(crate) fn remote(repo: &Path) -> Result<String> {
    let listing = git(repo, &["remote"])?;
    let remotes: Vec<&str> = listing.lines().filter(|name| *name != REMOTE).collect();
    match remotes.as_slice() {
        [] => bail!("{} has no Git remote to publish to", repo.display()),
        [only] => Ok(only.to_string()),
        many if many.contains(&"origin") => Ok("origin".to_string()),
        _ => bail!("{} has several Git remotes and none is named origin", repo.display()),
    }
}

/// Push what was fetched for `branch` to `sandcastle/<branch>` on the remote,
/// with the owner's own Git setup. A rewritten branch replaces the published
/// one only if that is still what the Mac last saw there (a lease): a push
/// to it from elsewhere is never overwritten. Nothing outside `sandcastle/`
/// is ever touched.
fn push_to_remote(repo: &Path, branch: &str) -> Result<Published> {
    let remote = remote(repo)?;
    let published = format!("{REMOTE}/{branch}");
    let refspec = format!("{}:refs/heads/{published}", tracking_ref(branch));
    // Empty: the branch must not exist on the remote yet.
    let expected = published_tip(repo, branch).unwrap_or_default();
    let lease = format!("--force-with-lease=refs/heads/{published}:{expected}");
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["push", "--porcelain", &lease, &remote, &refspec])
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .context("could not run git")?;
    let said = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        bail!("git push to {remote} failed: {said}");
    }
    Ok(Published { remote, branch: published, output: said, merge: None })
}

/// The repo of the box's folder `root` that `repo` names: a folder name in
/// a box with several repos, nothing for a box with one.
pub fn pick(sources: &[Source], repo: Option<&str>) -> Result<Source> {
    let names: Vec<&str> = sources.iter().filter_map(|source| source.name.as_deref()).collect();
    match (sources, repo) {
        ([], _) => bail!("the box's folder is not a Git repository and holds none, so there is nothing to publish from"),
        ([only], None) => Ok(only.clone()),
        (_, None) => bail!("this box holds several repositories ({}); say which one with --repo", names.join(", ")),
        (_, Some(repo)) => sources
            .iter()
            .find(|source| source.name.as_deref() == Some(repo))
            .cloned()
            .ok_or_else(|| anyhow!("this box has no repository named {repo} (it has: {})", names.join(", "))),
    }
}

/// The running box for `path` and the repo the owner means: `repo`, or the
/// one `path` is in.
fn running_box(cx: &App, path: &Path, repo: Option<&str>) -> Result<(String, Source)> {
    let (root, inside) = state::find_box(cx.home, path)?;
    let name = state::box_name(&root);
    let source = pick(&git::sources(&root)?.0, repo.or(inside.as_deref()))?;
    if cx.runtime.inspect(&name)?.state != BoxState::Running {
        bail!("box {name} is not running; its branches can only be read while it runs");
    }
    Ok((name, source))
}

/// Fetch from the box and describe what publishing `branch` would add.
pub fn review(cx: &App, path: &Path, repo: Option<&str>, branch: &str) -> Result<Summary> {
    if !valid_branch(branch) {
        bail!("\"{branch}\" is not a branch name sandcastle can publish");
    }
    let (name, source) = running_box(cx, path, repo)?;
    git::fetch_with(source.host_repo(), &git::upload_pack_command(cx, &name, &source))?;
    summarize(source.host_repo(), branch)
}

/// The owner publishes `branch`, with or without a request from the agent.
pub fn approve(cx: &App, path: &Path, repo: Option<&str>, branch: &str) -> Result<Published> {
    if !valid_branch(branch) {
        bail!("\"{branch}\" is not a branch name sandcastle can publish");
    }
    let (name, source) = running_box(cx, path, repo)?;
    let host = source.host_repo();
    git::fetch_with(host, &git::upload_pack_command(cx, &name, &source))?;
    let summary = summarize(host, branch)?;
    let mut published = push_to_remote(host, branch)?;
    dismiss(cx.home, &name, source.name.as_deref(), branch)?;
    propose_merge(cx.home, &name, host, &summary, &mut published);
    Ok(published)
}

/// Instructions every chat in the box starts with. They do not depend on the
/// push mode: `git push` itself answers with what happened.
/// `own_login`: the agent keeps its own login to its model service in the
/// box (Claude Code); the text then names that one exception.
pub fn instructions(sources: &[Source], allowed_hosts: &[String], own_login: bool) -> String {
    let credentials = if own_login {
        "- There are no credentials here apart from your own login to your model service: no Git credentials, no \
         SSH keys, no API keys. Never read, print or copy that login. Do not ask for other credentials and do not \
         try to configure them.\n"
    } else {
        "- There are no credentials here: no Git credentials, no SSH keys, no API keys. Do not ask for them and do \
         not try to configure them.\n"
    };
    let names: Vec<String> = sources.iter().filter_map(|source| source.name.as_ref()).map(|name| format!("`{name}`")).collect();
    let handover = format!(
        "- The owner sees only what you commit. Uncommitted changes are invisible to them. Work on a branch with \
         a descriptive name and commit when a piece of work is done.\n\
         - To hand work over, run `git push origin <branch>`{where_}. This does not push from here: it asks the owner's \
         Mac to publish your branch as `{REMOTE}/<branch>` on the owner's remote{of_it}. The answer says what happened: \
         published, waiting for the owner's approval, or publishing is off for this box. In the last two cases \
         do not retry; tell the user which branch is ready. The owner can also take your commits without a push.\n\
         - `{REMOTE}/<branch>` is yours: after a rebase you may push the branch again. Replacing published commits \
         waits for the owner's approval.\n\
         - `sandcastle-fetch`{where_} asks the owner's Mac to fetch their remote, then fetches here: the remote's \
         branches show as `upstream/<branch>` (for example `upstream/main`, to rebase onto). At most every 30 \
         seconds; it only reads from the remote.\n\
         - If a push fails, the answer includes Git's error from the owner's Mac.\n\
         - You cannot change `main` or any other branch of the owner's remote, and you cannot open pull requests. \
         After a successful push, tell the user the branch name so they can open one.\n",
        where_ = if names.is_empty() { "" } else { " inside the repository's folder" },
        of_it = if names.is_empty() { "" } else { " for that repository" },
    );
    let git = match sources {
        [] => "## Git\n\n\
               - The owner's folder is not a Git repository, so your working directory started empty. You can create a \
               repository with `git init` or clone a public one.\n\
               - The owner sees only what you commit, once their folder is a Git repository too. Tell the user when work \
               is committed.\n"
            .to_string(),
        [one] if one.name.is_none() => format!(
            "## Git\n\n\
             - Your working directory is your own clone of the owner's repository. The remote `origin` is a read-only \
             copy of the owner's repository on their Mac: `git fetch origin` brings in their newest commits.\n\
             {handover}"
        ),
        _ => format!(
            "## Git\n\n\
             - Your working directory holds your own clones of the owner's repositories, one folder each: {}. In each, \
             the remote `origin` is a read-only copy of that repository on the owner's Mac: `git fetch origin` brings \
             in their newest commits.\n\
             - The working directory itself is not a repository, and the owner does not see files outside these \
             folders. If you create another repository here, tell the user: it reaches them only once it is a \
             repository in their folder too.\n\
             {handover}",
            names.join(", ")
        ),
    };
    format!(
        "# You are working inside a sandcastle box\n\n\
         This is an isolated virtual machine on the owner's Mac. Inside it you may run any command without asking.\n\n\
         ## Limits\n\n\
         {credentials}\
         - The network reaches only these hosts, over HTTPS on port 443 unless a port is given: {}. Every other host or port fails. Do not retry or look for a way around \
         it; tell the user which host you needed, and they can allow it.\n\
         - Docker is not available.\n\n\
         {git}",
        allowed_hosts.join(", ")
    )
}

/// The Git remote helper that turns `git push` in the box into a request to
/// the relay at `host:port`. Bash only: `/dev/tcp` needs no extra tool.
pub fn helper_script(host: &str, port: u16) -> String {
    HELPER.replace("@HOST@", host).replace("@PORT@", &port.to_string())
}

/// The `sandcastle-fetch` command in the box, asking the relay at
/// `host:port` to fetch the owner's remote.
pub fn fetch_script(host: &str, port: u16) -> String {
    FETCH_SCRIPT.replace("@HOST@", host).replace("@PORT@", &port.to_string())
}

/// Name of the command in the box.
pub const FETCH_NAME: &str = "sandcastle-fetch";

const FETCH_SCRIPT: &str = r#"#!/bin/bash
# Installed by sandcastle. Asks the owner's Mac to fetch the remote of this
# repository (read-only), then fetches here: the remote's branches show as
# upstream/<branch>. This box itself never talks to the remote.
url="$(git config --get remote.origin.pushurl 2>/dev/null)"
case "$url" in
  sandcastle::*) repo="${url#sandcastle::}" ;;
  *) echo "sandcastle-fetch: run it inside one of the repositories sandcastle set up." >&2; exit 2 ;;
esac
if ! exec 3<>/dev/tcp/@HOST@/@PORT@; then
  echo "sandcastle-fetch: sandcastle on the owner's Mac did not answer." >&2
  exit 1
fi
printf 'POST /fetch HTTP/1.1\r\nHost: @HOST@:@PORT@\r\nContent-Type: text/plain\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' \
  "${#repo}" "$repo" >&3
response="$(cat <&3)"
exec 3<&- 3>&-
head="${response%%$'\r'*}"
status="${head#* }"
status="${status%% *}"
echo "sandcastle: ${response#*$'\r\n\r\n'}" >&2
[ "$status" = 200 ] || exit 1
git fetch --quiet origin && echo "Fetched. The remote's branches are upstream/<branch>."
"#;

/// Name under which Git finds the helper for `sandcastle::` URLs.
pub const HELPER_NAME: &str = "git-remote-sandcastle";

const HELPER: &str = r#"#!/bin/bash
# Installed by sandcastle. `git push` to a sandcastle:: URL asks the owner's
# Mac to publish the branch; this box has no credentials and pushes nothing.
# Git calls this with the remote and the URL after `sandcastle::`, which
# names the repo: `origin` for the box's only one, else its folder name.
repo="$2"

ask() {
  local request="$repo:$1" response head
  if ! exec 3<>/dev/tcp/@HOST@/@PORT@; then
    status=0 message="sandcastle on the owner's Mac did not answer."
    return
  fi
  printf 'POST /push HTTP/1.1\r\nHost: @HOST@:@PORT@\r\nContent-Type: text/plain\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' \
    "${#request}" "$request" >&3
  response="$(cat <&3)"
  exec 3<&- 3>&-
  head="${response%%$'\r'*}"
  status="${head#* }"
  status="${status%% *}"
  message="${response#*$'\r\n\r\n'}"
}

while read -r line; do
  case "$line" in
    capabilities) printf 'push\n\n' ;;
    list*) printf '\n' ;;
    push\ *)
      specs=("${line#push }")
      while read -r line && [ -n "$line" ]; do specs+=("${line#push }"); done
      for spec in "${specs[@]}"; do
        spec="${spec#+}"
        src="${spec%%:*}"
        dst="${spec#*:}"
        case "$src" in
          refs/heads/*)
            ask "${src#refs/heads/}"
            echo "sandcastle: $message" >&2
            case "$status" in
              200) echo "ok $dst" ;;
              202) echo "error $dst waiting for the owner's approval" ;;
              403) echo "error $dst refused" ;;
              *) echo "error $dst failed on the owner's Mac" ;;
            esac ;;
          *)
            echo "sandcastle: only branches can be published, and nothing can be deleted. Use: git push origin <branch>" >&2
            echo "error $dst not a branch" ;;
        esac
      done
      printf '\n' ;;
    '') exit 0 ;;
  esac
done
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_are_plain() {
        for good in ["fix-login", "feature/add_x", "v1.2", "a"] {
            assert!(valid_branch(good), "{good}");
        }
        let long = "x".repeat(201);
        for bad in [
            "", "-force", "/abs", "a//b", "a..b", ".hidden", "a/.b", "trail/", "x.lock", "x.lock/y", "sp ace", "semi;colon",
            "tilde~1", "caret^", "colon:main", "star*", "back\\slash", "new\nline", "ümlaut", long.as_str(),
        ] {
            assert!(!valid_branch(bad), "{bad:?}");
        }
    }

    fn home(test: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("sandcastle-push-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        home
    }

    #[test]
    fn refused_branches_are_remembered_once() {
        let home = home("refused");
        assert!(refused(&home, "sc-a").is_empty());
        note_refused(&home, "sc-a", "one").unwrap();
        note_refused(&home, "sc-a", "one").unwrap();
        note_refused(&home, "sc-a", "two").unwrap();
        assert_eq!(refused(&home, "sc-a"), ["one", "two"]);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn requests_queue_once_per_branch_and_can_be_dismissed() {
        let home = home("queue");
        assert!(pending(&home, "sc-a").unwrap().is_empty());
        enqueue(&home, "sc-a", None, "one", None).unwrap();
        enqueue(&home, "sc-a", None, "two", Some("it changes CI configuration".into())).unwrap();
        enqueue(&home, "sc-a", None, "one", None).unwrap();
        enqueue(&home, "sc-a", Some("stack"), "one", None).unwrap();
        let branches: Vec<String> =
            pending(&home, "sc-a").unwrap().into_iter().map(|r| label(r.repo.as_deref(), &r.branch)).collect();
        assert_eq!(branches, ["two", "one", "stack: one"]);
        dismiss(&home, "sc-a", None, "two").unwrap();
        dismiss(&home, "sc-a", None, "missing").unwrap();
        dismiss(&home, "sc-a", Some("other"), "one").unwrap();
        assert_eq!(pending(&home, "sc-a").unwrap().len(), 2);
        dismiss(&home, "sc-a", Some("stack"), "one").unwrap();
        assert_eq!(pending(&home, "sc-a").unwrap().len(), 1);
        fs::remove_dir_all(home).unwrap();
    }

    fn sh(dir: &Path, script: &str) {
        let status = Command::new("/bin/sh")
            .args(["-ec", script])
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .status()
            .unwrap();
        assert!(status.success(), "{script}");
    }

    /// A host repo with a bare remote, and a branch "fetched from the box".
    fn repo_with_agent_branch(test: &str, agent_commits: &str) -> (PathBuf, PathBuf) {
        let root = home(test);
        fs::create_dir_all(&root).unwrap();
        sh(&root, "git init -q --bare remote.git && git init -q -b main host");
        let host = root.join("host");
        sh(&host, "echo a > a && git add a && git commit -qm base && git remote add origin ../remote.git && git push -q origin main");
        sh(&host, &format!("git checkout -q -b work && {agent_commits} && git update-ref refs/remotes/sandcastle/work HEAD && git checkout -q main && git branch -qD work"));
        (root, host)
    }

    #[test]
    fn summary_lists_only_new_commits_and_push_goes_under_the_prefix() {
        let (root, host) = repo_with_agent_branch("publish", "echo b > b && git add b && git commit -qm 'add b'");
        let summary = summarize(&host, "work").unwrap();
        assert_eq!(summary.commits.len(), 1);
        assert!(summary.commits[0].ends_with("add b"));
        assert!(summary.stat.contains("1 file changed"), "{}", summary.stat);
        assert!(!summary.touches_ci);
        assert!(summarize(&host, "missing").is_err());

        let published = push_to_remote(&host, "work").unwrap();
        assert_eq!((published.remote.as_str(), published.branch.as_str()), ("origin", "sandcastle/work"));
        let refs = git(&root.join("remote.git"), &["for-each-ref", "--format=%(refname)"]).unwrap();
        assert_eq!(refs.lines().collect::<Vec<_>>(), ["refs/heads/main", "refs/heads/sandcastle/work"]);
        // Published commits are known from then on.
        assert!(summarize(&host, "work").unwrap().commits.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_rewritten_branch_replaces_the_published_one_under_a_lease() {
        let (root, host) = repo_with_agent_branch("rewrite", "echo b > b && git add b && git commit -qm 'add b'");
        assert_eq!(summarize(&host, "work").unwrap().drops, 0, "never published: nothing to drop");
        push_to_remote(&host, "work").unwrap();
        sh(&host, "git checkout -q -b other main && echo c > c && git add c && git commit -qm rewritten && git update-ref refs/remotes/sandcastle/work HEAD && git checkout -q main");
        assert_eq!(summarize(&host, "work").unwrap().drops, 1);
        push_to_remote(&host, "work").unwrap();
        let remote_tip = git(&root.join("remote.git"), &["log", "-1", "--format=%s", "refs/heads/sandcastle/work"]).unwrap();
        assert_eq!(remote_tip.trim(), "rewritten");
        assert_eq!(summarize(&host, "work").unwrap().drops, 0);

        // Someone else pushed to the branch: the lease fails, nothing is overwritten.
        sh(&root, "git clone -q remote.git other && cd other && git checkout -q sandcastle/work && echo d > d && git add d && git -c user.name=t -c user.email=t@x.invalid commit -qm theirs && git push -q origin sandcastle/work");
        sh(&host, "git checkout -q -b again main && echo e > e && git add e && git commit -qm again && git update-ref refs/remotes/sandcastle/work HEAD && git checkout -q main");
        assert!(push_to_remote(&host, "work").is_err());
        let remote_tip = git(&root.join("remote.git"), &["log", "-1", "--format=%s", "refs/heads/sandcastle/work"]).unwrap();
        assert_eq!(remote_tip.trim(), "theirs");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn errors_reach_the_agent_without_credentials() {
        let error = "git push to origin failed: fatal: unable to access 'https://bob:ghp_secret@github.com/o/r.git/': 403\n\
                     Authorization: Bearer abc\nremote: rejected, see ssh://git@host.example/x";
        let text = for_agent(error);
        assert!(!text.contains("ghp_secret") && !text.contains("bob"), "{text}");
        assert!(!text.contains("Bearer"), "{text}");
        assert!(text.contains("https://***@github.com/o/r.git/"), "{text}");
        assert!(text.contains("ssh://***@host.example/x"), "{text}");
        assert!(text.contains("403"), "{text}");
        let long = "x\n".repeat(100);
        assert_eq!(for_agent(&long).lines().count(), AGENT_LINES);
        assert!(for_agent(&"é".repeat(3000)).len() <= AGENT_BYTES + "…".len());
    }

    #[test]
    fn ci_changes_are_noticed() {
        let (root, host) = repo_with_agent_branch(
            "ci",
            "mkdir -p .github/workflows && echo x > .github/workflows/ci.yml && git add .github && git commit -qm 'ci' && echo b > b && git add b && git commit -qm 'add b'",
        );
        let summary = summarize(&host, "work").unwrap();
        assert_eq!(summary.commits.len(), 2);
        assert!(summary.touches_ci);
        fs::remove_dir_all(root).unwrap();
    }

    fn source(name: Option<&str>) -> Source {
        Source { name: name.map(str::to_string), git_dir: "/r/.git".into() }
    }

    #[test]
    fn instructions_explain_push_only_with_a_host_repo() {
        let one = [source(None)];
        let with = instructions(&one, &["registry.npmjs.org".into(), "github.com".into()], false);
        assert!(with.contains("git push origin <branch>`.") && with.contains("registry.npmjs.org, github.com"));
        assert!(!instructions(&[], &[], false).contains("git push"));
        assert!(instructions(&one, &[], true).contains("Never read, print or copy that login"));
        let several = instructions(&[source(Some("stack")), source(Some("test"))], &[], false);
        assert!(several.contains("one folder each: `stack`, `test`"), "{several}");
        assert!(several.contains("git push origin <branch>` inside the repository's folder"), "{several}");
    }

    #[test]
    fn the_repo_is_picked_by_name_or_is_the_only_one() {
        assert!(pick(&[], None).is_err());
        assert_eq!(pick(&[source(None)], None).unwrap(), source(None));
        assert!(pick(&[source(None)], Some("x")).is_err());
        let several = [source(Some("stack")), source(Some("test"))];
        assert!(pick(&several, None).unwrap_err().to_string().contains("stack, test"));
        assert_eq!(pick(&several, Some("test")).unwrap(), source(Some("test")));
        assert!(pick(&several, Some("other")).is_err());
    }

    #[test]
    fn the_gate_finds_the_repo_a_request_names() {
        let home = home("gate");
        let gate = |sources: &[Source]| Gate {
            home: home.clone(),
            box_name: "sc-a".into(),
            repos: sources.iter().map(|source| (source.clone(), Vec::new())).collect(),
            fetched: Mutex::new(HashMap::new()),
            log: Log::discard(),
        };
        // The default mode queues; nothing is fetched.
        let several = gate(&[source(Some("stack")), source(Some("test"))]);
        assert!(matches!(several.request("test:fix"), Answer::Queued(_)));
        assert!(matches!(several.request("origin:fix"), Answer::Refused(text) if text.contains("stack, test")));
        assert!(matches!(several.request("test:bad name"), Answer::Refused(_)));
        let one = gate(&[source(None)]);
        assert!(matches!(one.request("origin:main-fix"), Answer::Queued(_)));
        assert!(matches!(one.request("stack:x"), Answer::Refused(_)));
        assert!(matches!(gate(&[]).request("origin:x"), Answer::Refused(text) if text.contains("not a Git repository")));
        let waiting: Vec<String> =
            pending(&home, "sc-a").unwrap().into_iter().map(|r| label(r.repo.as_deref(), &r.branch)).collect();
        assert_eq!(waiting, ["test: fix", "main-fix"]);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_box_can_make_the_mac_fetch_its_remote_at_a_limited_rate() {
        let (root, host) = repo_with_agent_branch("fetch", "true");
        sh(&root, "git clone -q remote.git other && cd other && git checkout -q -B main origin/main && echo n > n && git add n && git -c user.name=t -c user.email=t@x.invalid commit -qm new && git push -q origin main");
        let gate = Gate {
            home: root.join("home"),
            box_name: "sc-a".into(),
            repos: vec![(Source { name: None, git_dir: host.join(".git") }, Vec::new())],
            fetched: Mutex::new(HashMap::new()),
            log: Log::discard(),
        };
        assert!(matches!(gate.fetch("origin"), Answer::Published(text) if text.contains("fetched its remote origin")));
        let tip = git(&host, &["log", "-1", "--format=%s", "refs/remotes/origin/main"]).unwrap();
        assert_eq!(tip.trim(), "new");
        assert!(matches!(gate.fetch("origin"), Answer::Published(text) if text.contains("seconds ago")));
        assert!(matches!(gate.fetch("stack"), Answer::Refused(_)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn helper_has_the_relay_address_filled_in() {
        let script = helper_script("192.168.128.1", 4182);
        assert!(script.contains("/dev/tcp/192.168.128.1/4182"));
        assert!(!script.contains("@HOST@") && !script.contains("@PORT@"));
    }
}
