#!/bin/sh
# Open or close the moater side panel on the right of the current tab (ctrl+b d), or show
# its file search (ctrl+b t). herdr runs this with its plugin env. The pane starts in the
# focused pane's directory, so moater shows that repo. A tab never gets a second panel.
#   pane.sh toggle  close it when the tab has one, else open it (key binding)
#   pane.sh open    open it unless the tab already has one
#   pane.sh search  open it, or use the open one, with the tree and its search focused
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
mode="${1:-toggle}"
context="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"

existing=$("$herdr" pane list | jq -r --arg tab "${HERDR_TAB_ID:-}" \
  '.result.panes[] | select(.label == "moater" and .tab_id == $tab) | .pane_id' | head -n 1)

if [ -n "$existing" ]; then
  case "$mode" in
    toggle) exec "$herdr" plugin pane close "$existing" ;;
    search)
      # The running pane polls for this file; keep the name in step with
      # session::search_request_file in src/session.rs.
      state="${XDG_STATE_HOME:-$HOME/.local/state}/moater"
      mkdir -p "$state"
      : > "$state/search-$(printf '%s' "$existing" | tr ':' '_')"
      exec "$herdr" plugin pane focus "$existing"
      ;;
  esac
  exit 0
fi

# herdr splits the tab in half, which gives the panel room to read a file beside the agent.
# The panel takes the focus only for the search, where you type next.
focus=--no-focus
start=
if [ "$mode" = search ]; then
  focus=--focus
  start=search
fi
cwd=$(printf '%s' "$context" | jq -r '.focused_pane_cwd // empty')
exec "$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint viewer \
  --placement split --direction right "$focus" --target-pane "$HERDR_PANE_ID" \
  --env "MOATER_VIEW=diff" ${start:+--env "MOATER_START=$start"} ${cwd:+--cwd "$cwd"} >/dev/null
