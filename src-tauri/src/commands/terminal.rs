use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use base64::Engine;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tauri::{ipc::Channel, AppHandle, Manager};

struct TerminalSession {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, TerminalSession>>> = LazyLock::new(Mutex::default);

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TerminalEvent {
    /// Base64: a read can end inside a multi-byte UTF-8 sequence, so the
    /// frontend decoder (xterm) must see the raw bytes.
    Output { data: String },
    Exit { code: Option<u32> },
}

#[derive(Deserialize)]
pub struct TerminalContextFile {
    name: String,
    content: String,
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize { rows: rows.max(2), cols: cols.max(10), pixel_width: 0, pixel_height: 0 }
}

fn default_shell() -> CommandBuilder {
    #[cfg(windows)]
    {
        CommandBuilder::new("powershell.exe")
    }
    #[cfg(not(windows))]
    {
        let shell = std::env::var("SHELL").ok().filter(|value| !value.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
        // Login shell: an app launched from Finder/Dock inherits a minimal PATH,
        // and user aliases/PATH entries for `claude` live in the profile files.
        let mut command = CommandBuilder::new(shell);
        command.arg("-l");
        command
    }
}

fn session_dir_name(session_id: &str) -> Result<String, String> {
    let name: String =
        session_id.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '_' }).collect();
    if name.is_empty() {
        return Err("terminal session id is empty".into());
    }
    Ok(name)
}

fn context_root(app: &AppHandle) -> Result<PathBuf, String> {
    let default_data_dir = app.path().app_data_dir().map_err(|error| error.to_string())?;
    let resolution = crate::data_dir::resolve_data_dir_with_mode(default_data_dir);
    Ok(resolution.data_dir.join("claude-terminal"))
}

/// Writes the per-tab context directory that the terminal starts in. The
/// directory is keyed by tab id and kept across runs so `claude --continue`
/// can resume a tab's earlier conversation (Claude Code keys history by cwd).
#[tauri::command]
pub fn terminal_write_context(
    app: AppHandle,
    session_id: String,
    files: Vec<TerminalContextFile>,
) -> Result<String, String> {
    let dir = context_root(&app)?.join(session_dir_name(&session_id)?);
    std::fs::create_dir_all(&dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
    for file in files {
        let valid = !file.name.is_empty()
            && !file.name.contains(['/', '\\'])
            && file.name != "."
            && file.name != ".."
            && !file.name.contains('\0');
        if !valid {
            return Err(format!("invalid context file name: {}", file.name));
        }
        let path = dir.join(&file.name);
        std::fs::write(&path, file.content).map_err(|error| format!("write {}: {error}", path.display()))?;
    }
    Ok(dir.to_string_lossy().into_owned())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn terminal_spawn(
    session_id: String,
    cwd: Option<String>,
    cols: u16,
    rows: u16,
    env: Option<HashMap<String, String>>,
    initial_input: Option<String>,
    on_event: Channel<TerminalEvent>,
) -> Result<(), String> {
    if SESSIONS.lock().map_err(|error| error.to_string())?.contains_key(&session_id) {
        return Err(format!("terminal session already running: {session_id}"));
    }

    let pair = native_pty_system().openpty(pty_size(cols, rows)).map_err(|error| format!("open pty: {error}"))?;
    let mut command = default_shell();
    if let Some(cwd) = cwd.filter(|value| !value.is_empty()) {
        command.cwd(cwd);
    }
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    // Apps started from Finder/Dock usually have no locale; without one the
    // shell and Claude Code fall back to ASCII and mangle CJK text.
    if std::env::var_os("LANG").is_none() && std::env::var_os("LC_ALL").is_none() {
        command.env("LANG", "en_US.UTF-8");
    }
    for (key, value) in env.unwrap_or_default() {
        command.env(key, value);
    }

    let child = pair.slave.spawn_command(command).map_err(|error| format!("spawn shell: {error}"))?;
    // The slave end must be closed here, otherwise the reader never sees EOF
    // after the shell exits.
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().map_err(|error| format!("pty reader: {error}"))?;
    let mut writer = pair.master.take_writer().map_err(|error| format!("pty writer: {error}"))?;
    if let Some(input) = initial_input.filter(|value| !value.is_empty()) {
        // Typed ahead of the first prompt; the tty buffers it until the shell
        // reads, which also lets user aliases (e.g. `claude` with a proxy) apply.
        writer.write_all(input.as_bytes()).map_err(|error| format!("pty write: {error}"))?;
    }

    SESSIONS
        .lock()
        .map_err(|error| error.to_string())?
        .insert(session_id.clone(), TerminalSession { writer, master: pair.master, child });

    std::thread::Builder::new()
        .name(format!("terminal-{session_id}"))
        .spawn(move || {
            let engine = base64::engine::general_purpose::STANDARD;
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if on_event.send(TerminalEvent::Output { data: engine.encode(&buffer[..count]) }).is_err() {
                            break;
                        }
                    }
                }
            }
            let session = SESSIONS.lock().ok().and_then(|mut sessions| sessions.remove(&session_id));
            let code = session.and_then(|mut session| session.child.wait().ok()).map(|status| status.exit_code());
            let _ = on_event.send(TerminalEvent::Exit { code });
        })
        .map_err(|error| format!("spawn terminal reader: {error}"))?;
    Ok(())
}

#[tauri::command]
pub fn terminal_write(session_id: String, data: String) -> Result<(), String> {
    let mut sessions = SESSIONS.lock().map_err(|error| error.to_string())?;
    let session = sessions.get_mut(&session_id).ok_or_else(|| format!("terminal session not found: {session_id}"))?;
    session.writer.write_all(data.as_bytes()).map_err(|error| format!("pty write: {error}"))?;
    session.writer.flush().map_err(|error| format!("pty flush: {error}"))
}

#[tauri::command]
pub fn terminal_resize(session_id: String, cols: u16, rows: u16) -> Result<(), String> {
    let sessions = SESSIONS.lock().map_err(|error| error.to_string())?;
    let Some(session) = sessions.get(&session_id) else { return Ok(()) };
    session.master.resize(pty_size(cols, rows)).map_err(|error| format!("pty resize: {error}"))
}

#[tauri::command]
pub fn terminal_kill(session_id: String) -> Result<(), String> {
    let session = SESSIONS.lock().map_err(|error| error.to_string())?.remove(&session_id);
    if let Some(mut session) = session {
        let _ = session.child.kill();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_dir_name_strips_path_characters() {
        assert_eq!(session_dir_name("tab-1_a").unwrap(), "tab-1_a");
        assert_eq!(session_dir_name("../x/y").unwrap(), "___x_y");
        assert!(session_dir_name("").is_err());
    }
}
