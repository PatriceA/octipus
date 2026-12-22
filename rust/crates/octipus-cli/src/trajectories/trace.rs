//! Full traces (one file per agent run, `traceVersion` 1) to the `tools` and
//! `rollout` formats.
//!
//! A trace holds each model request as the messages added since the previous
//! one, or as the whole list after a `reset` (compaction, truncated output,
//! changed system prompt). Replaying the requests rebuilds what the model
//! saw; the recorded responses say which of its replies the model gave in
//! this run.
//!
//! ## Only a reply the agent kept is a target
//!
//! The loop drops a reply when guidance arrives meanwhile, and the output
//! guard replaces some last ones. So a reply counts only when the trace
//! shows it was kept: the next request holds it, or the run's final response
//! is that reply. Where a compaction summarised the reply away the trace
//! cannot tell, and it is left out: a lost good example costs less than a
//! wrong target.
//!
//! ## `arguments` is an object, not a JSON string
//!
//! `OpenAI`'s API carries a call's `arguments` as a JSON string, but the
//! consumers here are chat templates, which render `arguments | tojson`: a
//! string would come out encoded twice, and the model would learn that. The
//! price is that every tool has other argument names and types, while an
//! Arrow column has one type. `datasets` reads such a column from JSONL as
//! its `Json` type, unchanged (checked with 5.2.0). Older versions merge all
//! arguments into one struct filled with `null`: strip those with TRL's
//! `remove_none_values` before training.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use octipus_agent::strip_swarm_scaffolding;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    ExportArgs, Format, Lines, Summary, Verification, is_copy, parse_time, scrub, scrub_arguments,
    scrub_json, write_line,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct ToolCall {
    id: String,
    name: String,
    arguments: Value,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    role: Role,
    content: String,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    reasoning: Option<String>,
}

impl Message {
    /// The same message, whether or not its reasoning was kept.
    fn same(&self, other: &Self) -> bool {
        self.role == other.role
            && self.content == other.content
            && self.tool_calls == other.tool_calls
            && self.tool_call_id == other.tool_call_id
    }

    /// As TRL and the chat templates read it. The ids stay as recorded: a
    /// redacted id would no longer connect a call to its result.
    fn export(&self) -> Value {
        let mut m = Map::new();
        m.insert(
            "role".into(),
            match self.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            }
            .into(),
        );
        if let Some(id) = &self.tool_call_id {
            m.insert("tool_call_id".into(), id.as_str().into());
        }
        if let Some(name) = &self.tool_name {
            m.insert("name".into(), name.as_str().into());
        }
        m.insert("content".into(), scrub(&self.content).into());
        if let Some(reasoning) = self.reasoning.as_deref().filter(|r| !r.is_empty()) {
            m.insert("reasoning_content".into(), scrub(reasoning).into());
        }
        if !self.tool_calls.is_empty() {
            let calls = self.tool_calls.iter().map(|c| {
                json!({
                    "id": c.id,
                    "type": "function",
                    "function": {"name": c.name, "arguments": scrub_arguments(&c.arguments)},
                })
            });
            m.insert("tool_calls".into(), calls.collect());
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Tool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    parameters: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    root_session_id: String,
    agent_id: String,
    parent_agent_id: Option<String>,
    channel: Option<String>,
    started_at: String,
    model: ModelInfo,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelInfo {
    name: String,
    model_id: String,
    adapter: Option<Adapter>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Adapter {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    weight: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Footer {
    ended_at: String,
    outcome: String,
    #[serde(default)]
    final_response: String,
    verification: Option<Verification>,
}

/// The lines after the header.
#[derive(Debug, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
enum Line {
    Tools {
        hash: String,
        tools: Vec<Tool>,
    },
    Request {
        step: u64,
        tools_hash: String,
        reset: bool,
        messages: Vec<Message>,
    },
    Response {
        step: u64,
        content: String,
        reasoning: Option<String>,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
    },
    Error {
        step: u64,
    },
    Footer(Footer),
}

/// Messages the model saw in one piece, ending with its last reply there.
#[derive(Debug)]
struct Stretch {
    messages: Vec<Message>,
    tools_hash: String,
    /// Index of the first reply the model gave in this stretch and that no
    /// earlier stretch holds as its own; assistant messages before it are
    /// history, some of them written under other tools.
    first_reply: usize,
}

/// The message list of a run, rebuilt request by request.
#[derive(Debug, Default)]
struct Replay {
    tools: HashMap<String, Vec<Tool>>,
    /// The list and tool set of the last request; `None` before the first.
    tools_hash: Option<String>,
    list: Vec<Message>,
    /// The step that still waits for its response or error.
    open_step: Option<u64>,
    /// The response to the last request.
    response: Option<Message>,
    /// This stretch's replies found in `list`: the index of the first and
    /// the index after the last.
    replies: Option<(usize, usize)>,
    stretches: Vec<Stretch>,
    /// Changes after the run's first reply; one before it only changes the
    /// prompt.
    rewritten: bool,
    tools_changed: bool,
    /// Why replies were left out, one entry each.
    left_out: Vec<&'static str>,
}

/// A line that breaks the trace contract.
struct Invalid;

impl Replay {
    fn apply(&mut self, line: Line) -> Result<(), Invalid> {
        match line {
            Line::Tools { hash, tools } => {
                self.tools.insert(hash, tools);
                Ok(())
            }
            Line::Request {
                step,
                tools_hash,
                reset,
                messages,
            } => self.request(step, &tools_hash, reset, messages),
            Line::Response {
                step,
                content,
                reasoning,
                tool_calls,
            } => {
                self.answered(step)?;
                // An empty reply teaches nothing: treated as no reply.
                if !content.trim().is_empty() || !tool_calls.is_empty() {
                    self.response = Some(Message {
                        role: Role::Assistant,
                        content,
                        tool_calls,
                        tool_call_id: None,
                        tool_name: None,
                        reasoning,
                    });
                }
                Ok(())
            }
            Line::Error { step } => self.answered(step),
            Line::Footer(_) => Err(Invalid),
        }
    }

    fn answered(&mut self, step: u64) -> Result<(), Invalid> {
        (self.open_step.take() == Some(step))
            .then_some(())
            .ok_or(Invalid)
    }

    fn request(
        &mut self,
        step: u64,
        tools_hash: &str,
        reset: bool,
        mut messages: Vec<Message>,
    ) -> Result<(), Invalid> {
        let Some(previous) = self.tools_hash.replace(tools_hash.to_owned()) else {
            // The first request has to give the complete list.
            if !reset || !self.tools.contains_key(tools_hash) {
                return Err(Invalid);
            }
            self.list = messages;
            self.open_step = Some(step);
            return Ok(());
        };
        if !self.tools.contains_key(tools_hash) {
            return Err(Invalid);
        }
        self.open_step = Some(step);
        // A complete list that only continues the old one changed nothing.
        let extends = !reset || messages.starts_with(&self.list);
        if !extends {
            self.rewritten |= self.replied();
            // An equal message of the history proves nothing, so there has
            // to be one more than before.
            if let Some(reply) = &self.response {
                let count = |list: &[Message]| list.iter().filter(|m| m.same(reply)).count();
                if count(&messages) <= count(&self.list) {
                    self.response = None;
                    self.left_out.push(COMPACTED_AWAY);
                }
            }
            self.close(&previous);
            self.list = messages;
            return Ok(());
        }
        if reset {
            messages.drain(..self.list.len());
        }
        // The agent took up the last response only if the list goes on with it.
        let taken = |reply: &Message| messages.first().is_some_and(|m| m.same(reply));
        self.response = self.response.take().filter(taken);
        if tools_hash != previous {
            // One example carries one tool set, so the stretch ends here. The
            // next one repeats these messages as its history, which is what
            // the model was shown together with the new tools.
            self.tools_changed |= self.replied();
            self.close(&previous);
        } else if self.response.take().is_some() {
            let at = self.list.len();
            let first = self.replies.map_or(at, |(first, _)| first);
            self.replies = Some((first, at + 1));
        }
        self.list.append(&mut messages);
        Ok(())
    }

    /// The run has a reply, or one that may have been kept.
    fn replied(&self) -> bool {
        self.response.is_some() || self.replies.is_some() || !self.stretches.is_empty()
    }

    /// Why the run has no stretch.
    fn no_reply(&self) -> &'static str {
        self.left_out.last().copied().unwrap_or(NO_REPLY)
    }

    /// End the run. Its last reply is a target when it became the final
    /// response, give or take what the agent does to a kept one: it removes
    /// echoed `collect_children` markup and appends the sources. The output
    /// guard's refusal, a stop or an error message is another text, also when
    /// the reply opens with the same words. A reply with tool calls is never
    /// the last word: the agent ran them and did not get to the next request,
    /// or ignored them because its tools were off.
    fn finish(&mut self, final_response: &str) {
        let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(mut reply) = self.response.take() {
            reply.content = strip_swarm_scaffolding(&reply.content);
            let (said, answer) = (words(&reply.content), words(final_response));
            let kept = answer
                .strip_prefix(&said)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(" _Sources: "));
            if reply.tool_calls.is_empty() && !said.is_empty() && kept {
                self.response = Some(reply);
            } else {
                self.left_out.push(NOT_THE_ANSWER);
            }
        }
        if let Some(hash) = self.tools_hash.take() {
            self.close(&hash);
        }
    }

    /// End the stretch at its last reply. Nothing after a failed or stopped
    /// last step is kept, and a stretch without a reply yields nothing.
    fn close(&mut self, tools_hash: &str) {
        let mut messages = self.list.clone();
        let replies = self.replies.take();
        let mut first_reply = match (self.response.take(), replies) {
            (Some(response), replies) => {
                messages.push(response);
                replies.map_or(messages.len() - 1, |(first, _)| first)
            }
            (None, Some((first, end))) => {
                messages.truncate(end);
                first
            }
            (None, None) => return,
        };
        // After a failed step the next stretch can hold all of the previous one.
        // Its replies are then this one's.
        let repeated = self.stretches.pop_if(|last| {
            last.tools_hash == tools_hash
                && last.messages.len() <= messages.len()
                && last.messages.iter().zip(&messages).all(|(a, b)| a.same(b))
        });
        if let Some(last) = repeated {
            first_reply = last.first_reply;
        }
        self.stretches.push(Stretch {
            messages,
            tools_hash: tools_hash.to_owned(),
            first_reply,
        });
    }
}

/// Why a trace gives no replay.
enum Rejected {
    Filtered,
    Incomplete,
    /// The number of the offending line.
    Malformed(usize),
    UnknownVersion,
    Unreadable(io::Error),
}

struct Run {
    header: Header,
    footer: Footer,
    replay: Replay,
}

/// Read one trace. A run the header already rules out is not read further.
fn read(args: &ExportArgs, path: &Path) -> Result<Run, Rejected> {
    let mut lines = Lines::open(path).map_err(Rejected::Unreadable)?;
    let Some(first) = lines.next() else {
        return Err(Rejected::Incomplete);
    };
    let (number, first) = first.map_err(Rejected::Unreadable)?;
    // A broken line that nothing follows is a recording that was cut off.
    let broken = |lines: &mut Lines, number: usize| match lines.next() {
        None => Rejected::Incomplete,
        Some(Err(err)) => Rejected::Unreadable(err),
        Some(Ok(_)) => Rejected::Malformed(number),
    };
    let Ok(head) = serde_json::from_slice::<Value>(&first) else {
        return Err(broken(&mut lines, number));
    };
    if head["type"] != "header" {
        return Err(Rejected::Malformed(number));
    }
    if head["traceVersion"] != 1 {
        return Err(Rejected::UnknownVersion);
    }
    let header: Header = serde_json::from_value(head).map_err(|_| Rejected::Malformed(number))?;
    let started = parse_time(&header.started_at).map_err(|_| Rejected::Malformed(number))?;
    let model = &header.model;
    if !args.wants_start(started)
        || args
            .model
            .as_ref()
            .is_some_and(|m| *m != model.name && *m != model.model_id)
    {
        return Err(Rejected::Filtered);
    }
    let mut replay = Replay::default();
    while let Some(line) = lines.next() {
        let (number, line) = line.map_err(Rejected::Unreadable)?;
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            return Err(broken(&mut lines, number));
        };
        match serde_json::from_value(value).map_err(|_| Rejected::Malformed(number))? {
            Line::Footer(footer) => {
                // The footer is the last line.
                return match lines.next() {
                    None => Ok(Run {
                        header,
                        footer,
                        replay,
                    }),
                    Some(Err(err)) => Err(Rejected::Unreadable(err)),
                    Some(Ok((number, _))) => Err(Rejected::Malformed(number)),
                };
            }
            line => replay
                .apply(line)
                .map_err(|Invalid| Rejected::Malformed(number))?,
        }
    }
    Err(Rejected::Incomplete)
}

/// Export the traces in `files` (one day's, by name).
pub(super) fn export(
    args: &ExportArgs,
    files: &[PathBuf],
    summary: &mut Summary,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    for (i, path) in files.iter().enumerate() {
        if i > 0 && is_copy(&files[i - 1], path) {
            continue;
        }
        summary.files += 1;
        let run = read(args, path);
        if let Err(Rejected::Unreadable(err)) = &run {
            summary.unreadable(path, err);
            continue;
        }
        summary.scanned += 1;
        let mut run = match run {
            Ok(run) => run,
            Err(rejected) => {
                match rejected {
                    Rejected::Filtered => summary.filtered += 1,
                    Rejected::Incomplete => summary.incomplete += 1,
                    Rejected::Malformed(line) => summary.malformed(path, line),
                    Rejected::UnknownVersion => summary.skip("unknown traceVersion"),
                    Rejected::Unreadable(_) => {}
                }
                continue;
            }
        };
        let verification = run.footer.verification.unwrap_or_default();
        if !args.wants_end(&run.footer.outcome, verification) {
            summary.filtered += 1;
            continue;
        }
        run.replay.finish(&run.footer.final_response);
        let examples = match args.format {
            Format::Rollout => rollout(&run, verification).map(|e| vec![e]),
            _ => tools(&run, verification),
        };
        match examples {
            Err(reason) => summary.skip(reason),
            Ok(examples) => {
                for example in &examples {
                    write_line(out, example)?;
                }
                for reason in &run.replay.left_out {
                    *summary.left_out.entry(reason).or_default() += 1;
                }
                summary.exported += 1;
                summary.examples += examples.len();
            }
        }
    }
    Ok(())
}

const NO_REPLY: &str = "no assistant reply";
const COMPACTED_AWAY: &str = "reply not in the rewritten context: discarded or summarised";
pub(super) const NOT_THE_ANSWER: &str =
    "last reply is not the final response: replaced by the output guard, discarded or cut short";

fn meta(run: &Run, verification: Verification) -> Value {
    let h = &run.header;
    json!({
        "rootSessionId": h.root_session_id,
        "agentId": h.agent_id,
        "parentAgentId": h.parent_agent_id,
        "outcome": run.footer.outcome,
        "model": h.model.name,
        "adapter": h.model.adapter,
        "startedAt": h.started_at,
        "endedAt": run.footer.ended_at,
        "verified": verification.verified(),
        "channel": h.channel,
    })
}

fn messages(list: &[Message]) -> Value {
    list.iter().map(Message::export).collect()
}

/// The `tools` column: the tool set `stretch` ran with.
fn tool_schemas(run: &Run, stretch: &Stretch) -> Value {
    let tools = run.replay.tools.get(&stretch.tools_hash);
    let schema = |t: &Tool| {
        json!({
            "type": "function",
            "function": {
                "name": t.name,
                "description": scrub(&t.description),
                "parameters": scrub_json(&t.parameters),
            },
        })
    };
    tools.into_iter().flatten().map(schema).collect()
}

/// `tools`: one example per stretch. `meta.firstReply` tells the targets from
/// the history: a later stretch, and a later turn of the session, repeats
/// replies that are another example's targets.
fn tools(run: &Run, verification: Verification) -> Result<Vec<Value>, &'static str> {
    if run.replay.stretches.is_empty() {
        return Err(run.replay.no_reply());
    }
    let example = |stretch: &Stretch| {
        let mut meta = meta(run, verification);
        meta["firstReply"] = stretch.first_reply.into();
        json!({
            "messages": messages(&stretch.messages),
            "tools": tool_schemas(run, stretch),
            "meta": meta,
        })
    };
    Ok(run.replay.stretches.iter().map(example).collect())
}

/// `rollout`: the run as prompt and completion. A run whose context was
/// rewritten or whose tools changed is skipped: no single prompt and
/// completion is what the model saw. So is one whose last reply was left out:
/// the checks judged another ending.
fn rollout(run: &Run, verification: Verification) -> Result<Value, &'static str> {
    let replay = &run.replay;
    if replay.rewritten {
        return Err("context rewritten during the run (compaction or an edited earlier message)");
    }
    if replay.tools_changed {
        return Err("tool set changed during the run");
    }
    if let Some(reason) = replay.left_out.last() {
        return Err(reason);
    }
    let stretch = replay.stretches.first().ok_or(NO_REPLY)?;
    let (prompt, completion) = stretch.messages.split_at(stretch.first_reply);
    if !prompt.iter().any(|m| m.role == Role::User) {
        return Err("no user message before the first reply");
    }
    Ok(json!({
        "prompt": messages(prompt),
        "completion": messages(completion),
        "tools": tool_schemas(run, stretch),
        "reward_inputs": {
            "verified": verification.verified(),
            "checks": verification.checks,
            "failed": verification.failed,
            "toolCalls": completion.iter().map(|m| m.tool_calls.len()).sum::<usize>(),
        },
        "meta": meta(run, verification),
    }))
}
