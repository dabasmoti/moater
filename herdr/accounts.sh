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

exec "$herdr" plugin pane open --plugin "$HERDR_PLUGIN_ID" --entrypoint accounts \
  --placement overlay --focus \
  --env "MOATER_ACCOUNTS_MODE=$mode" --env "MOATER_ACCOUNTS_DIR=$dir" \
  --env "MOATER_ACCOUNTS_WORKSPACE=$workspace" --env "MOATER_ACCOUNTS_LABEL=$label"
