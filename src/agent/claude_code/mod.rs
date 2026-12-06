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

use super::{Agent, ConfigFile, ImageSource, Launch, Login};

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
    /// (`https://claude.ai/code?environment=env_...`). The newest one wins.
    fn session_url(&self, output: &str) -> Option<String> {
        output
            .rsplit(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')'))
            .map(|word| word.trim_end_matches(['.', ',', ';', ':']))
            .filter(|word| word.len() > REMOTE_URL.len() + 1 && word.starts_with(REMOTE_URL))
            .filter(|word| matches!(word.as_bytes()[REMOTE_URL.len()], b'/' | b'?'))
            .find(|word| word[REMOTE_URL.len() + 1..].chars().all(|c| c.is_ascii_alphanumeric() || "_-=&/".contains(c)))
            .map(str::to_string)
    }

    fn login(&self) -> Option<Login> {
        // Remote Control asks once whether to enable it and keeps the answer
        // in the home volume; the box has no keyboard, so it is asked here.
        // The INT trap lets Ctrl-C end Remote Control without ending this
        // script (a trap with a command is reset to default in children).
        let script = format!(
            "trap 'true' INT\n\
             cd {repo} || exit 1\n\
             echo 'Step 1 of 3: log in with your Claude subscription (Pro or Max), not an API key.'\n\
             claude auth login || exit 1\n\
             echo\n\
             echo 'Step 2 of 3: Claude Code starts once in the box folder. Confirm the folder if it asks,'\n\
             echo 'then type /exit and press Enter. Nothing else to do in it.'\n\
             read -r -p 'Press Enter to start Claude Code. ' _\n\
             claude\n\
             echo\n\
             echo 'Step 3 of 3: Remote Control starts once. Answer y when it asks to enable it.'\n\
             echo 'When it shows that it is ready, press Ctrl-C. Afterwards the box starts it by itself.'\n\
             read -r -p 'Press Enter to start Remote Control. ' _\n\
             claude remote-control\n\
             test -s {CREDENTIALS} && touch {READY} && echo 'Done. You can close this window.'\n",
            repo = self.repo_dir()
        );
        Some(Login {
            check: vec!["test".into(), "-e".into(), READY.into()],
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
        // Claude Code's own permission prompts stay on, answered in the
        // Claude app (owner decision, 2026-12-06); nobody in the box can
        // turn them off.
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
             tail -f /dev/null | script -qfec 'claude remote-control' /dev/null; \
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
        assert_eq!(ClaudeCode.session_url("evil https://claude.ai/code.example.com/x"), None);
        let output = "Ready: https://claude.ai/code?environment=env_01Ab\n\
                      Session: https://claude.ai/code/session_01XyZ.\n";
        assert_eq!(ClaudeCode.session_url(output).as_deref(), Some("https://claude.ai/code/session_01XyZ"));
    }

    #[test]
    fn the_login_asks_the_remote_control_question_on_a_terminal() {
        let script = &ClaudeCode.login().unwrap().command[2];
        assert!(script.starts_with("trap 'true' INT"));
        assert!(script.find("claude remote-control").unwrap() < script.find(READY).unwrap());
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
