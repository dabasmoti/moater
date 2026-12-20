#!/bin/sh
# Open the Claude account picker as an overlay on the focused pane. herdr runs this with
# its plugin env.
#   accounts.sh start  pick an account; claude starts with it in a new tab, in the focused
#                      pane's folder (key binding)
#   accounts.sh view   show the usage of every account only (key binding)
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
mode="${1:-start}"
context="${HERDR_PLUGIN_CONTEXT_JSON:-{\}}"

target=$(printf '%s' "$context" | jq -r '.focused_pane_id // empty')
[ -n "$target" ] || target="${HERDR_PANE_ID:-}"
dir="$HOME"
workspace=""
label=""
if [ -n "$target" ]; then
  pane=$("$herdr" pane get "$target" 2>/dev/null || true)
  # The folder the pane's program works in, else the one the pane started in.
  dir=$(printf '%s' "$pane" | jq -r '.result.pane | (.foreground_cwd // .cwd) // empty')
  workspace=$(printf '%s' "$pane" | jq -r '.result.pane.workspace_id // empty')
  [ -n "$dir" ] || dir="$HOME"
fi
label=$(basename "$dir")
if [ "$mode" = start ] && [ -z "$workspace" ]; then
  echo "moater-accounts: no focused pane to take the workspace from" >&2
  exit 1
fi

status=0
opened=$("$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint accounts \
  --placement overlay --focus \
  --env "MOATER_ACCOUNTS_MODE=$mode" --env "MOATER_ACCOUNTS_DIR=$dir" \
  --env "MOATER_ACCOUNTS_WORKSPACE=$workspace" --env "MOATER_ACCOUNTS_LABEL=$label") || status=$?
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
