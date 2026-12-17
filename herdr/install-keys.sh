#!/bin/sh
# Add the moater key bindings to your herdr config. herdr plugins cannot declare keys,
# so this is a separate step after `herdr plugin install`. Run it again at any time: it
# changes nothing when the bindings are already there.
#
#   ctrl+b d  open or close the side panel         ctrl+b t  search the repo in the panel
#   ctrl+b f  repos, worktrees and agents          ctrl+b a  quote agent output
#   ctrl+b i  show a file from the agent output
#   ctrl+b m  start claude with the account you pick    ctrl+b u  usage of every account
#
# A binding that is already there is skipped, so running it after an update adds only the
# new keys. A binding of an action that was renamed is moved to the new action. A key you
# already bound to something else is left alone and reported. Before the first change the
# config is copied to config.toml.bak; an existing backup is never replaced or deleted, so
# it keeps the config from before moater. If `herdr config check` fails, the config is put
# back as it was before this run.
set -eu
herdr="${HERDR_BIN_PATH:-herdr}"
config="${XDG_CONFIG_HOME:-$HOME/.config}/herdr/config.toml"
marker="# moater key bindings"

mkdir -p "$(dirname "$config")"
touch "$config"
# The config before this run, to put back on failure and to back up when a change follows.
before=$(mktemp)
trap 'rm -f "$before"' EXIT
cp "$config" "$before"
block=""
grep -qF "$marker" "$config" || block="
$marker (added by moater herdr/install-keys.sh)"
added=0
# Renamed actions, "old new description": the user's key stays, the action changes.
for rename in "focus repos repos, worktrees and agents in a popup"; do
  old=${rename%% *}
  rest=${rename#* }
  new=${rest%% *}
  description=${rest#* }
  if grep -qF "command = \"moater.$old\"" "$config"; then
    sed -e "s/^command = \"moater\.$old\"\$/command = \"moater.$new\"/" \
        -e "/^command = \"moater\.$new\"\$/{n;s/^description = .*/description = \"$description\"/;}" \
        "$config" > "$config.tmp"
    mv "$config.tmp" "$config"
    added=$((added + 1))
  fi
done
for pair in "d toggle open or close the moater side panel" \
            "f repos repos, worktrees and agents in a popup" \
            "t search search the repo files or text in the side panel" \
            "a quote quote agent output with a comment" \
            "i files show a file from the agent output" \
            "m claude start claude with the account you pick" \
            "u usage plan usage of every Claude account"; do
  key=${pair%% *}
  rest=${pair#* }
  action=${rest%% *}
  description=${rest#* }
  if grep -qF "command = \"moater.$action\"" "$config"; then
    continue
  fi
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
  added=$((added + 1))
done
if [ "$added" -eq 0 ]; then
  echo "moater: key bindings already in $config"
  exit 0
fi
[ -e "$config.bak" ] || cp "$before" "$config.bak"
printf '%s' "$block" >> "$config"

if ! "$herdr" config check; then
  cp "$before" "$config"
  echo "moater: herdr config check failed; $config is unchanged" >&2
  exit 1
fi
"$herdr" server reload-config >/dev/null 2>&1 || true
echo "moater: key bindings added to $config (backup: $config.bak)"
