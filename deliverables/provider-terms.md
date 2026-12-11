# Provider terms for the CLIs Roomia drives

Read on 2026-12-11. Every quote below comes from a page or file fetched that day.

## How this was checked, and its limits

- Web search was not permitted in this job. Web fetch worked only for `code.claude.com`. Fetches to
  `anthropic.com`, `antigravity.google`, `openai.com`, `developers.openai.com`, `docs.github.com`,
  `cursor.com`, `opencode.ai` and `docs.devin.ai` were refused by the job's permission settings. The
  refusal came from this job's settings, not from the sites.
- For GitHub Copilot CLI, the one official source available was the `LICENSE.md` file in the
  installed npm package `@github/copilot` 1.0.117 (`/usr/lib/node_modules/@github/copilot/LICENSE.md`).
  GitHub ships that file in the package.
- So only Anthropic is covered from current official pages. Every other provider is UNVERIFIED on
  every point. Nothing here comes from forums.
- No CLI's stored credentials were opened.

## Summary

| Provider | (a) Headless, own account, own machine | (b) Forbidden | (c) Automation / subagents |
| - | - | - | - |
| Anthropic Claude Code | Allowed for the unmodified binary with the user's own login; AMBIGUOUS for third-party orchestrators (see 1.4) | Verified: modifying the binary, reselling or intermediating, third-party collection or storage of Claude.ai tokens, routing other users' requests through a plan. UNVERIFIED: account sharing (Consumer Terms not fetched) | Verified: `claude setup-token` for scripts and CI; subagents draw on the same limits; plan limits assume "ordinary, individual usage" |
| OpenAI Codex CLI | Allowed: `codex exec` is documented for scripts and CI | Sharing credentials, reselling, circumventing rate limits, running a model-access intermediary without approval. Several accounts per person: no clause found | Allowed: `codex exec` for "scheduled jobs"; access tokens are for "trusted scripts, schedulers, and private CI runners" |
| Google Antigravity (agy) | Allowed expressly: Section 6 permits "using the Antigravity CLI in headless mode" | Credentials used outside the official runtime, modifying the runtime, raw model proxy, sharing/pooling/reselling entitlements across multiple users. Several accounts per person: no clause found | Allowed expressly: "calling it as a tool or subagent from another harness" |
| GitHub Copilot CLI | Allowed: `copilot -p` is documented for scripts and CI | One login per person, one free account per person, no reselling, no excessive automated API use. `copilot_internal/user` endpoint UNVERIFIED | Documented for the CLI. Other programs driving it: nothing forbids it in the text read |
| Cursor CLI | Documented (`agent -p`) but AMBIGUOUS | Renting/lending/selling the service. The AUP bans access "through automated or non-human means" | AMBIGUOUS: AUP line against the documented headless mode |
| Devin | Allowed: `devin -p` documented "for scripts and CI" | Sharing credentials, resale. Copying the credentials file between your own machines is allowed | Docs support scripts; individual-plan coverage of "Authorized Users" UNVERIFIED |
| OpenCode | Local CLI is MIT; hosted free models fall under the hosted terms | Third-party benefit, several accounts to circumvent limits, processes running while not logged in | AMBIGUOUS for scheduled jobs on the hosted free models |

Anthropic: second round also read the Consumer Terms and the Usage Policy. Automated access is
banned "except when you are accessing our Services via an Anthropic API Key or where we otherwise
explicitly permit it". Account sharing is banned. No cap on accounts per person, only on using
several to evade detection or bans. They say nothing about a tool storing the user's own token.

Second round, 2026-12-11, with web access: full quotes in
`provider-terms-openai-google-opencode.md` and `provider-terms-github-cursor-devin-anthropic.md`.
Sections 2 to 7 below are the first-round text and are superseded by those two files.

## 1. Anthropic Claude Code

Sources, all read 2026-12-11:
- L: https://code.claude.com/docs/en/legal-and-compliance
- A: https://code.claude.com/docs/en/authentication
- H: https://code.claude.com/docs/en/headless
- S: https://code.claude.com/docs/en/agent-sdk/overview
- U: https://code.claude.com/docs/en/sub-agents and https://code.claude.com/docs/en/best-practices (found through the site's own search endpoint)

### 1.1 (a) Headless use of the unmodified CLI on the user's own account

- Allowed in principle. L says the restrictions do not "prevent an end user from signing in to the
  unmodified Claude Code binary with their own Claude subscription".
- `claude -p` is documented as the way to script the CLI. H: "To run Claude Code in non-interactive
  mode, pass `-p` with your prompt". S: "run the CLI as a subprocess with the `-p` flag and
  `--output-format json`".
- Subscription OAuth is meant for Anthropic's own applications. L: OAuth "is designed to support
  ordinary use of Claude Code and other native Anthropic applications".
- Bare mode does not use the subscription. H: "In this mode, Claude Code doesn't use your claude.ai
  login, your Console login, or the `CLAUDE_CODE_OAUTH_TOKEN` variable."

### 1.2 (b) What is forbidden

- **Modifying the binary.** This rule is stated for products that host Claude Code. L: "The Claude
  Code binary must not be modified." L also says hosts "may not remove, disable, or restrict any
  authentication method built into it".
- **Resale and intermediation.** L: "Customers may not pay for, resell, or intermediate Claude usage
  on their end users' behalf. Each end user must authenticate with their own Anthropic API key,
  Claude subscription plan credentials, or 3P inference provider credential".
- **Offering Claude.ai login in a third-party app.** L: "Anthropic does not permit third-party
  developers to offer Claude.ai login into their own applications, or to route requests through
  Free, Pro, Max, or Ultra plan credentials on behalf of their users." S: "Unless previously
  approved, Anthropic does not allow third party developers to offer claude.ai login or rate limits
  for their products, including agents built on the Claude Agent SDK."
- **Reading, copying or storing tokens.** L: "developers may not collect, store, or intermediate
  Claude.ai credentials or session tokens — sign-in to a Claude account must complete through
  Anthropic's own flow."
- **API keys are treated differently.** L: the rule "does not restrict how customers provision and
  manage their own API keys ... provided the resulting usage is billed to the key owner".
- **Sharing one account between people.** UNVERIFIED. This is expected in the Consumer Terms
  (https://www.anthropic.com/legal/consumer-terms), which L names as governing Free, Pro, Max and
  Ultra users. That page could not be fetched.
- **Using the CLI as a raw model pipe.** No sentence on the pages read uses that wording. The nearest
  rules are the "route requests through ... plan credentials" sentence and the "native Anthropic
  applications" sentence above. Any specific clause in the Consumer Terms or the Usage Policy
  (https://www.anthropic.com/legal/aup) is UNVERIFIED.
- **Enforcement.** L: "Anthropic reserves the right to take measures to enforce these restrictions
  and may do so without prior notice."

### 1.3 (c) Automation and subagents

- **Long-lived token for scripts.** A: "For CI pipelines, scripts, or other environments where
  interactive browser login isn't available, generate a one-year OAuth token with `claude
  setup-token`". The same page says the command prints the token and does not save it, and tells
  the user to "copy it and set it as the `CLAUDE_CODE_OAUTH_TOKEN` environment variable wherever you
  want to authenticate".
- **Individual-use assumption.** L: "Advertised usage limits for Pro, Max, and Ultra plans assume
  ordinary, individual usage of Claude Code and the Agent SDK."
- **Subagents use the same limits.** U (sub-agents): each subagent "sends its own requests, which
  count toward the same usage limits as your main conversation". U (best-practices): "every subagent
  sends its own requests and they count against the same usage as your main conversation."
- **Several accounts per person.** A documents `CLAUDE_CONFIG_DIR` for this: "To stay signed in to
  multiple accounts at once, such as work and personal accounts, give each account its own
  configuration directory."

### 1.4 Ambiguous points for Anthropic

1. **Is Roomia a "third party developer" offering "rate limits for their products"?** Roomia does
   not offer a login. The user signs in through the CLI's own flow. But Roomia's jobs do run on the
   user's plan limits. Two readings fit the text:
   - The "end user ... unmodified Claude Code binary with their own Claude subscription" sentence
     covers Roomia.
   - The Agent SDK note covers it, because H calls `claude -p` "the Agent SDK via the CLI".

   The pages read do not settle this.
2. **Roomia stores a pasted `claude setup-token` token.** That token is generated through
   Anthropic's own flow, and A tells users to set it "wherever you want to authenticate". But L
   says developers "may not ... store ... Claude.ai credentials or session tokens". Whether a local
   tool that keeps the user's own token for that user counts as "store" is unclear.
3. **Heavy parallel or scheduled orchestration.** This may go beyond "ordinary, individual usage".
   The pages read do not define that phrase.

## 2. OpenAI Codex CLI

All points UNVERIFIED. Fetches were refused for https://developers.openai.com/codex/auth and
https://openai.com/policies/row-terms-of-use/ (2026-12-11). Pages to check next: the OpenAI Terms of
Use, the OpenAI Usage Policies, the Codex authentication docs (ChatGPT sign-in vs API key, the
`auth.json` handling guidance) and the `codex exec` docs.

## 3. Google Antigravity (agy)

All points UNVERIFIED. The fetch of https://antigravity.google/terms was refused (2026-12-11).

The repo already makes claims about these terms, and this job could not confirm them:
- `crates/NOTES.md:826` says "Section 6 of the Google Antigravity Terms of Service permits using
  the unmodified Antigravity CLI headlessly". It also says to keep OAuth tokens inside the runtime,
  not to use the runtime as a raw model proxy, and not to share one subscription across users.
- `crates/roomia-core/agents/agy.md:10` says pooling entitlements is prohibited. It bases this
  partly on what "its staff say". That is not an official terms source.

Treat both as UNVERIFIED until Section 6 is read and quoted.

## 4. GitHub Copilot CLI

Source: `LICENSE.md` in the installed npm package `@github/copilot` 1.0.117, read 2026-12-11. This
is the software licence only. It does not cover the Copilot service.

- **(a) Running the CLI.** Allowed as software. "GitHub grants you a non‑exclusive,
  non‑transferable, royalty‑free license to install and run copies of the GitHub Copilot CLI".
  Service use is a separate question. "Use of the Software may require access to GitHub services
  and is subject to the applicable GitHub Terms of Service and GitHub Copilot terms." Those service
  terms are UNVERIFIED: the fetch of
  https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features
  was refused.
- **(b) Forbidden by the licence.** The licence does not grant the right to "Modify, adapt,
  translate, or create derivative works of the Software". Redistribution is allowed only "in
  unmodified form" and "solely as part of an application or service that provides material
  functionality beyond the Software itself". Roomia does not redistribute the CLI; it runs the
  copy the user installed.
- **Account sharing, token handling, automation and bulk use.** UNVERIFIED. These rules would be in
  the GitHub Terms of Service, the Acceptable Use Policies and the Copilot product terms.
- **(c) Automation.** UNVERIFIED. The package README mentions a container image "that runs the CLI
  as a headless server for Copilot SDK clients". That shows GitHub supports headless use, but it is
  not a terms statement.

## 5. Cursor CLI

All points UNVERIFIED. The fetch of https://cursor.com/terms-of-service was refused (2026-12-11).

## 6. Devin

All points UNVERIFIED. The fetch of https://docs.devin.ai/ was refused (2026-12-11). The terms URL
was not found.

## 7. OpenCode

All points UNVERIFIED. The fetch of https://opencode.ai/docs/providers/ was refused (2026-12-11).
OpenCode routes to several model providers. Each upstream provider's terms would also apply to
whichever login OpenCode uses. That is UNVERIFIED as well.

## What Roomia does

Each row checks a Roomia behaviour against the rules above. References are to this repo.

| Roomia behaviour | Where in the code | Matching rule | Status |
| - | - | - | - |
| Runs each vendor's official CLI as a child process (`claude -p`, `codex exec`, `agy`, `copilot`, `agent`, `devin`, `opencode`) and does not patch it | `crates/NOTES.md:90-94`, `crates/roomia-cli/src/providers/` | Anthropic L: "must not be modified". Copilot licence: no modification | Consistent (Anthropic, Copilot licence). Others UNVERIFIED |
| Never opens the credential files the CLIs store: it only sets `CLAUDE_CONFIG_DIR` or `CODEX_HOME`. Codex errors come from rollouts, never `auth.json`. Cursor and Devin rely on `agent status` and `devin auth status`. The leader card says "Never read, copy or ask for any CLI's stored credentials." | `crates/roomia-cli/src/account.rs:3-4`, `crates/NOTES.md:350`, `crates/roomia-core/agents/cursor.md:8`, `devin.md:8`, `leader.md:22` | Anthropic L: sign-in "must complete through Anthropic's own flow" | Consistent for CLI-stored files |
| Does store a token or key the user pastes. `roomia account add claude` option 2 saves a `claude setup-token` token in `<account dir>/.roomia-secret` (mode 600) and passes it as `CLAUDE_CODE_OAUTH_TOKEN`. The API-key option does the same for `ANTHROPIC_API_KEY`, and Codex does it for `OPENAI_API_KEY`/`CODEX_API_KEY` | `crates/roomia-cli/src/account.rs:29-51,97+`, `providers/claude_code/account.rs:19-33,43-75`, `providers/codex/account.rs:10-15` | Anthropic L: API keys are fine; for Claude.ai tokens, "may not collect, store, or intermediate" | API keys: consistent. Subscription token: AMBIGUOUS (1.4 point 2). OpenAI: UNVERIFIED |
| Calls go through the CLI's own login (`claude` login or setup-token, `codex login`, `agent login`, `devin auth login`); Roomia removes `CURSOR_API_KEY` | `providers/claude_code/account.rs:67-75`, `providers/codex/account.rs:7`, `agents/cursor.md:8` | Anthropic L: end user signs in "with their own Claude subscription" | Consistent (Anthropic). Others UNVERIFIED |
| One account per person, and accounts are not pooled between people. `roomia account add` prints: "Use an account you own. roomia does not share or pool logins between people". | `crates/roomia-cli/src/account.rs:26-27` | Anthropic L: "Each end user must authenticate with their own ... credentials" | Consistent |
| One person can register several of their own accounts per service (`claude2`, `codex2`) and route by free quota | `crates/roomia-cli/src/account.rs:1-5`, `agents/leader.md:16` | Anthropic A documents several accounts per person; L says limits "assume ordinary, individual usage" | AMBIGUOUS for Anthropic (1.4 point 3). UNVERIFIED for others. agy is held to one instance (`crates/NOTES.md:94`) on an unverified terms reading |
| Gives the CLI a task in a checkout and lets the CLI's own agent loop and tools do the work. Roomia does not expose a model endpoint | `crates/NOTES.md` (job and call flow) | Anthropic L: route through plan credentials "on behalf of their users" is forbidden | Consistent as far as the notes describe. Not every call path was audited for prompt-only use |
| Runs locally for the user and is not sold as a hosted service that pays for others' usage | project setup | Anthropic L: no "pay for, resell, or intermediate" | Consistent |
| Reads Copilot quota with `gh api copilot_internal/user`. The code calls this endpoint "undocumented". It goes through gh's own login, and Roomia does not read the gh token | `crates/roomia-core/src/quota/copilot.rs:3,365` | GitHub API terms | UNVERIFIED. Check whether calling an internal endpoint is allowed |
| Subagents and parallel jobs on Claude draw on the same plan limits | `crates/roomia-core/agents/leader.md` | Anthropic U: subagents "count toward the same usage limits" | Consistent. Roomia tracks quota |

## Changes to consider

Added after the second round (2026-12-11):

- `crates/roomia-core/agents/agy.md:10` says only one agy instance is allowed because pooling is
  prohibited. Section 6 bans sharing, pooling or reselling entitlements across multiple users, not
  one person running several. The "staff say" basis is not a terms source. Keeping one instance can
  stay a prudent choice, but the card should not present it as the rule. `crates/NOTES.md:826` is
  right on headless use and should quote the sentence and the multi-user limit.
- OpenCode hosted free models: the terms ban several accounts used to circumvent limits and
  processes that run while not logged in. Routing by free quota and unattended jobs are the risky
  cases. Ask OpenCode, or keep unattended jobs off the hosted free models.
- Cursor: the AUP line on "automated or non-human means" conflicts with the documented `agent -p`.
  Only forum replies reconcile it, and those are not terms.
- Still UNVERIFIED: the `copilot_internal/user` endpoint, whether DeepSeek's terms attach to
  OpenCode's free model, Cognition terms for individual plans, and the Anthropic wording on a tool
  storing the user's own token (found only on code.claude.com).

- Decide whether `roomia account add claude` should keep storing the subscription token. One
  alternative: ask the user to export `CLAUDE_CODE_OAUTH_TOKEN` themselves, or to use the CLI's own
  `/login` per config directory. Either way Roomia never holds a Claude.ai token. The other option
  is to ask Anthropic, which the legal page invites: "contact sales".
- Re-run this research with web fetch allowed for the domains listed above, and replace each
  UNVERIFIED line with a dated quote.
