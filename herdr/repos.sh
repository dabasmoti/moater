#!/bin/sh
# Open the repos popup (ctrl+b f): repos, git worktrees and agents, with the keys to start
# Claude, make or remove a worktree and move a session to another account. herdr runs this
# with its plugin env. An overlay always covers the active pane.
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
context="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"
cwd=$(printf '%s' "$context" | jq -r '.focused_pane_cwd // empty')
exec "$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint repos \
  --placement overlay --focus \
  --env "MOATER_PLUGIN=$HERDR_PLUGIN_ID" --env "MOATER_VIEW=repos" \
  ${cwd:+--cwd "$cwd"}
