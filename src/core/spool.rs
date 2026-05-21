use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Mutex;
use tokio::task;
use uuid::Uuid;

use crate::core::envelope::Envelope;

const SCHEMA: &str = r##"
CREATE TABLE IF NOT EXISTS outbox (
    id          INTEGER PRIMARY KEY,
    event_id    TEXT UNIQUE NOT NULL,
    source      TEXT NOT NULL,
    seq         INTEGER NOT NULL,
    envelope    BLOB NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_outbox_source_seq ON outbox(source, seq);

CREATE TABLE IF NOT EXISTS delivery (
    event_id     TEXT NOT NULL,
    sink_id      TEXT NOT NULL,
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT,
    next_attempt_at INTEGER NOT NULL DEFAULT 0,
    delivered_at INTEGER,
    PRIMARY KEY (event_id, sink_id),
    FOREIGN KEY (event_id) REFERENCES outbox(event_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_delivery_pending
    ON delivery(sink_id, next_attempt_at)
    WHERE delivered_at IS NULL;

-- Timeseries: afk monitor state intervals (framework subsystem, not a source).
-- Never goes through outbox/delivery — just lives here so we don't open a
-- second DB. See docs/sources.md "framework 子系统：afk".
CREATE TABLE IF NOT EXISTS afk_interval (
    host        TEXT    NOT NULL,
    start_ms    INTEGER NOT NULL,
    end_ms      INTEGER NOT NULL,
    state       TEXT    NOT NULL,
    session_id  TEXT    NOT NULL,
    PRIMARY KEY (host, start_ms)
);
CREATE INDEX IF NOT EXISTS idx_afk_session ON afk_interval(session_id, start_ms);
CREATE INDEX IF NOT EXISTS idx_afk_time    ON afk_interval(end_ms);

-- VLM dispatcher cursor (one row per logical dispatcher, keyed by `name`).
-- Tracks the last outbox event id consumed by a closed window so restarts
-- can replay only the tail. See docs/vlm.md '### 重启恢复'.
CREATE TABLE IF NOT EXISTS vlm_cursor (
    name           TEXT PRIMARY KEY,
    last_event_id  TEXT NOT NULL,
    updated_at_ms  INTEGER NOT NULL
);
"##;

/// A pending delivery row materialized for the uploader.
#[derive(Debug, Clone)]
pub struct PendingRow {
    pub event_id: Uuid,
    pub envelope: Envelope,
    pub attempts: u32,
}

/// One row from `afk_interval`. `state` is `"active"` or `"afk"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfkIntervalRow {
    pub host: String,
    pub session_id: String,
    pub state: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Persistent local queue. Thin async wrapper around a single rusqlite
/// connection guarded by a tokio mutex; SQLite is fast enough for our write rate
/// and serializing keeps the code simple.
#[derive(Clone)]
pub struct Spool {
    inner: Arc<Mutex<Connection>>,
    db_path: PathBuf,
}

impl Spool {
    pub async fn open(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        let path = db_path.clone();
        let conn = task::spawn_blocking(move || -> Result<Connection> {
            let conn = Connection::open(&path)
                .with_context(|| format!("open spool db {}", path.display()))?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.pragma_update(None, "foreign_keys", "ON")?;
            conn.execute_batch(SCHEMA)?;
            Ok(conn)
        })
        .await??;

        Ok(Self {
            inner: Arc::new(Mutex::new(conn)),
            db_path,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Persist an envelope and register a pending-delivery row per sink. All in
    /// one transaction.
    pub async fn append(&self, env: &Envelope, sink_ids: &[String]) -> Result<()> {
        let envelope_bytes = serde_json::to_vec(env)?;
        let event_id = env.event_id.to_string();
        let source = env.source.clone();
        let seq = env.seq as i64;
        let created_at = env.occurred_at.timestamp_millis();
        let sinks: Vec<String> = sink_ids.to_vec();
        let conn = self.inner.clone();

        task::spawn_blocking(move || -> Result<()> {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO outbox (event_id, source, seq, envelope, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![event_id, source, seq, envelope_bytes, created_at],
            )?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO delivery (event_id, sink_id, attempts, next_attempt_at)
                     VALUES (?1, ?2, 0, 0)",
                )?;
                for sink in &sinks {
                    stmt.execute(params![event_id, sink])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    /// Highest `seq` ever written for `source`. Used to resume the counter on restart.
    pub async fn max_seq(&self, source: &str) -> Result<u64> {
        let conn = self.inner.clone();
        let source = source.to_string();
        task::spawn_blocking(move || -> Result<u64> {
            let conn = conn.blocking_lock();
            let v: Option<i64> = conn
                .query_row(
                    "SELECT MAX(seq) FROM outbox WHERE source = ?1",
                    params![source],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            Ok(v.unwrap_or(0) as u64)
        })
        .await?
    }

    /// Up to `limit` pending rows for `sink_id` whose retry window has elapsed.
    pub async fn pending(&self, sink_id: &str, limit: u32, now_ms: i64) -> Result<Vec<PendingRow>> {
        let conn = self.inner.clone();
        let sink_id = sink_id.to_string();
        task::spawn_blocking(move || -> Result<Vec<PendingRow>> {
            let conn = conn.blocking_lock();
            let mut stmt = conn.prepare(
                "SELECT o.event_id, o.envelope, d.attempts
                 FROM delivery d
                 JOIN outbox o ON o.event_id = d.event_id
                 WHERE d.sink_id = ?1
                   AND d.delivered_at IS NULL
                   AND d.next_attempt_at <= ?2
                 ORDER BY o.id ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![sink_id, now_ms, limit as i64], |r| {
                let event_id: String = r.get(0)?;
                let envelope: Vec<u8> = r.get(1)?;
                let attempts: i64 = r.get(2)?;
                Ok((event_id, envelope, attempts))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (event_id, env_bytes, attempts) = row?;
                let event_id = Uuid::parse_str(&event_id)
                    .map_err(|e| anyhow::anyhow!("bad event_id {event_id}: {e}"))?;
                let envelope: Envelope = serde_json::from_slice(&env_bytes)?;
                out.push(PendingRow {
                    event_id,
                    envelope,
                    attempts: attempts as u32,
                });
            }
            Ok(out)
        })
        .await?
    }

    pub async fn mark_delivered(&self, sink_id: &str, event_ids: &[Uuid], now_ms: i64) -> Result<()> {
        if event_ids.is_empty() {
            return Ok(());
        }
        let conn = self.inner.clone();
        let sink_id = sink_id.to_string();
        let ids: Vec<String> = event_ids.iter().map(|u| u.to_string()).collect();
        task::spawn_blocking(move || -> Result<()> {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "UPDATE delivery
                     SET delivered_at = ?1, last_error = NULL
                     WHERE sink_id = ?2 AND event_id = ?3",
                )?;
                for id in &ids {
                    stmt.execute(params![now_ms, sink_id, id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    pub async fn record_failure(
        &self,
        sink_id: &str,
        event_ids: &[Uuid],
        err: &str,
        next_attempt_at_ms: i64,
    ) -> Result<()> {
        if event_ids.is_empty() {
            return Ok(());
        }
        let conn = self.inner.clone();
        let sink_id = sink_id.to_string();
        let err = truncate(err, 4096);
        let ids: Vec<String> = event_ids.iter().map(|u| u.to_string()).collect();
        task::spawn_blocking(move || -> Result<()> {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "UPDATE delivery
                     SET attempts = attempts + 1,
                         last_error = ?1,
                         next_attempt_at = ?2
                     WHERE sink_id = ?3 AND event_id = ?4",
                )?;
                for id in &ids {
                    stmt.execute(params![err, next_attempt_at_ms, sink_id, id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }

    /// Event ids whose every delivery row is `delivered_at IS NOT NULL`.
    pub async fn fully_delivered(&self, limit: u32) -> Result<Vec<Uuid>> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<Vec<Uuid>> {
            let conn = conn.blocking_lock();
            let mut stmt = conn.prepare(
                "SELECT o.event_id FROM outbox o
                 WHERE NOT EXISTS (
                     SELECT 1 FROM delivery d
                     WHERE d.event_id = o.event_id AND d.delivered_at IS NULL
                 )
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |r| r.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                let s = row?;
                if let Ok(u) = Uuid::parse_str(&s) {
                    out.push(u);
                }
            }
            Ok(out)
        })
        .await?
    }

    /// Insert a freshly-opened afk_interval row. `end_ms` starts equal to
    /// `start_ms`; subsequent [`Self::afk_heartbeat`] calls push it forward
    /// while the state holds.
    pub async fn afk_open_interval(
        &self,
        host: &str,
        session_id: &str,
        state: &str,
        start_ms: i64,
    ) -> Result<()> {
        let conn = self.inner.clone();
        let host = host.to_string();
        let session_id = session_id.to_string();
        let state = state.to_string();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "INSERT INTO afk_interval (host, session_id, state, start_ms, end_ms)
                 VALUES (?1, ?2, ?3, ?4, ?4)",
                params![host, session_id, state, start_ms],
            )?;
            Ok(())
        })
        .await?
    }

    /// Push the open row's `end_ms` forward (heartbeat) or pin it at the flip
    /// instant (final beat before opening the next row). Identified by the
    /// `(host, session_id, start_ms)` triple — the open row's primary key.
    pub async fn afk_heartbeat(
        &self,
        host: &str,
        session_id: &str,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<()> {
        let conn = self.inner.clone();
        let host = host.to_string();
        let session_id = session_id.to_string();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "UPDATE afk_interval
                 SET end_ms = ?1
                 WHERE host = ?2 AND session_id = ?3 AND start_ms = ?4",
                params![end_ms, host, session_id, start_ms],
            )?;
            Ok(())
        })
        .await?
    }

    /// Rows whose `[start_ms, end_ms)` overlaps `[from_ms, to_ms)`. Pass
    /// `i64::MIN` / `i64::MAX` for an unbounded side.
    pub async fn afk_intervals_in_range(
        &self,
        from_ms: i64,
        to_ms: i64,
    ) -> Result<Vec<AfkIntervalRow>> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<Vec<AfkIntervalRow>> {
            let conn = conn.blocking_lock();
            let mut stmt = conn.prepare(
                "SELECT host, session_id, state, start_ms, end_ms
                 FROM afk_interval
                 WHERE start_ms < ?2 AND end_ms > ?1
                 ORDER BY start_ms ASC",
            )?;
            let rows = stmt.query_map(params![from_ms, to_ms], |r| {
                Ok(AfkIntervalRow {
                    host: r.get(0)?,
                    session_id: r.get(1)?,
                    state: r.get(2)?,
                    start_ms: r.get(3)?,
                    end_ms: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await?
    }

    // ── VLM dispatcher helpers ──────────────────────────────────────────
    //
    // See docs/vlm.md "## Tail 机制" / "### 重启恢复". The dispatcher uses
    // `vlm_cursor` as a "last fully-described event" marker; on restart we
    // replay outbox rows strictly after the cursor and skip any that were
    // already referenced by an emitted `vlm.window.described` envelope.

    /// Look up the dispatcher cursor (last event id consumed + when it was
    /// updated). Returns `None` if the cursor has never been written.
    pub async fn vlm_cursor_get(&self, name: &str) -> Result<Option<(String, i64)>> {
        let conn = self.inner.clone();
        let name = name.to_string();
        task::spawn_blocking(move || -> Result<Option<(String, i64)>> {
            let conn = conn.blocking_lock();
            let row = conn
                .query_row(
                    "SELECT last_event_id, updated_at_ms FROM vlm_cursor WHERE name = ?1",
                    params![name],
                    |r| {
                        let event_id: String = r.get(0)?;
                        let updated_at_ms: i64 = r.get(1)?;
                        Ok((event_id, updated_at_ms))
                    },
                )
                .optional()?;
            Ok(row)
        })
        .await?
    }

    /// Upsert the dispatcher cursor. Always overwrites — the dispatcher
    /// advances it monotonically (closed window's max event id) so we don't
    /// need conditional updates.
    pub async fn vlm_cursor_set(
        &self,
        name: &str,
        event_id: &str,
        updated_at_ms: i64,
    ) -> Result<()> {
        let conn = self.inner.clone();
        let name = name.to_string();
        let event_id = event_id.to_string();
        task::spawn_blocking(move || -> Result<()> {
            let conn = conn.blocking_lock();
            conn.execute(
                "INSERT INTO vlm_cursor (name, last_event_id, updated_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                    last_event_id = excluded.last_event_id,
                    updated_at_ms = excluded.updated_at_ms",
                params![name, event_id, updated_at_ms],
            )?;
            Ok(())
        })
        .await?
    }

    /// Outbox rows ordered by insertion (`id ASC`), starting strictly after
    /// the row whose `event_id == after`. When `after` is `None`, returns
    /// every row.
    ///
    /// Used by [`super::vlm`]'s recovery path: replay everything the
    /// dispatcher hasn't seen yet so a freshly-started process picks up
    /// where the previous one stopped.
    pub async fn outbox_after(&self, after: Option<&str>) -> Result<Vec<Envelope>> {
        let conn = self.inner.clone();
        let after = after.map(str::to_string);
        task::spawn_blocking(move || -> Result<Vec<Envelope>> {
            let conn = conn.blocking_lock();
            let cursor_id: Option<i64> = match after.as_deref() {
                Some(eid) => conn
                    .query_row(
                        "SELECT id FROM outbox WHERE event_id = ?1",
                        params![eid],
                        |r| r.get(0),
                    )
                    .optional()?,
                None => None,
            };
            let mut stmt = match cursor_id {
                Some(_) => conn.prepare(
                    "SELECT envelope FROM outbox WHERE id > ?1 ORDER BY id ASC",
                )?,
                None => conn.prepare("SELECT envelope FROM outbox ORDER BY id ASC")?,
            };
            let mapper = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Vec<u8>> { r.get(0) };
            let mut out = Vec::new();
            let rows = if let Some(cid) = cursor_id {
                stmt.query_map(params![cid], mapper)?.collect::<Vec<_>>()
            } else {
                stmt.query_map([], mapper)?.collect::<Vec<_>>()
            };
            for r in rows {
                let bytes = r?;
                let env: Envelope = serde_json::from_slice(&bytes)?;
                out.push(env);
            }
            Ok(out)
        })
        .await?
    }

    /// Union of `payload.ref_event_ids` across every persisted
    /// `vlm.window.described` envelope. Used to skip events that were
    /// already covered by a window on a previous run.
    pub async fn outbox_vlm_described_ref_ids(&self) -> Result<HashSet<String>> {
        let conn = self.inner.clone();
        task::spawn_blocking(move || -> Result<HashSet<String>> {
            let conn = conn.blocking_lock();
            let mut stmt = conn.prepare(
                "SELECT envelope FROM outbox
                 WHERE source = 'vlm' AND id IN (
                     SELECT id FROM outbox WHERE source = 'vlm'
                 )
                 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            let mut acc: HashSet<String> = HashSet::new();
            for r in rows {
                let bytes = r?;
                let env: Envelope = match serde_json::from_slice::<Envelope>(&bytes) {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if env.kind != "window.described" {
                    continue;
                }
                let Some(arr) = env.payload.get("ref_event_ids").and_then(|v| v.as_array())
                else {
                    continue;
                };
                for v in arr {
                    if let Some(s) = v.as_str() {
                        acc.insert(s.to_string());
                    }
                }
            }
            Ok(acc)
        })
        .await?
    }

    pub async fn delete_events(&self, event_ids: &[Uuid]) -> Result<()> {
        if event_ids.is_empty() {
            return Ok(());
        }
        let conn = self.inner.clone();
        let ids: Vec<String> = event_ids.iter().map(|u| u.to_string()).collect();
        task::spawn_blocking(move || -> Result<()> {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare("DELETE FROM outbox WHERE event_id = ?1")?;
                for id in &ids {
                    stmt.execute(params![id])?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut t = s[..max].to_string();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    fn dummy(seq: u64) -> Envelope {
        Envelope {
            event_id: Uuid::now_v7(),
            source: "test".into(),
            kind: "test.x".into(),
            schema_version: 1,
            occurred_at: Utc::now(),
            seq,
            host: "h".into(),
            session_id: "s".into(),
            payload: json!({"n": seq}),
            blob_refs: vec![],
        }
    }

    #[tokio::test]
    async fn append_and_pending_per_sink() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();

        let sinks = vec!["fs".to_string(), "s3".to_string()];
        let e = dummy(1);
        spool.append(&e, &sinks).await.unwrap();

        let fs_pending = spool.pending("fs", 10, i64::MAX).await.unwrap();
        let s3_pending = spool.pending("s3", 10, i64::MAX).await.unwrap();
        assert_eq!(fs_pending.len(), 1);
        assert_eq!(s3_pending.len(), 1);

        spool
            .mark_delivered("fs", &[e.event_id], 123)
            .await
            .unwrap();

        assert_eq!(spool.pending("fs", 10, i64::MAX).await.unwrap().len(), 0);
        assert_eq!(spool.pending("s3", 10, i64::MAX).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn record_failure_backoff_respected() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let sinks = vec!["fs".to_string()];
        let e = dummy(1);
        spool.append(&e, &sinks).await.unwrap();

        // schedule next attempt at t=1000
        spool
            .record_failure("fs", &[e.event_id], "boom", 1000)
            .await
            .unwrap();
        // now=500 → still in backoff
        assert_eq!(spool.pending("fs", 10, 500).await.unwrap().len(), 0);
        // now=1000 → ready
        assert_eq!(spool.pending("fs", 10, 1000).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn max_seq_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        spool.append(&dummy(1), &["fs".into()]).await.unwrap();
        spool.append(&dummy(5), &["fs".into()]).await.unwrap();
        spool.append(&dummy(3), &["fs".into()]).await.unwrap();
        assert_eq!(spool.max_seq("test").await.unwrap(), 5);
        assert_eq!(spool.max_seq("other").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn vlm_cursor_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        assert!(spool.vlm_cursor_get("dispatcher").await.unwrap().is_none());
        spool
            .vlm_cursor_set("dispatcher", "evt-a", 1_000)
            .await
            .unwrap();
        let got = spool.vlm_cursor_get("dispatcher").await.unwrap().unwrap();
        assert_eq!(got.0, "evt-a");
        assert_eq!(got.1, 1_000);
        spool
            .vlm_cursor_set("dispatcher", "evt-b", 2_000)
            .await
            .unwrap();
        let got = spool.vlm_cursor_get("dispatcher").await.unwrap().unwrap();
        assert_eq!(got.0, "evt-b");
        assert_eq!(got.1, 2_000);
    }

    #[tokio::test]
    async fn outbox_after_returns_strictly_after_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let a = dummy(1);
        let b = dummy(2);
        let c = dummy(3);
        spool.append(&a, &["fs".into()]).await.unwrap();
        spool.append(&b, &["fs".into()]).await.unwrap();
        spool.append(&c, &["fs".into()]).await.unwrap();

        // None → all rows
        let all = spool.outbox_after(None).await.unwrap();
        assert_eq!(all.len(), 3);

        // Strictly after `a` → b, c
        let tail = spool
            .outbox_after(Some(&a.event_id.to_string()))
            .await
            .unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(tail[0].event_id, b.event_id);
        assert_eq!(tail[1].event_id, c.event_id);

        // Unknown id → returns everything (treated like None)
        let unknown = spool
            .outbox_after(Some("00000000-0000-7000-8000-000000000000"))
            .await
            .unwrap();
        assert_eq!(unknown.len(), 3);
    }

    #[tokio::test]
    async fn outbox_vlm_described_ref_ids_unions_all_windows() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();

        // Two vlm.window.described envelopes carrying different ref id sets,
        // plus one unrelated envelope.
        let mut win1 = dummy(1);
        win1.source = "vlm".into();
        win1.kind = "window.described".into();
        win1.payload = json!({ "ref_event_ids": ["a", "b"] });
        let mut win2 = dummy(2);
        win2.source = "vlm".into();
        win2.kind = "window.described".into();
        win2.payload = json!({ "ref_event_ids": ["b", "c"] });

        spool.append(&win1, &["fs".into()]).await.unwrap();
        spool.append(&win2, &["fs".into()]).await.unwrap();
        spool.append(&dummy(3), &["fs".into()]).await.unwrap();

        let s = spool.outbox_vlm_described_ref_ids().await.unwrap();
        assert_eq!(s.len(), 3);
        assert!(s.contains("a"));
        assert!(s.contains("b"));
        assert!(s.contains("c"));
    }

    #[tokio::test]
    async fn gc_fully_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path().join("spool.sqlite")).await.unwrap();
        let sinks = vec!["fs".to_string(), "s3".to_string()];
        let a = dummy(1);
        let b = dummy(2);
        spool.append(&a, &sinks).await.unwrap();
        spool.append(&b, &sinks).await.unwrap();

        spool.mark_delivered("fs", &[a.event_id, b.event_id], 1).await.unwrap();
        // only a is fully delivered
        spool.mark_delivered("s3", &[a.event_id], 1).await.unwrap();

        let done = spool.fully_delivered(10).await.unwrap();
        assert_eq!(done, vec![a.event_id]);

        spool.delete_events(&done).await.unwrap();
        assert!(spool.fully_delivered(10).await.unwrap().is_empty());
    }
}
