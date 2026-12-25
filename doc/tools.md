# MCP Tools Reference

Every tool Octofs exposes, what it does, and how it works internally. The tools
fall into two groups: filesystem work (`view`, `text_edit`, `batch_edit`,
`shell`) and code exploration (the outline and AST
modes of `view`, and `symbol`), which is described in full in
[code-exploration.md](code-exploration.md). What the model sees (schemas,
descriptions, defaults) is defined in `src/mcp/server.rs`, in the `Params` structs and
`#[tool(...)]` blocks; this page explains the behaviour behind them. Every call goes
through the same steps (see [architecture.md](architecture.md)):

```
#[tool] method (server.rs)
  → McpToolCall { tool_name, parameters, tool_id, workdir }
  → request_ctx::with_request_context(view_cache, …)
  → execute_* fn in src/mcp/fs/          — pure: everything arrives via the call
  → result string → with_hints()         — adds the queued hints to the response
```

Relative paths resolve against the session root, called `workdir` in code (see
[architecture.md](architecture.md#state)). Every file tool also accepts
`ssh://` / `sftp://` URLs (see [remote.md](remote.md)).

---

## `view` — read files, list directories, search content

**Modules:** `fs/core.rs`, `fs/file_ops.rs`, `fs/directory.rs`, `fs/search.rs`,
`fs/delta.rs`, `fs/structure.rs`, `fs/ast.rs`; parsing lives in
`src/structural/` (`mod.rs`, `signature_extractor.rs`, `ast_search.rs`, `languages/`)

One tool, several read modes, selected by the parameters:

- **File read** (`path`) — lines render as `N:hh content`, where `N:hh` is the
  line id edit tools target (see [Line ids](architecture.md#line-ids)). Ranged
  reads (`start`/`end`, negative counts from EOF) always return the requested
  lines. `.spill` files (saved tool output) are shown as stored, without added ids.
- **Several files in one call** — `path: "a.rs|b.rs"` (up to 32 paths) views each
  path with the call's other parameters, and a `ranges` span may name its own
  `path`. Omit the top-level path only when every span names its file, e.g.
  `{"ranges":[{"path":"a.rs","end":5},{"path":"b.rs","start":20}]}`. Each path comes back
  as a section headed by `path:` (`view_sections`, `fs/core.rs`). A path that cannot be read is reported in its section, and the
  call fails only when none can be read. An image in the list is named, not
  returned. A read that would push the result over 8 MB (`MAX_RESULT_BYTES`) is named
  instead of returned and dropped from the view cache. A path that exists as
  written is never split, and with `content` a `|` list is one search over
  several roots, where absent roots are skipped.
- **Image read** (a `path` ending in `png`, `jpg`/`jpeg`, `gif` or `webp`) — the file
  comes back as an MCP image block, base64 with its MIME type, up to 5 MB. The
  leading bytes must match the extension or the call fails; `start`/`end` and
  `content` are not applied.
- **Directory listing** (a directory `path`) — recursive and gitignore-aware,
  one `path\tNL\t~Nt` (lines, ~tokens) entry per file.
- **Content search** (`content`, optionally `regex: true`, with `context` lines
  around each match) — literal or regex matching over a file or tree, bounded
  by `pattern` globs. In the default line mode, matches in a file with a
  grammar are preceded by their enclosing symbol (e.g. `[impl Store › fn
  flush]`), once per symbol change; the compact modes (`c`, `l`, `o`), inverted
  searches and files without a grammar render without them
  (`fs/search.rs`, `render_file_matches_with_breadcrumbs`). The `i` flag
  ignores case for a literal and for a regex. grep's `n` is accepted and
  changes nothing, because result lines are always numbered.
- **Structural outline** (`flags: "s"`) — the declarations of a file, or of
  every grammar-supported file under a directory, without their bodies.
  Each rendered line keeps its `N:hh` id, so the outline feeds `batch_edit`
  like any other view. Markdown files yield their headings. A directory
  outline honours `pattern`, `max_depth` and `include_hidden`. Rejected
  together with `content`, `start`/`end` and the other flags.
- **AST search** (`ast: true`, with the ast-grep pattern in `content`) — the
  pattern is matched against the syntax tree instead of the text: `$NAME`
  matches one node, `$$$ARGS` a sequence, `$_` any single node. The pattern
  must be complete, valid code in the target language (a Python pattern may
  omit the body only together with the colon: `def $F($$$A):` without a body
  matches nothing, `def $F($$$A)` matches). Works on a file or a directory, locally or over `ssh://`, and
  honours `pattern`, `max_depth`, `include_hidden`, `context` and the `c`/`l`
  flags. Rejected together with `regex`, `start`/`end` and the
  `s`/`v`/`o`/`i` flags. CSS, JSON and Markdown files are not AST-searchable.
  Zero matches return a diagnostic naming the parsed kind, the
  metavariables and the plain-text fallback.

The modes are mutually exclusive: `view_existing_path` (`fs/core.rs`)
tries `ast`, then the outline, then listing/search, and each mode rejects
the other modes' parameters first. The two structural modes split
pure parsing from I/O: `src/structural/` takes content in and returns
structured items without touching the filesystem, while `fs/structure.rs`
and `fs/ast.rs` own the walk, the reads and the rendering.
Outline and AST reads are never recorded in the view cache. Navigation by symbol
name is the separate [`symbol`](#symbol--navigate-code-from-a-symbol-name) tool.

**Supported languages.** The outline covers Rust, Python, JavaScript,
TypeScript, Go, Java, C/C++, PHP, Bash, Ruby, Lua, JSON, Swift, Svelte, CSS,
Elixir and Markdown (`src/structural/languages/`). The `symbol` tool's definition and
references cover the same set except CSS and JSON; AST search covers the same set except CSS, JSON
and Markdown, and searches a Svelte file through its `<script>` blocks. Per-feature
support, including the graph relations, is tabulated in
[code-exploration.md](code-exploration.md#languages).

**Delta views.** Viewing a *whole* file again returns only the hunks changed since
the last full view of that file in the same session (or an unchanged marker).
The `ViewCache` (`fs/delta.rs`) stores the last content the model saw; a
Myers line diff renders changed hunks with fresh ids. Ranged views, searches
and the structural read modes leave the cache alone by design. Octofs records its own
edits in it (`delta::note_write` / `note_create`), so a whole-file view after an edit
does not send the file again. The view is full when there is nothing safe to compare
with: after `undo_edit`, after an edit to a file that another program had changed since
the last view, and for files over 1 MB. It is also full when the change adds and removes
more than 500 lines in total.

Deltas are opt-in per client: a session gets a `ViewCache` only when its client
sends `context_epoch` (a non-negative integer) in `experimental.session` on every
request — the 2026-07-28 per-request capabilities in `_meta`. The client changes the
number whenever it compacts or rewrites content the model already received; a
changed number clears the session's cache, so the next whole-file view is served in
full. Clients that do not send it always get whole files, because Octofs cannot know what
the model still holds. A view made by a script (the client sends
`experimental.session.script: true` with the call, as octomind does for the calls
of its `code` tool) is served whole too and leaves the cache alone, because the
model does not see what a script reads.

**Saving context:** the model should reuse returned
content, read a complete block in one call and never re-read overlapping ranges;
it re-reads only when the file may have changed or output was truncated. Octofs does not trim
a file view to save tokens. A result over 8 MB (`MAX_RESULT_BYTES`,
`utils/truncation.rs`) is refused with advice on how to narrow the call; outline and AST
results are cut at that size with a notice.

---

## `symbol` — navigate code from a symbol name

**Modules:** `fs/symbols.rs` (validation, `definition`/`references`), `fs/code_index.rs` and
`fs/graph_scoped.rs` (index and query-scoped graph relations), `fs/graph.rs` (relation parameters, rendering);
pure logic in `src/structural/symbols.rs` and `src/structural/graph/`

`relation` selects what a call returns; `name` is the symbol (`Owner::name` also matches) and `path`
scopes it:

| `relation` | Returns | Parameters |
|---|---|---|
| `definition` (default) | Source of the symbol, by name | `name` (`*` wildcards), `path`, `pattern`, `max_depth`, `include_hidden`, `flags` |
| `references` | Every use of the name, grouped by enclosing symbol | as `definition`, plus `context` |
| `callers` / `callees` | Calls into / out of the symbol | `name`, `path`, `depth` |
| `supertypes` / `subtypes` | Extends and implements, outgoing / incoming | `name`, `path`, `depth` |
| `imports` / `imported_by` | Imports of / importers of the file in `path` | `path` (a file; `name` is rejected), `depth` |
| `path` | Chains from `name` to `to` over calls, extends and implements (not imports) | `name`, `to` (required), `path`, `depth` |

Parameter combinations that make no sense (`to` without `relation: "path"`, `depth` or `flags` on the
wrong relation, `*` in a graph relation, `name` for `imports`) fail with an error that says what to use.

`definition` and `references` work on text: they find definitions or uses of a name in a file or
under a directory (default the workdir), locally or over `ssh://`. `flags: "c"`/`"l"` give per-file
counts and matching paths; `o`, `v`, `s` and `r` are rejected. Every source line renders as
`N:hh content`, so the ids feed `batch_edit`. Symbol reads are never recorded in the view cache.

The graph relations are answered from a code graph in `src/structural/graph/`: nodes are files,
symbols and external imports; edges are `Contains`, `Imports`, `Calls`, `Extends` and `Implements`,
resolved by name in a fixed order (same file, imported files, unique project-wide match), each with a
confidence. Mapping: `callers` = incoming `Calls`; `callees` = outgoing `Calls`; `supertypes` =
outgoing `Extends`+`Implements`; `subtypes` = incoming; `imports` = outgoing `Imports` of a file
node; `imported_by` = incoming; `path` = a search from both ends, one level at a time, over `Calls`, `Extends` and
`Implements` between the definitions of `name` and `to`. They are resolved by name and imports, not
types, and are local only (an `ssh://` path or remote workdir fails with guidance).

All relations, `path` included, run on the per-workdir code index (`fs/code_index.rs`, queries in
`fs/graph_scoped.rs`, rendering in `fs/graph.rs`); no whole-workdir graph is built or kept. `path` parses
only the files it needs, within the same budget of 600 files and about 800 ms. Constants that bound a query:
`MAX_PARSED_FILES_PER_QUERY` (600), `QUERY_TIME_BUDGET_MS` (800),
`MAX_FILES_SPELLING_TO_TRACE` (3000), `MAX_FILES_PER_FOLLOWED_NAME` (200), `MAX_LISTED_RESULTS` (100),
`MAX_GRAPH_DEPTH` (5), `MAX_GRAPH_FILE_BYTES` (1 MB), `REEXPORT_HOPS` (3), `MAX_REPORTED_HOPS` and
`MAX_PATHS`. Re-exports are followed for `callers`, `callees` and `path` (Python `__init__.py` and
`import *`, JS/TS `export ... from`, Rust `pub use`, C/C++ header includes, Swift `@_exported import`; hook: `Language::line_may_reexport`).
What each limit means for a reader, how the index refreshes and what a partial answer looks like are
in [code-exploration.md](code-exploration.md#how-the-index-behaves), with one worked example per
relation in [Symbol lookups](code-exploration.md#symbol-lookups).

---

## `text_edit` — create, str_replace, delete, undo

**Modules:** `fs/core.rs`, `fs/text_editing.rs`, `fs/file_ops.rs`

`command` picks the operation:

- **create** — new file; fails if it exists unless `overwrite: true` is passed (`undo_edit` then restores the old content). Parent directories are made.
- **str_replace** — raw file text (real newlines, no `N:hh` prefixes);
  `old_str` must match exactly once, or set `replace_all: true`. Multiple
  matches return an error listing their line ids, no match the closest matches, for `batch_edit`.
  A single replacement falls back to looser matching when the exact text is not found
  (literal `\n`/`\t` read as newline and tab, then whitespace differences ignored).
  Matching works on LF text; on write, untouched lines keep their line endings and new
  lines get the ending most of the file uses. Several
  replacements can be given as `edits` (`path?`, `old_str`, `new_str`,
  `replace_all?`): they match exactly, with no fallback, apply in order, all or none
  across files, and each `path` defaults to the call's `path`. If a write fails, the
  files already written are restored.
- **delete** — remove a file (not a directory).
- **undo_edit** — revert the last edit to `path`, a delete included. Before every change
  to an existing file its content is saved in `FILE_HISTORY`, in memory only: up to 10
  levels per file and 64 MB in total, oldest dropped first. A newly created file has no
  earlier content to restore, so undo does not remove it.

Every edit of an existing file takes the per-file async lock (`text_editing.rs`), and every
write updates the view cache.

---

## `batch_edit` — atomic multi-edit on one file

**Modules:** `fs/core.rs`, `fs/text_editing.rs`

Applies 1–50 `insert`/`replace` operations to one file atomically. Supply the target
`path` once at the top level. If an operation repeats a path, it must match;
conflicting targets reject the entire batch. A `copy_from.path` is a source, not a target.

- **Targets are line ids** (`"12:xx"`) from `view` or edit output. Each target
  is verified against the current file content (`verify_line_id`,
  `utils/line_hash.rs`) *before anything is written*. If the line has changed, the
  whole call fails with the current content around the target, the places the line may
  have moved to, and a suggested range to view. If the line only moved because of
  earlier Octofs edits, its old id is followed to the new place
  (`resolve_through_history`).
- All targets refer to the **original** file and must not overlap; insert
  after line N and replace of line N do not conflict.
- Insert anchors `0` (file start) and `-1` (after last line) are plain
  integers — the only targets where position alone is safe.
- The result is a diff with **fresh ids** for follow-up edits, so there is no need
  to view the file again. Removed lines, and the middle of a long added block, render as an id
  range; a trailing `shift:` line reports how far the lines below each edit moved.
- **A repeated neighbour line is dropped.** When the first or last line of a
  replacement repeats the line just before or after its range, it is context
  sent along with the new lines: the line is dropped, the edit is applied and
  a note in the result says so (`repeated_neighbour_lines`,
  `fs/text_editing.rs`). Single closing tokens such as `}` are exempt. Content
  that is nothing but the repeat fails the call, and so does an insert that repeats
  the lines right after its anchor.

Because verification precedes the write, a failed batch leaves the file
untouched.

**Copying lines.** An `insert` or `replace` operation can take
`copy_from: {path, start, end?}` instead of `content` (exactly one of the two).
The operation then inserts or substitutes the copied lines, so code moves
between files, or inside one file, without retyping it. `start` and `end` are
line ids (`"N:hh"`) or integers (negative counts from the end); `end` defaults
to `start`. The source can be another file or the edited file; a same-file
source is read as it was before the call, so moving lines inside a file is one
call: insert the copy, and replace the old range with `""`. A missing target
file is created, with its folders, only when every operation is a `copy_from`
insert at `0` or `-1`; any other edit of a missing file fails with "File not
found". Copied lines are exempt from the duplicate-line check.

---

## `shell` — run commands, with background promotion

**Modules:** `fs/shell.rs`, `fs/background.rs`

Runs `sh -c` (`cmd /C` on Windows) in the session root. To run elsewhere, start
the command with `cd dir && …`. Local machine only:
with a remote (`ssh://`) session root every `shell` call fails. No stdin, no
TTY: interactive commands are unusable by design.

**Lifecycle.** A command runs in a ~10 s foreground window with MCP progress
notifications as heartbeat (so a silent build isn't cancelled by an idle
timeout). Anything still running at the boundary is promoted: the *same
process* becomes a background job and the tool call returns immediately with a
`ResourceLink` to `octofs://jobs/<id>` (named `shell: <first 80 chars>`), or with a
task when the client supports MCP tasks. When the job exits, Octofs reports it
once: to the client's subscription if it has one, else with a
`resources/updated` push (a client that took a task polls for it instead). While the job runs, reading the resource returns its status
and the end of the output, at most `MAX_TAIL_BYTES` = 30 000; after it exits, the output
a foreground call would have returned. The guidance to the model: do not poll, sleep,
re-run or `ps` — start the next independent step or end the turn.

**Misuse gate** (`detect_shell_misuse`). Keep these rules when you change it:

- rejected: only programs that cannot work in the tool — bare `sleep` (a `sleep`
  inside a loop body is fine) and `watch`/`top`/`htop`. None of the command
  is executed;
- reading, searching and listing programs (cat/head/tail/grep/rg/find/ls and the
  like) run normally. A numbered file line in the output (`grep -n`, `rg -n`,
  `nl -ba`, `cat -n`) comes back as `N:hh content`, the line id `view` gives,
  when a file named by the command or by the output (`path:N:text`, or a path
  heading line above the numbered lines) holds exactly that text on that line, so
  it can go straight into `batch_edit`. Lines without a number, and numbered text
  that is not a file line (clock times, counts, compiler positions), stay as
  printed. Files are read on this machine, so the output of `ssh host '…'` normally gets
  no ids, and neither does a file over 5 MB or one that is not UTF-8 text;
- writing files with the usual programs (`sed -i`, `tee`, redirects) runs
  normally. Edits made with the shell are not in the undo history of `text_edit`
  (`undo_edit` covers only edits made with the edit tools);
- `ssh host 'cmd'` bodies are checked recursively.

**Output hygiene.** Octofs strips ANSI escapes and progress
redraws and collapses repeated lines with a count; pipe through
`od -c`/`xxd` for exact bytes. Output over 4 KB from a build, test or install tool that
Octofs recognises (cargo, pytest, go, jest, make, docker and others in `fs/digest/`) can
come back as a digest: the lines that matter, a count of the omitted ones and the path
of the full output. A non-zero exit returns
as an error carrying the output. Distinct commands run concurrently; an identical command in the same
directory is rejected while it runs. Children run in their own process group,
registered via `register_child`, so SIGTERM/stdio-EOF cleanup kills them.

---

## Resources & subscriptions

**Modules:** `fs/background.rs`, handlers in `server.rs`

- `octofs://jobs/<id>` — one resource per background job: its status and output
  (see Lifecycle above). The output goes to files from process start, not only after
  promotion.
- `subscribe` / `listen` / `unsubscribe` — completion notifications for job
  resources, delivered on the client's subscription stream when present.
