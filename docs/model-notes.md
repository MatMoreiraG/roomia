# Model notes

Roomia ships no results. Until you have some, the menu says "unrated" on every row.

Run `roomia scores test --agent NAME --model MODEL` to see the plan. Add `--yes` to spend
quota and run it, or `--resume --yes` to continue. Results stay on this computer unless you send
them. `--json` prints
the plan and each session as JSON, one object per line.

In the desktop app, press **Test** on the Quota card. You pick the agent, model, effort and size,
see the plan and its cost, and confirm before anything runs. Stopping, or closing the window or the
app, ends the test. The session that was running is lost, finished ones are kept, and you can
continue later. The same window lists the notes.

Clean sessions require Linux, bubblewrap with user namespaces, and a Claude or Codex CLI
with its own file-based login. Only the task folder is writable on the host. The CLI gets
a fresh home and a read-only login file. If sign-in needs updating, refresh it outside
the test before resuming. Other services and saved keys or tokens are refused.

## Keep a result, or send it

When a run ends you choose: keep the result on this computer (the default), or send it to roomia
as well. A result you kept can be sent later, with `roomia scores send` or from the list of
results in the app.

```
roomia scores send [--service NAME] [--model M] [--effort E]
roomia scores send --confirm SHA256
```

The first command builds the file, saves it in the `outbox` folder next to the results and shows
all of it. Nothing is sent. At a terminal it then asks; elsewhere, the second command sends the
file that was shown, and refuses one that changed since. Sending opens a pull request on
`MatMoreiraG/roomia` with your own GitHub login, through `gh`, from a fork in your account. If
`gh` is missing or fails, roomia gives you the saved file and opens the page where you can add
it. There is no server, no upload in the background and no setting to always send.

- **What goes:** for each session, the four records (problem, submission, evidence, score) and the
  files the model delivered. They are public, and labelled "from the community".
- **What never goes:** your user name, the computer's name, paths, account names or plans, quota
  figures, and anything of your own projects. A session whose delivery holds your home folder,
  user name or computer name, or is not text, is left out, and roomia says which file and why.

Your GitHub login is public in the pull request. The commit uses GitHub's no-reply address, not
your e-mail.

## The menu

A leader can call without a model to see the available choices. For example,
`roomia call auto "Fix the parser" --category build --score 8` requests a score of at
least 8 out of 10. The menu shows the provider, CLI, effort, score, predicted cost and
remaining quota for each choice. No job starts until the leader picks.

Roomia refreshes stale quota readings automatically. Claude's refresh uses a small paid
Haiku call. A dry run reads cached quotas only. Blocked models and choices without enough
quota are left out. Models below the required score in the category are also left out.
The score uses all measured levels in the category, on a scale from 0 to 10.
Unrated choices stay visible. If no choices remain, there is nobody to call.

A direct choice needs no model approval. An ask mark on either the model or effort opens
an approval request. The user has 60 seconds to approve. A denial or timeout lets the
leader pick another row. An optional `model_reason` appears on the request and stays
with the job. The reply that starts a job shows the 5 h and weekly usage at call time.

The leader can say what kind of task it is, with `category` and `level` (both explained below).
If it does not, roomia guesses from the words of the task and says so.

To pick, the leader repeats the call with `menu` and `pick`, or names the agent, model and effort.
A menu can be picked from for 10 minutes, for the same task. If the row can no longer run, for
example because the quota ran out, roomia starts nothing and answers with a new menu. In a
terminal, pick by naming the agent, `--model` and `--effort`.

A call that continues a job keeps that job's model. Local agents take no model, so they start at
once. Work roomia starts by itself, such as the backlog, never gets a menu.

## What a note is

A note answers one question: of the test tasks this model was given, how many deliveries could be
used as they came? A delivery is usable or it is not; there are no half points. "78% of 9" means
nine test tasks, 78% of them usable. A "?" after it means few tests: fewer than 30.

A note belongs to one setup: the service, the model, the effort and the version of its command
line program. The same model at two efforts has two notes. Two accounts of the same service share
one.

When a category has several kinds of task, each kind counts the same, however many tests it had.
So the percentage can differ from a plain count. A note also has a range, because a few tests can
mislead. A model with no tests says "not tested", never 0%.

Runs that failed because of the provider or the test itself do not count. Neither do repeated
runs, or runs that another model answered.

All notes are provisional for now. A higher note does not show that one model is better than
another: that needs both to be compared on the same tasks, which has not been done.

## Categories

- **Build**: write or change code, or operate a system.
- **Analyze**: work with data, read material and answer from it, or review something.
- **Document**: write a document.
- **Plan**: work out a plan.

What counts is what you ask for. A program that reconciles accounts is Build; the reconciled
accounts are Analyze; instructions for reconciling them are Document.

## Levels

The level is the time a skilled person would need:

1. up to 15 minutes;
2. up to an hour;
3. up to four hours.

## See the notes

```
roomia scores [--category build|analyze|document|plan] [--level 1|2|3] [--model TEXT]
              [--edition NAME] [--details] [--json]
```

One row for each service, model and effort, with a note in each category. It takes all levels
together unless you give `--level`, and the newest edition of the test unless you give
`--edition`. `--model` keeps the models whose name holds the text. The notes are those of the
latest tested version of the command line program, as in the menu.

`--details` adds, for each row, every level and kind of task with its usable runs and range, the
program's version, the dates, and where the runs came from: shipped with roomia, this computer or
the community. A note adds the runs of all sources together; the details list each source on its
own. `--json` prints the same data for scripts.

It only reads the result files: no agent runs, no quota is used and nothing goes on the network.

## What a note does not measure

Writing style, design taste, images and personal advice. A note says nothing about them.

## How the recommended one is chosen

Roomia recommends one qualifying rated choice when possible. Free models come first.
For paid models, roomia uses measurements from previous jobs to predict the share of
the remaining quota a call will use. The smallest share wins. Unknown costs come last.
More remaining quota breaks a tie, followed by name. If all eligible models are unrated,
roomia applies the same cost and quota rules to them.

The leader may pick any row. When the user names a model, the leader uses that model
and the usual permission and quota checks still apply.

## Where the files are

In the `scores` folder inside roomia's config folder: `~/.config/roomia/scores/`, or
`$XDG_CONFIG_HOME/roomia/scores/` if you set that variable. There is one text file per edition of
the test, named `<edition>.jsonl`, with one result per line. The empty `.lock` file next to it
keeps two writers apart.

You can delete, copy or move these files while roomia is not writing to them. Notes are computed
from them each time, so deleting a file only removes its results, and putting it back restores
them.
