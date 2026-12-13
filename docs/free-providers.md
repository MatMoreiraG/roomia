# Free model providers through OpenCode

roomia calls these through your own OpenCode login. The key stays with OpenCode and roomia never reads it. Log in with `opencode auth login`, then check with `opencode models`. Model ids carry the provider prefix, for example `groq/openai/gpt-oss-120b`. No effort setting is passed.

Limits change, so check the provider page before relying on a number.

## Working

### openrouter
- Models ending in `:free`, for example `openrouter/nvidia/nemotron-3-ultra-550b-a55b:free`.
- 20 requests a minute, 50 a day without credit, 1000 a day with 10 dollars of credit.
- Training on prompts depends on the model.

### groq
- Key at console.groq.com/keys. Example: `groq/openai/gpt-oss-120b`.
- Limits of the free plan not confirmed.
- Does not train on prompts.

### cloudflare-workers-ai
- Example: `cloudflare-workers-ai/@cf/openai/gpt-oss-120b`.
- 10000 neurons a day.
- Does not train on prompts.

### nvidia
- Example: `nvidia/nvidia/nemotron-3.5-lightning-30b-a3b`.
- No published daily cap.
- The terms say trial use and that prompts are used to improve models, so send public code only.

### tokenharbor
- Key at tokenharbor.ai. Example: `tokenharbor/deepseek-v4-flash:free`.
- 60 requests a minute and 1800 an hour.
- Training not stated.

### kenari
- Example: `kenari/glm-4-7-flash:free`.
- Limits not published. Some models need a subscription.

### inferall
- Key at inferall.ai/keys. Example: `inferall/nvidia/nemotron-3.5-lightning-30b-a3b`.
- 25 calls a day.

### cheapllm
- Key at cheapllm.shop/dashboard. Example: `cheapllm/deepseek-v4.1-flash-1017`.
- 5000 input and 1000 output tokens an hour, one request at a time.

### meganova
- Only `meganova/mistralai/Mistral-Small-3.2-24B-Instruct-2506` is free. The other models need credit.

## Not free

- sambanova asks for a payment method.
- github-models is retired.
- cerebras and mistral need a payment method.
- Google AI Studio is free but trains on prompts.
