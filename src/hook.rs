//! Avisos sonoros dos hooks do Claude Code (`Stop` e `Notification`).
//!
//! O Claude Code roda `usage-bar-rs.exe --hook stop|notification`. Esse
//! processo curto só sinaliza um evento nomeado do Windows e sai; a barra, que
//! está rodando, escuta os eventos numa thread e toca o som. O item do menu
//! instala e remove essas entradas em `~/.claude/settings.json`.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;

use eframe::egui;
use serde_json::{json, Value};

use crate::{store, win};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// O Claude Code terminou de responder.
    Stop,
    /// O Claude Code precisa do usuário (permissão ou entrada).
    Notification,
}

const EVENTS: [Event; 2] = [Event::Stop, Event::Notification];

impl Event {
    /// Argumento da linha de comando.
    fn arg(self) -> &'static str {
        match self {
            Event::Stop => "stop",
            Event::Notification => "notification",
        }
    }

    /// Nome do hook no settings.json.
    fn hook_name(self) -> &'static str {
        match self {
            Event::Stop => "Stop",
            Event::Notification => "Notification",
        }
    }

    fn object_name(self) -> String {
        format!("Local\\UsageBarRs.{}", self.hook_name())
    }
}

/// `--hook stop|notification` → o evento. Qualquer outra coisa → `None`.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Option<Event> {
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if a == "--hook" {
            let v = it.next()?;
            return EVENTS.into_iter().find(|e| e.arg() == v);
        }
    }
    None
}

/// Lado do hook: esvazia o stdin (o Claude Code manda JSON ali) e sinaliza a
/// barra. Não escreve nada e não faz nada se a barra não estiver rodando.
pub fn signal(ev: Event) {
    let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
    win::signal_event(&ev.object_name());
}

/// Lado da barra: uma thread espera os eventos e os manda por um canal.
pub fn listen(ctx: egui::Context) -> Receiver<Event> {
    let (tx, rx) = mpsc::channel();
    let handles: Vec<isize> = EVENTS
        .iter()
        .filter_map(|e| win::create_event(&e.object_name()))
        .collect();
    if handles.len() != EVENTS.len() {
        log::warn!("não foi possível criar os eventos dos hooks");
        return rx;
    }
    let spawned = thread::Builder::new()
        .name("hook-listener".into())
        .spawn(move || {
            while let Some(i) = win::wait_any(&handles) {
                if tx.send(EVENTS[i]).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
    if let Err(e) = spawned {
        log::warn!("thread dos hooks: {e}");
    }
    rx
}

// ---- settings.json do Claude Code ----

pub fn settings_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join("settings.json")
}

/// Lê o settings.json. Arquivo ausente vale `{}`; JSON inválido é erro (para
/// nunca sobrescrever um arquivo que não entendemos).
pub fn read_settings() -> Result<Value, String> {
    let text = match std::fs::read_to_string(settings_path()) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(e.to_string()),
    };
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(text).map_err(|e| format!("settings.json inválido: {e}"))
}

pub fn write_settings(v: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    let path = settings_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    store::write_atomic(&path, text.as_bytes()).map_err(|e| e.to_string())
}

/// Comando do hook. Barras normais no caminho: o Claude Code pode rodar o
/// comando no Git Bash, onde `\` seria tratado como escape.
pub fn command(exe: &str, ev: Event) -> String {
    format!("\"{}\" --hook {}", exe.replace('\\', "/"), ev.arg())
}

pub fn current_exe() -> String {
    std::env::current_exe()
        .unwrap_or_default()
        .display()
        .to_string()
}

/// Reconhece um comando de hook deste app, mesmo com outro caminho.
fn is_app_command(cmd: &str) -> bool {
    cmd.contains("usage-bar-rs") && cmd.contains(" --hook ")
}

/// Remove as entradas deste app e limpa o que ficar vazio por causa disso.
/// Devolve `true` se mudou algo.
fn remove_app(settings: &mut Value) -> bool {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let mut changed = false;
    for groups in hooks.values_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        for g in groups.iter_mut() {
            let Some(list) = g.get_mut("hooks").and_then(Value::as_array_mut) else {
                continue;
            };
            let before = list.len();
            list.retain(|h| {
                !h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(is_app_command)
            });
            if list.len() != before {
                changed = true;
            }
        }
        // Só descarta grupos que esvaziaram por nossa causa.
        let before = groups.len();
        groups.retain(|g| {
            g.get("hooks")
                .and_then(Value::as_array)
                .is_none_or(|l| !l.is_empty())
        });
        if groups.len() != before {
            changed = true;
        }
    }
    if changed {
        hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
        if hooks.is_empty() {
            settings.as_object_mut().map(|o| o.shift_remove("hooks"));
        }
    }
    changed
}

/// Coloca os hooks `Stop` e `Notification` apontando para `exe`, sem tocar no
/// resto do arquivo.
pub fn install(settings: &mut Value, exe: &str) -> Result<(), String> {
    if !settings.is_object() {
        return Err("settings.json não é um objeto".into());
    }
    // Tira as entradas antigas (inclusive de outro caminho) antes de pôr as novas.
    remove_app(settings);
    let root = settings
        .as_object_mut()
        .ok_or("settings.json não é um objeto")?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("\"hooks\" não é um objeto")?;
    for ev in EVENTS {
        let groups = hooks
            .entry(ev.hook_name())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| format!("\"hooks.{}\" não é uma lista", ev.hook_name()))?;
        groups.push(json!({
            "hooks": [{ "type": "command", "command": command(exe, ev), "timeout": 5 }]
        }));
    }
    Ok(())
}

pub fn uninstall(settings: &mut Value) {
    remove_app(settings);
}

/// Os dois hooks existem e apontam para `exe`.
pub fn is_installed(settings: &Value, exe: &str) -> bool {
    EVENTS.into_iter().all(|ev| {
        let want = command(exe, ev);
        settings
            .pointer(&format!("/hooks/{}", ev.hook_name()))
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|g| {
                    g.get("hooks").and_then(Value::as_array).is_some_and(|l| {
                        l.iter()
                            .any(|h| h.get("command").and_then(Value::as_str) == Some(&want))
                    })
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Apps\usage-bar-rs.exe";

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_hook_args() {
        assert_eq!(parse_args(args(&["--hook", "stop"])), Some(Event::Stop));
        assert_eq!(
            parse_args(args(&["--hook", "notification"])),
            Some(Event::Notification)
        );
        assert_eq!(parse_args(args(&["--hook", "x"])), None);
        assert_eq!(parse_args(args(&["--hook"])), None);
        assert_eq!(parse_args(args(&[])), None);
    }

    #[test]
    fn install_builds_structure_with_forward_slashes() {
        let mut s = json!({});
        install(&mut s, EXE).unwrap();
        let cmd = s["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(cmd, "\"C:/Apps/usage-bar-rs.exe\" --hook stop");
        assert_eq!(s["hooks"]["Stop"][0]["hooks"][0]["type"], "command");
        let cmd = s["hooks"]["Notification"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(cmd.ends_with("--hook notification"));
        assert!(is_installed(&s, EXE));
    }

    #[test]
    fn install_is_idempotent() {
        let mut a = json!({});
        install(&mut a, EXE).unwrap();
        let mut b = a.clone();
        install(&mut b, EXE).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn install_keeps_other_keys_order_and_user_hooks() {
        let mut s: Value = serde_json::from_str(
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo hi"}]}]},"permissions":{"allow":["x"]}}"#,
        )
        .unwrap();
        install(&mut s, EXE).unwrap();
        let keys: Vec<_> = s.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["model", "hooks", "permissions"]);
        assert_eq!(s["permissions"]["allow"][0], "x");
        let stop = s["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "echo hi");
    }

    #[test]
    fn install_replaces_old_path_without_duplicating() {
        let mut s = json!({});
        install(&mut s, r"D:\old\usage-bar-rs.exe").unwrap();
        install(&mut s, EXE).unwrap();
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 1);
        assert!(is_installed(&s, EXE));
        assert!(!is_installed(&s, r"D:\old\usage-bar-rs.exe"));
    }

    #[test]
    fn uninstall_removes_only_app_entries_and_cleans_up() {
        let mut s: Value = serde_json::from_str(
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo hi"}]}]}}"#,
        )
        .unwrap();
        let original = s.clone();
        install(&mut s, EXE).unwrap();
        uninstall(&mut s);
        assert_eq!(s, original);

        let mut only: Value = json!({"model": "opus"});
        install(&mut only, EXE).unwrap();
        uninstall(&mut only);
        assert_eq!(only, json!({"model": "opus"}));
    }

    #[test]
    fn is_installed_needs_both_events_and_same_exe() {
        let mut s = json!({});
        install(&mut s, EXE).unwrap();
        assert!(!is_installed(&s, r"C:\Other\usage-bar-rs.exe"));
        s["hooks"]
            .as_object_mut()
            .unwrap()
            .shift_remove("Notification");
        assert!(!is_installed(&s, EXE));
        assert!(!is_installed(&json!({}), EXE));
    }

    #[test]
    fn install_rejects_non_object() {
        assert!(install(&mut json!([]), EXE).is_err());
    }
}
