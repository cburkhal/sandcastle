//! Claude Code as the agent, with the owner's Claude subscription and driven
//! from the Claude app through Remote Control. Behaviour from spike items 10
//! and 11 (Claude Code 2.1.x):
//! - it runs under the box's hardening; the login is stored under
//!   `~/.claude` in the home volume and survives restarts,
//! - Remote Control needs a full login (`claude auth login`), not a
//!   long-lived token from `claude setup-token`,
//! - it needs `api.anthropic.com` and, for the login, `platform.claude.com`.
//!   `mcp-proxy.anthropic.com` would bring the owner's claude.ai connectors
//!   into the box and stays off the allowlist (owner decision, 2026-12-06).
//!
//! Not verified yet: Remote Control as the box's main process with a
//! pseudo-terminal from `script`, and managed settings read from
//! `/etc/claude-code`.

use serde_json::json;

use super::{Agent, ConfigFile, ImageSource, Launch, Login, LoginStep};

/// Must match the version in package.json and package-lock.json.
const VERSION: &str = "2.1.337";
/// Where Claude Code on Linux reads managed settings and the managed
/// `CLAUDE.md`, which the agent cannot change.
const CONFIG_DIR: &str = "/etc/claude-code";
const HOME: &str = "/home/agent";
const REMOTE_URL: &str = "https://claude.ai/code";
/// Written by the login command once the login and the first start in the
/// box's folder are done; the entrypoint waits for it.
const READY: &str = "/home/agent/.sandcastle-login-done";
const CREDENTIALS: &str = "/home/agent/.claude/.credentials.json";
/// Claude Code's own settings, where it records the folder trust and the
/// answer to "Enable Remote Control?" (`remoteDialogSeen`), 2.1.337.
const GLOBAL_CONFIG: &str = "/home/agent/.claude.json";

pub struct ClaudeCode;

impl Agent for ClaudeCode {
    fn kind(&self) -> &'static str {
        "claude-code"
    }

    fn title(&self) -> &'static str {
        "Claude Code"
    }

    fn image(&self) -> ImageSource {
        ImageSource {
            tag: format!("sandcastle-claude-code:{VERSION}"),
            containerfile: include_str!("Containerfile"),
            files: vec![("package.json", include_str!("package.json")), ("package-lock.json", include_str!("package-lock.json"))],
        }
    }

    fn uses_vendor(&self) -> bool {
        false
    }

    fn hosts(&self) -> &'static [&'static str] {
        &["api.anthropic.com", "platform.claude.com"]
    }

    fn remote_url(&self) -> Option<&'static str> {
        Some(REMOTE_URL)
    }

    /// Remote Control prints where it can be reached: a session
    /// (`https://claude.ai/code/session_...`) or its environment
    /// (`https://claude.ai/code?environment=env_...`). It draws them as
    /// terminal hyperlinks, so a link sits between escape sequences, not
    /// spaces. The newest session wins, else the newest environment.
    fn session_url(&self, output: &str) -> Option<String> {
        const MARK: &str = "claude.ai/code";
        let links: Vec<String> = output
            .match_indices(MARK)
            .filter_map(|(at, _)| {
                let rest = &output[at + MARK.len()..];
                let tail: String =
                    rest.chars().take_while(|c| c.is_ascii_alphanumeric() || "_-=&/?".contains(*c)).collect();
                let id = tail.strip_prefix("/session_").map(|id| ("/session_", id));
                let id = id.or_else(|| tail.strip_prefix("?environment=").map(|id| ("?environment=", id)));
                let (kind, id) = id?;
                let id: String = id.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
                (!id.is_empty()).then(|| format!("{REMOTE_URL}{kind}{id}"))
            })
            .collect();
        let newest = |kind: &str| links.iter().rev().find(|link| link.contains(kind)).cloned();
        newest("/session_").or_else(|| newest("?environment="))
    }

    fn login(&self) -> Option<Login> {
        let repo = self.repo_dir();
        // `claude remote-control` asks for the folder trust and whether to
        // enable it, once each, as plain lines (no full-screen view), and
        // keeps the answers in the home volume. The box has no keyboard, so
        // this is where they are answered. The INT trap lets Ctrl-C end
        // Remote Control without ending this script (a trap with a command
        // is reset to default in children).
        let script = format!(
            "trap 'true' INT\n\
             cd {repo} || exit 1\n\
             echo 'Step 1 of 3: sign in with your Claude subscription (Pro or Max), not an API key.'\n\
             claude auth login || exit 1\n\
             echo\n\
             echo 'Step 2 of 3: answer y to trust the folder and y to enable Remote Control.'\n\
             echo 'Step 3 of 3: when Remote Control shows its link, press Ctrl-C.'\n\
             echo\n\
             claude remote-control\n\
             test -s {CREDENTIALS} && touch {READY} && echo && echo 'Done. You can close this window; the box starts Remote Control by itself.'\n"
        );
        // Done steps, read from what Claude Code stores. The marker wins, so
        // a changed settings format cannot keep a finished login open.
        let progress = format!(
            "test -e {READY} && {{ echo 3; exit; }}\n\
             test -s {CREDENTIALS} || {{ echo 0; exit; }}\n\
             node -e 'const c = JSON.parse(require(\"fs\").readFileSync(\"{GLOBAL_CONFIG}\", \"utf8\")); \
             process.exit(c.remoteDialogSeen && c.projects?.[\"{repo}\"]?.hasTrustDialogAccepted ? 0 : 1)' 2>/dev/null && echo 2 || echo 1\n"
        );
        Some(Login {
            steps: vec![
                LoginStep {
                    title: "Sign in to Claude",
                    hint: "In the Terminal window: open the link, sign in with your Claude subscription (Pro or Max, not an API key) and paste the code back.",
                },
                LoginStep {
                    title: "Trust the folder and enable Remote Control",
                    hint: "In the Terminal window: answer y to both questions.",
                },
                LoginStep {
                    title: "Stop the trial run",
                    hint: "When Remote Control shows its link in the Terminal window, press Ctrl-C there. The box then starts Remote Control by itself; close the window.",
                },
            ],
            progress: vec!["bash".into(), "-c".into(), progress],
            command: vec!["bash".into(), "-c".into(), script],
        })
    }

    fn terminal(&self) -> Option<Vec<String>> {
        Some(vec!["bash".into(), "-c".into(), format!("cd {} && exec claude", self.repo_dir())])
    }

    fn uid(&self) -> u32 {
        1001
    }

    fn home(&self) -> &str {
        HOME
    }

    fn workspace(&self) -> &str {
        "/workspace"
    }

    fn config_dir(&self) -> &str {
        CONFIG_DIR
    }

    fn config(&self, _llm_base_url: Option<&str>, _models: &[String], instructions: &str) -> Vec<ConfigFile> {
        // Sessions run in auto mode (Remote Control's start sets it): Claude
        // Code's classifier approves lower-risk actions and blocks the rest
        // (owner decision, 2026-12-06; the box is the safety layer). Turning
        // all checks off stays impossible from inside the box.
        let settings = json!({
            "permissions": { "disableBypassPermissionsMode": "disable" },
        });
        vec![
            ConfigFile {
                name: "managed-settings.json",
                content: serde_json::to_string_pretty(&settings).expect("JSON values serialize"),
            },
            // The managed CLAUDE.md is read in every session, whatever the
            // repo's own CLAUDE.md says.
            ConfigFile { name: "CLAUDE.md", content: instructions.to_string() },
        ]
    }

    fn launch(&self, _password: &str, wait_for: (&str, u16), label: &str) -> Launch {
        let (host, port) = wait_for;
        // Remote Control needs a terminal; `script` (util-linux, in the base
        // image) gives it one. `script` ends the session when its input
        // ends, and a detached box has none, so `tail -f /dev/null` keeps an
        // input open that never sends anything. It starts only once the
        // owner has logged in; its exit status ends up in the box's output.
        let script = format!(
            "until (exec 3<>/dev/tcp/{host}/{port}) 2>/dev/null; do sleep 0.2; done; \
             export PATH={CONFIG_DIR}/bin:$PATH; cd {repo} || exit 1; \
             until test -e {READY}; do sleep 2; done; \
             echo 'sandcastle: starting Remote Control'; \
             tail -f /dev/null | script -qfec 'claude remote-control --permission-mode auto' /dev/null; \
             status=$?; echo \"sandcastle: Remote Control ended with exit status $status\"; exit $status",
            repo = self.repo_dir()
        );
        Launch {
            command: vec!["bash".into(), "-c".into(), script],
            env: vec![
                ("HOME".to_string(), HOME.to_string()),
                // Session names in the Claude app start with the folder
                // name instead of the box's host name.
                ("CLAUDE_REMOTE_CONTROL_SESSION_NAME_PREFIX".to_string(), label.to_string()),
                ("DISABLE_AUTOUPDATER".to_string(), "1".to_string()),
                // Not CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: it also turns
                // off the feature flags Remote Control needs (first test on
                // the Mac, 2026-12-06). Telemetry hosts stay refused anyway.
                ("DISABLE_TELEMETRY".to_string(), "1".to_string()),
                ("DISABLE_ERROR_REPORTING".to_string(), "1".to_string()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_pins_the_same_version_as_the_tag() {
        let image = ClaudeCode.image();
        assert!(image.tag.ends_with(VERSION));
        for (name, content) in &image.files {
            assert!(content.contains(&format!("\"{VERSION}\"")) || content.contains(&format!("-{VERSION}.tgz")), "{name}");
        }
        assert!(image.containerfile.contains("npm ci"));
    }

    #[test]
    fn connectors_stay_out_and_prompts_stay_on() {
        assert!(!ClaudeCode.hosts().iter().any(|host| host.contains("mcp")));
        let files = ClaudeCode.config(None, &[], "RULES");
        assert!(files[0].content.contains("disableBypassPermissionsMode"));
        assert_eq!((files[1].name, files[1].content.as_str()), ("CLAUDE.md", "RULES"));
    }

    #[test]
    fn feature_flags_stay_on_for_remote_control() {
        let launch = ClaudeCode.launch("", ("192.168.128.1", 4181), "my-repo");
        assert!(!launch.env.iter().any(|(name, _)| name == "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"));
    }

    #[test]
    fn the_newest_session_link_wins() {
        assert_eq!(ClaudeCode.session_url("no link here"), None);
        assert_eq!(ClaudeCode.session_url("see https://claude.ai/code for all"), None);
        assert_eq!(ClaudeCode.session_url("https://claude.ai/code/routines"), None);
        let output = "\u{1b}]8;;https://claude.ai/code?environment=env_01Ab\u{7}env\u{1b}]8;;\u{7}\n\
                      \u{1b}[2C\u{1b}]8;;https://claude.ai/code/session_01XyZ\u{1b}\\claude.ai/code/session_01XyZ\u{1b}]8;;\u{1b}\\\n\
                      later https://claude.ai/code?environment=env_02Cd\n";
        assert_eq!(ClaudeCode.session_url(output).as_deref(), Some("https://claude.ai/code/session_01XyZ"));
        assert_eq!(
            ClaudeCode.session_url("x https://claude.ai/code?environment=env_02Cd.").as_deref(),
            Some("https://claude.ai/code?environment=env_02Cd")
        );
    }

    #[test]
    fn the_login_answers_remote_control_on_a_terminal() {
        let login = ClaudeCode.login().unwrap();
        let script = &login.command[2];
        assert!(script.starts_with("trap 'true' INT"));
        assert!(script.find("claude remote-control").unwrap() < script.find(READY).unwrap());
        // No full-screen Claude Code: it covered the instructions.
        assert!(!script.lines().any(|line| line.trim() == "claude"));
        assert_eq!(login.steps.len(), 3);
    }

    #[test]
    fn login_progress_counts_the_done_steps() {
        let progress = &ClaudeCode.login().unwrap().progress[2];
        let mut scratch = std::env::temp_dir();
        scratch.push(format!("sandcastle-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join(".claude")).unwrap();
        let dir = scratch.to_str().unwrap();
        let script = progress.replace(HOME, dir);
        let run = || {
            let out = std::process::Command::new("bash").arg("-c").arg(&script).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        assert_eq!(run(), "0");
        std::fs::write(scratch.join(".claude/.credentials.json"), "{}").unwrap();
        assert_eq!(run(), "1");
        if std::process::Command::new("node").arg("--version").output().is_ok() {
            let repo = ClaudeCode.repo_dir();
            let config = format!(r#"{{"remoteDialogSeen": true, "projects": {{"{repo}": {{"hasTrustDialogAccepted": true}}}}}}"#);
            std::fs::write(scratch.join(".claude.json"), config).unwrap();
            assert_eq!(run(), "2");
        }
        std::fs::write(scratch.join(".sandcastle-login-done"), "").unwrap();
        assert_eq!(run(), "3");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn remote_control_sessions_run_in_auto_mode() {
        let script = &ClaudeCode.launch("", ("192.168.128.1", 4181), "x").command[2];
        assert!(script.contains("claude remote-control --permission-mode auto"));
    }

    #[test]
    fn sessions_are_named_after_the_folder() {
        let launch = ClaudeCode.launch("", ("192.168.128.1", 4181), "my-repo");
        assert!(launch.env.contains(&("CLAUDE_REMOTE_CONTROL_SESSION_NAME_PREFIX".to_string(), "my-repo".to_string())));
    }

    #[test]
    fn remote_control_starts_after_the_relay_and_the_login() {
        let script = &ClaudeCode.launch("", ("192.168.128.1", 4181), "my-repo").command[2];
        let relay = script.find("/dev/tcp/192.168.128.1/4181").unwrap();
        let login = script.find(READY).unwrap();
        assert!(relay < login && login < script.find("claude remote-control").unwrap());
    }
}
