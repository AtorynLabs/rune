---
name: rune-sub-agents
description: Guide for delegating parallel, isolated subtasks to Rune sub-agents safely, handling approval escalations, step warnings, model switching, and verifying outcomes.
---

# Sub-Agent Orchestration Guide

Use sub-agents when a task benefits from parallel execution or clean context isolation—such as scanning multiple independent modules, auditing tests while fixing code elsewhere, or comparing findings across subdirectories.

## Key Rules & Practices

1. **Choose Explicit Models (`provider:model_id`)**:
   - Inspect `<status>` (`sub-agent models`) before spawning. Only models enabled in `Settings -> Generation -> sub_agent.models` can be selected.
   - Always pass the full `provider:model_id` string.
2. **Scope Parallel Workers Cleanly**:
   - Use `read_only` whenever a worker only needs to inspect, search, or fetch docs.
   - When spawning multiple `read_write` workers in parallel, assign **disjoint `path` scopes** so two workers never edit the same file or overlapping parent/child directories concurrently.
   - If you must spawn inside the same folder or overlapping subpath, serialize the edits or run only one `read_write` worker while others are `read_only`.
3. **Oversight & Escalated Approvals**:
   - Sub-agents run without `CLASSIFIER.md` supervision; any out-of-scope path or sensitive action pauses and notifies you.
   - Review the request carefully and answer via `sub_agent_approval`. You are accountable for every action you approve.
4. **Step Warnings & Early Summaries**:
   - Set `step_warning` on open-ended research tasks so Rune notifies you if a worker runs long.
   - Use `sub_agent_send` to tell the worker to wrap up and return its summary immediately, or `sub_agent_status` to inspect bounded logs.
5. **Recovering from Provider Errors**:
   - If a sub-agent stops with a provider error, call `sub_agent_control` with `do: "continue"` and a different active `provider:model_id` to seamlessly resume its work on another route.
6. **Verify Independently (Never Blindly Trust Worker Plans)**:
   - Sub-agents are instructed to keep their own `track_tasks` checklist updated, but a worker may still forget to mark steps accurately. Always verify completion from its actual summary, logs, or directly in the workspace before reporting done to the user.
