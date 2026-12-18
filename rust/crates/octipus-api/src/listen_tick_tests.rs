use std::sync::Mutex;

use super::*;

fn msg(id: &str, author: &str, text: &str, at: DateTime<Utc>) -> Buffered {
    Buffered {
        id: id.into(),
        author: format!("Member {author}"),
        author_id: Some(author.into()),
        text: text.into(),
        at: at.to_rfc3339_opts(SecondsFormat::Millis, true),
        addressed: false,
    }
}

fn target(mode: &str) -> Target {
    Target {
        id: "g1".into(),
        mode: mode.into(),
        channel_type: "slack".into(),
        channel_id: "C1".into(),
        label: Some("team".into()),
        owner_user_id: "u1".into(),
        timezone: "UTC".into(),
        quiet_hours_start: None,
        quiet_hours_end: None,
        max_unprompted_per_day: 8,
        min_minutes_between: 60,
        last_unprompted_at: None,
        unprompted_day: None,
        unprompted_count: 0,
        workspace_id: None,
        group: None,
    }
}

/// A channel in memory: its threads, a model that answers `reply`, and the posts made.
struct Fake {
    target: Mutex<Target>,
    threads: Threads,
    reply: Option<String>,
    posts: Mutex<Vec<(String, String, String)>>,
    calls: Mutex<usize>,
}

impl Deps for Fake {
    fn system(&self, mode: &str) -> &'static str {
        if mode == "proactive" {
            SYSTEM_PROACTIVE
        } else {
            SYSTEM_LISTEN
        }
    }
    fn compose(&self, t: &Target, draft: &str) -> String {
        if t.mode == "listen" {
            format!("{draft} {}", handover(&t.channel_type))
        } else {
            format!("{draft}\n{PROACTIVE_FOOTER}")
        }
    }
    async fn enabled(&self) -> bool {
        true
    }
    async fn model_ready(&self) -> bool {
        true
    }
    async fn list(&self) -> Result<Vec<Target>, String> {
        Ok(vec![self.target.lock().unwrap().clone()])
    }
    async fn is_active(&self, _: &Target) -> Result<bool, String> {
        Ok(true)
    }
    async fn local_time(&self, now: DateTime<Utc>, _: &str) -> Result<(i32, String), String> {
        Ok((
            i32::try_from(chrono::Timelike::hour(&now)).unwrap(),
            now.format("%Y-%m-%d").to_string(),
        ))
    }
    async fn threads(&self, _: &Target, _: i64) -> Result<Threads, String> {
        Ok(self.threads.clone())
    }
    async fn may_run(&self, _: &Target, _: Option<&str>, _: &Candidate) -> Result<bool, String> {
        Ok(true)
    }
    async fn feedback(&self, _: &Target, _: &str) -> Result<(i64, i64), String> {
        Ok((0, 0))
    }
    async fn claim_probe(&self, _: &Target, _: &Candidate) -> Result<Option<bool>, String> {
        Ok(None)
    }
    async fn session(&self, _: &Target) -> Result<Option<String>, String> {
        Ok(Some("s1".into()))
    }
    async fn complete(
        &self,
        system: &str,
        user: &str,
        _: &Target,
        _: Option<&str>,
    ) -> Result<Option<String>, String> {
        assert!(system.contains("Nobody asked you anything"));
        assert!(user.contains("--- QUESTION "));
        *self.calls.lock().unwrap() += 1;
        Ok(self.reply.clone())
    }
    async fn claim(&self, t: &Target, day: &str) -> Result<bool, String> {
        let mut me = self.target.lock().unwrap();
        me.last_unprompted_at = Some(Utc::now());
        me.unprompted_day = Some(day.into());
        me.unprompted_count += 1;
        Ok(t.id == me.id)
    }
    async fn post(&self, _: &Target, c: &Candidate, text: &str) -> Result<(), String> {
        self.posts
            .lock()
            .unwrap()
            .push((c.thread.clone(), c.message.id.clone(), text.into()));
        Ok(())
    }
}

#[tokio::test]
async fn an_unanswered_question_gets_one_offer_like_node() {
    let now = Utc::now();
    let q = msg(
        "m1",
        "a",
        "Does anyone know why the staging DB is slow?",
        now - chrono::Duration::minutes(15),
    );
    let fake = Fake {
        target: Mutex::new(target("listen")),
        threads: vec![("m1".into(), vec![q])],
        reply: Some("\"I could look into why the staging DB is slow.\"".into()),
        posts: Mutex::default(),
        calls: Mutex::default(),
    };
    let mem = Memory::default();
    assert_eq!(
        run_tick(&fake, &mem, now).await,
        vec![("g1".into(), Outcome::Posted)]
    );
    assert_eq!(
        fake.posts.lock().unwrap().as_slice(),
        [(
            "m1".to_owned(),
            "m1".to_owned(),
            "I could look into why the staging DB is slow. Mention me, or add :octopus: to the question, to hand it to me.".to_owned()
        )]
    );
    // The next tick: the slot and the gap hold it back; the question is never asked about twice.
    assert_eq!(
        run_tick(&fake, &mem, now).await,
        vec![("g1".into(), Outcome::Capped)]
    );
    fake.target.lock().unwrap().last_unprompted_at = None;
    assert_eq!(
        run_tick(&fake, &mem, now).await,
        vec![("g1".into(), Outcome::NoCandidate)]
    );
    assert_eq!(*fake.calls.lock().unwrap(), 1);
}

#[tokio::test]
async fn the_gate_refuses_before_paying() {
    let now = Utc::now();
    let fresh = msg(
        "m1",
        "a",
        "Does anyone know why it is slow?",
        now - chrono::Duration::minutes(2),
    );
    let fake = Fake {
        target: Mutex::new(target("proactive")),
        threads: vec![("m1".into(), vec![fresh])],
        reply: Some("none".into()),
        posts: Mutex::default(),
        calls: Mutex::default(),
    };
    let mem = Memory::default();
    assert_eq!(
        run_tick(&fake, &mem, now).await,
        vec![("g1".into(), Outcome::NoCandidate)]
    );
    {
        let mut t = fake.target.lock().unwrap();
        t.quiet_hours_start = Some(0);
        t.quiet_hours_end = Some(24);
    }
    assert_eq!(
        run_tick(&fake, &mem, now).await,
        vec![("g1".into(), Outcome::Quiet)]
    );
    fake.target.lock().unwrap().mode = "mention".into();
    assert_eq!(
        run_tick(&fake, &mem, now).await,
        vec![("g1".into(), Outcome::Disabled)]
    );
    assert_eq!(*fake.calls.lock().unwrap(), 0);
}

#[test]
fn drafts_and_pings_follow_node() {
    assert_eq!(parse_draft(Some(" none."), "listen"), None);
    assert_eq!(parse_draft(Some("See https://x.y"), "proactive"), None);
    assert_eq!(parse_draft(Some("Ask [me](x)"), "proactive"), None);
    assert_eq!(
        parse_draft(Some("`Hi @bob`"), "listen").as_deref(),
        Some("Hi @\u{2060}bob")
    );
    assert_eq!(
        parse_draft(Some(&"a".repeat(301)), "listen").unwrap(),
        format!("{}…", "a".repeat(300))
    );
    assert_eq!(
        without_pings("<@U1|ann> and <at>Bo</at> mail a@b.c"),
        "@\u{2060}ann and @\u{2060}Bo mail a@b.c"
    );
    assert_eq!(feedback_slowdown(0, 3), 8);
    assert_eq!(feedback_slowdown(0, 9), 16);
    assert_eq!(feedback_slowdown(2, 1), 1);
    assert!(in_quiet_hours(Some(22), Some(6), 23));
    assert!(in_quiet_hours(Some(22), Some(6), 5));
    assert!(!in_quiet_hours(Some(22), Some(6), 6));
    assert!(!is_question("ok?"));
}
