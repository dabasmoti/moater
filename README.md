# moaterminal

A [herdr](https://herdr.dev) plugin for agent work: a side panel with the diff, file tabs
and a file tree with search for the repo your agent works in, popups to quote agent
output and to show files from it, git worktrees, and Claude accounts with their usage. Each feature has its own key; nothing shows until you
press one. The commands, the plugin id and the repo use the short name `moater`.

![An agent with the moater side panel: file tabs and the file tree](docs/images/hero.svg)

| Key | What opens |
| --- | --- |
| `ctrl+b d` | the side panel on the right half of the tab: the Diff tab, file tabs and a file tree. Press it again to close it |
| `ctrl+b t` | the side panel (opened, or the open one) with the tree and its file or text search focused |
| `ctrl+b a` | the agent output as an overlay: select text by mouse or keys, comment, and both go to the agent input |
| `ctrl+b i` | a popup with the file paths in the agent output; it shows the one you pick |
| `ctrl+b f` | a popup with the repos, git worktrees and agents: go to an agent, start Claude, make or remove a worktree, move a session to another account |
| `ctrl+b m` | a popup with the usage of every Claude account; Claude starts in a new tab with the one you pick |
| `ctrl+b u` | the same usage popup, to look only |

moater never stages or commits. It types into an agent's input only when you send a
comment, and it never presses Enter there: you read and submit. Git runs with
`GIT_OPTIONAL_LOCKS=0`, so it never takes `index.lock` while agents commit.

## Install

You need herdr 0.9.0 or later, Rust (`cargo`), `git` and `jq`. macOS or Linux (the
Claude account usage is macOS only).

1. Install the plugin. herdr shows the source and the build command, then builds it with
   `cargo build --release --locked`:

       herdr plugin install dabasmoti/moater --ref v0.2.2

2. Add the key bindings to `~/.config/herdr/config.toml`. A backup goes to
   `config.toml.bak`; keys you already use for something else are skipped and reported.
   Run it again after an update: it adds new keys and moves renamed ones.

       herdr plugin action invoke install-keys --plugin moater

To update, run `herdr plugin install dabasmoti/moater --ref <new tag>`, then step 2. To
remove it, run `herdr plugin uninstall moater` and delete the `# moater key bindings`
block from your config.

## Side panel (`ctrl+b d`, `ctrl+b t`)

`ctrl+b d` opens the panel on the right half of the tab, and closes it. `ctrl+b t` opens
it (or uses the open one) with the tree and its search focused. A tab never gets a second
panel. Click the panel to use keys in it; `?` shows all keys (`j` / `k`, `PgUp` / `PgDn`
or the wheel scroll the list in a short pane).

The top row is the tab bar: the **Diff** tab, then one tab per open file. At its right
end, `≡ tree` shows or hides the file tree, and `⤢` maximizes the panel over the tab (herdr
zoom) or puts it back.

![File tabs with syntax colours](docs/images/file-tab.svg)

- `[` / `]` or a click: the previous / next tab. `x` or a click on its `×` closes a file
  tab. The Diff tab never closes.
- Tabs that do not fit are counted at the ends of the bar (`‹ 3`, `2 ›`); a click on a
  count shows the nearest hidden tab.
- A file opened from the tree while you move the cursor is a preview: its tab has no `×`
  and the next preview replaces it. `Enter` or a click on the tab keeps it open.
- `z` or `⤢`: maximize the panel, or back to the split.
- The open tabs, their scroll, the shown tab, the open folders and the tree cursor are
  saved per repo in `~/.local/state/moater/session-*.json` (or under `$XDG_STATE_HOME`).
  A panel that opens on the repo again brings them back.

### Diff tab

- The repo is the one of the focused pane. When the agent in the tab runs in that checkout
  and moves into a git worktree, the panel follows it there. A shell focused in another
  worktree keeps that worktree. `a` goes to the agent's repo and follows it from then on.
- `w` lists the main checkout and every worktree of the repo, with the shown one marked `●`.
  Type to filter it by branch and path (fuzzy, like the file search); `↑` / `↓` or
  `ctrl+n` / `ctrl+p` move, `Enter` or a click shows it and stops following the agent until
  `a`. `Esc` clears the text and puts the cursor back on the shown checkout, then closes.
  A worktree whose folder is gone is dim and cannot be picked. When the worktree you
  picked is removed, the footer says so and the panel follows the agent again.
- The diff takes the full width. The header row shows the repo, the branch, the base, the
  file (`▾ 2/5 path`) with its +/- counts, and the hunk.
- `Tab`, or a click on the header, opens the changed files over the diff: every
  uncommitted change vs HEAD (staged, unstaged, untracked), with +/- counts. In a
  worktree, the files and the diff are against the commit its branch left `origin/main`
  at (or `origin/HEAD`, `main`, `master`): its commits plus its edits, like a pull request.
  `j` / `k` move, `Enter`, `Esc` or a click on a file closes the list.
- `{` / `}`: the previous / next changed file, without the list.
- Red/green with line numbers; `f` shows the whole file; `n` / `N` jump between hunks.
  It refreshes every 2 s.
- `e` opens the file in a new herdr split: `$MOATER_EDITOR`, else `$VISUAL`, `$EDITOR`, `vi`.

![Diff tab](docs/images/diff.svg)

![The changed files over the diff](docs/images/changed-files.svg)

### Find in the shown file

`ctrl+f` in a file tab or the Diff tab opens a find bar at the bottom of the panel:
`find: <text>   3/12`. Type the text: every place it occurs is highlighted, the current
one stronger, and the view goes to the first one at or after the top line (and scrolls
sideways when it is off screen). A text with no capital letter matches any case. In the
Diff tab, only the lines of the file are searched, not the line numbers or the hunk rows.

- `Enter` or `↓`: the next match. `↑`: the previous one. Both wrap at the ends.
- `Backspace` edits the text, `ctrl+u` clears it.
- `Esc` closes the bar; the view stays where it is. The next `ctrl+f` brings the text back.

![Find bar with highlighted matches](docs/images/find.svg)

### File tree and search

`t` or `≡ tree` shows the tree on the right part of the panel, beside the shown tab. `j`
/ `k` move and show the file under the cursor as a preview; `Enter`, `l` or a click opens
a folder, or opens the file in a tab and hides the tree. `h` closes a folder. `Esc` or `t`
hides the tree. Ignored files are dimmed.

`/` (or `ctrl+b t`) opens the search box at the top of the tree. `Tab` in it switches
between two modes; the box shows the mode:

- **files**: the repo's tracked and untracked (not ignored) files, by fuzzy name match,
  best first (at most 200).
- **text**: `git grep` for a plain text (no regex). The words are the text; trailing
  words with `*` or `?`, or that end with `/`, are the files to look in. `fn main *.rs`
  looks for "fn main" in `.rs` files in any folder; `todo src/` looks under `src/`.
  The search ignores case when the text has no capital letter. It runs 200 ms after you
  stop typing, and keeps at most 500 matching lines (the box says when there are more).
  The results are a tree: the folders that hold matches (a chain of single folders is
  one row, `a/b/`), and under them each file with its first match beside its name,
  highlighted. `Enter` or `→` on a file with more matches lists them under it as
  `line: text` rows; `←` folds them again. `Enter` on a match, or on a file with one
  match, opens the file at that line.

Type to change the query; the arrows or `ctrl+n` / `ctrl+p` move and show a preview;
`Enter` or a click opens the file in a tab (a text hit opens at its line, which is marked
and where `v` starts); `Esc` closes the search.

![File search](docs/images/file-search.svg)

![Text search results as a tree](docs/images/text-search.svg)

### Comment on lines

In the Diff tab or a file tab:

1. Select lines:
   - Mouse: drag over the lines. Releasing the button opens the comment box. A click on a
     line number comments on that one line.
   - Keys: `v` selects the first line on screen (or the line a text hit opened at), `j` /
     `k` extend, `c` or `Enter` opens the comment box, `Esc` cancels.
2. Type the comment. `alt+Enter` or `ctrl+j` adds a new line. `Esc` closes the box.
3. Press `Enter`.

moater types into the agent input `path:lines`, the lines as `> ` quote lines (in a diff
with their `+` / `-` signs, in a file without their shared indent), a blank line and the
comment. It never presses Enter there. The agent is the pane on the left of the panel when
it runs an agent, else the first agent of the repo.

- In the split, the focus then moves to the agent, so you read and send.
- While the panel is maximized, moater keeps the focus and stays maximized, so you can
  search, open files and comment many times. Each comment adds to the agent input after
  a blank line; nothing already there is replaced. The footer shows how many comments
  wait there (for example `3 comments in claude input, not sent`). Press `z` to go back
  to the split, then read and send them all in the agent.

moater takes the mouse, so the terminal does not select text in it. Hold `shift` while
you drag to select text the terminal way (to copy it).

![Marked lines with the comment box](docs/images/comment.svg)

## Quote agent output (`ctrl+b a`)

1. Focus an agent pane and press `ctrl+b a`. moater-quote opens as an overlay on that
   pane.
2. If text was selected in herdr (in a shell pane, or with copy mode `ctrl+b [`), it is
   the quote. Else, if the clipboard holds a text that is in the pane's recent output
   (spaces and line breaks aside), that text is the quote: a mouse drag in Claude copies
   the text it selects. The pane's screen stays as it is, and only the comment box opens
   at the bottom, over the agent's input. It shows the first quote lines and how many
   more there are. `Tab` drops that quote and opens the selection below; `Esc` closes
   the box. A copy is taken once: the next `ctrl+b a` with the same clipboard opens the
   selection. Else the recent output opens, to select the text in:
   - Mouse: drag over the text. Releasing the button goes to the comment. The wheel scrolls.
   - Keys: `hjkl` / arrows move, `w` `b` words, `0` `$` line start and end, `g` `G` top
     and end, `v` marks the start, `Enter` takes the text from the mark to the cursor (the
     cursor line when nothing is marked).
3. Type the comment in the small box under the selected text. Arrows, `alt+arrows`
   (words), `ctrl+a` / `ctrl+e`, `ctrl+w`, `ctrl+u` and paste work. `alt+Enter` or
   `ctrl+j` adds a new line. `Esc` goes back to the selection.
4. Press `Enter`. The text goes into the agent input and the selection view comes back
   on the same screen, to quote the next text. Each next comment starts after a blank
   line. The bottom bar shows how many comments wait in the input. `Esc` (with nothing
   marked) or `ctrl+c` closes moater-quote. A failed send shows the error and keeps the
   comment in its box. A text selected in herdr gives one comment only.

moater-quote types `> quote` lines, a blank line and the comment into the agent input. It
never presses Enter there: you read and submit. Control characters in the quote are
removed, so quoted text cannot end the paste and send keys. The quote is the rendered
screen text, not the original markdown. The clipboard text is only read: it is shown
only in the box and not written to disk. To know a copy it already took, moater-quote
keeps a hash of the last clipboard (not the text), keyed with a random key of this
install, in the plugin state dir (else `~/.local/state/moater`), a folder only you can open.

![moater-quote: a selection in the agent output](docs/images/quote-select.svg)

![moater-quote: the comment box under the selection](docs/images/quote-comment.svg)

## Files from the agent output (`ctrl+b i`)

`ctrl+b i` lists the file paths in the agent's recent output that exist on disk, newest
first. `path:line` opens the file at that line. `j` / `k` move, `Enter` shows the file.

The file shows in the same popup, with line numbers and syntax colours (Rust, Python,
JS/TS, shell, YAML, TOML, JSON, Markdown). `j` / `k`, `ctrl+d` / `ctrl+u`, `g` / `G`, the
wheel and `h` / `l` scroll. `v` marks lines (`j` / `k` extend) and `c` opens a comment box
that quotes `path:lines` into the agent input, as above. `Esc` goes back to the list, and
`q` closes.

## Repos, worktrees and agents (`ctrl+b f`)

The popup lists the git repos your panes work in, with their agents, and every checkout
`git worktree list` gives for a repo (in `.claude/worktrees`, in another tool's folder or
anywhere else) under it, marked `└`. A worktree with no pane in it shows its branch only,
dimmed; its files are read when you select it. Claude can move into a worktree after it
starts: moater reads the folder of the last message in the session log
(`<account folder>/projects/.../<session>.jsonl`, for every Claude account) and lists the
agent under that worktree.

- `Enter` on an agent goes to its pane. `Esc` closes the popup.
- `s` starts Claude in the selected repo or worktree, with the account you pick, in a new
  tab of this workspace.
- `+` asks for a branch name and makes a worktree for a new branch in
  `.claude/worktrees/<branch>`, from the newest main branch (fetched first). The branch
  does not track `main`, so a plain `git push` cannot go there. Then the account picker
  opens.
- `o` asks for an existing branch (local or on `origin`) and makes a worktree for it.
- `D` removes the selected worktree after a y / n question. git refuses when it has
  uncommitted work; the branch is kept. The main checkout and a worktree any pane works in
  are never removed.
- `x` on a Claude row moves its session to another account (below).

## Claude accounts (`ctrl+b m`, `ctrl+b u`)

Several Claude Code logins can live on one machine: the default install (`~/.claude.json`)
and one per `CLAUDE_CONFIG_DIR` folder. moater finds every `~/.claude*` folder with a
`.claude.json` in it.

1. Press `ctrl+b m`, or `s`, `+` or `o` in the repos popup. A popup lists the accounts
   with their plan usage now: the 5-hour limit, the week, and the week of each model,
   with the reset times. The account with the most room is selected.
2. Press `j` / `k` to pick another account, and `Enter`. claude starts with that account
   in a new tab, in the focused pane's folder (or the selected worktree).

`ctrl+b u` shows the same list without the start. In the popup, `r` renames an account,
`h` hides it (a hidden account is not asked for usage), `R` loads the usage again and
`Esc` closes. Names, order and hidden flags are saved in
`~/.config/moater/accounts.json`.

How the usage is read: macOS only. moater reads the account's access token from the
Keychain (`security`), and sends it to curl on stdin, so it never shows in a process list
or on disk. curl calls `https://api.anthropic.com/api/oauth/usage`, the endpoint Claude
Code's `/usage` reads. That endpoint is not documented, so an update of Claude Code can
change it. An expired token is not renewed (that would change the login Claude Code keeps):
start claude with that account once and open the popup again.

### Move a session to another account (`x`)

When an account runs out of usage, move the session to another one. The conversation
goes on in the same pane.

1. Press `ctrl+b f`, select the Claude row under its repo and press `x`.
2. Pick the account and press `Enter`.
3. Claude says the session belongs to another account. Choose `Copy to ... and continue`,
   then `Continue`.

moater copies the session log (with its sub-agent logs and file history) to the new
account, ends Claude in the pane with two `ctrl+c`, and runs `claude --resume <id>` there
with the new account. It refuses while Claude works or asks a question, so no work is
lost; a draft prompt in the input is lost. The old account keeps its copy. Claude asks
before it continues: the copy shares the conversation and the files Claude read with the
new account.

herdr learns the session id from its Claude hook. Install the hook once for each account:
`CLAUDE_CONFIG_DIR=~/.claude-<name> herdr integration install claude`.

## Develop

    cargo build --release --locked
    herdr plugin link "$PWD"

herdr does not build a linked plugin: run `cargo build --release` after each change.
Dependencies: crossterm, serde_json, unicode-width (`cargo tree`).

Three binaries: `moater` (the side panel, and the repos popup with `MOATER_VIEW=repos`),
`moater-quote` (the quote and file popups) and `moater-accounts` (the account popup).

## License

MIT. See `LICENSE`.
