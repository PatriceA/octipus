//! The Companion supervisor's background runtime (`src/core/companion/`):
//! the controller side of `CompanionDispatcher.tick`, run by
//! [`crate::companion_dispatch`] on the process that owns the background
//! topic. Each submodule is one package's seam; the signatures here are the
//! contract between them.

pub(crate) mod activation;
pub(crate) mod briefing;
pub(crate) mod decisions;
pub(crate) mod feedback;
pub(crate) mod lookaround;
pub(crate) mod maintenance;
pub(crate) mod maintenance_evidence;
pub(crate) mod observation;
pub(crate) mod quiet;
pub(crate) mod reports;
pub(crate) mod stalls;

/// An owner's personal Companion scope (Node's `Scope`).
#[derive(Debug, Clone)]
pub(crate) struct Scope {
    pub user_id: String,
    pub workspace_id: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use octipus_agent::classifier::Classification;
    use octipus_agent::service::compose::{ComposeInput, compose_root};

    /// The toolbox of a supervisor turn, as `compose_root` shows it.
    fn shown(tools: Option<&BTreeSet<String>>) -> BTreeSet<String> {
        let class = Classification::fixed("casual", 0.0);
        let root = std::env::temp_dir();
        let composed = compose_root(&ComposeInput {
            message: "check in",
            classification: &class,
            guard_flags: &[],
            output_mode: "inline",
            output_forced: false,
            spoken: false,
            closing: None,
            lite: false,
            local: true,
            variants: octipus_agent::Variants::default(),
            model: "m",
            context_window: None,
            session_context: &serde_json::json!({}),
            workspace_root: &root,
            persona_block: "",
            capabilities: &[],
            modules_on: &[],
            extra_context: "",
            plugin_sections: &[],
            workspace_instructions: "",
            workspace_repositories: "",
            selected_skills: "",
            companion_autonomy: tools.map(|_| "coordinate"),
            companion_tools: tools,
            now: chrono::Utc::now(),
        });
        composed.tools.into_iter().map(|t| t.name).collect()
    }

    #[test]
    fn a_supervisor_sessions_root_tools_are_exactly_the_controller_set() {
        for user_turn in [false, true] {
            let allowed: BTreeSet<String> =
                octipus_tools::companion::controller_tools("repair", true, user_turn)
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
            let got = shown(Some(&allowed));
            assert!(
                got.is_subset(&allowed),
                "{:?}",
                got.difference(&allowed).collect::<Vec<_>>()
            );
            // The recorded catalog serves every controller tool the port has a name for.
            for name in [
                "companion__list",
                "companion__update",
                "companion__verify_incident",
            ] {
                assert!(got.contains(name), "{name}");
            }
            assert_eq!(got.contains("companion__report"), !user_turn);
            assert_eq!(got.contains("companion__create"), user_turn);
            assert!(!got.contains("shell") && !got.contains("list_tools"));
        }
        let repair: BTreeSet<String> =
            octipus_tools::companion::controller_tools("repair", true, true)
                .into_iter()
                .map(str::to_owned)
                .collect();
        assert!(
            !shown(None).is_subset(&repair),
            "an ordinary root is not restricted"
        );
    }
}
