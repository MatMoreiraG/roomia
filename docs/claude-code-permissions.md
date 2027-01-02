# Allowing roomia calls in Claude Code

Claude Code asks before each tool call. The lists below let the leader use roomia without a prompt every time. Allow only what you accept.

Put the rules in `.claude/settings.json` inside the project, or in `~/.claude/settings.json` for every project. The tool names below assume roomia is loaded as the plugin `roomia`. If you added `roomia mcp` as an MCP server under another name, replace `plugin_roomia_room` with `NAME`, so a tool reads `mcp__NAME__call_agent`.

## Read only

These tools do not change your files or start jobs. Two have a side effect: `quota` with `refresh` can spend tokens, and `inbox` and `readmail` mark what they return as read or delivered.

```json
{
  "permissions": {
    "allow": [
      "mcp__plugin_roomia_room__room_status",
      "mcp__plugin_roomia_room__quota",
      "mcp__plugin_roomia_room__inbox",
      "mcp__plugin_roomia_room__readmail",
      "mcp__plugin_roomia_room__awaitmail",
      "mcp__plugin_roomia_room__job_result",
      "mcp__plugin_roomia_room__job_status"
    ]
  }
}
```

## Start or change work

These tools spend quota or change state. Leave them out to be asked each time.

```json
{
  "permissions": {
    "allow": [
      "mcp__plugin_roomia_room__call_agent",
      "mcp__plugin_roomia_room__job_dismiss",
      "mcp__plugin_roomia_room__job_cancel",
      "mcp__plugin_roomia_room__meeting_answer",
      "mcp__plugin_roomia_room__plan"
    ]
  }
}
```

## Shell commands

```json
{
  "permissions": {
    "allow": ["Bash(roomia jobs:*)", "Bash(roomia quota:*)"]
  }
}
```

Keep `git push` and `rm -rf` out of the allow list.

## What these rules do not cover

The rules live in the leader's own CLI settings. Roomia's roles and caps limit only the agents it calls, never the leader.
