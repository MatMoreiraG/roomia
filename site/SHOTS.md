# Landing page screenshots

Capture each at a suggested window size of **1600 × 1000**. Use a sample room with realistic tasks and notes. Keep the active tab and the requested details in frame. Use sample account labels and project content that can be published.

| `data-shot` | Tab and view | What must be visible | Suggested filename |
| --- | --- | --- | --- |
| `leader` | Leader tab | The leader terminal with a short delegation exchange, the agent chairs along the bottom with occupied seats, and the quota bar with a readable window and usage reading. | `leader.png` |
| `jobs` | Jobs tab | Several jobs running at once, with readable task titles, agent names and running states. Keep the list in view. | `jobs.png` |
| `project-blame` | Project tab, blame view (planned) | Once implemented, open a source file containing changes by different agents. Keep the code, line numbers and per-line AI attribution visible. | `project-blame.png` |
| `memory-graph` | Memory tab, Graph view | A populated vault with many visible nodes and edges. Choose a zoom level that shows individual nodes and connections across groups. | `memory-graph.png` |
| `memory-note` | Memory tab, note detail | An open note with a readable title and body, an outgoing wikilink, and the “Linked from” backlinks list in the same frame. | `memory-note.png` |

Save the captures in `site/assets/`. For each capture, replace the corresponding empty `.shot-frame` with the image and meaningful alt text, then remove its “Placeholder” label. Keep the Project frame marked as planned until the feature is implemented.
