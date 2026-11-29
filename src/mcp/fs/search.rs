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

// Pure-Rust line-based content search with optional regex and context support.

use crate::utils::line_hash::{format_line, is_saved_tool_output, LINE_ID_SEPARATOR};
use anyhow::{anyhow, bail, Result};
use regex::{Regex, RegexBuilder};

/// What a content search reports for each file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchOutput {
	/// Matching lines with their line ids.
	#[default]
	Lines,
	/// Number of matching lines (`c`).
	Count,
	/// The file path alone (`l`).
	FilesOnly,
	/// The matched text of each match, without the rest of its line (`o`).
	OnlyMatching,
}

impl SearchOutput {
	/// Count and files-only results are one row per file; the others are a block of lines.
	pub fn is_compact(self) -> bool {
		matches!(self, SearchOutput::Count | SearchOutput::FilesOnly)
	}

	/// Put one file's result under its path: a header above a block, or a single row.
	pub fn label(self, path: &str, body: &str) -> String {
		match self {
			SearchOutput::Count => format!("{path}\t{body}"),
			SearchOutput::FilesOnly => path.to_string(),
			SearchOutput::Lines | SearchOutput::OnlyMatching => format!("{path}:\n{body}"),
		}
	}

	/// Text between the results of two files.
	pub fn separator(self) -> &'static str {
		if self.is_compact() {
			"\n"
		} else {
			"\n\n"
		}
	}
}

/// The `flags` letters of a `view` call. They follow `grep` and `ls`, which callers
/// already know, so one short parameter covers what would be four booleans.
#[derive(Clone, Copy, Debug, Default)]
pub struct ViewFlags {
	/// Listing only: add size and modification time to each row (`l` without `content`).
	pub long: bool,
	pub output: SearchOutput,
	/// Report the lines that do not match (`v`).
	pub invert: bool,
	/// Match letters regardless of case (`i`).
	pub ignore_case: bool,
	/// Structural outline (`s`): signature/declaration lines with bodies elided.
	pub structure: bool,
	/// Symbol references instead of definitions; set by the `symbol` tool, never parsed from `view` flags.
	pub references: bool,
}

impl ViewFlags {
	/// Parse the letters. `l` means files-only for a search and a long row for a listing,
	/// as it does for `grep` and `ls`. A leading `-` is accepted because callers type it.
	/// `s` is exclusive: it cannot be combined with the other letters or with `content`.
	pub fn parse(flags: Option<&str>, has_content: bool) -> Result<Self> {
		let mut parsed = ViewFlags::default();
		for flag in flags.unwrap_or_default().chars() {
			let output = match flag {
				'-' => continue,
				'v' => {
					parsed.invert = true;
					continue;
				}
				'i' => {
					parsed.ignore_case = true;
					continue;
				}
				// Every result line already carries its number, so grep's `n` has nothing
				// to add; rejecting it would cost the caller a turn for no change in output.
				'n' => continue,
				's' => {
					parsed.structure = true;
					continue;
				}
				'r' => {
					bail!("View flag r does not exist on `view`: symbol references are the `symbol` tool with relation \"references\" — drop `r`.");
				}
				'l' if !has_content => {
					parsed.long = true;
					continue;
				}
				'l' => SearchOutput::FilesOnly,
				'c' => SearchOutput::Count,
				'o' => SearchOutput::OnlyMatching,
				other => bail!("Unknown view flag {other:?}: the flags are c, i, l, o, s and v."),
			};
			if parsed.output != SearchOutput::Lines && parsed.output != output {
				bail!("View flags l, c and o are alternatives: pass one of them.");
			}
			parsed.output = output;
		}
		if parsed.structure
			&& (parsed.long || parsed.invert || parsed.ignore_case || parsed.output != SearchOutput::Lines)
		{
			bail!("View flag s cannot be combined with l, c, i, o or v: an outline is its own output — drop the other letters.");
		}
		if parsed.structure && has_content {
			bail!("View flag s cannot be combined with `content`: drop `content` to get the outline.");
		}
		if !has_content && (parsed.invert || parsed.ignore_case || parsed.output != SearchOutput::Lines) {
			bail!("View flags c, i, o and v apply to a `content` search; without `content` only l (size and modification time) applies.");
		}
		if parsed.invert && parsed.output == SearchOutput::OnlyMatching {
			bail!("View flags o and v cannot be combined: a non-matching line has no matched text.");
		}
		Ok(parsed)
	}
}

/// A contiguous block of matched/context lines.
pub struct MatchBlock {
	/// 1-indexed line numbers in this block.
	pub line_numbers: Vec<usize>,
}

/// Pattern matcher: literal substring or compiled regex.
/// Compile once outside hot loops; cheap to share via reference.
pub enum Matcher {
	Literal(String),
	/// A literal matched regardless of case: the escaped text compiled as a regex.
	LiteralIgnoreCase(Regex),
	Regex(Regex),
}

impl Matcher {
	/// Build a matcher. `regex=false` → literal substring match, `regex=true` → compile
	/// as regex. `ignore_case` (the `i` flag) applies to both; a regex can also ask for
	/// it itself with a `(?i)` prefix.
	pub fn new(pattern: &str, regex: bool, ignore_case: bool) -> Result<Self> {
		if regex {
			RegexBuilder::new(pattern)
				.case_insensitive(ignore_case)
				.build()
				.map(Matcher::Regex)
				.map_err(|e| anyhow!("Invalid regex pattern: {}", e))
		} else if ignore_case && !pattern.is_empty() {
			RegexBuilder::new(&regex::escape(pattern))
				.case_insensitive(true)
				.build()
				.map(Matcher::LiteralIgnoreCase)
				.map_err(|e| anyhow!("Cannot search for this text ignoring case: {}", e))
		} else {
			Ok(Matcher::Literal(pattern.to_string()))
		}
	}

	#[inline]
	fn is_match(&self, line: &str) -> bool {
		match self {
			Matcher::Literal(s) => line.contains(s.as_str()),
			Matcher::LiteralIgnoreCase(re) | Matcher::Regex(re) => re.is_match(line),
		}
	}

	/// Every non-empty match in `line`, in order.
	fn matches_in<'a>(&self, line: &'a str) -> Vec<&'a str> {
		match self {
			Matcher::Literal(s) => line.matches(s.as_str()).collect(),
			Matcher::LiteralIgnoreCase(re) | Matcher::Regex(re) => re
				.find_iter(line)
				.map(|found| found.as_str())
				.filter(|text| !text.is_empty())
				.collect(),
		}
	}

	/// Whole-buffer prefilter: if the pattern cannot match anywhere in the file,
	/// no line can match either. Lets callers skip splitting non-matching files
	/// into lines, which dominates a tree-wide search. Regex is exempt: `^`/`$`
	/// anchor to the buffer, not to lines, so a whole-buffer test would reject
	/// files whose individual lines do match. An escaped literal has no anchors,
	/// so the case-insensitive literal keeps the prefilter.
	#[inline]
	fn matches_anywhere(&self, content: &str) -> bool {
		match self {
			Matcher::Literal(s) => content.contains(s.as_str()),
			Matcher::LiteralIgnoreCase(re) => re.is_match(content),
			Matcher::Regex(_) => true,
		}
	}

	pub fn is_empty_pattern(&self) -> bool {
		match self {
			Matcher::Literal(s) => s.is_empty(),
			Matcher::LiteralIgnoreCase(_) | Matcher::Regex(_) => false,
		}
	}
}

/// Search `content` line-by-line using `matcher`, returning contiguous blocks of
/// matching line numbers (expanded by `context_lines` before/after each match).
/// `invert` selects the lines that do not match instead.
pub fn search_lines(content: &str, matcher: &Matcher, context_lines: usize, invert: bool) -> Vec<MatchBlock> {
	// The whole-buffer prefilter proves no line matches, which under `invert` means every line is selected.
	if matcher.is_empty_pattern() || (!invert && !matcher.matches_anywhere(content)) {
		return Vec::new();
	}

	let lines: Vec<&str> = content.lines().collect();
	let total = lines.len();
	if total == 0 {
		return Vec::new();
	}

	let match_indices: Vec<usize> = lines
		.iter()
		.enumerate()
		.filter(|(_, line)| matcher.is_match(line) != invert)
		.map(|(i, _)| i)
		.collect();

	if match_indices.is_empty() {
		return Vec::new();
	}

	let mut ranges: Vec<(usize, usize)> = Vec::new();
	for &idx in &match_indices {
		let start = idx.saturating_sub(context_lines);
		let end = (idx + context_lines).min(total - 1);
		if let Some(last) = ranges.last_mut() {
			if start <= last.1 + 1 {
				last.1 = last.1.max(end);
				continue;
			}
		}
		ranges.push((start, end));
	}

	ranges
		.into_iter()
		.map(|(start, end)| MatchBlock {
			line_numbers: (start..=end).map(|i| i + 1).collect(),
		})
		.collect()
}

/// A matching line as the search prints it: with its id, or as stored when the file
/// already carries ids of its own.
fn matched_line(lines: &[&str], line_1idx: usize, with_ids: bool) -> String {
	let line = lines[line_1idx - 1];
	if with_ids {
		format_line(line_1idx, line)
	} else {
		line.to_string()
	}
}

/// One file's search result in the shape `flags` asks for, without its path, or `None`
/// when the file has nothing to report. Files-only output has an empty body: the path
/// is the whole result. `with_ids` is off for saved tool output, whose lines print as stored.
pub fn render_file_matches(
	content: &str,
	matcher: &Matcher,
	context_lines: usize,
	flags: ViewFlags,
	with_ids: bool,
) -> Option<String> {
	if matcher.is_empty_pattern() {
		return None;
	}
	match flags.output {
		SearchOutput::Lines => {
			let blocks = search_lines(content, matcher, context_lines, flags.invert);
			if blocks.is_empty() {
				return None;
			}
			// Blocks follow each other directly: every line carries its number, so a jump
			// in numbering already marks a gap, and a separator line would cost 2 tokens per gap.
			let lines: Vec<&str> = content.lines().collect();
			let rendered: Vec<String> = blocks
				.iter()
				.flat_map(|block| &block.line_numbers)
				.map(|&n| matched_line(&lines, n, with_ids))
				.collect();
			Some(rendered.join("\n"))
		}
		SearchOutput::Count | SearchOutput::FilesOnly => {
			if !flags.invert && !matcher.matches_anywhere(content) {
				return None;
			}
			let count = content
				.lines()
				.filter(|line| matcher.is_match(line) != flags.invert)
				.count();
			match (count, flags.output) {
				(0, _) => None,
				(_, SearchOutput::Count) => Some(count.to_string()),
				_ => Some(String::new()),
			}
		}
		SearchOutput::OnlyMatching => {
			if !matcher.matches_anywhere(content) {
				return None;
			}
			// The matched text is not the whole line, so it carries the line number alone:
			// a line id here would vouch for content the caller never saw.
			let rendered: Vec<String> = content
				.lines()
				.enumerate()
				.flat_map(|(i, line)| {
					matcher
						.matches_in(line)
						.into_iter()
						.map(move |text| format!("{}{LINE_ID_SEPARATOR}{}", i + 1, text))
				})
				.collect();
			(!rendered.is_empty()).then(|| rendered.join("\n"))
		}
	}
}

/// [`render_file_matches`] with enclosing-symbol breadcrumbs: in plain Lines
/// mode (no `c`/`l`/`o`/`v`) on a file with a grammar, each match group is
/// preceded by its enclosing symbol (e.g. `[impl Store › fn flush]`) once per
/// symbol change. Every other shape — compact modes, inverted searches,
/// grammar-less files — renders exactly as the plain search does.
/// `path_label` only picks the language.
pub fn render_file_matches_with_breadcrumbs(
	path_label: &str,
	content: &str,
	matcher: &Matcher,
	context_lines: usize,
	flags: ViewFlags,
) -> Option<String> {
	let with_ids = !is_saved_tool_output(path_label);
	if flags.output != SearchOutput::Lines || flags.invert || !crate::structural::is_supported(path_label) {
		return render_file_matches(content, matcher, context_lines, flags, with_ids);
	}
	let blocks = search_lines(content, matcher, context_lines, false);
	if blocks.is_empty() {
		return None;
	}
	let lines: Vec<&str> = content.lines().collect();
	// Breadcrumbs are decoration: a file that cannot be parsed renders without
	// them rather than failing the search.
	let breadcrumbs = crate::structural::symbols::line_breadcrumbs(path_label, content);
	let mut rendered: Vec<String> = Vec::new();
	let mut last_group: Option<&str> = None;
	for block in &blocks {
		if let Some(per_line) = &breadcrumbs {
			// The group's symbol is that of its first matching line, not of a
			// context line the block pulled in.
			let group = block
				.line_numbers
				.iter()
				.find(|&&n| matcher.is_match(lines[n - 1]))
				.and_then(|&n| per_line.get(n - 1).and_then(|b| b.as_deref()));
			if let Some(breadcrumb) = group {
				if last_group != Some(breadcrumb) {
					rendered.push(format!("[{breadcrumb}]"));
				}
			}
			last_group = group;
		}
		for &n in &block.line_numbers {
			rendered.push(matched_line(&lines, n, with_ids));
		}
	}
	Some(rendered.join("\n"))
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod search_tests;
