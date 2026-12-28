# Model notes

**The menu and the test described here are not in the program yet.** Only the part that stores
results, computes notes and picks a recommendation exists, and nothing uses it so far. Roomia
ships no results.

## What a note is

A note answers one question: of the test tasks this model was given, how many deliveries could be
used as they came? A delivery is usable or it is not; there are no half points. "78% of 9" means
nine test tasks, 78% of them usable.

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
