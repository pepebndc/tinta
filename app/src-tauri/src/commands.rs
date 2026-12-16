//! Commands for the app window.

use crate::{state, system, MCP_ENABLED_DEFAULT};
use tinta_core::db::Origin;
use tinta_core::export::{self, Document};
use tinta_core::paths;
use serde_json::{json, Value};
use std::time::Duration;

type CommandResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Runs work that blocks, such as an engine call or a file copy, on the blocking thread pool.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> CommandResult<T> + Send + 'static) -> CommandResult<T> {
    tauri::async_runtime::spawn_blocking(work).await.map_err(err)?
}

#[tauri::command]
async fn bootstrap() -> CommandResult<Value> {
    blocking(|| {
        let s = state();
        let models = s.engine.call("models_status", json!({}), Duration::from_secs(20)).unwrap_or(json!({}));
        let permissions = s.engine.call("permissions", json!({}), Duration::from_secs(10)).unwrap_or(json!({}));
        let summaries =
            s.engine.call("summary_status", json!({}), Duration::from_secs(10)).unwrap_or(json!({"available": false}));
        let mcp_path = system::helper_path("tinta-mcp");
        let mut result = {
            let db = s.db.lock().unwrap();
            let setting = |key: &str, default: &str| db.setting(key).ok().flatten().unwrap_or_else(|| default.to_string());
            json!({
                "self_name": db.setting("self_name").ok().flatten().unwrap_or_else(system::full_name),
                "mcp_enabled": setting("mcp_enabled", MCP_ENABLED_DEFAULT) == "true",
                "last_source": setting("last_source", "com.google.Chrome"),
                "theme": setting("theme", "system"),
                "onboarded": setting("onboarded", "false") == "true",
                "auto_stop": setting("auto_stop", "true") == "true",
                "auto_summary": setting("auto_summary", "true") == "true",
                "audio_retention_days": db.audio_retention_days().map_err(err)?,
                "call_reading": setting("call_reading", "false") == "true",
                "meeting_reminders": setting("meeting_reminders", "true") == "true",
                "call_browser": setting("call_browser", system::DEFAULT_BROWSER),
                "mic_device": setting("mic_device", ""),
            })
        };
        // The app takes the locks one at a time.
        result["active"] = json!(*s.active.lock().unwrap());
        result["extension"] = json!(*s.extension.lock().unwrap());
        result["calls"] = json!(*s.calls.lock().unwrap());
        result["calendar"] = json!(s.calendar_view());
        for (key, value) in [
            ("accessibility", json!(permissions["accessibility"].as_bool().unwrap_or(false))),
            ("summaries", summaries),
            ("filevault", json!(system::filevault_on())),
            ("models_installed", json!(models["installed"].as_bool().unwrap_or(false))),
            ("models_path", models["path"].clone()),
            ("microphone", permissions["microphone"].clone()),
            ("mcp_config", json!({"mcpServers": {"tinta": {"command": mcp_path}}})),
            ("mcp_path", json!(mcp_path)),
            ("data_dir", json!(paths::data_dir())),
        ] {
            result[key] = value;
        }
        Ok(result)
    })
    .await
}

#[tauri::command]
async fn set_setting(key: String, value: String) -> CommandResult<()> {
    let allowed = [
        "self_name", "mcp_enabled", "last_source", "theme", "onboarded", "auto_stop", "auto_summary", "call_reading",
        "meeting_reminders", "call_browser", "mic_device",
    ];
    if !allowed.contains(&key.as_str()) {
        return Err(format!("unknown setting {key}"));
    }
    state().db.lock().unwrap().set_setting(&key, &value).map_err(err)?;
    if key == "call_reading" {
        crate::watch_calls(Duration::ZERO);
    }
    // A recording changes to the new microphone at once. An empty value is the default input of macOS.
    if key == "mic_device" && state().active.lock().unwrap().is_some() {
        blocking(move || state().engine.call("mic_device", json!({"uid": value}), Duration::from_secs(5)).map_err(err))
            .await?;
    }
    Ok(())
}

#[tauri::command]
async fn request_accessibility() -> CommandResult<Value> {
    blocking(|| state().engine.call("request_accessibility", json!({}), Duration::from_secs(10)).map_err(err)).await
}

/// Opens a pane of System Settings: "accessibility", "microphone", "calendars", or "internet_accounts".
#[tauri::command]
async fn open_privacy_settings(pane: String) -> CommandResult<()> {
    let url = match pane.as_str() {
        "accessibility" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
        "microphone" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
        "calendars" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars",
        "internet_accounts" => "x-apple.systempreferences:com.apple.Internet-Accounts-Settings.extension",
        other => return Err(format!("unknown settings pane {other}")),
    };
    std::process::Command::new("/usr/bin/open").arg(url).status().map_err(err)?;
    Ok(())
}

/// Reads the calendars again and returns the next meetings.
#[tauri::command]
async fn refresh_calendar() -> CommandResult<Value> {
    blocking(|| Ok(json!(state().refresh_calendar().map_err(err)?))).await
}

#[tauri::command]
async fn request_calendar() -> CommandResult<Value> {
    blocking(|| Ok(json!(state().request_calendar().map_err(err)?))).await
}

#[tauri::command]
async fn set_calendar_hidden(calendar_id: String, hidden: bool) -> CommandResult<()> {
    state().set_calendar_hidden(&calendar_id, hidden).map_err(err)
}

/// The browsers on this Mac, and the default browser, for the browser of call links.
#[tauri::command]
async fn list_browsers() -> CommandResult<Value> {
    blocking(|| Ok(json!({"browsers": system::browsers(), "default": system::default_browser()}))).await
}

/// Opens the meeting of a calendar event and returns its ID. With `join`, it also joins the call and records it.
#[tauri::command]
async fn open_event(id: String, join: bool) -> CommandResult<String> {
    blocking(move || state().open_event(&id, join).map_err(err)).await
}

/// Saves a text dump of the window of a call app to a file that the user selects.
/// The dump helps to fix the reading of Zoom and Microsoft Teams. It can contain any text of the window.
#[tauri::command]
async fn save_call_report(app: String, path: String) -> CommandResult<()> {
    blocking(move || {
        let result = state().engine.call("call_report", json!({"app": app}), Duration::from_secs(20)).map_err(err)?;
        let text = result["text"].as_str().unwrap_or_default();
        std::fs::write(&path, text).map_err(err)
    })
    .await
}

#[tauri::command]
async fn install_models() -> CommandResult<Value> {
    blocking(|| state().engine.call("install_models", json!({}), Duration::from_secs(60 * 60)).map_err(err)).await
}

#[tauri::command]
async fn request_microphone() -> CommandResult<Value> {
    blocking(|| state().engine.call("request_microphone", json!({}), Duration::from_secs(120)).map_err(err)).await
}

#[tauri::command]
async fn list_sources() -> CommandResult<Value> {
    blocking(|| state().engine.call("list_sources", json!({}), Duration::from_secs(10)).map_err(err)).await
}

/// The number of meetings that Home shows as cards.
const HOME_CARDS: usize = 8;

#[tauri::command]
async fn list_meetings() -> CommandResult<Value> {
    let s = state();
    let db = s.db.lock().unwrap();
    Ok(json!({
        "meetings": db.meetings(true).map_err(err)?,
        "folders": db.folders().map_err(err)?,
        "previews": db.previews(HOME_CARDS).map_err(err)?,
    }))
}

#[tauri::command]
async fn search(query: String) -> CommandResult<Value> {
    Ok(json!(state().db.lock().unwrap().search(&query, 50).map_err(err)?))
}

#[tauri::command]
async fn create_meeting(title: Option<String>) -> CommandResult<Value> {
    let s = state();
    let ext = s.extension.lock().unwrap().clone();
    let title = title
        .filter(|t| !t.trim().is_empty())
        .or(ext.title.filter(|t| !t.is_empty()))
        .unwrap_or_else(|| format!("Meeting {}", export::format_date(tinta_core::now_ms())));
    let meeting = s.db.lock().unwrap().create_meeting(&title, None).map_err(err)?;
    Ok(json!(meeting))
}

#[tauri::command]
async fn get_meeting(id: String) -> CommandResult<Value> {
    blocking(move || {
        let s = state();
        let (doc, participants, has_edits, has_speaker_changes, summary, summary_versions) = {
            let db = s.db.lock().unwrap();
            let doc = Document::load(&db, &id).map_err(err)?;
            (
                doc,
                db.participants(&id).map_err(err)?,
                db.has_edits(&id).map_err(err)?,
                db.has_speaker_changes(&id).map_err(err)?,
                db.summary(&id).map_err(err)?,
                db.summary_versions(&id).map_err(err)?,
            )
        };
        Ok(json!({
            "names": doc.names(),
            "meeting": doc.meeting,
            "notes": doc.notes,
            "speakers": doc.speakers.iter().filter(|sp| sp.merged_into.is_none()).collect::<Vec<_>>(),
            "turns": doc.turns,
            "chat": doc.chat,
            "participants": participants,
            "has_edits": has_edits,
            "has_speaker_changes": has_speaker_changes,
            "audio_bytes": dir_size(&paths::audio_dir(&id)),
            "summary": summary,
            "summary_versions": summary_versions,
            "summarizing": s.summarizing.lock().unwrap().contains(&id),
        }))
    })
    .await
}

#[tauri::command]
async fn set_title(id: String, title: String) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().set_title(&id, &title, Origin::User).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn set_notes(id: String, content: String) -> CommandResult<()> {
    state().db.lock().unwrap().set_notes(&id, &content, Origin::User).map_err(err)
}

#[tauri::command]
async fn set_tags(id: String, tags: Vec<String>) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().set_tags(&id, &tags, Origin::User).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn set_folder(id: String, folder: Option<String>) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().set_folder(&id, folder.as_deref(), Origin::User).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn rename_folder(folder: String, name: String) -> CommandResult<()> {
    let s = state();
    let ids = s.db.lock().unwrap().rename_folder(&folder, &name).map_err(err)?;
    ids.iter().for_each(|id| s.meeting_changed(id));
    Ok(())
}

#[tauri::command]
async fn remove_folder(folder: String) -> CommandResult<()> {
    let s = state();
    let ids = s.db.lock().unwrap().remove_folder(&folder).map_err(err)?;
    ids.iter().for_each(|id| s.meeting_changed(id));
    Ok(())
}

#[tauri::command]
async fn set_archived(id: String, archived: bool) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().set_archived(&id, archived).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn start_recording(id: String, source: String) -> CommandResult<Value> {
    blocking(move || Ok(json!(state().start_recording(&id, &source, None).map_err(err)?))).await
}

#[tauri::command]
async fn resume_recording(id: String, source: String) -> CommandResult<Value> {
    blocking(move || Ok(json!(state().resume_recording(&id, &source).map_err(err)?))).await
}

#[tauri::command]
async fn pause_recording(paused: bool) -> CommandResult<()> {
    blocking(move || state().set_paused(paused).map_err(err)).await
}

/// Mutes or unmutes the microphone of the recording. It overrides the mute state of the call app until the next change there.
#[tauri::command]
async fn set_mic_muted(muted: bool) -> CommandResult<()> {
    blocking(move || state().set_mic_muted(muted, tinta_core::now_ms(), true).map_err(err)).await
}

/// Shows the main window with a meeting, for a click in the bubble.
#[tauri::command]
async fn show_meeting(app: tauri::AppHandle, id: String) -> CommandResult<()> {
    state().emit("open_meeting", json!({"id": id}));
    crate::bubble::show_main(&app);
    Ok(())
}

#[tauri::command]
async fn stop_recording() -> CommandResult<String> {
    blocking(|| state().stop_recording().map_err(err)).await
}

/// Starts the final pass. The pre-check errors return at once, and the final pass runs on its own thread.
#[tauri::command]
async fn run_final_pass(id: String, language: Option<String>) -> CommandResult<()> {
    let s = state();
    let guard = s.begin_finalize(&id).map_err(err)?;
    std::thread::spawn(move || s.run_finalize(guard, language));
    Ok(())
}

#[tauri::command]
async fn summarize(id: String) -> CommandResult<()> {
    let s = state();
    std::thread::spawn(move || s.summarize_logged(&id));
    Ok(())
}

#[tauri::command]
async fn use_summary_version(id: String, version_id: i64) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().use_summary_version(&id, version_id).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn delete_summary_version(id: String, version_id: i64) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().delete_summary_version(&id, version_id).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn import_recording(path: String) -> CommandResult<Value> {
    blocking(move || {
        let s = state();
        let name = std::path::Path::new(&path)
            .file_stem()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Imported recording".into());
        let meeting = s.db.lock().unwrap().create_meeting(&name, Some("import")).map_err(err)?;
        // The meeting is busy from the start of the import, so no other work changes its audio.
        let guard = s.begin_finalize(&meeting.id).map_err(err)?;
        let params = json!({
            "dir": paths::meeting_dir(&meeting.id).to_string_lossy(),
            "audio_key": s.keys.audio_base64(),
            "path": path,
        });
        let imported = s
            .engine
            .call("import_audio", params, Duration::from_secs(600))
            .and_then(|_| s.db.lock().unwrap().mark_stopped(&meeting.id));
        if let Err(error) = imported {
            // The meeting has no audio that Tinta can use, so it does not stay in the library.
            drop(guard);
            if s.delete_meeting_files(&meeting.id).is_ok() {
                let _ = s.db.lock().unwrap().delete_meeting_now(&meeting.id);
            }
            return Err(err(error));
        }
        let worker = s.clone();
        std::thread::spawn(move || worker.run_finalize(guard, None));
        Ok(json!(meeting))
    })
    .await
}

/// Refuses a change to the speakers or the transcript of a meeting while a final pass runs on it.
/// The final pass replaces the speakers and the turns, so the change would be lost.
fn check_speaker_idle(speaker_id: &str) -> CommandResult<()> {
    let s = state();
    let meeting_id = s.db.lock().unwrap().speaker(speaker_id).map_err(err)?.meeting_id;
    s.check_idle(&meeting_id, false).map_err(err)
}

fn check_turn_idle(turn_id: i64) -> CommandResult<()> {
    let s = state();
    let meeting_id = s.db.lock().unwrap().turn(turn_id).map_err(err)?.meeting_id;
    s.check_idle(&meeting_id, false).map_err(err)
}

#[tauri::command]
async fn rename_speaker(speaker_id: String, name: Option<String>) -> CommandResult<()> {
    check_speaker_idle(&speaker_id)?;
    state().db.lock().unwrap().rename_speaker(&speaker_id, name.as_deref(), Origin::User).map_err(err)
}

#[tauri::command]
async fn merge_speakers(from: String, into: String) -> CommandResult<()> {
    check_speaker_idle(&from)?;
    state().db.lock().unwrap().merge_speakers(&from, &into, Origin::User).map_err(err)
}

#[tauri::command]
async fn reassign_turn(turn_id: i64, speaker_id: Option<String>) -> CommandResult<String> {
    check_turn_idle(turn_id)?;
    state().db.lock().unwrap().reassign_turn(turn_id, speaker_id.as_deref(), Origin::User).map_err(err)
}

#[tauri::command]
async fn edit_turn_text(turn_id: i64, text: String) -> CommandResult<()> {
    check_turn_idle(turn_id)?;
    state().db.lock().unwrap().edit_turn_text(turn_id, &text, Origin::User).map_err(err)
}

/// Returns a WAV clip as base64 for a speaker: the longest turn, at most 8 seconds.
#[tauri::command]
async fn speaker_sample(speaker_id: String) -> CommandResult<String> {
    blocking(move || {
        let s = state();
        let (meeting_id, track, start, end) = {
            let db = s.db.lock().unwrap();
            let speaker = db.speaker(&speaker_id).map_err(err)?;
            let turn = db
                .turns(&speaker.meeting_id)
                .map_err(err)?
                .into_iter()
                .filter(|t| t.speaker_id.as_deref() == Some(speaker_id.as_str()))
                .max_by(|a, b| (a.end - a.start).total_cmp(&(b.end - b.start)))
                .ok_or("this speaker has no turns")?;
            (speaker.meeting_id, turn.track, turn.start, turn.end.min(turn.start + 8.0))
        };
        clip(&meeting_id, &track, start, end)
    })
    .await
}

#[tauri::command]
async fn turn_audio(turn_id: i64) -> CommandResult<String> {
    blocking(move || {
        let turn = state().db.lock().unwrap().turn(turn_id).map_err(err)?;
        clip(&turn.meeting_id, &turn.track, turn.start, turn.end)
    })
    .await
}

fn clip(meeting_id: &str, track: &str, start: f64, end: f64) -> CommandResult<String> {
    let s = state();
    let meeting = s.db.lock().unwrap().meeting(meeting_id).map_err(err)?;
    if meeting.audio_deleted || meeting.audio_trashed_at.is_some() {
        return Err("the audio of this meeting is deleted".into());
    }
    let params = json!({
        "dir": paths::meeting_dir(meeting_id).to_string_lossy(),
        "audio_key": s.keys.audio_base64(),
        "track": track, "s": start, "e": end,
    });
    let result = s.engine.call("sample", params, Duration::from_secs(60)).map_err(err)?;
    Ok(result["wav_base64"].as_str().unwrap_or_default().to_string())
}

/// Moves the meeting to the trash. The app deletes it permanently after `TRASH_DAYS`.
#[tauri::command]
async fn trash_meeting(id: String) -> CommandResult<()> {
    let s = state();
    s.check_idle(&id, true).map_err(err)?;
    let trashed = s.db.lock().unwrap().trash_meeting(&id, Origin::User);
    trashed.map_err(err)
}

/// Deletes a meeting in the trash at once and permanently.
#[tauri::command]
async fn delete_meeting(id: String) -> CommandResult<()> {
    let s = state();
    s.check_idle(&id, true).map_err(err)?;
    if s.db.lock().unwrap().meeting(&id).map_err(err)?.deleted_at.is_none() {
        return Err("move the meeting to the trash first".into());
    }
    s.delete_meeting_files(&id).map_err(err)?;
    let deleted = s.db.lock().unwrap().delete_meeting_now(&id);
    deleted.map_err(err)
}

/// Deletes a new meeting that has no input, when the user leaves it. Returns true when Tinta deleted the meeting.
/// A meeting with a recording, notes, or tags stays, and so does a meeting whose recording starts now.
#[tauri::command]
async fn discard_draft(id: String) -> CommandResult<bool> {
    let s = state();
    if s.check_idle(&id, true).is_err() {
        return Ok(false);
    }
    let discarded = s.db.lock().unwrap().discard_draft(&id).map_err(err)?;
    if discarded {
        let _ = s.delete_meeting_files(&id);
    }
    Ok(discarded)
}

#[tauri::command]
async fn delete_audio(id: String) -> CommandResult<()> {
    let s = state();
    s.check_idle(&id, false).map_err(err)?;
    s.delete_audio_files(&id).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

/// Sets how many days new meetings keep their audio. Existing meetings keep their own period.
#[tauri::command]
async fn set_audio_retention_days(days: i64) -> CommandResult<()> {
    state().db.lock().unwrap().set_audio_retention_days(days).map_err(err)
}

#[tauri::command]
async fn set_audio_retention(id: String, days: i64) -> CommandResult<i64> {
    state().db.lock().unwrap().set_audio_retention(&id, days, Origin::User).map_err(err)
}

#[tauri::command]
async fn export_text(id: String, format: String) -> CommandResult<String> {
    let s = state();
    let db = s.db.lock().unwrap();
    export::render(&Document::load(&db, &id).map_err(err)?, &format).map_err(err)
}

/// Writes an export to the Downloads folder and returns the path.
#[tauri::command]
async fn export_file(id: String, format: String) -> CommandResult<String> {
    blocking(move || export_to_downloads(&id, &format)).await
}

fn export_to_downloads(id: &str, format: &str) -> CommandResult<String> {
    let s = state();
    let (title, text) = {
        let db = s.db.lock().unwrap();
        let doc = Document::load(&db, id).map_err(err)?;
        (doc.meeting.title.clone(), export::render(&doc, format).map_err(err)?)
    };
    let safe: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' })
        .collect();
    let extension = if format == "markdown" { "md" } else { format };
    let dir = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default().join("Downloads");
    let mut path = dir.join(format!("{}.{extension}", safe.trim()));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{} ({n}).{extension}", safe.trim()));
        n += 1;
    }
    std::fs::write(&path, text).map_err(err)?;
    Ok(path.to_string_lossy().to_string())
}

/// Puts an exported file on the clipboard.
#[tauri::command]
async fn copy_file(path: String) -> CommandResult<()> {
    system::copy_file(std::path::Path::new(&path)).map_err(err)
}

/// The usual export folder, if it exists.
#[tauri::command]
async fn granola_default_path() -> CommandResult<Option<String>> {
    let path = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default().join("granola-export");
    Ok(path.join("manifest.json").exists().then(|| path.to_string_lossy().to_string()))
}

#[tauri::command]
async fn granola_preview(path: String) -> CommandResult<Value> {
    blocking(move || {
        let s = state();
        let db = s.db.lock().unwrap();
        Ok(json!(tinta_core::granola::preview(&db, std::path::Path::new(&path)).map_err(err)?))
    })
    .await
}

/// Imports the meetings of a Granola export. It sends `granola_progress` events.
#[tauri::command]
async fn import_granola(path: String, include_summaries: bool) -> CommandResult<Value> {
    blocking(move || {
        let s = state();
        let summary = tinta_core::granola::import(&s.db, std::path::Path::new(&path), include_summaries, |done, total| {
            if done % 10 == 0 || done == total {
                s.emit("granola_progress", json!({"done": done, "total": total}));
            }
        })
        .map_err(err)?;
        s.emit("meeting_changed", json!({"id": ""}));
        Ok(json!(summary))
    })
    .await
}

#[tauri::command]
async fn move_library(parent: String) -> CommandResult<String> {
    blocking(move || {
        let target = state().move_library(std::path::Path::new(&parent)).map_err(err)?;
        Ok(target.to_string_lossy().to_string())
    })
    .await
}

#[tauri::command]
async fn show_library() -> CommandResult<()> {
    std::process::Command::new("/usr/bin/open").arg(paths::data_dir()).spawn().map_err(err)?;
    Ok(())
}

/// Copies the bundled Chrome extension to a fixed folder and shows it in Finder.
/// Chrome loads an unpacked extension from a folder, and the app bundle is not a good place for it.
#[tauri::command]
async fn prepare_extension(app: tauri::AppHandle) -> CommandResult<String> {
    use tauri::Manager;
    let source = app.path().resource_dir().map_err(err)?.join("extension");
    blocking(move || {
        let target = system::copy_extension(&source).map_err(err)?;
        std::process::Command::new("/usr/bin/open").arg("-R").arg(&target).spawn().map_err(err)?;
        Ok(target.to_string_lossy().to_string())
    })
    .await
}

/// Disk use of the library, the audio, and the speech models, in bytes.
#[tauri::command]
async fn storage_usage() -> CommandResult<Value> {
    blocking(|| {
        let models = state().engine.call("models_status", json!({}), Duration::from_secs(20)).unwrap_or(json!({}));
        let data = paths::data_dir();
        let library: u64 = ["library.db", "library.db-wal", "library.db-shm"]
            .iter()
            .filter_map(|name| std::fs::metadata(data.join(name)).ok())
            .map(|m| m.len())
            .sum();
        let meetings = dir_size(&data.join("meetings"));
        let models = models["path"].as_str().map(|p| dir_size(std::path::Path::new(p))).unwrap_or(0);
        Ok(json!({"library": library, "audio": meetings, "total": library + meetings, "models": models}))
    })
    .await
}

/// The total size of the files in a folder. A missing folder has size 0.
fn dir_size(path: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(t) if t.is_dir() => dir_size(&entry.path()),
            Ok(t) if t.is_file() => entry.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

#[tauri::command]
async fn trash() -> CommandResult<Value> {
    Ok(json!(state().db.lock().unwrap().trash().map_err(err)?))
}

#[tauri::command]
async fn restore(id: String) -> CommandResult<()> {
    let s = state();
    s.db.lock().unwrap().restore(&id).map_err(err)?;
    s.meeting_changed(&id);
    Ok(())
}

#[tauri::command]
async fn mcp_activity() -> CommandResult<Value> {
    let s = state();
    let db = s.db.lock().unwrap();
    Ok(json!({
        "revisions": db.revisions(Some(Origin::Mcp), 200).map_err(err)?,
        "access": db.access_log(200).map_err(err)?,
        "tools": tinta_core::tools::catalog(),
    }))
}

#[tauri::command]
async fn undo(revision_id: i64) -> CommandResult<()> {
    let s = state();
    let changed = s.db.lock().unwrap().undo(revision_id).map_err(err)?;
    changed.iter().for_each(|id| s.meeting_changed(id));
    Ok(())
}

pub fn handler() -> impl Fn(tauri::ipc::Invoke) -> bool + Send + Sync + 'static {
    tauri::generate_handler![
        bootstrap,
        set_setting,
        install_models,
        request_microphone,
        request_accessibility,
        open_privacy_settings,
        refresh_calendar,
        request_calendar,
        set_calendar_hidden,
        open_event,
        list_browsers,
        set_mic_muted,
        show_meeting,
        save_call_report,
        list_sources,
        list_meetings,
        search,
        create_meeting,
        get_meeting,
        set_title,
        set_notes,
        set_tags,
        set_folder,
        rename_folder,
        remove_folder,
        set_archived,
        start_recording,
        resume_recording,
        pause_recording,
        stop_recording,
        run_final_pass,
        import_recording,
        rename_speaker,
        merge_speakers,
        reassign_turn,
        edit_turn_text,
        speaker_sample,
        turn_audio,
        trash_meeting,
        delete_meeting,
        discard_draft,
        delete_audio,
        set_audio_retention,
        set_audio_retention_days,
        export_text,
        export_file,
        copy_file,
        move_library,
        show_library,
        prepare_extension,
        storage_usage,
        summarize,
        use_summary_version,
        delete_summary_version,
        granola_default_path,
        granola_preview,
        import_granola,
        trash,
        restore,
        mcp_activity,
        undo,
    ]
}
