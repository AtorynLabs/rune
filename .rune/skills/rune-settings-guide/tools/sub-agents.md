# Sub-agent tools

The main agent can orchestrate isolated worker sub-agents using these built-in tools whenever at least one model is enabled in `Settings -> Generation -> sub_agent.models`:

- `spawn_sub_agent`: Launch one or more parallel sub-agents with explicit `provider:model_id`, access mode (`read_only` or `read_write`), optional directory `path` scope, and optional `step_warning`.
- `sub_agent_status`: Inspect sub-agent status, token counts, worker plan (`track_tasks`), and bounded recent worker logs.
- `sub_agent_send`: Send a steering instruction to an active sub-agent.
- `sub_agent_approval`: Approve or deny an approval request escalated by a sub-agent.
- `sub_agent_control`: Stop a running sub-agent or continue a stopped/errored worker (optionally switching to another active model).

Inspect live workers interactively via `/sub-agent`. See [Sub-agent settings](../auxiliary/sub-agent.md) for model pool and concurrency configuration.
