// Copyright 2026 Muvon Un Limited
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Core functionality and shared utilities for file system operations.

use super::super::McpToolCall;
use super::remote::{
	io_exists, io_is_dir, io_metadata, io_read_capped, io_read_to_string, resolve_path_source, PathSource,
};
use crate::mcp::fs::search::ViewFlags;
use crate::mcp::fs::{ast, delta, directory, file_ops, structure, text_editing};
use crate::utils::line_hash::{self, is_saved_tool_output, Endpoint};
use crate::utils::truncation::{format_line_spans, format_line_spans_as_stored, format_megabytes, MAX_RESULT_BYTES};
use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::OnceLock;

/// Resolve a path relative to the session working directory
/// If the path is absolute, returns it as-is
/// If the path is relative, resolves it relative to the session working directory
pub fn resolve_path(path_str: &str, workdir: &Path) -> std::path::PathBuf {
	let path = Path::new(path_str);
	if path.is_absolute() {
		path.to_path_buf()
	} else {
		workdir.join(path)
	}
}

// Line-index resolution (negative indexing, clamping) lives in utils::line_hash so it is
// shared with text_editing — see line_hash::resolve_line_index / resolve_line_index_clamped.
use crate::utils::line_hash::resolve_line_index_clamped;

// Undo history: per-file snapshots with a global byte budget so a long-lived
// server (HTTP mode, days of edits) cannot grow without bound.
const MAX_HISTORY_PER_FILE: usize = 10;
const MAX_HISTORY_TOTAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
struct HistoryStore {
	files: HashMap<String, Vec<Option<String>>>,
	// One entry per snapshot push, oldest first. May reference paths whose oldest
	// snapshot is already gone (undo pops, per-file cap) — eviction skips those.
	order: std::collections::VecDeque<String>,
	total_bytes: usize,
}

impl HistoryStore {
	fn push(&mut self, key: String, content: Option<String>, byte_cap: usize) {
		self.total_bytes += content.as_ref().map_or(0, String::len);
		let history = self.files.entry(key.clone()).or_default();
		if history.len() >= MAX_HISTORY_PER_FILE {
			let removed = history.remove(0);
			self.total_bytes -= removed.as_ref().map_or(0, String::len);
		}
		history.push(content);
		self.order.push_back(key);

		// Over budget: drop the globally oldest snapshots. `len() > 1` keeps the
		// snapshot just pushed even if it alone exceeds the cap — evicting it
		// would silently break undo for the file being edited right now.
		while self.total_bytes > byte_cap && self.order.len() > 1 {
			let Some(oldest) = self.order.pop_front() else {
				break;
			};
			let Some(history) = self.files.get_mut(&oldest) else {
				continue;
			};
			if history.is_empty() {
				self.files.remove(&oldest);
				continue;
			}
			let removed = history.remove(0);
			self.total_bytes -= removed.as_ref().map_or(0, String::len);
			if history.is_empty() {
				self.files.remove(&oldest);
			}
		}
	}

	fn pop(&mut self, key: &str) -> Option<Option<String>> {
		let history = self.files.get_mut(key)?;
		let content = history.pop()?;
		self.total_bytes -= content.as_ref().map_or(0, String::len);
		if history.is_empty() {
			self.files.remove(key);
		}
		Some(content)
	}
}

static FILE_HISTORY: OnceLock<Mutex<HistoryStore>> = OnceLock::new();

fn file_history() -> &'static Mutex<HistoryStore> {
	FILE_HISTORY.get_or_init(|| Mutex::new(HistoryStore::default()))
}

// Save the current content of a file for undo
pub async fn save_file_history(source: &PathSource) -> Result<()> {
	if io_exists(source).await? {
		let content = io_read_to_string(source).await?;
		// Use the same canonicalized key as the file lock map so undo history
		// follows the file even when callers pass aliased paths.
		let path_str = text_editing::lock_key_for_source(source);
		file_history()
			.lock()
			.map_err(|_| anyhow!("Failed to acquire lock on file history"))?
			.push(path_str, Some(content), MAX_HISTORY_TOTAL_BYTES);
	}
	Ok(())
}

/// Publish snapshots only after the whole transaction has committed.
pub(crate) fn record_transaction_history(snapshots: Vec<(String, Option<String>)>) {
	let mut history = file_history().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
	for (key, content) in snapshots {
		history.push(key, content, MAX_HISTORY_TOTAL_BYTES);
	}
}

/// Earlier contents of a file, newest first: what its line ids named before each
/// recorded edit.
pub(crate) fn file_snapshots(source: &PathSource) -> Vec<String> {
	let key = text_editing::lock_key_for_source(source);
	let history = file_history().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
	history
		.files
		.get(&key)
		.map(|snapshots| snapshots.iter().rev().flatten().cloned().collect())
		.unwrap_or_default()
}

// Undo the last edit to a file
pub async fn undo_edit(source: &PathSource) -> Result<String> {
	// Serialize with other writers on the same file — without this, an undo racing a
	// concurrent str_replace/batch_edit could interleave the pop and write and lose data.
	let file_lock = text_editing::acquire_file_lock(source).await?;
	let _lock_guard = file_lock.lock().await;

	let path_str = text_editing::lock_key_for_source(source);
	let previous_content = file_history()
		.lock()
		.map_err(|_| anyhow!("Failed to acquire lock on file history"))?
		.pop(&path_str);

	if let Some(prev_content) = previous_content {
		match prev_content {
			Some(content) => text_editing::atomic_write(source, &content).await?,
			None => super::remote::io_remove_file(source).await?,
		}
		// The restored content is not what the model last saw as a whole.
		delta::forget(source);

		Ok(format!("Successfully undid the last edit to {}", source.display()))
	} else {
		bail!("No more undo history for this file (up to 10 levels are stored per file).");
	}
}

// Main execution functions

// Execute a text editor command following modern text editor specifications
pub async fn execute_text_edit(call: &McpToolCall) -> Result<String> {
	let command = match call.parameters.get("command") {
		Some(Value::String(cmd)) => cmd.clone(),
		None | Some(Value::Null) => infer_text_edit_command(call)?.to_string(),
		Some(_) => {
			bail!("Command parameter must be a string");
		}
	};

	// Execute the appropriate command with cancellation checks
	match command.as_str() {
		"create" => {
			let path = match call.parameters.get("path") {
				Some(Value::String(p)) => p.clone(),
				_ => {
					bail!("Missing or invalid 'path' parameter for create command");
				}
			};
			let content = match call.parameters.get("content") {
				Some(Value::String(txt)) => txt.clone(),
				_ => {
					bail!("Missing or invalid 'content' parameter for create command");
				}
			};
			let overwrite = call
				.parameters
				.get("overwrite")
				.and_then(|v| v.as_bool())
				.unwrap_or(false);
			let source = resolve_path_source(&path, &call.workdir);
			if overwrite && io_exists(&source).await? {
				text_editing::overwrite_file_spec(&source, &content).await
			} else {
				file_ops::create_file_spec(&source, &content).await
			}
		}
		"str_replace" if call.parameters.get("edits").is_some_and(|v| !v.is_null()) => {
			super::multi_edit::execute_edits(call).await
		}
		"str_replace" => {
			let path = match call.parameters.get("path") {
				Some(Value::String(p)) => p.clone(),
				_ => {
					bail!("Missing or invalid 'path' parameter for str_replace command");
				}
			};
			let old_text = match call.parameters.get("old_text") {
				Some(Value::String(s)) => s.clone(),
				_ => {
					bail!("Missing or invalid 'old_text' parameter");
				}
			};
			let new_text = match call.parameters.get("new_text") {
				Some(Value::String(s)) => s.clone(),
				_ => {
					bail!("Missing or invalid 'new_text' parameter");
				}
			};
			let replace_all = call
				.parameters
				.get("replace_all")
				.and_then(|v| v.as_bool())
				.unwrap_or(false);
			let source = resolve_path_source(&path, &call.workdir);
			text_editing::str_replace_spec(&source, &old_text, &new_text, replace_all).await
		}
		"undo_edit" => {
			let path = match call.parameters.get("path") {
				Some(Value::String(p)) => p.clone(),
				_ => {
					bail!("Missing or invalid 'path' parameter for undo_edit command");
				}
			};
			undo_edit(&resolve_path_source(&path, &call.workdir)).await
		}
		"delete" => {
			let path = match call.parameters.get("path") {
				Some(Value::String(p)) => p.clone(),
				_ => {
					bail!("Missing or invalid 'path' parameter for delete command");
				}
			};
			text_editing::delete_file_spec(&resolve_path_source(&path, &call.workdir)).await
		}
		_ => bail!("Invalid command: {command}. Allowed commands are: create, str_replace, delete, undo_edit"),
	}
}

/// The `command` of a `text_edit` call that omits it, taken from the parameters it does
/// carry. `delete` and `undo_edit` are never inferred: a guess there loses a file or a
/// revision the caller did not name.
fn infer_text_edit_command(call: &McpToolCall) -> Result<&'static str> {
	let given = |name: &str| call.parameters.get(name).is_some_and(|v| !v.is_null());
	if given("edits") || given("old_text") {
		Ok("str_replace")
	} else if given("content") {
		Ok("create")
	} else {
		bail!("Missing `command`: one of create, str_replace, delete, undo_edit.")
	}
}

/// Parse an optional `start`/`end` endpoint parameter from the tool call.
fn parse_optional_endpoint(value: Option<&Value>, name: &str) -> Result<Option<Endpoint>> {
	match value {
		Some(v) if !v.is_null() => Ok(Some(
			line_hash::parse_endpoint(v).map_err(|e| anyhow!("Invalid '{name}': {e}"))?,
		)),
		_ => Ok(None),
	}
}

/// Resolve one endpoint to a 1-indexed line for viewing. Both numbers and line ids
/// clamp to file bounds (setting `clamped`) — a view is self-correcting because it
/// returns fresh ids, so a stale id's position part is still the best answer.
fn resolve_endpoint_to_line(ep: &Endpoint, total_lines: usize, clamped: &mut bool) -> Result<usize> {
	let n = match ep {
		Endpoint::Number(n) => *n,
		Endpoint::Id { line, .. } => *line as i64,
	};
	let (line, was) =
		resolve_line_index_clamped(n, total_lines).map_err(|e| anyhow!("Invalid lines parameter: {e}"))?;
	*clamped |= was;
	Ok(line)
}

/// Resolve a `view` line range from optional start/end endpoints into a clamped
/// `(start, end)` 1-indexed tuple. Returns None when both endpoints are absent
/// (whole file). Missing `start` defaults to line 1, missing `end` to the last line.
async fn resolve_view_range(
	start_ep: Option<Endpoint>,
	end_ep: Option<Endpoint>,
	source: &PathSource,
) -> Result<Option<(usize, i64)>> {
	if start_ep.is_none() && end_ep.is_none() {
		return Ok(None);
	}

	// Same limit view_file_spec enforces — check before loading so a huge file isn't
	// read fully here just to resolve a range and then be rejected downstream.
	if let Ok(meta) = io_metadata(source).await {
		if meta.size > file_ops::MAX_VIEW_FILE_BYTES {
			bail!("File is too large (>5MB)");
		}
	}

	let total_lines = match io_read_capped(source, file_ops::MAX_VIEW_FILE_BYTES).await {
		Ok(Some(bytes)) => String::from_utf8(bytes).map(|c| c.lines().count()).unwrap_or(0),
		Ok(None) => bail!("File is too large (>5MB)"),
		Err(_) => 0,
	};

	if total_lines == 0 {
		// Empty/unreadable file: there is nothing to clamp a range against, so render the
		// (empty) whole file rather than erroring on an out-of-bounds line.
		return Ok(None);
	}

	let start_ep = start_ep.unwrap_or(Endpoint::Number(1));
	let end_ep = end_ep.unwrap_or(Endpoint::Number(-1));
	let (start, end) = resolve_line_span(&start_ep, &end_ep, total_lines)?;
	Ok(Some((start, end as i64)))
}

/// Resolve one span's endpoints to clamped 1-indexed lines, hinting when the span
/// was transposed or clamped.
fn resolve_line_span(start_ep: &Endpoint, end_ep: &Endpoint, total_lines: usize) -> Result<(usize, usize)> {
	let mut clamped = false;
	let mut start = resolve_endpoint_to_line(start_ep, total_lines, &mut clamped)?;
	let mut end = resolve_endpoint_to_line(end_ep, total_lines, &mut clamped)?;
	// Transposed endpoints name exactly one range, so serve it and say what was
	// read. Erroring here costs a whole round-trip to be told the obvious.
	if start > end {
		std::mem::swap(&mut start, &mut end);
		crate::mcp::request_ctx::push_hint(&format!(
			"start was after end, so the range was read as [{start}, {end}]."
		));
	}
	if clamped {
		crate::mcp::request_ctx::push_hint(&format!(
			"Range clamped to [{start}, {end}]: the file has {total_lines} lines (negative indices count from the end)."
		));
	}
	Ok((start, end))
}

/// Parse `ranges` into endpoint pairs before the file is read, so a malformed span
/// fails without I/O. A span without `start` begins at line 1 and one without `end`
/// runs to the last line, as the call's own `start`/`end` do.
fn parse_view_ranges(value: &Value) -> Result<Vec<(Endpoint, Endpoint)>> {
	let Some(items) = value.as_array() else {
		bail!("`ranges` must be an array of {{\"start\", \"end\"}} objects, e.g. [{{\"start\": 10, \"end\": 20}}].");
	};
	if items.is_empty() {
		bail!("`ranges` must name at least one span — drop it to read the whole file.");
	}
	items
		.iter()
		.enumerate()
		.map(|(index, item)| {
			if !item.is_object() {
				bail!("`ranges[{index}]` must be an object, e.g. {{\"start\": 10, \"end\": 20}}.");
			}
			let endpoint = |key: &str, default: i64| -> Result<Endpoint> {
				let name = format!("ranges[{index}].{key}");
				Ok(parse_optional_endpoint(item.get(key), &name)?.unwrap_or(Endpoint::Number(default)))
			};
			Ok((endpoint("start", 1)?, endpoint("end", -1)?))
		})
		.collect()
}

/// Read several spans of one file in one view. Each span resolves like a single
/// range; the spans are then sorted and merged so no line renders twice.
async fn view_file_ranges(source: &PathSource, ranges: &[(Endpoint, Endpoint)]) -> Result<String> {
	let content = file_ops::read_view_file(source).await?;
	let lines: Vec<&str> = content.lines().collect();
	if lines.is_empty() {
		return Ok("[empty file, 0 lines]".to_string());
	}

	let mut spans = ranges
		.iter()
		.map(|(start_ep, end_ep)| resolve_line_span(start_ep, end_ep, lines.len()))
		.collect::<Result<Vec<_>>>()?;
	spans.sort_unstable();
	let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
	for (start, end) in spans {
		match merged.last_mut() {
			// Adjacent spans merge too: a gap marker for zero lines is noise.
			Some(last) if start <= last.1 + 1 => last.1 = last.1.max(end),
			_ => merged.push((start, end)),
		}
	}
	Ok(if is_saved_tool_output(&source.display()) {
		format_line_spans_as_stored(&lines, &merged)
	} else {
		format_line_spans(&lines, &merged)
	})
}

/// Whether any line-range parameter (`start`, `end` or `ranges`) is set.
fn has_line_range(call: &McpToolCall) -> bool {
	["start", "end", "ranges"]
		.iter()
		.any(|key| call.parameters.get(*key).is_some_and(|value| !value.is_null()))
}

/// Whether the call is a content search (`content` set and not blank).
fn searches_content(call: &McpToolCall) -> bool {
	call.parameters
		.get("content")
		.and_then(Value::as_str)
		.is_some_and(|content| !content.trim().is_empty())
}

/// `ranges` names every span itself, so it excludes a content search and the call's
/// own `start`/`end`.
fn reject_ranges_conflicts(call: &McpToolCall) -> Result<()> {
	if searches_content(call) {
		bail!("`ranges` cannot be combined with `content`: a content search covers the whole file — drop `ranges`, or set `context` for lines around each match.");
	}
	if ["start", "end"]
		.iter()
		.any(|key| call.parameters.get(*key).is_some_and(|value| !value.is_null()))
	{
		bail!("`ranges` cannot be combined with `start`/`end`: put every span in `ranges`.");
	}
	Ok(())
}

async fn view_existing_path(call: &McpToolCall, path: &str, source: &PathSource) -> Result<String> {
	let flags_param = call.parameters.get("flags").and_then(|v| v.as_str());
	let has_content = searches_content(call);

	// AST-pattern search (`ast` + `content`): exclusive of outlines, ranges
	// and regex, so it is dispatched before every other mode.
	if call.parameters.get("ast").and_then(|v| v.as_bool()).unwrap_or(false) {
		let pattern = call.parameters.get("content").and_then(|v| v.as_str()).map(str::trim);
		let Some(pattern) = pattern else {
			bail!("`ast` requires `content`: pass the AST pattern there, e.g. `fn $NAME($$$ARGS)`.");
		};
		if pattern.is_empty() {
			bail!("`ast` requires a non-empty `content` pattern, e.g. `fn $NAME($$$ARGS)`.");
		}
		if call.parameters.get("regex").and_then(|v| v.as_bool()).unwrap_or(false) {
			bail!("`ast` cannot be combined with `regex`: an AST pattern matches the syntax tree, not text — drop `regex`.");
		}
		if has_line_range(call) {
			bail!("`ast` cannot be combined with `start`/`end`/`ranges`: an AST search returns whole matches — drop them.");
		}
		// `s`/`v`/`o`/`i` need ast-specific messages, so they are checked here
		// rather than in `ViewFlags::parse`, whose `content`-mode messages
		// would advise dropping `content` — which `ast` requires.
		for flag in flags_param.unwrap_or_default().chars() {
			match flag {
				's' => bail!("View flag s cannot be combined with `ast`: an outline is its own output — drop `s`."),
				'v' => bail!(
					"View flag v cannot be combined with `ast`: an AST search has no non-matching lines — drop `v`."
				),
				'o' => bail!("View flag o cannot be combined with `ast`: an AST match renders whole lines — drop `o`."),
				'i' => bail!(
					"View flag i cannot be combined with `ast`: an AST pattern matches the code as written — drop `i`."
				),
				_ => {}
			}
		}
		return ast::view_ast(call, path, source, pattern).await;
	}

	// Structural outline (`s`): exclusive of content search, listings and
	// ranges, so it is dispatched before every other mode.
	if ViewFlags::parse(flags_param, has_content)?.structure {
		if has_line_range(call) {
			bail!("View flag s cannot be combined with `start`/`end`/`ranges`: an outline is not a line range — drop them.");
		}
		return structure::view_outline(call, path, source).await;
	}

	// Directory: dispatch directly with the path string
	if io_is_dir(source).await? {
		return directory::list_directory(call, path).await;
	}

	// File + `ranges`: several spans in one read. Dispatched before content search,
	// which would otherwise drop the spans silently.
	if let Some(ranges) = call.parameters.get("ranges").filter(|value| !value.is_null()) {
		reject_ranges_conflicts(call)?;
		return view_file_ranges(source, &parse_view_ranges(ranges)?).await;
	}

	// File + content: search the file for a literal/regex pattern and render with the same hash/number format
	if let Some(content_pattern) = call.parameters.get("content").and_then(|v| v.as_str()) {
		if !content_pattern.trim().is_empty() {
			let context_lines = call.parameters.get("context").and_then(|v| v.as_i64()).unwrap_or(0) as usize;
			let regex_flag = call.parameters.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);
			let flags = ViewFlags::parse(flags_param, true)?;
			return file_ops::view_file_with_content_search(
				source,
				path,
				content_pattern,
				context_lines,
				regex_flag,
				flags,
			)
			.await;
		}
	}

	// File + `l`: its size and modification time, without reading it.
	if ViewFlags::parse(flags_param, false)?.long {
		let meta = io_metadata(source).await?;
		return Ok(format!("{path}\t{}", directory::long_suffix(meta.size, meta.modified)));
	}

	// File: optional start/end line range (both omitted → whole file).
	let start_ep = parse_optional_endpoint(call.parameters.get("start"), "start")?;
	let end_ep = parse_optional_endpoint(call.parameters.get("end"), "end")?;
	let range = resolve_view_range(start_ep, end_ep, source).await?;
	let full = call.parameters.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
	file_ops::view_file_spec(source, range, full).await
}

const MAX_PATH_LIST_BYTES: usize = 8192;
const MAX_PATH_LIST_ENTRIES: usize = 32;
const MAX_ERROR_PATH_PREVIEW_CHARS: usize = 160;

fn path_error_preview(path: &str) -> String {
	let mut chars = path.chars();
	let preview: String = chars.by_ref().take(MAX_ERROR_PATH_PREVIEW_CHARS).collect();
	if chars.next().is_some() {
		format!("{preview:?}...")
	} else {
		format!("{path:?}")
	}
}

/// Split a `path` that lists several paths (`a|b`) into its entries. The list is
/// checked before any entry is touched, so an unsafe or wasteful one costs no I/O.
fn split_path_list(path: &str) -> Result<Vec<&str>> {
	if path.len() > MAX_PATH_LIST_BYTES {
		bail!(
			"Invalid `|`-separated path list: {} bytes exceeds the {MAX_PATH_LIST_BYTES}-byte limit. Split it into separate `view` calls.",
			path.len()
		);
	}
	if path.chars().any(char::is_control) {
		bail!("Invalid `|`-separated path list: control characters are not allowed. Pass the list on a single line.");
	}

	let entries: Vec<&str> = path.split('|').map(str::trim).collect();
	if entries.iter().any(|entry| entry.is_empty()) {
		bail!("Invalid `|`-separated path list {path:?}: every path must be non-empty.");
	}
	if entries.len() > MAX_PATH_LIST_ENTRIES {
		bail!(
			"Invalid `|`-separated path list: {} paths exceeds the {MAX_PATH_LIST_ENTRIES}-path limit. Split it into separate `view` calls.",
			entries.len()
		);
	}
	let mut seen = HashSet::with_capacity(entries.len());
	for entry in &entries {
		if !seen.insert(*entry) {
			bail!("Invalid `|`-separated path list: duplicate path {entry:?}. Remove duplicates before retrying.");
		}
	}
	Ok(entries)
}

async fn search_path_alternatives(call: &McpToolCall, path: &str) -> Result<String> {
	// Checked before any root is searched, like the roots themselves.
	let flags = ViewFlags::parse(call.parameters.get("flags").and_then(|v| v.as_str()), true)?;
	let roots = split_path_list(path)?;

	// Resolve every root before searching any of them, so a typo is reported without
	// first traversing an earlier tree. Roots are alternatives, not a conjunction: a
	// caller probing where something lives ("pyproject.toml|setup.cfg|setup.py") is
	// asking about whichever of them exist, so absent roots are skipped and only an
	// entirely absent set is an error.
	let mut sources = Vec::with_capacity(roots.len());
	let mut missing = Vec::new();
	for root in roots {
		let source = resolve_path_source(root, &call.workdir);
		if !io_exists(&source).await? {
			missing.push(path_error_preview(root));
			continue;
		}
		let is_directory = io_is_dir(&source).await?;
		sources.push((root, source, is_directory));
	}
	// Root lists can be long and each root is caller-supplied, so summarise rather
	// than echoing every one back.
	let summarize = |roots: &[String]| {
		let shown = roots.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
		match roots.len().saturating_sub(3) {
			0 => shown,
			more => format!("{shown} (+{more} more)"),
		}
	};
	if sources.is_empty() {
		bail!("No search root found: none of {} exist.", summarize(&missing));
	}
	if !missing.is_empty() {
		crate::mcp::request_ctx::push_hint(&format!("Skipped absent search root(s): {}.", summarize(&missing)));
	}

	let mut results = Vec::new();
	for (root, source, is_directory) in sources {
		let result = view_existing_path(call, root, &source).await?;
		if result.is_empty() {
			continue;
		}
		// A directory result and a one-row file result already name their files.
		if is_directory || flags.output.is_compact() {
			results.push(result);
		} else {
			results.push(format!("{root}:\n{result}"));
		}
	}

	Ok(results.join(flags.output.separator()))
}

// Execute view command - unified read-only tool for files, directories and content search.
// Several paths in one call come back as one section each (see `view_sections`).
pub async fn execute_view(call: &McpToolCall) -> Result<String> {
	let result = render_view(call).await?;
	if result.len() > MAX_RESULT_BYTES {
		bail!(
			"Result is {}, too large to return in one tool result (limit {}). Narrow `path`, `pattern` or `content`, or read the file in `start`/`end` ranges.",
			format_megabytes(result.len()),
			format_megabytes(MAX_RESULT_BYTES)
		);
	}
	Ok(result)
}

/// The `path` parameter of a view: one path, or several joined with `|`. An array is
/// rejected with a pointer to that form, and so is `paths`. Every view entry point
/// (text and image) reads `path` here first, so the `paths` check lives here too.
fn view_path(call: &McpToolCall) -> Result<Option<&str>> {
	reject_paths_param(call)?;
	match call.parameters.get("path") {
		None | Some(Value::Null) => Ok(None),
		Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s)),
		Some(Value::Array(_)) => bail!(
			"`path` must be a string. To view several paths in one call, join them with `|`, e.g. \"src/a.rs|src/b.rs\"."
		),
		_ => bail!("Missing or invalid 'path' parameter. Pass a path string, e.g. \"src/main.rs\"."),
	}
}

/// The image block `view` returns for an image path. Checked before any text
/// rendering: a `.png` read as text is an invalid-UTF-8 error, not a picture.
pub async fn execute_view_image(call: &McpToolCall) -> Result<Option<file_ops::ImageView>> {
	let Some(path) = view_path(call)? else { return Ok(None) };
	file_ops::view_image_spec(&resolve_path_source(path, &call.workdir), path).await
}

/// Symbol navigation moved to the `symbol` tool. A `view` call that still
/// carries `symbol` (or the `r` flag) gets the equivalent `symbol` call
/// instead of a silent whole-file read.
fn reject_moved_symbol_params(call: &McpToolCall) -> Result<()> {
	let references = call
		.parameters
		.get("flags")
		.and_then(|v| v.as_str())
		.is_some_and(|flags| flags.contains('r'));
	let relation = if references { ", relation: \"references\"" } else { "" };
	if let Some(symbol) = call.parameters.get("symbol").filter(|value| !value.is_null()) {
		let name = symbol.as_str().unwrap_or("<name>");
		let path = call.parameters.get("path").and_then(|v| v.as_str()).unwrap_or("<path>");
		bail!(
			"`view` no longer takes `symbol`: symbol navigation moved to the `symbol` tool. Call `symbol` with name: {name:?}, path: {path:?}{relation}."
		);
	}
	if references {
		bail!(
			"View flag r does not exist on `view`: symbol references are the `symbol` tool with name, path and relation: \"references\" — drop `r`."
		);
	}
	Ok(())
}

/// `paths` is not a parameter of `view`: serde drops the key, so without this check the
/// call fails with a "Missing `path`" error that does not say what to pass instead.
fn reject_paths_param(call: &McpToolCall) -> Result<()> {
	let Some(paths) = call.parameters.get("paths").filter(|value| !value.is_null()) else {
		return Ok(());
	};
	let listed: Option<Vec<&str>> = paths
		.as_array()
		.and_then(|items| items.iter().map(Value::as_str).collect());
	let joined = match listed {
		Some(items) if !items.is_empty() => items.join("|"),
		_ => "a.rs|b.rs".to_string(),
	};
	bail!("`view` has no `paths` parameter: join the files in `path` with `|`, e.g. path: {joined:?}.")
}

async fn render_view(call: &McpToolCall) -> Result<String> {
	reject_moved_symbol_params(call)?;
	let Some(path) = view_path(call)? else {
		if let Some(reads) = ranges_by_file(call, &[])? {
			return view_sections(call, reads).await;
		}
		bail!("Missing `path`: pass a path or a nonempty `ranges` list with a path on every span.");
	};

	// A background job's resource link reads like a file. Models try `view` on it
	// first, and a client's generic resource reader may sit behind tool search
	// (Claude Code's ReadMcpResourceTool is deferred), costing a round trip.
	if let Some(id) = super::background::job_id_from_uri(path) {
		return super::background::resource_text(id).ok_or_else(|| anyhow!("No such background job: {path}"));
	}

	let source = resolve_path_source(path, &call.workdir);
	let exists = io_exists(&source).await?;
	// A path that does not exist as written and holds `|` lists several paths: the
	// roots of one search with `content`, otherwise a view of each.
	let listed = !exists && path.contains('|');
	if listed && searches_content(call) {
		return search_path_alternatives(call, path).await;
	}
	let paths = if listed { split_path_list(path)? } else { vec![path] };

	// `ranges` whose items name files of their own: one read per file.
	if let Some(reads) = ranges_by_file(call, &paths)? {
		return view_sections(call, reads).await;
	}
	if listed {
		let reads = paths
			.into_iter()
			.map(|entry| (entry.to_string(), parameters_for_path(call, entry)))
			.collect();
		return view_sections(call, reads).await;
	}
	if exists {
		return view_existing_path(call, path, &source).await;
	}

	Err(path_not_found(call, path, &source).await)
}

/// The error for a path that does not exist. It names the path and where it resolved
/// to — a bare "File not found" hides workdir mismatches (relative path resolved
/// against an unexpected root).
async fn path_not_found(call: &McpToolCall, path: &str, source: &PathSource) -> anyhow::Error {
	let nearby = match source {
		PathSource::Local(missing) => directory::missing_path_hint(missing.clone(), call.workdir.clone()).await,
		PathSource::Remote { .. } => String::new(),
	};
	anyhow!("Path not found: {} (resolved to {}){nearby}", path, source.display())
}

/// Blank line between the sections of a multi-path view.
const VIEW_SECTION_GAP: &str = "\n\n";
/// Stands in for a read that would take the result past `MAX_RESULT_BYTES`.
const READ_NOT_RETURNED: &str = "[not returned: with it this result would pass the size limit of one tool result; view it in another call or in smaller `start`/`end` ranges]";
/// An image comes back as an image block, which only a call for that one path returns.
const IMAGE_IN_PATH_LIST: &str = "image file: view it in a call of its own";

/// The call's parameters for one path of a multi-path view: `path` replaced, the rest kept.
fn parameters_for_path(call: &McpToolCall, path: &str) -> Value {
	let mut parameters = call.parameters.clone();
	if let Some(fields) = parameters.as_object_mut() {
		fields.insert("path".to_string(), Value::String(path.to_string()));
	}
	parameters
}

/// The reads of a `ranges` list whose items name files of their own: one per file, in
/// the order the files first appear, each with the spans given for it. An item without
/// `path` belongs to every path of the call (`call_paths`: its `path`, or the entries of
/// its `|` list). `None` when no item names a file, which leaves the ordinary read.
fn ranges_by_file(call: &McpToolCall, call_paths: &[&str]) -> Result<Option<Vec<(String, Value)>>> {
	let Some(ranges) = call.parameters.get("ranges") else {
		return Ok(None);
	};
	let Some(items) = ranges.as_array() else {
		return Ok(None);
	};
	if !items
		.iter()
		.any(|item| item.get("path").is_some_and(|path| !path.is_null()))
	{
		return Ok(None);
	}
	// Checked on the whole list, so an error names an item by the index the caller gave it.
	reject_ranges_conflicts(call)?;
	parse_view_ranges(ranges)?;

	let mut files: Vec<(String, Vec<Value>)> = Vec::new();
	for (index, item) in items.iter().enumerate() {
		let named;
		let paths = match item.get("path") {
			None | Some(Value::Null) if call_paths.is_empty() => {
				bail!("`ranges[{index}].path` is required without a top-level path.")
			}
			None | Some(Value::Null) => call_paths,
			Some(Value::String(path)) if !path.trim().is_empty() => {
				named = [path.trim()];
				&named[..]
			}
			Some(_) => bail!("`ranges[{index}].path` must be a non-empty path string."),
		};
		for path in paths {
			match files.iter_mut().find(|(file, _)| file.as_str() == *path) {
				Some((_, spans)) => spans.push(item.clone()),
				None => files.push((path.to_string(), vec![item.clone()])),
			}
		}
	}
	Ok(Some(
		files
			.into_iter()
			.map(|(path, spans)| {
				let mut parameters = parameters_for_path(call, &path);
				if let Some(fields) = parameters.as_object_mut() {
					fields.insert("ranges".to_string(), Value::Array(spans));
				}
				(path, parameters)
			})
			.collect(),
	))
}

/// View one path of a multi-path call, as a call for that path alone would.
async fn view_one_path(call: &McpToolCall, path: &str) -> Result<String> {
	let source = resolve_path_source(path, &call.workdir);
	if !io_exists(&source).await? {
		return Err(path_not_found(call, path, &source).await);
	}
	if file_ops::image_mime_by_extension(path).is_some() && !io_is_dir(&source).await? {
		bail!(IMAGE_IN_PATH_LIST);
	}
	view_existing_path(call, path, &source).await
}

/// Render several reads as one result: a `path:` section each, in the order given.
/// A read that fails is reported in its section, so the others still come back; the
/// call fails only when none of them could be read.
///
/// Each read is within `MAX_RESULT_BYTES` alone, but a reply past it closes the client's
/// connection. A read that no longer fits is named instead of returned, and dropped from
/// the view cache: the model has not seen it.
async fn view_sections(call: &McpToolCall, reads: Vec<(String, Value)>) -> Result<String> {
	let not_returned = |path: &str| format!("{path}:\n{READ_NOT_RETURNED}");
	// Room kept for naming every read still to come, should none of them fit.
	let mut pending: usize = reads
		.iter()
		.map(|(path, _)| VIEW_SECTION_GAP.len() + not_returned(path).len())
		.sum();
	let mut used = 0;
	let mut sections = Vec::with_capacity(reads.len());
	// A hint names no file of its own, so each is tied to the path whose read raised it.
	let mut hints = Vec::new();
	let mut any_read = false;
	for (path, parameters) in reads {
		pending -= VIEW_SECTION_GAP.len() + not_returned(&path).len();
		let read = McpToolCall {
			tool_name: call.tool_name.clone(),
			parameters,
			tool_id: call.tool_id.clone(),
			workdir: call.workdir.clone(),
		};
		let rendered = view_one_path(&read, &path).await;
		hints.extend(
			crate::mcp::request_ctx::drain_hints()
				.into_iter()
				.map(|hint| format!("{path}: {hint}")),
		);
		any_read |= rendered.is_ok();
		let mut section = format!("{path}:\n{}", rendered.unwrap_or_else(|error| error.to_string()));
		if used + VIEW_SECTION_GAP.len() + section.len() + pending > MAX_RESULT_BYTES {
			delta::forget(&resolve_path_source(&path, &call.workdir));
			section = not_returned(&path);
		}
		used += VIEW_SECTION_GAP.len() + section.len();
		sections.push(section);
	}
	for hint in &hints {
		crate::mcp::request_ctx::push_hint(hint);
	}
	let result = sections.join(VIEW_SECTION_GAP);
	if !any_read {
		bail!("{result}");
	}
	Ok(result)
}

// Execute batch_edit operations on a single file.
// `operations` is a typed `Vec<BatchEditOperation>` in the tool schema, so rmcp guarantees
// it arrives as a JSON array here; the operation-count limit is enforced in batch_edit_spec.
pub async fn execute_batch_edit(call: &McpToolCall) -> Result<String> {
	let operations_vec = match call.parameters.get("operations") {
		Some(Value::Array(ops)) => ops.clone(),
		_ => bail!("Missing or invalid 'operations' parameter for batch_edit - must be an array"),
	};

	text_editing::batch_edit_spec(call, &operations_vec).await
}

#[cfg(test)]
#[path = "core_tests.rs"]
mod core_tests;
