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

// Directory operations module — file listing and content search using ignore + pure-Rust matching.

use super::super::McpToolCall;
use super::remote::{
	io_list_dir, io_read, io_read_to_string, remote_read_head, resolve_path_source, IoMetadata, PathSource,
};
use super::search::{self, Matcher, ViewFlags};
use anyhow::{bail, Result};
use ignore::{overrides::Override, overrides::OverrideBuilder, WalkBuilder};
use rayon::iter::Either;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

// Listing annotations are a pure function of file content; keying on (mtime, len)
// makes a repeat listing of an unchanged tree stat-only instead of re-reading every
// file. Same fingerprint editors use for external-change detection.
type AnnotationCache = HashMap<PathBuf, (SystemTime, u64, String)>;
static ANNOTATIONS: OnceLock<Mutex<AnnotationCache>> = OnceLock::new();
const ANNOTATION_CACHE_MAX: usize = 100_000;

// A file counts as binary when more than 1/10 of its first 512 bytes are NUL.
const BINARY_SAMPLE_BYTES: usize = 512;
const BINARY_NUL_DENSITY_DIVISOR: usize = 10;

fn annotation_cache() -> &'static Mutex<AnnotationCache> {
	ANNOTATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

// Annotation suffix for a listed file: "NL\t~Nt" or "(binary)". None = unreadable.
// Newline count over raw bytes — the listing annotation needs only the count,
// not decoded text.
fn bytecount_newlines(bytes: &[u8]) -> usize {
	bytes.iter().filter(|&&b| b == b'\n').count()
}

/// Read a listed file, at most the view cap: `None` when it holds more or cannot be
/// read. procfs and sysfs report 0 bytes for files that read out gigabytes
/// (`/proc/<pid>/pagemap`), so the reported size alone cannot bound a walk of `/`.
pub(super) fn read_capped(path: &Path) -> Option<Vec<u8>> {
	use std::io::Read;
	let limit = super::file_ops::MAX_VIEW_FILE_BYTES;
	let mut bytes = Vec::new();
	std::fs::File::open(path)
		.ok()?
		.take(limit + 1)
		.read_to_end(&mut bytes)
		.ok()?;
	(bytes.len() as u64 <= limit).then_some(bytes)
}

/// First bytes of a file, enough for `looks_binary`. `None` when it cannot be read.
fn read_binary_sample(path: &Path) -> Option<Vec<u8>> {
	use std::io::Read;
	let mut bytes = Vec::new();
	std::fs::File::open(path)
		.ok()?
		.take(BINARY_SAMPLE_BYTES as u64)
		.read_to_end(&mut bytes)
		.ok()?;
	Some(bytes)
}

/// NUL-density check on a leading sample.
fn looks_binary(bytes: &[u8]) -> bool {
	let sample = &bytes[..bytes.len().min(BINARY_SAMPLE_BYTES)];
	sample.iter().filter(|&&b| b == 0).count() > sample.len() / BINARY_NUL_DENSITY_DIVISOR
}
fn annotation_suffix(full_path: &Path, mtime: Option<SystemTime>, len: u64) -> Option<String> {
	if let Some(mt) = mtime {
		if let Some((c_mt, c_len, suffix)) = annotation_cache()
			.lock()
			.expect("annotation cache poisoned")
			.get(full_path)
		{
			if *c_mt == mt && *c_len == len {
				return Some(suffix.clone());
			}
		}
	}

	let bytes = read_capped(full_path)?;
	let suffix = if looks_binary(&bytes) {
		"(binary)".to_string()
	} else {
		// Count newlines on the raw bytes: identical to `lines().count()` for both
		// LF and CRLF, without the lossy UTF-8 copy of the whole file.
		let newlines = bytecount_newlines(&bytes);
		let line_count = if bytes.is_empty() {
			0
		} else if bytes[bytes.len() - 1] == b'\n' {
			newlines
		} else {
			newlines + 1
		};
		format!(
			"{}L\t~{}t",
			line_count,
			crate::utils::truncation::estimate_tokens(bytes.len())
		)
	};

	if let Some(mt) = mtime {
		let mut cache = annotation_cache().lock().expect("annotation cache poisoned");
		// ponytail: crude bound — clear and rebuild lazily instead of tracking LRU.
		if cache.len() >= ANNOTATION_CACHE_MAX {
			cache.clear();
		}
		cache.insert(full_path.to_path_buf(), (mt, len, suffix.clone()));
	}
	Some(suffix)
}
// `|` predates the rg-compatible matcher and remains a convenient way to pass
// several ordered -g-style globs through one MCP string. Do not split escaped
// pipes or pipes inside character classes, where `|` names a literal character.
const MAX_PATTERN_BYTES: usize = 4096;
const MAX_PATTERN_ALTERNATIVES: usize = 64;
const MAX_BRACE_NESTING: usize = 16;

fn split_pattern_alternatives(pattern: &str) -> Result<Vec<&str>, String> {
	if pattern.len() > MAX_PATTERN_BYTES {
		return Err(format!(
			"Invalid `pattern`: {} bytes exceeds the {MAX_PATTERN_BYTES}-byte limit. Narrow the glob or split the search into separate `view` calls.",
			pattern.len()
		));
	}
	if pattern.chars().any(char::is_control) {
		return Err(
			"Invalid `pattern`: control characters are not allowed. Pass one single-line glob string.".to_string(),
		);
	}

	let mut alternatives = Vec::new();
	let mut start = 0;
	let mut escaped = false;
	let mut in_class = false;

	for (index, ch) in pattern.char_indices() {
		if escaped {
			escaped = false;
			continue;
		}
		match ch {
			'\\' => escaped = true,
			'[' if !in_class => in_class = true,
			']' if in_class => in_class = false,
			'|' if !in_class => {
				let alternative = pattern[start..index].trim();
				if alternative.is_empty() {
					return Err(format!(
						"Invalid `pattern` glob {pattern:?}: every `|`-separated glob must be non-empty"
					));
				}
				if alternatives.len() >= MAX_PATTERN_ALTERNATIVES {
					return Err(format!(
						"Invalid `pattern`: more than {MAX_PATTERN_ALTERNATIVES} `|`-separated globs. Split the search into separate `view` calls."
					));
				}
				alternatives.push(alternative);
				start = index + ch.len_utf8();
			}
			_ => {}
		}
	}

	let alternative = pattern[start..].trim();
	if alternative.is_empty() {
		return Err(format!(
			"Invalid `pattern` glob {pattern:?}: every `|`-separated glob must be non-empty"
		));
	}
	if alternatives.len() >= MAX_PATTERN_ALTERNATIVES {
		return Err(format!(
			"Invalid `pattern`: more than {MAX_PATTERN_ALTERNATIVES} `|`-separated globs. Split the search into separate `view` calls."
		));
	}
	alternatives.push(alternative);

	for glob in &alternatives {
		if glob.starts_with('#') {
			return Err(format!(
				"Invalid `pattern` glob {glob:?}: a leading `#` is parsed as a comment. Use `\\#` to match a literal leading `#`."
			));
		}
		if *glob == "!" {
			return Err("Invalid `pattern` glob \"!\": an exclusion must include a glob after `!`.".to_string());
		}
	}
	Ok(alternatives)
}

fn validate_glob_structure(glob: &str) -> Result<(), String> {
	let mut branches_have_content: Vec<bool> = Vec::new();
	let mut escaped = false;
	let mut in_class = false;

	for ch in glob.chars() {
		if escaped {
			if let Some(has_content) = branches_have_content.last_mut() {
				*has_content = true;
			}
			escaped = false;
			continue;
		}
		if in_class {
			if ch == ']' {
				in_class = false;
			}
			continue;
		}

		match ch {
			'\\' => escaped = true,
			'[' => {
				in_class = true;
				if let Some(has_content) = branches_have_content.last_mut() {
					*has_content = true;
				}
			}
			'{' => {
				if branches_have_content.len() >= MAX_BRACE_NESTING {
					return Err(format!(
						"Invalid `pattern` glob {glob:?}: brace nesting exceeds the {MAX_BRACE_NESTING}-level limit"
					));
				}
				branches_have_content.push(false);
			}
			',' if !branches_have_content.is_empty() => {
				if let Some(has_content) = branches_have_content.last_mut() {
					if !*has_content {
						return Err(format!(
							"Invalid `pattern` glob {glob:?}: empty brace alternatives are not supported"
						));
					}
					*has_content = false;
				}
			}
			'}' if !branches_have_content.is_empty() => {
				if let Some(has_content) = branches_have_content.pop() {
					if !has_content {
						return Err(format!(
							"Invalid `pattern` glob {glob:?}: empty brace alternatives are not supported"
						));
					}
					if let Some(parent_has_content) = branches_have_content.last_mut() {
						*parent_has_content = true;
					}
				}
			}
			_ => {
				if let Some(has_content) = branches_have_content.last_mut() {
					*has_content = true;
				}
			}
		}
	}

	Ok(())
}

// Compile before traversal so malformed or adversarial patterns fail without walking a tree.
// Positive globs include, leading-! globs exclude, and later alternatives take precedence.
pub(super) fn build_pattern_matcher(pattern: &str) -> Result<Override, String> {
	let alternatives = split_pattern_alternatives(pattern)?;
	let mut builder = OverrideBuilder::new("");
	for glob in alternatives {
		validate_glob_structure(glob)?;
		builder
			.add(glob)
			.map_err(|e| format!("Invalid `pattern` glob {glob:?}: {e}"))?;
	}
	builder
		.build()
		.map_err(|e| format!("Invalid `pattern` glob {pattern:?}: {e}"))
}

pub(super) fn apply_pattern(files: &mut Vec<String>, matcher: &Override) {
	files.retain(|file| !matcher.matched(file, false).is_ignore());
}

// Build an ignore::WalkBuilder with the given options
pub(super) fn build_walker(directory: &str, max_depth: Option<usize>, include_hidden: bool) -> WalkBuilder {
	let mut builder = WalkBuilder::new(directory);
	builder
		.git_ignore(true)
		.git_global(true)
		.git_exclude(true)
		.require_git(false)
		.follow_links(false)
		.hidden(!include_hidden);
	if let Some(depth) = max_depth {
		builder.max_depth(Some(depth));
	}
	builder
}

const MISSING_PATH_SUGGESTIONS: usize = 3;
// Bounds the walk on a huge workdir: the hint is a convenience on an error path.
const MISSING_PATH_WALK_ENTRIES: usize = 20_000;

/// What exists near a missing local path: its deepest existing directory, and
/// entries with the same name elsewhere under the workdir. A wrong path costs a
/// round trip to list the tree; naming these lets the caller correct it at once.
/// Empty when nothing is known.
pub(super) async fn missing_path_hint(missing: PathBuf, workdir: PathBuf) -> String {
	tokio::task::spawn_blocking(move || {
		let relative = |path: &Path| match path.strip_prefix(&workdir) {
			Ok(inside) if inside.as_os_str().is_empty() => ".".to_string(),
			// Model-facing paths use `/` throughout; `display()` yields `\` on Windows.
			Ok(inside) => inside.display().to_string().replace('\\', "/"),
			Err(_) => path.display().to_string().replace('\\', "/"),
		};
		let mut known = Vec::new();
		if let Some(directory) = missing.ancestors().skip(1).find(|ancestor| ancestor.is_dir()) {
			known.push(format!("nearest existing directory: {}", relative(directory)));
		}
		if let Some(name) = missing.file_name() {
			let same_name: Vec<String> = build_walker(&workdir.to_string_lossy(), None, false)
				.build()
				.flatten()
				.take(MISSING_PATH_WALK_ENTRIES)
				.filter(|entry| entry.file_name() == name)
				.take(MISSING_PATH_SUGGESTIONS)
				.map(|entry| relative(entry.path()))
				.collect();
			if !same_name.is_empty() {
				known.push(format!("same name elsewhere: {}", same_name.join(", ")));
			}
		}
		if known.is_empty() {
			String::new()
		} else {
			format!("; {}", known.join("; "))
		}
	})
	.await
	.unwrap_or_default()
}

// Collect file paths from walker, relative to working_dir
pub(super) fn collect_file_paths(builder: &mut WalkBuilder, working_dir: &Path) -> Vec<String> {
	let walker = builder.build();
	let mut files: Vec<String> = Vec::new();
	for entry in walker.flatten() {
		let path = entry.path();
		// The walker already knows the entry type — `path.is_file()` would stat again.
		if !entry.file_type().is_some_and(|ft| ft.is_file()) {
			continue;
		}
		let mut rel = path
			.strip_prefix(working_dir)
			.unwrap_or(path)
			.to_string_lossy()
			.to_string();
		// Normalize Windows separators so listings and `/`-containing glob patterns
		// behave identically on all platforms ('\' is a legal filename char on Unix,
		// so only rewrite it where it is a separator).
		if cfg!(windows) {
			rel = rel.replace('\\', "/");
		}
		files.push(rel);
	}
	files.sort();
	files
}

// --- Remote directory listing (SFTP) ---

// Construct a child PathSource for a remote directory entry.
pub(super) fn remote_child(source: &PathSource, name: &str) -> PathSource {
	match source {
		PathSource::Remote {
			host,
			port,
			user,
			path,
			user_explicit,
			port_explicit,
		} => {
			let new_path = if path.ends_with('/') {
				format!("{path}{name}")
			} else {
				format!("{path}/{name}")
			};
			PathSource::Remote {
				host: host.clone(),
				port: *port,
				user: user.clone(),
				path: new_path,
				user_explicit: *user_explicit,
				port_explicit: *port_explicit,
			}
		}
		_ => unreachable!("remote_child called on non-remote source"),
	}
}

// Remote listings without an explicit max_depth stop at the root entries: a
// full walk of e.g. a home directory (target/, node_modules/ under every
// checkout) is the wrong default for `ls`-style use.
const REMOTE_DEFAULT_MAX_DEPTH: usize = 1;

// In-flight SFTP requests per walk level / content search. One channel
// multiplexes them by request id and OpenSSH's sftp-server handles this many
// outstanding without stalling; each read_dir is 3+ round trips, so serial
// walks of a thousand directories took minutes.
const REMOTE_CONCURRENCY: usize = 32;

// Drive futures with at most REMOTE_CONCURRENCY in flight. Results come back
// in completion order; callers sort.
pub(super) async fn join_bounded<F, T>(futures: Vec<F>) -> Result<Vec<T>>
where
	F: std::future::Future<Output = T> + Send + 'static,
	T: Send + 'static,
{
	let mut set = tokio::task::JoinSet::new();
	let mut pending = futures.into_iter();
	for f in pending.by_ref().take(REMOTE_CONCURRENCY) {
		set.spawn(f);
	}
	let mut out = Vec::new();
	while let Some(joined) = set.join_next().await {
		out.push(joined.map_err(|e| anyhow::anyhow!("remote task failed: {e}"))?);
		if let Some(f) = pending.next() {
			set.spawn(f);
		}
	}
	Ok(out)
}

fn parse_gitignore(root: &str, text: &str) -> Option<ignore::gitignore::Gitignore> {
	let mut builder = ignore::gitignore::GitignoreBuilder::new(root);
	for line in text.lines() {
		let _ = builder.add_line(None, line);
	}
	builder.build().ok()
}

// A directory queued for listing during a remote walk.
struct RemoteDir {
	source: PathSource,
	rel: String,
	depth: usize,
	// .gitignore of this directory and its ancestors, each rooted at its own
	// directory so `matched` sees paths relative to it.
	ignores: Vec<Arc<ignore::gitignore::Gitignore>>,
}

// Walk a remote tree breadth-first: every directory of a level is listed
// concurrently, then the .gitignore files that level revealed are fetched
// concurrently, so wall time scales with depth rather than directory count.
// Only the metadata read_dir already returns is used — nothing per file.
// Each directory's .gitignore prunes its subtree before it is descended, so
// target/ and node_modules/ under nested checkouts are skipped like rg does.
pub(super) async fn collect_remote_files(
	root: &PathSource,
	max_depth: Option<usize>,
	include_hidden: bool,
) -> Result<Vec<(String, IoMetadata)>> {
	let mut files = Vec::new();
	let mut level = vec![RemoteDir {
		source: root.clone(),
		rel: String::new(),
		depth: 0,
		ignores: Vec::new(),
	}];

	while !level.is_empty() {
		let listings: Vec<_> = level
			.drain(..)
			.map(|dir| async move {
				let entries = io_list_dir(&dir.source).await;
				(dir, entries)
			})
			.collect();
		let mut listed: Vec<(RemoteDir, Vec<(String, IoMetadata)>)> = join_bounded(listings)
			.await?
			.into_iter()
			.map(|(dir, entries)| entries.map(|e| (dir, e)))
			.collect::<Result<_>>()?;

		let ignore_reads: Vec<_> = listed
			.iter()
			.enumerate()
			.filter(|(_, (_, entries))| entries.iter().any(|(name, meta)| name == ".gitignore" && meta.is_file))
			.map(|(i, (dir, _))| {
				let gitignore = remote_child(&dir.source, ".gitignore");
				let rel = dir.rel.clone();
				async move { (i, rel, io_read_to_string(&gitignore).await) }
			})
			.collect();
		for (i, rel, text) in join_bounded(ignore_reads).await? {
			if let Some(gi) = text.ok().and_then(|t| parse_gitignore(&rel, &t)) {
				listed[i].0.ignores.push(Arc::new(gi));
			}
		}

		for (dir, entries) in listed {
			for (name, meta) in entries {
				if !include_hidden && name.starts_with('.') {
					continue;
				}
				let rel_path = if dir.rel.is_empty() {
					name.clone()
				} else {
					format!("{}/{name}", dir.rel)
				};
				if dir
					.ignores
					.iter()
					.any(|gi| gi.matched(&rel_path, meta.is_dir).is_ignore())
				{
					continue;
				}
				if meta.is_dir {
					if max_depth.is_some_and(|d| dir.depth >= d) {
						continue;
					}
					level.push(RemoteDir {
						source: remote_child(&dir.source, &name),
						rel: rel_path,
						depth: dir.depth + 1,
						ignores: dir.ignores.clone(),
					});
				} else {
					files.push((rel_path, meta));
				}
			}
		}
	}

	files.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(files)
}

// Render content-search hits for one file under its path, or None when it is
// binary or has nothing to report.
fn render_content_matches(
	rel_path: &str,
	bytes: &[u8],
	matcher: &Matcher,
	context_lines: usize,
	flags: ViewFlags,
) -> Option<String> {
	if looks_binary(bytes) {
		return None;
	}

	// Lossy UTF-8 conversion lets us search Latin-1, mixed encodings,
	// and BOM-prefixed UTF-8 files without panicking. Invalid byte
	// sequences become U+FFFD; line structure is preserved.
	let file_content = String::from_utf8_lossy(bytes);
	let body = search::render_file_matches_with_breadcrumbs(rel_path, &file_content, matcher, context_lines, flags)?;
	Some(flags.output.label(rel_path, &body))
}

/// Size in bytes and modification time (UTC, to the minute) for a long listing row.
pub(super) fn long_suffix(size: u64, modified: Option<SystemTime>) -> String {
	match modified {
		Some(time) => format!(
			"{size}\t{}",
			chrono::DateTime::<chrono::Utc>::from(time).format("%Y-%m-%dT%H:%MZ")
		),
		None => format!("{size}\t-"),
	}
}

// An empty content-search body is indistinguishable from "no matches". Oversized
// files are not read (loading them is an OOM hazard), so any that might have held
// a match are named: the caller can see the scan is incomplete and what it missed.
fn with_oversized_skip_notice(body: String, skipped: &[String]) -> String {
	if skipped.is_empty() {
		return body;
	}
	let noun = if skipped.len() == 1 { "file" } else { "files" };
	let cap_mb = super::file_ops::MAX_VIEW_FILE_BYTES / (1024 * 1024);
	let notice = format!(
		"Search incomplete: {} {noun} over the {cap_mb}MB size cap not searched:\n{}",
		skipped.len(),
		skipped.join("\n")
	);
	if body.is_empty() {
		notice
	} else {
		format!("{body}\n\n{notice}")
	}
}

// Annotation suffix for a remote file, from metadata ONLY — downloading each
// file for line/token counts made listing a large tree take minutes.
fn annotation_suffix_remote(meta: &IoMetadata) -> String {
	if meta.size > super::file_ops::MAX_VIEW_FILE_BYTES {
		format!("(large: {}MB)", meta.size / (1024 * 1024))
	} else if meta.size >= 1024 {
		format!("{}KB", meta.size / 1024)
	} else {
		format!("{}B", meta.size)
	}
}

// List a remote directory — file listing or content search via SFTP.
// Honors .gitignore at every level of the walk; hidden files are controlled
// by `include_hidden` like the local path.
async fn list_directory_remote(
	source: &PathSource,
	pattern: Option<String>,
	content_matcher: Option<Matcher>,
	max_depth: Option<usize>,
	include_hidden: bool,
	context_lines: usize,
	flags: ViewFlags,
) -> Result<String> {
	let pattern_matcher = pattern
		.as_deref()
		.map(build_pattern_matcher)
		.transpose()
		.map_err(|e| anyhow::anyhow!(e))?;

	let mut files = collect_remote_files(source, max_depth, include_hidden).await?;

	if let Some(ref matcher) = pattern_matcher {
		let mut names: Vec<String> = files.iter().map(|(name, _)| name.clone()).collect();
		apply_pattern(&mut names, matcher);
		if names.is_empty() {
			let name_pattern = pattern.as_deref().unwrap_or_default();
			return Ok(format!("No files matched pattern \"{name_pattern}\"."));
		}
		let keep: std::collections::HashSet<String> = names.into_iter().collect();
		files.retain(|(n, _)| keep.contains(n));
	}

	if let Some(matcher) = content_matcher {
		let matcher = Arc::new(matcher);
		// Read and match concurrently; each task returns only its rendered
		// hits, so memory is bounded by matches, not tree size. Index keeps
		// the sorted file order in the output. Files over the view cap are
		// not downloaded — same OOM bound as the local scan. Only a sample of
		// each is read, to leave out binaries a search would skip anyway.
		let oversized: Vec<_> = files
			.iter()
			.filter(|(_, meta)| meta.size > super::file_ops::MAX_VIEW_FILE_BYTES)
			.map(|(rel_path, _)| {
				let file_source = remote_child(source, rel_path);
				let rel_path = rel_path.clone();
				async move {
					let binary = remote_read_head(&file_source, BINARY_SAMPLE_BYTES as u64)
						.await
						.is_ok_and(|sample| looks_binary(&sample));
					(!binary).then_some(rel_path)
				}
			})
			.collect();
		let skipped: Vec<String> = join_bounded(oversized).await?.into_iter().flatten().collect();
		let reads: Vec<_> = files
			.iter()
			.enumerate()
			.filter(|(_, (_, meta))| meta.size <= super::file_ops::MAX_VIEW_FILE_BYTES)
			.map(|(i, (rel_path, _))| {
				let file_source = remote_child(source, rel_path);
				let rel_path = rel_path.clone();
				let matcher = matcher.clone();
				async move {
					let hit = match io_read(&file_source).await {
						Ok(bytes) => render_content_matches(&rel_path, &bytes, &matcher, context_lines, flags),
						Err(_) => None,
					};
					(i, hit)
				}
			})
			.collect();
		let mut hits: Vec<(usize, String)> = join_bounded(reads)
			.await?
			.into_iter()
			.filter_map(|(i, hit)| hit.map(|h| (i, h)))
			.collect();
		hits.sort_by_key(|(i, _)| *i);

		let hits: Vec<String> = hits.into_iter().map(|(_, h)| h).collect();
		Ok(with_oversized_skip_notice(
			hits.join(flags.output.separator()),
			&skipped,
		))
	} else {
		let mut lines: Vec<String> = Vec::new();
		for (rel_path, meta) in &files {
			let mut line = format!("{}\t{}", rel_path, annotation_suffix_remote(meta));
			if flags.long {
				line.push('\t');
				line.push_str(&long_suffix(meta.size, meta.modified));
			}
			lines.push(line);
		}
		Ok(lines.join("\n"))
	}
}

// Execute list_directory — file listing or content search
pub async fn list_directory(call: &McpToolCall, directory: &str) -> Result<String> {
	let pattern = call
		.parameters
		.get("pattern")
		.and_then(|v| v.as_str())
		.map(|s| s.to_string());
	let content = call
		.parameters
		.get("content")
		.and_then(|v| v.as_str())
		.map(|s| s.to_string());
	let max_depth = call
		.parameters
		.get("max_depth")
		.and_then(|v| v.as_u64())
		.map(|n| n as usize);
	let include_hidden = call
		.parameters
		.get("include_hidden")
		.and_then(|v| v.as_bool())
		.unwrap_or(false);
	let context_lines = call.parameters.get("context").and_then(|v| v.as_i64()).unwrap_or(0) as usize;
	let has_content = content.as_ref().is_some_and(|c| !c.trim().is_empty());
	let flags = ViewFlags::parse(call.parameters.get("flags").and_then(|v| v.as_str()), has_content)?;
	// Compile the matcher up front so an invalid regex fails before any tree is walked.
	let content_matcher = match content {
		Some(content_pattern) if has_content => {
			let regex_flag = call.parameters.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);
			Some(Matcher::new(&content_pattern, regex_flag, flags.ignore_case)?)
		}
		_ => None,
	};

	let working_dir = call.workdir.clone();

	// Remote paths (ssh://, sftp://) dispatch to the SFTP listing path.
	let source = resolve_path_source(directory, &working_dir);
	if source.is_remote() {
		// A bare listing stops at the root; pattern/content searches walk the
		// whole tree like rg, since a depth cap would silently drop matches.
		let is_search = pattern.is_some() || has_content;
		let max_depth = if is_search {
			max_depth
		} else {
			max_depth.or(Some(REMOTE_DEFAULT_MAX_DEPTH))
		};
		return list_directory_remote(
			&source,
			pattern,
			content_matcher,
			max_depth,
			include_hidden,
			context_lines,
			flags,
		)
		.await;
	}

	let abs_dir = if Path::new(directory).is_absolute() {
		std::path::PathBuf::from(directory)
	} else {
		working_dir.join(directory)
	};
	let abs_dir_str = abs_dir.to_string_lossy().to_string();

	if let Some(matcher) = content_matcher {
		let output = tokio::task::spawn_blocking(move || -> Result<String, String> {
			let pattern_matcher = pattern.as_deref().map(build_pattern_matcher).transpose()?;
			let mut builder = build_walker(&abs_dir_str, max_depth, include_hidden);
			let mut files = collect_file_paths(&mut builder, &working_dir);

			// The `pattern` glob narrows content search the same way it narrows listing —
			// silently ignoring it here would search files the caller explicitly excluded.
			if let Some(ref matcher) = pattern_matcher {
				apply_pattern(&mut files, matcher);
				if files.is_empty() {
					let name_pattern = pattern.as_deref().unwrap_or_default();
					return Ok(format!("No files matched pattern \"{name_pattern}\"."));
				}
			}

			// Parallel per-file scan. Each thread reads + searches independently;
			// results carry the original index so the final output preserves
			// the deterministic alphabetic order of `files`.
			let (mut indexed, mut skipped): (Vec<(usize, String)>, Vec<String>) = files
				.par_iter()
				.enumerate()
				.filter_map(|(i, rel_path)| {
					let full_path = working_dir.join(rel_path);

					// Files over the view cap are not loaded — a multi-GB artifact
					// (twice, with the lossy copy) is an OOM hazard. Text-looking ones are
					// reported so the result cannot look like a clean miss; binaries would
					// be skipped below anyway.
					let meta = std::fs::metadata(&full_path).ok()?;
					if meta.len() > super::file_ops::MAX_VIEW_FILE_BYTES {
						let binary = read_binary_sample(&full_path).is_some_and(|sample| looks_binary(&sample));
						return (!binary).then(|| Either::Right(rel_path.clone()));
					}

					let bytes = read_capped(&full_path)?;
					render_content_matches(rel_path, &bytes, &matcher, context_lines, flags)
						.map(|hit| Either::Left((i, hit)))
				})
				.partition_map(|outcome| outcome);

			indexed.sort_by_key(|(i, _)| *i);
			skipped.sort();
			let file_results: Vec<String> = indexed.into_iter().map(|(_, s)| s).collect();
			Ok(with_oversized_skip_notice(
				file_results.join(flags.output.separator()),
				&skipped,
			))
		})
		.await;

		match output {
			Ok(Ok(s)) => Ok(s),
			Ok(Err(e)) => bail!("{}", e),
			Err(join_err) => bail!("Failed to execute content search: {}", join_err),
		}
	} else {
		// File listing mode — annotate each file with line count + estimated tokens.
		let output = tokio::task::spawn_blocking(move || -> Result<String, String> {
			let pattern_matcher = pattern.as_deref().map(build_pattern_matcher).transpose()?;
			let mut builder = build_walker(&abs_dir_str, max_depth, include_hidden);
			let mut files = collect_file_paths(&mut builder, &working_dir);

			// Apply glob pattern filter if provided — an unparseable pattern is a caller
			// error, not a reason to silently return the unfiltered listing.
			if let Some(ref matcher) = pattern_matcher {
				apply_pattern(&mut files, matcher);
				if files.is_empty() {
					let name_pattern = pattern.as_deref().unwrap_or_default();
					return Ok(format!("No files matched pattern \"{name_pattern}\"."));
				}
			}

			// Parallel annotation (cached by mtime+len — see annotation_suffix).
			// Order is preserved via the carried index so output stays alphabetic.
			let mut indexed: Vec<(usize, String)> = files
				.par_iter()
				.enumerate()
				.map(|(i, rel_path)| {
					let full_path = working_dir.join(rel_path);
					let Ok(meta) = std::fs::metadata(&full_path) else {
						return (i, rel_path.clone());
					};
					// Annotate oversized files from metadata alone — reading a huge
					// artifact just to count its lines wastes I/O and memory.
					let mut line = if meta.len() > super::file_ops::MAX_VIEW_FILE_BYTES {
						format!("{}\t(large: {}MB)", rel_path, meta.len() / (1024 * 1024))
					} else {
						match annotation_suffix(&full_path, meta.modified().ok(), meta.len()) {
							Some(suffix) => format!("{}\t{}", rel_path, suffix),
							None => rel_path.clone(),
						}
					};
					if flags.long {
						line.push('\t');
						line.push_str(&long_suffix(meta.len(), meta.modified().ok()));
					}
					(i, line)
				})
				.collect();

			indexed.sort_by_key(|(i, _)| *i);
			let lines: Vec<String> = indexed.into_iter().map(|(_, s)| s).collect();
			Ok(lines.join("\n"))
		})
		.await;

		match output {
			Ok(Ok(s)) => Ok(s),
			Ok(Err(e)) => bail!("{}", e),
			Err(join_err) => bail!("Failed to execute directory listing: {}", join_err),
		}
	}
}

#[cfg(test)]
#[path = "directory_tests.rs"]
mod directory_tests;
