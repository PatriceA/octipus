//! The session protection level (src/core/protection/session-level.ts and
//! `readLevel` of content-read.ts): content an agent reads raises its
//! session's level, in memory and written through to
//! `sessions.protection_level`. Node keeps one map per process; share one
//! [`SessionLevels`] between the tool hosts that read leveled content.

use std::collections::HashMap;
use std::sync::Mutex;

use sqlx::PgPool;
use tokio::task::JoinHandle;

/// session-level.ts `MAX_SESSIONS`.
pub const MAX_SESSIONS: usize = 2_000;

/// Session id → (level, last-use tick).
type Levels = HashMap<String, (i64, u64)>;

pub struct SessionLevels {
    db: PgPool,
    /// `isModuleOn('protection')`: the level reaches the agent only then.
    protection_on: bool,
    /// Session id → (level read, last use) (session-level.ts `levels`),
    /// bounded to [`MAX_SESSIONS`] least recently used like Node.
    // ponytail: O(n) scan on eviction, fine at 2,000; an LRU crate if the bound grows.
    pub(crate) levels: Mutex<(u64, Levels)>,
    /// Pending write-throughs, awaited by [`SessionLevels::settle`].
    pub(crate) writes: Mutex<Vec<JoinHandle<()>>>,
}

impl SessionLevels {
    #[must_use]
    pub fn new(db: PgPool, protection_on: bool) -> Self {
        Self {
            db,
            protection_on,
            levels: Mutex::default(),
            writes: Mutex::default(),
        }
    }

    /// `readLevel(context, level)`: raises the session's level and returns
    /// the level the agent sees (`visibleProtectionLevel`).
    pub fn read_level(&self, session_id: &str, level: Option<i64>) -> Option<i64> {
        self.raise(session_id, level);
        self.protection_on.then(|| effective(level))
    }

    /// Waits for the level writes started so far (Node's background
    /// `raiseProtectionLevel` chain).
    pub async fn settle(&self) {
        let pending = std::mem::take(
            &mut *self
                .writes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for write in pending {
            let _ = write.await;
        }
    }

    /// `raiseSessionLevel`: never lowers; 1 until something leveled is read;
    /// only uuid session ids are written through.
    pub fn raise(&self, session_id: &str, level: Option<i64>) {
        if session_id.is_empty() {
            return;
        }
        let next = effective(level);
        note_raised(session_id, next);
        {
            let mut guard = self
                .levels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (tick, levels) = &mut *guard;
            *tick += 1;
            let known = levels.get_mut(session_id).map(|entry| {
                entry.1 = *tick; // a session in use stays in the cache
                entry.0
            });
            if next <= known.unwrap_or(1) {
                return;
            }
            levels.insert(session_id.to_owned(), (next, *tick));
            if levels.len() > MAX_SESSIONS {
                // An evicted session is written through again: `greatest` keeps the row right.
                if let Some(oldest) = levels
                    .iter()
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(id, _)| id.clone())
                {
                    levels.remove(&oldest);
                }
            }
        }
        if !is_uuid(session_id) {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::error!(
                session_id,
                "protection level: no runtime to persist the session level"
            );
            return;
        };
        let (db, id) = (self.db.clone(), session_id.to_owned());
        let write = rt.spawn(async move {
            let done = sqlx::query(
                "UPDATE sessions SET protection_level = greatest(coalesce(protection_level, 0), $2::int2)
                 WHERE id = $1::uuid",
            )
            .bind(&id)
            .bind(next)
            .execute(&db)
            .await;
            // Deleted meanwhile: what was written in it still follows the level.
            let done = match done {
                Ok(done) if done.rows_affected() == 0 => {
                    sqlx::query(
                        "UPDATE deleted_session_levels SET protection_level = greatest(protection_level, $2::int2)
                         WHERE session_id = $1::uuid",
                    )
                    .bind(&id)
                    .bind(next)
                    .execute(&db)
                    .await
                }
                done => done,
            };
            if let Err(err) = done {
                tracing::error!(%err, session_id = id, "protection level: persisting the session level failed");
            }
        });
        let mut writes = self
            .writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writes.retain(|w| !w.is_finished());
        writes.push(write);
    }
}

/// The highest level each session was raised to in this process, over every
/// [`SessionLevels`] (Node's one process-wide map): provider dispatch reads it
/// before the write-through has landed.
// ponytail: cleared when full; the stored level (written through) still holds.
static RAISED: std::sync::LazyLock<Mutex<HashMap<String, i64>>> =
    std::sync::LazyLock::new(Mutex::default);

fn note_raised(session_id: &str, level: i64) {
    let mut raised = RAISED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if raised.len() >= MAX_SESSIONS && !raised.contains_key(session_id) {
        raised.clear();
    }
    let known = raised.entry(session_id.to_owned()).or_insert(level);
    *known = (*known).max(level);
}

/// `sessionProtectionLevel`: the level this process raised `session_id` to.
#[must_use]
pub fn raised_level(session_id: &str) -> Option<i64> {
    RAISED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(session_id)
        .copied()
}

/// `effectiveProtectionLevel`: 1–4, anything else is unclear (4).
#[must_use]
pub fn effective(level: Option<i64>) -> i64 {
    level.filter(|l| (1..=4).contains(l)).unwrap_or(4)
}

/// `isUuid` (scoped.ts): the hyphenated form, any case.
#[must_use]
pub fn is_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed() -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap()
    }

    #[test]
    fn effective_levels() {
        assert_eq!(effective(Some(2)), 2);
        assert_eq!(effective(Some(0)), 4);
        assert_eq!(effective(Some(5)), 4);
        assert_eq!(effective(None), 4);
    }

    #[tokio::test]
    async fn read_levels_are_monotonic_isolated_and_hidden_when_disabled() {
        for enabled in [false, true] {
            let levels = SessionLevels::new(closed(), enabled);
            for input in [Some(1), Some(2), Some(4), Some(1)] {
                assert_eq!(
                    levels.read_level("session-a", input),
                    enabled.then_some(effective(input))
                );
            }
            assert_eq!(levels.levels.lock().unwrap().1["session-a"].0, 4);
            levels.read_level("session-b", Some(2));
            levels.read_level("", None);
            let guard = levels.levels.lock().unwrap();
            assert_eq!(guard.1["session-b"].0, 2);
            assert_eq!(guard.1.len(), 2);
            assert!(!guard.1.contains_key(""));
            assert!(levels.writes.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn level_and_session_id_boundaries() {
        for level in [i64::MIN, -1, 0, 5, i64::MAX] {
            assert_eq!(effective(Some(level)), 4);
        }
        for level in 1..=4 {
            assert_eq!(effective(Some(level)), level);
        }
        assert!(is_uuid("ABCDEF00-0000-4000-8000-000000000001"));
        for id in [
            "",
            "abcdef00000040008000000000000001",
            "{abcdef00-0000-4000-8000-000000000001}",
            "abcdef00-0000-4000-8000-00000000000z",
        ] {
            assert!(!is_uuid(id), "accepted {id}");
        }
    }

    #[tokio::test]
    async fn finished_level_writes_are_reaped_and_failed_writes_settle() {
        let db = closed();
        // A closed pool fails immediately, without a network or timeout dependency.
        db.close().await;
        let levels = SessionLevels::new(db, true);
        let mut finished = tokio::spawn(async {});
        (&mut finished).await.unwrap();
        levels.writes.lock().unwrap().push(finished);

        let session = "55555555-5555-4555-8555-555555555551";
        levels.raise(session, Some(3));
        assert_eq!(levels.writes.lock().unwrap().len(), 1);
        levels.settle().await;
        assert!(levels.writes.lock().unwrap().is_empty());

        // A lower read must neither enqueue another write nor prevent repeated settlement.
        levels.raise(session, Some(2));
        assert!(levels.writes.lock().unwrap().is_empty());
        levels.settle().await;
    }

    #[tokio::test]
    async fn level_cache_keeps_the_most_recent_sessions() {
        let levels = SessionLevels::new(closed(), true);
        levels.raise("s-0", Some(2));
        for i in 1..=MAX_SESSIONS {
            levels.raise(&format!("s-{i}"), Some(2));
            levels.raise("s-0", Some(2)); // in use: stays cached
        }
        let (_, map) = &*levels.levels.lock().unwrap();
        assert_eq!(map.len(), MAX_SESSIONS);
        assert!(map.contains_key("s-0"));
        assert!(!map.contains_key("s-1"));
        assert!(map.contains_key(&format!("s-{MAX_SESSIONS}")));
    }

    #[tokio::test]
    async fn protection_off_hides_the_level() {
        let levels = SessionLevels::new(closed(), false);
        assert_eq!(levels.read_level("s", Some(2)), None);
        assert_eq!(
            SessionLevels::new(closed(), true).read_level("s", Some(9)),
            Some(4)
        );
    }
}
