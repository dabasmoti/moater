#!/bin/sh
# Open moater-quote as an overlay on the focused agent pane. herdr runs this with its plugin env.
# An overlay always covers the active pane (herdr refuses --target-pane for it), so the
# target is the focused pane from the context.
# The text you selected in herdr, if any, goes to moater-quote through a file in the plugin
# state dir, so it never passes through a command line.
#   quote.sh         quote text with a comment into the agent's input
#   quote.sh files   pick a file path from the agent output and show it in moater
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

state="${HERDR_PLUGIN_STATE_DIR:-${TMPDIR:-/tmp}}"
selection="$state/quote-selection.txt"
umask 077
printf '%s' "$context" | jq -r '.selected_text // empty' > "$selection"

exec "$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint quote \
  --placement overlay --focus \
  --env "MOATER_QUOTE_TARGET=$target" --env "MOATER_QUOTE_SELECTION=$selection" \
  --env "MOATER_QUOTE_MODE=$mode" --env "MOATER_QUOTE_PLUGIN=$HERDR_PLUGIN_ID"
