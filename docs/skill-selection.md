# Selecting skills

The WebUI, TUI and TUI Editor share the same saved skill selection.

- **Automatic:** normal discovery; the agent loads relevant skills on demand.
- **Always:** your personal default for every chat. The full skill is loaded into the main agent and subagents, with instructions to apply it when relevant.
- **Always in this workspace:** the same for the chats of one workspace of yours, so a shipped or shared skill can be on there only. It is offered in a chat of a workspace, and on the Skills page for the selected one.
- **This session:** loads the full skill only in this conversation. It survives restarts, compaction and `/clear`.

A conversation that others read, such as a room, a shared space or a group channel, does not load your own selection.

In the WebUI, open **Skills** above the chat timeline to select skills for the current session. Open **Skills** on the Skills management page to edit your defaults. Choose from the list next to a skill and press **Save**; until then nothing changes. Selecting Automatic in a chat overrides an Always default only for that chat; selecting Always clears that chat's override. Other sessions keep their explicit overrides. A chat's own choice comes first, then Always in its workspace, then Always. Always for every chat takes the place of Always for single workspaces, and the other way round.

The same commands work in all three chat clients:

```text
/skills
/skills technical-writing session
/skills technical-writing always
/skills technical-writing auto
/skills technical-writing auto --global
/skills technical-writing always --workspace
/skills technical-writing auto --workspace
```

Use the id shown by `/skills`, or an unambiguous skill name. `auto --global` removes the Always default; `auto` in a chat changes only that session. `--workspace` means the workspace of the chat. When a skill of the workspace and one for all workspaces share a name, the name means the workspace's own. TUI clients can select skills before their first message.

Changes apply to newly started turns and agents. Existing running agents keep their current instructions. Mounted SKILL.md files are selectable too.

### When a selected skill goes

If a skill is deleted, or an organization stops sharing it with you or you leave the organization, every choice you made for it is removed and a notification names the skill. Whoever deletes a skill gets no notification of their own.

A mounted or plugin skill can be missing only for a while, for example while its folder is not mounted, so choices for it stay. Until it is back, your chats, routines and channels run without it. You get one notification, and each chat that runs without it says so once, as a line in the chat. If the skill comes back and goes missing again, you are told again. Set the skill to Automatic if you no longer need it. Only a pipeline step that requires a missing skill fails.

On the Skills page, **Remove from Octipus** removes a mounted or shared skill from your personal catalog and clears its saved selections. The exclusion survives rescans and restarts; source files and other users' catalogs are unaffected. **Delete** permanently deletes your own database skill. Removed skills are excluded from discovery prompts and skill-loading tools for new agents.

Multiple paths to the same physical SKILL.md (including junctions/symlinks) are combined, with all sources shown on the expanded card. Identical standalone copies are combined too. Same-name variants and separate directories with supporting assets remain distinct. Old source IDs remain aliases, so existing selections continue to work.

The complete skill content is retained in system context across compaction. This guarantees loading, not perfect model compliance, and adds the full skill's token cost. Skill selection does not grant tool permissions.

## Skills of one workspace

A skill of your own applies to **All workspaces** or to one of your own workspaces, like a memory. Set it on the Skills page: expand the skill, choose under **Applies to** and press **Move**, or choose it when you create the skill. Before you move it, the page says which choices the move removes. A move does not count as an edit of the skill's text. Existing and imported skills apply to all workspaces, and so do shipped, mounted and organization skills, whose place cannot be changed; set those to **Always in this workspace** instead.

Chats of another workspace do not have the skill: it is not in the skill list an agent gets, not found by name, search, `/skills` or the skill tools, and never chosen by itself. Agents, threads, pipelines, routines and command-line agents follow the workspace of their conversation. A pipeline step that names a skill of another workspace fails and says so.

When a skill moves to one workspace, choices for it in other workspaces and in their chats are removed. A skill learned from work in a workspace is suggested for that workspace; you can choose another place when you approve it. Two suggestions, or a suggestion and a skill, are merged only when they apply to the same place. Making a workspace skill part of an organization is refused until it applies to all workspaces.

Deleting the workspace deletes its skills, suggestions and choices. The list shown before the deletion counts the skills and suggestions.

## Skills for pipeline steps

A pipeline step can force skills onto the agent that runs it. Open a template on the **Pipelines** page, expand a step and add skills under **Skills**. Their full content goes into that step's agent prompt. This works for API-model agents and for CLI agents (Claude Code, Codex, …). Without this, those agents only see the one-line skill index and must call `get_skill` themselves, which they often skip. If a selected skill is deleted or becomes inaccessible, the step fails visibly. It never runs without the skill.

**Let the decision model add skills for each task** goes further. Before each run of the step, the model bound to the **Decision** topic looks at the skills discovery found for the task: the first 8 of its ranking, best first (trigger matches, then matches by meaning, then the rest; [skill discovery](LANE-ROLE-SKILL-ROUTING.md#skill-discovery)). It judges each one separately and loads only the skills it is confident the task needs: probability and confidence must both be at least 0.8. The task text can include workspace code, so this decision site (`skills.select`) is `secret` and runs only on a local decision model with no data retention. If no such model is bound, nothing is added and the index stays as before. The chat shows which skills a step loaded and which ones the decision model picked.
