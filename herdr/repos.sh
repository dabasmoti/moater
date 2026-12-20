#!/bin/sh
# Open the repos popup (ctrl+b f): repos, git worktrees and agents, with the keys to start
# Claude, make or remove a worktree and move a session to another account. herdr runs this
# with its plugin env. An overlay always covers the active pane.
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
context="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"
cwd=$(printf '%s' "$context" | jq -r '.focused_pane_cwd // empty')
status=0
opened=$("$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint repos \
  --placement overlay --focus \
  --env "MOATER_PLUGIN=$HERDR_PLUGIN_ID" --env "MOATER_VIEW=repos" \
  ${cwd:+--cwd "$cwd"}) || status=$?
[ -z "$opened" ] || printf '%s\n' "$opened"
[ "$status" -eq 0 ] || exit "$status"

# herdr 0.9 starts a plugin pane at the size of the first pane on screen (for an overlay: the
# whole tab, frame included) and sizes it to its own framed area only at the next layout
# request. Until then the popup is larger than its frame, which cuts off its bottom rows. A
# resize by this amount changes no split, but herdr sizes every pane again after it. A failed
# resize only leaves the first size, so the open's reply and exit status stand.
no_change=0
popup=$(printf '%s' "$opened" | jq -r '.result.plugin_pane.pane.pane_id // empty' 2>/dev/null || true)
if [ -n "$popup" ]; then
  "$herdr" pane resize --pane "$popup" --direction right --amount "$no_change" >/dev/null 2>&1 || true
fi
