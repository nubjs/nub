#!/bin/sh
# PreToolUse hook for Claude Code and Codex: starts host-guard-hook.mjs, which holds
# the rules, only for a command they could refuse. Starting Node costs ten times what
# this does, before every shell command an agent runs, and over half of them name
# nothing the rules look for. See scripts/host-guard-patterns.mjs.
here=${0%/*}
payload=$(cat)
text=$payload
# The agent's own description of the command, which no rule reads, when it comes last.
case ${payload##*',"description":"'} in
  *'"command":'* | *'"cwd":'*) ;;
  *) text=${payload%,\"description\":\"*} ;;
esac
# grep is slower than Node on a very long command. Only its "no match" skips the
# rules: any error runs them.
if [ "${#text}" -le 16384 ]; then
  printf '%s\n' "$text" | LC_ALL=C grep -qE -f "$here/host-guard-hook.patterns" 2>/dev/null
  [ $? -eq 1 ] && exit 0
fi
printf '%s' "$payload" | exec node "$here/host-guard-hook.mjs"
