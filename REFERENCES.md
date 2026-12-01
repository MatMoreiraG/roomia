# References (researched 2026-12-01; double-check before relying on them, this changes fast)

## Similar products
- **Morphy**: https://www.appmorphy.com
  Desktop app with an infinite canvas: chats, terminals, browsers and "cards" side by side. Each chat is the official
  CLI (Claude Code, Codex, agy, Copilot, Grok, Ollama...) on the user's own subscriptions. Free with limits;
  Pro US$ 9/month. One-person project, v0.1.24.
  → Each agent sits in its own box and the human plays mailman; no shared state. The value is UI polish.
- **Open-Morphic / Morphic-Agent**: https://github.com/engkimo/open-morphic
  Meta-orchestrator over 6 engines with "L1–L4 shared memory". Python + Next.js + PostgreSQL + Redis + Neo4j +
  LangGraph. Uses API keys (pay per use), not subscriptions. 8 stars, looks AI-generated.
- **PAL MCP (formerly Zen MCP)**: https://github.com/BeehiveInnovations/pal-mcp-server
  Claude Code calls Gemini CLI/Codex CLI as subagents (`clink`), with context passed between models.
- **agent-fleet**: https://github.com/Luxuzhou/agent-fleet ("Claude architects, Gemini designs, Codex codes").
- **multiagents**: https://github.com/zetbrush/multiagents (teams of the 3 CLIs over MCP, shared context).
- **ai-cli-orchestrator**: https://github.com/Mhrnqaruni/ai-cli-orchestrator
- **maestro-orchestrate**: https://github.com/josstei/maestro-orchestrate
- Lists: awesome-agent-orchestrators, awesome-cli-coding-agents.
- **Claude Code agent teams**: teams of Claudes with a task list and messaging. Claude only.

**Conclusion:** orchestrating CLIs with shared context is NOT new. Possibly empty space (not checked in depth):
routing by each subscription's **remaining quota**, in a fast native app.

## Audience and risks
- **Who'd pick roomia over a Claude Max plan:** people outside the US (a US$ 100–200 Max hurts), people who keep hitting
  limits, people who want a second opinion from another lab, privacy (local model).
  "lots of people starting out can't afford a Max and would rather pay for 3 small ones."
- **Who'd pick Max:** heavy use (the leader is the bottleneck), people who want simplicity.
- **Risks:** providers change the rules (Gemini CLI left free accounts in Jun 2026; restrictions on consumer
  subscriptions in third-party tools → always drive the official CLIs), hidden quotas, crowded space.
- **Validate without marketing:** personal use → open source → watch for stars/issues/requests.

## Free sources that "add up" (researched 2026-12-01)
Each one becomes a roomia adapter (machine-readable quota = great for the panel).
- **Ollama (local):** unlimited; summarize, classify, draft, private stuff; background queue.
- **Groq:** ~1,000 requests/day, very fast; free account, no card.
- **OpenCode + Zen free models:** `opencode run`, rotating free models, no account.
- **OpenRouter `:free`:** 50/day (1,000/day after a one-time US$ 10 purchase); the API reports remaining usage.
- **Copilot CLI Free:** `copilot -p`, limited monthly credits.
- **Cloudflare Workers AI:** 10,000 neurons/day.
- **Gemini API (AI Studio):** free Flash, per-project limits.
- No longer exist / no longer free: GitHub Models (retired 2026-07-30), Qwen Code, Gemini CLI, Cerebras, Mistral API.
