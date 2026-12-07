//! The `recorder_*` commands, called by the board only. Payloads in
//! camelCase under `payload`, like the other board commands. All of them are
//! async: none runs on the main thread, which a status read during a save
//! or a file copy would otherwise hold up.
//!
//! | Command | Payload | Answer |
//! |---|---|---|
//! | `recorder_status` | — | [`RecorderStatus`] |
//! | `recorder_save` | — | [`ReplayInfo`], or the error code of [`super::replay::ReplayError`] |
//! | `recorder_take_replay` | — | the replay waiting, or `null` |
//! | `recorder_replay_track` | `{ id, index }` | the bytes of one FLAC file (`ArrayBuffer`), or `unknown_replay` |
//! | `recorder_discard_replay` | `{ id }` | `true` when that replay was the one waiting |

use serde_json::Value;
use tauri::ipc::Response;
use tauri::{AppHandle, State, WebviewWindow, Wry};

use super::replay::ReplayInfo;
use super::{RecorderState, RecorderStatus};

/// Every recorder command (all of them for the board window).
pub const COMMANDS: [&str; 5] = [
    "recorder_status",
    "recorder_save",
    "recorder_take_replay",
    "recorder_replay_track",
    "recorder_discard_replay",
];

/// `command` may be called from the window labelled `window`.
fn ensure_allowed(window: &str, command: &str) -> Result<(), String> {
    if crate::commands::command_allowed(window, command) {
        return Ok(());
    }
    tracing::warn!(
        window,
        command,
        "commande IPC refusée : non autorisée pour cette fenêtre"
    );
    Err(format!(
        "commande '{command}' non autorisée pour la fenêtre '{window}'"
    ))
}

fn whole_number(payload: &Value, key: &str) -> Result<u64, String> {
    payload
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{key} : entier positif attendu"))
}

/// The `id` of a replay in `{ id }`.
pub fn replay_id(payload: &Value) -> Result<u64, String> {
    whole_number(payload, "id")
}

/// The `id` and file `index` of `{ id, index }`.
pub fn track_request(payload: &Value) -> Result<(u64, usize), String> {
    let id = whole_number(payload, "id")?;
    let index = whole_number(payload, "index")?;
    let index = usize::try_from(index).map_err(|_| "index : trop grand".to_owned())?;
    Ok((id, index))
}

/// `recorder_status` — the recorder's state for the settings page.
#[tauri::command]
pub async fn recorder_status(
    window: WebviewWindow<Wry>,
    state: State<'_, RecorderState>,
) -> Result<RecorderStatus, String> {
    ensure_allowed(window.label(), "recorder_status")?;
    Ok(state.status())
}

/// `recorder_save` — saves the replay of the last seconds and announces it
/// (`overlay://recorder-replay`). Async: the encoding takes a moment.
#[tauri::command]
pub async fn recorder_save(
    window: WebviewWindow<Wry>,
    app: AppHandle<Wry>,
) -> Result<ReplayInfo, String> {
    ensure_allowed(window.label(), "recorder_save")?;
    tauri::async_runtime::spawn_blocking(move || super::save_and_announce(&app))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.code().to_owned())
}

/// `recorder_take_replay` — the replay waiting, for a board that was not
/// loaded when it was announced.
#[tauri::command]
pub async fn recorder_take_replay(
    window: WebviewWindow<Wry>,
    state: State<'_, RecorderState>,
) -> Result<Option<ReplayInfo>, String> {
    ensure_allowed(window.label(), "recorder_take_replay")?;
    Ok(state.pending_replay())
}

/// `recorder_replay_track` — one FLAC file of the replay waiting, as bytes.
#[tauri::command]
pub async fn recorder_replay_track(
    window: WebviewWindow<Wry>,
    state: State<'_, RecorderState>,
    payload: Value,
) -> Result<Response, String> {
    ensure_allowed(window.label(), "recorder_replay_track")?;
    let (id, index) = track_request(&payload)?;
    state
        .replay_track(id, index)
        .map(Response::new)
        .ok_or_else(|| "unknown_replay".to_owned())
}

/// `recorder_discard_replay` — forgets the replay once the board has its
/// files.
#[tauri::command]
pub async fn recorder_discard_replay(
    window: WebviewWindow<Wry>,
    state: State<'_, RecorderState>,
    payload: Value,
) -> Result<bool, String> {
    ensure_allowed(window.label(), "recorder_discard_replay")?;
    let id = replay_id(&payload)?;
    Ok(state.discard_replay(id))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::commands::command_allowed;

    #[test]
    fn only_the_board_may_call_the_recorder() {
        for command in COMMANDS {
            assert!(command_allowed("board", command), "{command}");
            assert!(!command_allowed("overlay", command), "{command}");
            assert!(!command_allowed("unknown", command), "{command}");
            assert_eq!(ensure_allowed("board", command), Ok(()));
            let refused = ensure_allowed("overlay", command).unwrap_err();
            assert!(
                refused.contains(command) && refused.contains("'overlay'"),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_replay_is_named_by_its_whole_id() {
        assert_eq!(replay_id(&json!({ "id": 7 })), Ok(7));
        assert_eq!(replay_id(&json!({ "id": 0 })), Ok(0));
        for bad in [
            json!({}),
            json!({ "id": -1 }),
            json!({ "id": 1.5 }),
            json!({ "id": "7" }),
            json!(null),
            json!([7]),
        ] {
            let error = replay_id(&bad).unwrap_err();
            assert!(error.starts_with("id"), "{bad}: {error}");
        }
    }

    #[test]
    fn a_file_is_named_by_its_replay_and_index() {
        assert_eq!(track_request(&json!({ "id": 3, "index": 0 })), Ok((3, 0)));
        assert_eq!(track_request(&json!({ "id": 3, "index": 7 })), Ok((3, 7)));
        let error = track_request(&json!({ "id": 3 })).unwrap_err();
        assert!(error.starts_with("index"), "{error}");
        let error = track_request(&json!({ "index": 1 })).unwrap_err();
        assert!(error.starts_with("id"), "{error}");
        let error = track_request(&json!({ "id": 3, "index": -1 })).unwrap_err();
        assert!(error.starts_with("index"), "{error}");
    }
}
