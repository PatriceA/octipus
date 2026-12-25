//! What a session's records say about its work: the one reading behind the
//! desk (`GET /api/sessions/desk`) and the thread list
//! (`GET /api/companion/threads`). Each view keeps its own order of the facts.

/// The facts about one session.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Evidence<'a> {
    /// `sessions.status`.
    pub(crate) session: &'a str,
    /// A permission request or question waits for the owner.
    pub(crate) pending: bool,
    /// A worker of this process runs in the session.
    pub(crate) live: bool,
    /// `pipelines.status` of the session's pipeline.
    pub(crate) pipeline: Option<&'a str>,
    /// `agents.status` of the last run.
    pub(crate) run: Option<&'a str>,
    /// Titles of the plan's current and blocked step.
    pub(crate) current_step: Option<&'a str>,
    pub(crate) blocked_step: Option<&'a str>,
}

impl Evidence<'_> {
    pub(crate) fn owner_paused(&self) -> bool {
        self.session == "paused"
    }
    pub(crate) fn needs_answer(&self) -> bool {
        self.pending || self.pipeline == Some("awaiting_approval")
    }
    pub(crate) fn pipeline_held(&self) -> bool {
        matches!(self.pipeline, Some("paused" | "stopped"))
    }
    pub(crate) fn failed(&self) -> bool {
        self.pipeline == Some("failed")
            || self.session == "failed"
            || self.blocked_step.is_some()
            || self.run == Some("failed")
    }
    /// Stored as running; without a live worker that is unconfirmed.
    pub(crate) fn recorded_running(&self) -> bool {
        self.run == Some("running") || matches!(self.pipeline, Some("running" | "planning"))
    }
    pub(crate) fn run_stopped(&self) -> bool {
        self.run == Some("stopped")
    }

    /// The desk's order. `readable`: every observation could be read.
    pub(crate) fn desk(&self, readable: bool) -> Activity {
        if self.owner_paused() {
            Activity::SessionPaused
        } else if self.needs_answer() {
            Activity::NeedsAnswer
        } else if self.live {
            Activity::Live
        } else if !readable {
            Activity::Unreadable
        } else if self.pipeline_held() {
            Activity::PipelineHeld
        } else if self.failed() {
            Activity::Failed
        } else if self.recorded_running() {
            Activity::Unconfirmed
        } else if self.run_stopped() {
            Activity::RunStopped
        } else if self.run == Some("completed") || self.session == "completed" {
            Activity::Finished
        } else {
            Activity::Idle
        }
    }

    pub(crate) fn text(&self, activity: Activity) -> String {
        match activity {
            Activity::SessionPaused => "This session is paused.",
            Activity::NeedsAnswer => "A pending request needs your answer.",
            Activity::Live => self
                .current_step
                .unwrap_or("An agent is working in this session."),
            Activity::Unreadable => "Current activity could not be confirmed.",
            Activity::PipelineHeld => "The saved pipeline is paused or stopped.",
            Activity::Failed => self
                .blocked_step
                .unwrap_or("The last recorded work needs investigation."),
            Activity::Unconfirmed => "Saved work says running, but no live worker was confirmed.",
            Activity::RunStopped => "The last run stopped. Open the session for its reason.",
            Activity::Finished => "The last run finished. Its result is in the session.",
            Activity::Idle => "No active run is recorded.",
        }
        .to_owned()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    SessionPaused,
    NeedsAnswer,
    Live,
    Unreadable,
    PipelineHeld,
    Failed,
    Unconfirmed,
    RunStopped,
    Finished,
    Idle,
}

impl Activity {
    /// `deskStateSchema` (src/shared/workspace-desk.ts).
    pub(crate) fn desk_state(self) -> &'static str {
        match self {
            Self::SessionPaused | Self::PipelineHeld | Self::RunStopped => "paused",
            Self::NeedsAnswer => "needs_you",
            Self::Live => "working",
            Self::Unreadable | Self::Unconfirmed => "unknown",
            Self::Failed => "blocked",
            Self::Finished => "updated",
            Self::Idle => "idle",
        }
    }
}
