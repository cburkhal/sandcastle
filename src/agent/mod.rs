//! Agent module: what runs inside the box.
//!
//! The core only talks to [`Agent`]. This interface is the leakiest of the
//! three modules: swapping the agent is real work, but it stays in here.

pub mod claude_code;
pub mod opencode;

/// The agent a box runs when its record names none (boxes from before
/// there was a choice).
pub const DEFAULT_KIND: &str = "opencode";

/// Every agent sandcastle can run, the default first.
pub fn all() -> [&'static dyn Agent; 2] {
    [&opencode::OpenCode, &claude_code::ClaudeCode]
}

/// The agent of that kind, if there is one.
pub fn by_kind(kind: &str) -> Option<&'static dyn Agent> {
    all().into_iter().find(|agent| agent.kind() == kind)
}

/// How to build the agent's image.
pub struct ImageSource {
    /// Local tag for the built image.
    pub tag: String,
    /// Contents of the Containerfile (OCI image build file).
    pub containerfile: &'static str,
    /// Further files the Containerfile copies, by name in the build folder.
    pub files: Vec<(&'static str, &'static str)>,
}

/// A web UI served by the agent in the box, which the relay's UI gateway
/// puts behind its login.
pub struct WebUi {
    /// Port of the agent's web UI and API inside the box.
    pub port: u16,
    /// Path that answers 200 without credentials once the agent is up.
    pub health_path: &'static str,
    /// User name for the agent's API (HTTP Basic Auth).
    pub api_user: &'static str,
}

/// An agent that needs its own login in the box, kept in its home volume.
pub struct Login {
    /// The steps the owner goes through, in order, so a front end can show
    /// where they are while the login runs on a terminal.
    pub steps: Vec<LoginStep>,
    /// Prints how many of `steps` are done (0 to all); all done means
    /// logged in.
    pub progress: Vec<String>,
    /// Run on a terminal attached to the box; does the login.
    pub command: Vec<String>,
}

pub struct LoginStep {
    pub title: &'static str,
    /// What to do for this step, in a sentence or two.
    pub hint: &'static str,
}

/// The agent's configuration file, written on the host and mounted read-only.
pub struct ConfigFile {
    pub name: &'static str,
    pub content: String,
}

/// How to start the agent in a box.
pub struct Launch {
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
}

pub trait Agent: Send + Sync {
    /// Name in the config and the box record, e.g. "opencode".
    fn kind(&self) -> &'static str;
    /// Name for people, e.g. "OpenCode".
    fn title(&self) -> &'static str;
    fn image(&self) -> ImageSource;
    /// Whether the agent reaches its models through a vendor and the LLM
    /// relay. An agent that does not brings its own model access.
    fn uses_vendor(&self) -> bool {
        true
    }
    /// Hosts this agent needs on top of the allowlist, for its own service.
    fn hosts(&self) -> &'static [&'static str] {
        &[]
    }
    /// The web UI the relay serves, if the agent has one.
    fn web_ui(&self) -> Option<WebUi> {
        None
    }
    /// Where the owner talks to an agent without a web UI.
    fn remote_url(&self) -> Option<&'static str> {
        None
    }
    /// A link straight to the agent's running session, found in the box's
    /// output, when the agent prints one.
    fn session_url(&self, _output: &str) -> Option<String> {
        None
    }
    /// The agent's own login, if it needs one.
    fn login(&self) -> Option<Login> {
        None
    }
    /// The agent on a terminal attached to the box, if it has a terminal UI.
    fn terminal(&self) -> Option<Vec<String>> {
        None
    }
    /// Numeric user the agent runs as; volumes are handed to this user.
    fn uid(&self) -> u32;
    /// Home directory of that user; gets its own volume.
    fn home(&self) -> &str;
    /// Directory that holds the box's clone of the repo; gets its own volume.
    fn workspace(&self) -> &str;
    /// The box's clone of the repo; the agent works here.
    fn repo_dir(&self) -> String {
        format!("{}/repo", self.workspace())
    }
    /// Directory in the box where the configuration is mounted read-only.
    fn config_dir(&self) -> &str;
    /// Files for [`Agent::config_dir`]: configuration that points the agent
    /// at an OpenAI-compatible endpoint (the relay, for an agent that
    /// [`Agent::uses_vendor`]), lists the models it may use, and makes every
    /// chat start with `instructions` (Markdown, about the box itself). The
    /// agent cannot change them.
    fn config(&self, llm_base_url: Option<&str>, models: &[String], instructions: &str) -> Vec<ConfigFile>;
    /// Where the browser should go right after login, as a path of the
    /// agent's UI, so the user lands in a chat and not on an empty start
    /// page. `origin` is the address the browser uses. `api(method, path,
    /// body)` sends an authenticated request to the agent's API and returns
    /// the response body. Any failure must fall back to `/`.
    fn landing_path(&self, _origin: &str, _api: &dyn Fn(&str, &str, &str) -> anyhow::Result<String>) -> String {
        "/".to_string()
    }
    /// Process and environment. `password` protects the agent's web UI and
    /// API, if it has one; only the relay knows it. `label` names the box
    /// for the owner (the folder name), for agents that show one. The agent must not start before `wait_for` (host, port)
    /// accepts connections: the box runs before the relay can listen. By then
    /// the clone in [`Agent::repo_dir`] exists, and the agent starts in it.
    /// Programs in the `bin` folder of [`Agent::config_dir`] must be on the
    /// agent's `PATH`: sandcastle puts its Git helper there.
    fn launch(&self, password: &str, wait_for: (&str, u16), label: &str) -> Launch;
}
