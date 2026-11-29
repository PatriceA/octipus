//! A dropped `execute` future stops its VM thread. Own test binary: it counts
//! this process's `codemode` threads, which other tests would also spawn.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use octipus_models::ToolCall;
use octipus_tools::ToolError;
use octipus_tools::codemode::{Codemode, CodemodeHost, HostTool, NestedResult};
use serde_json::{Map, Value, json};

struct NoTools;

impl CodemodeHost for NoTools {
    fn tools(&self) -> Vec<HostTool> {
        Vec::new()
    }
    fn call(&self, _: ToolCall) -> BoxFuture<'static, Result<NestedResult, ToolError>> {
        Box::pin(async { Err(ToolError::Failed("no tools".into())) })
    }
}

fn vm_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim_end() == "codemode")
        .count()
}

#[tokio::test]
async fn dropping_execute_stops_a_cpu_bound_vm_thread() {
    let h = Codemode::new(Arc::new(NoTools));
    let args: Map<String, Value> = [("code".to_owned(), json!("while(true){}"))]
        .into_iter()
        .collect();
    let mut run = Box::pin(h.execute(&args));
    let started = Instant::now();
    while vm_threads() == 0 {
        tokio::select! {
            _ = &mut run => panic!("an endless loop finished"),
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "VM thread never started"
        );
    }
    drop(run);
    let dropped = Instant::now();
    while vm_threads() != 0 {
        assert!(
            dropped.elapsed() < Duration::from_secs(10),
            "VM thread outlived its dropped future"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
