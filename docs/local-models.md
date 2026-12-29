# Local models

The `local` agent runs OpenCode on a model served from your own machine. You set up the server
and OpenCode yourself; roomia only checks that the setup below is in place. Roomia never starts
or stops the server, never writes OpenCode's config, and never adds a provider for you.

## Set it up

1. Install OpenCode, so that `opencode models` works in a terminal.
2. Run a local server with a model loaded. Either:
   - LM Studio: load a model and start its local server (port 1234 by default), or
   - llama.cpp: `llama-server -m model.gguf --port 8080` (8085 works too).
3. Add a provider named `local` to OpenCode's own config, `~/.config/opencode/opencode.json`.
   It uses the `@ai-sdk/openai-compatible` package, and its `baseURL` is the server's address
   ending in `/v1`. Use the global file: roomia asks `opencode models` from outside your project,
   so a project's `opencode.json` is not seen by its check.

   For llama.cpp, which serves one model whatever name a request gives, name the model `local`:

   ```json
   {
     "$schema": "https://opencode.ai/config.json",
     "provider": {
       "local": {
         "npm": "@ai-sdk/openai-compatible",
         "name": "llama.cpp",
         "options": { "baseURL": "http://127.0.0.1:8080/v1" },
         "models": {
           "local": { "name": "Local model" }
         }
       }
     }
   }
   ```

   For LM Studio, the model key is the id LM Studio lists at `http://127.0.0.1:1234/v1/models`,
   for example `qwen3-8b`:

   ```json
   {
     "$schema": "https://opencode.ai/config.json",
     "provider": {
       "local": {
         "npm": "@ai-sdk/openai-compatible",
         "name": "LM Studio",
         "options": { "baseURL": "http://127.0.0.1:1234/v1" },
         "models": {
           "qwen3-8b": { "name": "Qwen3 8B" }
         }
       }
     }
   }
   ```

   Run `opencode models` and check that `local/...` is in the list.
4. Pick the model roomia runs. By default it is `local/local`, so the llama.cpp example above
   needs nothing more. Otherwise mark your model Direct for the `local` account, on the app's
   Models and efforts page or in `~/.config/roomia/settings.json`:

   ```json
   { "model_permissions": { "accounts": { "local": { "models": { "local/qwen3-8b": "direct" } } } } }
   ```

   Roomia runs the first model marked Direct there. The menu of models offers no choice for the
   local agent, and a `model` key in the `[local]` table of `routing.toml` is ignored.

## How roomia checks it

Without a helper command (below), the local agent is available only when all three checks pass:

1. **A server answers.** With `url` set in the `[local]` table of the room's `routing.toml`,
   roomia asks only that server (`GET <url>/v1/models` must answer 200). Without it, roomia
   tries, in order, LM Studio on `127.0.0.1:1234` (`GET /v1/models`), then llama.cpp on
   `127.0.0.1:8080` and `127.0.0.1:8085` (`GET /health`), one second each, and uses the first
   that answers.

   ```toml
   [local]
   url = "http://127.0.0.1:1234"  # http:// only; a trailing /v1 is dropped
   ```

2. **OpenCode lists a `local` model.** `opencode models` prints at least one id starting with
   `local/`. Roomia keeps the list in `$XDG_CACHE_HOME/roomia/opencode-models.json`
   (`~/.cache/roomia/` by default): a list with a
   `local/` model is kept for a day; a list without one is read again after five minutes, so a
   provider you just added shows up soon.
3. **The power rule passes.** `power` in the `[local]` table is `battery_pauses` (the default:
   the local agent pauses while the machine runs on battery) or `always`. A machine whose power
   source roomia cannot read (anything but Linux) counts as on mains.

   ```toml
   [local]
   power = "always"
   ```

During a call, roomia rechecks only the power rule, about once a second, and stops the call if
it fails.

## What the app shows

The local agent's row says `Available`, or `Not available:` followed by the first check that
fails:

- `no local server found (tried LM Studio on :1234, llama.cpp on :8080 and :8085)`, or
  `no local server answers at <url>` when `url` is set;
- ``OpenCode has no `local` provider; see docs/local-models.md``;
- ``OpenCode or its sandbox is not installed, or `opencode models` failed; see docs/local-models.md``;
- `on battery`.

The leader's briefing shows the same line.

## Optional helper command

If an executable named `llm-local` is on your `PATH` (or `ROOMIA_LOCAL_CTL` names another
command), it decides instead of the checks above, as before. Roomia runs it with one argument
from the room's workspace:

- `ok`: exit 0 when the local model may run now;
- `status`: its first line of output is the reason shown when it may not;
- `start` and `stop`: start the server before a call when it is not answering, and stop it
  after a call that lost the `ok` gate, unless another job or a busy slot still uses it.

The app reads `socket=on|off`, `lid=open|closed`, `server=running|stopped`, `gpu=NN°C` and the phrases `on battery`,
`lid closed` and `too hot` in that line; anything else shows as `Not available`. The older Portuguese words `tomada`, `tampa` and `servidor` are still accepted until the helper script is migrated.
