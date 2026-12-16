#!/bin/sh
# Add the moater key bindings to your herdr config. herdr plugins cannot declare keys,
# so this is a separate step after `herdr plugin install`. Run it again at any time: it
# changes nothing when the bindings are already there.
#
#   ctrl+b d  open or close the moater pane       ctrl+b t  Explorer with the file search
#   ctrl+b f  focus to or from the moater pane    ctrl+b a  quote agent output with a comment
#   ctrl+b i  show a file from the agent output
#
# A key you already bound to something else is left alone and reported. The config is
# copied to config.toml.bak first; if `herdr config check` then fails, the copy is put back.
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
config="${XDG_CONFIG_HOME:-$HOME/.config}/herdr/config.toml"
marker="# moater key bindings"

mkdir -p "$(dirname "$config")"
touch "$config"
if grep -qF "$marker" "$config"; then
  echo "moater: key bindings already in $config"
  exit 0
fi

cp "$config" "$config.bak"
block="
$marker (added by moater herdr/install-keys.sh)"
for pair in "d toggle open or close the moater pane" \
            "f focus focus to or from the moater pane" \
            "t search moater Explorer with the file search" \
            "a quote quote agent output with a comment" \
            "i files show a file from the agent output"; do
  key=${pair%% *}
  rest=${pair#* }
  action=${rest%% *}
  description=${rest#* }
  if grep -qE "^key *= *\"prefix\+$key\"" "$config"; then
    echo "moater: prefix+$key is already bound in $config; skipped ($description)" >&2
    continue
  fi
  block="$block
[[keys.command]]
key = \"prefix+$key\"
type = \"plugin_action\"
command = \"moater.$action\"
description = \"$description\"
"
done
printf '%s' "$block" >> "$config"

if ! "$herdr" config check; then
  mv "$config.bak" "$config"
  echo "moater: herdr config check failed; $config is unchanged" >&2
  exit 1
fi
"$herdr" server reload-config >/dev/null 2>&1 || true
echo "moater: key bindings added to $config (backup: $config.bak)"
