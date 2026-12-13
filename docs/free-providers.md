Free model providers through OpenCode

roomia calls these through the user's own OpenCode login the key stays with OpenCode and roomia never reads it. Log in with `opencode auth login` then check with `opencode models`. Model ids carry the provider prefix for example `groq/openai/gpt-oss-120b` and no effort setting is passed.

openrouter: models ending in :free for example openrouter/nvidia/nemotron-3-ultra-550b-a55b:free. 20 requests a minute, 50 a day without credit, 1000 a day with 10 dollars of credit. training depends on the model.

groq: key at console.groq.com/keys example groq/openai/gpt-oss-120b. limits of the free plan not confirmed. does not train on prompts.

cloudflare-workers-ai: example cloudflare-workers-ai/@cf/openai/gpt-oss-120b. 10000 neurons a day. does not train on prompts.

nvidia: example nvidia/nvidia/nemotron-3.5-lightning-30b-a3b. no published daily cap. the terms say trial use and prompts are used to improve models so public code only.

tokenharbor: key at tokenharbor.ai example tokenharbor/deepseek-v4-flash:free. 60 requests a minute and 1800 an hour. training not stated.

kenari: example kenari/glm-4-7-flash:free. limits not published. some models need a subscription.

inferall: key at inferall.ai/keys example inferall/nvidia/nemotron-3.5-lightning-30b-a3b. 25 calls a day.

cheapllm: key at cheapllm.shop/dashboard example cheapllm/deepseek-v4.1-flash-1017. 5000 input and 1000 output tokens an hour one request at a time.

meganova: example meganova/mistralai/Mistral-Small-3.2-24B-Instruct-2506 is the free one the other models need credit.

Not free: sambanova asks for a payment method github-models is retired cerebras and mistral need a payment method Google AI Studio is free but trains on prompts.

limits change so check the provider page before relying on a number