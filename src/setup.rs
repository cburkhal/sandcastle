//! What must be in place before sandcastle can unlock, as one list of
//! requirements a front end can show. Each module reports its own (the
//! runtime and the secrets store know how they are installed); the core adds
//! its own and puts them in order (`core::setup`).
//!
//! Installing third-party tools stays with the user: a requirement only says
//! what to run or where to download, never runs an installer itself.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Requirement {
    /// Stable name a front end can match, for example "image".
    pub id: &'static str,
    /// Short name of the step, for example "Bitwarden CLI installed".
    pub title: String,
    pub met: bool,
    /// What was found, or what to do. Plain text.
    pub detail: String,
    /// Ways to fix it, shown only while `met` is false.
    pub fixes: Vec<Fix>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Fix {
    /// A command for the user to paste into a terminal.
    Command(String),
    /// A web page to open, for downloads that are not a terminal command.
    Link(String),
    /// A signed installer package the front end downloads, checks against
    /// `sha256` and hands to macOS Installer, which asks the user.
    Installer { url: String, sha256: String },
    /// Open sandcastle's config file in a text editor.
    EditConfig,
    /// Open the front end's settings view.
    Settings,
    /// Something the front end does itself when asked.
    Run(Action),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Build the box image (no root).
    BuildImage,
    /// Log the secrets store's tool in, in the front end's own form.
    SecretsLogin,
}

impl Requirement {
    pub fn met(id: &'static str, title: &str, detail: impl Into<String>) -> Self {
        Requirement { id, title: title.into(), met: true, detail: detail.into(), fixes: Vec::new() }
    }

    pub fn missing(id: &'static str, title: &str, detail: impl Into<String>, fixes: Vec<Fix>) -> Self {
        Requirement { id, title: title.into(), met: false, detail: detail.into(), fixes }
    }
}

/// Whether `program` is found in a folder of `PATH`.
pub fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|folder| folder.join(program).is_file()))
        .unwrap_or(false)
}

/// `word` as one shell word, quoted only when needed.
pub fn shell_word(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:@=".contains(c));
    if plain {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_words_are_quoted_only_when_needed() {
        assert_eq!(shell_word("/Applications/sandcastle.app/Contents/MacOS/sandcastle"), "/Applications/sandcastle.app/Contents/MacOS/sandcastle");
        assert_eq!(shell_word("/Users/a b/sandcastle"), "'/Users/a b/sandcastle'");
        assert_eq!(shell_word("it's"), r"'it'\''s'");
        assert_eq!(shell_word(""), "''");
    }

    #[test]
    fn fixes_serialize_for_the_window() {
        let json = serde_json::to_string(&[Fix::Command("bw login".into()), Fix::EditConfig, Fix::Run(Action::BuildImage)]).unwrap();
        assert_eq!(json, r#"[{"kind":"command","value":"bw login"},{"kind":"edit_config"},{"kind":"run","value":"build_image"}]"#);
    }
}
