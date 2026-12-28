# Wiki validation runbook (#171)

Three gates decide whether the generated wiki and its claim check can be trusted.

| Gate | What it proves | Model calls | Stop when |
|---|---|---|---|
| A | `vault explain` reproduces the bubblewrap wiki | Paid | A file is skipped in silence, anything is charged twice, or the result is not as good as the approved wiki |
| B | The same holds on ripgrep | Paid | The same as Gate A |
| C | The claim check does not attach a claim to the wrong place | None | More than 1% of `Current` verdicts are wrong |

Run Gate C first: it costs nothing, and refreshing claims relies on the check. Then A, then B. When a
gate stops, do not run the next one. Keep the output and report the failure.

No gate result is recorded in this file. Fill the [record](#record) with what a run printed, and
leave a field empty when you did not measure it.

## What you need

- A Roomia source checkout (for the tests) and a `roomia` binary built from it.
- A full (not shallow) local checkout of bubblewrap. For Gate B, one of ripgrep too.
- For Gate A: the approved bubblewrap wiki to compare against. This repository does not hold it, and
  its path is not recorded here. Without it, Gate A cannot pass.
- For Gates A and B: the owner's approval of the price, one agent or account that may be charged,
  and the page language. The bubblewrap wiki was requested in Portuguese (`pt`).

The only baseline numbers in the code are from the earlier bubblewrap run, in
`crates/roomia-core/src/vault/explain.rs`: 58 files, 68 notes, about 270 links, 10 calls (7 writing,
2 joining, 1 review). The writers read 177k tokens and wrote 85k; joining and review read about
16.5M, almost all cache, and wrote about 150k. These are not numbers for `vault explain`, which
makes only writer calls and writes file pages, `All files.md` and `Home.md`. Do not expect the note,
link or call counts to match. Compare what the pages say.

## Offline checks

None of these calls a model. Run them from the Roomia checkout before spending anything.

```sh
# Stop and resume with a fake agent (Linux only).
cargo test -p roomia-cli --test vault vault_explain_stops_and_resumes_without_paying_twice

# Bubblewrap: the file count, the skipped files with reasons, and the estimate.
ROOMIA_EXPLAIN_REPO=/absolute/path/to/bubblewrap \
  cargo test -p roomia-core real_run -- --ignored --nocapture
```

The second test fails unless the checkout's explained and skipped files add up to 58, so it also
tells you whether you have the baseline tree. It uses default settings, not the room's.

## Gate C: replay history

```sh
ROOMIA_CLAIMS_REPLAY_REPO=/absolute/path/to/bubblewrap \
  cargo test -p roomia-core --test claims_replay -- --nocapture
```

The path is the top folder of the checkout. It is only read: the test clones it with `--shared` into
Cargo's scratch folder, and its `HEAD` is the newest commit replayed. Uncommitted changes are not
replayed. With the variable unset or empty, the test replays Roomia's own history up to a pinned
commit, or skips if it cannot. That run does not stand in for the bubblewrap one.

The test (`crates/roomia-core/tests/claims_replay.rs`) fails when:

- more than 1% of `Current` verdicts are wrong;
- there are fewer than 100 `Current` verdicts;
- no claim is quoted (a history of 10 first-parent commits or fewer quotes none);
- the named checkout cannot be replayed.

Keep the whole report: `source`, `claims` (quoted and refused), `checks`, `current` (right by diff,
right by blame, wrong), `needs a look` with false alarms by reason, and every `wrong:` case. Read
each `wrong:` case by hand, also when the test passes. False alarms are reported and do not fail the
gate.

## Gates A and B: explain a repository

### 1. Set up a disposable clone

A fresh clone keeps an earlier run's log, claims and pages out of the counts.

```sh
git clone /absolute/path/to/bubblewrap /absolute/path/to/gate-a
cd /absolute/path/to/gate-a
git rev-parse HEAD                  # record it
git ls-files | wc -l                # record it
roomia init
roomia trust
roomia vault init --no-instructions
```

Check `.roomia/room.toml`:

- `[vault] wiki` is on unless set to `false`. With it off, `vault explain` refuses to run.
- Leave `[vault] wiki_auto_update` off (the default), so that no landed job spends during the gate.

### 2. Dry run

Name each part with `--part`: a crate folder (a folder below the root with a tracked `Cargo.toml`),
else a top folder, else `.` for the files at the root. Name every part, or files will be left
"not explained yet". For ripgrep, the crates under `crates/` are separate parts. A name that is not
a part is refused.

```sh
roomia vault explain --part . --part tests --language pt   # repeat --part for every part
```

Without `--apply` nothing is sent. It prints the calls left, the writer calls of these parts, an
estimate of writer tokens and the language, then `Nothing sent`. The estimate is not a price and
does not include a review.

Stop here and get the price approved.

### 3. Run

This is the step that spends. `--apply` needs `--agent`.

```sh
roomia vault explain --part . --part tests --language pt \
  --apply --agent NAME 2>&1 | tee ../gate-a-run.log
```

The run prints:

- `Explain call N of M: K files` before each call;
- `left out FILE: REASON` for a file kept out of a prompt, such as one with a secret;
- `N notes, N claims` and `refused ...` for each reply;
- `Explain done:` or `Explain stopped:` with calls made, calls left, pages written and claims filed;
- `review packet: ...` with its size, when there are claims to review.

A failed call, or a reply with no readable note, ends the run with an error. Answered calls are
saved. Read the cause before running the same command again, and do not kill a run: a call that is
out with no saved reply is sent again, and may be charged again.

### 4. Check that nothing was skipped in silence

`.roomia/vault/wiki/All files.md` lists every tracked path: a link to its page, `not explained yet`,
or "left out" with the reason (the labels follow the page language).

```sh
grep -c '^- ' ".roomia/vault/wiki/All files.md"   # must equal git ls-files | wc -l
```

The gate fails if the counts differ, or if a path has no page and no reason after a finished run
that included its part. A file whose writer reply had no note stays "not explained yet"; that is
visible, but it is still a file the run did not explain, so list it.

### 5. Check that nothing was charged twice

Each call is a job in `.roomia/jobs/`. Count how often each range was sent:

```sh
jq -r 'select((.task // "") | contains("Write pages of a wiki about a software repository"))
       | .task' .roomia/jobs/*.json \
  | grep -E '^### .*, lines ' | sort | uniq -c | awk '$1 > 1'
```

No output means no range was sent twice. For each line it does print, open both jobs and find out
why. A range sent again after its reply was saved fails the gate. A range sent again after a failed,
killed or noteless reply is expected behaviour, but it was still charged twice: report it and its
tokens to the owner.

Then run the same `vault explain` command without `--apply`. After a complete run it should report
`0 calls to make`. If it does not, name the files still to be asked before spending again.

Count the writer jobs and add up their `input_tokens` and `output_tokens` (`roomia job ID`). Compare
with the estimate. No threshold on the difference is defined; report it.

Do not count from `.roomia/wiki-run.json`: entries are removed from it once their pages are written.

### 6. Check quality

```sh
roomia vault claim check > ../gate-a-claims.txt
```

On the commit you just explained, look into every claim that needs a look.

The run builds a review packet (every claim that needs a look and up to 20 current ones) but sends it
to nobody, and no CLI command prints or sends it. Judge the text by hand: read a sample of claims
against the lines they quote (`roomia vault claim list`), then read the pages. For Gate A, compare
with the approved wiki and write down what is missing, wrong or worse. No numeric quality score is
defined: the owner or leader decides "as good", and the record says who did.

## Record

One block per gate run. Paste printed values; do not estimate them.

```text
Gate:            A / B / C
Date:
Roomia commit:
Repository and commit:
Tracked files (git ls-files):
Listed in All files.md:            (A, B)
Explained / left out / not yet:    (A, B)
Agent, language:                   (A, B)
Price approved by:                 (A, B)
Dry-run calls and tokens:          (A, B)
Writer jobs, input / output tokens:(A, B)
Ranges sent twice:                 (A, B)
Claims filed / refused / need a look:
Current / wrong / percent:         (C)
False alarms:                      (C)
Quality verdict, by whom:          (A, B)
Result:          pass / stop, with the reason
Logs:
```
