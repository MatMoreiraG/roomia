# Provider terms for Roomia's four providers (research re-run)

Read 2026-12-11. Method note: direct page fetches were refused in this job, so quotes are verbatim excerpts of the official pages as returned by search; pages I could not get official text for are marked UNVERIFIED. No CLI credential files were opened.

## Summary

| Provider | (a) Headless, own account, own machine | (b) Forbidden | (c) Automation / subagents |
| - | - | - | - |
| GitHub Copilot CLI + Copilot service | Allowed: GitHub documents `copilot -p` for scripts/CI; ToS §J governs Individual users | Verified: sharing one login, more than one free account, reselling service use, excessive automated API use. UNVERIFIED: `copilot_internal/user` endpoint | Verified for the CLI itself (official `-p` docs). UNVERIFIED for other programs driving it or quota-polling the internal endpoint |
| Cursor CLI | Allowed: `agent -p` print mode is documented for scripting/CI | Verified: rent/lease/lend/sell; AUP bans "automated or non-human means" access in general terms (tension, see §2) | AMBIGUOUS: AUP line vs documented headless mode; staff say scripted CLI use is fine (forum, not terms) |
| Devin CLI | Allowed: `devin -p` documented "for scripts and CI" | Verified: sharing credentials, making service available to non-Authorized Users, reselling; credentials.toml may be copied between your own machines | Allowed in docs for scripts; "Authorized Users" are employees/consultants/agents whose access was purchased |
| Anthropic (Consumer Terms + Usage Policy) | AMBIGUOUS: automated/non-human access banned except via API key or explicit permission; Claude Code is arguably explicitly permitted | Verified: account sharing; conditional ban on multiple accounts used to evade guardrails/bans; resell/proxy through consumer subscriptions | Consumer Terms restrict automated access; `setup-token` and "ordinary, individual usage" from code.claude.com docs (previous report) |

## 1. GitHub Copilot CLI and the Copilot service

Sources: GitHub Terms of Service (effective 2026-04-27), https://docs.github.com/en/site-policy/github-terms/github-terms-of-service ; GitHub Terms for Additional Products and Features (version effective 2026-08-27 per page header), https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features ; Acceptable Use Policies, https://docs.github.com/en/site-policy/acceptable-use-policies/github-acceptable-use-policies ; Copilot CLI docs, https://docs.github.com/en/copilot/how-tos/copilot-cli/automate-copilot-cli/run-cli-programmatically and https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference .

### 1.1 (a) Headless use of the official CLI

- Allowed and documented. "You can pass a prompt directly to Copilot CLI in a single command, without entering an interactive session. This allows you to use Copilot directly from the terminal, but also allows you to use the CLI programmatically in scripts, CI/CD pipelines, and automation workflows." (run-cli-programmatically)
- `-p` "Execute a prompt in non-interactive mode. The CLI exits after completion" and environment tokens `COPILOT_GITHUB_TOKEN`, `GH_TOKEN`, `GITHUB_TOKEN` are "most suitable for headless use such as automation." (cli-command-reference / cli-programmatic-reference)
- Which terms apply: "For all other GitHub Copilot users, your use of GitHub Copilot is governed by Section J (AI Features) of the GitHub Terms of Service." Only Copilot Business/Enterprise direct-from-GitHub buyers fall under the Generative AI Services Terms; Microsoft purchases under Microsoft's terms. (github-terms-for-additional-products-and-features)

### 1.2 (b) Forbidden

- Account sharing: "Your login may only be used by one person — i.e., a single login may not be shared by multiple people." (ToS §B)
- Multiple accounts: the ToS short version says "you may not have more than one free Account"; §B.3 "Account Requirements" adds "You may maintain no more than one free machine account in addition to your free Personal Account." (ToS §B; exact B.3 wording partially verified — see §1.4)
- Reselling/service exploitation: AUP §6 "You will not reproduce, duplicate, copy, sell, resell or exploit any portion of the Service, use of the Service, or access to the Service without our express written permission." ToS §H: "You may not share API tokens to exceed GitHub's rate limitations" and "Abuse or excessively frequent requests to GitHub via the API may result in the temporary or permanent suspension of your Account's access to the API."
- Automation limits: AUP §4 bans "using our servers for any form of excessive automated bulk activity ... or to relay any form of unsolicited advertising or solicitation through our servers"; AUP §9 "Excessive Service Use" reserves throttling/suspension for usage "significantly excessive in relation to other users of similar features". No "ordinary individual usage" phrase found in the excerpts read.

### 1.3 (c) Automation and subagents

- Another program starting the CLI: the docs explicitly support it (quote in 1.1). Nothing in the excerpts read forbids a local orchestrator running `copilot -p`.
- `copilot_internal/user`: UNVERIFIED. It is an undocumented internal endpoint; no official GitHub page in the excerpts read authorizes or forbids calling it. Nearest official text is ToS §H ("Abuse or excessively frequent requests to GitHub via the API may result in ... suspension") and AUP §7, which says "Scraping does not refer to the collection of information through our API. Please see Section H of our Terms of Service for our API Terms." Whether `copilot_internal/*` counts as "the API" for §H is not stated.
- Token handling: ToS/ AUP excerpts read contain no sentence about storing the user's own `gh` token; UNVERIFIED. Roomia never reads it.

## 2. Cursor

Sources: Terms of Service (last updated 2026-09-03), https://cursor.com/terms-of-service ; Acceptable Use Policy (last updated 2026-08-11), https://cursor.com/acceptable-use-policy ; CLI headless docs, https://cursor.com/docs/cli/headless (text via docs mirror excerpts).

### 2.1 (a) Headless use of the official CLI

- Allowed by documentation: "Use print mode (-p, --print) for non-interactive scripting and automation." The docs show `agent -p`, `--output-format json|stream-json`, `--trust` "headless only", and `CURSOR_API_KEY` "for scripts". (cursor.com/docs/cli/headless)
- Login methods per docs: browser `agent login`, or `CURSOR_API_KEY`/`--api-key` for scripts and CI.

### 2.2 (b) Forbidden

- §1.5 Use Restrictions includes "(iii) rent, lease, lend, or sell the Service", "(i) reverse engineer, disassemble, decompile, decode, or otherwise attempt to derive or gain access to the source code, object code or underlying structure of the Service", "(viii) harvest, scrape, or extract data from the Service". (terms-of-service)
- Account terms: "You are solely responsible for maintaining the confidentiality of your account and password, and you accept responsibility for all activities that occur under your account." (terms-of-service §3, "Account Registration and Access")
- AUP adds "Modifying, copying, translating, leasing, selling, reselling, distributing, distilling, manipulating, using bots to access, reverse engineer ... our Service" and the line quoted below in 2.3.
- Several accounts per person: UNVERIFIED — no clause on account count appeared in the excerpts read.
- Using the CLI as a raw model proxy / calling private endpoints: not in the terms excerpts; a Cursor staff forum reply (not a terms source) says calling private endpoints with an access token violates §1.5. Treat as UNVERIFIED by official text.

### 2.3 (c) Automation and subagents — AMBIGUOUS

- The AUP lists as prohibited: "Accessing the Service through automated or non-human means, whether through a bot, script, or otherwise" (cursor.com/acceptable-use-policy, per verbatim excerpts in forum threads and the thicPRINT annotation of the saved page).
- Yet the official CLI docs themselves prescribe `agent -p` "for non-interactive scripting and automation", and Cursor staff on the forum say running the Cursor CLI "from scripts is fine on our side, attended or not". The forum is not a terms source, so the reconciliation is UNVERIFIED; the plain reading is that the AUP line targets access other than through the official client, but the text does not say that.
- No "ordinary individual usage" limit found in the excerpts.

## 3. Devin / Cognition

Sources: Platform Terms of Service (last updated 2026-11-16), https://cognition.com/legal/platform-terms-of-service ; Acceptable Use Policy (last updated 2026-06-30), https://cognition.com/legal/acceptable-use-policy ; Devin CLI docs https://docs.devin.ai/cli/essential-commands and https://docs.devin.ai/cli/reference/commands ; Devin auth docs https://cognitionai.mintlify.app/cli/enterprise/devin-auth . Note: devin.ai/terms-of-service does not exist (404 per third-party probe); the governing terms are the Cognition platform terms.

### 3.1 (a) Headless use

- Allowed: "Single-turn mode (-p) is great for scripts and automations." `devin -p "prompt"` "Print response and exit (non-interactive mode)"; `--print` "cannot show the workspace trust prompt, so it fails in an untrusted directory. Pass --respect-workspace-trust false to skip the check in scripts and CI." (docs.devin.ai/cli)

### 3.2 (b) Forbidden

- Sharing: ToS §2.1 grants use "solely for use by you and your Authorized Users", where "Authorized User means your employees, consultants, and agents ... for whom access to the Services has been purchased"; §2.3(iii) forbids making "the Services or Documentation available to anyone other than Authorized Users". AUP: "users must not provide other users with access to their account or their account credentials" and "You may not provide any other user access to your account or account credentials, attempt to circumvent our security measures".
- Reselling: ToS §2.1 "non-exclusive, non-sublicensable, non-transferable right ... for your internal business purposes only"; AUP (Windsurf/Exafunction variant, devin.ai/windsurf/acceptable-use-policy) forbids "selling or reselling any portion of the service" — the Cognition AUP resale wording was not captured verbatim; partial UNVERIFIED.
- Storing/copying the login token: docs say of credentials.toml "You can copy the credentials file between your own machines to reuse the same authentication, but treat it as sensitive: anyone with this file can authenticate as you. Do not share it or commit it to source control." — copying between your own machines is explicitly permitted.
- Circumventing rate limits / raw proxy use: no matching sentence captured; UNVERIFIED.

### 3.3 (c) Automation and subagents

- Docs support `devin -p` for scripts/CI and `devin --cloud -p` for cloud sessions; nothing in the captured terms restricts a local orchestrator. "Authorized Users" includes "agents" of the customer — arguably covering Roomia driving the CLI for its owner, but "for whom access ... has been purchased" leaves individual-plan coverage ambiguous. UNVERIFIED for individual (non-enterprise) plans.

## 4. Anthropic — Consumer Terms and Usage Policy

Sources: Consumer Terms of Service, effective 2025-10-08, https://www.anthropic.com/legal/consumer-terms (text via official PDF https://assets.claude.com/43c13f51a6d9755341433f79cf63c966ed9200ea.pdf and mirrored full text); Usage Policy, effective 2026-11-12 (page) / PDF versions effective 2026-11-12 and 2026-12-08, https://www.anthropic.com/legal/aup (text via https://assets.claude.com/88cf16e8b7d203be16d2c726bcd28a6ec7c7f5c8.pdf and https://assets.claude.com/2cfdf64a3d6099f2319bb70fab9daf6992f8795d.pdf ).

### 4.1 (a) Headless use

- The Consumer Terms prohibit access "through automated or non-human means, whether through a bot, script, or otherwise" — "Except when you are accessing our Services via an Anthropic API Key or where we otherwise explicitly permit it". For subscription (OAuth) logins this is a real restriction; whether Claude Code counts as "otherwise explicitly permit it" is the same ambiguity as the previous report's §1.4 and remains UNVERIFIED by these two pages alone. API-key use is expressly permitted.

### 4.2 (b) Forbidden

- Sharing: "You may not share your Account login information, Anthropic API key, or Account credentials with anyone else. You also may not make your Account available to anyone else." (Consumer Terms §2)
- Multiple accounts: the Consumer Terms contain no per-person account cap (consistent with third-party readings; no prohibiting sentence found in the excerpts). The Usage Policy forbids only purposive abuse: "Coordinate malicious activity across multiple accounts, or create multiple accounts, to avoid detection, circumvent product guardrails, or generate identical or similar inputs that otherwise violate our Usage Policy" and "Circumvent a ban through the use of a different account ... or providing access to a person or entity that was previously banned".
- Resell/proxy: "Resell, proxy, or otherwise provide access to Claude through unauthorized means, including services that route requests through consumer subscriptions or misrepresent the product or client being used" (Usage Policy, "Do Not Abuse Our Platform").
- Storing/copying the login token: no sentence in the Consumer Terms or Usage Policy excerpts read addresses a tool storing the user's own token; the "may not collect, store, or intermediate Claude.ai credentials" wording comes from the code.claude.com legal page (previous report §1.2), not these two pages. UNVERIFIED here.
- Guardrail circumvention: "Intentionally bypass or interfere with capabilities, restrictions, or guardrails established within our products, including by circumvention of the account sign-up or log-in process ..." (Usage Policy); enforcement: "we may warn you or throttle, limit, suspend, or terminate your access".

### 4.3 (c) Automation and subagents

- The automated/non-human clause above is the operative limit; no "ordinary individual usage" phrase appears in these two pages (that phrase is on code.claude.com, per the previous report). Subagents/parallelism draw on the same subscription limits per the Claude Code docs already quoted.

## Gaps and caveats

- Every quote above is a verbatim excerpt returned by search from the named official URL; because direct fetch was refused I could not confirm surrounding context or the newest page revisions. Where two document versions exist (Anthropic AUP Nov 12 vs Dec 8, 2026), both carry the quoted abuse clauses.
- UNVERIFIED remaining: GitHub `copilot_internal/user` permissibility; Cursor multi-account clause and proxy use; Cognition individual-plan coverage and rate-limit wording; Anthropic token-storage under these two pages; whether Cursor's AUP automated-access line reaches the official CLI in practice.
- Third-party readings used only to locate official text (forum.cursor.com staff replies, thicPRINT annotations, Shuriken/Orpheus guides); none of their claims are treated as terms.
