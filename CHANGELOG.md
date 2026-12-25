# Changelog

## [0.31.1] - 2026-12-25

### 🔧 Improvements & Optimizations

- **release**: delegate release builds to reusable workflow `016ef1a4`

### 📚 Documentation & Examples

- **docs**: clarify documented tool and system behavior `22786662`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.31.0] - 2026-12-17

Symbol queries now accept lists of names and return structured results.

### ✨ New Features & Enhancements

- **mcp**: support lists of symbol names `9054ba8e`
- **mcp**: return structured symbol query results `8d378ca5`

### 🔧 Improvements & Optimizations

- **release**: use shared Rust toolchain action `5f4a87cd`

### 🔄 Other Changes

2 maintenance, dependency, and tooling updates not listed individually.

## [0.30.0] - 2026-12-07

Text-edit fields were renamed, with deprecated names still accepted; file creation can overwrite existing files, and edits infer commands and match owned symbols.

### 🚨 Breaking Changes

- **fs**: rename text-edit request fields `b95c5ae3`

### ✨ New Features & Enhancements

- **fs**: support create-time file overwrites `28678f43`
- infer text-edit commands and match owned symbols `7881fd82`

### 🔧 Improvements & Optimizations

- **ci**: schedule CI and handle pull request closures `3e70dce8`

### 🐛 Bug Fixes & Stability

- **mcp**: accept deprecated text_edit parameter names `eb8990e4`

### 🔄 Other Changes

3 maintenance, dependency, and tooling updates not listed individually.

## [0.29.4] - 2026-12-03

Code search resolves imports by source language, recognizes language-specific declarations and bindings, and searches unindexed files with corrected Markdown heading locations.

### 🐛 Bug Fixes & Stability

- **graph**: resolve imports using their source language `3874f62f`
- **structural**: recognize additional language declarations `0ab7b03f`
- **structural**: recognize language-specific symbol bindings `fb43a0ac`
- **structural**: fix cross-language symbol binding detection `fe371670`
- **symbols**: fix symbol search and markdown heading locations `d6b3da5c`
- **fs**: include unindexed files in symbol searches `fed5e380`

## [0.29.3] - 2026-12-02

Filesystem views and batch edit inputs are now validated.

### 🐛 Bug Fixes & Stability

- **mcp**: validate filesystem view and batch edit inputs `510b9699`

## [0.29.2] - 2026-12-02

### 🔄 Other Changes

2 maintenance, dependency, and tooling updates not listed individually.

## [0.29.1] - 2026-12-02

Hints are now separate from tool output.

### 🐛 Bug Fixes & Stability

- **mcp**: separate hints from tool output `15aff21d`

## [0.29.0] - 2026-11-29

Content searches now support case-insensitive matching.

### ✨ New Features & Enhancements

- **fs**: support case-insensitive content searches `f97b6d06`

## [0.28.0] - 2026-11-28

Line-ID hashes now accept two-letter values.

### 🚨 Breaking Changes

- **line-hash**: accept two-letter line-id hashes `9a110804`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.27.1] - 2026-11-24

### 📋 Release Summary

Git show file paths can now be resolved for line IDs.

### ✨ New Features & Enhancements

- **line-ids**: resolve git show file paths for line ids `f3b41df9`

## [0.27.0] - 2026-11-23

### 📋 Release Summary

Line IDs are now rendered with a space separator, changing their previous format.

### 🚨 Breaking Changes

- **line-ids**: render line IDs with a space separator `eb949222`

### 🔧 Improvements & Optimizations

- **release**: remove Intel macOS from build matrix `0be27b47`

## [0.26.0] - 2026-11-21

### 📋 Release Summary

Filesystem views now support multiple paths, and batch edits support file views and line copying; the filesystem tool is renamed to edit. Shell commands can write files, eligible shell output is annotated with line IDs, and edits drop repeated boundary lines. Prohibited commands are rejected before execution, script calls enforce shell restrictions while preserving script-specific behavior, whole-line ID requirements are clarified, and .spill formatting is preserved.

### 🚨 Breaking Changes

- **mcp**: reject prohibited commands before execution `0bbbac98`
- **fs**: support multi-path filesystem views `4fc9b7d0`
- **mcp**: rename filesystem tool to edit `710a57a2`
- **mcp**: support file views in the batch tool `72bb53c2`
- **fs**: support line copying in batch edits `ff3747cb`

### ✨ New Features & Enhancements

- **fs**: allow shell commands to write files `db86fa0d`
- **fs**: annotate eligible shell output with line IDs `5eb5c66a`
- **fs**: drop repeated boundary lines in edits `6554d6b3`

### 🔧 Improvements & Optimizations

- **shell**: consolidate shell-writing misuse assertions `5dfe90d0`
- **mcp**: clarify shell blocking terminology `cec29748`
- **mcp**: check optional joined edit content `b549285c`

### 🐛 Bug Fixes & Stability

- **line-ids**: clarify whole-line-id requirements `528874f5`
- **mcp**: enforce shell restrictions for script calls `d8134db7`
- **mcp**: preserve script-specific shell and view behavior `4b719558`
- **fs**: preserve stored formatting for .spill files `7ec82ab2`

### 📚 Documentation & Examples

- **edit**: clarify unchanged-line handling for edits `3cd0fd02`

### 🔄 Other Changes

4 maintenance, dependency, and tooling updates not listed individually.

## [0.25.2] - 2026-11-15

### 📋 Release Summary

Filesystem and working-directory guidance, unchanged-line ID guidance, and the append line ID format have been clarified. Code exploration documentation now describes call and macro resolution rules.

### 🔧 Improvements & Optimizations

- **mcp**: clarify unchanged-line id guidance `cf6e7c3b`
- **mcp**: clarify append line ID format `d9daffe0`

### 🐛 Bug Fixes & Stability

- **mcp**: clarify filesystem and workdir guidance `7501590f`

### 📚 Documentation & Examples

- **code-exploration**: document call and macro resolution rules `02dc44bc`

### 🔄 Other Changes

2 maintenance, dependency, and tooling updates not listed individually.

## [0.25.1] - 2026-11-15

### 📋 Release Summary

Call graphs now resolve calls to qualified symbols.

### 🐛 Bug Fixes & Stability

- **graph**: resolve qualified symbol calls `c9ef289f`

## [0.25.0] - 2026-11-15

### 📋 Release Summary

Graph searches now support bounded, scoped path queries and local symbol graph queries, with language-specific symbol resolution and a shared code index. Filesystem views support multi-range viewing, AST-pattern searches, and symbol navigation; AST searches include C files, structural outlines span languages, and hinted paths are normalized to forward slashes.

### 🚨 Breaking Changes

- **graph**: support bounded scoped graph path searches `92707571`
- **symbol**: add local symbol graph queries `e9190b3b`

### ✨ New Features & Enhancements

- **structural**: unify language metadata across structural tooling `b00048ab`
- **graph**: resolve symbols with language-specific rules `5f938cea`
- **graph**: improve symbol graph resolution and searches `ac35ca61`
- **graph**: bound graph queries with a shared code index `90ca7db4`
- **ast**: support C files in AST searches `5adfe92c`
- **fs**: support multi-range file views `4c92f0f2`
- **ast**: support AST-pattern searches in file views `d7c24a2f`
- **symbols**: add symbol navigation to filesystem views `bf75e9a3`
- **structural**: support structural outlines across languages `161906f4`

### 🔧 Improvements & Optimizations

- **graph**: reduce graph index memory usage `f5503973`
- **graph**: bound graph index memory and parse concurrency `d10e5919`

### 🐛 Bug Fixes & Stability

- **fs**: normalize hinted paths to forward slashes `a1459a70`

### 📚 Documentation & Examples

- **docs**: document code exploration and tool behavior `4cc15e20`
- **docs**: document structural search and view modes `e8898542`

## [0.24.0] - 2026-11-12

### 📋 Release Summary

Filesystem views can now be flagged. Redirect targets ignore device sinks; pasted and shifted batch-edit line IDs are handled correctly, and missing paths receive hints. Shell restrictions, job access and polling behavior, and batch-edit line-ID rules are clearer.

### ✨ New Features & Enhancements

- **fs**: support flagged filesystem views `08816735`

### 🔧 Improvements & Optimizations

- **mcp**: clarify batch edit line-id rules `617c25d0`

### 🐛 Bug Fixes & Stability

- **mcp**: ignore device sinks in redirect targets `d88e027e`
- **mcp**: clarify background job polling behavior `1b48f1a8`
- accept pasted line IDs and hint missing paths `0d01242b`
- **fs**: resolve shifted batch-edit line IDs `0cbadafc`
- **mcp**: clarify shell restrictions and job access `e4517d8a`

### 🔄 Other Changes

2 maintenance, dependency, and tooling updates not listed individually.

## [0.23.3] - 2026-11-08

### 📋 Release Summary

Shutdown handling, filesystem search omissions and oversized-search results were corrected, and HTTP SIGTERM cleanup was fixed.

### 🐛 Bug Fixes & Stability

- handle shutdown and filesystem search omissions `09435182`
- HTTP SIGTERM cleanup and clearer oversized-search results `b1b4de1a`

## [0.23.2] - 2026-11-08

### 📋 Release Summary

Filesystem reads are now capped at 5 MB.

### 🐛 Bug Fixes & Stability

- **fs**: cap filesystem reads at 5 MB `325ea9b5`

## [0.23.1] - 2026-11-07

### 📋 Release Summary

Multi-edit output now preserves the paths supplied by callers.

### 🐛 Bug Fixes & Stability

- **multi-edit**: preserve caller paths in edit output `f5da27d8`

## [0.23.0] - 2026-11-07

### 📋 Release Summary

Editing now uses atomic edits instead of the previous patch engine. Filesystem tools support transactional multi-file edits and patches, edit checks can be gated on shell grants, and optional checks can run after editor changes; shell and edit guidance is clearer.

### 🚨 Breaking Changes

- **mcp/fs**: replace patch engine with atomic edits `dd413c15`

### ✨ New Features & Enhancements

- **mcp**: gate edit checks on shell grants `7c7023bf`
- **mcp**: run optional checks after editor changes `f6a27a68`
- **fs**: support transactional multi-file edits and patches `864ce388`

### 🔧 Improvements & Optimizations

- **mcp**: keep edit description module-private `8ae42201`
- **mcp**: clarify shell and file-tool guidance `c9a3bfa0`
- **mcp**: remove call-batching guidance `d1b37a84`

### 🐛 Bug Fixes & Stability

- **mcp**: clarify shell and edit guidance `79cc89f0`

### 🔄 Other Changes

2 maintenance, dependency, and tooling updates not listed individually.

## [0.22.1] - 2026-11-03

### 📋 Release Summary

Shell read-command misuse hints are clearer.

### 🔧 Improvements & Optimizations

- **dependencies**: update octolib to 0.50.0 `b8da77e7`

### 🐛 Bug Fixes & Stability

- **shell**: clarify shell read-command misuse hints `eec1ffba`

## [0.22.0] - 2026-11-01

### 📋 Release Summary

The view tool now returns supported images.

### ✨ New Features & Enhancements

- **mcp**: return supported images from view `5320f3c5`

### 🔧 Improvements & Optimizations

- **release**: pin Rust toolchain action `2d831711`

## [0.21.0] - 2026-10-28

### 📋 Release Summary

Append operations accept only valid positions, and batch-edit end positions are restricted to line IDs. Shell checks now handle subshells, parent paths, and redirect paths after directory changes, with shared line identifiers used across utilities.

### 🚨 Breaking Changes

- **mcp**: restrict append positions to valid values `710f8006`
- **mcp**: restrict batch-edit end positions to line IDs `6e66f259`

### 🔧 Improvements & Optimizations

- **utils**: use shared line identifiers `65da2d41`

### 🐛 Bug Fixes & Stability

- **shell**: handle subshells and parent paths in shell checks `9194cb64`
- **shell**: track redirect paths after directory changes `d0344ab9`

## [0.20.5] - 2026-10-27

### 🔧 Improvements & Optimizations

- **dependencies**: upgrade russh to 0.65 `f93e174b`

## [0.20.4] - 2026-10-27

### 📋 Release Summary

Relocation messages now start on a new line. Command execution restrictions are stated more clearly.

### 🐛 Bug Fixes & Stability

- **line-hash**: start relocation messages on a new line `9d02c695`
- **mcp**: clarify command execution restrictions `f69f23d8`

## [0.20.3] - 2026-10-27

### 📋 Release Summary

Refined the verification guidance for MCP filesystem tools.

### 🔧 Improvements & Optimizations

- **dependencies**: upgrade Tokio and rmcp dependencies `04d7b0cb`

### 🐛 Bug Fixes & Stability

- **mcp**: refine verification guidance `843f890b`

## [0.20.2] - 2026-10-27

### 📋 Release Summary

Clarified the usage guidance for MCP tools.

### 🐛 Bug Fixes & Stability

- **mcp**: clarify tool usage guidance `25073960`

## [0.20.1] - 2026-10-27

### 📋 Release Summary

Background command wait guidance is now clearer.

### 🐛 Bug Fixes & Stability

- **mcp**: clarify background command wait guidance `bfad1f37`

## [0.20.0] - 2026-10-25

### 📋 Release Summary

Remote HTTP binds now require authentication. Contributor and issue policies are now documented.

### 🚨 Breaking Changes

- **http**: require authentication for remote HTTP binds `730803d8`

### 🔧 Improvements & Optimizations

- **workflows**: update Rust toolchain to 1.99.1 `42e56327`
- **mcp**: simplify request context tests `f6ecf3fb`
- **request_ctx**: cover hint dedupe, scoping and view cache access `2ef77eb5`

### 📚 Documentation & Examples

- **community**: document contributor and issue policies `f45b2710`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.19.0] - 2026-10-21

### 📋 Release Summary

Shell misuse is now rejected by default, with soft and hard shell hint modes available. Tool-use guidance has also been revised.

### 🚨 Breaking Changes

- **shell**: reject shell misuse by default `e5d31a13`

### ✨ New Features & Enhancements

- **mcp**: support soft and hard shell hint modes `e48ed0e8`

### 🔧 Improvements & Optimizations

- **mcp**: remove detailed tool-use recommendations `20744d08`
- **mcp**: improve tool-use guidance `2f70fe2f`
- format Rust code at 120 columns `0ee2acbe`

### 📚 Documentation & Examples

- **cli**: document model-specific hint modes `8f0295a7`

## [0.18.3] - 2026-10-18

### 🔧 Improvements & Optimizations

- **release**: inherit secrets in release workflow `ed550d29`

## [0.18.2] - 2026-10-17

### 📋 Release Summary

View deltas are gated on context epochs, and cached views are invalidated when the context changes. The server reports its octofs identity.

### 🔧 Improvements & Optimizations

- **dependencies**: update Rust dependency requirements `a36c4396`

### 🐛 Bug Fixes & Stability

- **mcp**: gate view deltas on context epochs `d5c73c33`
- **mcp**: invalidate cached views on context changes `d597cce5`
- **mcp**: report octofs server identity `98317811`

## [0.18.1] - 2026-10-15

### 📋 Release Summary

Job status no longer includes elapsed time. Symlink tests now compile only on Unix.

### 🔧 Improvements & Optimizations

- **tests**: expand test coverage for remote and parser behavior `6a0cf60f`
- **fs**: adjust filesystem test portability `bc75fa7d`
- **tests**: expand MCP and logging test coverage `843c124e`

### 🐛 Bug Fixes & Stability

- **mcp**: remove elapsed time from job status `01b102e3`
- **fs**: compile symlink test only on Unix `11d8c423`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.18.0] - 2026-10-15

### 📋 Release Summary

Background shell jobs now support MCP tasks with progress reporting and stop commands. Windows shell command quoting is preserved.

### ✨ New Features & Enhancements

- **tasks**: show background task progress and stop commands `068abcc6`
- **mcp**: support MCP tasks for background shell jobs `b4d78390`

### 🔧 Improvements & Optimizations

- **mcp**: extend task and cancellation coverage `e6ba41a4`
- **dependencies**: refresh locked dependencies `961a7a4b`

### 🐛 Bug Fixes & Stability

- **fs**: preserve Windows shell command quoting `2311590f`

## [0.17.0] - 2026-10-14

### 📋 Release Summary

Tool output digests can now be selected, and large foreground shell output is digested. Oversized output is no longer cached, and background output processing is now consistent.

### ✨ New Features & Enhancements

- **fs**: support tool output digest selection `f8c474d5`
- **fs**: digest large foreground shell output `ea5deb51`

### 🐛 Bug Fixes & Stability

- **fs**: avoid caching oversized output `3b3813e8`
- **fs**: process background output consistently `b07bdb1d`

## [0.16.3] - 2026-10-11

### 📋 Release Summary

State is now isolated for each client session.

### ✨ New Features & Enhancements

- **mcp**: isolate state per client session `2c544416`

## [0.16.2] - 2026-10-08

### 📋 Release Summary

Clarified guidance for handling asynchronous completion and waiting for background jobs.

### 🐛 Bug Fixes & Stability

- **mcp**: clarify async completion handling `1b41f90f`
- **mcp**: clarify background job waiting behavior `c79abfb8`
- **mcp**: clarify background job handling guidance `d6a00999`

## [0.16.1] - 2026-09-30

### 📋 Release Summary

Shell children are now isolated from controlling terminals. Filesystem tools reject oversized results and no longer insert separators between search result blocks.

### 🐛 Bug Fixes & Stability

- **shell**: isolate shell children from controlling terminals `634fb7b2`
- **fs**: reject oversized filesystem tool results `3e9092cf`
- **fs**: remove separators between search result blocks `0e9eb59c`

## [0.16.0] - 2026-09-27

### 📋 Release Summary

Background-job output is now returned without waiting, and legacy clients are notified when jobs complete. Filesystem editing preserves blank and final lines, parses redirects, treats empty inserts as blank lines, and compacts long exact replacements and additions in diffs. Shell and MCP behavior was corrected and clarified, including blocked-read checks, job viewing and wait guidance, stash warnings, call ordering, tool schemas, cache hints, and working-directory constraints.

### 🚨 Breaking Changes

- **mcp-fs**: return background-job output without waiting `6c67903d`

### ✨ New Features & Enhancements

- **mcp**: notify legacy clients when jobs complete `de3376fa`

### 🔧 Improvements & Optimizations

- **mcp**: simplify context parameter comment `0c4ddc91`
- **mcp**: update test client configuration type `5c037bf6`
- **dependencies**: upgrade russh-sftp to 3.0 `92a4a653`
- **mcp**: use ServerConfig for get_info `f245e2bd`

### 🐛 Bug Fixes & Stability

- **fs**: preserve blank final lines and parse redirects `428b642d`
- **shell**: correct background-job wait guidance `b03c0a62`
- **shell**: reject blocked reads at every command start `2648b0d3`
- **mcp**: wait for background jobs when viewing links `3914b417`
- **shell**: warn when backgrounding stash commands `10713a61`
- **mcp**: clarify batched tool-call ordering `d5301634`
- **mcp**: read background jobs through view links `b98fc196`
- **fs**: collapse long exact replacements in diffs `3338c294`
- **mcp-fs**: treat empty inserts as blank lines `ccd0e267`
- **shell**: refine shell misuse rejection and hints `4a181fdb`
- **fs**: collapse long added blocks in edit diffs `17a28ffd`
- **fs**: render final lines in replacement diffs `980b91ad`
- **mcp**: remove noise from published tool schemas `df46a6f9`
- **mcp**: emit cache hints for modern protocol results `f849db3a`
- **mcp**: clarify tool behavior and constraints `3d3827b4`
- **mcp**: clarify shell command working-directory usage `67ea4954`

### 📚 Documentation & Examples

- **docs**: expand project documentation `5b45f5e8`
- **agents**: document agent workflows `71b6ecd9`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.15.6] - 2026-09-09

### 📋 Release Summary

This release improves shell command handling by allowing safe read-only `sed` and `awk` checks and providing clearer feedback when commands are blocked (8fe1a82a, 48f7b65c). It also improves filesystem input validation by rejecting empty view paths (1e602452).


### 🐛 Bug Fixes & Stability

- **shell**: allow read-only sed and awk checks `8fe1a82a`
- **mcp**: clarify blocked shell command rejection `48f7b65c`
- **fs**: reject empty view paths `1e602452`

## [0.15.5] - 2026-09-09

### 📋 Release Summary

Improved text editing to preserve existing line endings during insertions and edits, including restoring CRLF formatting where applicable (8ead8352, b1c23841, e21c21fb).


### 🐛 Bug Fixes & Stability

- **fs**: preserve line endings during insertion `8ead8352`
- **fs**: restore CRLF endings after text edits `b1c23841`
- **fs**: preserve line endings in edits `e21c21fb`

## [0.15.4] - 2026-09-08

### 📋 Release Summary

Improved existing edit functionality by supporting more flexible input formats, making file modifications easier to perform reliably (81a2b60f).


### 🐛 Bug Fixes & Stability

- **mcp**: normalize flexible edit inputs `81a2b60f`

## [0.15.3] - 2026-09-05

### 📋 Release Summary

Clarified empty views and range handling for more predictable filesystem tool behavior (3397b5c3). CI workflows now automatically cancel superseded runs, improving feedback efficiency (db039051).


### 🔧 Improvements & Optimizations

- **workflow**: cancel superseded CI runs `db039051`

### 🐛 Bug Fixes & Stability

- **fs**: clarify empty views and ranges `3397b5c3`

## [0.15.2] - 2026-09-04

### 📋 Release Summary

This release improves guidance for continuing background shell jobs, making the workflow clearer for users (cdd60d59). Filesystem editing validation was also strengthened to reject insertions inside delete ranges (b134da20).


### 🔧 Improvements & Optimizations

- **fs**: reject insertions inside delete ranges `b134da20`

### 🐛 Bug Fixes & Stability

- **shell**: clarify background job continuation guidance `cdd60d59`

## [0.15.1] - 2026-09-03

### 📋 Release Summary

This release improves remote filesystem interactions by making tree searches more accurate and limiting remote listing depth by default (7cba1bb5, 40b9ebf8).


### 🐛 Bug Fixes & Stability

- **fs**: search remote trees correctly `7cba1bb5`
- **fs**: limit remote listing depth by default `40b9ebf8`

## [0.15.0] - 2026-09-02

### 📋 Release Summary

This release adds delta file views, edit line-shift reporting, and support for SSH aliases and home-relative paths (ef4e8d07, f284e63c, 101f259e). Filesystem editing and MCP output handling were improved with safer replacement inserts, clearer stderr and ranged-output guidance, and more streamlined tool messages (3ab6f6a4, 5cca3e73, f5f3b8b9).


### ✨ New Features & Enhancements

- **fs**: report edit line shifts `ef4e8d07`
- **fs**: support delta file views `f284e63c`
- **ssh**: support aliases and home-relative paths `101f259e`

### 🔧 Improvements & Optimizations

- **fs**: streamline filesystem tool messages `f5f3b8b9`

### 🐛 Bug Fixes & Stability

- **fs**: reject inserts inside replacements `3ab6f6a4`
- **mcp**: clarify stderr and ranged output `5cca3e73`

## [0.14.1] - 2026-08-31

### 📋 Release Summary

Remote SSH shell command handling was improved for more reliable inspection (f573a0ae). The project’s development and quality processes were updated with Rust 1.98.0 support and automated coverage reporting (61d36223, e5dd4967).


### 🔧 Improvements & Optimizations

- **coverage**: add coverage workflow and badge `e5dd4967`

### 🐛 Bug Fixes & Stability

- **shell**: inspect remote ssh commands `f573a0ae`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.14.0] - 2026-08-30

### 📋 Release Summary

This release adds support for resolving configured SSH remote targets (eecab705). Background jobs now support distinct jobs running concurrently, with improved filesystem path handling and matching validation (6882fa96, 0c43019c, a5d03072).


### ✨ New Features & Enhancements

- **ssh**: resolve configured remote targets `eecab705`

### 🔧 Improvements & Optimizations

- **fs**: derive SSH paths from home directory `0c43019c`
- **fs**: split tests and fix matching `a5d03072`

### 🐛 Bug Fixes & Stability

- **background**: allow distinct jobs concurrently `6882fa96`

## [0.13.0] - 2026-08-29

### 📋 Release Summary

This release adds automatic promotion for long-running shell commands, improving command handling for users (f7426986). Existing MCP job updates are now more reliably replayed, and foreground shell commands complete with a shorter timeout (6ea41375, 4d9bba2c). Documentation was updated for accuracy and now includes npm and `.mcpb` installation paths (cb957117).


### ✨ New Features & Enhancements

- **shell**: auto-promote long commands `f7426986`

### 🔧 Improvements & Optimizations

- **mcp**: cover legacy subscription lifecycle `382dd051`
- **mcp**: use platform-native bounded wait commands `7c5ddd86`
- **shell**: use valid Windows promotion commands `c8993eb5`
- **fs**: derive Debug for PreparedJob `48d07f4a`

### 🐛 Bug Fixes & Stability

- **mcp**: replay missed job updates `6ea41375`
- **shell**: shorten foreground command timeout `4d9bba2c`

### 📚 Documentation & Examples

- **readme**: fix accuracy and add npm/.mcpb install paths `cb957117`

## [0.12.0] - 2026-08-28

### 📋 Release Summary

This release adds support for configuring a custom root directory and introduces resource subscription support (2b30b709, cad963cc). Tool metadata, annotations, and shell background-execution guidance were refined, alongside dependency and test updates (da176d6a, ea854bed, b138a077, fd119bbc).


### ✨ New Features & Enhancements

- **mcp**: add custom root directory to server `2b30b709`
- **mcp**: implement resource subscription support `cad963cc`

### 🔧 Improvements & Optimizations

- **mcp**: rework server connection in tests `fd119bbc`
- **mcp**: update tool metadata and annotations `da176d6a`
- **mcp**: update shell background execution guidance `ea854bed`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.11.1] - 2026-08-26

### 📋 Release Summary

This release updates project dependencies and improves SSH key handling (dd4c3cd5).


### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.11.0] - 2026-08-26

### 📋 Release Summary

This release introduces background shell job execution and prevents concurrent jobs within the same directory (e4762484, 9eb1fd79). Performance and reliability were improved through optimized log reading, refined capabilities, and enhanced cross-platform compatibility for background tasks (407eca51, 94113244, 4e3178b4).


### ✨ New Features & Enhancements

- **mcp**: prevent concurrent jobs in same directory `9eb1fd79`
- **mcp**: implement background shell job execution `e4762484`

### 🔧 Improvements & Optimizations

- **mcp**: update background tests for windows compatibility `94113244`
- **mcp**: update background shell job labels `4e3178b4`
- **mcp**: optimize job log reading and refine capabilities `407eca51`

## [0.10.5] - 2026-08-24

### 📋 Release Summary

This release improves file system reliability through better line identification and error reporting (042f0f22). Additionally, compatibility for shell timeout testing on Windows has been resolved (44992867) and dependencies were updated (d2363edb).


### 🐛 Bug Fixes & Stability

- **fs**: improve line id verification and error reporting `042f0f22`
- **mcp**: ensure shell timeout test runs on windows `44992867`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.10.4] - 2026-08-24

### 📋 Release Summary

This release improves the safety and validation of shell command execution (d5f003d9, 7e42b5df). These updates enhance the detection and prevention of shell misuse.


### 🔧 Improvements & Optimizations

- **mcp/fs**: improve shell command safety and validation `d5f003d9`
- **mcp**: improve shell misuse detection `7e42b5df`

## [0.10.3] - 2026-08-22

### 📋 Release Summary

This release includes a bug fix to improve the accuracy of tool schemas (962afcb0).


### 🐛 Bug Fixes & Stability

- **mcp**: remove null variants from tool schemas `962afcb0`

## [0.10.2] - 2026-08-21

### 📋 Release Summary

This release introduces liveness heartbeats for shell commands to improve execution monitoring (89d08667). Additionally, search functionality has been refined to provide more explicit reporting when no matches are found (31502fe5).


### ✨ New Features & Enhancements

- **mcp**: add liveness heartbeats for shell commands `89d08667`

### 🔧 Improvements & Optimizations

- **fs**: verify no-match search reports explicitly `31502fe5`

## [0.10.1] - 2026-08-17

### 📋 Release Summary

This release enhances the MCP tool experience with improved descriptions and more intuitive search feedback (6f5cf53a). Additionally, file listing and search operations have been optimized for better performance (9562211d).


### ✨ New Features & Enhancements

- **mcp**: improve tool descriptions and search feedback `6f5cf53a`

### 🔧 Improvements & Optimizations

- **fs**: optimize file listing and search `9562211d`
- **fs**: restrict pipe path test to unix platforms `40129a79`

## [0.10.0] - 2026-08-15

### 📋 Release Summary

This release introduces support for pipe-separated paths in content searches to enable more flexible file targeting (16377962). Search and glob pattern matching have been significantly hardened and refined for better reliability and accuracy (21420a9d, 919541ba, 9d63962e). Additionally, a fix ensures more consistent handling of line endpoints during MCP operations (3c849246).


### ✨ New Features & Enhancements

- **fs**: support pipe-separated paths for content search `16377962`

### 🔧 Improvements & Optimizations

- **mcp**: implement ripgrep-style glob matching `9d63962e`

### 🐛 Bug Fixes & Stability

- **mcp**: treat null line endpoints as omitted `3c849246`
- **fs**: harden content-search and glob validation `21420a9d`
- **fs**: harden glob pattern validation and filtering `919541ba`

## [0.9.0] - 2026-08-11

### 📋 Release Summary

This release enhances file manipulation capabilities with improved text replacement and more precise line identification (d735bdbb, 9e36f8d1). System reliability is increased through stricter shell execution safeguards and updated core dependencies (bf236fc4, 05968198).


### ✨ New Features & Enhancements

- **fs**: add replace_all and CRLF support to str_replace `d735bdbb`
- **core**: implement composite line identifiers `9e36f8d1`

### 🔧 Improvements & Optimizations

- **mcp**: fix indentation in fs_tests.rs `e6be5d65`
- **release**: add npm publishing step `73227982`
- **mcp**: enforce hard rejection of shell misuse `bf236fc4`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.8.1] - 2026-08-06

### 📋 Release Summary

This release updates the CLI to use soft hint mode by default for an improved user experience (7fc289d9). Additionally, the documentation has been expanded to provide clearer guidance on installation, available features, and system architecture (8819bc26).


### ✨ New Features & Enhancements

- **cli**: set soft hint mode as default `7fc289d9`

### 📚 Documentation & Examples

- **readme**: expand installation, features, and architecture `8819bc26`

## [0.8.0] - 2026-08-03

### 📋 Release Summary

This release introduces comprehensive remote filesystem support via SSH and SFTP, including host key verification and SSH agent support for Windows (648c53c5, a1906ecc, ebd5f91e, ffd937a5, 09b3e5e9). Additionally, updates to shell interaction and misuse detection provide a more reliable and intuitive user experience (63e9e215, de17cf79).


### ✨ New Features & Enhancements

- **mcp**: enable SSH agent support on Windows `09b3e5e9`
- **remote**: make remote filesystem support mandatory `648c53c5`
- **remote**: implement SSH and SFTP filesystem support `a1906ecc`
- **mcp**: implement SSH host key verification `ebd5f91e`
- **mcp**: implement remote filesystem support via SSH/SFTP `ffd937a5`

### 🐛 Bug Fixes & Stability

- **mcp**: improve ssh connections and shell hints `63e9e215`
- **mcp**: respect quotes in shell misuse detection `de17cf79`

### 🔄 Other Changes

2 maintenance, dependency, and tooling updates not listed individually.

## [0.7.0] - 2026-08-01

### 📋 Release Summary

This release introduces session working directories and configurable hint enforcement for improved MCP tool control (6c107ac2, 5d6d43e4). Security and reliability enhancements include refined shell command validation and clearer feedback for empty file searches (d4f95849, 4748e9e1, 9e86d8ac). Additionally, agent instructions have been updated for better clarity (e6f5a08e).


### ✨ New Features & Enhancements

- **mcp**: add configurable hint enforcement mode `5d6d43e4`
- **mcp**: implement session workdir and update deps `6c107ac2`

### 🐛 Bug Fixes & Stability

- **mcp**: improve shell misuse detection logic `d4f95849`
- **fs**: notify when no files match glob pattern `9e86d8ac`
- **mcp**: block shell commands that overlap with tools `4748e9e1`

### 📚 Documentation & Examples

- **root**: rename instructions to agents `e6f5a08e`

## [0.6.0] - 2026-07-29

### 📋 Release Summary

This release introduces stale-write protection, history management, and cleaner shell command outputs (1094a3cd, 63ae5c1d). File system operations are now more robust with improved path resolution, safer cleanup utilities, and optimized memory usage during content searches (eadcbae5, 8176151c, 0cbb2093). Additionally, several fixes resolve Windows path compatibility issues and overall binary performance has been optimized (291fdc6c, 67cc0107).


### ✨ New Features & Enhancements

- **fs**: implement stale-write protection and history management `1094a3cd`
- **shell**: strip terminal noise from command output `63ae5c1d`

### 🔧 Improvements & Optimizations

- **release**: optimize binary size and performance `67cc0107`
- **fs**: enhance file safety and cleanup utilities `0cbb2093`

### 🐛 Bug Fixes & Stability

- **mcp**: normalize windows path separators `291fdc6c`
- **fs**: improve path resolution errors and glob filtering `eadcbae5`
- **fs**: prevent OOM and apply pattern to content search `8176151c`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.5.2] - 2026-07-06

### 📋 Release Summary

This release includes internal configuration updates to streamline server dependencies (b4fdfd8b).


### 🔧 Improvements & Optimizations

- **server**: remove package definitions `b4fdfd8b`

## [0.5.1] - 2026-07-05

### 📋 Release Summary

This release streamlines the distribution process by automating publishing to the MCP registry (ef694c63). These updates ensure faster access to the latest version of the filesystem tools for all users.


### 🔧 Improvements & Optimizations

- **release**: automate MCP registry publishing `ef694c63`

## [0.5.0] - 2026-06-28

### 📋 Release Summary

This release introduces a simplified API for file access and line targeting, though these changes include breaking updates to how lines are specified (6a820ba9, eef5227c). New capabilities include a dedicated delete command, enhanced file listings, and an updated configuration schema (c7fd6a4e, 13f7fa5f). Additionally, CI workflows have been streamlined for improved project maintenance (11e1b8db, 0cb07e07).


### 🚨 Breaking Changes

⚠️ **Important**: This release contains breaking changes that may require code updates.

- **api**: simplify line targeting and file access `6a820ba9`

### ✨ New Features & Enhancements

- **fs**: implement delete command and enhance line targeting `c7fd6a4e`
- **mcp**: update config schema and enhance file listings `13f7fa5f`
- **api**: unify line targeting using string specs `eef5227c`

### 🔧 Improvements & Optimizations

- **workflow**: migrate pr brief to reusable workflow `0cb07e07`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.4.3] - 2026-05-13

### 📋 Release Summary

This release introduces high-performance file searching with regex support and expands the text editor's capabilities with a new delete command (0d9c1fcf, 3c278bc7). Reliability is improved through better handling of JSON-encoded parameters and stabilized file locking, while updated documentation provides clearer guidance on workspace tool constraints (5ec5fc7f, 37fd1a89, 6f31be19).


### ✨ New Features & Enhancements

- **fs**: add regex support and parallel file searching `0d9c1fcf`
- **fs**: add delete command to text_editor tool `3c278bc7`

### 🔧 Improvements & Optimizations

- **mcp**: clarify workdir tool usage constraints `6f31be19`

### 🐛 Bug Fixes & Stability

- **fs**: support json-encoded strings for array params `5ec5fc7f`
- **fs**: stabilize lock keys for non-existent files `37fd1a89`

## [0.4.2] - 2026-05-05

### 📋 Release Summary

This release improves file system reliability by ensuring original file permissions are preserved during atomic write operations (b92d43dc). This fix enhances security and consistency when editing files through the octofs server.


### 🐛 Bug Fixes & Stability

- **fs**: preserve file permissions in atomic_write `b92d43dc`

## [0.4.1] - 2026-05-03

### 📋 Release Summary

This release enhances the filesystem toolset with unified diff outputs for string replacements and improved line range validation for more reliable file editing (b0ce960a, 8a628812). Additionally, the project documentation has been rewritten to provide a clearer overview of the system architecture and usage instructions (86e4b7b0).


### ✨ New Features & Enhancements

- **mcp**: enhance line range validation and schema clarity `8a628812`
- **fs**: add unified diff output to str_replace `b0ce960a`

### 📚 Documentation & Examples

- **instructions**: rewrite for clarity and architecture `86e4b7b0`

## [0.4.0] - 2026-05-02

### 📋 Release Summary

This release introduces enhanced file viewing capabilities with support for multi-range selection and automatic out-of-bounds clamping (6f832c54, 8e54d4d3, cbc22c56, 708ecd53). User experience is improved through a streamlined text editor interface and more robust file locking via path canonicalization (48d2f32f, 79e08c6d, 5a1e6753). Additionally, shell execution is now strictly non-interactive to ensure stability, supported by updated toolchains and improved error handling for complex file operations (cf75acda, d4169097, e5a9ea1f).


### ✨ New Features & Enhancements

- **mcp**: implement structured line range types `708ecd53`
- **mcp**: enforce non-interactive shell execution `cf75acda`
- **mcp**: add multi-range support for file views `6f832c54`
- **fs**: clamp out-of-bounds line ranges `8e54d4d3`
- **mcp**: support per-file line ranges in view `cbc22c56`

### 🔧 Improvements & Optimizations

- **mcp**: flatten text editor command schema `48d2f32f`
- **mcp**: convert TextEditorParams to tagged enum `79e08c6d`
- **fs**: error when line ranges exceed path count `d4169097`

### 🐛 Bug Fixes & Stability

- **fs**: canonicalize paths for file lock keys `5a1e6753`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.3.1] - 2026-04-19

### 📋 Release Summary

This release improves working directory management and introduces helpful hints across all tool responses to provide better user guidance (be6c7044, 2a897f1a). Enhancements to file system tools and output formatting provide greater flexibility when viewing files and more consistent results (800c9490, 0c3528a0, 630b2377).


### 🚨 Breaking Changes

⚠️ **Important**: This release contains breaking changes that may require code updates.

- **mcp**: replace thread-local storage with call.workdir `be6c7044`

### ✨ New Features & Enhancements

- **mcp**: append hints to all tool responses `2a897f1a`

### 🔧 Improvements & Optimizations

- **mcp**: use typed WorkdirResult instead of JSON parsing `630b2377`
- remove unused tool_router field from OctofsServer `3c1b7450`
- **fs**: remove space after colon in line number formatting `0c3528a0`

### 🐛 Bug Fixes & Stability

- **fs**: allow null value for lines parameter `800c9490`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.3.0] - 2026-04-08

### 📋 Release Summary

This release introduces hash-based line selection and referencing, enabling stable edits through position-aware line identifiers. Content search has been added to file viewing tools, and the MCP protocol now supports hash-based line ranges. The ast_grep tool has been removed in favor of improved path resolution, and search functionality has been migrated to a pure-Rust implementation (953f7735, 41d6585d, 7a46c1bc).


### 🚨 Breaking Changes

⚠️ **Important**: This release contains breaking changes that may require code updates.

- **mcp**: remove ast_grep tool and add path resolution `9c607564`

### ✨ New Features & Enhancements

- **fs**: add hash line selection and dynamic schema `ad9b6456`
- **fs**: add content search to file view tools `55ca8508`
- **line-hash**: implement position-aware hashing `05f3960a`
- **mcp**: support hash-based line ranges `0e9e7aba`
- **cli**: add hash-based line identifiers for stable edits `5cd1a849`

### 🔧 Improvements & Optimizations

- **fs**: replace ripgrep with pure-Rust search `953f7735`
- **mcp**: unify view parameter to paths with ripgrep output `41d6585d`

### 📚 Documentation & Examples

- **readme**: add MCP tools reference and configuration `3cca5e67`

### 🔄 Other Changes

3 maintenance, dependency, and tooling updates not listed individually.

## [0.2.1] - 2026-03-27

### 📋 Release Summary

This release upgrades octofs to use the official rmcp SDK with HTTP transport for more reliable MCP connections (d0945d95) and eliminates race conditions when tools are interrupted (2e2fec9a). The update also streamlines the codebase, removes unused dependencies, and delivers refreshed documentation and branding for a cleaner user experience (c20664df, 69731527, 66e90fe9).


### ✨ New Features & Enhancements

- **mcp**: integrate official rmcp SDK with HTTP transport `d0945d95`

### 🔧 Improvements & Optimizations

- **mcp**: simplify return types and remove McpToolResult `c20664df`
- **mcp**: reformat code for better readability `5a79032e`

### 🐛 Bug Fixes & Stability

- **mcp**: race tool execution against SIGTERM on Unix `2e2fec9a`

### 📚 Documentation & Examples

- **readme**: remove roadmap section `ee3f56f0`
- add comprehensive project documentation and branding `66e90fe9`

### 🔄 Other Changes

1 maintenance, dependency, and tooling update not listed individually.

## [0.2.0] - 2026-03-25

### 📋 Release Summary

This release improves shell session management with reliable process cleanup on shutdown and adds fuzzy matching for safer file replacements. macOS users now have native x86_64 support.


### ✨ New Features & Enhancements

- **shell**: track and kill shell child process groups on shutdown `f197fd41`

### 🔧 Improvements & Optimizations

- **str_replace**: add fuzzy matching and atomic writes `c95c65fe`

### 🐛 Bug Fixes & Stability

- **shell**: replace setsid with process_group to allow signal propagation `29a08556`

### 🔄 Other Changes

- **release**: add x86_64-apple-darwin build target `eb27d212`

### 📊 Release Summary

**Total commits**: 4 across 4 categories

✨ **1** new feature - *Enhanced functionality*
🔧 **1** improvement - *Better performance & code quality*
🐛 **1** bug fix - *Improved stability*
🔄 **1** other change - *Maintenance & tooling*

## [0.1.1] - 2026-03-20

### 📋 Release Summary

This release introduces MCP server configuration for seamless filesystem tool integration. Shell commands now run reliably without hanging on interactive prompts, while text editing operations handle conflicts more accurately.


### ✨ New Features & Enhancements

- **mcp**: add MCP server configuration for octofs filesystem tools `568a4950`

### 🔧 Improvements & Optimizations

- **text_editing**: improve formatting and line wrapping `5550ee62`
- **text_editing**: extract duplicate check logic to helper function `9b43a432`

### 🐛 Bug Fixes & Stability

- **shell**: prevent interactive prompts from hanging shell commands `d937d4d2`
- **mcp**: resolve false conflicts in text editor operations `fd8c8800`

### 🔄 Other Changes

- add pre-commit hooks and rust toolchain config `a41e1675`
- update files `291f2769`

### 📊 Release Summary

**Total commits**: 7 across 4 categories

✨ **1** new feature - *Enhanced functionality*
🔧 **2** improvements - *Better performance & code quality*
🐛 **2** bug fixes - *Improved stability*
🔄 **2** other changes - *Maintenance & tooling*

All notable changes to this project will be documented in this file.

## [0.1.0] - 2026-03-15

### 📋 Release Summary

This initial release of octofs delivers a standalone MCP filesystem tools server that lets you view, edit, shell, and search your working directory with confidence. The update fixes two edge-case issues that could cause silent failures when parsing certain file structures.


### 🐛 Bug Fixes & Stability

- **mcp**: add missing jsonrpc field rename for deserialization `0e3409de`
- **fs**: tighten structural noise detection for compound closers `b05dc494`

### 🔄 Other Changes

- upgrade Rust toolchain to 1.92.0 `17d39053`
- Initial release `5c1118bd`
- Initial commit `f1dca141`

### 📊 Release Summary

**Total commits**: 5 across 2 categories

🐛 **2** bug fixes - *Improved stability*
🔄 **3** other changes - *Maintenance & tooling*
