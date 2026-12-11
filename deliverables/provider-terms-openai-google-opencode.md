# Provider terms for OpenAI Codex CLI, Google Antigravity and OpenCode

Read on 2026-12-11. Every quote below comes from a page fetched that day. No CLI credential file was opened.

## How this was checked, and its limits

- Web search failed with HTTP 402. I used direct official URLs with web fetch.
- No official page was refused by this job's permissions. Three guessed URLs returned 404:
  `https://opencode.ai/terms`, `https://one.google.com/terms-of-service/google-ai`,
  `https://one.google.com/terms-of-service/ai-plans`.
- So the earlier job's permission block no longer applies. The gaps below are gaps in the terms,
  not fetch failures, and are marked as such.
- I did not open any CLI's stored credential files, and I did not edit any repo file.

## Summary

| Provider | (a) Headless, own account, own machine | (b) Forbidden | (c) Automation / subagents |
| - | - | - | - |
| OpenAI Codex CLI | Allowed. `codex exec` is documented for scripts, CI and scheduled jobs. | Sharing account credentials, reselling access, automatic data extraction, circumventing rate limits, and operating a model-access intermediary without approval. Several accounts per person: no clause found. | Allowed. Access tokens are for "trusted scripts, schedulers, and private CI runners". Plan usage is subject to "fair use limits" and "abuse guardrails". |
| Google Antigravity (agy) | Allowed explicitly: unmodified harness, Antigravity CLI "in headless mode". | Credentials outside the official runtime, modifying or bypassing the runtime, using it as a raw model proxy, and sharing, pooling or reselling individual entitlements across multiple users. Several accounts per person: no clause found. | Allowed explicitly: "calling it as a tool or subagent from another harness". No "ordinary individual usage" phrase found. |
| OpenCode | Local CLI: allowed under its open-source licence. Hosted free models: `opencode run` is for scripts and CI, but the hosted-service terms restrict background processes. | Hosted service: third-party benefit, bulk or multiple accounts to circumvent limits, processes running while not logged in, unreasonable load, reselling credentials. Storing a token: no clause. | `opencode run` and the SDK support scripts and CI, but "processes that run or are activated while you are not logged into the Services" are forbidden. Ambiguous for scheduled jobs. |

## 1. OpenAI Codex CLI

Sources, all read 2026-12-11:
- T: https://openai.com/policies/row-terms-of-use/
- U: https://openai.com/policies/usage-policies/
- A: https://developers.openai.com/codex/auth
- N: https://learn.chatgpt.com/docs/non-interactive-mode
- P: https://learn.chatgpt.com/docs/pricing
- S: https://learn.chatgpt.com/docs/agent-configuration/subagents
- H: https://help.openai.com/en/articles/9793128-about-chatgpt-pro-plans

### 1.1 (a) Headless use of the official CLI on the user's own account

Allowed in principle. N says: "Non-interactive mode lets you run Codex from scripts (for example, continuous integration (CI) jobs) without opening the interactive TUI." N also says: "You invoke it with `codex exec`."

The CLI supports the user's own login. A says: "The ChatGPT desktop app, Codex CLI, and IDE extension support both sign-in methods for local work." The two methods are ChatGPT sign-in for subscription access and an API key for usage-based access.

For automation, A says: "Use API key authentication for programmatic Codex CLI workflows, such as CI/CD jobs." That is the cleanest path for a local tool driving the user's own account.

### 1.2 (b) What is forbidden

- **Sharing an account between people.** T: "You may not share your account credentials or make your account available to anyone else and are responsible for all activities that occur under your account."
- **Reselling.** T: "Modify, copy, lease, sell or distribute any of our Services." H adds: "Sharing account credentials, reselling access and automatically extracting data are prohibited."
- **Circumventing rate limits.** T: "Interfere with or disrupt our Services, including circumvent any rate limits or restrictions or bypass any protective measures or safety mitigations we put on our Services."
- **Raw model proxy / intermediary.** U: "If you operate a model-access intermediary platform or other service that enables third parties to directly access OpenAI models, you must obtain our prior review and approval." A local tool that only runs the CLI for its owner is not, on its face, such an intermediary.
- **Automatic extraction.** T: "Automatically or programmatically extract data or Output (defined below)." The Codex CLI's own normal output to its user is not the same as bulk extraction, but this sentence is broad.
- **Several accounts held by one person.** No clause found on T, U, A, N or H that forbids one person holding several ChatGPT or Codex accounts. UNVERIFIED whether another OpenAI policy limits it. T only bars sharing credentials, not owning more than one account.
- **Storing or copying the login token.** A: "If you use file-based storage, treat `~/.codex/auth.json` like a password: it contains access tokens. Don't commit it, paste it into tickets, or share it in chat." This is guidance, not a flat ban on copying. N contemplates copying for a trusted runner: "If `codex login` is not an option on the runner, seed `auth.json` through secure storage, run Codex on the runner so Codex refreshes it in place, and persist the updated file between runs."

### 1.3 (c) Automation and subagents

Allowed. N lists the use case directly: "Run as part of a pipeline (CI, pre-merge checks, scheduled jobs)." N also says: "`codex exec` reuses saved CLI authentication by default."

For long-running or unattended work, A says: "Access tokens are intended for trusted scripts, schedulers, and private CI runners." This is the strongest official sentence for scheduled/background use on a ChatGPT-managed plan.

Codex's own subagent feature is documented and enabled by default: S says "ChatGPT Work and Codex can run subagent workflows by spawning specialized agents in parallel and then collecting their results in one response" and "Current Codex releases enable subagent workflows by default."

No clause forbids another program from starting `codex exec` as a child process. The documented automation path is exactly that.

### 1.4 "Ordinary individual usage" style limit

There is no "ordinary individual usage" phrase on these pages. The nearest limits are:
- P: "If you reach your usage limits during an active turn, the agent will be able to continue working on that turn, subject to fair use limits."
- H: "Any unlimited access included with Pro is subject to abuse guardrails."
- H: "You cannot bypass a limit or increase it through a setting."

## 2. Google Antigravity (agy)

Sources, all read 2026-12-11:
- AT: https://antigravity.google/terms
- G1: https://one.google.com/terms-of-service
- GT: https://policies.google.com/terms
- GP: https://one.google.com/intl/en_us/about/google-ai-plans/

### 2.1 (a) Headless use of the unmodified CLI on the user's own account

Allowed, expressly. Section 6 of AT says:

> "However, running the unmodified Antigravity harness through its supported interfaces—such as wrapping it with a third-party user interface (e.g., via agent client protocol), calling it as a tool or subagent from another harness, using the Antigravity CLI in headless mode, or configuring it through supported customization and extension mechanisms (such as custom agents, MCP servers, skills, rules, hooks, plugins, or supported prompt extensions)—is permitted."

That sentence names both headless CLI use and use as a subagent from another harness. This is stronger and clearer than the repo's earlier summary.

### 2.2 (b) What is forbidden

Section 6 of AT opens with:

> "Do not abuse, harm, interfere with, or disrupt the Service. This includes, but is not limited to: (a) using entitlements or credentials (such as OAuth tokens) provided by the Antigravity service directly within third-party software, tools, or services outside the official Antigravity runtime; (b) modifying or bypassing the Antigravity runtime, or repurposing the Antigravity harness to act as a raw model proxy for an external agent loop or inference backend; or (c) sharing, pooling, or reselling individual entitlements across multiple users."

So the following are forbidden:
- **Credentials outside the runtime.** Copying or using the OAuth token in another tool is expressly listed.
- **Modifying or bypassing the runtime.** The unmodified harness is the permitted case; patching it is not.
- **Raw model proxy.** The exact phrase is "repurposing the Antigravity harness to act as a raw model proxy for an external agent loop or inference backend".
- **Sharing, pooling or reselling entitlements across multiple users.** This is the sentence to rely on for account sharing.
- **Several accounts held by one person.** The text bans sharing, pooling or reselling "across multiple users". It does not say one person may not hold several accounts. UNVERIFIED whether Google limits that elsewhere; no such clause appears on AT, G1 or GT.
- **Circumventing rate limits.** AT does not use the phrase "rate limits" in Section 6. It bans "modifying or bypassing the Antigravity runtime". The plan page says Pro and Ultra include "Expanded rate limits in Google Antigravity" and "Higher rate limits in Google Antigravity", so limits are a plan feature, not a separate rule.
- **Enforcement.** AT: "Violations may result in suspension of your Antigravity access with an appeal path for re-enablement."

### 2.3 (c) Automation and subagents

Allowed, expressly, by the same Section 6 sentence quoted in 2.1: "calling it as a tool or subagent from another harness" and "using the Antigravity CLI in headless mode" are both listed as permitted.

There is no "ordinary individual usage" phrase in AT or G1. The nearest limit is the word "individual" in "individual entitlements", plus the family-sharing rules in G1. That is not the same as an ordinary-individual-usage clause.

### 2.4 Google AI Pro / Ultra plan terms

GP says: "Cancel anytime. By subscribing, you agree to terms for Google One, YouTube, and offers." G1 says: "To use Google One, you must accept (1) the Google Terms of Service, and (2) these Google One Additional Terms of Service."

G1 permits family sharing in general: "Your Google One subscription may allow you to share certain benefits with your family group (“Family Sharing”)." It adds: "Only Google One plan managers may add family members to, and enable or disable Family Sharing on, a Google One subscription."

GP's FAQ also says: "Family plan members on a Google AI Pro plan can enjoy AI benefits and features at no extra cost."

But Antigravity has its own specific rule: Section 6 bans "sharing, pooling, or reselling individual entitlements across multiple users." For Antigravity use, that specific sentence is the one that names Antigravity entitlements. The general Google One family-sharing permission does not cancel it.

GT adds a broad resale ban: "You may not copy, modify, distribute, sell, or lease any part of our services or software." G1 separately says: "You may not sell or transfer AI credits to another user or account, or attempt to sell or transfer AI credits."

GT's software licence is "personal, which means it doesn’t extend to anyone else". GT does not contain a "do not share your Google Account" sentence on the page read; it says: "You’re responsible for what you do with your Google Account, including taking reasonable steps to keep your Google Account secure".

### 2.5 Repo claims checked

- `crates/NOTES.md:826` says Section 6 "permits using the unmodified Antigravity CLI headlessly". That is confirmed by the exact sentence above.
- `crates/NOTES.md:826` also says not to use the runtime as a raw model proxy and not to share one subscription across users. Both are confirmed.
- `crates/roomia-core/agents/agy.md:10` says "Only one agy instance is allowed" and bases this partly on "its staff say". The official terms do not say that. They ban sharing, pooling or reselling across multiple users, not one person running several instances or holding several accounts. The "staff say" part is not an official terms source and should not be presented as one.
- The repo's "one instance" rule may still be a prudent product choice, but it is not required by the quoted Section 6 text.

## 3. OpenCode

Sources, all read 2026-12-11:
- OT: https://opencode.ai/legal/terms-of-service
- OC: https://opencode.ai/docs/cli/
- OS: https://opencode.ai/docs/build/sdk/
- OM: https://opencode.ai/docs/console/models/
- OD: https://opencode.ai/docs/models/
- DS: https://cdn.deepseek.com/policies/en-US/deepseek-terms-of-use.html

### 3.1 (a) Headless use of the official CLI on the user's own account

OpenCode separates the local open-source program from its hosted services. OT says:

> "For clarity, our open source software that is not provided to you on a hosted basis is subject to the open source license and terms set forth on the applicable repository where you access such open source software, and such license and terms will exclusively govern your use of such open source software."

The site states the source is under the MIT License. So the local CLI itself is governed by that licence, not by the hosted-service restrictions in OT.

The CLI documents scripted use: OC says: "Use `opencode run` to submit a prompt without opening the interactive interface. It is designed for scripts, CI jobs, and other workflows that need model output directly in the terminal." OS says: "`@opencode/sdk` hosts OpenCode directly inside your application."

When OpenCode routes to its own hosted free models, OT applies to that service. OT says: "You will only use the Services for your own internal use, and not on behalf of or for the benefit of any third party, and only in a manner that complies with all laws that apply to you." That fits a user running the CLI on their own machine for their own work, but not reselling it or running it for other people.

### 3.2 (b) What is forbidden on the hosted service

- **Third-party benefit / resale.** OT: "You will only use the Services for your own internal use, and not on behalf of or for the benefit of any third party". OT also bans anyone who "resells, sublicenses, or otherwise makes the Services, or any account, API key, credentials, or Credits, available to any third party, except as expressly approved by OpenCode in writing".
- **Several accounts held by one person.** OT bans anyone who "creates, maintains, or uses accounts in bulk, or creates, maintains, or uses multiple accounts to circumvent usage limits, access restrictions, billing obligations, promotions, suspensions, or any other restriction or policy applicable to the Services". Several accounts are not banned as such; using them to get around limits is. Roomia's "route by free quota" across several accounts is the risky case.
- **Scheduled/background processes.** OT bans anyone who "runs Maillist, Listserv, any form of auto-responder or "spam" on the Services, or any processes that run or are activated while you are not logged into the Services, or that otherwise interfere with the proper working of the Services (including by placing an unreasonable load on the Services' infrastructure)".
- **Rate limits.** OT: "We may set and adjust limits on your use of the Services, including limits on account balances, purchase amounts, spending, and request rates, based on factors such as your account history." The multiple-account clause is the express anti-circumvention rule.
- **Raw model proxy.** No sentence uses "raw model proxy". The nearest rules are the internal-use-only sentence and the ban on making credentials available to third parties. UNVERIFIED for that exact wording.
- **Storing or copying a token.** OT has no clause on storing your own API key or CLI token. It only bans attempts "to obtain the password, account, or other security information from any other user". UNVERIFIED whether another OpenCode policy addresses it.
- **Automatic extraction.** OT bans anyone who "automatically or programmatically extracts data or Output (defined below)". This is broad, but it is the hosted-service terms, not the MIT-licensed local CLI.

### 3.3 (c) Automation and subagents

The tools support it: OC says `opencode run` "is designed for scripts, CI jobs, and other workflows", and OS says the SDK "hosts OpenCode directly inside your application". The CLI also starts a shared background server: OC says "By default, OpenCode discovers or starts one shared background server for your user account."

The limit is OT's process clause: "any processes that run or are activated while you are not logged into the Services" are forbidden, as is "placing an unreasonable load on the Services' infrastructure". This is a direct problem for scheduled jobs that use OpenCode's hosted free models. Whether an authenticated CLI process counts as being "logged into the Services" is not defined. AMBIGUOUS.

There is no "ordinary individual usage" phrase. The nearest limits are "your own internal use" and the "unreasonable load" sentence.

### 3.4 The free model provider

In this session the model is `opencode/deepseek-v4.1-flash-free`. OpenCode describes its free models as its own hosted models:
- OD: "Free means an `opencode` or `opencode-go` model with no input price."
- OM: "Free-tier chat models require OpenCode; use paid models or Go from other clients."
- OM: "DeepSeek V4.1 Flash Free is free on OpenCode for a limited time. Its provider follows a zero-retention policy and does not use your data for model training."

So the relevant service terms for the free tier are OT, not a separate "OpenCode Zen" contract. The upstream model creator is DeepSeek, but OpenCode presents the model as an OpenCode model. Whether DeepSeek's consumer terms also attach to OpenCode's API is not stated by either page. UNVERIFIED.

For completeness, DeepSeek's own Terms of Use say:
- "The account is non-transferable, non-giftable, and non-inheritable."
- "You take full responsibility for the authenticity, legality, and validity of the registration information, update the registration information promptly, and must not register an account or use the Services on behalf of others."
- "Do not transfer, lend, rent, or provide your account to others in any form."
- "Do not maliciously register accounts, including but not limited to frequent or bulk registration."
- "Without DeepSeek's authorization, copying, transferring, leasing, lending, selling, or sub-licensing the entire or part of the Services."

DeepSeek's terms do not describe a CLI, a subagent, or scheduled jobs. Those points are UNVERIFIED / not addressed there.

## 4. What Roomia does

| Roomia behaviour | Matching rule | Status |
| - | - | - |
| Runs each vendor's unmodified CLI as a child process and does not patch it | OpenAI and Antigravity permit the unmodified/headless path; OpenCode's local CLI is MIT-licensed | Consistent |
| Keeps each user's own login; does not pool accounts between people | OpenAI T bars sharing credentials; Antigravity Section 6 bars sharing/pooling across users; OpenCode OT bars third-party benefit | Consistent |
| One person can register several accounts and route by free quota | OpenAI: no clause found. Antigravity: no clause found. OpenCode: bans multiple accounts used to circumvent limits | Risk for OpenCode; otherwise UNVERIFIED |
| Runs scheduled/background jobs and subagents | OpenAI `codex exec` explicitly supports scheduled jobs; Antigravity permits subagents/headless; OpenCode OT bans processes running while not logged in and unreasonable load | Consistent for OpenAI and Antigravity; AMBIGUOUS/RISK for OpenCode hosted free models |
| Stores a user-pasted API key or token in `.roomia-secret`; never reads CLI auth files | OpenAI: treat `auth.json` like a password, API keys for automation; Antigravity: credentials must stay in the official runtime; OpenCode: no clause | Consistent for OpenAI and Antigravity if nothing is copied out; UNVERIFIED for OpenCode |
| Does not expose a model endpoint | OpenAI requires approval for a model-access intermediary; Antigravity bans raw model proxy use; OpenCode bars third-party benefit/resale | Consistent |
| Uses `opencode/deepseek-v4.1-flash-free` | OpenCode's free-tier service terms apply; DeepSeek's consumer terms may also apply | OpenCode terms apply; DeepSeek applicability UNVERIFIED |

## 5. Changes to consider

- Update `crates/roomia-core/agents/agy.md:10`: the official Section 6 bans sharing, pooling or reselling entitlements across multiple users. It does not support "only one agy instance" or "orchestrating several Pro accounts is a violation" as terms. Those are staff statements, not terms.
- Update `crates/NOTES.md:826` to quote the actual Section 6 sentence and to separate "permitted headless/subagent use" from "no sharing/pooling across users".
- Decide whether Roomia's multi-account free-quota routing is "multiple accounts to circumvent usage limits" under OpenCode OT. If yes, restrict it before relying on OpenCode free models.
- Decide whether scheduled jobs that use OpenCode hosted free models violate OT's "processes that run or are activated while you are not logged into the Services". Ask OpenCode or avoid hosted free models for unattended jobs.
- No change needed for OpenAI: `codex exec` is expressly for scheduled jobs, and API-key auth is the documented automation path.
- Keep Antigravity credentials inside the runtime. Do not copy the OAuth token into Roomia or any other tool.

**Done:** Read `deliverables/provider-terms.md`, `crates/NOTES.md:826` and `crates/roomia-core/agents/agy.md:10`; found dated official quotes for OpenAI, Antigravity and OpenCode, and corrected the repo's "one agy instance" claim. No files changed.
**Went wrong:** Web search returned HTTP 402; three guessed URLs returned 404 (`opencode.ai/terms`, `one.google.com/terms-of-service/google-ai`, `one.google.com/terms-of-service/ai-plans`). No permission block. I could not verify whether OpenAI or Google limit several accounts per person because no clause appears on the pages read.
**Learned:** `crates/roomia-core/agents/agy.md:10`: wrong: Antigravity Section 6 bans sharing/pooling across multiple users, not several accounts held by one person; the "staff say" basis is not official terms. `crates/NOTES.md:826`: correct on headless use, incomplete on the multi-user limitation. `OpenAI`: `codex exec` is explicitly for scheduled jobs and CI. `OpenCode`: free-tier terms ban multiple accounts used to circumvent limits and processes running while not logged in.
**Decisions:** I treated OpenCode's local MIT CLI and its hosted free inference as separate legal paths; I rejected applying the hosted-service restrictions to the local binary.
**Left:** Ask OpenCode whether an authenticated CLI is "logged into the Services" for the background-process clause, and whether DeepSeek's consumer terms attach to `opencode/deepseek-v4.1-flash-free`.