# Architecture

How Octofs is put together: module map, execution flow, shared state, and the
mechanisms every tool uses (line ids, delta views, shell lifecycle, transport).
Octofs has two halves that share this machinery: filesystem tools and code
exploration. For per-tool behavior see [tools.md](tools.md); for the outline, AST
search, `symbol` tool and the in-memory index see
[code-exploration.md](code-exploration.md); for remote files
[remote.md](remote.md); for contributing [development.md](development.md).

## Module map

```
src/
  main.rs              — CLI dispatch (`octofs mcp`), stdio/HTTP startup, SIGTERM/EOF shutdown + child cleanup
  cli.rs               — clap CLI: `octofs mcp [--path PATH] [--bind HOST:PORT] [--auth-token TOKEN] [--ssh-key FILE] [--ssh-timeout SECS]`
  http_auth.rs         — HTTP access control: bind policy, bearer-token layer, Host/Origin config
  mcp/
    mod.rs             — McpToolCall { tool_name, parameters, tool_id, workdir }, SESSION_ROOT (startup default only)
    server.rs          — OctofsServer: #[tool_router] methods (view, symbol, text_edit, batch_edit,
                           shell), all Params structs, with_hints, MCP resources (octofs://jobs/<id>),
                           subscribe/listen/unsubscribe, progress notifications
    request_ctx.rs     — per-request context: hint queue (push_hint → added to every response by with_hints)
    fs/
      mod.rs           — module list + re-exports (execute_*, parse_path_source, PathSource)
      core.rs          — resolve_path, undo history (FILE_HISTORY), execute_view/text_edit/batch_edit
      file_ops.rs      — view_file_spec, view_file_with_content_search, create_file_spec
      text_editing.rs  — str_replace_spec (progressive matching), batch_edit_spec, per-file async locking
      directory.rs     — directory listing, gitignore-aware walking, glob filtering, remote listing quirks
      search.rs        — literal/regex matcher with context blocks, enclosing-symbol breadcrumbs
      structure.rs     — structural outline mode (flags: "s"): file/directory walk, outline rendering
      symbols.rs       — `symbol` tool: parameter validation, definitions/references (text-level), breadcrumbs
      graph.rs         — `symbol` graph relations: parameter handling, start nodes, traversal rendering under the response budget
      code_index.rs    — per-workdir code index: Bloom token filters, stamp refresh, parsed-file cache under one memory ceiling
      graph_scoped.rs  — query-scoped graphs on the code index for every graph relation, `path` included (at most 600 parsed files, 800 ms per query)
      multi_edit.rs    — `text_edit` `edits`: ordered replacements applied atomically across files
      ast.rs           — AST-pattern search mode (ast: true): ast-grep patterns over the grammars
      delta.rs         — ViewCache (note_write/note_create/render_whole_file), Myers line diff, hunk rendering
      remote.rs        — PathSource, ssh:// URL parsing, OpenSSH config resolution, SFTP pool, remote file ops
      shell.rs         — execute_shell_command, misuse gate, foreground window, process-group cleanup
      background.rs    — job registry, octofs://jobs/<id> resources, durable output files, completion callback
      digest/          — shortens long build, test and install output, one parser per tool
      line_ids.rs      — line ids on numbered file lines in shell output
    *_tests.rs         — sibling unit tests; fs_tests.rs = cross-module integration; server_tests.rs = in-process
                          protocol delivery tests (rmcp `client` feature, dev-dependency only)
  structural/
    mod.rs             — outline entry point, extension → language map, supported-language list
    signature_extractor.rs — signature line spans per language, Markdown headings
    symbols.rs         — definitions/references by name, per-line enclosing-symbol breadcrumbs
    graph/             — pure code graph: files, symbols, calls/imports/extends/implements, traversal (no I/O)
    ast_search.rs      — ast-grep pattern search over the grammars, expando rewrite, miss diagnostics
    languages/         — one tree-sitter grammar + outline/symbol rules per language
    *_tests.rs         — sibling unit tests (mod, signature_extractor, symbols, ast_search, per language)
  utils/
    line_hash.rs       — N:hh line ids (FNV-1a of content), parse_endpoint, verify_line_id
    truncation.rs      — estimate_tokens, format_content_with_line_numbers, MAX_RESULT_BYTES (8 MB result limit)
```

## Execution flow

A `#[tool]` method in `server.rs` builds an `McpToolCall` (carrying the
per-session `workdir`), runs the matching `execute_*` function inside
`request_ctx::with_request_context(view_cache, …)`, and adds the hints queued during the
request to the result with `with_hints()`. When a `shell` call is promoted to
background, the response also carries a `ResourceLink`, or is a task if the client
supports MCP tasks.

Layering rule: `server.rs` owns everything about the protocol (schemas,
descriptions, resources, notifications); `fs/*` knows nothing of it. Execute
functions are pure and take everything from `&McpToolCall`. The only ambient
state they touch is the explicit registries below. A background job outlives
its call, so `server.rs` hands it a plain callback for completion and the fs layer
never sees MCP types.

`view` picks the mode in `fs/core.rs` (`view_existing_path`): `ast` → outline (`flags: "s"`) →
listing/content search. Every mode first rejects the other modes' parameters, so the modes are
mutually exclusive. The structural modes split pure parsing (`src/structural/`, content in — structured items
out) from I/O and rendering (`fs/structure.rs`, `fs/ast.rs`).

The `symbol` tool is separate. `execute_symbol` (`fs/symbols.rs`) validates the parameter combination for the
`relation`, answers `definition`/`references` itself (local or `ssh://`) and hands the graph relations to
`fs/graph.rs`. `fs/graph_scoped.rs` builds, on the code index, only the part of the graph a query needs
(`structural::graph` holds the pure graph and traversal), and `fs/graph.rs` renders the hops under the
response budget; it is local only.

## State

- **Sessions** (`server.rs`) — one fixed root per client session, plus a
  `ViewCache` when the client sends `context_epoch`, resolved on every request from
  `experimental.session` in the client capabilities: `session_id` keys the
  state, `workdir` is its root. One
  connection can carry many sessions (octomind multiplexes its sessions over a
  shared client); requests without session context share the server root.
  Least recently used sessions beyond `MAX_TRACKED_SESSIONS` are dropped.
  `SESSION_ROOT` in `mcp/mod.rs` is only the startup default.
- **FILE_LOCKS** — per-file `tokio::sync::Mutex` inside a
  `std::sync::Mutex<HashMap>`; keys are canonicalized local paths or
  `PathSource::lock_key()` (host+path) for remote. The outer guard is never
  held across `.await`.
- **FILE_HISTORY** — the content of an existing file, saved before every change; powers
  `undo_edit` (max 10 levels per file and 64 MB in total, in-memory only).
- **Code index** (`fs/code_index.rs`) — per workdir root (LRU of 2, idle sweep after 10 minutes, one 160 MB
  memory ceiling): Bloom filters of file identifiers and a parsed-file cache keyed by file stamp; what each
  parsed file's imports resolved to is kept with it and counted in the ceiling.
  `fs/graph_scoped.rs` answers every graph relation on it (`callers`, `callees`, `supertypes`, `subtypes`,
  `imports`, `imported_by` and `path`), parsing at most 600 files and for at most 800 ms per query (counted
  after the refresh and the filter build). `imported_by` builds no graph; `path` searches from both ends one
  level at a time on the same index. No whole-workdir graph is built or cached, and nothing is stored on disk.
- **ViewCache** (`delta.rs`) — per client session and file, the last content the
  model saw in full. Whole-file views return only hunks changed since; the
  server's own writes keep the cache in step via `note_write` (only if the
  cached "before" matched) / `note_create`. Ranged views, searches and the
  structural read modes leave it alone.
- **SFTP pool** (`remote.rs`) — one session per host, port and user; a dead
  connection is dropped and replaced; the pool lock is deliberately held while a
  connection is set up, to avoid duplicate connections and agent prompts.

## Line ids

One format, no mode switch: `N:hh` — the line number, counted from 1, plus a 2-letter
(a-z, A-Z) FNV-1a hash of the line's content (octolib `utils/line_hash.rs`).
The hash covers the content, not the position, so a moved line keeps its hash and stale-id
errors can say where the content went. `view` renders `N:hh content`; edit
targets require ids, each verified with `verify_line_id`. Edit results
are diffs with fresh ids plus a trailing `shift:` line, so the next edit needs no
new view. Plain integers remain where position alone is safe: `view` and `copy_from` ranges
(negatives count from EOF) and `batch_edit` insert anchors `0` / `-1`.

## Shell lifecycle

A command runs in the foreground window (`FOREGROUND_TIMEOUT`, ~10 s) with
progress notifications as heartbeat. If it outlasts the window, the same
process is promoted to a background job (`background::promote`), the tool call
returns a resource URI `octofs://jobs/<id>` (or a task), and a wait task fires the
completion callback exactly once: subscriptions first, a peer
`resources/updated` notification as fallback. While the job runs, a resource read returns
its status and the end of the output (at most `MAX_TAIL_BYTES` = 30 000); after it exits,
the finished output. Children run in their own
process group; `kill_all_shell_children()` runs on stdio EOF/SIGTERM and when the
HTTP server stops (Ctrl-C, or SIGTERM on Unix).

## Transport

- **stdio** (default): one `OctofsServer`; session root from `--path` or cwd;
  clean exit on stdin EOF or SIGTERM.
- **HTTP** (`--bind`): axum + rmcp streamable HTTP; a fresh
  `OctofsServer::new()` per HTTP session; session workdirs come from the
  client capabilities as in stdio mode. `http_auth.rs` controls access: a
  non-loopback bind needs `--auth-token`/`OCTOFS_AUTH_TOKEN` (bearer check,
  Host allowlist lifted); without a token the server is loopback-only and
  rejects any request carrying an `Origin` header.

## Error handling shape

`anyhow::bail!` for early validation exits; `.context(...)` on propagated
errors; `.unwrap()` only in tests and OnceLock init. Hard misuse (shell
misuse, remote workdir with local shell) fails the call via `bail!`; softer
guidance goes through `push_hint` and still returns a successful result.
