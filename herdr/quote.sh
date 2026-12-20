#!/bin/sh
# Open moater-quote as a popup (overlay) on the focused pane. herdr runs this with its plugin env.
# An overlay always covers the active pane (herdr refuses --target-pane for it), so the
# target is the focused pane from the context.
# The text you selected in herdr, if any, goes to moater-quote through a file in the plugin
# state dir, so it never passes through a command line.
#   quote.sh         select text in the agent output (or take the text selected in herdr,
#                    or the copied text when it is in the output),
#                    then put it with a comment into the agent's input
#   quote.sh files   pick a file path from the agent output and show it in the popup
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
mode="${1:-quote}"
context="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"

target=$(printf '%s' "$context" | jq -r '.focused_pane_id // empty')
[ -n "$target" ] || target="${HERDR_PANE_ID:-}"
if [ -z "$target" ]; then
  echo "moater-quote: no focused pane" >&2
  exit 1
fi

# moater-quote deletes the file once read; `files` mode reads no selection, so gets none.
# The state dir also keeps the hash of the last clipboard quote mode saw.
selection=""
state=""
if [ "$mode" = quote ]; then
  # A folder only this user can open: in a shared temp folder another user could plant a
  # link where the selection is written.
  state="${HERDR_PLUGIN_STATE_DIR:-${HOME:?}/.local/state/moater}"
  umask 077
  mkdir -p "$state"
  if [ -L "$state" ] || [ ! -d "$state" ]; then
    echo "moater-quote: $state is not a folder" >&2
    exit 1
  fi
  chmod 700 "$state"
  selection="$state/quote-selection.txt"
  # Always a new file: whatever is at the path (a link too) is removed, never written through.
  rm -f "$selection"
  (set -C; printf '%s' "$context" | jq -r '.selected_text // empty' > "$selection")
fi

opened=$("$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint quote \
  --placement overlay --focus \
  --env "MOATER_QUOTE_TARGET=$target" --env "MOATER_QUOTE_SELECTION=$selection" \
  --env "MOATER_QUOTE_MODE=$mode" --env "MOATER_QUOTE_STATE=$state")
printf '%s\n' "$opened"

# herdr 0.9 starts a plugin pane at the size of the first pane on screen (for an overlay: the
# whole tab, frame included) and sizes it to its own framed area only at the next layout
# request. Until then the popup is larger than its frame, which cuts off its bottom rows (the
# comment box's hint and bottom border) and its right columns. A resize by this amount changes
# no split, but herdr sizes every pane again after it; moater-quote redraws on the new size.
no_change=0
popup=$(printf '%s' "$opened" | jq -r '.result.plugin_pane.pane.pane_id // empty' 2>/dev/null || true)
if [ -n "$popup" ]; then
  "$herdr" pane resize --pane "$popup" --direction right --amount "$no_change" >/dev/null 2>&1 || true
fi
