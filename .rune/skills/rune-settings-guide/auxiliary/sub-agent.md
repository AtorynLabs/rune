# Sub-agent settings

Location: Settings -> Generation -> AUXILIARY MODELS (`sub_agent.*`). Scope: global (`rune.toml`). Purpose: configure the explicit model pool and concurrency ceiling for delegated sub-agents.

| Key | Factory default | Use |
| --- | --- | --- |
| `sub_agent.models` | `[]` | Array of `{ provider, id, enabled }` entries selectable by the main agent (`provider:model_id`). Added models start disabled until explicitly enabled. |
| `sub_agent.max_concurrent` | `10` | Maximum active sub-agents running concurrently in a session (range `1..=64`). |

Each sub-agent inherits generation parameters (`thinking`, `temperature`, `top_p`, `max_output`, `context`) from that model's global settings (`Settings -> Models -> Alt+C`). Sub-agents always run without `CLASSIFIER.md` and escalate any permission gate to the main agent rather than prompting the user directly.

## Change or reset

Open `Settings -> Generation` and select `sub_agent.models` to search across all providers. Adding a model or removing a disabled model updates the saved pool immediately across terminal processes (the entry starts disabled, so the enabled list sent to the AI does not change). Enabling or disabling a model, and removing an enabled one, stages the change on the page itself: `Apply` and `Cancel` sit right below the added list — no new screen opens. Apply writes the whole pool in one update after re-checking active workers; Cancel discards the staged changes (the pool has no default, so there is no Use default). A model used by a running sub-agent cannot be disabled or removed. Use `rune -config reset sub_agent.models` or `rune -config reset sub_agent.max_concurrent` to restore factory defaults.

## Default and input reference

| Global key | Factory value | Accepted value / note |
| --- | --- | --- |
| `sub_agent.models` | `[]` | Array of `{ provider, id, enabled }` entries |
| `sub_agent.max_concurrent` | `10` | Whole number 1–64 |
