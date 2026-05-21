//! Unified segment-edit semantics.
//!
//! Every edit (split / merge / move-boundary / relabel / suspend) goes
//! through the same path: suspend the affected segments, insert their
//! replacements with `origin='user'` and `replaces=[old ids…]`. This keeps
//! history intact (suspended rows stay in the DB), makes undo a single
//! "flip status back" away, and uniformly propagates staleness to any
//! report that referenced the suspended segments. See
//! [`crate::process::store::Store::replace_segments`].

use anyhow::{Context, Result, bail};
use chrono::Utc;
use uuid::Uuid;

use crate::process::store::{SegmentOrigin, SegmentRow, SegmentStatus, Store};

#[derive(Debug, Clone)]
pub enum Edit {
    /// Split `id` at `at_ts` into two segments. `at_ts` must fall strictly
    /// inside the original segment.
    Split { id: String, at_ts: i64 },
    /// Suspend every `ids` segment and insert one merged segment spanning
    /// from min(start_ts) to max(end_ts). The merged segment's hint is the
    /// first non-empty hint among the merged ones, or `None`.
    Merge { ids: Vec<String> },
    /// Move the boundary between two adjacent segments. `left.end_ts` and
    /// `right.start_ts` must currently be equal; the new boundary must fall
    /// strictly within the union range.
    MoveBoundary {
        left: String,
        right: String,
        new_boundary_ts: i64,
    },
    /// Replace `id`'s hint. Suspended + new pattern so the change is
    /// undoable and consistent with other edits.
    Relabel { id: String, hint: Option<String> },
    /// Pure suspension — strike the segment without inserting a replacement.
    Suspend { id: String },
}

pub struct EditResult {
    pub suspended: Vec<String>,
    pub inserted: Vec<String>,
}

pub async fn apply(store: &Store, edit: Edit) -> Result<EditResult> {
    match edit {
        Edit::Split { id, at_ts } => split(store, &id, at_ts).await,
        Edit::Merge { ids } => merge(store, &ids).await,
        Edit::MoveBoundary {
            left,
            right,
            new_boundary_ts,
        } => move_boundary(store, &left, &right, new_boundary_ts).await,
        Edit::Relabel { id, hint } => relabel(store, &id, hint).await,
        Edit::Suspend { id } => suspend(store, &id).await,
    }
}

async fn split(store: &Store, id: &str, at_ts: i64) -> Result<EditResult> {
    let old = store
        .get_segment(id)
        .await?
        .with_context(|| format!("segment {id} not found"))?;
    require_active(&old)?;
    if at_ts <= old.start_ts {
        bail!("split point {at_ts} <= start {}", old.start_ts);
    }
    if let Some(end) = old.end_ts {
        if at_ts >= end {
            bail!("split point {at_ts} >= end {end}");
        }
    }
    let now = Utc::now().timestamp_millis();
    let left = SegmentRow {
        id: Uuid::now_v7().to_string(),
        start_ts: old.start_ts,
        end_ts: Some(at_ts),
        origin: SegmentOrigin::User,
        replaces: vec![old.id.clone()],
        hint: old.hint.clone(),
        status: SegmentStatus::Active,
        created_at: now,
        // user_description is metadata pinned to the original segment id; on
        // split we don't auto-propagate (which half "owns" the note is the
        // user's call — they can re-paste it onto either / both via PATCH).
        user_description: None,
    };
    let right = SegmentRow {
        id: Uuid::now_v7().to_string(),
        start_ts: at_ts,
        end_ts: old.end_ts,
        origin: SegmentOrigin::User,
        replaces: vec![old.id.clone()],
        hint: old.hint.clone(),
        status: SegmentStatus::Active,
        created_at: now,
        user_description: None,
    };
    let suspend = vec![old.id.clone()];
    let inserted = vec![left.id.clone(), right.id.clone()];
    store.replace_segments(&suspend, &[left, right]).await?;
    Ok(EditResult {
        suspended: suspend,
        inserted,
    })
}

async fn merge(store: &Store, ids: &[String]) -> Result<EditResult> {
    if ids.len() < 2 {
        bail!("merge needs at least 2 segments, got {}", ids.len());
    }
    let mut segs: Vec<SegmentRow> = Vec::with_capacity(ids.len());
    for id in ids {
        let s = store
            .get_segment(id)
            .await?
            .with_context(|| format!("segment {id} not found"))?;
        require_active(&s)?;
        segs.push(s);
    }
    segs.sort_by_key(|s| s.start_ts);
    let start_ts = segs.first().unwrap().start_ts;
    // If any segment is still open-ended, the merged result is open-ended.
    let end_ts = if segs.iter().any(|s| s.end_ts.is_none()) {
        None
    } else {
        Some(segs.iter().filter_map(|s| s.end_ts).max().unwrap_or(start_ts))
    };
    let hint = segs.iter().find_map(|s| s.hint.clone());
    let now = Utc::now().timestamp_millis();
    // Merge first non-empty description, mirroring the hint policy. Multi-
    // valued merge (concat all) felt noisy; users can edit after the fact.
    let user_description = segs.iter().find_map(|s| s.user_description.clone());
    let merged = SegmentRow {
        id: Uuid::now_v7().to_string(),
        start_ts,
        end_ts,
        origin: SegmentOrigin::User,
        replaces: segs.iter().map(|s| s.id.clone()).collect(),
        hint,
        status: SegmentStatus::Active,
        created_at: now,
        user_description,
    };
    let suspend: Vec<String> = segs.iter().map(|s| s.id.clone()).collect();
    let inserted = vec![merged.id.clone()];
    store.replace_segments(&suspend, &[merged]).await?;
    Ok(EditResult {
        suspended: suspend,
        inserted,
    })
}

async fn move_boundary(
    store: &Store,
    left_id: &str,
    right_id: &str,
    new_boundary_ts: i64,
) -> Result<EditResult> {
    let left = store
        .get_segment(left_id)
        .await?
        .with_context(|| format!("segment {left_id} not found"))?;
    let right = store
        .get_segment(right_id)
        .await?
        .with_context(|| format!("segment {right_id} not found"))?;
    require_active(&left)?;
    require_active(&right)?;
    if left.end_ts != Some(right.start_ts) {
        bail!(
            "segments are not adjacent: left.end_ts={:?} right.start_ts={}",
            left.end_ts,
            right.start_ts
        );
    }
    if new_boundary_ts <= left.start_ts {
        bail!(
            "new boundary {new_boundary_ts} <= left.start_ts {}",
            left.start_ts
        );
    }
    if let Some(re) = right.end_ts {
        if new_boundary_ts >= re {
            bail!("new boundary {new_boundary_ts} >= right.end_ts {re}");
        }
    }
    let now = Utc::now().timestamp_millis();
    let new_left = SegmentRow {
        id: Uuid::now_v7().to_string(),
        start_ts: left.start_ts,
        end_ts: Some(new_boundary_ts),
        origin: SegmentOrigin::User,
        replaces: vec![left.id.clone(), right.id.clone()],
        hint: left.hint.clone(),
        status: SegmentStatus::Active,
        created_at: now,
        // Keep each side's user_description with its own hint, mirroring the
        // hint policy: new_left inherits the left side's note, new_right the
        // right side's.
        user_description: left.user_description.clone(),
    };
    let new_right = SegmentRow {
        id: Uuid::now_v7().to_string(),
        start_ts: new_boundary_ts,
        end_ts: right.end_ts,
        origin: SegmentOrigin::User,
        replaces: vec![left.id.clone(), right.id.clone()],
        hint: right.hint.clone(),
        status: SegmentStatus::Active,
        created_at: now,
        user_description: right.user_description.clone(),
    };
    let suspend = vec![left.id.clone(), right.id.clone()];
    let inserted = vec![new_left.id.clone(), new_right.id.clone()];
    store
        .replace_segments(&suspend, &[new_left, new_right])
        .await?;
    Ok(EditResult {
        suspended: suspend,
        inserted,
    })
}

async fn relabel(store: &Store, id: &str, hint: Option<String>) -> Result<EditResult> {
    let old = store
        .get_segment(id)
        .await?
        .with_context(|| format!("segment {id} not found"))?;
    require_active(&old)?;
    let now = Utc::now().timestamp_millis();
    let new = SegmentRow {
        id: Uuid::now_v7().to_string(),
        start_ts: old.start_ts,
        end_ts: old.end_ts,
        origin: SegmentOrigin::User,
        replaces: vec![old.id.clone()],
        hint,
        status: SegmentStatus::Active,
        created_at: now,
        // Relabel only touches `hint`; carry the user description forward so
        // a user-pinned note isn't lost on a label tweak.
        user_description: old.user_description.clone(),
    };
    let suspend = vec![old.id.clone()];
    let inserted = vec![new.id.clone()];
    store.replace_segments(&suspend, &[new]).await?;
    Ok(EditResult {
        suspended: suspend,
        inserted,
    })
}

async fn suspend(store: &Store, id: &str) -> Result<EditResult> {
    let s = store
        .get_segment(id)
        .await?
        .with_context(|| format!("segment {id} not found"))?;
    require_active(&s)?;
    let suspend = vec![s.id.clone()];
    store.replace_segments(&suspend, &[]).await?;
    Ok(EditResult {
        suspended: suspend,
        inserted: vec![],
    })
}

fn require_active(s: &SegmentRow) -> Result<()> {
    if s.status != SegmentStatus::Active {
        bail!("segment {} is not active (status={:?})", s.id, s.status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::store::{SegmentFilter, Store};

    async fn fresh() -> Store {
        let dir = tempfile::tempdir().unwrap();
        Store::open(dir.path().join("p.sqlite")).await.unwrap()
    }

    fn seg(id: &str, start: i64, end: Option<i64>) -> SegmentRow {
        SegmentRow {
            id: id.into(),
            start_ts: start,
            end_ts: end,
            origin: SegmentOrigin::Auto,
            replaces: vec![],
            hint: Some("orig".into()),
            status: SegmentStatus::Active,
            created_at: 0,
            user_description: None,
        }
    }

    #[tokio::test]
    async fn split_emits_two_segments_replacing_one() {
        let store = fresh().await;
        store.insert_segment(&seg("a", 100, Some(200))).await.unwrap();
        apply(
            &store,
            Edit::Split {
                id: "a".into(),
                at_ts: 150,
            },
        )
        .await
        .unwrap();
        let active = store.list_segments(SegmentFilter::default()).await.unwrap();
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].start_ts, 100);
        assert_eq!(active[0].end_ts, Some(150));
        assert_eq!(active[1].start_ts, 150);
        assert_eq!(active[1].end_ts, Some(200));
        let with_susp = store
            .list_segments(SegmentFilter {
                include_suspended: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(with_susp.len(), 3);
    }

    #[tokio::test]
    async fn merge_collapses_into_one() {
        let store = fresh().await;
        store.insert_segment(&seg("a", 100, Some(200))).await.unwrap();
        store.insert_segment(&seg("b", 200, Some(300))).await.unwrap();
        apply(&store, Edit::Merge { ids: vec!["a".into(), "b".into()] })
            .await
            .unwrap();
        let active = store.list_segments(SegmentFilter::default()).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].start_ts, 100);
        assert_eq!(active[0].end_ts, Some(300));
    }

    #[tokio::test]
    async fn move_boundary_requires_adjacency() {
        let store = fresh().await;
        store.insert_segment(&seg("a", 100, Some(200))).await.unwrap();
        store.insert_segment(&seg("b", 250, Some(300))).await.unwrap();
        let r = apply(
            &store,
            Edit::MoveBoundary {
                left: "a".into(),
                right: "b".into(),
                new_boundary_ts: 220,
            },
        )
        .await;
        assert!(r.is_err());
    }
}
