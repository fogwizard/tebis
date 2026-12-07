//! Cursor Agent hook installer — merges into `<project>/.cursor/hooks.json`.
//!
//! `beforeSubmitPrompt` fires when the turn starts. `stop` does not include
//! the assistant text. `afterAgentResponse` does, and fires just before
//! `stop`, so those two point at the same script: the response event caches
//! the text and `stop` forwards it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use super::AgentKind;
use super::jsonfile;

pub struct CursorAgentHooks;

/// `beforeSubmitPrompt` is the turn-start pair of `stop`. It only notifies.
/// `afterAgentResponse` writes a cache file. `stop` reads it and delivers,
/// so it gets the longer timeout.
const EVENTS: &[(&str, u64)] = &[
    ("beforeSubmitPrompt", 5),
    ("beforeShellExecution", 10),
    ("afterAgentResponse", 5),
    ("stop", 15),
];

fn hooks_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".cursor/hooks.json")
}

impl super::HookManager for CursorAgentHooks {
    fn install(&self, project_dir: &Path, script_path: &Path) -> Result<super::InstallReport> {
        let path = hooks_path(project_dir);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }

        let mut doc = jsonfile::load_or_empty(&path)?;
        let root = as_object_mut(&mut doc, &path)?;
        if !root.contains_key("version") {
            root.insert("version".to_string(), json!(1));
        }

        let hooks = root.entry("hooks".to_string()).or_insert_with(|| json!({}));
        let hooks_obj = hooks
            .as_object_mut()
            .context("`.hooks` in .cursor/hooks.json must be an object")?;

        let command = super::script_command(script_path);
        for (event, timeout) in EVENTS {
            let entries = hooks_obj
                .entry((*event).to_string())
                .or_insert_with(|| json!([]));
            let arr = entries
                .as_array_mut()
                .with_context(|| format!("`.hooks.{event}` must be an array"))?;
            arr.retain(|e| !entry_points_at(e, script_path));
            arr.push(json!({
                "command": command.clone(),
                "timeout": *timeout,
            }));
        }

        jsonfile::atomic_write_json(&path, &doc)?;
        if let Err(e) = super::manifest::record_install(AgentKind::Agent, project_dir) {
            tracing::warn!(
                err = %e,
                dir = %project_dir.display(),
                "agent hooks install: failed to record manifest row — \
                 `tebis hooks list` may omit this install"
            );
        }
        Ok(super::InstallReport {
            files_written: vec![path],
            events: EVENTS.iter().map(|(e, _)| *e).collect(),
        })
    }

    fn uninstall(&self, project_dir: &Path) -> Result<super::UninstallReport> {
        super::data_dir().context("resolving tebis data dir for ownership check")?;
        if let Err(e) = super::manifest::record_uninstall(AgentKind::Agent, project_dir) {
            tracing::warn!(
                err = %e,
                dir = %project_dir.display(),
                "agent hooks uninstall: failed to drop manifest row — \
                 `tebis hooks list` may show a stale entry"
            );
        }

        let path = hooks_path(project_dir);
        if !path.exists() {
            return Ok(super::UninstallReport::default());
        }
        let mut doc = jsonfile::load_or_empty(&path)?;
        let root = as_object_mut(&mut doc, &path)?;

        let mut events_removed = Vec::new();
        if let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) {
            let event_names: Vec<String> = hooks.keys().cloned().collect();
            for event in event_names {
                let Some(arr) = hooks.get_mut(&event).and_then(Value::as_array_mut) else {
                    continue;
                };
                let before = arr.len();
                arr.retain(|e| !is_tebis_entry(e));
                if arr.len() < before {
                    events_removed.push(event.clone());
                }
            }
            hooks.retain(|_, v| !v.as_array().is_some_and(Vec::is_empty));
            if hooks.is_empty() {
                root.remove("hooks");
            }
        }

        if only_version_left(root) {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            if let Some(parent) = path.parent() {
                prune_if_empty(parent)?;
            }
            Ok(super::UninstallReport {
                files_deleted: vec![path],
                events_removed,
                ..Default::default()
            })
        } else {
            jsonfile::atomic_write_json(&path, &doc)?;
            Ok(super::UninstallReport {
                files_modified: vec![path],
                events_removed,
                ..Default::default()
            })
        }
    }

    fn status(&self, project_dir: &Path) -> Result<super::StatusReport> {
        super::data_dir().context("resolving tebis data dir for ownership check")?;
        let path = hooks_path(project_dir);
        if !path.exists() {
            return Ok(super::StatusReport::default());
        }
        let doc = jsonfile::load_or_empty(&path)?;
        let installed = doc
            .get("hooks")
            .and_then(Value::as_object)
            .map(|hooks| {
                hooks
                    .iter()
                    .filter(|(_, v)| {
                        v.as_array()
                            .is_some_and(|arr| arr.iter().any(is_tebis_entry))
                    })
                    .map(|(k, _)| k.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(super::StatusReport {
            installed_events: installed,
        })
    }
}

fn as_object_mut<'a>(v: &'a mut Value, path: &Path) -> Result<&'a mut Map<String, Value>> {
    v.as_object_mut()
        .with_context(|| format!("root of {} must be a JSON object", path.display()))
}

fn only_version_left(root: &Map<String, Value>) -> bool {
    root.is_empty() || (root.len() == 1 && root.contains_key("version"))
}

fn entry_points_at(entry: &Value, script_path: &Path) -> bool {
    entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|s| super::command_references_script(s, script_path))
}

fn is_tebis_entry(entry: &Value) -> bool {
    entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(super::command_references_our_script)
}

fn prune_if_empty(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    let is_empty = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .next()
        .is_none();
    if is_empty {
        fs::remove_dir(dir).with_context(|| format!("removing {}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::with_hook_fixtures;
    use super::*;

    #[test]
    fn install_merges_stop_and_response_without_clobbering_user_hooks() {
        with_hook_fixtures("install", AgentKind::Agent, |mgr, proj, script| {
            let path = hooks_path(proj);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                r#"{"version":1,"hooks":{"beforeShellExecution":[{"command":"/usr/bin/true"}]}}"#,
            )
            .unwrap();

            let r = mgr.install(proj, script).unwrap();
            assert_eq!(
                r.events,
                [
                    "beforeSubmitPrompt",
                    "beforeShellExecution",
                    "afterAgentResponse",
                    "stop"
                ]
            );

            let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(doc["version"], 1);
            assert_eq!(
                doc["hooks"]["beforeShellExecution"][0]["command"],
                "/usr/bin/true"
            );
            for (event, timeout) in EVENTS {
                let arr = doc["hooks"][event].as_array().unwrap();
                let ours: Vec<_> = arr
                    .iter()
                    .filter(|e| e["command"] == super::super::script_command(script))
                    .collect();
                assert_eq!(ours.len(), 1, "{event}");
                assert_eq!(ours[0]["timeout"], *timeout);
            }
            assert_eq!(
                doc["hooks"]["beforeShellExecution"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        });
    }

    #[test]
    fn install_is_idempotent() {
        with_hook_fixtures("idempotent", AgentKind::Agent, |mgr, proj, script| {
            mgr.install(proj, script).unwrap();
            mgr.install(proj, script).unwrap();
            let doc: Value =
                serde_json::from_str(&fs::read_to_string(hooks_path(proj)).unwrap()).unwrap();
            for (event, _) in EVENTS {
                assert_eq!(doc["hooks"][event].as_array().unwrap().len(), 1);
            }
        });
    }

    #[test]
    fn uninstall_keeps_user_hooks_and_file() {
        with_hook_fixtures("keep", AgentKind::Agent, |mgr, proj, script| {
            let path = hooks_path(proj);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                r#"{"version":1,"hooks":{"beforeShellExecution":[{"command":"/usr/bin/true"}]}}"#,
            )
            .unwrap();
            mgr.install(proj, script).unwrap();
            let r = mgr.uninstall(proj).unwrap();
            assert!(r.events_removed.iter().any(|e| e == "stop"));
            let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert!(doc["hooks"].get("stop").is_none());
            assert!(doc["hooks"].get("afterAgentResponse").is_none());
            assert_eq!(
                doc["hooks"]["beforeShellExecution"][0]["command"],
                "/usr/bin/true"
            );
            assert!(path.exists());
        });
    }

    #[test]
    fn uninstall_removes_file_and_empty_cursor_dir() {
        with_hook_fixtures("prune", AgentKind::Agent, |mgr, proj, script| {
            mgr.install(proj, script).unwrap();
            mgr.uninstall(proj).unwrap();
            assert!(!hooks_path(proj).exists());
            assert!(!proj.join(".cursor").exists());
        });
    }

    #[test]
    fn uninstall_is_idempotent_on_missing_file() {
        with_hook_fixtures("missing", AgentKind::Agent, |mgr, proj, _| {
            let r = mgr.uninstall(proj).unwrap();
            assert!(r.files_deleted.is_empty());
        });
    }

    #[test]
    fn status_reports_installed_events() {
        with_hook_fixtures("status", AgentKind::Agent, |mgr, proj, script| {
            mgr.install(proj, script).unwrap();
            let r = mgr.status(proj).unwrap();
            assert!(r.installed_events.iter().any(|e| e == "stop"));
            assert!(r.installed_events.iter().any(|e| e == "afterAgentResponse"));
        });
    }
}
