use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Mutex;
use tokio::task;
use uuid::Uuid;

use crate::core::envelope::Envelope;

const SCHEMA: &str = r#"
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
"#;

/// A pending delivery row materialized for the uploader.
#[derive(Debug, Clone)]
pub struct PendingRow {
    pub event_id: Uuid,
    pub envelope: Envelope,
    pub attempts: u32,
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
