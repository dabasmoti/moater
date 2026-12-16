#!/bin/sh
# Show the moater pane on the right of the current tab. herdr runs this with its plugin env.
#   pane.sh open    open it unless the tab already has one
#   pane.sh toggle  close it when the tab has one, else open it (key binding)
#   pane.sh search  like toggle, but it opens focused, in the Explorer with the search open
#   pane.sh focus   move the focus into it, or back to its left pane when it has the focus;
#                   open it, focused, when the tab has none (key binding)
# The pane starts in the focused pane's directory, so moater shows that repo.
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
mode="${1:-toggle}"
context="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"

existing=$("$herdr" pane list | jq -r --arg tab "${HERDR_TAB_ID:-}" \
  '.result.panes[] | select(.label == "moater" and .tab_id == $tab) | .pane_id' | head -n 1)

if [ -n "$existing" ]; then
  case "$mode" in
    toggle | search) exec "$herdr" plugin pane close "$existing" ;;
    focus)
      focused=$(printf '%s' "$context" | jq -r '.focused_pane_id // empty')
      if [ "$focused" = "$existing" ]; then
        exec "$herdr" pane focus --pane "$existing" --direction left
      fi
      # herdr has no "focus pane by id": focus moater as the right neighbour of its left pane.
      left=$("$herdr" pane neighbor --pane "$existing" --direction left |
        jq -r '.result.neighbor.neighbor_pane_id // empty')
      if [ -n "$left" ]; then
        exec "$herdr" pane focus --pane "$left" --direction right
      fi
      echo "moater pane $existing has no left neighbour to focus from" >&2
      exit 1
      ;;
  esac
  exit 0
fi

# The focus and search keys move the focus to the new pane; toggle leaves it on the agent.
no_focus=--no-focus
start=
case "$mode" in
  focus) no_focus= ;;
  search) no_focus= start=search ;;
esac
cwd=$(printf '%s' "$context" | jq -r '.focused_pane_cwd // empty')
exec "$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint viewer \
  --placement split --direction right $no_focus --target-pane "$HERDR_PANE_ID" \
  ${cwd:+--cwd "$cwd"} ${start:+--env "MOATER_START=$start"}
