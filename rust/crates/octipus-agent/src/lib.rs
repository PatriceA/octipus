//! The agent runtime's core loop for the Rust backend: the root
//! `general`-role turn, the tool loop, history compaction, the input/output
//! guards and mid-run steering (`src/core/agent-worker.ts` and the modules it
//! calls), swarm delegation and the pipeline graph, the agent registry, the
//! root turn runner and the gateway event hub with its replay buffer. Not
//! wired to routes yet; the WebSocket gateway goes native in item c9764a53.

pub mod agent_manager;
pub mod classifier;
mod compaction;
pub mod companion_prompt;
pub mod companion_stage;
mod envelope;
mod guards;
pub mod handoff;
pub mod hub;
pub mod lane_setup;
pub mod lane_teardown;
mod model;
pub mod narration;
pub mod permissions;
pub mod persistence;
pub mod pipeline;
pub mod pipeline_budget;
pub mod pipeline_evidence;
pub mod pipeline_lanes;
pub mod pipeline_sched;
pub mod pipeline_scope;
pub mod pipeline_stops;
pub mod pipeline_walk;
pub mod prompt;
mod prompt_consts;
pub mod qa_gate;
pub mod repo_git;
pub mod root_turn;
mod runner;
pub mod service;
pub mod session_compaction;
pub mod session_workspace;
pub mod shown_media;
mod steering;
pub mod swarm;
pub mod text;
mod tool_errors;
pub mod tool_events;
pub mod trajectories;
pub mod turn_media;
pub mod variants;
pub mod work_plan;

pub use compaction::{
    AUTO_COMPACT_FILL, AUTO_COMPACT_TOKENS, CONTEXT_OVERFLOW_TRUNCATED_MARKER, CheckpointOptions,
    CheckpointSummary, CompactionOptions, DEFAULT_TOOL_OUTPUT_SOFT_CAP, FileOperations,
    SUMMARY_MAX_TOKENS, SUMMARY_MIN_TOKENS, SUMMARY_STRUCTURE, SummarizationPromptOptions,
    TOOL_OUTPUT_COMPACTION_FILL, build_summarization_prompt, calculate_total_tokens,
    compact_messages, compact_messages_with_summary, create_checkpoint_summary, create_llm_summary,
    create_summary_message, extract_file_operations, merge_file_operations, serialize_conversation,
    should_compact_tool_outputs, strip_signed_reasoning, summary_budget_tokens,
    summary_length_guidance, truncate_oldest_tool_outputs, truncate_tool_outputs_for_overflow,
};
pub use compaction::{PDF_PAGE_TOKENS, REPLAY_RECENT_IMAGES};
pub use envelope::{
    close_open_envelope, neutralize_delimiters, sanitize_source, splice_notice,
    truncate_keeping_envelope, wrap_untrusted,
};
pub use guards::{
    FAILURE_STREAK_NUDGE_AT, FAILURE_STREAK_STOP_AT, FailureStreak, GuardAction, InputGuardResult,
    OutputGuardResult, StreakVerdict, block_response, build_security_reminder, ensure_child_relay,
    guard_input, guard_output, strip_swarm_scaffolding,
};
pub use model::ChatModel;
pub use runner::{
    Agent, AgentError, LoopConfig, ModelCall, ProseSink, RunEnd, RunOutcome, Tool, ToolExecutor,
    ToolSink, UsageSink,
};
pub use steering::{SendFirst, SentFiles, SteerFiles, SteerLabel, Steering, UnreadSteer};
pub use tool_errors::ErrorClass;
pub use variants::Variants;
