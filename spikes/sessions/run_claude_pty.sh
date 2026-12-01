#!/usr/bin/env bash
# Resume a headless-created Claude Code session in the interactive TUI inside a PTY, ask about earlier turns,
# then SIGSTOP/SIGCONT the process and check it still answers. Usage: run_claude_pty.sh <session_id> <cwd>
D=$(cd "$(dirname "$0")" && pwd); S=$1; cd "$2" || exit 1
STEPS='[["if","Enter to confirm",10,["\u001b[B","\r"]],["quiet",3,25],["rss","idle-after-start"],["mark"],
["send","What codeword and what color did I ask you to remember? Answer in one line."],["sleep",0.5],["sendraw","\r"],
["wait","PELICAN.{0,300}TEAL|TEAL.{0,300}PELICAN",90],["quiet",3,30],["rss","after-answer"],
["stop"],["sleep",10],["rss","frozen-10s"],["cont"],["mark"],
["send","What is 123 + 321? Digits only."],["sleep",0.5],["sendraw","\r"],["wait","444",60],["quiet",2,20],["rss","after-thaw"],
["sendraw","\u0003"],["sleep",0.5],["sendraw","\u0003"],["sleep",1]]'
exec timeout 300 python3 "$D/ptydrive.py" "$D/logs/claude-pty" "$STEPS" -- env -u CLAUDE_CODE_CHILD_SESSION -u CLAUDE_CODE_SESSION_ID -u CLAUDE_PID -u CLAUDECODE -u CLAUDE_CODE_SESSION_ATTENDED -u CLAUDE_CODE_ENTRYPOINT -u CLAUDE_CODE_EXECPATH -u CLAUDE_CODE_MESSAGING_SOCKET -u CLAUDE_CODE_MESSAGING_TOKEN -u CLAUDE_CODE_CHILD_NOTES_DIR -u CLAUDE_EFFORT claude --resume "$S" --model claude-haiku-5-5
