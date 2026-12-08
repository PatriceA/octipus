use octipus_memory::repair::{RepairRow, plan_merges};

fn row(id: &str) -> RepairRow {
    RepairRow {
        id: id.into(),
        workspace_id: None,
        agent_scope: None,
        fact_type: "preference".into(),
        kind: None,
        expires_at: None,
        content: "The user likes tea.".into(),
        source_message_id: None,
        source_quote: None,
        status: None,
        access_count: 0,
        created_at_ms: 0,
    }
}

#[test]
fn merge_keys_isolate_every_scope_dimension_without_mutating_input() {
    assert!(plan_merges(&[]).is_empty());
    let original = row("a");
    assert!(plan_merges(std::slice::from_ref(&original)).is_empty());
    let mut variants = vec![row("b"); 6];
    variants[0].workspace_id = Some("workspace".into());
    variants[1].agent_scope = Some("agent".into());
    variants[2].fact_type = "profile".into();
    variants[3].kind = Some("fact".into());
    variants[4].expires_at = Some("2026-12-01T00:00:00.000Z".into());
    variants[5].content = "The user likes coffee.".into();
    for variant in variants {
        let input = [original.clone(), variant];
        let before = input.clone();
        assert!(plan_merges(&input).is_empty());
        assert_eq!(input, before);
    }
    let duplicate = row("b");
    let plans = plan_merges(&[original, duplicate]);
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].keep.id, "a");
    assert_eq!(plans[0].merge[0].id, "b");
}

#[test]
fn benchmark_repair_planning_with_isolated_large_batches() {
    let started = std::time::Instant::now();
    for _ in 0..10 {
        let rows: Vec<_> = (0..1000)
            .map(|n| {
                let mut r = row(&format!("{n:04}"));
                r.content = format!("The user likes tea {}.", n / 2);
                r
            })
            .collect();
        let plans = plan_merges(&rows);
        assert_eq!(plans.len(), 500);
        assert!(plans.iter().all(|p| p.merge.len() == 1));
    }
    eprintln!(
        "10 isolated 1000-row repair plans: {:?} (observational)",
        started.elapsed()
    );
}
