# moaterminal

A side pane for [herdr](https://herdr.dev): a diff viewer for the git repos your agent panes
work in, a file explorer, and comments on lines that go straight into the agent input.
The commands, the plugin id and the repo use the short name `moater`.

- Repos come from `herdr pane list` (each pane's working directory), with the agents in each.
- Files: every uncommitted change vs HEAD (staged, unstaged, untracked), with +/- counts.
- Diff: red/green with line numbers; `f` shows the whole file; refresh every 2 s.
- `e` opens the file in a new herdr split: `$MOATER_EDITOR`, else `$VISUAL`, `$EDITOR`, `vi`.
  The split closes when the editor exits.
- Press `?` for all keys.

## Install

You need herdr 0.9.0 or later, Rust (`cargo`), `git` and `jq`. macOS or Linux.

1. Install the plugin. herdr shows the source and the build command, then builds it with
   `cargo build --release --locked`:

       herdr plugin install dabasmoti/moater --ref v0.1.0

2. Add the key bindings to `~/.config/herdr/config.toml` (a backup goes to
   `config.toml.bak`; keys you already use are skipped and reported):

       herdr plugin action invoke install-keys --plugin moater

3. In any tab, press `ctrl+b d` to open the moater pane.

| Key | What it does |
| --- | --- |
| `ctrl+b d` | open or close the moater pane in the current tab |
| `ctrl+b f` | move the focus into the pane, or back to the agent |
| `ctrl+b t` | open the pane in the Explorer with the file search |
| `ctrl+b a` | quote agent output with a comment into the agent input |
| `ctrl+b i` | show a file from the agent output in the pane |

To update, run `herdr plugin install dabasmoti/moater --ref <new tag>`. To remove it, run
`herdr plugin uninstall moater` and delete the `# moater key bindings` block from your config.

It never stages or commits. It types into a pane only when you send a comment on diff
lines (see below). Git runs with `GIT_OPTIONAL_LOCKS=0`, so it never takes `index.lock`
while agents commit.

## Comment on diff or file lines

1. Select lines in the right side:
   - Mouse: drag over the lines. Releasing the button opens the comment box. A click on a
     line number comments on that one line.
   - Keys: `v` selects the first line on screen, `j` / `k` extend, `c` or `Enter` opens the
     comment box, `Esc` cancels.
2. Type the comment in the small box under the lines. The editor keys are the same as in
   moater-quote. `alt+Enter` or `ctrl+j` adds a new line. `Esc` closes the box.
3. Press `Enter`.

moater types into the agent input `path:lines`, the lines as `> ` quote lines (a diff keeps
its `+` / `-` signs), a blank line and the comment. It then moves the focus to that agent.
It never presses Enter there: you read and submit. The agent is the pane on the left of
moater when it runs an agent, else the first agent of the selected repo.

moater takes the mouse, so the terminal does not select text in it. Hold `shift` while
you drag to select text the terminal way (to copy it).

## Develop

    cargo build --release --locked
    herdr plugin link "$PWD"

herdr does not build a linked plugin: run `cargo build --release` after each change.
Dependencies: crossterm, serde_json, unicode-width (25 crates in total, `cargo tree`).

- The pane opens only by key; new tabs do not get it.
- With no pane in the tab, `ctrl+b f` opens one with the focus.

## moater-quote (quote agent output with a comment)

A second binary in the same crate. It shares the comment box and the send code with moater.

1. Focus an agent pane and press `ctrl+b a`. moater-quote opens as an overlay on that pane.
2. If text was selected in herdr, it is the quote. Else select it:
   - Mouse: drag over the text. Releasing the button goes to the comment. The wheel scrolls.
   - Keys: `hjkl` / arrows move, `w` `b` words, `0` `$` line start and end, `g` `G` top and
     end, `v` marks the start, `Enter` takes the text from the mark to the cursor (the cursor
     line when nothing is marked).
3. Type the comment in the small box under the selected text. Arrows, `alt+arrows` (words), `ctrl+a` / `ctrl+e`, `ctrl+w`, `ctrl+u`
   and paste work. `alt+Enter` or `ctrl+j` adds a new line. `Esc` goes back to the selection.
4. Press `Enter`.

moater-quote then types `> quote` lines, a blank line and the comment into the agent's input
as one bracketed paste. It never presses Enter in the agent pane: you read and submit.
Control characters in the quote are removed, so quoted text cannot end the paste and send keys.
The quote is the rendered screen text, not the original markdown.

## Show a file from the agent output (`ctrl+b i`)

1. Focus an agent pane and press `ctrl+b i`. A list shows the file paths in the agent's
   recent output that exist on disk, newest first. Relative paths are tried against the
   pane's directory, then its git repo root. `path:line` keeps the line.
2. Click a path, or select it with `j`/`k` and press `Enter`.
3. The moater pane of the tab shows the file with line numbers and syntax colours
   (Rust, Python, JS/TS, shell, YAML, TOML, JSON, Markdown), at that line. If the
   tab has no moater pane, one opens. `Esc` in moater goes back to the diff.

The picker asks moater through a file in `~/.local/state/moater/`; it types nothing
into any pane. moater re-reads the shown file on each refresh, so agent edits show up.

## Explorer: file tree and search (`ctrl+b t`, or `t` in the pane)

`ctrl+b t` opens the pane, focused, in the Explorer with the search open (press it again
to close the pane). Inside moater, `t` switches between the diff and the Explorer.

- Left: the tree of the repo. Git-ignored entries are dimmed. `j`/`k` move (a file shows
  on the right as you move), `enter`/`l` open a folder, `h` closes it, click works too.
- `/` searches file names, fuzzy, over the repo's tracked and untracked files. Space
  separates terms: `sft fit` finds `agentic_sft/training/fit.py`. `enter` opens the hit
  and shows it in the tree; `esc` closes the search.
- Open files stay open as tabs above the file. Moving in the tree only previews a file
  (its tab has no `×`); `enter` or a click keeps it open. `[` `]` switch tabs, `x` closes
  the shown one, a click on a tab shows it and a click on its `×` closes it. Each tab
  keeps its scroll position.
- The Explorer state is saved per repo in `~/.local/state/moater/session-*.json`
  (open tabs and scroll, shown file, open folders, cursor, diff or Explorer mode). A pane
  opened again in that repo comes back the same way.
- Right: the file with syntax colours. `tab` or `enter` moves the focus into it, `esc`
  back to the tree, `e` opens it in your editor.

The pane no longer opens by itself in new tabs: use `ctrl+b d` (diff) or `ctrl+b t`.

## License

MIT. See `LICENSE`.
