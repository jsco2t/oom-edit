# oom-edit

```text
       ___
      (o o)
     (  V  )
    /--m-m--\
```

`oom-edit` is a keyboard-driven Markdown editor for the terminal. It is built
for reading and navigating rendered Markdown without giving up precise access
to the source: documents open in a rendered view, while Insert mode exposes the
highlighted Markdown text for editing.

The editor supports YAML and TOML front matter, syntax-highlighted fenced code
blocks, Vim-style navigation and selections, multiple tabs, and idle-time spell
checking. Its four public modes are rendered **Normal**, source **Insert**,
rendered character/line/block **Select**, and **Command**.

Release performance targets and their make-owned reproduction commands are
documented in [docs/performance.md](docs/performance.md).

## Using oom-edit

Open a document, or start with an empty buffer:

```console
oom-edit notes.md
oom-edit
```

When a path does not exist, the file is created on the first save. Use
`oom-edit --help` for the complete command-line interface, or select a built-in
or user theme for one run:

```console
oom-edit --theme accessible notes.md
```

Open files are checked every two seconds. A clean externally modified file
reloads only when its tab is active in focused Normal mode with no pending
input, prompt, overlay or lifecycle action. Dirty tabs offer **Keep mine** (`k`),
**Reload disk** (`r`) or cancel; each decision is bound to the disk version
displayed, and a later change requires a new decision. Background changes show
`[disk changed]` and an `!` tab marker without stealing focus.

If an already-open file disappears, its tab, text and undo history remain with a
`[missing]` marker. Saving asks for explicit recreation; cancellation writes
nothing, and recreation cannot overwrite a new file that appeared afterward.
`[disk error]` distinguishes unreadable or non-file paths from missing files.

The interface includes a context-sensitive hint bar. A few useful starting
points are:

| Key | Action |
| --- | --- |
| `i` | Enter source Insert mode |
| `Esc` | Return to rendered Normal mode |
| `v`, `V`, `Ctrl-V` | Start character, line, or block Select mode |
| `y` (in Select) | Yank the selection and send its exact Markdown source to the system clipboard |
| `Y` (in Select) | Yank the selection and send syntax-free plain text to the system clipboard |
| `:` | Enter Command mode |
| `Space h` | Open help and the command palette |
| `Space w` | Save |
| `Space q` | Quit |
| `Space m` | Insert `---\ntitle: ""\n---\n\n` when the document has no front matter |

## Links and diagrams

Wiki-links support `[[note]]` and `[[note|Label]]`. In Normal mode, move onto
a local wiki-link or standard Markdown link label and press Enter to open its
target in a tab. Wiki note names resolve relative to the current file and gain
`.md` when they have no extension. Existing tabs are focused with unsaved work
preserved; missing targets report an error. Heading fragments work within and
between documents. There is no vault-wide filename search. Web links display
their destination; the editor does not launch a browser.

Tab and Shift-Tab retain rendered link-target navigation. Enter or `y` on a row
in the generated link index copies the destination. In a pipe table, escape the
alias separator: `[[note\|Label]]`.

Fenced `mermaid` blocks render as terminal box drawing in Normal and Select.
Insert shows the original source. Rendering runs locally, without JavaScript,
a browser or terminal image support. The renderer covers 22 diagram families
with selective Mermaid syntax support; some chart families use text bars or lists.
Unsupported, empty, oversized or nonfitting diagrams show a readable source
fallback with an explanation. A fallback also preserves labels whose glyph widths
cannot align with the renderer grid. Widen the pane when a picture cannot fit.

Line Select (`V`) treats any selected portion of a diagram as its complete fence
for yank, delete and change. Individual diagram cells have no source byte ownership;
character and block selections cannot edit hidden Mermaid tokens through those cells.

Try both features and their local targets with:

```console
make run ARGS=examples/kitchen-sink.md
```

## Clipboard

In rendered Select, plain `y` preserves the normal in-process yank and also
sends the selection's exact Markdown source—including inline delimiters such as
backticks—to the system clipboard. This Markdown-preserving behavior is the
default. Set `clipboard.copy_format` to `"plain-text"` to strip Markdown syntax,
decode escapes and entities, and copy the rendered text instead. For an
occasional syntax-free copy without changing that preference, use uppercase
`Y`. Both yank keys retain exact Markdown in the in-process register, so later
`p`/`P` operations remain source-preserving. Explicit `"+y`, `"*y`, `"+Y`, and
`"*Y` remain available as alternatives. Automatic clipboard publication applies
only to rendered Select yanks; deletes, changes, and yanks from source Normal
mode do not publish implicitly.

Clipboard output uses OSC 52 and is best effort. It requires OSC 52 support to
be enabled in the terminal and, when applicable, in tmux. The success message
only confirms that oom-edit emitted the sequence; terminals do not acknowledge
whether they applied it. Outgoing text over 100 KiB and terminal output errors
produce a visible warning. The size limit is applied to the text actually sent:
the configured format for `y`, or plain text for `Y`.

To paste the desktop clipboard, enter Insert mode and use the terminal's native
paste action. Bracketed paste is inserted as one operation. `"+p` uses
oom-edit's cached in-process system-register value, including a preceding
rendered Select yank, and does not read the desktop clipboard. The copy-format
setting changes only outgoing system-clipboard text; it does not sanitize or
reshape internal registers or `p`/`P` operations.

## Configuration

Configuration is optional. `oom-edit` reads
`$XDG_CONFIG_HOME/oom-edit/config.toml`, or
`~/.config/oom-edit/config.toml` when `XDG_CONFIG_HOME` is not set. Missing
settings use the defaults shown below; a missing file is normal, and malformed
configuration produces a warning before the editor falls back to defaults.

```toml
# Use hybrid-relative numbers in rendered modes. The current line stays
# absolute, and source Insert mode always uses absolute numbers.
relative_line_numbers = false

[editor]
wrap = true
# Limit wrapped source and rendered prose to this many display columns.
# Tables keep their 80-column minimum and horizontally scroll when needed.
wrap_width = 100
# Use a steady block in Normal, a steady bar in Insert and Command, and a
# steady underscore in Select. Set false for a steady block in every mode.
cursor_shapes = true

[autosave]
# Each trigger is optional; enable either or both.
every_five_minutes = false
on_focus_loss = false

[clipboard]
# Preserve Markdown source by default. Use "plain-text" to copy rendered text
# without Markdown syntax.
copy_format = "markdown"

[theme]
# Omit mode to infer light or dark from COLORFGBG, with dark as the fallback.
# mode = "dark" # "dark" or "light"
dark = "default-dark"
light = "default-light"

[spell]
enabled = true
language = "en_US" # "en_US", "en_CA", or "en_AU"
additional_dictionaries = []
# Example: ["project.words", "/opt/shared/company.words"]
```

### Autosave

Autosave is off by default. Enable either trigger or both in `config.toml`.

Every five minutes:

```toml
[autosave]
every_five_minutes = true
on_focus_loss = false
```

On focus loss:

```toml
[autosave]
every_five_minutes = false
on_focus_loss = true
```

Both triggers:

```toml
[autosave]
every_five_minutes = true
on_focus_loss = true
```

`every_five_minutes` saves 300 seconds after startup or enabling the setting,
then every five minutes. Manual and focus-triggered saves do not reset that
schedule. A delayed timer performs one save cycle and starts the next interval
from that time. `on_focus_loss` saves when the terminal loses focus, or when an
embedding host moves focus away from the editor. Repeated unfocused reports,
regaining focus, and switching editor tabs do not trigger saves. Terminal focus
saves require the terminal or multiplexer to forward focus reports; periodic
saving works without those reports.

Each cycle saves all modified tabs with file paths, including background tabs.
Unnamed buffers need an explicit save and filename. A named new-file buffer can
be created by autosave. Clean files are not rewritten. Autosave preserves the
current mode, cursor, selection, and undo history, including during Insert.

Automatic saves use the ordinary atomic save protocol and never force an
overwrite or silently recreate a previously opened file that disappeared.
Conflicts, denied writes, and I/O failures retain dirty work and show a notice;
other eligible tabs can still save. A write whose durability cannot be confirmed
also remains dirty. Use `Space w` or `:w` to retry and resolve a conflict explicitly.
Autosave writes the document itself; it does not provide crash-recovery files.

A prompt, overlay, pending key sequence, or host file transaction skips that
cycle and shows an autosave notice when modified named work exists. There is no
queued save: periodic saving retries at the next five-minute interval; focus
saving retries on the next actual focus-loss transition. The two triggers may
be combined to provide both opportunities.

### Themes

The built-in themes, in catalog order, are `default-dark`,
`catppuccin-mocha`, `dracula`, `nord`, `solarized-dark`, `tokyo-night`,
`default-light`, and the color-free `accessible` theme. The five additional
dark palettes are distributed with their upstream notices; Gruvbox and Rosé
Pine are not bundled.

User themes are direct `.toml` children of the `themes/` directory beside
`config.toml`, for example
`$XDG_CONFIG_HOME/oom-edit/themes/my-dark.toml`. The filename without `.toml`
is the theme name and must be lowercase kebab-case; built-in names are
reserved. Files are loaded once at startup in lexical filename order, must be
UTF-8, and may be at most 65,536 bytes. Nested files and non-TOML files are
ignored.

A complete user theme uses this strict schema. Every `[palette]` entry is
required and must be an exact `#RRGGBB` value. `[ansi]` is optional; omitted
ANSI roles use the application defaults for the declared appearance.
`appearance` must be `dark` or `light`; change the example's value to create a
light theme.

```toml
appearance = "dark"

[palette]
background = "#101010"
background-alt = "#202020"
gutter-background = "#303030"
gutter-text = "#909090"
gutter-text-active = "#ffffff"
surface = "#252525"
surface-active = "#454545"
border = "#707070"
text = "#eeeeee"
text-muted = "#888888"
text-emphasis = "#ffffff"
primary = "#cc66ff"
secondary = "#66ccff"
info = "#3399ff"
success = "#33cc66"
warning = "#ffcc33"
error = "#ff3366"
attention = "#ff9933"

[ansi]
gutter-background = "black"
gutter-text = "dark-gray"
gutter-text-active = "white"
primary = "magenta"
info = "blue"
success = "green"
warning = "yellow"
error = "red"
attention = "light-yellow"
```

Valid ANSI names are `black`, `red`, `green`, `yellow`, `blue`, `magenta`,
`cyan`, `gray`, `dark-gray`, `light-red`, `light-green`, `light-yellow`,
`light-blue`, `light-magenta`, `light-cyan`, and `white`. Unknown fields,
missing palette roles, other color forms, inheritance, includes, custom style
scopes, and user-controlled modifiers or gutter glyphs are rejected. Each
rejected file produces one path-specific warning before the terminal starts;
valid sibling themes remain available. Themes are not reloaded while the
editor is running.

Theme selection follows this order: `--theme`, the `OOM_EDIT_THEME`
environment variable, the configured theme for the active light/dark mode,
then the matching `default-dark` or `default-light`. An unknown, rejected, or
appearance-incompatible selected name uses that matching default; it does not
implicitly select `accessible`. `NO_COLOR` and `TERM=dumb` select monochrome
terminal output. `Space t` cycles compatible built-ins followed by compatible
user themes in lexical order and saves only the active light or dark config
slot. This atomic update preserves unrelated TOML values, refuses malformed
configuration and rejects an intervening write instead of overwriting it.
Comments and original formatting are not preserved.

Themes style the document body and the complete line-number gutter. Published
Trouble diagnostics add one fixed marker before the aligned line number on each
affected source line: a bold `•`, additionally underlined for an error.
The highest severity wins when a line has more than one diagnostic. The marker
remains visible without color; Trouble rows provide the severity and message.

An active search shows `🄵 current:total` immediately left of the spelling count.
The current number includes every occurrence through the cursor's source line,
including its wrapped continuations; it is zero before the first matching line.
A search with no matches shows `0:0`. The indicator is hidden until a nonempty
search is active. `n` and `N` move to the next/previous matching rendered row;
`Space c` or `:noh` clears the search and its highlighting without editing text.

In Insert mode, Up and Down move through visual wrapped rows and retain the
preferred display column across shorter rows. With wrapping disabled they move
by source line. End places the insertion point after the final character, so
trailing spaces stay on their original line when Enter starts a new one.

Wrapping can also be changed for the running session with `:set wrap` and
`:set nowrap`; `wrap_width` is read at startup. Spell checking can be toggled
with `Space z`, `:set spell`, or
`:set nospell`; runtime toggles are not written back to configuration.

Spell work starts after two seconds without input and runs in bounded idle
units. Typing or pasting invalidates an in-progress document scan, so obsolete
results cannot replace current diagnostics. Selecting a spelling correction
updates the issue count immediately and retains other valid misspellings,
including those on the same line; the later scan reconciles the edited text.

Additional dictionaries are UTF-8 plain-text word lists with one entry per line.
Relative paths are resolved from the directory containing `config.toml`.
Blank lines and lines whose first non-whitespace character is `#` are ignored;
entries have a 64-byte maximum. A missing, unreadable, non-UTF-8, or
larger-than-16-MiB additional dictionary disables spell checking for that run
and produces a warning. The personal dictionary is stored as `dictionary.txt`
beside `config.toml`; `Space a` adds the word at the cursor. Use `Space s` for
suggestions, `[s` and `]s` to move between diagnostics, and `Space d` to view
all document diagnostics.

## Embedding reference

The public `EditorPane` facade can be driven and rendered by another terminal
host. Run the split-pane reference with `make run-embedded ARGS=file.md` (or
add `--legacy-keys` to disable optional keyboard enhancement). `F1` is handled
by the host before editor routing; `Alt-q` requests safe close-all. Click the
host panel or editor to change focus. The host owns its bottom status row,
shows exported hints/which-key, drains typed events and handles unnamed-save
paths. This demonstration deliberately uses monochrome and disables clipboard
and theme persistence; the editor's ordinary file writes remain enabled.
Embedded hosts can set `PaneOptions::minimal_status_bar=true` to keep the
pane's mode badge and right-side status indicators while hiding its ordinary
middle content; active command and search prompts remain visible.

`make build-examples` builds it; `make test-embedding-example` exercises the
same host logic headlessly. See [independent consumer verification](docs/downstream-consumer.md)
for canonical Git consumption, all four mandatory patches, isolated vendoring
and candidate checks. [DEVELOPER.md](DEVELOPER.md) covers construction, services,
owned cells/input, focus and time, lifecycle transactions and terminal ownership
with a snippet compiled by both the workspace and independent consumer.

## Project status

`oom-edit` was written and is maintained by a single developer. Issues and bug
reports are welcome, but the project is not currently accepting code
contributions or pull requests.

Developers who want to understand, build, audit, or fork the codebase should
read [CONTRIBUTING.md](CONTRIBUTING.md).

## License

`oom-edit` is released under the [MIT License](LICENSE). Bundled dictionary and
theme notices are available with `oom-edit --licenses`.
