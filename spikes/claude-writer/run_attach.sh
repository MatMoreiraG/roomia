#!/usr/bin/env bash
# Attach to a running Claude Code background session in a PTY, check history, send one turn, detach.
# Usage: run_attach.sh <short_id> <cwd>
D=$(cd "$(dirname "$0")" && pwd); ID=$1; cd "$2" || exit 1
STEPS='[["wait","ZEBRA-7",30],["quiet",2,15],["rss","attached-idle"],["mark"],
["send","Also remember the color RED. Reply only OK."],["sleep",0.5],["sendraw","\r"],
["wait","OK",60],["quiet",3,30],["sendraw","\u001a"],["sleep",2]]'
exec timeout 180 python3 "$D/../sessions/ptydrive.py" "$D/logs/attach" "$STEPS" -- \
  env -u CLAUDECODE -u CLAUDE_CODE_ENTRYPOINT -u CLAUDE_CODE_SESSION_ID -u CLAUDE_PID claude attach "$ID"
