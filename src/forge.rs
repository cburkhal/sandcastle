//! Pull requests for published branches, on GitHub, through the `gh` CLI on
//! the Mac with the owner's own login. Used only for boxes whose owner
//! turned on merging (`merge` in the box record).
//!
//! After sandcastle published `sandcastle/<branch>`, [`propose`] opens a pull
//! request from it to the repository's default branch (or finds the open
//! one) and turns on GitHub's auto-merge, so it merges once the required
//! checks pass. Only where the default branch has required status checks:
//! without them auto-merge would merge at once, untested, and the pull
//! request waits for the owner instead.
//!
//! Nothing here ever prompts (`GH_PROMPT_DISABLED`, no input), and nothing
//! here can fail a publish: every problem becomes a sentence for the owner.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

/// What happened after publishing, for the owner and the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The pull request, when there is one.
    pub url: Option<String>,
    /// Whether it was merged, or merges by itself once its checks pass.
    pub auto_merge: bool,
    /// One or two sentences: what was done, or why not.
    pub note: String,
}

/// The `owner/name` of a github.com remote URL, in any of Git's spellings.
pub fn github_slug(url: &str) -> Option<String> {
    let url = url.trim();
    let path = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let plain = |part: &str| {
        !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (plain(owner) && plain(name)).then(|| format!("{owner}/{name}"))
}

/// Open or find the pull request from `head`, then merge it at once
/// (`at_once`) or turn on auto-merge behind the required checks.
/// `remote_url` is the remote `head` was published to; `title` and `body`
/// describe a new pull request. Never fails: problems end up in the note.
pub fn propose(repo: &Path, remote_url: &str, head: &str, title: &str, body: &str, at_once: bool) -> Proposal {
    propose_with(Path::new("gh"), repo, remote_url, head, title, body, at_once)
}

fn propose_with(gh: &Path, repo: &Path, remote_url: &str, head: &str, title: &str, body: &str, at_once: bool) -> Proposal {
    let Some(slug) = github_slug(remote_url) else {
        return note("Not merged: the remote is not on github.com, so sandcastle opened no pull request.");
    };
    match open(gh, repo, &slug, head, title, body, at_once) {
        Ok(proposal) => proposal,
        Err(error) => note(&format!("Not merged: {error:#}")),
    }
}

fn note(text: &str) -> Proposal {
    Proposal { url: None, auto_merge: false, note: text.to_string() }
}

fn open(gh: &Path, repo: &Path, slug: &str, head: &str, title: &str, body: &str, at_once: bool) -> Result<Proposal> {
    let info = api(gh, repo, &[&format!("repos/{slug}")])?;
    let base = info["default_branch"].as_str().ok_or_else(|| anyhow!("GitHub named no default branch for {slug}"))?;
    let owner = slug.split('/').next().unwrap_or_default();

    let open_pulls = api(gh, repo, &[&format!("repos/{slug}/pulls?state=open&head={owner}:{head}&base={base}")])?;
    let (number, url) = match open_pulls.as_array().and_then(|pulls| pulls.first()) {
        Some(pull) => pull_of(pull)?,
        None => pull_of(&api(
            gh,
            repo,
            &[
                "--method",
                "POST",
                &format!("repos/{slug}/pulls"),
                "-f",
                &format!("title={title}"),
                "-f",
                &format!("head={head}"),
                "-f",
                &format!("base={base}"),
                "-f",
                &format!("body={body}"),
            ],
        )?)?,
    };
    let waits = |why: String| Proposal { url: Some(url.clone()), auto_merge: false, note: why };
    // From here on the pull request exists: every problem keeps its link.
    Ok(match merge(gh, repo, slug, base, (number, &url), &info, at_once) {
        Ok(proposal) => proposal,
        Err(error) => waits(format!("Pull request {url} waits for you: {error:#}")),
    })
}

/// `pull`: the pull request's number and link.
fn merge(gh: &Path, repo: &Path, slug: &str, base: &str, (number, url): (u64, &str), info: &Value, at_once: bool) -> Result<Proposal> {
    let method = method(info, slug)?;
    let number = number.to_string();
    if at_once {
        run(gh, repo, &["pr", "merge", &number, "--repo", slug, method])
            .context("merging it was refused (branch protection may require checks or a review)")?;
        return Ok(Proposal { url: Some(url.to_string()), auto_merge: true, note: format!("Pull request {url} was merged into {base}.") });
    }
    if let Some(why) = not_ready(gh, repo, slug, base, info)? {
        return Ok(Proposal { url: Some(url.to_string()), auto_merge: false, note: format!("Pull request {url} waits for you: {why}") });
    }
    run(gh, repo, &["pr", "merge", &number, "--repo", slug, "--auto", method]).context("auto-merge could not be turned on")?;
    Ok(Proposal {
        url: Some(url.to_string()),
        auto_merge: true,
        note: format!("Pull request {url} merges into {base} by itself once its required checks pass."),
    })
}

/// The merge method: the repository decides which exist; sandcastle prefers
/// one commit per pull request on the default branch (owner answer 59).
fn method(info: &Value, slug: &str) -> Result<&'static str> {
    [("allow_squash_merge", "--squash"), ("allow_merge_commit", "--merge"), ("allow_rebase_merge", "--rebase")]
        .into_iter()
        .find(|(setting, _)| info[*setting].as_bool() != Some(false))
        .map(|(_, flag)| flag)
        .ok_or_else(|| anyhow!("{slug} allows no merge method"))
}

/// Why auto-merge behind required checks cannot work here, if it cannot.
fn not_ready(gh: &Path, repo: &Path, slug: &str, base: &str, info: &Value) -> Result<Option<String>> {
    let checks = match required_checks(gh, repo, slug, base) {
        Ok(checks) => checks,
        // GitHub Free has no branch protection or rulesets for private
        // repositories, so there can be no required checks.
        Err(error) if format!("{error:#}").contains("Upgrade to GitHub Pro") => {
            return Ok(Some(format!(
                "{slug} is private on GitHub Free, which has no required status checks or auto-merge for private \
                 repositories. Use GitHub Pro, or \"Merge at once\" if no check is needed."
            )));
        }
        Err(error) => return Err(error),
    };
    if !checks {
        return Ok(Some(format!(
            "{base} has no required status checks, so auto-merge would merge untested. Add required checks to {base}, \
             or choose \"Merge at once\"."
        )));
    }
    if info["allow_auto_merge"].as_bool() != Some(true) {
        return Ok(Some(format!("auto-merge is off for {slug}. Turn on \"Allow auto-merge\" in the repository's settings.")));
    }
    Ok(None)
}

/// Whether merging after publishing can work for the repo at `repo`, as a
/// sentence for the owner when they turn it on (owner answer 62). `at_once`:
/// merge without waiting for checks.
pub fn check(repo: &Path, remote_url: &str, at_once: bool) -> String {
    check_with(Path::new("gh"), repo, remote_url, at_once)
}

fn check_with(gh: &Path, repo: &Path, remote_url: &str, at_once: bool) -> String {
    let Some(slug) = github_slug(remote_url) else {
        return "The remote is not on github.com: sandcastle will open no pull request.".into();
    };
    let ready = || -> Result<Option<String>> {
        let info = api(gh, repo, &[&format!("repos/{slug}")])?;
        let base = info["default_branch"].as_str().ok_or_else(|| anyhow!("GitHub named no default branch for {slug}"))?;
        method(&info, &slug)?;
        if at_once { Ok(None) } else { not_ready(gh, repo, &slug, base, &info) }
    };
    match ready() {
        Ok(None) if at_once => format!("Ready: published branches of {slug} are merged at once."),
        Ok(None) => format!("Ready: {slug} has required checks and allows auto-merge."),
        Ok(Some(why)) => format!("Pull requests will wait for you: {why}"),
        Err(error) => format!("Cannot merge yet: {error:#}"),
    }
}

fn pull_of(pull: &Value) -> Result<(u64, String)> {
    match (pull["number"].as_u64(), pull["html_url"].as_str()) {
        (Some(number), Some(url)) => Ok((number, url.to_string())),
        _ => bail!("GitHub's answer named no pull request"),
    }
}

/// Whether `base` needs status checks to pass before a merge, by branch
/// protection or by a ruleset. Both are readable with read access.
fn required_checks(gh: &Path, repo: &Path, slug: &str, base: &str) -> Result<bool> {
    let branch = api(gh, repo, &[&format!("repos/{slug}/branches/{base}")])?;
    let checks = &branch["protection"]["required_status_checks"];
    let listed = |key: &str| checks[key].as_array().is_some_and(|list| !list.is_empty());
    if checks["enforcement_level"].as_str().is_some_and(|level| level != "off") && (listed("contexts") || listed("checks")) {
        return Ok(true);
    }
    let rules = api(gh, repo, &[&format!("repos/{slug}/rules/branches/{base}")])?;
    Ok(rules
        .as_array()
        .is_some_and(|rules| rules.iter().any(|rule| rule["type"].as_str() == Some("required_status_checks"))))
}

fn api(gh: &Path, repo: &Path, args: &[&str]) -> Result<Value> {
    let mut all = vec!["api"];
    all.extend(args);
    let text = run(gh, repo, &all)?;
    serde_json::from_str(&text).context("GitHub's answer was not JSON")
}

fn run(gh: &Path, repo: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new(gh)
        .args(args)
        .current_dir(repo)
        .stdin(Stdio::null())
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .output()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow!("the GitHub CLI is not installed on this Mac (brew install gh, then gh auth login)")
            }
            _ => anyhow!("could not run gh: {error}"),
        })?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim();
        if said.contains("gh auth login") {
            bail!("the GitHub CLI is not logged in on this Mac (gh auth login)");
        }
        bail!("gh {} failed: {said}", args.first().copied().unwrap_or_default());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn github_remotes_are_recognised_in_every_spelling() {
        for url in [
            "git@github.com:acme/app.git",
            "https://github.com/acme/app",
            "https://github.com/acme/app.git",
            "ssh://git@github.com/acme/app.git",
        ] {
            assert_eq!(github_slug(url).as_deref(), Some("acme/app"), "{url}");
        }
        for url in ["https://gitlab.com/acme/app.git", "https://github.com/acme", "git@github.com:acme/a b.git", "/srv/app.git"] {
            assert_eq!(github_slug(url), None, "{url}");
        }
    }

    /// A fake `gh` that logs its arguments and answers from files named
    /// after the API path's first word after the slug.
    fn fake_gh(test: &str, repo: &str, branch: &str, rules: &str, pulls: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sandcastle-forge-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("repo.json"), repo).unwrap();
        fs::write(dir.join("branch.json"), branch).unwrap();
        fs::write(dir.join("rules.json"), rules).unwrap();
        fs::write(dir.join("pulls.json"), pulls).unwrap();
        fs::write(dir.join("created.json"), r#"{"number": 7, "html_url": "https://github.com/acme/app/pull/7"}"#).unwrap();
        let gh = dir.join("gh");
        fs::write(
            &gh,
            format!(
                r#"#!/bin/bash
d={dir}
echo "$*" >> "$d/log"
case "$*" in
  "api --method POST repos/acme/app/pulls "*) cat "$d/created.json" ;;
  "api repos/acme/app/pulls?"*) cat "$d/pulls.json" ;;
  "api repos/acme/app/branches/"*) cat "$d/branch.json" ;;
  "api repos/acme/app/rules/branches/"*) cat "$d/rules.json" ;;
  "api repos/acme/app") cat "$d/repo.json" ;;
  "pr merge "*) ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac
"#,
                dir = dir.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        (gh, dir)
    }

    const REPO: &str = r#"{"default_branch": "main", "allow_auto_merge": true, "allow_merge_commit": false, "allow_squash_merge": true}"#;
    const PROTECTED: &str = r#"{"protection": {"required_status_checks": {"enforcement_level": "everyone", "contexts": ["test"]}}}"#;

    fn propose_fake(gh: &Path, dir: &Path) -> Proposal {
        propose_with(gh, dir, "git@github.com:acme/app.git", "sandcastle/fix", "fix", "body", false)
    }

    #[test]
    fn a_pull_request_is_opened_and_set_to_merge_when_checks_are_required() {
        let (gh, dir) = fake_gh("auto", REPO, PROTECTED, "[]", "[]");
        let proposal = propose_fake(&gh, &dir);
        assert!(proposal.auto_merge, "{proposal:?}");
        assert_eq!(proposal.url.as_deref(), Some("https://github.com/acme/app/pull/7"));
        let log = fs::read_to_string(dir.join("log")).unwrap();
        assert!(log.contains("head=sandcastle/fix"), "{log}");
        assert!(log.contains("base=main"), "{log}");
        // Merge commits are off in this repo, so squash is next.
        assert!(log.contains("pr merge 7 --repo acme/app --auto --squash"), "{log}");
    }

    #[test]
    fn an_open_pull_request_is_reused_and_a_ruleset_counts_as_required_checks() {
        let open = r#"[{"number": 3, "html_url": "https://github.com/acme/app/pull/3"}]"#;
        let rules = r#"[{"type": "pull_request"}, {"type": "required_status_checks"}]"#;
        let (gh, dir) = fake_gh("reuse", REPO, r#"{"protected": false}"#, rules, open);
        let proposal = propose_fake(&gh, &dir);
        assert!(proposal.auto_merge, "{proposal:?}");
        let log = fs::read_to_string(dir.join("log")).unwrap();
        assert!(!log.contains("--method POST"), "{log}");
        assert!(log.contains("pr merge 3 "), "{log}");
    }

    #[test]
    fn without_required_checks_or_auto_merge_the_pull_request_waits() {
        let (gh, dir) = fake_gh("unchecked", REPO, r#"{"protected": false}"#, "[]", "[]");
        let proposal = propose_fake(&gh, &dir);
        assert!(!proposal.auto_merge);
        assert!(proposal.note.contains("no required status checks"), "{}", proposal.note);
        assert!(!fs::read_to_string(dir.join("log")).unwrap().contains("pr merge"));

        let off = r#"{"default_branch": "main", "allow_auto_merge": false}"#;
        let (gh, dir) = fake_gh("off", off, PROTECTED, "[]", "[]");
        let proposal = propose_fake(&gh, &dir);
        assert!(!proposal.auto_merge);
        assert!(proposal.note.contains("Allow auto-merge"), "{}", proposal.note);
    }

    #[test]
    fn a_private_repo_on_github_free_keeps_its_pull_request_link() {
        let (gh, dir) = fake_gh("free", REPO, PROTECTED, "[]", "[]");
        let script = fs::read_to_string(&gh).unwrap().replace(
            r#"cat "$d/rules.json" ;;"#,
            r#"echo "gh: Upgrade to GitHub Pro or make this repository public to enable this feature. (HTTP 403)" >&2; exit 1 ;;"#,
        );
        fs::write(&gh, script).unwrap();
        // Without classic protection the rules endpoint is asked next.
        fs::write(dir.join("branch.json"), r#"{"protected": false}"#).unwrap();
        let proposal = propose_fake(&gh, &dir);
        assert!(!proposal.auto_merge);
        assert_eq!(proposal.url.as_deref(), Some("https://github.com/acme/app/pull/7"));
        assert!(proposal.note.contains("GitHub Free"), "{}", proposal.note);
    }

    #[test]
    fn merging_at_once_needs_no_checks_and_the_switch_says_what_will_happen() {
        let (gh, dir) = fake_gh("once", REPO, r#"{"protected": false}"#, "[]", "[]");
        let proposal = propose_with(&gh, &dir, "git@github.com:acme/app.git", "sandcastle/fix", "fix", "body", true);
        assert!(proposal.note.contains("was merged"), "{}", proposal.note);
        let log = fs::read_to_string(dir.join("log")).unwrap();
        assert!(log.contains("pr merge 7 --repo acme/app --squash"), "{log}");
        assert!(!log.contains("--auto"), "{log}");
        assert!(!log.contains("rules/branches"), "{log}");

        let url = "https://github.com/acme/app";
        assert!(check_with(&gh, &dir, url, true).starts_with("Ready"));
        assert!(check_with(&gh, &dir, url, false).contains("no required status checks"));
        let (gh, dir) = fake_gh("ready", REPO, PROTECTED, "[]", "[]");
        assert!(check_with(&gh, &dir, url, false).starts_with("Ready"));
        assert!(check_with(&gh, &dir, "https://gitlab.com/a/b", false).contains("not on github.com"));
    }

    #[test]
    fn problems_become_notes() {
        let missing = propose_with(Path::new("/nonexistent/gh"), Path::new("/"), "https://github.com/acme/app", "h", "t", "b", false);
        assert!(missing.note.contains("not installed"), "{}", missing.note);
        let other = propose_with(Path::new("gh"), Path::new("/"), "https://gitlab.com/acme/app", "h", "t", "b", false);
        assert!(other.note.contains("not on github.com"), "{}", other.note);
    }
}
