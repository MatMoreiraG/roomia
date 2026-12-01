#!/usr/bin/env bash
# Resume a headless-created Codex session in the interactive TUI inside a PTY, ask about earlier turns,
# then SIGSTOP/SIGCONT and check it still answers. Usage: run_codex_pty.sh <thread_id> <cwd>
D=$(cd "$(dirname "$0")" && pwd); T=$1; cd "$2" || exit 1
STEPS='[["if","trust",8,["\r"]],["quiet",3,25],["rss","idle-after-start"],["mark"],
["send","What codeword and what color did I ask you to remember? Answer in one line."],["sleep",0.5],["sendraw","\r"],
["wait","WALRUS.{0,300}OCHRE|OCHRE.{0,300}WALRUS",90],["quiet",3,30],["rss","after-answer"],
["stop"],["sleep",10],["rss","frozen-10s"],["cont"],["mark"],
["send","What is 123 + 321? Digits only."],["sleep",0.5],["sendraw","\r"],["wait","444",60],["quiet",2,20],["rss","after-thaw"],
["sendraw","\u0003"],["sleep",0.5],["sendraw","\u0003"],["sleep",1]]'
exec timeout 300 python3 "$D/ptydrive.py" "$D/logs/codex-pty" "$STEPS" -- codex resume "$T" -m gpt-6-luna
