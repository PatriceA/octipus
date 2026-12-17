//! `getHookSuggestions(userId)` (src/hooks/suggestions.ts): hook templates
//! for the integrations the user has.

use serde_json::{Value, json};

use crate::oauth::OAuthManager;
use crate::pipeline::Native;
use crate::routes::channels::registry;
use crate::routes::tool_registry;

#[allow(clippy::too_many_arguments)]
fn suggestion(
    id: &str,
    name: &str,
    description: &str,
    category: &str,
    integration: &str,
    cron: &str,
    prompt: impl Into<String>,
    extra: Value,
) -> Value {
    let mut action =
        json!({ "agentPrompt": prompt.into(), "orchestrated": true, "notifyRoot": true });
    if let (Some(a), Value::Object(e)) = (action.as_object_mut(), extra) {
        a.extend(e);
    }
    json!({
        "id": id, "name": name, "description": description, "category": category,
        "integration": integration, "trigger": "schedule",
        "triggerConfig": { "cronExpression": cron }, "action": "spawn_agent", "actionConfig": action,
    })
}

/// Whether the user has a usable token of `provider` (a failure counts as none).
async fn has_token(native: &Native, user: &str, provider: &str) -> bool {
    let Ok(keys) = native.vault_keys().await else {
        return false;
    };
    match OAuthManager::new(native.db.clone(), keys)
        .valid_token_for(user, provider, None)
        .await
    {
        Ok(token) => token.is_some(),
        Err(err) => {
            tracing::error!(?err, "silent failure in suggestions");
            false
        }
    }
}

/// The suggestions, in Node's order.
#[allow(clippy::too_many_lines)] // one entry per template
pub(crate) async fn get_hook_suggestions(native: &Native, user: &str) -> Vec<Value> {
    let has_google = has_token(native, user, "google").await;
    let has_microsoft = has_token(native, user, "microsoft").await;
    let has_telegram = registry::get("telegram").is_some_and(|c| c.connected());
    let has_email = has_google || has_microsoft;
    let has_calendar = has_email;
    let email_provider = if has_google { "Gmail" } else { "Outlook" };
    let calendar_provider = if has_google {
        "Google Calendar"
    } else {
        "Outlook Calendar"
    };
    let mail_integration = if has_google { "google" } else { "microsoft" };
    let inbox_on = tool_registry::enabled_modules(native)
        .await
        .contains("inbox");
    let cal_line = if has_calendar {
        format!("3. Tomorrow's calendar preview from {calendar_provider}")
    } else {
        String::new()
    };
    let email_line = if has_email {
        "4. Any important emails that still need a response"
    } else {
        ""
    };
    let mut out = Vec::new();
    if has_telegram {
        out.extend([suggestion(
            "evening-recap",
            "Evening Recap",
            "End-of-day summary at 6 PM: what happened today, pending tasks, tomorrow preview",
            "daily-briefing",
            "telegram",
            "0 18 * * 1-5",
            format!(
                "Generate my evening recap for today. Include:
1. Summary of agent activity today — what tasks were completed
2. Any pending items or follow-ups from today's conversations
{cal_line}
{email_line}

Keep it brief and actionable. Highlight anything that needs attention tomorrow."
            ),
            json!({}),
        )]);
    }
    if has_email && inbox_on {
        out.extend([
            suggestion("email-triage", "Email Triage (Every 30 min)", "Check for new emails, classify by urgency, flag important ones, summarize", "email", mail_integration, "*/30 * * * *", format!("Check {email_provider} for new unread emails. For each email:
1. Classify urgency: URGENT (needs response today), IMPORTANT (this week), FYI (informational), SKIP (spam/newsletters)
2. For URGENT and IMPORTANT: summarize the key ask and suggest a brief reply
3. For newsletters and promotions: just note the sender and subject

Use the email processor tool with batch processing. Present results grouped by urgency level."), json!({"module": "inbox"})),
            suggestion("email-cleanup", "Weekly Email Cleanup", "Sunday evening cleanup: archive old read emails, flag newsletters for unsubscribe", "email", mail_integration, "0 20 * * 0", format!("Perform a weekly email cleanup on {email_provider}:
1. Find read emails older than 7 days that haven't been starred/flagged — list them for archiving
2. Identify recurring newsletter/promotional senders — list which ones I haven't opened in 2+ weeks
3. Find any emails with attachments I might need to save
4. Give me a summary: total unread, total processed, recommended actions

Use the email processor tool to iterate through emails in batches. Report what you'd recommend archiving or unsubscribing from — don't take action without confirmation."), json!({"module": "inbox"})),
        ]);
    }
    if has_email {
        out.extend([
            suggestion("email-digest", "Daily Email Digest", "Morning digest of overnight emails — summarize what came in while you slept", "email", mail_integration, "0 7 * * *", format!("Check {email_provider} for all emails received in the last 12 hours. Summarize them as a digest:
- Group by sender or topic
- Highlight anything that needs immediate attention
- Note any calendar invites or meeting changes
- Skip obvious spam and marketing unless it's from a service I use

Keep the digest scannable — 2-3 sentences per email max."), json!({})),
        ]);
    }
    if has_calendar {
        out.extend([
            suggestion("calendar-daily", "Daily Schedule", "Morning overview of today's meetings and events at 8:30 AM", "calendar", mail_integration, "30 8 * * 1-5", format!("Get today's calendar events from {calendar_provider}. Present as a clean schedule:
- Time, title, location (if any), attendees
- Highlight any conflicts or back-to-back meetings
- Note any prep needed (e.g., \"Review PR before standup\")
- Show free time blocks if any"), json!({})),
            suggestion("calendar-weekly-prep", "Weekly Schedule Prep", "Sunday evening preview of the week ahead — meetings, deadlines, free blocks", "calendar", mail_integration, "0 19 * * 0", format!("Get my calendar events for the upcoming week (Monday to Friday) from {calendar_provider}. Present:
1. Day-by-day overview of meetings and events
2. Busiest day and lightest day
3. Any conflicts or double-bookings
4. Suggested focus/deep-work blocks in free time
5. Any deadlines or important dates this week"), json!({})),
        ]);
    }
    out.extend([
            suggestion("dev-daily-standup", "Dev Standup Prep", "Morning standup prep: git activity, open PRs, recent commits, and blockers", "developer", "system", "45 8 * * 1-5", "Prepare my daily standup summary. Check the workspace and git:
1. What I worked on yesterday — list recent git commits from the last 24 hours
2. What I'm working on today — check any in-progress branches or uncommitted changes
3. Any blockers — failing tests, build errors, or unresolved merge conflicts
4. Check git status for any uncommitted work

Format as a standup-ready summary I can paste directly.", json!({})),
            suggestion("dev-code-review", "Code Review Check", "Check for open PRs waiting for review and summarize changes", "developer", "system", "0 10,14 * * 1-5", "Check for code review tasks:
1. List any open pull requests in the workspace repositories using git/github tools
2. For each PR: show title, author, files changed, and a brief summary of what it does
3. Flag any PRs that have been open for more than 2 days
4. Check if any of my PRs have new comments or review feedback

Prioritize by age — oldest PRs first.", json!({})),
            suggestion("dev-dependency-check", "Weekly Dependency Audit", "Check for outdated dependencies, security vulnerabilities, and updates", "developer", "system", "0 10 * * 1", "Run a dependency audit on the workspace:
1. Check for outdated packages (npm outdated, pip list --outdated, etc.)
2. Check for known security vulnerabilities (npm audit, etc.)
3. Summarize: total packages, outdated count, critical vulnerabilities
4. Recommend which updates are safe to apply (patch/minor) vs risky (major)

Don't apply any updates — just report findings.", json!({})),
            suggestion("server-health-check", "Server Health Check", "Hourly check of system resources, disk usage, running services", "monitoring", "system", "0 * * * *", "Run a quick server health check:
1. Check disk usage (df -h) — alert if any partition is over 85%
2. Check memory usage (free -h) — alert if available memory is under 1GB
3. Check running Docker containers (docker ps) — note any that are restarting or unhealthy
4. Check system load average

Only report problems. If everything is healthy, just say \"All systems healthy\" with a one-line summary.", json!({})),
            suggestion("docker-cleanup", "Weekly Docker Cleanup", "Clean up unused Docker images, volumes, and stopped containers", "monitoring", "system", "0 3 * * 0", "Check Docker resource usage and recommend cleanup:
1. List stopped containers (docker ps -a --filter status=exited)
2. List dangling images (docker images -f dangling=true)
3. Check volume usage (docker system df)
4. Show total disk space used by Docker

Report what can be cleaned up and how much space it would free. Don't run docker prune without confirmation.", json!({})),
            suggestion("log-monitor", "Log Error Monitor", "Check application logs every 15 minutes for errors and warnings", "monitoring", "system", "*/15 * * * *", "Check Octipus backend log for recent errors:
1. Read the last 200 lines of ~/.octipus/backend.log
2. Filter for ERROR and WARN entries from the last 15 minutes
3. Group errors by type/source
4. If there are repeated errors, identify the pattern

Only notify if there are actual errors. Skip routine info messages.", json!({})),
            suggestion("research-digest", "Weekly AI/Tech Research", "Friday afternoon research digest — top AI and tech developments of the week", "productivity", "any", "0 15 * * 5", "Research and compile a weekly tech digest:
1. Search the web for the top AI and technology news from this week
2. Focus on: new model releases, framework updates, notable open source projects, industry trends
3. For each item: one-paragraph summary with why it matters
4. Include links to sources

Aim for 5-7 items. Quality over quantity — skip minor updates and marketing announcements.", json!({})),
            suggestion("knowledge-maintenance", "Weekly Knowledge Base Cleanup", "Clean up the knowledge base: remove orphaned entries, stale outputs, duplicates", "productivity", "system", "0 2 * * 6", "Perform knowledge base maintenance:
1. Run cleanup_knowledge with dry_run=true first to preview
2. If there are entries to clean up, run it for real with max_age_days=30 and min_content_length=50
3. Report what was removed: orphaned documents, stale agent outputs, short entries, duplicates
4. Show knowledge base stats after cleanup", json!({})),
    ]);
    out
}
