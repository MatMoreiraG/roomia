# Security review: plugins, step 0

**Status: draft, not closed.** This is the record that section 10 of `docs/plugin-design.md` asks for.
The gate closes when no line below says "pending". The code is `main` at `2f458fe` with the pull
requests #404, #405, #406, #407, #409, #410 and #411 on top.

## The gate

| Asked for | State | Evidence |
|---|---|---|
| Threat model | written, to be read by the outside reviewer | `docs/plugins/threat-model-step-0.md` |
| Fuzzing, 8 CPU hours per target, no open crash | 4 of 5 done, `manifest` pending | below |
| Source review by another agent account | **pending** | |
| `log verify --all` clean after a week of use | simulated week done, the owner's real times **pending** | #407, `week.rs` |
| Every finding fixed or accepted by the owner in writing | **pending** | below |

## Milestones of section 11

| | Milestone | State |
|---|---|---|
| 1 | Manifest and check | done |
| 2 | WIT and SDK | done; CI runs the `hello` test since #410 |
| 3 | Runtime process | done |
| 4 | Broker and grants | done; person check and text limits in #411 |
| 5 | Activity log | done with #404, #405 and #409 |
| 6 | Install, export, settings, storage, `room-status` | done |
| 7 | Network | done |
| 8 | Linux sandbox | done |
| 9 | Plugins window | code done; the walk through section 5 by hand on Linux is **pending** |
| 10 | Marketplace | done with #410: two machines, same module |

The Plugins window was checked against the code on GitHub only. The owner has later changes to `app/`
that were not published at the time.

## Fuzzing

Workflow `fuzz`, commit `4c94935` (`main` with the targets of #406), four cores of a GitHub runner.
libFuzzer, inputs up to 64 KiB, 25 seconds and 2 GB per input. Run 52660683610.

| Target | CPU hours | Inputs run | Coverage | Corpus | Result |
|---|---|---|---|---|---|
| `frame` | 8.93 | 649,880,461 | 1792 | 1185 | no crash |
| `archive` | 8.82 | 73,729,198 | 1432 | 709 | no crash |
| `response` | 8.78 | 348,630,999 | 607 | 847 | no crash |
| `log` | 8.82 | 16,126,013 | 4430 | 5171 | no crash; again after #405 and #409: **pending** |
| `manifest` | 3.33 | 42,408,085 | 4967 | 5229 | stopped early, reason not kept; again: **pending** |

## Reviews so far

Two separate agents went over each change, one attacking and one reading for what is not covered. They
work for the author's account, so they do not count as the outside review. Each pull request has their
report. They then went twice more over the failure paths: calls that fail, steps cut halfway, state
that cannot be read.

What they found in the open pull requests is fixed there, with tests. What they found in the code of
`main` is with the owner in private. This record will name it once it is fixed.

## Accepted limits

None is accepted yet. The owner decides about each of these, and about "What is left" in the threat
model:

- One record per call would let a plugin fill the disk. Past 600 calls at once and one more every 10
  seconds, the calls of each second share a record (#405).
- Old log segments are never deleted.
- A clock mark needs more than 2 seconds back, or more than a minute and 43 seconds a day apart from
  the time since the PC booted. On WSL only the first works (#409).
- `log accept-time` turns the clock warning off until the next jump. The marks stay (#409).
- The marketplace is refreshed when the Plugins window opens or by command, not on app start and every
  6 hours as section 8 planned.
- A log whose `ID.head` is damaged blocks its plugin until its files are moved by hand.
- `room-changed` and `granted` are never sent to a plugin.
