# References

Snapshot from 2026-12-01.

## Similar projects

- [Morphy](https://www.appmorphy.com) puts official CLIs (Claude Code, Codex, agy, Copilot, Grok, Ollama), terminals, browsers and cards on a canvas. The user moves context between isolated chats. One-person project, v0.1.24, limited free tier and US$ 9/month Pro.
- [Open-Morphic / Morphic-Agent](https://github.com/engkimo/open-morphic) shares L1-L4 memory across six engines. Uses paid API keys, Python, Next.js, PostgreSQL, Redis, Neo4j and LangGraph. Eight stars at the time.
- [PAL MCP, formerly Zen MCP](https://github.com/BeehiveInnovations/pal-mcp-server) passes context from Claude Code to Gemini CLI and Codex CLI with `clink`.
- [agent-fleet](https://github.com/Luxuzhou/agent-fleet) assigns architecture to Claude, design to Gemini and coding to Codex.
- [multiagents](https://github.com/zetbrush/multiagents) teams the three CLIs over MCP with shared context.
- [ai-cli-orchestrator](https://github.com/Mhrnqaruni/ai-cli-orchestrator)
- [maestro-orchestrate](https://github.com/josstei/maestro-orchestrate)
- Claude Code agent teams give Claude sessions a task list and messaging.
- More projects are listed in awesome-agent-orchestrators and awesome-cli-coding-agents.

Shared context is common. I haven't found a native app that routes by remaining subscription quota in this search.

US$ 100-200 for Max can be hard to justify, especially outside the US. Smaller plans also give people a second opinion, more options when a limit hits and a local option for private work. Max is simpler and can suit heavy use when the leader is the bottleneck.

Use official CLIs because providers can restrict third-party subscription use. Gemini CLI left free accounts in June 2026. Hidden quotas and a crowded field are risks. Use roomia myself, open-source it and watch for stars, issues and requests.

## Free adapter candidates

- Ollama runs locally without a quota. Use the background queue for summaries, classification, drafts and private work.
- Groq offers ~1,000 requests/day with no card.
- OpenCode + Zen rotates free models. Run `opencode run` without an account.
- OpenRouter `:free` allows 50/day, or 1,000/day after a one-time US$ 10 purchase. Its API reports remaining usage.
- Copilot CLI Free uses `copilot -p` and has limited monthly credits.
- Cloudflare Workers AI allows 10,000 neurons/day.
- Gemini API (AI Studio) offers free Flash with per-project limits.

Show quota in the panel where an adapter can read it. GitHub Models (retired 2026-07-30), Qwen Code, Gemini CLI, Cerebras and Mistral API were no longer available or free in this snapshot.
