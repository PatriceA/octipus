//! The spans Octipus exports over OTLP (docs/OBSERVABILITY.md, "Tracing").
//!
//! Every exported span is a `tracing` span on [`TARGET`], made by one of the
//! constructors below. The export layer sees that target only, and the log
//! layers skip it, so a span never shows up in a log line and a log line never
//! becomes a span event. The constructors declare a fixed set of fields, all
//! from [`SPAN_ATTRIBUTE_KEYS`] (plus the `otel.*` fields the exporter turns
//! into the span's name, kind and status): no call site can attach anything
//! else. Spans carry ids, names, counts, durations, status and an error class,
//! never a prompt, completion, message, tool argument or result, path,
//! header, secret or token.
//!
//! While tracing is off no subscriber is interested in [`TARGET`], so these
//! spans are disabled and cost next to nothing.

use tracing::Span;
use tracing::field::Empty;

/// The `tracing` target of every exported span.
pub const TARGET: &str = "octipus::otel";

/// The attributes a span may carry: the closed list of Node's
/// `SPAN_ATTRIBUTE_KEYS` (src/core/tracing.ts at v0.8.0).
pub const SPAN_ATTRIBUTE_KEYS: [&str; 37] = [
    // Inbound and outbound HTTP (OpenTelemetry semantic conventions).
    "http.request.method",
    "http.route",
    "http.response.status_code",
    "url.path",
    "url.scheme",
    "server.address",
    "error.type",
    // A turn.
    "octipus.run_id",
    "octipus.session_id",
    "octipus.channel",
    "octipus.trigger",
    "octipus.outcome",
    "octipus.topic",
    // Agents.
    "octipus.agent.id",
    "octipus.agent.role",
    "octipus.agent.depth",
    "octipus.agent.parent_id",
    "octipus.agent.planned",
    "octipus.agent.child_status",
    // Pipelines.
    "octipus.pipeline.id",
    "octipus.pipeline.node_key",
    "octipus.pipeline.stage_kind",
    "octipus.pipeline.stage_type",
    // Model calls (GenAI semantic conventions, counts and names only).
    "gen_ai.operation.name",
    "gen_ai.provider.name",
    "gen_ai.request.model",
    "gen_ai.response.model",
    "gen_ai.usage.input_tokens",
    "gen_ai.usage.output_tokens",
    "gen_ai.usage.cache_read.input_tokens",
    "octipus.llm.streaming",
    "octipus.llm.request_type",
    "octipus.llm.usage_estimated",
    // Tool calls.
    "gen_ai.tool.name",
    "gen_ai.tool.call.id",
    "octipus.tool.id",
    // Delivery.
    "octipus.channel.attachments",
];

/// The fields the exporter reads for the span itself, not as attributes.
pub const SPAN_META_FIELDS: [&str; 3] = ["otel.name", "otel.kind", "otel.status_code"];

/// Is `key` an attribute a span may carry?
#[must_use]
pub fn is_span_attribute(key: &str) -> bool {
    SPAN_ATTRIBUTE_KEYS.contains(&key)
}

/// Ids and names are short; anything longer is cut, as Node does.
const MAX_VALUE: usize = 256;

/// A value cut to [`MAX_VALUE`] characters, on a character boundary.
#[must_use]
pub fn short(value: &str) -> &str {
    match value.char_indices().nth(MAX_VALUE) {
        Some((at, _)) => &value[..at],
        None => value,
    }
}

/// An error class safe to export: an identifier, or an HTTP status code
/// (`503`), never a message.
#[must_use]
pub fn error_type(class: &str) -> &str {
    if class.len() == 3 && class.bytes().all(|b| b.is_ascii_digit()) {
        return class;
    }
    let ok = !class.is_empty()
        && class.len() <= 64
        && class
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && class
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.'));
    if ok { class } else { "Error" }
}

/// Mark `span` failed with the class `class` (never a message).
pub fn fail(span: &Span, class: &str) {
    span.record("otel.status_code", "ERROR");
    span.record("error.type", error_type(class));
}

/// What a log line may show of an unmatched path: the token segment of a
/// capability link (a public media, calendar feed, invite or form link)
/// replaced, as Node's
/// `redactUrlForLog` does (`PATH_TOKEN_RE`). Spans never carry the query.
#[must_use]
pub fn redact_path(path: &str) -> String {
    // The guest API's routes carry no token; anything else under
    // `/api/guest/` is a tab opened on 0.9.0, with its link's token.
    if matches!(path, "/api/guest/session" | "/api/guest/messages") {
        return path.to_owned();
    }
    for prefix in [
        "/api/media/public/",
        "/api/feeds/calendar/",
        "/api/invites/",
        "/api/forms/",
        "/api/guest/",
    ] {
        if let Some(rest) = path.strip_prefix(prefix) {
            let tail = rest.find('/').map_or("", |at| &rest[at..]);
            if rest.len() > tail.len() {
                return format!("{prefix}[REDACTED]{tail}");
            }
        }
    }
    path.to_owned()
}

/// `<METHOD> <route>`: a request to the application, server kind. A request
/// that matched no route records its (redacted) path instead and is named by
/// its method alone.
#[must_use]
pub fn http_server(method: &str, route: Option<&str>, path: &str, scheme: &str) -> Span {
    let path = redact_path(path.split('?').next().unwrap_or_default());
    let name = match route {
        Some(route) => format!("{method} {}", short(route)),
        None => method.to_owned(),
    };
    tracing::info_span!(
        target: TARGET,
        "http.server",
        otel.name = %name,
        otel.kind = "server",
        otel.status_code = Empty,
        http.request.method = %method,
        http.route = route.map(short),
        url.path = route.is_none().then(|| short(&path)),
        url.scheme = %scheme,
        http.response.status_code = Empty,
        error.type = Empty,
    )
}

/// The status a server span answered; a 5xx marks it failed with the status
/// as its class.
pub fn record_server_status(span: &Span, status: u16) {
    span.record("http.response.status_code", u64::from(status));
    if status >= 500 {
        fail(span, &status.to_string());
    }
}

/// `agent.run`: one orchestrated turn, rooms included (a room turn has no
/// run id).
#[must_use]
pub fn agent_run(
    run_id: Option<&str>,
    session_id: &str,
    channel: &str,
    trigger: &str,
    topic: Option<&str>,
) -> Span {
    tracing::info_span!(
        target: TARGET,
        "agent.run",
        otel.name = "agent.run",
        otel.kind = "internal",
        otel.status_code = Empty,
        octipus.run_id = run_id.map(short),
        octipus.session_id = short(session_id),
        octipus.channel = short(channel),
        octipus.trigger = short(trigger),
        octipus.topic = topic.map(short),
        octipus.outcome = Empty,
        error.type = Empty,
    )
}

/// The run id and topic of a turn, once its run is set up.
pub fn record_turn(span: &Span, run_id: Option<&str>, topic: Option<&str>) {
    if let Some(run_id) = run_id {
        span.record("octipus.run_id", short(run_id));
    }
    if let Some(topic) = topic {
        span.record("octipus.topic", short(topic));
    }
}

/// How a turn ended (`success`, `error`, `cancelled`, …).
pub fn record_outcome(span: &Span, outcome: &str) {
    span.record("octipus.outcome", short(outcome));
}

/// `agent.child`: a child agent spawn.
#[must_use]
pub fn agent_child(parent_id: &str, role: &str, depth: u64, planned: bool) -> Span {
    tracing::info_span!(
        target: TARGET,
        "agent.child",
        otel.name = "agent.child",
        otel.kind = "internal",
        otel.status_code = Empty,
        octipus.agent.parent_id = short(parent_id),
        octipus.agent.role = short(role),
        octipus.agent.depth = depth,
        octipus.agent.planned = planned,
        octipus.agent.child_status = Empty,
        error.type = Empty,
    )
}

/// The status a child ended with.
pub fn record_child_status(span: &Span, status: &str) {
    span.record("octipus.agent.child_status", short(status));
}

/// `pipeline.run`: a pipeline walk.
#[must_use]
pub fn pipeline_run(pipeline_id: &str, session_id: &str) -> Span {
    tracing::info_span!(
        target: TARGET,
        "pipeline.run",
        otel.name = "pipeline.run",
        otel.kind = "internal",
        otel.status_code = Empty,
        octipus.pipeline.id = short(pipeline_id),
        octipus.session_id = short(session_id),
        error.type = Empty,
    )
}

/// `pipeline.stage`: one node visit (a step, a loop head, human input).
#[must_use]
pub fn pipeline_stage(pipeline_id: &str, node_key: &str, kind: &str, stage_type: &str) -> Span {
    tracing::info_span!(
        target: TARGET,
        "pipeline.stage",
        otel.name = "pipeline.stage",
        otel.kind = "internal",
        otel.status_code = Empty,
        octipus.pipeline.id = short(pipeline_id),
        octipus.pipeline.node_key = short(node_key),
        octipus.pipeline.stage_kind = short(kind),
        octipus.pipeline.stage_type = short(stage_type),
        error.type = Empty,
    )
}

/// `chat <model>`: one model call, streaming or not, client kind.
#[must_use]
pub fn chat(provider: &str, model: &str, streaming: bool, request_type: Option<&str>) -> Span {
    tracing::info_span!(
        target: TARGET,
        "gen_ai.chat",
        otel.name = %format!("chat {}", short(model)),
        otel.kind = "client",
        otel.status_code = Empty,
        gen_ai.operation.name = "chat",
        gen_ai.provider.name = short(provider),
        gen_ai.request.model = short(model),
        gen_ai.response.model = Empty,
        gen_ai.usage.input_tokens = Empty,
        gen_ai.usage.output_tokens = Empty,
        gen_ai.usage.cache_read.input_tokens = Empty,
        octipus.llm.streaming = streaming,
        octipus.llm.request_type = request_type.map(short),
        octipus.llm.usage_estimated = Empty,
        error.type = Empty,
    )
}

/// What a model call used.
pub struct ChatUsage<'a> {
    pub response_model: Option<&'a str>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    /// The provider reported no usage; the counts are estimates.
    pub estimated: bool,
}

/// Record a model call's answer: the model that answered and its tokens.
pub fn record_chat_usage(span: &Span, usage: &ChatUsage<'_>) {
    if let Some(model) = usage.response_model {
        span.record("gen_ai.response.model", short(model));
    }
    span.record("gen_ai.usage.input_tokens", usage.input_tokens);
    span.record("gen_ai.usage.output_tokens", usage.output_tokens);
    if let Some(cached) = usage.cache_read_tokens {
        span.record("gen_ai.usage.cache_read.input_tokens", cached);
    }
    if usage.estimated {
        span.record("octipus.llm.usage_estimated", true);
    }
}

/// `execute_tool <name>`: one tool call an agent makes.
#[must_use]
pub fn execute_tool(
    name: &str,
    call_id: Option<&str>,
    tool_id: Option<&str>,
    agent_id: &str,
    role: &str,
) -> Span {
    tracing::info_span!(
        target: TARGET,
        "gen_ai.execute_tool",
        otel.name = %format!("execute_tool {}", short(name)),
        otel.kind = "internal",
        otel.status_code = Empty,
        gen_ai.operation.name = "execute_tool",
        gen_ai.tool.name = short(name),
        gen_ai.tool.call.id = call_id.map(short),
        octipus.tool.id = tool_id.map(short),
        octipus.agent.id = short(agent_id),
        octipus.agent.role = short(role),
        error.type = Empty,
    )
}

/// `channel.deliver`: one message sent out on a channel, client kind. The
/// channel type only, never its id (a phone number on `WhatsApp`).
#[must_use]
pub fn channel_deliver(channel: &str, attachments: u64) -> Span {
    tracing::info_span!(
        target: TARGET,
        "channel.deliver",
        otel.name = "channel.deliver",
        otel.kind = "client",
        otel.status_code = Empty,
        octipus.channel = short(channel),
        octipus.channel.attachments = attachments,
        error.type = Empty,
    )
}

/// `webhook.deliver`: a hook's webhook request, client kind. The receiving
/// host only: a webhook URL's path is often its secret.
#[must_use]
pub fn webhook_deliver(method: &str, host: &str, scheme: &str) -> Span {
    tracing::info_span!(
        target: TARGET,
        "webhook.deliver",
        otel.name = "webhook.deliver",
        otel.kind = "client",
        otel.status_code = Empty,
        http.request.method = %method,
        server.address = short(host),
        url.scheme = %scheme,
        http.response.status_code = Empty,
        error.type = Empty,
    )
}

/// The status a client span got back; a 4xx or 5xx marks it failed.
pub fn record_client_status(span: &Span, status: u16) {
    span.record("http.response.status_code", u64::from(status));
    if status >= 400 {
        fail(span, &status.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt as _;

    fn fields(span: &Span) -> Vec<String> {
        span.metadata()
            .expect("an enabled span")
            .fields()
            .iter()
            .map(|f| f.name().to_owned())
            .collect()
    }

    #[test]
    fn every_span_field_is_an_allowed_attribute() {
        let subscriber = tracing_subscriber::registry().with(tracing_subscriber::fmt::layer());
        tracing::subscriber::with_default(subscriber, || {
            let spans = [
                http_server("GET", Some("/api/x/:id"), "/api/x/1", "http"),
                agent_run(Some("run_1"), "s", "webchat", "user", Some("everyday")),
                agent_child("p", "coding", 1, false),
                pipeline_run("p", "s"),
                pipeline_stage("p", "n0", "step", "coding"),
                chat("openai", "gpt", false, Some("agent")),
                execute_tool("read_file", Some("c"), Some("t"), "a", "general"),
                channel_deliver("telegram", 2),
                webhook_deliver("POST", "example.com", "https"),
            ];
            for span in &spans {
                assert_eq!(span.metadata().unwrap().target(), TARGET);
                for name in fields(span) {
                    assert!(
                        is_span_attribute(&name) || SPAN_META_FIELDS.contains(&name.as_str()),
                        "{name}"
                    );
                }
            }
        });
    }

    #[test]
    fn capability_tokens_never_leave_in_a_path() {
        assert_eq!(redact_path("/api/forms/abc123"), "/api/forms/[REDACTED]");
        assert_eq!(
            redact_path("/api/feeds/calendar/secret.ics"),
            "/api/feeds/calendar/[REDACTED]"
        );
        assert_eq!(
            redact_path("/api/media/public/tok/file.png"),
            "/api/media/public/[REDACTED]/file.png"
        );
        // A tab opened on 0.9.0 still asks with the token in the path.
        assert_eq!(redact_path("/api/guest/tok"), "/api/guest/[REDACTED]");
        assert_eq!(
            redact_path("/api/guest/tok/messages"),
            "/api/guest/[REDACTED]/messages"
        );
        assert_eq!(redact_path("/api/guest/session"), "/api/guest/session");
        assert_eq!(redact_path("/api/guest/messages"), "/api/guest/messages");
        assert_eq!(redact_path("/api/invites/"), "/api/invites/");
        assert_eq!(redact_path("/api/sessions/1"), "/api/sessions/1");
    }

    #[test]
    fn error_classes_and_long_values() {
        assert_eq!(error_type("ClassifiedError"), "ClassifiedError");
        assert_eq!(error_type("503"), "503");
        assert_eq!(error_type("50311"), "Error");
        assert_eq!(error_type("No such file: /etc/secret"), "Error");
        assert_eq!(error_type(""), "Error");
        let long = "x".repeat(300);
        assert_eq!(short(&long).len(), 256);
        assert_eq!(short("é".repeat(300).as_str()).chars().count(), 256);
    }
}
