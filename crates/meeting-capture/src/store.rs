//! Local SQLite store for meetings and their words (inv.append-only).
//!
//! Words are append-only: triggers abort every UPDATE and DELETE on `words`,
//! so a stored word can never be rewritten, whatever code path tries. Each
//! word gets a per-meeting sequence number at insert; `tail(after_seq)` is
//! how a live reader picks up only what is new.
//!
//! WAL mode lets a reader in another process (the MCP server while the CLI
//! records, or the reverse) see words as soon as they are committed.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// The local microphone.
    Me = 0,
    /// System output (everyone else on the call).
    Others = 1,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Me => "me",
            Channel::Others => "others",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "me" => Ok(Channel::Me),
            "others" => Ok(Channel::Others),
            other => bail!("unknown channel {other:?} in store"),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Meeting {
    pub id: String,
    pub title: String,
    pub language: String,
    /// running | finished | interrupted
    pub status: String,
    /// RFC 3339, local time with offset.
    pub started_at: String,
    pub ended_at: Option<String>,
    pub export_path: Option<String>,
    pub synced_at: Option<String>,
    /// Bumped on every write of the export; synced_at refers to this revision.
    #[serde(skip)]
    pub export_rev: i64,
    pub word_count: i64,
    /// Local LLM summary (B8), Markdown; None until one is made.
    pub summary: Option<String>,
    /// The call app whose microphone use started this meeting (B10); None
    /// for a meeting started by hand.
    pub auto_app: Option<String>,
    /// From the overlapping calendar event (B11).
    pub attendees: Vec<Attendee>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Attendee {
    pub name: String,
    pub email: Option<String>,
}

/// How a meeting begins: by hand, or by the watcher for a call app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Origin {
    pub auto_app: Option<String>,
    pub attendees: Vec<Attendee>,
}

/// A word as emitted by ASR, before it has a sequence number.
#[derive(Debug, Clone, PartialEq)]
pub struct NewWord {
    pub channel: Channel,
    pub text: String,
    /// Seconds from meeting start, in the channel's audio timeline.
    pub audio_start: f64,
    pub audio_end: f64,
    /// Seconds from meeting start (wall clock) when the word was emitted.
    pub emitted_at: f64,
    /// This piece continues the previous piece of the same channel (ASR
    /// emits sub-word pieces as soon as they are final; see `assemble`).
    pub joins_prev: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Word {
    pub seq: i64,
    pub channel: Channel,
    pub text: String,
    pub audio_start: f64,
    pub audio_end: f64,
    pub emitted_at: f64,
    pub joins_prev: bool,
}

/// Join sub-word pieces into whole words, per channel, keeping sequence
/// order of each word's first piece. A joined word keeps the seq of its last
/// piece, so `tail(after_seq)` from that seq never repeats it.
pub fn assemble(pieces: &[Word]) -> Vec<Word> {
    let mut out: Vec<Word> = Vec::with_capacity(pieces.len());
    let mut last: [Option<usize>; 2] = [None, None];
    for p in pieces {
        let ch = p.channel as usize;
        match (p.joins_prev, last[ch]) {
            (true, Some(i)) => {
                let w = &mut out[i];
                w.text.push_str(&p.text);
                w.audio_end = p.audio_end;
                w.emitted_at = p.emitted_at;
                w.seq = p.seq;
            }
            _ => {
                // A continuation whose head is outside this batch keeps
                // joins_prev = true, so a tail reader knows to append it.
                last[ch] = Some(out.len());
                out.push(p.clone());
            }
        }
    }
    out
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meetings (
    id          TEXT PRIMARY KEY,
    title       TEXT NOT NULL,
    language    TEXT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('running', 'finished', 'interrupted')),
    started_at  TEXT NOT NULL,
    ended_at    TEXT,
    export_path TEXT,
    synced_at   TEXT
);
CREATE TABLE IF NOT EXISTS words (
    meeting_id  TEXT NOT NULL REFERENCES meetings(id),
    seq         INTEGER NOT NULL,
    channel     TEXT NOT NULL CHECK (channel IN ('me', 'others')),
    text        TEXT NOT NULL,
    audio_start REAL NOT NULL,
    audio_end   REAL NOT NULL,
    emitted_at  REAL NOT NULL,
    joins_prev  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (meeting_id, seq)
);
-- B8. A row with text NULL is a lease: a summary is being made, and the
-- export must not be uploaded before lease_until (unix seconds) passes.
CREATE TABLE IF NOT EXISTS summaries (
    meeting_id  TEXT PRIMARY KEY REFERENCES meetings(id),
    text        TEXT,
    model       TEXT,
    lease_until INTEGER,
    updated_at  TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS words_no_update BEFORE UPDATE ON words
BEGIN SELECT RAISE(ABORT, 'words are append-only'); END;
"#;

/// B13: words go only with their whole meeting once it is marked cancelled.
/// Recreated on every open, so stores made before cancel get the new rule.
/// One immediate transaction: another process never sees the table without
/// a delete trigger between the DROP and the CREATE.
const DELETE_TRIGGER: &str = r#"
BEGIN IMMEDIATE;
DROP TRIGGER IF EXISTS words_no_delete;
CREATE TRIGGER words_no_delete BEFORE DELETE ON words
WHEN COALESCE((SELECT cancelled FROM meetings WHERE id = OLD.meeting_id), 0) = 0
BEGIN SELECT RAISE(ABORT, 'words are append-only'); END;
COMMIT;
"#;

pub struct Store {
    conn: Mutex<Connection>,
}

/// Whether a process with this pid exists (signal 0 checks without sending).
fn process_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: kill with signal 0 performs only the existence and permission check.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create store directory {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open meeting store {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        // Added after the first release: the process that records the meeting,
        // the revision of the export that synced_at refers to, and (B10-B13)
        // the triggering call app, the attendees and the cancel mark.
        for (col, decl) in [
            ("owner_pid", "owner_pid INTEGER"),
            ("export_rev", "export_rev INTEGER NOT NULL DEFAULT 0"),
            ("auto_app", "auto_app TEXT"),
            ("attendees", "attendees TEXT"),
            ("cancelled", "cancelled INTEGER NOT NULL DEFAULT 0"),
        ] {
            let exists: bool = conn
                .prepare("SELECT 1 FROM pragma_table_info('meetings') WHERE name = ?1")?
                .exists([col])?;
            if !exists {
                conn.execute_batch(&format!("ALTER TABLE meetings ADD COLUMN {decl}"))?;
            }
        }
        conn.execute_batch(DELETE_TRIGGER)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn create_meeting(&self, title: &str, language: &str) -> Result<Meeting> {
        self.create_meeting_with(title, language, &Origin::default())
    }

    pub fn create_meeting_with(&self, title: &str, language: &str, origin: &Origin) -> Result<Meeting> {
        let id = uuid::Uuid::new_v4().to_string();
        let started_at = now_rfc3339();
        let attendees = if origin.attendees.is_empty() { None } else { Some(serde_json::to_string(&origin.attendees)?) };
        self.conn().execute(
            "INSERT INTO meetings (id, title, language, status, started_at, owner_pid, auto_app, attendees)
             VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6, ?7)",
            params![id, title, language, started_at, std::process::id(), origin.auto_app, attendees],
        )?;
        self.get(&id)?.context("meeting vanished right after insert")
    }

    /// B13: delete a cancelled meeting with its words and summary, in one
    /// transaction, so no reader ever sees a half-deleted meeting.
    pub fn delete_cancelled(&self, id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if tx.execute("UPDATE meetings SET cancelled = 1 WHERE id = ?1", [id])? == 0 {
            bail!("unknown meeting {id}");
        }
        tx.execute("DELETE FROM words WHERE meeting_id = ?1", [id])?;
        tx.execute("DELETE FROM summaries WHERE meeting_id = ?1", [id])?;
        tx.execute("DELETE FROM meetings WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Remove a meeting that never got going (capture failed at start). Only a
    /// meeting with no words can go: words are append-only and never deleted.
    pub fn discard_empty(&self, id: &str) -> Result<()> {
        let conn = self.conn();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM words WHERE meeting_id = ?1", [id], |r| r.get(0))?;
        if n > 0 {
            bail!("meeting {id} has {n} words and cannot be discarded");
        }
        conn.execute("DELETE FROM meetings WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Append words in emission order; returns their sequence numbers.
    pub fn append_words(&self, meeting_id: &str, words: &[NewWord]) -> Result<Vec<i64>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut next: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM words WHERE meeting_id = ?1",
            [meeting_id],
            |r| r.get(0),
        )?;
        let mut seqs = Vec::with_capacity(words.len());
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO words (meeting_id, seq, channel, text, audio_start, audio_end, emitted_at, joins_prev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for w in words {
                next += 1;
                stmt.execute(params![
                    meeting_id,
                    next,
                    w.channel.as_str(),
                    w.text,
                    w.audio_start,
                    w.audio_end,
                    w.emitted_at,
                    w.joins_prev
                ])?;
                seqs.push(next);
            }
        }
        tx.commit()?;
        Ok(seqs)
    }

    /// End a meeting this process records. An `interrupted` mark from another
    /// process (one that wrongly took this one for dead) is overridden.
    pub fn finish(&self, id: &str, status: &str) -> Result<()> {
        let n = self.conn().execute(
            "UPDATE meetings SET status = ?2, ended_at = ?3
             WHERE id = ?1 AND (status = 'running' OR (status = 'interrupted' AND owner_pid = ?4))",
            params![id, status, now_rfc3339(), std::process::id()],
        )?;
        if n == 0 {
            bail!("meeting {id} is not running");
        }
        Ok(())
    }

    /// Meetings left `running` by a process that died: mark them interrupted.
    /// A meeting whose recording process is alive is left alone, since several
    /// processes (an MCP host, the CLI, the gateway) open the same store.
    pub fn close_stale(&self) -> Result<usize> {
        let conn = self.conn();
        let running: Vec<(String, Option<i64>)> = conn
            .prepare("SELECT id, owner_pid FROM meetings WHERE status = 'running'")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut n = 0;
        for (id, pid) in running {
            if pid.is_some_and(process_alive) {
                continue;
            }
            n += conn.execute(
                "UPDATE meetings SET status = 'interrupted', ended_at = ?2 WHERE id = ?1 AND status = 'running'",
                params![id, now_rfc3339()],
            )?;
        }
        Ok(n)
    }

    /// Whether a meeting is recorded right now by a live process, this one or
    /// another (B10: the watcher starts nothing while one runs).
    pub fn has_running(&self) -> Result<bool> {
        let pids: Vec<Option<i64>> = self
            .conn()
            .prepare("SELECT owner_pid FROM meetings WHERE status = 'running'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(pids.into_iter().any(|p| p.is_some_and(process_alive)))
    }

    /// Interrupted meetings with words but no export (their process died
    /// before stop), oldest first.
    pub fn unexported_interrupted(&self) -> Result<Vec<Meeting>> {
        let ids: Vec<(String, Option<i64>)> = self
            .conn()
            .prepare(
                "SELECT m.id, m.owner_pid FROM meetings m WHERE m.status = 'interrupted' AND m.export_path IS NULL
                 AND EXISTS (SELECT 1 FROM words w WHERE w.meeting_id = m.id) ORDER BY m.started_at",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        // A live owner still records the meeting and will export it at stop.
        let mut out = Vec::new();
        for (id, pid) in ids {
            if !pid.is_some_and(process_alive) {
                out.extend(self.get(&id)?);
            }
        }
        Ok(out)
    }

    const MEETING_COLS: &'static str = "m.id, m.title, m.language, m.status, m.started_at, m.ended_at, m.export_path, m.synced_at, m.export_rev,
         (SELECT COUNT(*) FROM words w WHERE w.meeting_id = m.id),
         (SELECT s.text FROM summaries s WHERE s.meeting_id = m.id), m.auto_app, m.attendees";

    fn row_meeting(r: &rusqlite::Row<'_>) -> rusqlite::Result<Meeting> {
        let attendees: Option<String> = r.get(12)?;
        Ok(Meeting {
            id: r.get(0)?,
            title: r.get(1)?,
            language: r.get(2)?,
            status: r.get(3)?,
            started_at: r.get(4)?,
            ended_at: r.get(5)?,
            export_path: r.get(6)?,
            synced_at: r.get(7)?,
            export_rev: r.get(8)?,
            word_count: r.get(9)?,
            summary: r.get(10)?,
            auto_app: r.get(11)?,
            attendees: attendees.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Meeting>> {
        let sql = format!("SELECT {} FROM meetings m WHERE m.id = ?1", Self::MEETING_COLS);
        Ok(self.conn().query_row(&sql, [id], Self::row_meeting).optional()?)
    }

    /// Newest first.
    pub fn list(&self, limit: usize) -> Result<Vec<Meeting>> {
        let sql = format!(
            "SELECT {} FROM meetings m ORDER BY m.started_at DESC, m.rowid DESC LIMIT ?1",
            Self::MEETING_COLS
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([limit as i64], Self::row_meeting)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn query_words(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Word>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(p, |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, f64>(5)?,
                r.get::<_, bool>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, ch, text, audio_start, audio_end, emitted_at, joins_prev) = row?;
            out.push(Word { seq, channel: Channel::parse(&ch)?, text, audio_start, audio_end, emitted_at, joins_prev });
        }
        Ok(out)
    }

    /// Words in sequence order, paged.
    pub fn words(&self, meeting_id: &str, offset: usize, limit: usize) -> Result<Vec<Word>> {
        self.query_words(
            "SELECT seq, channel, text, audio_start, audio_end, emitted_at, joins_prev FROM words
             WHERE meeting_id = ?1 ORDER BY seq LIMIT ?2 OFFSET ?3",
            params![meeting_id, limit as i64, offset as i64],
        )
    }

    /// Words with seq greater than `after_seq`, at most `limit`.
    pub fn tail(&self, meeting_id: &str, after_seq: i64, limit: usize) -> Result<Vec<Word>> {
        self.query_words(
            "SELECT seq, channel, text, audio_start, audio_end, emitted_at, joins_prev FROM words
             WHERE meeting_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
            params![meeting_id, after_seq, limit as i64],
        )
    }

    pub fn set_export_path(&self, id: &str, path: &Path) -> Result<()> {
        self.conn().execute(
            "UPDATE meetings SET export_path = ?2, export_rev = export_rev + 1, synced_at = NULL WHERE id = ?1",
            params![id, path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// The export file was rewritten (a summary was added or remade): it is a
    /// new revision and must be uploaded again. Call after the file is written.
    pub fn export_changed(&self, id: &str) -> Result<()> {
        self.conn().execute("UPDATE meetings SET export_rev = export_rev + 1, synced_at = NULL WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Record that revision `rev` of the export is on Drive. Returns false if
    /// the export changed while it was uploaded; it then stays pending.
    /// formal/meetings/MeetingLifecycle.tla (SyncRev) shows why: without the
    /// revision, an upload that read the old file marks the new one synced.
    pub fn mark_synced(&self, id: &str, rev: i64) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE meetings SET synced_at = ?2 WHERE id = ?1 AND export_rev = ?3",
            params![id, now_rfc3339(), rev],
        )?;
        Ok(n == 1)
    }

    /// Hold the upload of a meeting's export while its summary is made. The
    /// lease expires on its own, so a process that dies cannot hold it forever.
    pub fn lease_summary(&self, id: &str, secs: i64) -> Result<()> {
        self.conn().execute(
            "INSERT INTO summaries (meeting_id, text, model, lease_until, updated_at) VALUES (?1, NULL, NULL, ?2, ?3)
             ON CONFLICT(meeting_id) DO UPDATE SET lease_until = ?2, updated_at = ?3",
            params![id, unix_now() + secs, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Drop the lease without a summary (the LLM failed); a stored summary stays.
    pub fn release_summary(&self, id: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM summaries WHERE meeting_id = ?1 AND text IS NULL", [id])?;
        conn.execute("UPDATE summaries SET lease_until = NULL WHERE meeting_id = ?1", [id])?;
        Ok(())
    }

    pub fn set_summary(&self, id: &str, text: &str, model: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO summaries (meeting_id, text, model, lease_until, updated_at) VALUES (?1, ?2, ?3, NULL, ?4)
             ON CONFLICT(meeting_id) DO UPDATE SET text = ?2, model = ?3, lease_until = NULL, updated_at = ?4",
            params![id, text, model, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Exported but not yet uploaded, oldest first; exports whose summary is
    /// still being made wait for it.
    pub fn pending_sync(&self) -> Result<Vec<Meeting>> {
        let sql = format!(
            "SELECT {} FROM meetings m WHERE m.export_path IS NOT NULL AND m.synced_at IS NULL
             AND NOT EXISTS (SELECT 1 FROM summaries s WHERE s.meeting_id = m.id
                             AND s.text IS NULL AND s.lease_until > ?1)
             ORDER BY m.started_at",
            Self::MEETING_COLS
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([unix_now()], Self::row_meeting)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(ch: Channel, text: &str, t: f64) -> NewWord {
        NewWord { channel: ch, text: text.into(), audio_start: t, audio_end: t + 0.3, emitted_at: t + 0.5, joins_prev: false }
    }

    #[test]
    fn stored_words_cannot_be_updated_or_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("m.db")).unwrap();
        let m = s.create_meeting("t", "ru").unwrap();
        s.append_words(&m.id, &[w(Channel::Me, "привет", 0.0)]).unwrap();
        let conn = s.conn();
        let upd = conn.execute("UPDATE words SET text = 'x'", []);
        assert!(upd.unwrap_err().to_string().contains("append-only"));
        let del = conn.execute("DELETE FROM words", []);
        assert!(del.unwrap_err().to_string().contains("append-only"));
    }

    #[test]
    fn sequence_numbers_continue_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("m.db")).unwrap();
        let m = s.create_meeting("t", "en").unwrap();
        assert_eq!(s.append_words(&m.id, &[w(Channel::Me, "a", 0.0), w(Channel::Others, "b", 0.1)]).unwrap(), vec![1, 2]);
        assert_eq!(s.append_words(&m.id, &[w(Channel::Me, "c", 0.2)]).unwrap(), vec![3]);
    }

    #[test]
    fn another_process_does_not_interrupt_a_live_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("m.db")).unwrap();
        let live = store.create_meeting("live", "ru").unwrap().id;
        store.append_words(&live, &[w(Channel::Me, "a", 0.0)]).unwrap();
        // A meeting whose recorder died: owner pid that no process has.
        let dead = store.create_meeting("dead", "ru").unwrap().id;
        store.append_words(&dead, &[w(Channel::Me, "b", 0.0)]).unwrap();
        store.conn().execute("UPDATE meetings SET owner_pid = 2147483646 WHERE id = ?1", [&dead]).unwrap();

        // A second process opening the store closes only the dead one.
        let other = Store::open(&dir.path().join("m.db")).unwrap();
        assert_eq!(other.close_stale().unwrap(), 1);
        assert_eq!(other.get(&live).unwrap().unwrap().status, "running");
        assert_eq!(other.get(&dead).unwrap().unwrap().status, "interrupted");
        let ids: Vec<_> = other.unexported_interrupted().unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![dead]);

        // An interrupted mark on our own meeting does not block its stop.
        store.conn().execute("UPDATE meetings SET status = 'interrupted' WHERE id = ?1", [&live]).unwrap();
        store.finish(&live, "finished").unwrap();
        assert_eq!(store.get(&live).unwrap().unwrap().status, "finished");
    }

    #[test]
    fn an_upload_of_an_older_revision_does_not_mark_the_export_synced() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("m.db")).unwrap();
        let id = s.create_meeting("m", "ru").unwrap().id;
        s.finish(&id, "finished").unwrap();
        s.set_export_path(&id, Path::new("/tmp/m.md")).unwrap();
        // A sync reads the export, then the summary rewrites it mid-upload.
        let read = s.pending_sync().unwrap().remove(0);
        s.export_changed(&id).unwrap();
        assert!(!s.mark_synced(&id, read.export_rev).unwrap());
        let again = s.pending_sync().unwrap();
        assert_eq!(again.len(), 1, "the rewritten export must stay pending");
        assert!(s.mark_synced(&id, again[0].export_rev).unwrap());
        assert!(s.pending_sync().unwrap().is_empty());
        // A synced export that is rewritten later is pending again.
        s.export_changed(&id).unwrap();
        assert_eq!(s.pending_sync().unwrap().len(), 1);
    }
}
