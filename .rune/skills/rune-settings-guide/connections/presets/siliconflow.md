# siliconflow model connection

Location: Settings → Connections → Add connection → MODEL PROVIDERS → siliconflow. Enter the API key and press Enter to connect; enter credentials in Rune, not chat. SiliconFlow global address; a .cn account uses its own address and key. Thinking is switched on or off on the models SiliconFlow lists for it; there are no levels. Off is sent only to a model you offered Off for (Alt+C › Reasoning) or whose model list says it can stop; otherwise the model keeps its own default. `deepseek-ai/DeepSeek-V3.1` calls tools only with thinking off.

A new model account is checked with a real request before accepted. This can cost money and send test data to the selected destination; get consent before testing. Saving one account does not prove every model is available.

Use Settings → Models to select an exact model, refresh its available list, or edit its capability/pricing with Alt+C. There is no permanent guaranteed model ID/price in this guide. Generation changes this session's behavior; Runtime holds the account's optional request timeout.

Change the address/keys in Connections. Use default on the address restores the preset; do not guess another endpoint after failure. Models → New-session fallback is used only when no valid last-used model exists (global last-used first, then most recent valid session, then this provider's default model); it does not switch open sessions or fail over errors. Removing an account can keep credentials for reuse.

Risks: requests may be billed and prompts/attachments go to the selected account. Larger output/retry limits can add cost. Another address or provider is a user-owned privacy decision. Inspect the actual error before proposing changes.

[Model account options](../model-providers.md) · [API keys](../../permissions/credentials.md)
