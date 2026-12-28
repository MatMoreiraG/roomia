# Model notes

Roomia ships no results. Until you have some, the menu says "not tested" on every row.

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

When a leader calls an agent without naming a model, roomia starts nothing. It answers with a
menu: the models that could do the task, each with its note, its cost and what is left of its
quota. The leader picks one. `roomia call` prints the same menu as a table.

- **What is listed.** Models you marked direct or ask, and models with test results. Blocked ones
  never show. Models without a mark are only counted.
- **"needs a reason"** means the call must also say why it wants that model (`model_reason`).
- **"(recommended)"** marks one row, and only when at least one row has test results for that kind
  of task. The leader can pick any other.
- **Cost** is the share of the account's tightest limit the task should use, or "free". It says
  "unknown" when there are too few earlier jobs to tell.
- **Order.** The recommended row first, then the cheapest. Accounts out of quota come last, with
  the time they reset.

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

Roomia estimates what giving the task to each model would use up, and recommends the lowest:

- the share of your remaining quota the task should take (nothing for a free model), plus
- the chance that the delivery is not usable, times the cost of putting that right.

That last cost is set to 3% of the remaining quota. It is a starting guess, not a measurement.

With few tests, the estimate stays closer to one half, and also looks at the same model's results
one level up or down. A model with no tests at that level is given an even chance, and is marked
as not tested. It can still be recommended if it is cheap enough.

Models with no quota left are never recommended. Models whose cost is unknown come after all the
others. When two are equal, the one with more quota left comes first.

## Where the files are

In the `scores` folder inside roomia's config folder: `~/.config/roomia/scores/`, or
`$XDG_CONFIG_HOME/roomia/scores/` if you set that variable. There is one text file per edition of
the test, named `<edition>.jsonl`, with one result per line. The empty `.lock` file next to it
keeps two writers apart.

You can delete, copy or move these files while roomia is not writing to them. Notes are computed
from them each time, so deleting a file only removes its results, and putting it back restores
them.
