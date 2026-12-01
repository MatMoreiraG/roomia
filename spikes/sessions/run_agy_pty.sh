#!/usr/bin/env bash
# Resume a headless-created agy (Antigravity CLI) conversation in the interactive TUI inside a PTY, ask about
# earlier turns, then SIGSTOP/SIGCONT and check it still answers. Usage: run_agy_pty.sh <conversation_id> <cwd>
D=$(cd "$(dirname "$0")" && pwd); C=$1; cd "$2" || exit 1
STEPS='[["if","trust the contents",10,["\r"]],["sleep",5],["rss","idle-after-start"],["mark"],
["send","What codeword and what color did I ask you to remember? Answer in one line."],["sleep",0.5],["sendraw","\r"],
["wait","HERON.{0,300}MAUVE|MAUVE.{0,300}HERON",90],["sleep",3],["rss","after-answer"],
["stop"],["sleep",10],["rss","frozen-10s"],["cont"],["mark"],
["send","What is 123 + 321? Digits only."],["sleep",0.5],["sendraw","\r"],["wait","444",60],["sleep",2],["rss","after-thaw"],
["sendraw","\u0003"],["sleep",0.5],["sendraw","\u0003"],["sleep",1]]'
exec timeout 300 python3 "$D/ptydrive.py" "$D/logs/agy-pty" "$STEPS" -- agy --conversation "$C" --effort low
