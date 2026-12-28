# Selective wiki refresh

The wiki is a set of pages about your project, written by an agent for you to read. Selective
refresh updates only what a landed job touched, instead of writing the whole wiki again. It
spends quota, so it is off until you turn it on.

## Turn on automatic refresh

In the app, open the Memory tab, then **Wiki parts**, and turn on **Update after each landed job
(spends quota)**. **Wiki for this room** must be on too. You can also set this in the room's
`room.toml`:

```toml
[vault]
wiki = true               # on unless set to false
wiki_auto_update = true   # off unless set to true
wiki_agent = "codex"      # optional: use one of your agents
# wiki_model = "..."      # optional: a model of that agent; without it, the CLI's own default
```

The room also needs a vault (`roomia vault init`). Without `wiki_agent`, Roomia picks an
installed, enabled, inexpensive agent. Picking an agent on the **Wiki parts** screen saves it as
`wiki_agent`.

The same screen offers that agent's models and saves the pick as `wiki_model`. It applies only
with `wiki_agent`, both to **Generate** and to automatic refresh, and picking another agent
clears it.

The **Refresh notes with AI** card has its own pick, saved as `garden_agent` and `garden_model`
under `[vault]`. **Routed** leaves the choice of agent to routing and names no model. The card
passes the pick as `roomia vault garden --apply --agent NAME [--model MODEL]`; a retry on
another agent names no model. Notes written automatically after a landing do not use the pick.

After a job lands, Roomia queues the parts of the project it changed and refreshes them in the
background. A *part* is a crate folder, a top-level folder, or `.` for the files at the root.
Read-only jobs that land nothing do not start a refresh.

## Changed and stale are different

- **Changed** describes source files. A part has changed when its files were edited after its
  pages were last written. **Wiki parts** shows how long ago this happened.
- **Stale** describes a *claim*: a statement stored with the source lines that prove it. A claim
  is stale, shown as `needs a look`, when its quoted lines can no longer be confirmed. For
  example, they were edited, removed, or moved to another file or function.

A changed file does not always make a claim stale. Lines that only move up or down within the
same function keep the claim current. Stale means "check this", not "this is false".

To see your claims without calling an agent:

```sh
roomia vault claim check
```

## What an automatic refresh does

1. It asks the agent to rewrite the stale claims that quote the changed files, one call per claim.
2. If a changed file has no such stale claim, its part is explained again and pages are
   rewritten. This can include unchanged files of that part, so it costs more than one file.
3. Files handled in step 1 are not explained again in the same pass.

Rewriting a claim does not rewrite pages. A page can therefore keep its old text, and its part
can still show as changed, until that part is written again.

### When the budget defers claims

Each pass spends at most about 48,000 estimated tokens on rewriting stale claims. Claims beyond
that limit are left as they were and stay stale. Their files are not explained again in that pass.

A later automatic pass looks at them again only if a new landed change includes the files they
quote. Manual generation, below, has no such limit, but it does not rewrite or remove the old
stale claim records.

The limit covers only claim rewriting, not the explanation of changed files.

## Refresh by hand

In the app, open **Wiki parts**, check the parts, pick an agent and press **Generate**. This works
with automatic refresh off.

From the command line, preview first. Nothing is sent to an agent:

```sh
roomia vault explain --part docs
```

Then generate, naming the agent:

```sh
roomia vault explain --part docs --apply --agent codex
```

Repeat `--part` for more parts, and add `--language` to override the app's language. If you give
a part name that does not exist, the error lists the valid names.

Add `--parallel 4` to send up to four writer calls at once. The CLI accepts 1 to 8 and
defaults to 1. The app and automatic refresh use 1. Each batch waits for its slowest call.
One run holds the room lock and files replies in plan order. Each prompt uses source ranges
and project paths, so running calls together loses no context from earlier notes.

On stop or failure, no new calls start. Calls already out finish and their answers are saved.
A failed run reports the error after saving the other replies.

Manual generation works on whole parts, not only on changed files or stale claims. For a part
that was already fully written, expect to pay for all of it again. There is currently no command
or button that rewrites only the stale claims.

## Interrupted or failed runs

Answers already received are saved in the room's `wiki-run.json`. Running the same manual command
again continues from there, asking only about what is still unanswered. A file that has changed
size since is asked about again. A call with no saved answer may have used quota and will be sent
again. **Stop** in the app lets the current call finish first.

Turning automatic refresh off stops it before its next call.

Do not count on an automatic refresh to finish interrupted work:

- If another run is already going, the queued work waits for a later landed job.
- After a stopped pass or a failed call, the part stays queued but its list of changed files does
  not. A later pass acts only on files changed by newer jobs.
- If the process is killed, the work it had taken from the queue may be lost.

In these cases, check `vault-wiki-auto.log` in the room folder and generate the affected parts by
hand. Only one run can write the wiki in a room at a time.

## Protect your own notes

Generated pages live in the room's `vault/wiki/` folder. Roomia replaces a page there only if it
is empty or still exactly as Roomia wrote it. If you edit a generated page, or write your own page
at the same path, it is kept as it is. A manual command line run lists these pages under
`Kept as a person left them`.

- Keep long-lived notes in your own files, outside `vault/wiki/`.
- An edited page no longer receives updates. To get generated content again, move your text
  somewhere else, delete the page, and generate its part again.
- This protection covers **pages**, not claim records in `vault/claims/`. A refresh can rewrite a
  claim, including one you edited by hand. The hand-edited version is committed to the vault's git
  history before it is replaced.
