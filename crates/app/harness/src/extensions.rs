//! The MCP servers, plugins and skills each harness is configured with, read from its own
//! config files through the environment, so remote hosts work too. Switching a Claude Code plugin
//! on or off writes `enabledPlugins` in its settings, after a backup of the file.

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

fn read_json(env: &dyn Environment, path: &str) -> Option<Value> {
    let bytes = env.read(path, ReadRange::All).ok()?;
    serde_json::from_slice(&bytes).ok()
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

/// Server names of `[mcp_servers.NAME]` tables in the TOML of Codex, with `enabled`.
fn codex_servers(toml: &str) -> Vec<Extension> {
    let mut out: Vec<Extension> = Vec::new();
    for line in toml.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("[mcp_servers.") {
            let name = rest.trim_end_matches(']').trim_matches('"');
            if !name.contains('.') {
                out.push(Extension {
                    kind: ExtensionKind::Mcp,
                    name: name.to_owned(),
                    scope: "user",
                    enabled: true,
                    detail: String::new(),
                    toggleable: false,
                });
            }
            continue;
        }
        if line.starts_with('[') {
            continue;
        }
        let Some(current) = out.last_mut() else { continue };
        if let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "enabled" => current.enabled = value.trim() != "false",
                "command" | "url" => current.detail = value.trim().trim_matches('"').to_owned(),
                _ => {}
            }
        }
    }
    out
}

/// The name and description in the front matter of a `SKILL.md`: `name: x` and
/// `description: y`, a quoted value, or a block (`>` or `|`) on the lines under it.
fn skill_front(text: &str) -> Option<(String, String)> {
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

/// The skills in the folders of `dir`, each with a `SKILL.md`; `off` tells the ones turned
/// off by name.
fn skills_in(env: &dyn Environment, dir: &str, scope: &'static str, off: &dyn Fn(&str) -> bool, out: &mut Vec<Extension>) {
    let Ok(entries) = env.read_dir(dir) else { return };
    let mut found: Vec<Extension> = entries
        .iter()
        .filter(|entry| entry.is_dir)
        .filter_map(|entry| {
            let bytes = env.read(&env.join(&entry.path, "SKILL.md"), ReadRange::All).ok()?;
            let folder = entry.path.rsplit(['/', '\\']).next().unwrap_or_default().to_owned();
            let (name, description) = skill_front(&String::from_utf8_lossy(&bytes)).unwrap_or((folder, String::new()));
            let enabled = !off(&name);
            Some(Extension { kind: ExtensionKind::Skill, name, scope, enabled, detail: description, toggleable: env.id().is_local() })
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
            let global = read_json(env, &env.join(&home, ".claude.json"));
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
            let settings = read_json(env, &env.join(&env.join(&home, ".claude"), "settings.json"));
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
            skills_in(env, &env.join(&env.join(&home, ".claude"), "skills"), "user", &off, &mut out);
            if let Some(cwd) = cwd {
                skills_in(env, &env.join(&env.join(cwd, ".claude"), "skills"), "project", &off, &mut out);
            }
        }
        HarnessKind::Codex => {
            let path = env.join(&env.join(&home, ".codex"), "config.toml");
            if let Ok(bytes) = env.read(&path, ReadRange::All) {
                out.extend(codex_servers(&String::from_utf8_lossy(&bytes)));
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
        Some(text) => serde_json::from_str(text).map_err(io::Error::other)?,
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

/// Switches a Claude Code plugin in `~/.claude/settings.json`, on this computer only.
pub fn set_claude_plugin(home: &str, name: &str, enabled: bool) -> io::Result<()> {
    let path = std::path::Path::new(home).join(".claude").join("settings.json");
    edit_settings(&path, false, |settings| {
        object_at(settings, "enabledPlugins")?.insert(name.to_owned(), Value::Bool(enabled));
        Ok(true)
    })
}

/// Switches a skill of Claude Code with `skillOverrides`, on this computer only, where Claude
/// Code's own docs put it: `"off"` in `~/.claude/settings.json` for a skill of
/// `~/.claude/skills`, in the project's `.claude/settings.local.json` for a project skill.
/// Turned on, the `"off"` goes from both files (Claude Code's `/skills` writes the local one
/// for any skill).
pub fn set_claude_skill(home: &str, cwd: Option<&str>, scope: &str, name: &str, enabled: bool) -> io::Result<()> {
    let user = std::path::Path::new(home).join(".claude").join("settings.json");
    let local = cwd.map(|cwd| std::path::Path::new(cwd).join(".claude").join("settings.local.json"));
    if !enabled {
        let path = match (scope, &local) {
            ("project", Some(local)) => local.clone(),
            _ => user,
        };
        return edit_settings(&path, true, |settings| {
            object_at(settings, "skillOverrides")?.insert(name.to_owned(), Value::String("off".into()));
            Ok(true)
        });
    }
    for path in std::iter::once(user).chain(local) {
        if !path.exists() {
            continue;
        }
        edit_settings(&path, false, |settings| {
            let Some(overrides) = settings.get_mut("skillOverrides").and_then(Value::as_object_mut) else { return Ok(false) };
            Ok(overrides.get(name).and_then(Value::as_str) == Some("off") && overrides.remove(name).is_some())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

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
        let (home_s, project_s) = (home.to_str().unwrap(), project.to_str().unwrap());

        super::set_claude_skill(home_s, Some(project_s), "user", "shop", false).unwrap();
        assert_eq!(read(&user)["skillOverrides"]["shop"], "off");
        assert_eq!(read(&user)["theme"], "dark");
        assert!(home.join(".claude").join("settings.json.bowyer-backup").exists());

        super::set_claude_skill(home_s, Some(project_s), "project", "notes", false).unwrap();
        let local = project.join(".claude").join("settings.local.json");
        assert_eq!(read(&local)["skillOverrides"]["notes"], "off");

        super::set_claude_skill(home_s, Some(project_s), "user", "shop", true).unwrap();
        assert!(read(&user)["skillOverrides"].get("shop").is_none());
        super::set_claude_skill(home_s, Some(project_s), "project", "notes", true).unwrap();
        assert!(read(&local)["skillOverrides"].get("notes").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_skill_is_named_by_its_front_matter() {
        let plain = "---\nname: shop\ndescription: Find the best price. Use for buying.\n---\n# Shop\n";
        assert_eq!(super::skill_front(plain), Some(("shop".into(), "Find the best price. Use for buying.".into())));
        let folded = "---\nname: \"notes\"\ndescription: >\n  Keeps notes\n  of the day.\nlicense: MIT\n---\n";
        assert_eq!(super::skill_front(folded), Some(("notes".into(), "Keeps notes of the day.".into())));
        assert_eq!(super::skill_front("# No front matter"), None);
    }

    use super::*;

    #[test]
    fn codex_tables_become_servers() {
        let toml = "model = \"gpt-5\"\n[mcp_servers.docs]\ncommand = \"npx\"\n[mcp_servers.docs.env]\nKEY = \"x\"\n[mcp_servers.off]\nurl = \"http://x\"\nenabled = false\n";
        let servers = codex_servers(toml);
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].detail, "npx");
        assert!(!servers[1].enabled);
    }

    #[test]
    fn plugin_switch_keeps_other_keys_and_a_backup() {
        let dir = std::env::temp_dir().join(format!("bowyer-ext-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/settings.json"), r#"{"model":"opus","enabledPlugins":{"a@m":true}}"#).unwrap();
        set_claude_plugin(&dir.to_string_lossy(), "a@m", false).unwrap();
        let value: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".claude/settings.json")).unwrap()).unwrap();
        assert_eq!(value["enabledPlugins"]["a@m"], Value::Bool(false));
        assert_eq!(value["model"], "opus");
        assert!(dir.join(".claude/settings.json.bowyer-backup").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
