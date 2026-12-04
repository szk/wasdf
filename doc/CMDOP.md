# CmdOp — the Command Builder

CmdOp is the **built-in** command builder for every operation with a source
and a destination — copy, move, rename, and whatever another part of the app
starts through it (archive's pack / unpack) — plus create (mkdir / touch). It
is part of the kernel, not an extension: it is always present, cannot be
disabled, and is what makes the zero-extension wasdf a usable file manager
([EXTENSION.md](EXTENSION.md)). Its entry keys and palette commands live in the
core sources (`app/keymap.scm`, `app/command.scm`), and its id `cmdop` is core
vocabulary. Delete is not part of it: `DeleteSelected` runs the resolver's
`delete` entry (`rm`) behind a Policy confirmation.

Internally it is implemented on the same form seam extensions use — the
reference **form**, next to preview's reference **content** role — and is
registered by the kernel before any extension. It assumes
[EXTENSION.md](EXTENSION.md) (forms, `render_form`) and [UI.md](UI.md) (the
function panel, focus).

## Seams

CmdOp uses only the generic form seams:

| Seam | Use |
|------|-----|
| `SetFunctionForm(Some("cmdop") / None)` | claim / release the panel (shows it and moves focus) |
| `render_form` + `form_scroll` + `form_rules` | draw the form into the panel's inner rect; core owns the border, the title, the section dividers and one scrollbar per list |
| `LoadContent` → `accept_content` | read the browsed folder (`Content::Dir`), gated on the browsed path |
| `LoadSearch` → `accept_content` | the browser's deep search |
| `on_tick` | re-read the browsed folder once a second |
| `BeginInput{purpose, seed, multiline, hint}` → `input-submit` / `input-cancel` | every text entry, tagged by purpose; `hint` heads the help row while it is open |
| the resolver chain | the resolved command template and its options |
| `cmdop-active`, `cmdop-browsing`, `cmdop-named` predicates | gate its keymap (the form holds the panel; it browses for a folder; it has a name field) |

Its state (the `Form`) lives in interior mutability inside the extension. The
command's **sources** are always the file panel's live targets
(`AppState::targets` — selection, else cursor entry), so they keep following the
file cursor and marks while the form is open (`wasd` and Space choose them
from either panel).

## Starting an operation

| Start | Operation | Destination |
|-------|-----------|-------------|
| `c` / palette `copy` | `copy` | a folder |
| `m` / palette `move` | `move` | a folder |
| `R` / palette `rename` | `rename` | a new name beside the source |
| `M` / palette `mkdir`, `touch` | create | — (names typed in `cwd`) |
| `(ext "cmdop" "start" {op, title, dest, name?, src?, paths?, dir?})` | any resolver op | `dest`: `"dir"` (a folder), `"dir+name"` (a folder plus `name`), `"name"` (a new name) |

`start` is how another part of the app runs a source → destination operation
through the same form, by resolver op and intent name only: archive's pack
(`archive:pack`, `dir+name`, name `<source>.tar.gz` or `archive.tar.gz`),
unpack (`archive:unpack`, `dir`), and extract (`archive:extract`). With no
source, it only notices so.

Sources are the file panel's targets unless the opener gives them: `src` (a
string) and `paths` (a list of strings) together fill the resolver's `src`
and `paths` slots and the Source row, and the targets are not used — an
archive's members are not paths on disk, so extract passes the archive as
`src` and the members' paths inside it as `paths`. `dir` is the folder the
destination browser starts in (and the command runs from) instead of the
file panel's directory (extract starts beside the archive). A command never
runs in a virtual directory: from one, the kernel starts it in `$HOME`.

## Layout

Top to bottom inside the panel, three sections divided by rules that join both
side borders (`├───┤`):

1. **Command builder**
   - `Source` — the sources (`name`, or `name  +N more`).
   - The command — the exact line about to run (`$ cp -R …`), from the
     resolver entry's argv template with the checked options, the sources and
     the destination spliced in; up to three rows (`e` opens all of it).
2. **Destination**
   - `Destination` — the destination as it stands: the browsed folder
     (`…/dst/`), the folder plus the name (`…/dst/archive.tar.gz`), or the new
     name (rename: this row is the name field). Paths show the home directory
     as `~` and are cut from the left so the end shows.
   - The folders — the browsed folder's subfolders (files are not
     destinations, so they are not listed), re-read every second; a deep
     search shows where each hit lies below the browsed folder. While a
     filter is set its query takes the first row. A rename has no browser.
3. **Options** — `[ ] -R  description` checkboxes: the entry's declared
   options, else those extracted from the command's `--help` / `man`. Shown
   only when there are any (a rename has none).

**Heights.** The options sit at the bottom of the panel; the folders take what
is left. With `avail` the rows below the Destination row (less the options'
rule), the options get `clamp(avail − destination-min-rows, min(n, options-min-rows), n)`
rows for `n` options — all of them while the folders keep their minimum, never
fewer than the options minimum — and the folders the rest (at least one row;
the options shrink first when even that does not fit). The minimums are core
options under `@/settings/CmdOp`:

| Option | Default | Meaning |
|--------|---------|---------|
| `cmdop.options-min-rows` | 5 | rows the options keep when the panel is short |
| `cmdop.destination-min-rows` | 3 | rows the folders keep before the options take more |

**Scrollbars.** The folders and the options each have their own bar, drawn by
the frame on the right border beside that section's rows (`form_scroll`,
[UI.md](UI.md), Borders and Scrollbars); the form draws none itself. Each list
follows its cursor.

**Cursor.** One cursor walks the screen top to bottom: down the folders, on
into the options, stopping at both ends. It is a folder or an option, never an
index across both, so the once-a-second re-read (which keeps a folder cursor
on the same folder) never moves an option cursor.

## Keys

While the form is open (`cmdop-active`) the keys work **from either panel** —
they are bound in both the `file file` and `file function` scopes, because a
panel-specific binding beats a panel-agnostic one. The file side keeps choosing
the sources; the form keys pull focus to the form:

| Key | Action | Focus | Help |
|-----|--------|-------|------|
| w a s d, W S | move the file cursor (the sources follow) | file panel | `cursor` |
| f | search / filter the file list (the form stays open beside the Select) | — | `find` |
| j / k (Down / Up) | move the form's cursor (folders, then options) | function panel | `choose` |
| l / h (Right / Left) | browse into the folder under the cursor / up to the parent (`cmdop-browsing`) | function panel | `folder` |
| / | search the folders (below) (`cmdop-browsing`) | function panel | `search` |
| Enter | run — **from the file panel too**: the one file-panel key whose meaning changes while the form is open | — | `run` |
| Space | by focus: select a source (file panel) / toggle the option under the cursor (function panel) | — | `select` / `option` |
| n | edit the name (`cmdop-named`: pack) | — | `name` |
| e | edit the command line; Enter runs it as typed | — | `command` |
| q, Esc | cancel and release the panel (never quits) | — | `cancel` |
| Tab | switch panels | — | |
| , | cycle the panel ratio | — | |

While one of its inputs is open, every key but Enter / Esc goes to it, and the
help row shows the input's hint (`type the new name  Enter done  Esc cancel`).

## Flows

**Folder destinations (copy / move / unpack).** The destination is the folder
being browsed — never the entry under the cursor, so a cursor resting on a
file can never become an overwrite target. Browse with `l` / `h`, then Enter:
`RunResolver` with the op, the sources, the checked options, and the folder.
The kernel's confirmation gate asks when it would overwrite
([ARCHITECTURE.md](ARCHITECTURE.md)).

**Failure.** Running releases the form first. A failed command is reported by a
notice and the form is not reopened (no retry): the file panel is back as it
was, ready for the next try.

**Folder + name (pack).** As above; the name starts at the default the starter
gave and `n` edits it. The archive is written to `<folder>/<name>`; tar gets
the sources relative to the working directory (the resolver's `names`
placeholder), so the archive holds `a.txt`, not `/home/…/a.txt`.

**Rename.** Opens straight on a `name` input seeded with the source's name
(the name is the whole operation): Enter runs `rename` to `<source's
folder>/<name>`, Esc cancels it.

**Command edit.** `e` opens a `builder-edit` input seeded with the live command
line (real paths); submit releases the form and runs the edited argv. Where it
runs is the core option `cmdop.runner`:

| `cmdop.runner` | The command runs as |
|----------------|---------------------|
| `""` (default) | `RunBackground` — in the background like a resolver op; a notice reports the outcome (`cp done`, or `cp: <first stderr line>`) |
| an extension id | `(ext "<id>" "run" {argv, cwd, label, escape})`, the **runner contract**; if that extension is not registered, a notice and `RunBackground` |

The runner contract is core's: any extension that implements `"run"` with
those fields can host builder commands (pty does — [PTY.md](PTY.md)). Core
never names the runner; the id is user data.

**Create.** `M` opens a **multi-line** `create-lines` input and no browser or
options; names are created in `cwd`. In a multi-line input Enter inserts a
newline unless the caret's line is empty, in which case it submits — a blank
line ends the batch. Each non-blank line becomes one `RunResolver`: a trailing
`/` makes `mkdir -p NAME`, otherwise `touch NAME`. The form previews the exact
invocations using the same line parser, so the preview cannot disagree with
what runs.

## Destination search

`/` in the folder browser is two-stage, deep then shallow:

- In a freshly browsed directory, `/` opens a submit-only `search-deep` input;
  submit emits `LoadSearch{owner: "cmdop", root: <browsed dir>, query}` — a
  recursive walk of the subtree ranked like file-search. Its landing (through
  `accept_content`) marks the listing as deep results.
- While deep results are shown, `/` opens a live `filter` input: substring
  narrowing over the landed results, applied per keystroke.
- Changing the browsed directory (descend / parent) clears the deep state, so
  `/` searches the new subtree.

The deep query (shown in the title) and the filter query are separate fields:
reusing one would re-narrow fuzzy-ranked results by a literal substring and
hide matches whose names do not contain it verbatim.
