//! `muundo install` and `muundo uninstall`: tell an agent that muundo is
//! there, and take it back.
//!
//! WHAT IT WRITES, AND NOTHING ELSE. The MCP server is declared where the
//! agent reads its servers — `.mcp.json` in the repository for Claude Code,
//! `config.toml` in the Codex home for Codex — and a short paragraph saying
//! what the server answers goes into the instructions file the agent reads,
//! `CLAUDE.md` or `AGENTS.md`, between two markers. No hook runs on every
//! message, nothing is injected into a conversation, nothing counts tokens:
//! the agent is told once, in the place it is meant to read, and decides.
//!
//! Every write is idempotent, and `uninstall` removes exactly what `install`
//! wrote: the server entry, and the block between the markers. A file that
//! held nothing else is removed with it.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};

/// The agents muundo can be installed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    /// Claude Code: `.mcp.json` and `CLAUDE.md` in the repository.
    Claude,
    /// Codex: `config.toml` in the Codex home, and `AGENTS.md` in the
    /// repository.
    Codex,
}

impl Agent {
    /// The agent a caller names.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
}

/// One file `install` or `uninstall` touched, and what it did to it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Touched {
    /// The file.
    pub file: String,
    /// `created`, `updated`, `unchanged` or `removed`.
    pub action: &'static str,
}

/// The first marker line of the instructions block.
const BEGIN: &str =
    "<!-- muundo:begin — written by `muundo install`, removed by `muundo uninstall` -->";
/// The last marker line.
const END: &str = "<!-- muundo:end -->";
/// The first marker of the Codex server entry.
const TOML_BEGIN: &str =
    "# muundo:begin — written by `muundo install`, removed by `muundo uninstall`";
/// The last marker of the Codex server entry.
const TOML_END: &str = "# muundo:end";

/// What the agent is told: what the server answers, and how to ask it.
const INSTRUCTIONS: &str = "\
## Asking muundo about this code

The `muundo` MCP server answers questions about this repository's structure
from an analysis it keeps, which costs a fraction of reading the files:

- `query` with `kind: \"search\"` and `words`: every declaration whose name
  holds those words. Turn the question into the words a name would use
  (`load go mod`), then search.
- `query` with `kind` `entity`, `callers` or `callees` and a `name` —
  `Class.method` is enough — or `file` and a `path`: what a declaration is,
  who calls it, what it calls, what a file declares.
- `query` with `kind: \"impact\"` and a `name` (a declaration or a file):
  what a change to it reaches — callers, subtypes, importing files, and the
  files to read again before trusting the change.
- `query` with `kind: \"files\"`: every file of the tree, with how many
  declarations each holds. A list cut to fit gives `next_offset`; ask again
  with that `offset` for the next page.
- `current: \".\"` answers about the tree as it is now; `excerpts: true` adds
  the code at each place.
- `architecture` checks the code against the architecture this repository
  declares; `verify` says whether an earlier report still holds.

Each answer names the snapshot it came from and says whether it is complete.
A call muundo could not place is counted, never guessed: `complete: false`
means look further, not that there is nothing else.
";

/// Declare the server and write the instructions for `agent`, for the
/// repository at `dir`. With `dry_run`, say what would change and write
/// nothing.
pub fn install(agent: Agent, dir: &Path, dry_run: bool) -> Result<Vec<Touched>, String> {
    let server = server_command();
    let mut touched = Vec::new();
    match agent {
        Agent::Claude => {
            touched.push(write_mcp_json(
                &dir.join(".mcp.json"),
                Some(&server),
                dry_run,
            )?);
            touched.push(write_block(&dir.join("CLAUDE.md"), true, dry_run)?);
        }
        Agent::Codex => {
            touched.push(write_codex_toml(&codex_config()?, Some(&server), dry_run)?);
            touched.push(write_block(&dir.join("AGENTS.md"), true, dry_run)?);
        }
    }
    Ok(touched)
}

/// Remove what [`install`] wrote for `agent`.
pub fn uninstall(agent: Agent, dir: &Path, dry_run: bool) -> Result<Vec<Touched>, String> {
    let mut touched = Vec::new();
    match agent {
        Agent::Claude => {
            touched.push(write_mcp_json(&dir.join(".mcp.json"), None, dry_run)?);
            touched.push(write_block(&dir.join("CLAUDE.md"), false, dry_run)?);
        }
        Agent::Codex => {
            touched.push(write_codex_toml(&codex_config()?, None, dry_run)?);
            touched.push(write_block(&dir.join("AGENTS.md"), false, dry_run)?);
        }
    }
    Ok(touched)
}

/// The command that starts the MCP server: its bare name when the `PATH`
/// finds it — `.mcp.json` is committed and shared, and a path on this machine
/// means nothing on a colleague's — else the `muundo-mcp` beside this binary,
/// else the name, for a `PATH` set up later to find.
fn server_command() -> String {
    const NAME: &str = "muundo-mcp";
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(NAME).is_file()));
    if on_path {
        return NAME.to_string();
    }
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name(NAME))
        .filter(|path| path.is_file())
        .map_or_else(|| NAME.to_string(), |p| p.to_string_lossy().to_string())
}

/// Where Codex reads its configuration: `$CODEX_HOME/config.toml`, else
/// `~/.codex/config.toml`.
fn codex_config() -> Result<PathBuf, String> {
    let home = match std::env::var_os("CODEX_HOME") {
        Some(home) => PathBuf::from(home),
        None => {
            PathBuf::from(std::env::var_os("HOME").ok_or("neither CODEX_HOME nor HOME is set")?)
                .join(".codex")
        }
    };
    Ok(home.join("config.toml"))
}

/// What a write did, decided by comparing before and after.
fn outcome(path: &Path, before: Option<&str>, after: Option<&str>) -> Touched {
    let action = match (before, after) {
        (None, None) => "unchanged",
        (None, Some(_)) => "created",
        (Some(_), None) => "removed",
        (Some(b), Some(a)) if a == b => "unchanged",
        _ => "updated",
    };
    Touched {
        file: path.to_string_lossy().to_string(),
        action,
    }
}

/// Write `after` over `path` — or remove it — unless nothing changes or this
/// is a dry run.
fn commit(
    path: &Path,
    before: Option<&str>,
    after: Option<&str>,
    dry_run: bool,
) -> Result<Touched, String> {
    let touched = outcome(path, before, after);
    if dry_run || touched.action == "unchanged" {
        return Ok(touched);
    }
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    match after {
        Some(text) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(failed)?;
            }
            std::fs::write(path, text).map_err(failed)?;
        }
        None => std::fs::remove_file(path).map_err(failed)?,
    }
    Ok(touched)
}

/// A file's text, or `None` when there is none.
fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// `.mcp.json` with the `muundo` server set to `server`, or without it.
fn write_mcp_json(path: &Path, server: Option<&str>, dry_run: bool) -> Result<Touched, String> {
    let before = read(path)?;
    let mut config: Value = match &before {
        Some(text) => serde_json::from_str(text)
            .map_err(|e| format!("{} is not JSON this can edit: {e}", path.display()))?,
        None => json!({}),
    };
    let Some(fields) = config.as_object_mut() else {
        return Err(format!("{} does not hold a JSON object", path.display()));
    };
    let servers = fields.entry("mcpServers").or_insert_with(|| json!({}));
    let Some(servers) = servers.as_object_mut() else {
        return Err(format!(
            "`mcpServers` in {} is not an object",
            path.display()
        ));
    };
    match server {
        Some(command) => {
            servers.insert(
                "muundo".to_string(),
                json!({ "type": "stdio", "command": command, "args": [] }),
            );
        }
        None => {
            servers.remove("muundo");
        }
    }
    let empty = servers.is_empty() && fields.len() == 1;
    let after = match (server, empty) {
        (None, true) => None,
        _ => Some(format!(
            "{}\n",
            serde_json::to_string_pretty(&config).unwrap_or_default()
        )),
    };
    let after = if before.is_none() && server.is_none() {
        None
    } else {
        after
    };
    commit(path, before.as_deref(), after.as_deref(), dry_run)
}

/// The Codex configuration with the `muundo` server entry, between its
/// markers, or without it. An entry for `muundo` written by someone else is
/// left alone and refused: replacing it would lose their settings.
fn write_codex_toml(path: &Path, server: Option<&str>, dry_run: bool) -> Result<Touched, String> {
    let before = read(path)?;
    let text = before.clone().unwrap_or_default();
    let without = remove_between(&text, TOML_BEGIN, TOML_END);
    if without.lines().any(|l| l.trim() == "[mcp_servers.muundo]") {
        return Err(format!(
            "{} already declares [mcp_servers.muundo] outside muundo's markers; remove it, or keep it",
            path.display()
        ));
    }
    let after = match server {
        Some(command) => {
            let entry = format!(
                "{TOML_BEGIN}\n[mcp_servers.muundo]\ncommand = {}\nargs = []\n{TOML_END}\n",
                toml_string(command)
            );
            Some(join_blocks(&without, &entry))
        }
        None if without.trim().is_empty() && before.is_some() => None,
        None => before.as_ref().map(|_| without.clone()),
    };
    commit(path, before.as_deref(), after.as_deref(), dry_run)
}

/// A TOML basic string.
fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// An instructions file with muundo's block, between its markers — or
/// without it.
fn write_block(path: &Path, present: bool, dry_run: bool) -> Result<Touched, String> {
    let before = read(path)?;
    let text = before.clone().unwrap_or_default();
    let without = remove_between(&text, BEGIN, END);
    let after = if present {
        Some(join_blocks(
            &without,
            &format!("{BEGIN}\n{INSTRUCTIONS}{END}\n"),
        ))
    } else if without.trim().is_empty() {
        None
    } else {
        Some(without)
    };
    let after = if before.is_none() && !present {
        None
    } else {
        after
    };
    commit(path, before.as_deref(), after.as_deref(), dry_run)
}

/// `text` with every block from a `begin` line to an `end` line taken out,
/// and the blank line left before it.
fn remove_between(text: &str, begin: &str, end: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if !inside && line.trim() == begin {
            inside = true;
            while out.last().is_some_and(|l| l.trim().is_empty()) {
                out.pop();
            }
            continue;
        }
        if inside {
            if line.trim() == end {
                inside = false;
            }
            continue;
        }
        out.push(line);
    }
    let mut joined = out.join("\n");
    if !joined.is_empty() {
        joined.push('\n');
    }
    joined
}

/// `block` appended to `text`, one blank line between them.
fn join_blocks(text: &str, block: &str) -> String {
    if text.trim().is_empty() {
        return block.to_string();
    }
    format!("{}\n\n{block}", text.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that belongs to exactly this call.
    fn scratch(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "muundo-install-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        dir
    }

    #[test]
    fn the_block_goes_in_once_and_comes_out_whole() {
        let dir = scratch("block");
        let file = dir.join("AGENTS.md");
        std::fs::write(&file, "# Rules\n\nBe kind.\n").expect("write");
        assert_eq!(
            write_block(&file, true, false).expect("in").action,
            "updated"
        );
        assert_eq!(
            write_block(&file, true, false).expect("again").action,
            "unchanged"
        );
        let text = std::fs::read_to_string(&file).expect("read");
        assert_eq!(text.matches(BEGIN).count(), 1);
        assert!(text.starts_with("# Rules\n\nBe kind.\n\n<!-- muundo:begin"));
        assert_eq!(
            write_block(&file, false, false).expect("out").action,
            "updated"
        );
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "# Rules\n\nBe kind.\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_held_only_muundo_goes_with_it() {
        let dir = scratch("alone");
        let file = dir.join("CLAUDE.md");
        assert_eq!(
            write_block(&file, true, false).expect("in").action,
            "created"
        );
        assert_eq!(
            write_block(&file, false, false).expect("out").action,
            "removed"
        );
        assert!(!file.exists());
        assert_eq!(
            write_block(&file, false, false).expect("nothing").action,
            "unchanged"
        );
        let mcp = dir.join(".mcp.json");
        assert_eq!(
            write_mcp_json(&mcp, Some("muundo-mcp"), false)
                .expect("in")
                .action,
            "created"
        );
        assert_eq!(
            write_mcp_json(&mcp, None, false).expect("out").action,
            "removed"
        );
        assert!(!mcp.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_servers_are_kept() {
        let dir = scratch("others");
        let mcp = dir.join(".mcp.json");
        std::fs::write(&mcp, r#"{"mcpServers": {"graft": {"command": "graft"}}}"#).expect("write");
        write_mcp_json(&mcp, Some("/opt/muundo-mcp"), false).expect("in");
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&mcp).expect("read")).expect("json");
        assert_eq!(config["mcpServers"]["graft"]["command"], "graft");
        assert_eq!(config["mcpServers"]["muundo"]["command"], "/opt/muundo-mcp");
        write_mcp_json(&mcp, None, false).expect("out");
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&mcp).expect("read")).expect("json");
        assert!(config["mcpServers"].get("muundo").is_none());
        assert_eq!(config["mcpServers"]["graft"]["command"], "graft");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_keeps_its_own_settings_and_refuses_a_muundo_it_did_not_write() {
        let dir = scratch("codex");
        let toml = dir.join("config.toml");
        std::fs::write(&toml, "model = \"o4\"\n").expect("write");
        assert_eq!(
            write_codex_toml(&toml, Some("muundo-mcp"), false)
                .expect("in")
                .action,
            "updated"
        );
        let text = std::fs::read_to_string(&toml).expect("read");
        let parsed: toml::Table = text.parse().expect("still TOML");
        assert_eq!(
            parsed["mcp_servers"]["muundo"]["command"].as_str(),
            Some("muundo-mcp")
        );
        assert_eq!(parsed["model"].as_str(), Some("o4"));
        assert_eq!(
            write_codex_toml(&toml, None, false).expect("out").action,
            "updated"
        );
        assert_eq!(
            std::fs::read_to_string(&toml).expect("read"),
            "model = \"o4\"\n"
        );
        std::fs::write(&toml, "[mcp_servers.muundo]\ncommand = \"mine\"\n").expect("write");
        assert!(write_codex_toml(&toml, Some("muundo-mcp"), false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dry_run_writes_nothing() {
        let dir = scratch("dry");
        let touched = install(Agent::Claude, &dir, true).expect("dry");
        assert_eq!(
            touched.iter().map(|t| t.action).collect::<Vec<_>>(),
            ["created", "created"]
        );
        assert!(std::fs::read_dir(&dir).expect("dir").next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
