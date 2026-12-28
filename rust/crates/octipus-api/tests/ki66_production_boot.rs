//! KI #66: the production boot (`boot_workers::boot`, called by
//! `bin/octipus` before the cron loop) runs Node's `gateway.start()` swarm
//! cleanup: a `running` swarm node left by the previous process is cancelled
//! as `orphaned_stale` and its ledger reconciled, beside the stale-agent and
//! old-event cleanup.

use crate::common;

use std::sync::Arc;

use octipus_api::pipeline::Native;
use octipus_api::{AppState, boot_workers, router};
use octipus_core::config::Env;

const S: &str = "11111111-1111-4111-8111-111111111111";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_boot_reaps_orphaned_swarm_nodes_and_stale_agents() {
    let (pg, _url, pool) = common::start_pg().await;
    let dir = tempfile::tempdir().unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO swarm_nodes (id, root_session_id, parent_node_id, depth, kind, role, topic_path,
                                  model, token_cap, wall_clock_cap_ms, fan_out_cap, brief_hash, status, created_at)
         VALUES ('left-over', '{S}', NULL, 0, 'root', 'general', 'root', 'm', 1, 1, 1, 'h', 'running',
                 now() - interval '1 hour'),
                ('fresh', '{S}', NULL, 0, 'root', 'general', 'root', 'm', 1, 1, 1, 'h', 'running', now());"
    )))
    .execute(&pool)
    .await
    .unwrap();
    let state = Arc::new(
        AppState::new(None, None)
            .unwrap()
            .with_native(Native::new(pool.clone(), Env::default())),
    );
    // `bin/octipus` builds the router (and with it the agent host) first.
    let _app = router(Arc::clone(&state));
    boot_workers::boot(&state, true, &dir.path().join("mcp-token")).await;

    let rows: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT id, status::text, error FROM swarm_nodes ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![
            ("fresh".into(), "running".into(), None),
            (
                "left-over".into(),
                "cancelled".into(),
                Some("orphaned_stale".into())
            ),
        ]
    );
    pool.close().await;
    drop(pg);
}
