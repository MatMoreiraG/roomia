# Free model providers through OpenCode

roomia calls these through your own OpenCode login. The key stays with OpenCode and roomia never reads it. Log in with `opencode auth login`, then check with `opencode models`. Model ids carry the provider prefix, for example `groq/openai/gpt-oss-120b`. No effort setting is passed.

Limits change, so check the provider page before relying on a number.

## Working

### openrouter
- Models ending in `:free`, for example `openrouter/nvidia/nemotron-3-ultra-550b-a55b:free`.
- 50 requests a day without credit, 1000 requests a day with 10 dollars of credit.
- Training on prompts depends on the model and provider; OpenRouter routes to providers that do not log or train by default unless the model training toggle is enabled.
- Source: https://openrouter.ai/docs/faq.md

### groq
- Key at console.groq.com/keys. Example: `groq/openai/gpt-oss-120b`.
- Free plan: 30 requests a minute, 1000 requests a day, 8000 tokens a minute, 200000 tokens a day for gpt-oss-120b.
- Does not train on prompts; Zero Data Retention available.
- Source: https://console.groq.com/docs/rate-limits
- Source: https://console.groq.com/docs/your-data

### cloudflare-workers-ai
- Example: `cloudflare-workers-ai/@cf/openai/gpt-oss-120b`.
- 300 requests a minute for text generation (default limit).
- Does not train on prompts.
- Source: https://developers.cloudflare.com/workers-ai/platform/limits/
- Source: https://developers.cloudflare.com/workers-ai/platform/data-usage/

### nvidia
- Example: `nvidia/nvidia/nemotron-3.5-lightning-30b-a3b`.
- No published daily cap on the model catalog page.
- Terms state trial use and that prompts may be used to improve models; send public code only.
- Source: https://build.nvidia.com/nim

### tokenharbor
- Key at tokenharbor.ai. Example: `tokenharbor/deepseek-v4-flash:free`.
- 60 requests a minute and 1800 an hour (from previous documentation).
- Training not stated on the pricing or terms pages.
- Source: https://tokenharbor.ai/pricing

### kenari
- Example: `kenari/glm-4-7-flash:free`.
- Limits depend on account tier: new accounts have the lowest per-minute and daily limits; limits increase after a qualifying top-up and again with an active subscription. Exact numbers are not published on the docs page; check the dashboard or GET /api/public/pricing.
- Training not stated on the free models or rate limits pages.
- Source: https://kenari.ai/docs/free-models
- Source: https://kenari.ai/docs/rate-limits

### inferall
- Key at inferall.ai/keys. Example: `inferall/nvidia/nemotron-3.5-lightning-30b-a3b`.
- Free trial: 25 free NIM-model calls before any payment; after trial, open models stay free at 25 calls a day (reset 00:00 UTC); $5 starter pack raises to 50 chat calls a day.
- Training not stated on the documentation page.
- Source: https://inferall.ai/docs

### cheapllm
- Key at cheapllm.shop/dashboard. Example: `cheapllm/deepseek-v4.1-flash-1017`.
- Free tier: at least 5000 input and 1000 output tokens per hour on deepseek-v4.1-flash-1017 (25000 and 2000 today); qwen4-35b-a3b is free with no hourly limit; one request at a time for free accounts.
- Training not stated on the documentation page.
- Source: https://cheapllm.shop/docs

### meganova
- Only `meganova/mistralai/Mistral-Small-3.2-24B-Instruct-2506` is free on Tier 1 (50 requests a day). Other free models include Manta Mini, Manta Flash, and several community models with Tier 1 quotas of 50 to 500 requests a day. Total free quota per day on Tier 1 is 550 across all free models.
- Training not stated on the tiers or free model quota pages.
- Source: https://docs.meganova.ai/tiers.md
- Source: https://docs.meganova.ai/free-model-quota.md

## Not free

- sambanova asks for a payment method.
- github-models is retired.
- cerebras and mistral need a payment method.
- Google AI Studio is free but trains on prompts.