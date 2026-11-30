//! The fleet from herdr-core (`hc`), which runs the Herdr desktop app's
//! terminals.
//!
//! `hc ls --json` lists the terminals: an agent's has a `status`. `hc get`
//! adds its foreground pid, and a Claude Code session id comes from Claude's
//! own `~/.claude/sessions/<pid>.json`, the same file Claude writes for every
//! interactive session. Spaces are named by `where` ("Space / Tab"), ordered
//! the way the app's sidebar shows them when the app is open (`herdr-app ls`).
//! The result is the same [`Entry`] list `herdr agent list` gives, so the rest
//! of the fleet doesn't care where it came from.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{Entry, EntrySession, Polled, Spaces, run_tool};

/// One terminal as `hc ls --json` lists it.
#[derive(Debug, Clone, Deserialize)]
pub struct Terminal {
    pub address: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default, rename = "where")]
    pub place: Option<String>,
}

/// What `hc get <t> --json` adds.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Detail {
    #[serde(default)]
    pub foreground: Option<Foreground>,
    #[serde(default)]
    pub status: Option<Status>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Foreground {
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub app: Option<String>,
}

/// The hc binary: `$HC_BIN`, else `hc` on PATH, else where its installer puts it.
pub fn hc_bin() -> String {
    bin("HC_BIN", "hc")
}

/// The Herdr app's command line, found the same way.
pub fn app_bin() -> String {
    bin("HERDR_APP_BIN", "herdr-app")
}

fn bin(var: &str, name: &str) -> String {
    if let Some(p) = std::env::var(var).ok().filter(|p| !p.is_empty()) {
        return p;
    }
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .any(|d| d.join(name).is_file());
    let local = home().map(|h| h.join(".local/bin").join(name));
    match local {
        Some(l) if !on_path && l.is_file() => l.to_string_lossy().into_owned(),
        _ => name.to_string(),
    }
}

/// Parse `hc ls --json`.
pub fn parse_ls(json: &str) -> Result<Vec<Terminal>, String> {
    #[derive(Deserialize)]
    struct Reply {
        terminals: Vec<Terminal>,
    }
    serde_json::from_str::<Reply>(json)
        .map(|r| r.terminals)
        .map_err(|e| format!("unexpected reply from hc: {e}"))
}

/// Parse `hc get <t> --json`; a reply that doesn't parse is an empty detail.
pub fn parse_get(json: &str) -> Detail {
    serde_json::from_str(json).unwrap_or_default()
}

/// Space names in the app's sidebar order, from `herdr-app ls`.
pub fn parse_app_spaces(json: &str) -> Vec<String> {
    #[derive(Deserialize)]
    struct Reply {
        spaces: Vec<Space>,
    }
    #[derive(Deserialize)]
    struct Space {
        #[serde(default)]
        name: Option<String>,
    }
    serde_json::from_str::<Reply>(json)
        .map(|r| r.spaces.into_iter().filter_map(|s| s.name).collect())
        .unwrap_or_default()
}

/// The agent name the rest of avocado-trope uses for an app name hc reports.
pub fn agent_name(app: &str) -> String {
    match app {
        "claude-code" | "claude" => "claude".to_string(),
        other => other.to_string(),
    }
}

/// The space part of `where` ("Space / Tab"). Space names can hold " / "
/// themselves, so split at the last one.
fn space_of(place: &str) -> &str {
    place.rsplit_once(" / ").map_or(place, |(space, _)| space)
}

/// A Claude Code session id from Claude's per-process file.
pub fn claude_session(sessions_dir: &Path, pid: u32) -> Option<String> {
    #[derive(Deserialize)]
    struct File {
        #[serde(rename = "sessionId")]
        session_id: Option<String>,
    }
    let text = std::fs::read_to_string(sessions_dir.join(format!("{pid}.json"))).ok()?;
    serde_json::from_str::<File>(&text).ok()?.session_id
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn claude_sessions_dir() -> Option<PathBuf> {
    let base = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".claude")))?;
    Some(base.join("sessions"))
}

/// Fold hc's terminals and details into fleet entries, and the space order.
/// `detail` looks one terminal up; `order` is the app's sidebar order, empty
/// when the app isn't running (then spaces keep the order hc lists them in).
pub fn entries(
    terminals: &[Terminal],
    mut detail: impl FnMut(&str) -> Detail,
    order: &[String],
    session: impl Fn(&str, u32) -> Option<String>,
) -> Polled {
    let mut spaces = Spaces::new();
    let mut entries = Vec::new();
    for t in terminals {
        if t.state.as_deref().is_some_and(|s| s != "live") {
            continue;
        }
        // Only agents report a status; a shell has none.
        let Some(status) = t.status.clone() else {
            continue;
        };
        let d = detail(&t.address);
        let app = d
            .status
            .as_ref()
            .and_then(|s| s.app.clone())
            .or_else(|| t.agent.clone())
            .unwrap_or_default();
        let agent = agent_name(&app);
        let pid = d.foreground.as_ref().and_then(|f| f.pid);
        let id = pid.and_then(|pid| session(&agent, pid));
        let space = t.place.as_deref().map(space_of).unwrap_or("").to_string();
        if !space.is_empty() && !spaces.contains_key(&space) {
            let rank = order
                .iter()
                .position(|s| *s == space)
                .map(|i| i as u32 + 1)
                .unwrap_or(1000 + spaces.len() as u32);
            spaces.insert(space.clone(), (space.clone(), rank));
        }
        entries.push(Entry {
            pane_id: t.address.clone(),
            agent: (!agent.is_empty()).then_some(agent),
            agent_status: Some(status),
            name: d.name.clone(),
            terminal_title_stripped: d.title.clone(),
            foreground_cwd: d.foreground.as_ref().and_then(|f| f.cwd.clone()),
            cwd: t.cwd.clone(),
            workspace_id: (!space.is_empty()).then_some(space),
            agent_session: id.map(|v| EntrySession { value: Some(v) }),
        });
    }
    (entries, spaces)
}

/// One poll: list, look each agent up, read the app's space order.
pub async fn poll_entries() -> Result<Polled, String> {
    let hc = hc_bin();
    let terminals = parse_ls(&run_tool(&hc, &["ls", "--json"]).await?)?;
    let mut details = HashMap::new();
    for t in &terminals {
        if t.status.is_some() && t.state.as_deref().is_none_or(|s| s == "live") {
            let json = run_tool(&hc, &["get", &t.address, "--json"])
                .await
                .unwrap_or_default();
            details.insert(t.address.clone(), parse_get(&json));
        }
    }
    let order = match run_tool(&app_bin(), &["ls"]).await {
        Ok(json) => parse_app_spaces(&json),
        Err(_) => Vec::new(),
    };
    let dir = claude_sessions_dir();
    Ok(entries(
        &terminals,
        |a| details.remove(a).unwrap_or_default(),
        &order,
        |agent, pid| match (agent, &dir) {
            ("claude", Some(dir)) => claude_session(dir, pid),
            _ => None,
        },
    ))
}

/// Show an agent's terminal in the Herdr app.
pub async fn focus(terminal: &str) -> Result<String, String> {
    run_tool(&app_bin(), &["do", "pane.focus", "--terminal", terminal]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const LS: &str = r#"{"hidden_finished":1,"terminals":[
        {"address":"t6","agent":"claude-code","cwd":"/Users/me","state":"live","status":"working","turn":2,"where":"Home / Config"},
        {"address":"t7","agent":"zsh","cwd":"/Users/me","state":"live","turn":0,"where":"Home / Shell"},
        {"address":"t8","agent":"codex","cwd":"/src/app","state":"live","status":"idle","where":"Work / A / B"},
        {"address":"t9","agent":"claude-code","state":"finished","status":"done","where":"Home / Old"}]}"#;

    fn get(address: &str) -> Detail {
        parse_get(match address {
            "t6" => {
                r#"{"address":"t6","foreground":{"argv":["claude","-r"],"cwd":"/Users/me/x","pid":35325},"status":{"app":"claude-code","state":"working"},"title":"herdr-session","name":null}"#
            }
            "t8" => r#"{"address":"t8","foreground":{"pid":42},"status":{"app":"codex"}}"#,
            _ => "",
        })
    }

    #[test]
    fn reads_hc_ls() {
        let t = parse_ls(LS).unwrap();
        assert_eq!(t.len(), 4);
        assert_eq!(t[0].place.as_deref(), Some("Home / Config"));
        assert_eq!(t[1].status, None);
        assert!(parse_ls("nope").is_err());
    }

    #[test]
    fn agents_only_live_ones_with_their_session_and_space() {
        let order = vec!["Work".to_string(), "Home".to_string()];
        let (entries, spaces) = entries(&parse_ls(LS).unwrap(), get, &order, |agent, pid| {
            (agent == "claude" && pid == 35325).then(|| "abc".to_string())
        });
        let panes: Vec<_> = entries.iter().map(|e| e.pane_id.as_str()).collect();
        assert_eq!(panes, ["t6", "t8"]);
        let e = &entries[0];
        assert_eq!(e.agent.as_deref(), Some("claude"));
        assert_eq!(e.agent_status.as_deref(), Some("working"));
        assert_eq!(
            e.agent_session.as_ref().unwrap().value.as_deref(),
            Some("abc")
        );
        assert_eq!(e.foreground_cwd.as_deref(), Some("/Users/me/x"));
        assert_eq!(e.terminal_title_stripped.as_deref(), Some("herdr-session"));
        assert_eq!(e.workspace_id.as_deref(), Some("Home"));
        assert_eq!(entries[1].agent.as_deref(), Some("codex"));
        assert!(entries[1].agent_session.is_none());
        // A space name may hold " / ": only the last part is the tab.
        assert_eq!(entries[1].workspace_id.as_deref(), Some("Work / A"));
        assert_eq!(spaces["Home"].1, 2);
        // Not in the app's list: after every listed space.
        assert!(spaces["Work / A"].1 > 2);
    }

    #[test]
    fn without_the_app_spaces_keep_hc_order() {
        let (_, spaces) = entries(&parse_ls(LS).unwrap(), get, &[], |_, _| None);
        assert!(spaces["Home"].1 < spaces["Work / A"].1);
    }

    #[test]
    fn reads_app_space_order() {
        let json = r#"{"spaces":[{"id":"s1","name":"Home","tabs":[]},{"id":"s2","name":"Work"}]}"#;
        assert_eq!(parse_app_spaces(json), ["Home", "Work"]);
        assert!(parse_app_spaces("{").is_empty());
    }

    #[test]
    fn reads_claude_session_file() {
        let dir = std::env::temp_dir().join(format!("trope-hc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("12.json"),
            r#"{"pid":12,"sessionId":"a06e","cwd":"/x"}"#,
        )
        .unwrap();
        assert_eq!(claude_session(&dir, 12).as_deref(), Some("a06e"));
        assert_eq!(claude_session(&dir, 13), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_names_map_to_providers() {
        assert_eq!(agent_name("claude-code"), "claude");
        assert_eq!(agent_name("codex"), "codex");
    }
}
