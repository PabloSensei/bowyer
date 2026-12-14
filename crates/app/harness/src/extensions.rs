//! The MCP servers, plugins and skills each harness is configured with, read from its own
//! config files through the environment, so remote hosts work too. Switching a Claude Code plugin
//! on or off writes `enabledPlugins` in its settings, after a backup of the file.

use std::collections::HashSet;
use std::io;

use envs::{Environment, ReadRange};
use model::HarnessKind;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionKind {
    Mcp,
    Plugin,
    /// A folder with a `SKILL.md` that Claude Code loads when its description fits the task.
    Skill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extension {
    pub kind: ExtensionKind,
    pub name: String,
    /// Where it is configured: "user", "project", "local".
    pub scope: &'static str,
    pub enabled: bool,
    /// The command or URL of a server, the description of a skill.
    pub detail: String,
    /// Whether the window can switch it.
    pub toggleable: bool,
}

/// The key of the name the panel gives the scope an extension is configured in, `None`
/// for a scope without a translation.
pub fn scope_key(scope: &str) -> Option<&'static str> {
    match scope {
        "user" => Some("ext.scope_user"),
        "project" => Some("ext.scope_project"),
        "local" => Some("ext.scope_local"),
        _ => None,
    }
}

fn read_json(env: &dyn Environment, path: &str) -> Option<Value> {
    let bytes = env.read(path, ReadRange::All).ok()?;
    // An editor on Windows may save the file with a byte order mark.
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()
}

fn server_detail(server: &Value) -> String {
    if let Some(url) = server.get("url").and_then(Value::as_str) {
        return url.to_owned();
    }
    let command = server
        .get("command")
        .map(|command| match command {
            Value::Array(parts) => parts.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
            other => other.as_str().unwrap_or_default().to_owned(),
        })
        .unwrap_or_default();
    let args = server
        .get("args")
        .and_then(Value::as_array)
        .map(|args| args.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    format!("{command} {args}").trim().to_owned()
}

fn servers_of(map: Option<&Value>, scope: &'static str, disabled: &[String], out: &mut Vec<Extension>) {
    let Some(map) = map.and_then(Value::as_object) else { return };
    for (name, server) in map {
        let enabled = !disabled.contains(name) && server.get("enabled").and_then(Value::as_bool) != Some(false);
        out.push(Extension {
            kind: ExtensionKind::Mcp,
            name: name.clone(),
            scope,
            enabled,
            detail: server_detail(server),
            toggleable: false,
        });
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The segments of a TOML table name after `[mcp_servers.`: a quoted key may hold a dot
/// (`"my.server"` or `'my.server'` is one name), while a bare dot starts the table of a
/// server (`docs.env` is the nested table of `docs`).
fn table_segments(rest: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut chars = rest.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            ']' => break,
            '.' | ' ' | '\t' => {
                chars.next();
            }
            '"' => {
                chars.next();
                let mut name = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                name.push(escaped);
                            }
                        }
                        '"' => break,
                        other => name.push(other),
                    }
                }
                segments.push(name);
            }
            '\'' => {
                // A literal key: no escapes, up to the next quote.
                chars.next();
                segments.push(chars.by_ref().take_while(|&c| c != '\'').collect());
            }
            _ => {
                let mut name = String::new();
                while let Some(&c) = chars.peek() {
                    if matches!(c, '.' | ']' | ' ' | '\t') {
                        break;
                    }
                    name.push(c);
                    chars.next();
                }
                segments.push(name);
            }
        }
    }
    segments
}

/// Normalizes a Codex `SKILL.md` path from `config.toml` for matching against scanned folders.
fn normalize_skill_path(path: &str) -> String {
    let clean = path.trim().trim_matches('"').trim_matches('\'').replace('\\', "/");
    let clean = clean.strip_suffix("/SKILL.md").unwrap_or(&clean);
    clean.to_ascii_lowercase()
}

/// MCP servers (`[mcp_servers.NAME]`), plugins (`[plugins."NAME"]`) and disabled skill folders
/// (`[[skills.config]]` with `enabled = false`) read from Codex's `config.toml`.
fn codex_config_extensions(toml: &str) -> (Vec<Extension>, HashSet<String>) {
    enum Section {
        Server(usize),
        Plugin(usize),
        SkillConfig { path: Option<String>, enabled: bool },
    }
    let mut out: Vec<Extension> = Vec::new();
    let mut disabled_skills: HashSet<String> = HashSet::new();
    let mut current: Option<Section> = None;
    let flush_skill = |section: Option<Section>, disabled: &mut HashSet<String>| {
        if let Some(Section::SkillConfig { path: Some(path), enabled: false }) = section {
            disabled.insert(normalize_skill_path(&path));
        }
    };
    for line in toml.lines() {
        let line = line.trim();
        if line == "[[skills.config]]" {
            flush_skill(current.take(), &mut disabled_skills);
            current = Some(Section::SkillConfig { path: None, enabled: true });
            continue;
        }
        if let Some(rest) = line.strip_prefix("[mcp_servers.") {
            flush_skill(current.take(), &mut disabled_skills);
            current = match table_segments(rest).split_first() {
                Some((name, [])) => {
                    out.push(Extension {
                        kind: ExtensionKind::Mcp,
                        name: name.clone(),
                        scope: "user",
                        enabled: true,
                        detail: String::new(),
                        toggleable: false,
                    });
                    Some(Section::Server(out.len() - 1))
                }
                // A nested table (`env`, `tools`…) of a server: its keys are not the server's.
                _ => None,
            };
            continue;
        }
        if let Some(rest) = line.strip_prefix("[plugins.") {
            flush_skill(current.take(), &mut disabled_skills);
            current = match table_segments(rest).split_first() {
                Some((name, [])) => {
                    out.push(Extension {
                        kind: ExtensionKind::Plugin,
                        name: name.clone(),
                        scope: "user",
                        enabled: true,
                        detail: String::new(),
                        toggleable: false,
                    });
                    Some(Section::Plugin(out.len() - 1))
                }
                _ => None,
            };
            continue;
        }
        if line.starts_with('[') {
            flush_skill(current.take(), &mut disabled_skills);
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let key = key.trim();
        let value = value.trim();
        match &mut current {
            Some(Section::Server(ix)) => {
                if let Some(ext) = out.get_mut(*ix) {
                    match key {
                        "enabled" => ext.enabled = value != "false",
                        "command" | "url" => ext.detail = value.trim_matches('"').trim_matches('\'').to_owned(),
                        _ => {}
                    }
                }
            }
            Some(Section::Plugin(ix)) => {
                if key == "enabled"
                    && let Some(ext) = out.get_mut(*ix)
                {
                    ext.enabled = value != "false";
                }
            }
            Some(Section::SkillConfig { path, enabled }) => match key {
                "path" => *path = Some(value.to_owned()),
                "enabled" => *enabled = value != "false",
                _ => {}
            },
            None => {}
        }
    }
    flush_skill(current, &mut disabled_skills);
    (out, disabled_skills)
}

#[cfg(test)]
fn codex_servers(toml: &str) -> Vec<Extension> {
    codex_config_extensions(toml).0
}

/// The name and description in the front matter of a `SKILL.md`: `name: x` and
/// `description: y`, a quoted value, or a block (`>` or `|`) on the lines under it.
fn skill_front(text: &str) -> Option<(String, String)> {
    // An editor on Windows may save the file with a byte order mark before `---`.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let front: Vec<&str> = lines.take_while(|line| line.trim() != "---").collect();
    let value = |key: &str| -> Option<String> {
        let at = front.iter().position(|line| line.strip_prefix(key).is_some_and(|rest| rest.starts_with(':')))?;
        let first = front[at][key.len() + 1..].trim();
        let text = if matches!(first, ">" | "|" | ">-" | "|-" | ">+" | "|+") {
            front[at + 1..].iter().take_while(|line| line.starts_with(' ') || line.starts_with('\t')).map(|line| line.trim()).collect::<Vec<_>>().join(" ")
        } else {
            first.trim_matches('"').trim_matches('\'').to_owned()
        };
        Some(text)
    };
    let name = value("name").filter(|name| !name.is_empty())?;
    Some((name, value("description").unwrap_or_default()))
}

/// The skills in the folders of `dir`, each with a `SKILL.md`; `toggleable` is whether the
/// window may switch them, and `off` tells the ones turned off by name.
fn skills_in(env: &dyn Environment, dir: &str, scope: &'static str, toggleable: bool, off: &dyn Fn(&str) -> bool, out: &mut Vec<Extension>) {
    let Ok(entries) = env.read_dir(dir) else { return };
    let mut found: Vec<Extension> = entries
        .iter()
        .filter(|entry| entry.is_dir)
        .filter_map(|entry| {
            let bytes = env.read(&env.join(&entry.path, "SKILL.md"), ReadRange::All).ok()?;
            let folder = entry.path.rsplit(['/', '\\']).next().unwrap_or_default().to_owned();
            let (name, description) = skill_front(&String::from_utf8_lossy(&bytes)).unwrap_or((folder, String::new()));
            let enabled = !off(&name);
            Some(Extension { kind: ExtensionKind::Skill, name, scope, enabled, detail: description, toggleable })
        })
        .collect();
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out.extend(found);
}

pub fn list(env: &dyn Environment, harness: &HarnessKind, cwd: Option<&str>) -> io::Result<Vec<Extension>> {
    let home = env.home()?;
    let mut out = Vec::new();
    match harness {
        HarnessKind::Claude => {
            let claude = history::claude_config_dir(env, &home);
            let global = read_json(env, &history::claude_global_config(env, &home));
            let project = cwd.and_then(|cwd| {
                global.as_ref()?.get("projects")?.as_object()?.iter().find_map(|(path, value)| {
                    (path.replace('\\', "/").eq_ignore_ascii_case(&cwd.replace('\\', "/"))).then(|| value.clone())
                })
            });
            let disabled = strings(project.as_ref().and_then(|p| p.get("disabledMcpServers")));
            servers_of(global.as_ref().and_then(|g| g.get("mcpServers")), "user", &disabled, &mut out);
            servers_of(project.as_ref().and_then(|p| p.get("mcpServers")), "local", &disabled, &mut out);
            if let Some(cwd) = cwd {
                let disabled_json = strings(project.as_ref().and_then(|p| p.get("disabledMcpjsonServers")));
                let file = read_json(env, &env.join(cwd, ".mcp.json"));
                servers_of(file.as_ref().and_then(|f| f.get("mcpServers")), "project", &disabled_json, &mut out);
            }
            let settings = read_json(env, &env.join(&claude, "settings.json"));
            if let Some(plugins) = settings.as_ref().and_then(|s| s.get("enabledPlugins")).and_then(Value::as_object) {
                for (name, enabled) in plugins {
                    out.push(Extension {
                        kind: ExtensionKind::Plugin,
                        name: name.clone(),
                        scope: "user",
                        enabled: enabled.as_bool().unwrap_or(false),
                        detail: String::new(),
                        toggleable: env.id().is_local(),
                    });
                }
            }
            // Skills: the user's, then the project's. A skill is off by `skillOverrides`, the
            // project's local settings over its shared ones over the user's.
            let overrides = |settings: Option<&Value>| settings.and_then(|s| s.get("skillOverrides")).cloned();
            let layers: Vec<Value> = [
                cwd.and_then(|cwd| read_json(env, &env.join(&env.join(cwd, ".claude"), "settings.local.json"))),
                cwd.and_then(|cwd| read_json(env, &env.join(&env.join(cwd, ".claude"), "settings.json"))),
                settings.clone(),
            ]
            .iter()
            .filter_map(|layer| overrides(layer.as_ref()))
            .collect();
            let off = |name: &str| layers.iter().find_map(|layer| layer.get(name).and_then(Value::as_str)) == Some("off");
            skills_in(env, &env.join(&claude, "skills"), "user", env.id().is_local(), &off, &mut out);
            if let Some(cwd) = cwd {
                skills_in(env, &env.join(&env.join(cwd, ".claude"), "skills"), "project", env.id().is_local(), &off, &mut out);
            }
        }
        HarnessKind::Codex => {
            let codex = env.join(&home, ".codex");
            let path = env.join(&codex, "config.toml");
            let mut disabled_skills = HashSet::new();
            if let Ok(bytes) = env.read(&path, ReadRange::All) {
                let (extensions, disabled) = codex_config_extensions(&String::from_utf8_lossy(&bytes));
                out.extend(extensions);
                disabled_skills = disabled;
            }
            let scan_skills = |dir: &str, scope: &'static str, out: &mut Vec<Extension>| {
                let Ok(entries) = env.read_dir(dir) else { return };
                let mut found: Vec<Extension> = entries
                    .iter()
                    .filter(|entry| entry.is_dir)
                    .filter(|entry| !entry.path.rsplit(['/', '\\']).next().unwrap_or_default().starts_with('.'))
                    .filter_map(|entry| {
                        let bytes = env.read(&env.join(&entry.path, "SKILL.md"), ReadRange::All).ok()?;
                        let folder = entry.path.rsplit(['/', '\\']).next().unwrap_or_default().to_owned();
                        let (name, description) = skill_front(&String::from_utf8_lossy(&bytes)).unwrap_or((folder, String::new()));
                        let enabled = !disabled_skills.contains(&normalize_skill_path(&entry.path));
                        Some(Extension { kind: ExtensionKind::Skill, name, scope, enabled, detail: description, toggleable: false })
                    })
                    .collect();
                found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
                out.extend(found);
            };
            scan_skills(&env.join(&codex, "skills"), "user", &mut out);
            if let Some(cwd) = cwd {
                scan_skills(&env.join(&env.join(cwd, ".codex"), "skills"), "project", &mut out);
                scan_skills(&env.join(&env.join(cwd, ".agents"), "skills"), "project", &mut out);
            }
        }
        HarnessKind::OpenCode => {
            let path = env.join(&env.join(&env.join(&home, ".config"), "opencode"), "opencode.json");
            let config = read_json(env, &path);
            servers_of(config.as_ref().and_then(|c| c.get("mcp")), "user", &[], &mut out);
            if let Some(plugins) = config.as_ref().and_then(|c| c.get("plugin")).and_then(Value::as_array) {
                for plugin in plugins.iter().filter_map(Value::as_str) {
                    out.push(Extension {
                        kind: ExtensionKind::Plugin,
                        name: plugin.to_owned(),
                        scope: "user",
                        enabled: true,
                        detail: String::new(),
                        toggleable: false,
                    });
                }
            }
        }
        HarnessKind::Antigravity => {
            let gemini = env.join(&home, ".gemini");
            // MCP servers: the app's and the CLI's own files, the first name winning, then
            // the project's. Antigravity has no list of servers it turns off.
            for dir in ["antigravity", "antigravity-cli"] {
                let file = read_json(env, &env.join(&env.join(&gemini, dir), "mcp_config.json"));
                let mut found = Vec::new();
                servers_of(file.as_ref().and_then(|f| f.get("mcpServers")), "user", &[], &mut found);
                for server in found {
                    let known = out.iter().any(|extension| {
                        extension.kind == ExtensionKind::Mcp && extension.scope == "user" && extension.name == server.name
                    });
                    if !known {
                        out.push(server);
                    }
                }
            }
            if let Some(cwd) = cwd {
                let file = read_json(env, &env.join(&env.join(cwd, ".gemini"), "mcp_config.json"));
                servers_of(file.as_ref().and_then(|f| f.get("mcpServers")), "project", &[], &mut out);
            }
            // Skills: the shared ones of `~/.gemini`, the CLI's own and its built-in ones,
            // then the project's. None is switched off by a list, and a switch is Claude's
            // alone, so these are read only.
            let never = |_: &str| false;
            for dir in ["skills", "antigravity-cli/skills", "antigravity-cli/builtin/skills"] {
                skills_in(env, &env.join(&gemini, dir), "user", false, &never, &mut out);
            }
            if let Some(cwd) = cwd {
                for dir in [".gemini/skills", ".agents/skills"] {
                    skills_in(env, &env.join(cwd, dir), "project", false, &never, &mut out);
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

/// Changes a settings file of Claude Code with `change`, which says whether it changed
/// anything. A missing file starts empty when `create`. The file as it was before Bowyer's
/// first change is kept next to it as `<name>.bowyer-backup`.
fn edit_settings(path: &std::path::Path, create: bool, change: impl FnOnce(&mut serde_json::Map<String, Value>) -> io::Result<bool>) -> io::Result<()> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound && create => None,
        Err(error) => return Err(error),
    };
    let mut settings: Value = match &text {
        // An editor on Windows may save the file with a byte order mark.
        Some(text) => serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text)).map_err(io::Error::other)?,
        None => Value::Object(Default::default()),
    };
    let object = settings.as_object_mut().ok_or_else(|| io::Error::other("settings are not an object"))?;
    if !change(object)? {
        return Ok(());
    }
    // The first backup is the user's own file; later changes must not overwrite it.
    if let Some(text) = &text {
        let mut backup = path.as_os_str().to_owned();
        backup.push(".bowyer-backup");
        let backup = std::path::PathBuf::from(backup);
        if !backup.exists() {
            std::fs::write(&backup, text)?;
        }
    } else if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = serde_json::to_string_pretty(&settings).map_err(io::Error::other)?;
    out.push('\n');
    std::fs::write(path, out)
}

/// The object under `key` in `settings`, made if missing.
fn object_at<'a>(settings: &'a mut serde_json::Map<String, Value>, key: &str) -> io::Result<&'a mut serde_json::Map<String, Value>> {
    settings
        .entry(key)
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .ok_or_else(|| io::Error::other(format!("{key} is not an object")))
}

/// Switches a Claude Code plugin in the user's settings of `claude` (its config folder), on
/// this computer only.
pub fn set_claude_plugin(claude: &str, name: &str, enabled: bool) -> io::Result<()> {
    let path = std::path::Path::new(claude).join("settings.json");
    edit_settings(&path, false, |settings| {
        object_at(settings, "enabledPlugins")?.insert(name.to_owned(), Value::Bool(enabled));
        Ok(true)
    })
}

/// A Claude Code settings file a skill's `skillOverrides` can be in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillLayer {
    /// The user's `~/.claude/settings.json`.
    User,
    /// The project's `.claude/settings.local.json`, kept on this computer.
    Local,
    /// The project's `.claude/settings.json`, usually shared with others through git.
    Shared,
}

/// What Bowyer does when a switch of a skill has to change the project's shared
/// `.claude/settings.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedSettings {
    /// Asks the user in the window first.
    Ask,
    /// Changes the shared file without asking.
    Always,
    /// Leaves the shared file as it is.
    Never,
}

impl SharedSettings {
    pub const ALL: [SharedSettings; 3] = [Self::Ask, Self::Always, Self::Never];

    pub fn id(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// The setting the window keeps, `Ask` by default.
    pub fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("always") => Self::Always,
            Some("never") => Self::Never,
            _ => Self::Ask,
        }
    }

    /// The key of the name of this value in the settings page.
    pub fn key(self) -> &'static str {
        match self {
            Self::Ask => "settings.shared_skill_ask",
            Self::Always => "settings.shared_skill_always",
            Self::Never => "settings.shared_skill_never",
        }
    }
}

/// One change a switch of a skill makes to a settings file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillChange {
    /// Removes `"off"` for the skill.
    Remove(SkillLayer),
    /// Writes `"off"` for the skill.
    Off(SkillLayer),
}

impl SkillChange {
    /// The settings file this change goes to.
    pub fn layer(self) -> SkillLayer {
        match self {
            Self::Remove(layer) | Self::Off(layer) => layer,
        }
    }
}

/// The `skillOverrides` value of a skill in each settings file, `None` where no file names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillLayers {
    pub user: Option<String>,
    pub local: Option<String>,
    pub shared: Option<String>,
}

impl SkillLayers {
    fn of(&self, layer: SkillLayer) -> Option<&str> {
        match layer {
            SkillLayer::User => self.user.as_deref(),
            SkillLayer::Local => self.local.as_deref(),
            SkillLayer::Shared => self.shared.as_deref(),
        }
    }
}

/// What a switch of a skill changes and what it leaves to the user.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillPlan {
    /// The changes made now.
    pub changes: Vec<SkillChange>,
    /// The change of the project's shared settings to ask the user about.
    pub ask: Option<SkillChange>,
    /// The shared settings keep the skill as it is, so it does not switch as asked.
    pub blocked: bool,
}

/// The files a switch of a skill changes. Turned on, the `"off"` goes from every file that
/// has it, the project's shared one being the change to ask about. Turned off, `"off"` is
/// written where Claude Code's `/skills` writes it: the project's local file for a project
/// skill, the user's file for a user skill, and the local file too when a project file names
/// the skill otherwise. The local file is above the shared one, so turning off never needs the
/// shared file.
fn skill_changes(layers: &SkillLayers, scope: &str, enabled: bool) -> (Vec<SkillChange>, Option<SkillChange>) {
    if enabled {
        let changes = [SkillLayer::User, SkillLayer::Local]
            .into_iter()
            .filter(|layer| layers.of(*layer) == Some("off"))
            .map(SkillChange::Remove)
            .collect();
        let shared = (layers.shared.as_deref() == Some("off")).then_some(SkillChange::Remove(SkillLayer::Shared));
        return (changes, shared);
    }
    if scope == "project" {
        return (vec![SkillChange::Off(SkillLayer::Local)], None);
    }
    let mut changes = vec![SkillChange::Off(SkillLayer::User)];
    // A value in a project file is above the user's file and would keep the skill on here.
    if layers.local.is_some() || layers.shared.as_deref().is_some_and(|value| value != "off") {
        changes.push(SkillChange::Off(SkillLayer::Local));
    }
    (changes, None)
}

/// Decides which settings files a switch of a skill changes, and whether the user is asked
/// about the project's shared one.
pub fn skill_plan(layers: &SkillLayers, scope: &str, enabled: bool, shared: SharedSettings) -> SkillPlan {
    let (mut changes, needed) = skill_changes(layers, scope, enabled);
    let (ask, blocked) = match (needed, shared) {
        (Some(change), SharedSettings::Ask) => (Some(change), false),
        (Some(_), SharedSettings::Never) => (None, true),
        (Some(change), SharedSettings::Always) => {
            changes.push(change);
            (None, false)
        }
        (None, _) => (None, false),
    };
    SkillPlan { changes, ask, blocked }
}

/// The path of a settings file of a project, `None` without a project folder.
fn project_settings(cwd: Option<&str>, file: &str) -> Option<std::path::PathBuf> {
    cwd.map(|cwd| std::path::Path::new(cwd).join(".claude").join(file))
}

/// The `skillOverrides` value of a skill in a settings file of this computer.
fn skill_override(path: Option<&std::path::Path>, name: &str) -> Option<String> {
    let bytes = std::fs::read(path?).ok()?;
    // An editor on Windows may save the file with a byte order mark.
    let settings: Value = serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).ok()?;
    Some(settings.get("skillOverrides")?.get(name)?.as_str()?.to_owned())
}

/// Reads the `skillOverrides` of a skill from the three settings files of a project, on this
/// computer only.
pub fn claude_skill_layers(claude: &str, cwd: Option<&str>, name: &str) -> SkillLayers {
    let user = std::path::Path::new(claude).join("settings.json");
    let local = project_settings(cwd, "settings.local.json");
    let shared = project_settings(cwd, "settings.json");
    SkillLayers {
        user: skill_override(Some(&user), name),
        local: skill_override(local.as_deref(), name),
        shared: skill_override(shared.as_deref(), name),
    }
}

/// Applies the changes of a plan on this computer, each file the careful way of
/// [`edit_settings`], with its backup.
pub fn apply_claude_skill(claude: &str, cwd: Option<&str>, name: &str, changes: &[SkillChange]) -> io::Result<()> {
    for change in changes {
        let path = match change.layer() {
            SkillLayer::User => Some(std::path::Path::new(claude).join("settings.json")),
            SkillLayer::Local => project_settings(cwd, "settings.local.json"),
            SkillLayer::Shared => project_settings(cwd, "settings.json"),
        };
        let Some(path) = path else { continue };
        match change {
            SkillChange::Off(_) => {
                edit_settings(&path, true, |settings| {
                    object_at(settings, "skillOverrides")?.insert(name.to_owned(), Value::String("off".into()));
                    Ok(true)
                })?;
            }
            SkillChange::Remove(_) => {
                if !path.exists() {
                    continue;
                }
                edit_settings(&path, false, |settings| {
                    let Some(overrides) = settings.get_mut("skillOverrides").and_then(Value::as_object_mut) else { return Ok(false) };
                    Ok(overrides.get(name).and_then(Value::as_str) == Some("off") && overrides.remove(name).is_some())
                })?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    /// A skill goes off where Claude Code looks for it and comes back on from every file;
    /// the user's own file is kept once.
    #[test]
    fn a_skill_is_switched_in_the_settings_it_belongs_to() {
        let root = std::env::temp_dir().join(format!("bowyer-skill-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, project) = (root.join("home"), root.join("project"));
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let user = home.join(".claude").join("settings.json");
        std::fs::write(&user, "{\"theme\": \"dark\"}").unwrap();
        let read = |path: &std::path::Path| serde_json::from_str::<Value>(&std::fs::read_to_string(path).unwrap()).unwrap();
        let claude_dir = home.join(".claude").to_string_lossy().into_owned();
        let (home_s, project_s) = (claude_dir.as_str(), project.to_str().unwrap());
        let switch = |scope: &str, name: &str, enabled: bool| {
            let layers = super::claude_skill_layers(home_s, Some(project_s), name);
            let plan = super::skill_plan(&layers, scope, enabled, super::SharedSettings::Always);
            super::apply_claude_skill(home_s, Some(project_s), name, &plan.changes).unwrap();
        };

        switch("user", "shop", false);
        assert_eq!(read(&user)["skillOverrides"]["shop"], "off");
        assert_eq!(read(&user)["theme"], "dark");
        assert!(home.join(".claude").join("settings.json.bowyer-backup").exists());

        switch("project", "notes", false);
        let local = project.join(".claude").join("settings.local.json");
        assert_eq!(read(&local)["skillOverrides"]["notes"], "off");

        switch("user", "shop", true);
        assert!(read(&user)["skillOverrides"].get("shop").is_none());
        switch("project", "notes", true);
        assert!(read(&local)["skillOverrides"].get("notes").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn layers(user: Option<&str>, local: Option<&str>, shared: Option<&str>) -> SkillLayers {
        SkillLayers {
            user: user.map(str::to_owned),
            local: local.map(str::to_owned),
            shared: shared.map(str::to_owned),
        }
    }

    /// Turning a skill on clears `"off"` where it is, and the shared file only as far as the
    /// setting lets it.
    #[test]
    fn a_skill_turns_on_from_every_file_that_switches_it_off() {
        use super::SharedSettings::{Always, Ask, Never};
        use super::SkillChange::Remove;
        use super::SkillLayer::{Local, Shared, User};

        assert_eq!(skill_plan(&layers(Some("off"), None, None), "user", true, Always).changes, vec![Remove(User)]);
        assert_eq!(skill_plan(&layers(None, Some("off"), None), "project", true, Always).changes, vec![Remove(Local)]);
        let all = skill_plan(&layers(Some("off"), Some("off"), Some("off")), "project", true, Always);
        assert_eq!(all.changes, vec![Remove(User), Remove(Local), Remove(Shared)]);
        assert!(all.ask.is_none() && !all.blocked);

        let only_shared = layers(None, None, Some("off"));
        let ask = skill_plan(&only_shared, "project", true, Ask);
        assert!(ask.changes.is_empty());
        assert_eq!(ask.ask, Some(Remove(Shared)));
        assert!(!ask.blocked);
        let never = skill_plan(&only_shared, "project", true, Never);
        assert!(never.changes.is_empty() && never.ask.is_none());
        assert!(never.blocked, "the shared file keeps it off");

        // Another value of the shared file is not an "off" to take away.
        assert_eq!(skill_plan(&layers(None, None, Some("on")), "project", true, Always).changes, Vec::new());
    }

    /// Turning a skill off writes where Claude Code looks for it, and into the project's local
    /// file where a project file would keep it on; the shared file is never needed.
    #[test]
    fn a_skill_turns_off_without_the_shared_file() {
        use super::SkillChange::Off;
        use super::SkillLayer::{Local, User};

        for setting in SharedSettings::ALL {
            // A project skill is switched off in the project's local file, whatever is shared.
            let project = skill_plan(&layers(None, None, Some("on")), "project", false, setting);
            assert_eq!(project, SkillPlan { changes: vec![Off(Local)], ask: None, blocked: false });
            // A user skill only the user's file could name goes off there.
            assert_eq!(skill_plan(&layers(None, None, None), "user", false, setting).changes, vec![Off(User)]);
            assert_eq!(skill_plan(&layers(None, None, Some("off")), "user", false, setting).changes, vec![Off(User)]);
            // A project file switching it on is outweighed by the local file, not edited.
            let shared_on = skill_plan(&layers(None, None, Some("on")), "user", false, setting);
            assert_eq!(shared_on, SkillPlan { changes: vec![Off(User), Off(Local)], ask: None, blocked: false });
            let local_on = skill_plan(&layers(None, Some("on"), None), "user", false, setting);
            assert_eq!(local_on.changes, vec![Off(User), Off(Local)]);
        }
    }

    /// Whether a skill is off by the files, the way the panel and Claude Code read them: the
    /// project's local file over its shared one over the user's.
    fn off_by(layers: &SkillLayers) -> bool {
        layers.local.as_deref().or(layers.shared.as_deref()).or(layers.user.as_deref()) == Some("off")
    }

    /// The files after a plan's changes.
    fn after(layers: &SkillLayers, changes: &[SkillChange]) -> SkillLayers {
        let mut out = layers.clone();
        for change in changes {
            let slot = match change.layer() {
                SkillLayer::User => &mut out.user,
                SkillLayer::Local => &mut out.local,
                SkillLayer::Shared => &mut out.shared,
            };
            match change {
                SkillChange::Off(_) => *slot = Some("off".to_owned()),
                SkillChange::Remove(_) if slot.as_deref() == Some("off") => *slot = None,
                SkillChange::Remove(_) => {}
            }
        }
        out
    }

    /// For every mix of the three files, both scopes and every value of the setting, a switch
    /// ends where it was asked to, except where the shared file is left switching it off; the
    /// shared file is asked about only with Ask, and changes only with Always.
    #[test]
    fn every_switch_ends_as_asked_or_says_why_not() {
        let values = [None, Some("off"), Some("on")];
        for user in values {
            for local in values {
                for shared in values {
                    let files = layers(user, local, shared);
                    let enabled = off_by(&files);
                    for scope in ["user", "project"] {
                        for setting in SharedSettings::ALL {
                            let plan = skill_plan(&files, scope, enabled, setting);
                            let case = format!("{files:?} {scope} {setting:?}");
                            let touches_shared = |changes: &[SkillChange]| changes.iter().any(|change| change.layer() == SkillLayer::Shared);
                            assert_eq!(touches_shared(&plan.changes), setting == SharedSettings::Always && plan.ask.is_none() && enabled && shared == Some("off"), "{case}");
                            assert_eq!(plan.ask.is_some(), setting == SharedSettings::Ask && enabled && shared == Some("off"), "{case}");
                            assert_eq!(plan.blocked, setting == SharedSettings::Never && enabled && shared == Some("off"), "{case}");
                            let end = after(&files, &plan.changes);
                            if plan.blocked || plan.ask.is_some() {
                                assert!(off_by(&end), "{case}: the shared file keeps it off");
                                // Answering "Change it" finishes the switch.
                                let answered = skill_plan(&files, scope, enabled, SharedSettings::Always);
                                assert!(!off_by(&after(&files, &answered.changes)), "{case}");
                            } else {
                                assert_eq!(off_by(&end), !enabled, "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// The setting is read as one of its three values, the default included.
    #[test]
    fn the_shared_settings_setting_has_three_values() {
        assert_eq!(SharedSettings::from_setting(None), SharedSettings::Ask);
        assert_eq!(SharedSettings::from_setting(Some("ask")), SharedSettings::Ask);
        assert_eq!(SharedSettings::from_setting(Some("always")), SharedSettings::Always);
        assert_eq!(SharedSettings::from_setting(Some("never")), SharedSettings::Never);
        assert_eq!(SharedSettings::from_setting(Some("else")), SharedSettings::Ask);
        assert_eq!(SharedSettings::ALL.map(SharedSettings::id), ["ask", "always", "never"]);
    }

    /// The shared settings file changes only when the plan holds its change; the other files
    /// keep every other key and their first backup.
    #[test]
    fn the_shared_settings_change_only_when_the_plan_says_so() {
        let root = std::env::temp_dir().join(format!("bowyer-skill-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, project) = (root.join("home"), root.join("project"));
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        let shared = project.join(".claude").join("settings.json");
        std::fs::write(&shared, "{\"model\": \"opus\", \"skillOverrides\": {\"shop\": \"off\"}}").unwrap();
        let read = |path: &std::path::Path| serde_json::from_str::<Value>(&std::fs::read_to_string(path).unwrap()).unwrap();
        let claude_dir = home.join(".claude").to_string_lossy().into_owned();
        let (home_s, project_s) = (claude_dir.as_str(), project.to_str().unwrap());

        let layers = super::claude_skill_layers(home_s, Some(project_s), "shop");
        let ask = super::skill_plan(&layers, "project", true, super::SharedSettings::Ask);
        super::apply_claude_skill(home_s, Some(project_s), "shop", &ask.changes).unwrap();
        assert_eq!(read(&shared)["skillOverrides"]["shop"], "off", "not without the user's answer");

        let always = super::skill_plan(&layers, "project", true, super::SharedSettings::Always);
        super::apply_claude_skill(home_s, Some(project_s), "shop", &always.changes).unwrap();
        assert!(read(&shared)["skillOverrides"].get("shop").is_none());
        assert_eq!(read(&shared)["model"], "opus");
        assert!(project.join(".claude").join("settings.json.bowyer-backup").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A user skill the project's shared file switches on goes off through the local file,
    /// the shared file staying byte for byte as it was, and comes back on.
    #[test]
    fn turning_off_leaves_the_shared_settings_as_they_are() {
        let root = std::env::temp_dir().join(format!("bowyer-skill-shared-on-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, project) = (root.join("home"), root.join("project"));
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        let shared = project.join(".claude").join("settings.json");
        let text = "{\"skillOverrides\": {\"shop\": \"on\"}, \"model\": \"opus\"}";
        std::fs::write(&shared, text).unwrap();
        let claude_dir = home.join(".claude").to_string_lossy().into_owned();
        let (home_s, project_s) = (claude_dir.as_str(), project.to_str().unwrap());
        let switch = |enabled: bool| {
            let layers = super::claude_skill_layers(home_s, Some(project_s), "shop");
            let plan = super::skill_plan(&layers, "user", enabled, super::SharedSettings::Ask);
            assert!(plan.ask.is_none() && !plan.blocked);
            super::apply_claude_skill(home_s, Some(project_s), "shop", &plan.changes).unwrap();
            super::claude_skill_layers(home_s, Some(project_s), "shop")
        };

        let off = switch(false);
        assert_eq!(off.local.as_deref(), Some("off"));
        assert_eq!(off.user.as_deref(), Some("off"));
        assert!(off_by(&off));
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), text);
        assert!(!project.join(".claude").join("settings.json.bowyer-backup").exists());

        let on = switch(true);
        assert!(!off_by(&on));
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), text);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_skill_is_named_by_its_front_matter() {
        let plain = "---\nname: shop\ndescription: Find the best price. Use for buying.\n---\n# Shop\n";
        assert_eq!(super::skill_front(plain), Some(("shop".into(), "Find the best price. Use for buying.".into())));
        let folded = "---\nname: \"notes\"\ndescription: >\n  Keeps notes\n  of the day.\nlicense: MIT\n---\n";
        assert_eq!(super::skill_front(folded), Some(("notes".into(), "Keeps notes of the day.".into())));
        let with_bom = "\u{feff}---\nname: shop\ndescription: Find the best price.\n---\n";
        assert_eq!(super::skill_front(with_bom), Some(("shop".into(), "Find the best price.".into())));
        assert_eq!(super::skill_front("# No front matter"), None);
    }

    /// The scope the panel shows is translated, and a scope it does not know stays as it is.
    #[test]
    fn a_scope_is_shown_by_its_translated_name() {
        assert_eq!(super::scope_key("user"), Some("ext.scope_user"));
        assert_eq!(super::scope_key("project"), Some("ext.scope_project"));
        assert_eq!(super::scope_key("local"), Some("ext.scope_local"));
        assert_eq!(super::scope_key("elsewhere"), None);
        for scope in ["user", "project", "local"] {
            assert_ne!(crate::i18n::t(super::scope_key(scope).unwrap()), "?", "{scope}");
        }
    }

    /// Antigravity's servers come from its app and CLI config files, the first of a name
    /// winning, and the project's own; its skills from the shared, CLI, built-in and project
    /// folders. A switch of a skill is Claude's alone, so these are read only.
    #[test]
    fn antigravity_lists_its_servers_and_skills() {
        let root = std::env::temp_dir().join(format!("bowyer-antigravity-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (home, project) = (root.join("home"), root.join("project"));
        let write = |path: &std::path::Path, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let skill = |name: &str| format!("---\nname: {name}\ndescription: What {name} does.\n---\n# {name}\n");
        let gemini = home.join(".gemini");
        write(&gemini.join("antigravity/mcp_config.json"), r#"{"mcpServers":{"docs":{"command":"npx","args":["-y","docs"]},"shared":{"url":"http://app"}}}"#);
        // The CLI's copy of `shared` does not replace the app's.
        write(&gemini.join("antigravity-cli/mcp_config.json"), r#"{"mcpServers":{"shared":{"url":"http://cli"},"cli":{"command":"node","args":["cli.js"]}}}"#);
        write(&project.join(".gemini/mcp_config.json"), r#"{"mcpServers":{"proj":{"command":"runafter"}}}"#);
        write(&gemini.join("skills/shop/SKILL.md"), &skill("shop"));
        write(&gemini.join("antigravity-cli/skills/notes/SKILL.md"), &skill("notes"));
        write(&gemini.join("antigravity-cli/builtin/skills/browse/SKILL.md"), &skill("browse"));
        write(&project.join(".gemini/skills/local/SKILL.md"), &skill("local"));
        write(&project.join(".agents/skills/agents/SKILL.md"), &skill("agents"));

        let env = envs::LocalEnvironment::with_home(&home);
        let listed = super::list(&env, &model::HarnessKind::Antigravity, Some(project.to_str().unwrap())).unwrap();
        let servers: Vec<(&str, &str, &str)> = listed
            .iter()
            .filter(|e| e.kind == ExtensionKind::Mcp)
            .map(|e| (e.scope, e.name.as_str(), e.detail.as_str()))
            .collect();
        assert_eq!(
            servers,
            [
                ("user", "docs", "npx -y docs"),
                ("user", "shared", "http://app"),
                ("user", "cli", "node cli.js"),
                ("project", "proj", "runafter"),
            ]
        );
        let skills: Vec<(&str, &str, bool)> = listed
            .iter()
            .filter(|e| e.kind == ExtensionKind::Skill)
            .map(|e| (e.scope, e.name.as_str(), e.toggleable))
            .collect();
        assert_eq!(
            skills,
            [("user", "shop", false), ("user", "notes", false), ("user", "browse", false), ("project", "local", false), ("project", "agents", false)]
        );
        let description = listed.iter().find(|e| e.name == "notes").unwrap();
        assert_eq!(description.detail, "What notes does.");
        for extension in &listed {
            assert!(super::scope_key(extension.scope).is_some(), "{extension:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn codex_tables_become_servers() {
        let toml = "model = \"gpt-5\"\n[mcp_servers.docs]\ncommand = \"npx\"\n[mcp_servers.docs.env]\nKEY = \"x\"\ncommand = \"nested\"\nenabled = false\n[mcp_servers.\"my.server\"]\nurl = \"http://x\"\n[mcp_servers.\"my.server\".env]\nKEY = \"y\"\n[mcp_servers.off]\nurl = \"http://off\"\nenabled = false\n";
        let servers = codex_servers(toml);
        let names: Vec<&str> = servers.iter().map(|server| server.name.as_str()).collect();
        assert_eq!(names, ["docs", "my.server", "off"], "a quoted name keeps its dot");
        assert_eq!(servers[0].detail, "npx", "a key of a nested table is not the server's");
        assert!(servers[0].enabled, "an `enabled` of a nested table leaves the server on");
        assert_eq!(servers[1].detail, "http://x");
        assert!(!servers[2].enabled);

        let full = "[plugins.\"code-review@openai-bundled\"]\nenabled = true\n[plugins.\"pdf@runtime\"]\nenabled = false\n[[skills.config]]\npath = 'C:\\Users\\u\\.codex\\skills\\off-skill\\SKILL.md'\nenabled = false\n";
        let (items, disabled) = super::codex_config_extensions(full);
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].kind, items[0].name.as_str(), items[0].enabled), (ExtensionKind::Plugin, "code-review@openai-bundled", true));
        assert_eq!((items[1].kind, items[1].name.as_str(), items[1].enabled), (ExtensionKind::Plugin, "pdf@runtime", false));
        assert!(disabled.contains("c:/users/u/.codex/skills/off-skill"));
    }

    #[test]
    fn a_table_name_is_split_around_quoted_keys() {
        assert_eq!(super::table_segments("\"my.server\"]"), ["my.server"]);
        assert_eq!(super::table_segments("docs.env]"), ["docs", "env"]);
        assert_eq!(super::table_segments("\"my.server\".env]"), ["my.server", "env"]);
        assert_eq!(super::table_segments("plain]"), ["plain"]);
        assert_eq!(super::table_segments("'my.server'.env]"), ["my.server", "env"]);
    }

    /// A settings file an editor saved with a byte order mark is read and changed, not
    /// taken for broken JSON.
    #[test]
    fn a_settings_file_with_a_byte_order_mark_is_switched() {
        let dir = std::env::temp_dir().join(format!("bowyer-ext-bom-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/settings.json");
        std::fs::write(&path, "\u{feff}{\"model\":\"opus\",\"enabledPlugins\":{\"a@m\":true}}").unwrap();
        set_claude_plugin(&dir.join(".claude").to_string_lossy(), "a@m", false).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["enabledPlugins"]["a@m"], Value::Bool(false));
        assert_eq!(value["model"], "opus");
        let env = envs::LocalEnvironment::new();
        assert!(super::read_json(&env, &path.to_string_lossy()).is_some(), "the list reads it too");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn plugin_switch_keeps_other_keys_and_a_backup() {
        let dir = std::env::temp_dir().join(format!("bowyer-ext-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/settings.json"), r#"{"model":"opus","enabledPlugins":{"a@m":true}}"#).unwrap();
        set_claude_plugin(&dir.join(".claude").to_string_lossy(), "a@m", false).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".claude/settings.json")).unwrap()).unwrap();
        assert_eq!(value["enabledPlugins"]["a@m"], Value::Bool(false));
        assert_eq!(value["model"], "opus");
        assert!(dir.join(".claude/settings.json.bowyer-backup").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
