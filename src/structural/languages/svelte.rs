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

//! Svelte grammar: not an outline language itself — the svelte grammar only
//! wraps the `<script>` blocks whose code is the outline. This module finds
//! those blocks and hands their raw text (plus the row it starts at, so item
//! lines can be offset back to file coordinates) to the JavaScript or
//! TypeScript grammar, chosen by the script's `lang` attribute. The same
//! blocks join the code graph through `extract_embedded_sources`.

use super::javascript::JavaScript;
use super::typescript::TypeScript;
use super::{EmbeddedSource, Language, PatternGrammar, ScriptBlock};
use crate::structural::graph::registry::FileRegistry;
use tree_sitter::{Node, Parser};

/// The Svelte file as a graph language. It declares no symbols itself: its
/// `<script>` blocks are handed to the JavaScript or TypeScript grammar by
/// `extract_embedded_sources`.
pub(crate) struct Svelte {}

impl Language for Svelte {
	fn name(&self) -> &'static str {
		"svelte"
	}

	fn extensions(&self) -> &'static [&'static str] {
		&["svelte"]
	}

	fn get_ts_language(&self) -> tree_sitter::Language {
		tree_sitter_svelte_ng::LANGUAGE.into()
	}

	// A svelte pattern is JavaScript code; its scripts are searched with
	// their own grammar through `script_blocks`.
	fn pattern_grammar(&self) -> Option<PatternGrammar> {
		JavaScript {}.pattern_grammar().map(|grammar| PatternGrammar {
			name: self.name(),
			..grammar
		})
	}

	// Scripts are JavaScript or TypeScript; imports share one literal form.
	fn line_may_import(&self, line: &str, name: &str) -> bool {
		JavaScript {}.line_may_import(line, name)
	}

	// The export may share its line with the opening script tag.
	fn line_may_reexport(&self, line: &str, name: &str, path: &str) -> bool {
		JavaScript {}.line_may_reexport(line, name, path)
	}

	// A script may be TypeScript, the stricter of the two.
	fn line_may_inherit(&self, line: &str, name: &str) -> bool {
		TypeScript {}.line_may_inherit(line, name)
	}

	// Its scripts are what the graph reads.
	fn has_graph_symbols(&self) -> bool {
		true
	}

	fn comment_starts(&self) -> &'static [&'static str] {
		TypeScript {}.comment_starts()
	}

	fn declaration_keywords(&self) -> &'static [&'static str] {
		TypeScript {}.declaration_keywords()
	}

	fn callable_keywords(&self) -> &'static [&'static str] {
		TypeScript {}.callable_keywords()
	}

	fn get_outline_kinds(&self) -> Vec<&'static str> {
		// The outline of a Svelte file is its scripts' outline, built from
		// `script_sources`; the markup nodes declare nothing.
		Vec::new()
	}

	fn extract_embedded_sources(&self, root: Node, contents: &str) -> Vec<EmbeddedSource> {
		script_blocks(root, contents)
			.into_iter()
			.map(|(language, source, start_row, _)| EmbeddedSource {
				language,
				contents: source,
				start_line: start_row as u32,
			})
			.collect()
	}

	// Its scripts are what symbol navigation searches.
	fn script_blocks(&self, contents: &str) -> Option<Vec<ScriptBlock>> {
		Some(script_sources(contents))
	}

	// Svelte imports are JavaScript imports.
	fn resolve_import(&self, import_path: &str, source_file: &str, all_files: &FileRegistry) -> Option<String> {
		JavaScript {}.resolve_import(import_path, source_file, all_files)
	}
}

/// One `<script>` block: (language, script text, 0-based row and column the
/// text starts at).
pub(crate) fn script_sources(contents: &str) -> Vec<ScriptBlock> {
	let mut parser = Parser::new();
	if parser.set_language(&tree_sitter_svelte_ng::LANGUAGE.into()).is_err() {
		return Vec::new();
	}
	let Some(tree) = parser.parse(contents, None) else {
		return Vec::new();
	};
	script_blocks(tree.root_node(), contents)
}

/// Only a literal lang attribute selects TypeScript; the same text inside
/// JavaScript strings or other attributes is not a language declaration.
fn typescript_attribute(attribute: Node, contents: &str) -> bool {
	if attribute.kind() != "attribute" {
		return false;
	}
	let mut cursor = attribute.walk();
	let mut parts = attribute.named_children(&mut cursor);
	let mut text = || parts.next()?.utf8_text(contents.as_bytes()).ok();
	text() == Some("lang") && text().is_some_and(|value| matches!(value.trim_matches(['\'', '"']), "ts" | "typescript"))
}

/// The `<script>` blocks below `root`, language chosen by the `lang` attribute.
fn script_blocks(root: Node, contents: &str) -> Vec<ScriptBlock> {
	let mut sources = Vec::new();
	let mut stack = vec![root];
	while let Some(node) = stack.pop() {
		if node.kind() == "script_element" {
			let language = if node
				.named_children(&mut node.walk())
				.filter(|tag| tag.kind() == "start_tag")
				.any(|tag| {
					tag.named_children(&mut tag.walk())
						.any(|attr| typescript_attribute(attr, contents))
				}) {
				"typescript"
			} else {
				"javascript"
			};
			for child in node.children(&mut node.walk()) {
				if child.kind() == "raw_text" {
					if let Ok(source) = child.utf8_text(contents.as_bytes()) {
						let start = child.start_position();
						sources.push((language, source.to_string(), start.row, start.column));
					}
				}
			}
			continue;
		}
		let mut children: Vec<_> = node.children(&mut node.walk()).collect();
		children.reverse();
		stack.extend(children);
	}
	sources
}

#[cfg(test)]
#[path = "svelte_tests.rs"]
mod svelte_tests;
