//! A call with the full assistant, on virtual time: when a question of the
//! agent has been read out to the caller, and what then answers it.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::super::media_parity::{FakeDeps, logged};
use super::*;
use tokio::sync::Semaphore;

/// Engines that hear the scripted words and speak a second per sentence.
#[derive(Default)]
struct Fake {
    words: Mutex<VecDeque<&'static str>>,
    /// Transcription waits for a permit while this is set.
    slow: Mutex<Option<Arc<Semaphore>>>,
    spoken: Mutex<Vec<String>>,
    /// Sentences with this in them cannot be spoken.
    broken: Mutex<Option<&'static str>>,
    /// Sentences with this in them are spoken without a sound.
    silent: Mutex<Option<&'static str>>,
}

impl Voice for Arc<Fake> {
    fn listen(&self, _: &str) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn transcribe(&self, _: Vec<u8>) -> BoxFuture<'static, Result<String, String>> {
        let words = self.words.lock().unwrap().pop_front().expect("no words");
        let slow = self.slow.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(slow) = slow {
                slow.acquire().await.unwrap().forget();
            }
            Ok(words.to_owned())
        })
    }

    fn speak(&self, text: String) -> BoxFuture<'static, Result<(u32, Vec<u8>), String>> {
        if self
            .broken
            .lock()
            .unwrap()
            .is_some_and(|b| text.contains(b))
        {
            return Box::pin(async { Err("no voice".to_owned()) });
        }
        if self
            .silent
            .lock()
            .unwrap()
            .is_some_and(|b| text.contains(b))
        {
            return Box::pin(async { Ok((8000, Vec::new())) });
        }
        self.spoken.lock().unwrap().push(text);
        Box::pin(async { Ok((8000, vec![1; 16_000])) })
    }
}

struct Phone {
    call: Arc<MediaCall>,
    a: Arc<PhoneAssistant>,
    deps: Arc<FakeDeps>,
    voice: Arc<Fake>,
    _out: mpsc::UnboundedReceiver<Out>,
}

impl Phone {
    /// A call whose turn "Tidy up" says `says`, then runs on.
    async fn tidying(says: &str) -> Self {
        let deps = Arc::new(FakeDeps {
            script: json!({ "turns": { "Tidy up": { "events": [
                { "type": "chat.delta", "sessionId": "s1", "userId": "u1",
                  "payload": { "agentId": "root", "iteration": 0, "delta": says, "spoken": true } },
                { "waitFor": "end" },
            ] } } }),
            ..FakeDeps::default()
        });
        let a = PhoneAssistant::new(
            "c1".into(),
            "u1".into(),
            "s1".into(),
            Some("en".into()),
            Arc::new(Arc::clone(&deps)),
        );
        deps.assistant.set(Arc::downgrade(&a)).ok();
        let voice = Arc::new(Fake::default());
        let (tx, out) = mpsc::unbounded_channel();
        let call = MediaCall::new(
            Arc::new(AppState::new(None, None).unwrap()),
            Arc::new(Arc::clone(&voice)),
            "c1".into(),
            700,
            true,
            "trouble".into(),
            Some(Arc::clone(&a)),
            tx,
        );
        let phone = Self {
            call,
            a,
            deps,
            voice,
            _out: out,
        };
        phone.say("Tidy up").await;
        logged(&phone.deps, 1).await;
        phone
    }

    /// `ms` of the caller's line: loud, or silent.
    async fn line(&self, loud: bool, ms: u64) {
        let frame = [if loud { 0x00 } else { 0xff }; 160];
        let frame = base64::engine::general_purpose::STANDARD.encode(frame);
        for _ in 0..ms / FRAME_MS {
            self.call.push_media(&frame);
            tokio::time::sleep(Duration::from_millis(FRAME_MS)).await;
        }
    }

    async fn say(&self, words: &'static str) {
        self.voice.words.lock().unwrap().push_back(words);
        self.line(true, 500).await;
        self.line(false, 900).await;
    }

    fn event(&self, kind: &str, id: &str) {
        self.a.on_event(&TurnEvent {
            kind: kind.into(),
            session_id: Some("s1".into()),
            user_id: Some("u1".into()),
            payload: json!({ "requestId": id, "toolName": id }),
        });
    }

    fn asked(&self, id: &str) -> usize {
        let line = format!("permission to use {id}");
        let spoken = self.voice.spoken.lock().unwrap();
        spoken.iter().filter(|s| s.contains(&line)).count()
    }

    /// Everything the host was asked for after the first turn.
    fn log(&self) -> Value {
        json!(self.deps.log.lock().unwrap()[1..])
    }

    /// The question is read out now, and a yes then answers it.
    async fn yes_answers(&self, id: &str) {
        self.line(false, 6000).await;
        self.say("yes").await;
        assert_eq!(self.log(), json!([["permission", id, true]]));
    }
}

/// The caller talks over a reply; the question comes up while what they said
/// is transcribed.
#[tokio::test(start_paused = true)]
async fn words_spoken_before_the_question_came_up_do_not_answer_it() {
    let phone = Phone::tidying("I will look at the files. That takes a while.").await;
    let slow = Arc::new(Semaphore::new(0));
    *phone.voice.slow.lock().unwrap() = Some(Arc::clone(&slow));
    phone.say("okay").await;
    phone.event("permission.request", "p1");
    phone.line(false, 100).await;
    slow.add_permits(9);
    phone.line(false, 100).await;
    assert_eq!(phone.log(), json!([]));
    assert_eq!(phone.asked("p1"), 1);
    phone.yes_answers("p1").await;
}

/// A noise ends the reply before a word of it was heard: a question that
/// comes up later is read out all the same.
#[tokio::test(start_paused = true)]
async fn a_question_after_a_noise_is_read_out() {
    let phone = Phone::tidying("").await;
    phone.line(true, 100).await;
    phone.line(false, 1000).await;
    phone.event("permission.request", "p1");
    phone.line(false, 100).await;
    assert_eq!(phone.asked("p1"), 1);
    phone.yes_answers("p1").await;
}

/// So is one that comes up when nobody reads a reply at all, and one whose
/// line a noise cut short.
#[tokio::test(start_paused = true)]
async fn a_question_cut_short_by_a_noise_is_read_out_again() {
    let phone = Phone::tidying("I will look at the files.").await;
    // Over the reply: it ends, and nothing was said.
    phone.line(true, 340).await;
    phone.voice.words.lock().unwrap().push_back("");
    phone.line(false, 1000).await;
    phone.event("permission.request", "p1");
    phone.line(false, 100).await;
    assert_eq!(phone.asked("p1"), 1);
    phone.voice.words.lock().unwrap().push_back("");
    phone.line(true, 340).await;
    phone.line(false, 1000).await;
    assert_eq!(phone.asked("p1"), 2);
    phone.yes_answers("p1").await;
}

/// The question is the last line of a reply that the caller interrupts.
#[tokio::test(start_paused = true)]
async fn a_question_queued_behind_an_interrupted_reply_is_not_answered() {
    let phone = Phone::tidying("I will look at the files. That takes a while.").await;
    phone.event("permission.request", "p1");
    phone.line(false, 100).await;
    phone.say("okay").await;
    assert_eq!(phone.log(), json!([]));
    assert_eq!(phone.asked("p1"), 1);
    phone.yes_answers("p1").await;
}

/// The question's line cannot be spoken: it was not asked, and is not tried
/// again until the caller says something.
#[tokio::test(start_paused = true)]
async fn a_question_that_could_not_be_spoken_is_not_answered() {
    let phone = Phone::tidying("").await;
    *phone.voice.broken.lock().unwrap() = Some("permission");
    phone.event("permission.request", "p1");
    phone.line(false, 3000).await;
    *phone.voice.broken.lock().unwrap() = None;
    phone.line(false, 3000).await;
    assert_eq!(phone.asked("p1"), 0);
    phone.say("yes").await;
    assert_eq!(phone.log(), json!([]));
    assert_eq!(phone.asked("p1"), 1);
    phone.yes_answers("p1").await;
}

/// A yes to a question that was answered in the app meanwhile is not a yes to
/// the next one.
#[tokio::test(start_paused = true)]
async fn a_yes_to_one_question_does_not_answer_the_next() {
    let phone = Phone::tidying("").await;
    phone.event("permission.request", "p1");
    phone.line(false, 6000).await;
    assert_eq!(phone.asked("p1"), 1);
    let slow = Arc::new(Semaphore::new(0));
    *phone.voice.slow.lock().unwrap() = Some(Arc::clone(&slow));
    phone.say("yes").await;
    phone.event("permission.resolved", "p1");
    phone.event("permission.request", "p3");
    slow.add_permits(9);
    phone.line(false, 100).await;
    assert_eq!(phone.log(), json!([]));
    assert_eq!(phone.asked("p3"), 1);
    phone.yes_answers("p3").await;
}

/// The caller answers the agent's own words while the question's line begins:
/// a yes before that line is read out again is not its answer.
#[tokio::test(start_paused = true)]
async fn a_yes_before_the_second_reading_does_not_answer_the_question() {
    let phone = Phone::tidying("Shall I also mail Tom?").await;
    phone.event("permission.request", "p1");
    phone.line(false, 900).await;
    // Heard 0.2 s into the line of p1, which is then read out again.
    phone.say("yes").await;
    assert_eq!(phone.asked("p1"), 2);
    phone.say("yes please").await;
    assert_eq!(phone.log(), json!([]));
    assert_eq!(phone.asked("p1"), 3);
    phone.yes_answers("p1").await;
}

/// The agent's own question runs straight into that of p1. The yes to the
/// first comes when the caller has heard "I need" of the second: it does not
/// allow p1, which is asked again.
#[tokio::test(start_paused = true)]
async fn a_yes_into_what_is_asked_does_not_answer_the_question() {
    let phone = Phone::tidying("Shall I also mail Tom?").await;
    phone.event("permission.request", "p1");
    phone.line(false, 1200).await;
    assert_eq!(phone.asked("p1"), 1);
    phone.say("yes").await;
    assert_eq!(phone.log(), json!([]));
    assert_eq!(phone.asked("p1"), 2);
    phone.yes_answers("p1").await;
}

/// How to answer need not have been read out.
#[tokio::test(start_paused = true)]
async fn a_yes_into_how_to_answer_answers_the_question() {
    let phone = Phone::tidying("").await;
    phone.event("permission.request", "p1");
    phone.line(false, 1500).await;
    phone.say("yes").await;
    assert_eq!(phone.asked("p1"), 1);
    assert_eq!(phone.log(), json!([["permission", "p1", true]]));
}

/// All of a long question counts, not its first sentence.
#[tokio::test(start_paused = true)]
async fn a_yes_into_a_long_question_does_not_answer_it() {
    let phone = Phone::tidying("").await;
    phone.a.on_event(&TurnEvent {
        kind: "agent.approval_required".into(),
        session_id: Some("s1".into()),
        user_id: Some("u1".into()),
        payload: json!({ "requestId": "a1", "question":
            "The trip to Rome costs 500 francs. The hotel by the river is extra. Shall I book both of them now?" }),
    });
    // Into the third sentence.
    phone.line(false, 2300).await;
    let spoken = phone.voice.spoken.lock().unwrap().clone();
    assert_eq!(spoken.len(), 4, "{spoken:?}");
    phone.say("yes").await;
    assert_eq!(phone.log(), json!([]));
    phone.line(false, 6000).await;
    phone.say("yes").await;
    assert_eq!(phone.log(), json!([["approval", "a1", true, "yes"]]));
}

/// The caller knows what is asked when only how to answer cannot be spoken.
#[tokio::test(start_paused = true)]
async fn a_question_whose_instruction_cannot_be_spoken_can_be_answered() {
    let phone = Phone::tidying("").await;
    *phone.voice.broken.lock().unwrap() = Some("Say yes");
    phone.event("permission.request", "p1");
    phone.yes_answers("p1").await;
    assert_eq!(phone.asked("p1"), 1);
}

/// An engine that returns no sound has asked nothing.
#[tokio::test(start_paused = true)]
async fn a_question_without_a_sound_is_not_answered() {
    let phone = Phone::tidying("").await;
    *phone.voice.silent.lock().unwrap() = Some("permission");
    phone.event("permission.request", "p1");
    phone.line(false, 3000).await;
    *phone.voice.silent.lock().unwrap() = None;
    phone.say("yes").await;
    assert_eq!(phone.log(), json!([]));
    phone.yes_answers("p1").await;
}

/// Who answers too early again and again is not asked for ever: the request
/// is refused, and they are told.
#[tokio::test(start_paused = true)]
async fn early_answers_end_in_a_refusal() {
    let phone = Phone::tidying("").await;
    phone.event("permission.request", "p1");
    phone.line(false, 200).await;
    for reading in 1..=3 {
        assert_eq!(phone.log(), json!([]));
        assert_eq!(phone.asked("p1"), reading);
        phone.say("yes").await;
    }
    assert_eq!(phone.log(), json!([["permission", "p1", false]]));
    phone.line(false, 9000).await;
    assert_eq!(phone.asked("p1"), 3);
    let spoken = phone.voice.spoken.lock().unwrap().join(" ");
    let told = spoken.matches("before I had finished asking").count();
    assert_eq!(told, 1, "{spoken}");
    assert_eq!(phone.log(), json!([["permission", "p1", false]]));
}
