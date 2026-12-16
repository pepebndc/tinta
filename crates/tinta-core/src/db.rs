use crate::clock::{MeetingClock, Session};
use crate::keys::Keys;
use crate::{now_ms, DAY_MS, DEFAULT_AUDIO_RETENTION_DAYS, MAX_AUDIO_RETENTION_DAYS, TRASH_DAYS};

const AUDIO_RETENTION_SETTING: &str = "audio_retention_days";
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

/// The kinds of search entries. Each meeting has one entry of each kind.
const SEARCH_KINDS: [&str; 6] = ["title", "notes", "summary", "speakers", "transcript", "chat"];

/// The author of a summary that an MCP client wrote.
pub const MCP_AUTHOR: &str = "MCP client";

/// One version of the summary of a meeting. A meeting keeps every version until the user deletes it.
/// The version in use is the summary that Tinta shows, searches, and exports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    #[serde(default)]
    pub id: i64,
    pub content: String,
    /// The local model, or `MCP_AUTHOR`.
    pub written_by: String,
    /// The time when the local model or the MCP client wrote this version.
    pub updated_at: i64,
    #[serde(default)]
    pub current: bool,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meetings (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    ended_at INTEGER,
    duration REAL NOT NULL DEFAULT 0,
    state TEXT NOT NULL,
    language TEXT,
    source TEXT,
    meeting_code TEXT,
    folder TEXT,
    archived INTEGER NOT NULL DEFAULT 0,
    audio_until INTEGER,
    audio_deleted INTEGER NOT NULL DEFAULT 0,
    audio_trashed_at INTEGER,
    deleted_at INTEGER,
    error TEXT
);
CREATE TABLE IF NOT EXISTS recordings (
    meeting_id TEXT NOT NULL,
    start_wall_ms INTEGER NOT NULL,
    offset_seconds REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS notes (
    meeting_id TEXT PRIMARY KEY,
    content TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS summary_versions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    meeting_id TEXT NOT NULL,
    content TEXT NOT NULL,
    written_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    current INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS summary_versions_meeting ON summary_versions (meeting_id, created_at);
CREATE UNIQUE INDEX IF NOT EXISTS summary_versions_current ON summary_versions (meeting_id) WHERE current = 1;
CREATE TABLE IF NOT EXISTS tags (
    meeting_id TEXT NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY (meeting_id, tag)
);
CREATE TABLE IF NOT EXISTS speakers (
    id TEXT PRIMARY KEY,
    meeting_id TEXT NOT NULL,
    label TEXT NOT NULL,
    track TEXT NOT NULL,
    name TEXT,
    name_source TEXT,
    suggestion TEXT,
    suggestion_score REAL,
    merged_into TEXT
);
CREATE TABLE IF NOT EXISTS turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    meeting_id TEXT NOT NULL,
    track TEXT NOT NULL,
    speaker_id TEXT,
    start REAL NOT NULL,
    end REAL NOT NULL,
    text TEXT NOT NULL,
    provisional INTEGER NOT NULL DEFAULT 0,
    live_name TEXT,
    name_changed INTEGER NOT NULL DEFAULT 0,
    edited INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS turns_meeting ON turns (meeting_id, start);
CREATE INDEX IF NOT EXISTS turns_speaker ON turns (speaker_id);
CREATE INDEX IF NOT EXISTS speakers_meeting ON speakers (meeting_id);
CREATE INDEX IF NOT EXISTS recordings_meeting ON recordings (meeting_id);
CREATE TABLE IF NOT EXISTS participants (
    meeting_id TEXT NOT NULL,
    participant_id TEXT NOT NULL,
    name TEXT NOT NULL,
    is_self INTEGER NOT NULL,
    PRIMARY KEY (meeting_id, participant_id)
);
CREATE TABLE IF NOT EXISTS speaker_events (
    meeting_id TEXT NOT NULL,
    t_ms INTEGER NOT NULL,
    speaking TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS speaker_events_meeting ON speaker_events (meeting_id, t_ms);
CREATE TABLE IF NOT EXISTS chat_messages (
    meeting_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    t_ms INTEGER NOT NULL,
    sender TEXT NOT NULL,
    is_self INTEGER NOT NULL,
    text TEXT NOT NULL,
    PRIMARY KEY (meeting_id, message_id)
);
CREATE TABLE IF NOT EXISTS revisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    batch TEXT NOT NULL,
    meeting_id TEXT NOT NULL,
    entity TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    field TEXT NOT NULL,
    origin TEXT NOT NULL,
    old_value TEXT,
    new_value TEXT,
    ts INTEGER NOT NULL,
    undone INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS revisions_meeting ON revisions (meeting_id);
CREATE INDEX IF NOT EXISTS revisions_batch ON revisions (batch);
CREATE TABLE IF NOT EXISTS access_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    session TEXT NOT NULL,
    tool TEXT NOT NULL,
    meeting_ids TEXT NOT NULL,
    result TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(meeting_id UNINDEXED, kind UNINDEXED, body, tokenize = 'unicode61 remove_diacritics 2');
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    User,
    Mcp,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::User => "user",
            Origin::Mcp => "mcp",
        }
    }
}

/// One change that the MCP screen shows and can undo.
struct Change<'a> {
    meeting_id: &'a str,
    entity: &'a str,
    entity_id: &'a str,
    field: &'a str,
    old: Option<&'a str>,
    new: Option<&'a str>,
}

impl<'a> Change<'a> {
    /// A change of a field of the meeting itself.
    fn meeting(id: &'a str, field: &'a str, old: Option<&'a str>, new: Option<&'a str>) -> Self {
        Change { meeting_id: id, entity: "meeting", entity_id: id, field, old, new }
    }

    /// A change of a part of the meeting that has the meeting ID, such as the notes or the summary.
    fn whole(id: &'a str, entity: &'a str, old: Option<&'a str>, new: Option<&'a str>) -> Self {
        Change { meeting_id: id, entity, entity_id: id, field: "content", old, new }
    }
}

/// A short view of a meeting for the meeting cards on Home.
#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub summary: Option<String>,
    pub people: Vec<String>,
}

/// The first line of a summary that is not a heading, without Markdown marks.
fn summary_line(content: &str) -> Option<String> {
    let line = content.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let text = line.trim_start_matches("- ").replace("**", "");
    let mut short: String = text.chars().take(160).collect();
    if text.chars().count() > 160 {
        short.push('…');
    }
    Some(short)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meeting {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub duration: f64,
    pub state: String,
    pub language: Option<String>,
    pub source: Option<String>,
    pub meeting_code: Option<String>,
    pub folder: Option<String>,
    pub archived: bool,
    pub audio_until: Option<i64>,
    pub audio_deleted: bool,
    pub audio_trashed_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub error: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Speaker {
    pub id: String,
    pub meeting_id: String,
    pub label: String,
    pub track: String,
    pub name: Option<String>,
    /// "user", "platform", or "self".
    pub name_source: Option<String>,
    pub suggestion: Option<String>,
    pub suggestion_score: Option<f64>,
    pub merged_into: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: i64,
    pub meeting_id: String,
    pub track: String,
    pub speaker_id: Option<String>,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub provisional: bool,
    pub live_name: Option<String>,
    pub name_changed: bool,
    pub edited: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Participant {
    pub participant_id: String,
    pub name: String,
    pub is_self: bool,
}

/// A message from the chat of the call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub message_id: String,
    pub sender: String,
    pub is_self: bool,
    pub text: String,
    /// The wall clock time when the message arrived, in epoch milliseconds.
    pub t_ms: i64,
    /// The time on the meeting clock, in seconds. It is 0 for a message from before the recording.
    pub start: f64,
}

/// A chat message from the call, before it has a time on the meeting clock.
#[derive(Debug, Clone)]
pub struct NewChatMessage {
    pub message_id: String,
    pub sender: String,
    pub is_self: bool,
    pub text: String,
    pub t_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Revision {
    pub id: i64,
    pub batch: String,
    pub meeting_id: String,
    pub entity: String,
    pub entity_id: String,
    pub field: String,
    pub origin: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub ts: i64,
    pub undone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessEntry {
    pub id: i64,
    pub ts: i64,
    pub session: String,
    pub tool: String,
    pub meeting_ids: Vec<String>,
    pub result: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub meeting_id: String,
    pub title: String,
    pub kind: String,
    pub snippet: String,
}

/// A speaker to create during the final pass.
#[derive(Debug, Clone)]
pub struct NewSpeaker {
    pub label: String,
    pub track: String,
    pub name: Option<String>,
    pub name_source: Option<String>,
    pub suggestion: Option<String>,
    pub suggestion_score: Option<f64>,
}

/// A final turn. `speaker_label` refers to a `NewSpeaker` label.
#[derive(Debug, Clone)]
pub struct NewTurn {
    pub track: String,
    pub speaker_label: String,
    pub start: f64,
    pub end: f64,
    pub text: String,
}

pub struct Db {
    conn: Connection,
}

fn meeting_from_row(row: &Row) -> rusqlite::Result<Meeting> {
    Ok(Meeting {
        id: row.get("id")?,
        title: row.get("title")?,
        created_at: row.get("created_at")?,
        started_at: row.get("started_at")?,
        ended_at: row.get("ended_at")?,
        duration: row.get("duration")?,
        state: row.get("state")?,
        language: row.get("language")?,
        source: row.get("source")?,
        meeting_code: row.get("meeting_code")?,
        folder: row.get("folder")?,
        archived: row.get::<_, i64>("archived")? != 0,
        audio_until: row.get("audio_until")?,
        audio_deleted: row.get::<_, i64>("audio_deleted")? != 0,
        audio_trashed_at: row.get("audio_trashed_at")?,
        deleted_at: row.get("deleted_at")?,
        error: row.get("error")?,
        tags: Vec::new(),
    })
}

fn speaker_from_row(row: &Row) -> rusqlite::Result<Speaker> {
    Ok(Speaker {
        id: row.get("id")?,
        meeting_id: row.get("meeting_id")?,
        label: row.get("label")?,
        track: row.get("track")?,
        name: row.get("name")?,
        name_source: row.get("name_source")?,
        suggestion: row.get("suggestion")?,
        suggestion_score: row.get("suggestion_score")?,
        merged_into: row.get("merged_into")?,
    })
}

fn summary_from_row(row: &Row) -> rusqlite::Result<Summary> {
    Ok(Summary {
        id: row.get(0)?,
        content: row.get(1)?,
        written_by: row.get(2)?,
        updated_at: row.get(3)?,
        current: row.get::<_, i64>(4)? != 0,
    })
}

fn turn_from_row(row: &Row) -> rusqlite::Result<Turn> {
    Ok(Turn {
        id: row.get("id")?,
        meeting_id: row.get("meeting_id")?,
        track: row.get("track")?,
        speaker_id: row.get("speaker_id")?,
        start: row.get("start")?,
        end: row.get("end")?,
        text: row.get("text")?,
        provisional: row.get::<_, i64>("provisional")? != 0,
        live_name: row.get("live_name")?,
        name_changed: row.get::<_, i64>("name_changed")? != 0,
        edited: row.get::<_, i64>("edited")? != 0,
    })
}

fn revision_from_row(row: &Row) -> rusqlite::Result<Revision> {
    Ok(Revision {
        id: row.get("id")?,
        batch: row.get("batch")?,
        meeting_id: row.get("meeting_id")?,
        entity: row.get("entity")?,
        entity_id: row.get("entity_id")?,
        field: row.get("field")?,
        origin: row.get("origin")?,
        old_value: row.get("old_value")?,
        new_value: row.get("new_value")?,
        ts: row.get("ts")?,
        undone: row.get::<_, i64>("undone")? != 0,
    })
}

impl Db {
    pub fn open(path: &Path, keys: &Keys) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        Self::init(conn, keys)
    }

    pub fn open_in_memory(keys: &Keys) -> Result<Self> {
        Self::init(Connection::open_in_memory()?, keys)
    }

    fn init(conn: Connection, keys: &Keys) -> Result<Self> {
        conn.execute_batch(&format!("PRAGMA key = \"x'{}'\";", hex::encode(keys.database)))?;
        // The first statement that reads the file fails with "not a database" when the key is wrong.
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;").map_err(|e| {
            match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::NotADatabase) => anyhow!("the database key does not match"),
                _ => anyhow::Error::new(e).context("cannot open the database"),
            }
        })?;
        // Deleted rows and deleted search terms leave no content in the free pages of the file.
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch("INSERT INTO search (search, rank) VALUES ('secure-delete', 1);")?;
        let db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    /// Adds columns that later versions need to libraries that exist already.
    fn migrate(&self) -> Result<()> {
        let columns: Vec<String> = self
            .conn
            .prepare("SELECT name FROM pragma_table_info('meetings')")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if !columns.iter().any(|c| c == "external_id") {
            self.conn.execute_batch("ALTER TABLE meetings ADD COLUMN external_id TEXT;")?;
        }
        self.conn
            .execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS meetings_external ON meetings (external_id);")?;
        // A meeting with an audio deadline has audio. Versions before 0.9.4 could mark such a meeting as
        // "audio deleted", and then the audio retention did not apply to it.
        self.conn
            .execute_batch("UPDATE meetings SET audio_deleted = 0 WHERE audio_deleted = 1 AND audio_until IS NOT NULL;")?;
        self.migrate_summaries()
    }

    /// A library from an older Tinta has one summary for each meeting in a `summaries` table.
    /// Each summary becomes the version in use. The summaries that MCP changes replaced are in the change log,
    /// so they become earlier versions.
    fn migrate_summaries(&self) -> Result<()> {
        let old: bool = self
            .conn
            .query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'summaries')", [], |r| r.get(0))?;
        if !old {
            return Ok(());
        }
        self.atomic(|| {
            self.conn.execute_batch(
                "INSERT INTO summary_versions (meeting_id, content, written_by, created_at, current)
                 SELECT meeting_id, content, model, created_at, 1 FROM summaries;",
            )?;
            let replaced: Vec<(String, String)> = self
                .conn
                .prepare("SELECT meeting_id, old_value FROM revisions WHERE entity = 'summary' AND field = 'content' AND old_value IS NOT NULL ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (meeting_id, old_value) in replaced {
                let Ok(s) = serde_json::from_str::<Summary>(&old_value) else { continue };
                self.conn.execute(
                    "INSERT INTO summary_versions (meeting_id, content, written_by, created_at)
                     SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (
                         SELECT 1 FROM summary_versions WHERE meeting_id = ?1 AND content = ?2 AND created_at = ?4)",
                    params![meeting_id, s.content, s.written_by, s.updated_at],
                )?;
            }
            self.conn.execute_batch("DROP TABLE summaries;")?;
            Ok(())
        })
    }

    /// Runs `f` in one transaction, so a change, its revision, and its search entry are saved together.
    /// A call inside another `atomic` call joins the outer transaction.
    fn atomic<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return f();
        }
        let tx = self.conn.unchecked_transaction()?;
        let value = f()?;
        tx.commit()?;
        Ok(value)
    }

    pub fn external_exists(&self, external_id: &str) -> Result<bool> {
        let count: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM meetings WHERE external_id = ?1", [external_id], |r| r.get(0))?;
        Ok(count > 0)
    }

    /// Inserts a meeting from another app in one transaction. Imported meetings have no audio.
    pub fn insert_imported(&mut self, m: &crate::granola::Imported) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO meetings (id, title, created_at, started_at, ended_at, state, source, folder, audio_deleted, external_id)
             VALUES (?1, ?2, ?3, ?3, ?3, 'ready', ?4, 'Granola', 1, ?5)",
            params![id, m.title, m.started_at, crate::granola::SOURCE, m.external_id],
        )?;
        tx.execute("INSERT INTO notes (meeting_id, content, updated_at) VALUES (?1, ?2, ?3)", params![id, m.notes, now_ms()])?;
        let mut tags = vec!["granola"];
        if m.shared {
            tags.push("shared-with-me");
        }
        for tag in tags {
            tx.execute("INSERT INTO tags (meeting_id, tag) VALUES (?1, ?2)", params![id, tag])?;
        }
        for p in &m.participants {
            tx.execute(
                "INSERT OR IGNORE INTO participants (meeting_id, participant_id, name, is_self) VALUES (?1, ?2, ?3, ?4)",
                params![id, p.participant_id, p.name, p.is_self as i64],
            )?;
        }
        let mut speaker_ids = std::collections::HashMap::new();
        for s in &m.speakers {
            let speaker_id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO speakers (id, meeting_id, label, track, name, name_source) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![speaker_id, id, s.label, s.track, s.name, s.name_source],
            )?;
            speaker_ids.insert(s.label.clone(), speaker_id);
        }
        for t in &m.turns {
            tx.execute(
                "INSERT INTO turns (meeting_id, track, speaker_id, start, end, text) VALUES (?1, ?2, ?3, 0, 0, ?4)",
                params![id, t.track, speaker_ids.get(&t.speaker_label), t.text],
            )?;
        }
        tx.commit()?;
        self.reindex(&id)
    }

    /// Writes all pending changes into the main database file, so the file can be copied.
    pub fn checkpoint(&self) -> Result<()> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    // MARK: Settings

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// The number of days that new meetings keep their audio: the `audio_retention_days` setting,
    /// or `DEFAULT_AUDIO_RETENTION_DAYS`.
    pub fn audio_retention_days(&self) -> Result<i64> {
        let stored = self.setting(AUDIO_RETENTION_SETTING)?.and_then(|v| v.parse::<i64>().ok());
        Ok(stored.filter(|d| (0..=MAX_AUDIO_RETENTION_DAYS).contains(d)).unwrap_or(DEFAULT_AUDIO_RETENTION_DAYS))
    }

    pub fn set_audio_retention_days(&self, days: i64) -> Result<()> {
        if !(0..=MAX_AUDIO_RETENTION_DAYS).contains(&days) {
            bail!("the retention period must be between 0 and {MAX_AUDIO_RETENTION_DAYS} days");
        }
        self.set_setting(AUDIO_RETENTION_SETTING, &days.to_string())
    }

    // MARK: Meetings

    pub fn create_meeting(&self, title: &str, source: Option<&str>) -> Result<Meeting> {
        let id = uuid::Uuid::new_v4().to_string();
        self.atomic(|| {
            self.conn.execute(
                "INSERT INTO meetings (id, title, created_at, state, source) VALUES (?1, ?2, ?3, 'draft', ?4)",
                params![id, title, now_ms(), source],
            )?;
            self.conn.execute(
                "INSERT INTO notes (meeting_id, content, updated_at) VALUES (?1, '', ?2)",
                params![id, now_ms()],
            )?;
            self.reindex(&id)
        })?;
        self.meeting(&id)
    }

    /// The meeting of a calendar event. It creates the meeting when the event has none yet.
    /// A meeting in the trash gives up the event, so the event gets a new meeting.
    pub fn meeting_for_event(&self, event_id: &str, title: &str) -> Result<Meeting> {
        let external = crate::calendar::external_id(event_id);
        let existing: Option<(String, Option<i64>)> = self
            .conn
            .query_row("SELECT id, deleted_at FROM meetings WHERE external_id = ?1", [&external], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((id, None)) = &existing {
            return self.meeting(id);
        }
        self.atomic(|| {
            if let Some((id, _)) = &existing {
                self.conn.execute("UPDATE meetings SET external_id = NULL WHERE id = ?1", [id])?;
            }
            let meeting = self.create_meeting(title, None)?;
            self.conn.execute("UPDATE meetings SET external_id = ?1 WHERE id = ?2", params![external, meeting.id])?;
            Ok(meeting)
        })
    }

    /// The meetings that the user created from calendar events, by event ID. Meetings in the trash are not in the map.
    pub fn event_meetings(&self) -> Result<HashMap<String, String>> {
        let prefix = format!("{}:", crate::calendar::EXTERNAL_PREFIX);
        let mut stmt = self.conn.prepare(
            "SELECT external_id, id FROM meetings WHERE deleted_at IS NULL AND substr(external_id, 1, length(?1)) = ?1",
        )?;
        let rows = stmt.query_map([&prefix], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut meetings = HashMap::new();
        for row in rows {
            let (external, id) = row?;
            meetings.insert(external[prefix.len()..].to_string(), id);
        }
        Ok(meetings)
    }

    pub fn meeting(&self, id: &str) -> Result<Meeting> {
        let mut meeting = self
            .conn
            .query_row("SELECT * FROM meetings WHERE id = ?1", [id], meeting_from_row)
            .optional()?
            .ok_or_else(|| anyhow!("meeting not found: {id}"))?;
        meeting.tags = self.tags(id)?;
        Ok(meeting)
    }

    /// The IDs of the meetings outside the trash that start with `prefix`, two at most.
    /// Two IDs show that the prefix is not unique.
    pub fn ids_with_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM meetings WHERE deleted_at IS NULL AND substr(id, 1, length(?1)) = ?1 LIMIT 2",
        )?;
        let rows = stmt.query_map([prefix], |r| r.get(0))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Returns meetings that are not in the trash, newest first.
    pub fn meetings(&self, include_archived: bool) -> Result<Vec<Meeting>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM meetings WHERE deleted_at IS NULL AND (?1 OR archived = 0) ORDER BY created_at DESC",
        )?;
        let mut meetings: Vec<Meeting> =
            stmt.query_map([include_archived], meeting_from_row)?.collect::<rusqlite::Result<_>>()?;
        let mut tags: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        let mut stmt = self.conn.prepare("SELECT meeting_id, tag FROM tags ORDER BY tag")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, tag) = row?;
            tags.entry(id).or_default().push(tag);
        }
        for meeting in &mut meetings {
            meeting.tags = tags.remove(&meeting.id).unwrap_or_default();
        }
        Ok(meetings)
    }

    /// The first line of the summary and the names of the other people, for the latest `limit` meetings.
    /// Home shows these on its meeting cards.
    pub fn previews(&self, limit: usize) -> Result<HashMap<String, Preview>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.id, s.content FROM meetings m LEFT JOIN summary_versions s ON s.meeting_id = m.id AND s.current = 1
             WHERE m.deleted_at IS NULL AND m.archived = 0 ORDER BY m.created_at DESC LIMIT ?1",
        )?;
        let mut previews: HashMap<String, Preview> = HashMap::new();
        for row in stmt.query_map([limit as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
            let (id, summary) = row?;
            previews.insert(id, Preview { summary: summary.as_deref().and_then(summary_line), people: Vec::new() });
        }
        let mut stmt = self.conn.prepare(
            "WITH latest AS (SELECT id FROM meetings WHERE deleted_at IS NULL AND archived = 0 ORDER BY created_at DESC LIMIT ?1)
             SELECT meeting_id, name FROM participants WHERE is_self = 0 AND meeting_id IN latest
             UNION SELECT meeting_id, name FROM speakers
                WHERE name IS NOT NULL AND merged_into IS NULL AND track = 'remote' AND meeting_id IN latest",
        )?;
        for row in stmt.query_map([limit as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, name) = row?;
            if let Some(preview) = previews.get_mut(&id) {
                if !preview.people.contains(&name) {
                    preview.people.push(name);
                }
            }
        }
        Ok(previews)
    }

    pub fn trash(&self) -> Result<Vec<Meeting>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM meetings WHERE deleted_at IS NOT NULL OR audio_trashed_at IS NOT NULL ORDER BY created_at DESC")?;
        let rows = stmt.query_map([], meeting_from_row)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn set_state(&self, id: &str, state: &str, error: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE meetings SET state = ?2, error = ?3 WHERE id = ?1",
            params![id, state, error],
        )?;
        Ok(())
    }

    /// Records the start of the meeting clock. A meeting has one recording.
    pub fn mark_started(&self, id: &str, start_wall_ms: i64, meeting_code: Option<&str>) -> Result<()> {
        if self.start_wall_ms(id)?.is_some() {
            bail!("this meeting already has a recording");
        }
        self.atomic(|| {
            self.conn.execute(
                "INSERT INTO recordings (meeting_id, start_wall_ms, offset_seconds) VALUES (?1, ?2, 0)",
                params![id, start_wall_ms],
            )?;
            // The meeting has audio from now on, so the audio retention applies to it.
            let updated = self.conn.execute(
                "UPDATE meetings SET state = 'recording', audio_deleted = 0, started_at = COALESCE(started_at, ?2), meeting_code = COALESCE(?3, meeting_code) WHERE id = ?1",
                params![id, start_wall_ms, meeting_code],
            )?;
            if updated == 0 {
                bail!("meeting not found: {id}");
            }
            Ok(())
        })
    }

    /// Records the start of a session that continues a meeting after its end. `offset_seconds` is the end of the
    /// audio that the meeting has, where the new session starts on the meeting clock. The meeting gets a new end.
    pub fn mark_resumed(&self, id: &str, start_wall_ms: i64, offset_seconds: f64) -> Result<()> {
        if self.start_wall_ms(id)?.is_none() {
            bail!("this meeting has no recording to resume");
        }
        self.atomic(|| {
            self.conn.execute(
                "INSERT INTO recordings (meeting_id, start_wall_ms, offset_seconds) VALUES (?1, ?2, ?3)",
                params![id, start_wall_ms, offset_seconds],
            )?;
            self.conn.execute(
                "UPDATE meetings SET state = 'recording', audio_deleted = 0, ended_at = NULL, error = NULL WHERE id = ?1",
                [id],
            )?;
            Ok(())
        })
    }

    /// The meeting clock of a meeting, from its recording sessions. None when the meeting has no recording.
    pub fn meeting_clock(&self, id: &str) -> Result<Option<MeetingClock>> {
        let mut stmt = self.conn.prepare("SELECT start_wall_ms, offset_seconds FROM recordings WHERE meeting_id = ?1")?;
        let sessions = stmt
            .query_map([id], |r| Ok(Session { start_wall_ms: r.get(0)?, offset_seconds: r.get(1)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(MeetingClock::new(sessions))
    }

    /// The wall clock time of the start of the meeting clock.
    pub fn start_wall_ms(&self, id: &str) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MIN(start_wall_ms) FROM recordings WHERE meeting_id = ?1",
            [id],
            |r| r.get(0),
        )?)
    }

    /// Sets the state to processing. A meeting that has an end time keeps it.
    /// Search finds the live transcript from now on, also when the final pass fails.
    pub fn mark_stopped(&self, id: &str) -> Result<()> {
        self.atomic(|| {
            self.conn.execute(
                "UPDATE meetings SET state = 'processing', ended_at = COALESCE(ended_at, ?2) WHERE id = ?1",
                params![id, now_ms()],
            )?;
            self.reindex_kind(id, "transcript")
        })
    }

    /// Records a change, so the MCP screen can show it and undo it. The changes of one batch undo together.
    fn record(&self, batch: &str, origin: Origin, change: Change) -> Result<()> {
        let Change { meeting_id, entity, entity_id, field, old, new } = change;
        self.conn.execute(
            "INSERT INTO revisions (batch, meeting_id, entity, entity_id, field, origin, old_value, new_value, ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![batch, meeting_id, entity, entity_id, field, origin.as_str(), old, new, now_ms()],
        )?;
        Ok(())
    }

    fn new_batch() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    pub fn set_title(&self, id: &str, title: &str, origin: Origin) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            bail!("the title is empty");
        }
        let old = self.meeting(id)?.title;
        self.atomic(|| {
            self.conn.execute("UPDATE meetings SET title = ?2 WHERE id = ?1", params![id, title])?;
            self.record(&Self::new_batch(), origin, Change::meeting(id, "title", Some(&old), Some(title)))?;
            self.reindex_kind(id, "title")
        })
    }

    /// Moves a meeting to a folder. A name that matches an existing folder in another case uses the existing name,
    /// so "clients" and "Clients" are one folder.
    pub fn set_folder(&self, id: &str, folder: Option<&str>, origin: Origin) -> Result<()> {
        let folder = folder.map(str::trim).filter(|f| !f.is_empty());
        let folder = match folder {
            Some(name) => Some(self.existing_folder(name)?.unwrap_or_else(|| name.to_string())),
            None => None,
        };
        let old = self.meeting(id)?.folder;
        if old == folder {
            return Ok(());
        }
        self.atomic(|| {
            self.conn.execute("UPDATE meetings SET folder = ?2 WHERE id = ?1", params![id, folder])?;
            self.record(&Self::new_batch(), origin, Change::meeting(id, "folder", old.as_deref(), folder.as_deref()))?;
            self.reindex_kind(id, "title")
        })
    }

    /// The folder that has this name in any case. The comparison covers all letters, not only ASCII.
    fn existing_folder(&self, name: &str) -> Result<Option<String>> {
        let wanted = name.to_lowercase();
        let mut stmt = self.conn.prepare("SELECT DISTINCT folder FROM meetings WHERE folder IS NOT NULL")?;
        let folders: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(folders.into_iter().find(|f| f.to_lowercase() == wanted))
    }

    /// The meetings in a folder, in the trash too, so a restored meeting keeps the new name.
    fn folder_members(&self, folder: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT id FROM meetings WHERE folder = ?1")?;
        let rows = stmt.query_map([folder], |r| r.get(0))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Renames a folder. A new name that is another folder merges the two folders. Returns the changed meetings.
    pub fn rename_folder(&self, folder: &str, name: &str) -> Result<Vec<String>> {
        let name = name.trim();
        if name.is_empty() {
            bail!("the folder name is empty");
        }
        let ids = self.folder_members(folder)?;
        // The rename can change only the case of the name, so the existing name is not the target.
        let target = match self.existing_folder(name)? {
            Some(existing) if existing != folder => existing,
            _ => name.to_string(),
        };
        self.atomic(|| {
            for id in &ids {
                self.conn.execute("UPDATE meetings SET folder = ?2 WHERE id = ?1", params![id, target])?;
                self.record(&Self::new_batch(), Origin::User, Change::meeting(id, "folder", Some(folder), Some(&target)))?;
                self.reindex_kind(id, "title")?;
            }
            Ok(())
        })?;
        Ok(ids)
    }

    /// Removes a folder. Its meetings stay, without a folder. Returns the changed meetings.
    pub fn remove_folder(&self, folder: &str) -> Result<Vec<String>> {
        let ids = self.folder_members(folder)?;
        self.atomic(|| ids.iter().try_for_each(|id| self.set_folder(id, None, Origin::User)))?;
        Ok(ids)
    }

    pub fn set_archived(&self, id: &str, archived: bool) -> Result<()> {
        self.conn.execute("UPDATE meetings SET archived = ?2 WHERE id = ?1", params![id, archived as i64])?;
        Ok(())
    }

    pub fn tags(&self, id: &str) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT tag FROM tags WHERE meeting_id = ?1 ORDER BY tag")?;
        let rows = stmt.query_map([id], |r| r.get(0))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn set_tags(&self, id: &str, tags: &[String], origin: Origin) -> Result<()> {
        let old = serde_json::to_string(&self.tags(id)?)?;
        let mut clean: Vec<String> = tags
            .iter()
            .map(|t| t.trim().trim_start_matches('#').to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        clean.sort();
        clean.dedup();
        self.atomic(|| {
            self.conn.execute("DELETE FROM tags WHERE meeting_id = ?1", [id])?;
            for tag in &clean {
                self.conn.execute("INSERT INTO tags (meeting_id, tag) VALUES (?1, ?2)", params![id, tag])?;
            }
            let new = serde_json::to_string(&clean)?;
            self.record(&Self::new_batch(), origin, Change::meeting(id, "tags", Some(&old), Some(&new)))?;
            self.reindex_kind(id, "title")
        })
    }

    pub fn folders(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT folder FROM meetings WHERE folder IS NOT NULL AND deleted_at IS NULL ORDER BY folder",
        )?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    // MARK: Notes

    pub fn notes(&self, id: &str) -> Result<String> {
        Ok(self
            .conn
            .query_row("SELECT content FROM notes WHERE meeting_id = ?1", [id], |r| r.get(0))
            .optional()?
            .unwrap_or_default())
    }

    /// Saves notes. The app autosaves often, so user saves do not create revisions.
    /// MCP saves create a revision that the user can undo.
    pub fn set_notes(&self, id: &str, content: &str, origin: Origin) -> Result<()> {
        let old = self.notes(id)?;
        self.atomic(|| {
            self.conn.execute(
                "INSERT INTO notes (meeting_id, content, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(meeting_id) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
                params![id, content, now_ms()],
            )?;
            if origin == Origin::Mcp {
                self.record(&Self::new_batch(), origin, Change::whole(id, "notes", Some(&old), Some(content)))?;
            }
            self.reindex_kind(id, "notes")
        })
    }

    // MARK: Summaries

    /// The summary version in use. A local model writes a version, and MCP clients can add one.
    pub fn summary(&self, id: &str) -> Result<Option<Summary>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, content, written_by, created_at, current FROM summary_versions WHERE meeting_id = ?1 AND current = 1",
                [id],
                summary_from_row,
            )
            .optional()?)
    }

    /// All summary versions of a meeting, newest first.
    pub fn summary_versions(&self, id: &str) -> Result<Vec<Summary>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, content, written_by, created_at, current FROM summary_versions WHERE meeting_id = ?1 ORDER BY created_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([id], summary_from_row)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn has_summary(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS (SELECT 1 FROM summary_versions WHERE meeting_id = ?1)", [id], |r| r.get(0))?)
    }

    /// Adds a summary version and puts it in use. The earlier versions stay.
    /// `written_by` names the local model, or `MCP_AUTHOR` for a change through MCP.
    /// MCP changes create a revision that the user can undo.
    pub fn set_summary(&self, id: &str, content: &str, written_by: &str, origin: Origin) -> Result<()> {
        let old = self.summary(id)?;
        self.atomic(|| {
            self.conn.execute(
                "INSERT INTO summary_versions (meeting_id, content, written_by, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, content, written_by, now_ms()],
            )?;
            self.use_version(id, Some(self.conn.last_insert_rowid()))?;
            if origin == Origin::Mcp {
                let old = old.map(|s| serde_json::to_string(&s)).transpose()?;
                self.record(&Self::new_batch(), origin, Change::whole(id, "summary", old.as_deref(), Some(content)))?;
            }
            self.reindex_kind(id, "summary")
        })
    }

    /// Puts a summary version of the meeting in use.
    pub fn use_summary_version(&self, id: &str, version_id: i64) -> Result<()> {
        self.atomic(|| {
            self.summary_version(id, version_id)?;
            self.use_version(id, Some(version_id))?;
            self.reindex_kind(id, "summary")
        })
    }

    /// Deletes one summary version of the meeting. When it is in use, the newest other version goes in use.
    pub fn delete_summary_version(&self, id: &str, version_id: i64) -> Result<()> {
        self.atomic(|| {
            let version = self.summary_version(id, version_id)?;
            self.conn.execute("DELETE FROM summary_versions WHERE id = ?1", [version_id])?;
            if version.current {
                self.use_version(id, self.newest_summary_version(id)?)?;
            }
            self.reindex_kind(id, "summary")
        })
    }

    fn summary_version(&self, id: &str, version_id: i64) -> Result<Summary> {
        self.conn
            .query_row(
                "SELECT id, content, written_by, created_at, current FROM summary_versions WHERE meeting_id = ?1 AND id = ?2",
                params![id, version_id],
                summary_from_row,
            )
            .optional()?
            .ok_or_else(|| anyhow!("summary version not found: {version_id}"))
    }

    fn newest_summary_version(&self, id: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id FROM summary_versions WHERE meeting_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                [id],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Marks one version as the version in use, or none.
    fn use_version(&self, id: &str, version_id: Option<i64>) -> Result<()> {
        self.conn.execute("UPDATE summary_versions SET current = 0 WHERE meeting_id = ?1 AND current = 1", [id])?;
        if let Some(version_id) = version_id {
            self.conn.execute("UPDATE summary_versions SET current = 1 WHERE id = ?1", [version_id])?;
        }
        Ok(())
    }

    // MARK: Participants and speaker events

    pub fn upsert_participants(&self, id: &str, participants: &[Participant]) -> Result<()> {
        self.atomic(|| {
            for p in participants {
                self.conn.execute(
                    "INSERT INTO participants (meeting_id, participant_id, name, is_self) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(meeting_id, participant_id) DO UPDATE SET name = excluded.name, is_self = excluded.is_self",
                    params![id, p.participant_id, p.name, p.is_self as i64],
                )?;
            }
            Ok(())
        })
    }

    pub fn participants(&self, id: &str) -> Result<Vec<Participant>> {
        let mut stmt = self
            .conn
            .prepare("SELECT participant_id, name, is_self FROM participants WHERE meeting_id = ?1 ORDER BY name")?;
        let rows = stmt.query_map([id], |r| {
            Ok(Participant {
                participant_id: r.get(0)?,
                name: r.get(1)?,
                is_self: r.get::<_, i64>(2)? != 0,
            })
        })?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn add_speaker_event(&self, id: &str, t_ms: i64, speaking: &[String]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO speaker_events (meeting_id, t_ms, speaking) VALUES (?1, ?2, ?3)",
            params![id, t_ms, serde_json::to_string(speaking)?],
        )?;
        Ok(())
    }

    pub fn speaker_events(&self, id: &str) -> Result<Vec<(i64, Vec<String>)>> {
        self.speaker_events_between(id, i64::MIN, i64::MAX)
    }

    /// The speaker events of a meeting from `from_ms` to `to_ms`, both included.
    pub fn speaker_events_between(&self, id: &str, from_ms: i64, to_ms: i64) -> Result<Vec<(i64, Vec<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT t_ms, speaking FROM speaker_events WHERE meeting_id = ?1 AND t_ms BETWEEN ?2 AND ?3 ORDER BY t_ms",
        )?;
        let rows = stmt.query_map(params![id, from_ms, to_ms], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut events = Vec::new();
        for row in rows {
            let (t, speaking) = row?;
            events.push((t, serde_json::from_str(&speaking).unwrap_or_default()));
        }
        Ok(events)
    }

    // MARK: Chat messages

    /// Adds the chat messages of a call. A message that the meeting has already gets the new text and sender,
    /// and keeps its first time. Returns the messages that are new or changed.
    pub fn add_chat_messages(&self, id: &str, messages: &[NewChatMessage]) -> Result<Vec<ChatMessage>> {
        self.atomic(|| {
            let mut changed = Vec::new();
            for m in messages {
                let count = self.conn.execute(
                    "INSERT INTO chat_messages (meeting_id, message_id, t_ms, sender, is_self, text) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(meeting_id, message_id) DO UPDATE SET text = excluded.text, sender = excluded.sender, is_self = excluded.is_self
                     WHERE text != excluded.text OR sender != excluded.sender OR is_self != excluded.is_self",
                    params![id, m.message_id, m.t_ms, m.sender, m.is_self as i64, m.text],
                )?;
                if count > 0 {
                    changed.push(m.message_id.clone());
                }
            }
            if changed.is_empty() {
                return Ok(Vec::new());
            }
            self.reindex_kind(id, "chat")?;
            Ok(self.chat_messages(id)?.into_iter().filter(|m| changed.contains(&m.message_id)).collect())
        })
    }

    /// The chat messages of a meeting, in the order of their time.
    pub fn chat_messages(&self, id: &str) -> Result<Vec<ChatMessage>> {
        let clock = self.meeting_clock(id)?;
        let mut stmt = self.conn.prepare(
            "SELECT message_id, sender, is_self, text, t_ms FROM chat_messages WHERE meeting_id = ?1 ORDER BY t_ms, rowid",
        )?;
        let rows = stmt.query_map([id], |r| {
            let t_ms: i64 = r.get(4)?;
            Ok(ChatMessage {
                message_id: r.get(0)?,
                sender: r.get(1)?,
                is_self: r.get::<_, i64>(2)? != 0,
                text: r.get(3)?,
                t_ms,
                start: clock.as_ref().map(|c| c.seconds(t_ms).max(0.0)).unwrap_or(0.0),
            })
        })?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    // MARK: Turns and speakers

    pub fn add_live_turn(
        &self,
        id: &str,
        track: &str,
        start: f64,
        end: f64,
        text: &str,
        live_name: Option<&str>,
    ) -> Result<Turn> {
        self.conn.execute(
            "INSERT INTO turns (meeting_id, track, start, end, text, provisional, live_name) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
            params![id, track, start, end, text, live_name],
        )?;
        let turn_id = self.conn.last_insert_rowid();
        self.turn(turn_id)
    }

    pub fn turn(&self, turn_id: i64) -> Result<Turn> {
        Ok(self.conn.query_row("SELECT * FROM turns WHERE id = ?1", [turn_id], turn_from_row)?)
    }

    pub fn turns(&self, id: &str) -> Result<Vec<Turn>> {
        let mut stmt = self.conn.prepare("SELECT * FROM turns WHERE meeting_id = ?1 ORDER BY start, id")?;
        let rows = stmt.query_map([id], turn_from_row)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn has_edits(&self, id: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM turns WHERE meeting_id = ?1 AND edited = 1",
            [id],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    /// True when the user or an MCP client set a speaker name, merged speakers, or moved a turn to another speaker.
    /// A new final pass replaces the speakers and the turns, so these changes do not stay.
    pub fn has_speaker_changes(&self, id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM speakers WHERE meeting_id = ?1 AND (name_source = 'user' OR merged_into IS NOT NULL))
                OR EXISTS (SELECT 1 FROM revisions r WHERE r.meeting_id = ?1 AND r.entity = 'turn' AND r.field = 'speaker_id'
                    AND r.undone = 0 AND EXISTS (SELECT 1 FROM turns t WHERE t.id = CAST(r.entity_id AS INTEGER)))",
            [id],
            |r| r.get(0),
        )?)
    }

    pub fn speakers(&self, id: &str) -> Result<Vec<Speaker>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM speakers WHERE meeting_id = ?1 AND merged_into IS NULL ORDER BY track, label")?;
        let rows = stmt.query_map([id], speaker_from_row)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// All speakers, including speakers merged into another speaker.
    pub fn all_speakers(&self, id: &str) -> Result<Vec<Speaker>> {
        let mut stmt = self.conn.prepare("SELECT * FROM speakers WHERE meeting_id = ?1 ORDER BY track, label")?;
        let rows = stmt.query_map([id], speaker_from_row)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn speaker(&self, speaker_id: &str) -> Result<Speaker> {
        self.conn
            .query_row("SELECT * FROM speakers WHERE id = ?1", [speaker_id], speaker_from_row)
            .optional()?
            .ok_or_else(|| anyhow!("speaker not found: {speaker_id}"))
    }

    /// Replaces live turns with the final pass result. It keeps each live name for comparison.
    pub fn replace_with_final(
        &mut self,
        id: &str,
        speakers: &[NewSpeaker],
        turns: &[NewTurn],
        duration: f64,
        language: Option<&str>,
    ) -> Result<()> {
        if self.has_edits(id)? {
            bail!("the transcript has edits. Processing again does not overwrite them.");
        }
        let live = self.turns(id)?;
        let audio_until = now_ms() + self.audio_retention_days()? * DAY_MS;
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM turns WHERE meeting_id = ?1", [id])?;
        tx.execute("DELETE FROM speakers WHERE meeting_id = ?1", [id])?;
        let mut ids = std::collections::HashMap::new();
        for s in speakers {
            let speaker_id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                "INSERT INTO speakers (id, meeting_id, label, track, name, name_source, suggestion, suggestion_score) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![speaker_id, id, s.label, s.track, s.name, s.name_source, s.suggestion, s.suggestion_score],
            )?;
            ids.insert(s.label.clone(), (speaker_id, s.name.clone()));
        }
        for t in turns {
            let (speaker_id, final_name) = ids
                .get(&t.speaker_label)
                .cloned()
                .ok_or_else(|| anyhow!("unknown speaker label {}", t.speaker_label))?;
            let live_name = live
                .iter()
                .filter(|l| l.track == t.track && l.start < t.end && l.end > t.start)
                .max_by(|a, b| {
                    let oa = a.end.min(t.end) - a.start.max(t.start);
                    let ob = b.end.min(t.end) - b.start.max(t.start);
                    oa.total_cmp(&ob)
                })
                .and_then(|l| l.live_name.clone());
            let changed = live_name.is_some() && live_name != final_name;
            tx.execute(
                "INSERT INTO turns (meeting_id, track, speaker_id, start, end, text, provisional, live_name, name_changed) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8)",
                params![id, t.track, speaker_id, t.start, t.end, t.text, live_name, changed as i64],
            )?;
        }
        let updated = tx.execute(
            "UPDATE meetings SET state = 'ready', error = NULL, audio_deleted = 0, duration = ?2, language = COALESCE(?3, language), audio_until = COALESCE(audio_until, ?4) WHERE id = ?1",
            params![id, duration, language, audio_until],
        )?;
        if updated == 0 {
            bail!("meeting not found: {id}");
        }
        tx.commit()?;
        self.reindex(id)
    }

    pub fn rename_speaker(&self, speaker_id: &str, name: Option<&str>, origin: Origin) -> Result<()> {
        let speaker = self.speaker(speaker_id)?;
        let name = name.map(str::trim).filter(|n| !n.is_empty());
        let source = name.map(|_| "user");
        let old = json!({"name": speaker.name, "name_source": speaker.name_source}).to_string();
        let new = json!({"name": name, "name_source": source}).to_string();
        self.atomic(|| {
            self.conn.execute(
                "UPDATE speakers SET name = ?2, name_source = ?3 WHERE id = ?1",
                params![speaker_id, name, source],
            )?;
            self.record(
                &Self::new_batch(),
                origin,
                Change { meeting_id: &speaker.meeting_id, entity: "speaker", entity_id: speaker_id, field: "name", old: Some(&old), new: Some(&new) },
            )?;
            self.reindex_kind(&speaker.meeting_id, "speakers")
        })
    }

    /// Moves all turns of `from` to `into` and hides `from`.
    pub fn merge_speakers(&self, from: &str, into: &str, origin: Origin) -> Result<()> {
        let a = self.speaker(from)?;
        let b = self.speaker(into)?;
        if a.meeting_id != b.meeting_id || from == into {
            bail!("the speakers must be different speakers of the same meeting");
        }
        if a.merged_into.is_some() {
            bail!("the speaker is merged into another speaker already");
        }
        if b.merged_into.is_some() {
            bail!("the target speaker is merged into another speaker");
        }
        let batch = Self::new_batch();
        self.atomic(|| {
            let mut stmt = self.conn.prepare("SELECT id FROM turns WHERE speaker_id = ?1")?;
            let turn_ids: Vec<i64> = stmt.query_map([from], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            for turn_id in turn_ids {
                self.conn.execute("UPDATE turns SET speaker_id = ?2 WHERE id = ?1", params![turn_id, into])?;
                let turn = turn_id.to_string();
                self.record(
                    &batch,
                    origin,
                    Change { meeting_id: &a.meeting_id, entity: "turn", entity_id: &turn, field: "speaker_id", old: Some(from), new: Some(into) },
                )?;
            }
            self.conn.execute("UPDATE speakers SET merged_into = ?2 WHERE id = ?1", params![from, into])?;
            self.record(
                &batch,
                origin,
                Change { meeting_id: &a.meeting_id, entity: "speaker", entity_id: from, field: "merged_into", old: None, new: Some(into) },
            )?;
            self.reindex_kind(&a.meeting_id, "speakers")
        })
    }

    /// Assigns one turn to another speaker, or to a new speaker when `speaker_id` is None.
    pub fn reassign_turn(&self, turn_id: i64, speaker_id: Option<&str>, origin: Origin) -> Result<String> {
        let turn = self.turn(turn_id)?;
        self.atomic(|| {
            let target = match speaker_id {
                Some(s) => {
                    let speaker = self.speaker(s)?;
                    if speaker.meeting_id != turn.meeting_id {
                        bail!("the speaker belongs to another meeting");
                    }
                    if speaker.merged_into.is_some() {
                        bail!("the speaker is merged into another speaker");
                    }
                    s.to_string()
                }
                None => {
                    let count: i64 = self.conn.query_row(
                        "SELECT COUNT(*) FROM speakers WHERE meeting_id = ?1",
                        [&turn.meeting_id],
                        |r| r.get(0),
                    )?;
                    let new_id = uuid::Uuid::new_v4().to_string();
                    self.conn.execute(
                        "INSERT INTO speakers (id, meeting_id, label, track) VALUES (?1, ?2, ?3, ?4)",
                        params![new_id, turn.meeting_id, format!("Speaker {}", count + 1), turn.track],
                    )?;
                    new_id
                }
            };
            self.conn.execute("UPDATE turns SET speaker_id = ?2 WHERE id = ?1", params![turn_id, target])?;
            let entity_id = turn_id.to_string();
            self.record(
                &Self::new_batch(),
                origin,
                Change {
                    meeting_id: &turn.meeting_id,
                    entity: "turn",
                    entity_id: &entity_id,
                    field: "speaker_id",
                    old: turn.speaker_id.as_deref(),
                    new: Some(&target),
                },
            )?;
            self.reindex(&turn.meeting_id)?;
            Ok(target)
        })
    }

    pub fn edit_turn_text(&self, turn_id: i64, text: &str, origin: Origin) -> Result<()> {
        let turn = self.turn(turn_id)?;
        if turn.provisional {
            bail!("you can edit the transcript after processing");
        }
        let entity_id = turn_id.to_string();
        self.atomic(|| {
            self.conn.execute("UPDATE turns SET text = ?2, edited = 1 WHERE id = ?1", params![turn_id, text])?;
            self.record(
                &Self::new_batch(),
                origin,
                Change { meeting_id: &turn.meeting_id, entity: "turn", entity_id: &entity_id, field: "text", old: Some(&turn.text), new: Some(text) },
            )?;
            self.reindex_kind(&turn.meeting_id, "transcript")
        })
    }

    // MARK: Revisions

    pub fn revisions(&self, origin: Option<Origin>, limit: i64) -> Result<Vec<Revision>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM revisions WHERE (?1 IS NULL OR origin = ?1) ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![origin.map(Origin::as_str), limit], revision_from_row)?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    /// Restores the old values of every change in the batch of `revision_id`.
    /// It refuses when a value changed after the change, so it never overwrites later work.
    /// Returns the meetings that changed.
    pub fn undo(&self, revision_id: i64) -> Result<Vec<String>> {
        self.atomic(|| {
            let batch: String = self
                .conn
                .query_row("SELECT batch FROM revisions WHERE id = ?1", [revision_id], |r| r.get(0))
                .optional()?
                .ok_or_else(|| anyhow!("change not found: {revision_id}"))?;
            let mut stmt = self
                .conn
                .prepare("SELECT * FROM revisions WHERE batch = ?1 AND undone = 0 ORDER BY id DESC")?;
            let rows: Vec<Revision> = stmt.query_map([&batch], revision_from_row)?.collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            let mut meetings = std::collections::BTreeSet::new();
            for revision in rows {
                self.undo_one(&revision)?;
                self.conn.execute("UPDATE revisions SET undone = 1 WHERE id = ?1", [revision.id])?;
                meetings.insert(revision.meeting_id);
            }
            meetings.iter().try_for_each(|meeting_id| self.reindex(meeting_id))?;
            Ok(meetings.into_iter().collect())
        })
    }

    /// Restores the old value of one change, when the current value is still the value that the change wrote.
    fn undo_one(&self, revision: &Revision) -> Result<()> {
        let Revision { id: revision_id, entity, entity_id, field, old_value: old, new_value: new, .. } = revision;
        let changed = |what: &str| anyhow!("Tinta cannot undo this change, because {what} changed after it.");
        match (entity.as_str(), field.as_str()) {
            ("meeting", column @ ("title" | "folder" | "audio_until" | "deleted_at" | "audio_trashed_at")) => {
                let current: Option<String> = self
                    .conn
                    .query_row(&format!("SELECT CAST({column} AS TEXT) FROM meetings WHERE id = ?1"), [entity_id], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| anyhow!("meeting not found: {entity_id}"))?;
                if current != *new {
                    return Err(changed(match column {
                        "title" => "the title",
                        "folder" => "the folder",
                        "audio_until" => "the audio period",
                        _ => "the trash",
                    }));
                }
                self.conn.execute(&format!("UPDATE meetings SET {column} = ?2 WHERE id = ?1"), params![entity_id, old])?;
            }
            ("meeting", "tags") => {
                if Some(serde_json::to_string(&self.tags(entity_id)?)?) != *new {
                    return Err(changed("the tags"));
                }
                let tags: Vec<String> = serde_json::from_str(old.as_deref().unwrap_or("[]"))?;
                self.conn.execute("DELETE FROM tags WHERE meeting_id = ?1", [entity_id])?;
                for tag in tags {
                    self.conn.execute("INSERT INTO tags (meeting_id, tag) VALUES (?1, ?2)", params![entity_id, tag])?;
                }
            }
            ("summary", "content") => {
                // The undo deletes the version of the MCP client, and puts the version before it in use again.
                let current = self.summary(entity_id)?.filter(|s| Some(&s.content) == new.as_ref());
                let Some(current) = current else { return Err(changed("the summary")) };
                self.conn.execute("DELETE FROM summary_versions WHERE id = ?1", [current.id])?;
                let before = match old.as_deref().map(serde_json::from_str::<Summary>).transpose()? {
                    Some(s) => self
                        .conn
                        .query_row(
                            "SELECT id FROM summary_versions WHERE meeting_id = ?1 AND content = ?2 ORDER BY created_at DESC, id DESC LIMIT 1",
                            params![entity_id, s.content],
                            |r| r.get(0),
                        )
                        .optional()?,
                    None => None,
                };
                let before = match before {
                    Some(version_id) => Some(version_id),
                    None => self.newest_summary_version(entity_id)?,
                };
                self.use_version(entity_id, before)?;
            }
            ("notes", "content") => {
                if Some(self.notes(entity_id)?) != *new {
                    return Err(changed("the notes"));
                }
                self.conn.execute(
                    "UPDATE notes SET content = ?2, updated_at = ?3 WHERE meeting_id = ?1",
                    params![entity_id, old.as_deref().unwrap_or_default(), now_ms()],
                )?;
            }
            ("speaker", "name") => {
                let speaker = self.speaker(entity_id).map_err(|_| changed("the speaker"))?;
                let written: Value = serde_json::from_str(new.as_deref().unwrap_or("{}"))?;
                if json!({"name": speaker.name, "name_source": speaker.name_source}) != written {
                    return Err(changed("the speaker name"));
                }
                let value: Value = serde_json::from_str(old.as_deref().unwrap_or("{}"))?;
                self.conn.execute(
                    "UPDATE speakers SET name = ?2, name_source = ?3 WHERE id = ?1",
                    params![entity_id, value["name"].as_str(), value["name_source"].as_str()],
                )?;
            }
            ("speaker", "merged_into") => {
                let speaker = self.speaker(entity_id).map_err(|_| changed("the speaker"))?;
                if speaker.merged_into != *new {
                    return Err(changed("the speaker"));
                }
                self.conn.execute("UPDATE speakers SET merged_into = NULL WHERE id = ?1", [entity_id])?;
            }
            ("turn", "speaker_id") => {
                let turn = self.turn(entity_id.parse()?).map_err(|_| changed("the transcript"))?;
                if turn.speaker_id != *new {
                    return Err(changed("the speaker of a turn"));
                }
                self.conn.execute("UPDATE turns SET speaker_id = ?2 WHERE id = ?1", params![turn.id, old])?;
            }
            ("turn", "text") => {
                let turn = self.turn(entity_id.parse()?).map_err(|_| changed("the transcript"))?;
                if Some(&turn.text) != new.as_ref() {
                    return Err(changed("the text of the turn"));
                }
                // The turn stays edited only when another text change of it is still in effect.
                self.conn.execute(
                    "UPDATE turns SET text = ?2, edited = EXISTS (
                        SELECT 1 FROM revisions WHERE entity = 'turn' AND field = 'text' AND entity_id = ?3 AND undone = 0 AND id <> ?4)
                     WHERE id = ?1",
                    params![turn.id, old.as_deref().unwrap_or_default(), entity_id, revision_id],
                )?;
            }
            _ => bail!("cannot undo {entity}.{field}"),
        }
        Ok(())
    }

    // MARK: Deletion, trash, and retention

    /// Permanent deletion: the caller removes the files. The database rows go at once.
    pub fn delete_meeting_now(&self, id: &str) -> Result<()> {
        self.atomic(|| {
            for table in ["notes", "summary_versions", "tags", "speakers", "turns", "participants", "speaker_events", "chat_messages", "recordings", "revisions"] {
                self.conn.execute(&format!("DELETE FROM {table} WHERE meeting_id = ?1"), [id])?;
            }
            self.conn.execute("DELETE FROM search WHERE meeting_id = ?1", [id])?;
            self.conn.execute("DELETE FROM meetings WHERE id = ?1", [id])?;
            Ok(())
        })
    }

    /// Deletes a new meeting that has no input: no recording, no notes, no tags, and no transcript.
    /// A new meeting in an open folder gets that folder from the app, so a folder is not input here.
    /// Returns false, and changes nothing, when the meeting has input.
    pub fn discard_draft(&self, id: &str) -> Result<bool> {
        self.atomic(|| {
            let meeting = self.meeting(id)?;
            let empty = meeting.state == "draft"
                && meeting.started_at.is_none()
                && meeting.deleted_at.is_none()
                && meeting.tags.is_empty()
                && self.notes(id)?.trim().is_empty()
                && self.turns(id)?.is_empty();
            if empty {
                self.delete_meeting_now(id)?;
            }
            Ok(empty)
        })
    }

    /// The meeting goes to the trash for `TRASH_DAYS`.
    pub fn trash_meeting(&self, id: &str, origin: Origin) -> Result<()> {
        self.meeting(id)?;
        let now = now_ms();
        self.atomic(|| {
            self.conn.execute("UPDATE meetings SET deleted_at = ?2 WHERE id = ?1", params![id, now])?;
            self.record(&Self::new_batch(), origin, Change::meeting(id, "deleted_at", None, Some(&now.to_string())))?;
            self.conn.execute("DELETE FROM search WHERE meeting_id = ?1", [id])?;
            Ok(())
        })
    }

    pub fn trash_audio(&self, id: &str, origin: Origin) -> Result<()> {
        let meeting = self.meeting(id)?;
        if meeting.audio_deleted {
            bail!("the meeting has no audio");
        }
        let now = now_ms();
        self.atomic(|| {
            self.conn.execute("UPDATE meetings SET audio_trashed_at = ?2 WHERE id = ?1", params![id, now])?;
            self.record(&Self::new_batch(), origin, Change::meeting(id, "audio_trashed_at", None, Some(&now.to_string())))
        })
    }

    pub fn restore(&self, id: &str) -> Result<()> {
        self.atomic(|| {
            self.conn.execute(
                "UPDATE meetings SET deleted_at = NULL, audio_trashed_at = NULL WHERE id = ?1",
                [id],
            )?;
            self.reindex(id)
        })
    }

    pub fn mark_audio_deleted(&self, id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE meetings SET audio_deleted = 1, audio_until = NULL, audio_trashed_at = NULL WHERE id = ?1",
            [id],
        )?;
        Ok(())
    }

    /// Sets the audio deadline to `days` after the final pass, at most `MAX_AUDIO_RETENTION_DAYS`.
    pub fn set_audio_retention(&self, id: &str, days: i64, origin: Origin) -> Result<i64> {
        let meeting = self.meeting(id)?;
        if meeting.audio_deleted {
            bail!("the meeting has no audio");
        }
        if !(0..=MAX_AUDIO_RETENTION_DAYS).contains(&days) {
            bail!("the retention period must be between 0 and {MAX_AUDIO_RETENTION_DAYS} days");
        }
        let base = meeting.ended_at.unwrap_or(meeting.created_at);
        let until = base + days * DAY_MS;
        let old = meeting.audio_until.map(|v| v.to_string());
        let new = until.to_string();
        self.atomic(|| {
            self.conn.execute("UPDATE meetings SET audio_until = ?2 WHERE id = ?1", params![id, until])?;
            self.record(&Self::new_batch(), origin, Change::meeting(id, "audio_until", old.as_deref(), Some(&new)))
        })?;
        Ok(until)
    }

    /// Meetings whose audio must go now: expired audio, audio in the trash for 7 days, and meetings without
    /// a deadline that ended before the default period. A failed meeting has no deadline, so it keeps its audio
    /// for a new final pass during the default period.
    /// A draft has no audio yet, and an import writes the audio of a draft, so the default period does not apply to drafts.
    pub fn expired_audio(&self, now: i64) -> Result<Vec<String>> {
        let default_days = self.audio_retention_days()?;
        let mut stmt = self.conn.prepare(
            "SELECT id FROM meetings WHERE audio_deleted = 0 AND state NOT IN ('recording', 'processing') AND (
                (audio_until IS NOT NULL AND audio_until <= ?1)
                OR (audio_trashed_at IS NOT NULL AND audio_trashed_at <= ?2)
                OR (audio_until IS NULL AND state <> 'draft' AND COALESCE(ended_at, created_at) <= ?3))",
        )?;
        let rows = stmt.query_map(
            params![now, now - TRASH_DAYS * DAY_MS, now - default_days * DAY_MS],
            |r| r.get(0),
        )?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    pub fn expired_trash(&self, now: i64) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM meetings WHERE deleted_at IS NOT NULL AND deleted_at <= ?1")?;
        let rows = stmt.query_map([now - TRASH_DAYS * DAY_MS], |r| r.get(0))?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    // MARK: Access log

    pub fn log_access(&self, session: &str, tool: &str, meeting_ids: &[String], result: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO access_log (ts, session, tool, meeting_ids, result) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![now_ms(), session, tool, serde_json::to_string(meeting_ids)?, result],
        )?;
        Ok(())
    }

    pub fn access_log(&self, limit: i64) -> Result<Vec<AccessEntry>> {
        let mut stmt = self.conn.prepare("SELECT * FROM access_log ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit], |r| {
            Ok(AccessEntry {
                id: r.get("id")?,
                ts: r.get("ts")?,
                session: r.get("session")?,
                tool: r.get("tool")?,
                meeting_ids: serde_json::from_str(&r.get::<_, String>("meeting_ids")?).unwrap_or_default(),
                result: r.get("result")?,
            })
        })?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }

    // MARK: Search

    /// Rebuilds the search entries of one meeting: title and tags, notes, summary, speaker names, and transcript.
    pub fn reindex(&self, id: &str) -> Result<()> {
        SEARCH_KINDS.iter().try_for_each(|kind| self.reindex_kind(id, kind))
    }

    /// Rebuilds one kind of search entry of a meeting. A meeting in the trash has no search entries.
    fn reindex_kind(&self, id: &str, kind: &str) -> Result<()> {
        self.conn.execute("DELETE FROM search WHERE meeting_id = ?1 AND kind = ?2", params![id, kind])?;
        let Some((title, folder, deleted_at)) = self
            .conn
            .query_row("SELECT title, folder, deleted_at FROM meetings WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<i64>>(2)?))
            })
            .optional()?
        else {
            return Ok(());
        };
        if deleted_at.is_some() {
            return Ok(());
        }
        let body = match kind {
            "title" => Some(format!("{} {} {}", title, folder.unwrap_or_default(), self.tags(id)?.join(" "))),
            "notes" => Some(self.notes(id)?),
            "summary" => self.summary(id)?.map(|s| s.content),
            "speakers" => Some(self.speakers(id)?.into_iter().filter_map(|s| s.name).collect::<Vec<_>>().join(" ")),
            "transcript" => Some(self.turns(id)?.into_iter().map(|t| t.text).collect::<Vec<_>>().join("\n")),
            "chat" => Some(self.chat_messages(id)?.into_iter().map(|m| m.text).collect::<Vec<_>>().join("\n")),
            other => bail!("unknown search kind {other}"),
        };
        if let Some(body) = body {
            self.conn.execute("INSERT INTO search (meeting_id, kind, body) VALUES (?1, ?2, ?3)", params![id, kind, body])?;
        }
        Ok(())
    }

    pub fn search(&self, query: &str, limit: i64) -> Result<Vec<SearchHit>> {
        // The index splits text at every character that is not a letter or a digit, so the query does the same.
        let terms: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{t}\"*"))
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT s.meeting_id, m.title, s.kind, snippet(search, 2, '[', ']', ' … ', 12)
             FROM search s JOIN meetings m ON m.id = s.meeting_id
             WHERE search MATCH ?1 AND m.deleted_at IS NULL ORDER BY rank LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![terms.join(" "), limit], |r| {
            Ok(SearchHit { meeting_id: r.get(0)?, title: r.get(1)?, kind: r.get(2)?, snippet: r.get(3)? })
        })?;
        rows.map(|r| r.map_err(Into::into)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Keys;

    #[test]
    fn tags_and_folders_are_clean_and_searchable() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let a = db.create_meeting("Audit kickoff", None).unwrap();
        let b = db.create_meeting("Weekly sync", None).unwrap();
        db.set_tags(&a.id, &["Audit".into(), " #audit ".into(), "Q3".into(), "".into()], Origin::User).unwrap();
        assert_eq!(db.tags(&a.id).unwrap(), vec!["audit", "q3"]);
        db.set_folder(&a.id, Some("  Clients "), Origin::User).unwrap();
        db.set_folder(&b.id, Some("   "), Origin::User).unwrap();
        assert_eq!(db.meeting(&a.id).unwrap().folder.as_deref(), Some("Clients"));
        assert_eq!(db.meeting(&b.id).unwrap().folder, None);
        assert_eq!(db.folders().unwrap(), vec!["Clients"]);
        let listed = db.meetings(false).unwrap();
        assert_eq!(listed.iter().find(|m| m.id == a.id).unwrap().tags, vec!["audit", "q3"]);
        assert!(db.search("q3", 10).unwrap().iter().any(|h| h.meeting_id == a.id));
        db.trash_meeting(&a.id, Origin::User).unwrap();
        assert!(db.folders().unwrap().is_empty());
        db.restore(&a.id).unwrap();
        assert!(db.search("clients", 10).unwrap().iter().any(|h| h.meeting_id == a.id));
        db.set_folder(&b.id, Some("clients"), Origin::User).unwrap();
        assert_eq!(db.meeting(&b.id).unwrap().folder.as_deref(), Some("Clients"));
        assert_eq!(db.rename_folder("Clients", "Customers").unwrap().len(), 2);
        assert_eq!(db.folders().unwrap(), vec!["Customers"]);
        db.set_folder(&a.id, Some("Partners"), Origin::User).unwrap();
        db.rename_folder("Partners", "customers").unwrap();
        assert_eq!(db.folders().unwrap(), vec!["Customers"]);
        db.rename_folder("Customers", "customers").unwrap();
        assert_eq!(db.folders().unwrap(), vec!["customers"]);
        assert_eq!(db.remove_folder("customers").unwrap().len(), 2);
        assert!(db.folders().unwrap().is_empty());
        assert_eq!(db.meetings(false).unwrap().len(), 2);
    }

    #[test]
    fn a_resumed_meeting_continues_its_clock() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Sync", None).unwrap();
        assert!(db.mark_resumed(&m.id, 5_000_000, 600.0).is_err());
        db.mark_started(&m.id, 1_000_000, None).unwrap();
        db.set_state(&m.id, "ready", None).unwrap();
        db.mark_resumed(&m.id, 5_000_000, 600.0).unwrap();
        let meeting = db.meeting(&m.id).unwrap();
        assert_eq!((meeting.state.as_str(), meeting.started_at, meeting.ended_at), ("recording", Some(1_000_000), None));
        let clock = db.meeting_clock(&m.id).unwrap().unwrap();
        assert_eq!(clock.seconds(1_060_000), 60.0);
        assert_eq!(clock.seconds(5_030_000), 630.0);
        let chat = NewChatMessage { message_id: "c".into(), sender: "Ana".into(), is_self: false, text: "Back".into(), t_ms: 5_010_000 };
        db.add_chat_messages(&m.id, &[chat]).unwrap();
        assert_eq!(db.chat_messages(&m.id).unwrap()[0].start, 610.0);
    }

    #[test]
    fn chat_messages_keep_their_first_time_and_are_searchable() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Sync", Some("com.google.Chrome")).unwrap();
        db.mark_started(&m.id, 1_000_000, Some("abc-defg-hij")).unwrap();
        let message = |id: &str, text: &str, t_ms: i64| NewChatMessage {
            message_id: id.into(),
            sender: "Alice".into(),
            is_self: false,
            text: text.into(),
            t_ms,
        };
        let added = db.add_chat_messages(&m.id, &[message("m1", "Link to the dashboard", 1_065_000), message("m2", "Thanks", 990_000)]).unwrap();
        assert_eq!(added.len(), 2);
        // The same message again changes nothing. A new text keeps the first time.
        assert!(db.add_chat_messages(&m.id, &[message("m1", "Link to the dashboard", 1_070_000)]).unwrap().is_empty());
        let changed = db.add_chat_messages(&m.id, &[message("m1", "Link to the new dashboard", 1_070_000)]).unwrap();
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].t_ms, 1_065_000);
        let all = db.chat_messages(&m.id).unwrap();
        assert_eq!(all.iter().map(|c| c.message_id.as_str()).collect::<Vec<_>>(), vec!["m2", "m1"]);
        assert_eq!(all[0].start, 0.0);
        assert_eq!(all[1].start, 65.0);
        assert!(db.search("dashboard", 10).unwrap().iter().any(|h| h.meeting_id == m.id && h.kind == "chat"));
        db.delete_meeting_now(&m.id).unwrap();
        assert!(db.chat_messages(&m.id).unwrap().is_empty());
    }

    #[test]
    fn a_calendar_event_keeps_one_meeting_until_the_trash() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let first = db.meeting_for_event("ev1@100", "Standup").unwrap();
        assert_eq!(first.title, "Standup");
        assert_eq!(db.meeting_for_event("ev1@100", "Renamed").unwrap().id, first.id);
        assert_eq!(db.event_meetings().unwrap().get("ev1@100"), Some(&first.id));
        db.trash_meeting(&first.id, Origin::User).unwrap();
        assert!(db.event_meetings().unwrap().is_empty());
        let second = db.meeting_for_event("ev1@100", "Standup").unwrap();
        assert_ne!(second.id, first.id);
        db.restore(&first.id).unwrap();
        assert_eq!(db.event_meetings().unwrap().get("ev1@100"), Some(&second.id));
    }

    #[test]
    fn user_deletion_goes_to_trash_and_expires() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly sync", None).unwrap();
        db.trash_meeting(&m.id, Origin::User).unwrap();
        assert!(db.meetings(true).unwrap().is_empty());
        assert_eq!(db.trash().unwrap().len(), 1);
        let now = now_ms();
        assert!(db.expired_trash(now).unwrap().is_empty());
        assert_eq!(db.expired_trash(now + TRASH_DAYS * DAY_MS).unwrap(), vec![m.id.clone()]);
        db.restore(&m.id).unwrap();
        assert_eq!(db.meetings(true).unwrap().len(), 1);
    }

    #[test]
    fn retention_keeps_the_audio_of_unfinished_meetings_and_of_new_failed_meetings() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let old = now_ms() - (DEFAULT_AUDIO_RETENTION_DAYS + 1) * DAY_MS;
        let mut ids = Vec::new();
        for state in ["ready", "failed", "processing", "recording"] {
            let m = db.create_meeting(state, None).unwrap();
            db.conn
                .execute("UPDATE meetings SET state = ?2, created_at = ?3 WHERE id = ?1", params![m.id, state, old])
                .unwrap();
            ids.push(m.id);
        }
        // A meeting that failed today keeps its audio for the default period, also when it is an old draft.
        let recent = db.create_meeting("failed today", None).unwrap();
        db.conn
            .execute(
                "UPDATE meetings SET state = 'failed', created_at = ?2, ended_at = ?3 WHERE id = ?1",
                params![recent.id, old, now_ms()],
            )
            .unwrap();
        let mut expired = db.expired_audio(now_ms()).unwrap();
        expired.sort();
        let mut expected = vec![ids[0].clone(), ids[1].clone()];
        expected.sort();
        assert_eq!(expired, expected);
        let later = now_ms() + DEFAULT_AUDIO_RETENTION_DAYS * DAY_MS;
        assert!(db.expired_audio(later).unwrap().contains(&recent.id));
    }

    #[test]
    fn mark_stopped_keeps_the_end_time() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly sync", None).unwrap();
        db.mark_stopped(&m.id).unwrap();
        db.conn.execute("UPDATE meetings SET ended_at = 1000 WHERE id = ?1", [&m.id]).unwrap();
        db.mark_stopped(&m.id).unwrap();
        let meeting = db.meeting(&m.id).unwrap();
        assert_eq!((meeting.state.as_str(), meeting.ended_at), ("processing", Some(1000)));
    }

    #[test]
    fn merge_refuses_a_merged_target() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly sync", None).unwrap();
        for id in ["a", "b", "c"] {
            db.conn
                .execute(
                    "INSERT INTO speakers (id, meeting_id, label, track) VALUES (?1, ?2, ?1, 'remote')",
                    params![id, m.id],
                )
                .unwrap();
        }
        db.merge_speakers("a", "b", Origin::User).unwrap();
        assert!(db.merge_speakers("a", "c", Origin::User).is_err());
        assert!(db.merge_speakers("c", "a", Origin::User).is_err());
        assert!(db.speaker("c").unwrap().merged_into.is_none());
        db.merge_speakers("c", "b", Origin::User).unwrap();
    }

    fn final_pass(db: &mut Db, id: &str, text: &str) {
        let speaker = NewSpeaker {
            label: "S1".into(),
            track: "remote".into(),
            name: None,
            name_source: None,
            suggestion: None,
            suggestion_score: None,
        };
        let turn = NewTurn { track: "remote".into(), speaker_label: "S1".into(), start: 0.0, end: 2.0, text: text.into() };
        db.replace_with_final(id, &[speaker], &[turn], 2.0, None).unwrap();
    }

    #[test]
    fn a_draft_that_records_later_follows_the_audio_retention() {
        let mut db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Notes first", None).unwrap();
        let old = now_ms() - (DEFAULT_AUDIO_RETENTION_DAYS + 1) * DAY_MS;
        db.conn.execute("UPDATE meetings SET created_at = ?2 WHERE id = ?1", params![m.id, old]).unwrap();
        assert!(db.expired_audio(now_ms()).unwrap().is_empty());
        // A library from an earlier version can have a draft with this mark.
        db.mark_audio_deleted(&m.id).unwrap();
        db.mark_started(&m.id, now_ms(), None).unwrap();
        assert!(!db.meeting(&m.id).unwrap().audio_deleted);
        db.mark_stopped(&m.id).unwrap();
        final_pass(&mut db, &m.id, "hello");
        let meeting = db.meeting(&m.id).unwrap();
        assert!(!meeting.audio_deleted);
        let until = meeting.audio_until.unwrap();
        assert!(db.expired_audio(until - 1).unwrap().is_empty());
        assert_eq!(db.expired_audio(until).unwrap(), vec![m.id.clone()]);
    }

    #[test]
    fn only_a_draft_without_input_is_discarded() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let empty = db.create_meeting("Meeting 1", None).unwrap();
        assert!(db.discard_draft(&empty.id).unwrap());
        assert!(db.meeting(&empty.id).is_err());
        assert!(db.mark_started(&empty.id, now_ms(), None).is_err());

        let noted = db.create_meeting("Meeting 2", None).unwrap();
        db.set_notes(&noted.id, "agenda", Origin::User).unwrap();
        let tagged = db.create_meeting("Meeting 3", None).unwrap();
        db.set_tags(&tagged.id, &["q3".into()], Origin::User).unwrap();
        let filed = db.create_meeting("Meeting 4", None).unwrap();
        db.set_folder(&filed.id, Some("Clients"), Origin::User).unwrap();
        assert!(db.discard_draft(&filed.id).unwrap());
        let recorded = db.create_meeting("Meeting 5", None).unwrap();
        db.mark_started(&recorded.id, now_ms(), None).unwrap();
        for m in [&noted, &tagged, &recorded] {
            assert!(!db.discard_draft(&m.id).unwrap(), "{}", m.title);
            assert!(db.meeting(&m.id).is_ok());
        }
    }

    #[test]
    fn a_library_from_an_earlier_version_gets_its_audio_retention_back() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let wrong = db.create_meeting("Recorded in an old draft", None).unwrap();
        let imported = db.create_meeting("No audio", None).unwrap();
        db.conn.execute("UPDATE meetings SET audio_deleted = 1, audio_until = 1000 WHERE id = ?1", [&wrong.id]).unwrap();
        db.conn.execute("UPDATE meetings SET audio_deleted = 1 WHERE id = ?1", [&imported.id]).unwrap();
        db.migrate().unwrap();
        assert!(!db.meeting(&wrong.id).unwrap().audio_deleted);
        assert!(db.meeting(&imported.id).unwrap().audio_deleted);
    }

    #[test]
    fn undo_refuses_to_overwrite_later_changes() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.set_notes(&m.id, "A", Origin::User).unwrap();
        db.set_notes(&m.id, "B", Origin::Mcp).unwrap();
        db.set_notes(&m.id, "B and more", Origin::User).unwrap();
        let notes_change = db.revisions(Some(Origin::Mcp), 10).unwrap()[0].id;
        assert!(db.undo(notes_change).is_err());
        assert_eq!(db.notes(&m.id).unwrap(), "B and more");
        assert!(!db.revisions(Some(Origin::Mcp), 10).unwrap()[0].undone);

        db.set_title(&m.id, "T1", Origin::Mcp).unwrap();
        db.set_title(&m.id, "T2", Origin::Mcp).unwrap();
        let changes = db.revisions(Some(Origin::Mcp), 10).unwrap();
        let (newer, older) = (changes[0].id, changes[1].id);
        assert!(db.undo(older).is_err());
        db.undo(newer).unwrap();
        db.undo(older).unwrap();
        assert_eq!(db.meeting(&m.id).unwrap().title, "Weekly");
        assert!(db.undo(i64::MAX).is_err());
    }

    #[test]
    fn summary_versions_stay_until_the_user_deletes_them() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.set_summary(&m.id, "first", "model", Origin::User).unwrap();
        db.set_summary(&m.id, "second", "model", Origin::User).unwrap();
        db.set_summary(&m.id, "third", MCP_AUTHOR, Origin::Mcp).unwrap();
        let versions = db.summary_versions(&m.id).unwrap();
        assert_eq!(versions.iter().map(|v| v.content.as_str()).collect::<Vec<_>>(), vec!["third", "second", "first"]);
        assert_eq!(versions.iter().filter(|v| v.current).count(), 1);
        assert_eq!(db.summary(&m.id).unwrap().unwrap().content, "third");

        let first = versions[2].id;
        db.use_summary_version(&m.id, first).unwrap();
        assert_eq!(db.summary(&m.id).unwrap().unwrap().content, "first");
        assert!(db.search("first", 10).unwrap().iter().any(|h| h.meeting_id == m.id && h.kind == "summary"));
        assert!(db.search("third", 10).unwrap().is_empty());

        // A deleted version in use gives its place to the newest other version.
        db.delete_summary_version(&m.id, first).unwrap();
        assert_eq!(db.summary(&m.id).unwrap().unwrap().content, "third");
        db.delete_summary_version(&m.id, versions[1].id).unwrap();
        assert_eq!(db.summary_versions(&m.id).unwrap().len(), 1);
        let other = db.create_meeting("Other", None).unwrap();
        assert!(db.delete_summary_version(&other.id, versions[0].id).is_err());
        db.delete_summary_version(&m.id, versions[0].id).unwrap();
        assert!(db.summary(&m.id).unwrap().is_none());
        assert!(!db.has_summary(&m.id).unwrap());
    }

    #[test]
    fn the_undo_of_an_mcp_summary_puts_the_earlier_version_in_use() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.set_summary(&m.id, "local", "model", Origin::User).unwrap();
        db.set_summary(&m.id, "again", "model", Origin::User).unwrap();
        let local = db.summary_versions(&m.id).unwrap()[1].id;
        db.use_summary_version(&m.id, local).unwrap();
        db.set_summary(&m.id, "client", MCP_AUTHOR, Origin::Mcp).unwrap();
        db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).unwrap();
        let versions = db.summary_versions(&m.id).unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(db.summary(&m.id).unwrap().unwrap().id, local);
    }

    #[test]
    fn the_summary_of_an_old_library_becomes_the_version_in_use() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        let replaced = serde_json::json!({"content": "local", "written_by": "model", "updated_at": 10}).to_string();
        db.conn
            .execute_batch(&format!(
                "CREATE TABLE summaries (meeting_id TEXT PRIMARY KEY, content TEXT NOT NULL, model TEXT NOT NULL, created_at INTEGER NOT NULL);
                 INSERT INTO summaries VALUES ('{id}', 'client', 'MCP client', 20);
                 INSERT INTO revisions (batch, meeting_id, entity, entity_id, field, origin, old_value, new_value, ts)
                 VALUES ('b', '{id}', 'summary', '{id}', 'content', 'mcp', '{replaced}', 'client', 20);",
                id = m.id
            ))
            .unwrap();
        db.migrate().unwrap();
        let versions = db.summary_versions(&m.id).unwrap();
        assert_eq!(versions.iter().map(|v| (v.content.as_str(), v.current)).collect::<Vec<_>>(), vec![("client", true), ("local", false)]);
        // The undo of the old MCP change still works.
        db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).unwrap();
        assert_eq!(db.summary(&m.id).unwrap().unwrap().content, "local");
        db.migrate().unwrap();
    }

    #[test]
    fn undo_restores_a_summary_and_the_trash() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.set_summary(&m.id, "local", "model", Origin::User).unwrap();
        db.set_summary(&m.id, "client", MCP_AUTHOR, Origin::Mcp).unwrap();
        db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).unwrap();
        let summary = db.summary(&m.id).unwrap().unwrap();
        assert_eq!((summary.content.as_str(), summary.written_by.as_str()), ("local", "model"));

        db.set_summary(&m.id, "client", MCP_AUTHOR, Origin::Mcp).unwrap();
        let client = db.summary(&m.id).unwrap().unwrap();
        db.delete_summary_version(&m.id, client.id).unwrap();
        assert!(db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).is_err());

        db.trash_meeting(&m.id, Origin::Mcp).unwrap();
        db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).unwrap();
        assert_eq!(db.meeting(&m.id).unwrap().deleted_at, None);
        assert!(db.search("weekly", 10).unwrap().iter().any(|h| h.meeting_id == m.id));
    }

    #[test]
    fn undo_of_a_text_edit_permits_a_new_final_pass() {
        let mut db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        final_pass(&mut db, &m.id, "helo");
        let turn = db.turns(&m.id).unwrap()[0].id;
        db.edit_turn_text(turn, "hello", Origin::Mcp).unwrap();
        assert!(db.has_edits(&m.id).unwrap());
        db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).unwrap();
        assert_eq!(db.turn(turn).unwrap().text, "helo");
        assert!(!db.has_edits(&m.id).unwrap());
        final_pass(&mut db, &m.id, "hello again");

        // An earlier edit of the user keeps the turn edited.
        let turn = db.turns(&m.id).unwrap()[0].id;
        db.edit_turn_text(turn, "user text", Origin::User).unwrap();
        db.edit_turn_text(turn, "client text", Origin::Mcp).unwrap();
        db.undo(db.revisions(Some(Origin::Mcp), 1).unwrap()[0].id).unwrap();
        assert_eq!(db.turn(turn).unwrap().text, "user text");
        assert!(db.has_edits(&m.id).unwrap());
    }

    #[test]
    fn speaker_changes_are_found_until_a_new_final_pass() {
        let mut db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        final_pass(&mut db, &m.id, "hello");
        assert!(!db.has_speaker_changes(&m.id).unwrap());
        let speaker = db.speakers(&m.id).unwrap()[0].id.clone();
        db.rename_speaker(&speaker, Some("Bo Chen"), Origin::User).unwrap();
        assert!(db.has_speaker_changes(&m.id).unwrap());
        db.rename_speaker(&speaker, None, Origin::User).unwrap();
        assert!(!db.has_speaker_changes(&m.id).unwrap());
        let turn = db.turns(&m.id).unwrap()[0].id;
        db.reassign_turn(turn, None, Origin::User).unwrap();
        assert!(db.has_speaker_changes(&m.id).unwrap());
        final_pass(&mut db, &m.id, "hello");
        assert!(!db.has_speaker_changes(&m.id).unwrap());
    }

    #[test]
    fn search_finds_words_with_punctuation() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.set_notes(&m.id, "We don't send the e-mail to O'Brien at pepe@example.com before the Q3-review.", Origin::User)
            .unwrap();
        for query in ["don't", "e-mail", "Q3-review", "O'Brien", "pepe@example.com", "\"e-mail\" (obrien", "revi"] {
            let found = db.search(query, 10).unwrap().iter().any(|h| h.meeting_id == m.id);
            assert_eq!(found, query != "\"e-mail\" (obrien", "{query}");
        }
        assert!(db.search("' - @", 10).unwrap().is_empty());
    }

    #[test]
    fn the_live_transcript_of_a_failed_meeting_is_searchable() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.mark_started(&m.id, now_ms(), None).unwrap();
        db.add_live_turn(&m.id, "remote", 0.0, 1.0, "quarterly budget", None).unwrap();
        db.mark_stopped(&m.id).unwrap();
        db.set_state(&m.id, "failed", Some("error")).unwrap();
        assert!(db.search("budget", 10).unwrap().iter().any(|h| h.meeting_id == m.id));
    }

    #[test]
    fn folder_names_match_in_any_case_of_any_letter() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let a = db.create_meeting("A", None).unwrap();
        let b = db.create_meeting("B", None).unwrap();
        db.set_folder(&a.id, Some("Ámbito"), Origin::User).unwrap();
        db.set_folder(&b.id, Some("ámbito"), Origin::User).unwrap();
        assert_eq!(db.folders().unwrap(), vec!["Ámbito"]);
    }

    #[test]
    fn a_failed_change_leaves_no_part_of_it() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        let m = db.create_meeting("Weekly", None).unwrap();
        db.conn.execute_batch("DROP TABLE revisions;").unwrap();
        assert!(db.set_title(&m.id, "Changed", Origin::User).is_err());
        assert_eq!(db.meeting(&m.id).unwrap().title, "Weekly");
    }

    #[test]
    fn audio_retention_default_follows_the_setting() {
        let db = Db::open_in_memory(&Keys::for_tests()).unwrap();
        assert_eq!(db.audio_retention_days().unwrap(), DEFAULT_AUDIO_RETENTION_DAYS);
        db.set_audio_retention_days(14).unwrap();
        assert_eq!(db.audio_retention_days().unwrap(), 14);
        assert!(db.set_audio_retention_days(MAX_AUDIO_RETENTION_DAYS + 1).is_err());
        assert_eq!(db.audio_retention_days().unwrap(), 14);
    }
}
