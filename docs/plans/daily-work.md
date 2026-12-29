# Daily work in Octipus

A member joining a configured installation should be able to start work, check the result, recover from a problem and return tomorrow without learning how to configure the server. Keep the desktop, companion, advanced tools and existing access boundaries.

## Delivery sequence

Each numbered change gets a separate pull request against main. Independent work can start together. Review the current diff and wait for successful checks before merging. Verify the merged result before building on it.

1. **Report setup accurately.** Distinguish assignments, tested connections, missing access and blocked modules. A visited section does not imply completion. Test missing and partially configured installations.
2. **Protect spreadsheet analysis.** Detect unreadable worksheets, identify the affected source and retain original row references. Verify that partially read data cannot be presented as complete. Check document ingestion and direct attachment handling separately.
3. **Make help available during work.** Provide searchable, contextual instructions with examples, prerequisites, recovery and links based on the same destinations and access checks as navigation. Cover files, messages, tasks, approvals, business tools and automation. Test restricted accounts and link integrity.
4. **Separate member onboarding from administration.** Build on step 1. Route members to a useful task or an actionable explanation of what is missing. Keep host installation guidance separate. Use accurate labels, keyboard navigation, focus and explicit errors. Make the guide easy to reopen.
5. **Start from the work.** Offer task-based, editable examples for finance, office work and other roles. Let people try a sample, check the expected result and learn where to find it again. Keep personal choices separate from installation-wide settings. Include a reusable monthly report workflow.
6. **Simplify the desktop.** Provide a direct path into a general conversation with a draft or file. Preserve explicit development options. Show what needs attention and where to resume. Keep Today and Activity as the detailed views. Test narrow screens and existing drafts.
7. **Bring search together.** Build on step 3. Combine accessible destinations, help, content and actions. Prioritize finding existing work before creating something. Test common phrases, empty results, restricted modules and keyboard operation.
8. **Make outcomes and recovery clear.** Show where to find the output, sources and prior runs. Distinguish waiting for approval, running, failed, finished and delivery status where known. Show safe recovery and schedule controls. Describe what can be undone and avoid duplicate side effects.
9. **Verify the complete journey.** Exercise first use, later visits, access restrictions, failures and keyboard navigation across the integrated changes. Add repeatable regression checks and update the user guide with verified routes, terminology and limits.

## Acceptance walkthrough

Use isolated test data. Start with a managed member account, then repeat setup with a missing model, disabled module and administrator account. Check the first actionable control at laptop size and at increased zoom. Navigate by keyboard. Confirm help stays reachable and cannot reveal restricted content.

Compare monthly actuals with a budget. Marketing has EUR 12,000 actual against 10,000 budget. Travel has EUR 4,500 against 5,000. Expected variances are +2,000 and −500, net +1,500. Check a source row, export the result, draft an explanation without sending, then retrieve the work and prepare a monthly repeat. Repeat with an unreadable worksheet. Require a clear warning before relying on the result.

For a subsequent usability study, invite five first-time office users. Target four completing and retrieving the report unaided, all five identifying whether anything was sent, and no incomplete input appearing complete. Record wrong turns, delays and requests for help. Automated checks cannot establish these outcomes.

## Verification

Follow [Testing](../TESTING.md). Include focused regression tests, browser evidence for UI changes, and a changelog entry for visible behavior. Use a larger review model for data integrity, access boundaries, state transitions and cross-feature changes. Use a smaller reviewer for focused copy, navigation and documentation changes. Resolve findings before merge. A failed check is a reason to investigate, never a reason to bypass the gate.
