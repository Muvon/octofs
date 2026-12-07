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

//! Symbol navigation: definitions and references of a name, plus the
//! enclosing-symbol breadcrumbs content searches show. Pure content-in API
//! like `outline` — the path label only picks the language, nothing here
//! touches the filesystem or network.

use std::borrow::Cow;
use std::collections::HashSet;
use tree_sitter::{Node, Parser};

use crate::structural::languages::{self, Language, ScriptBlock};
use crate::structural::signature_extractor;
use crate::structural::{language_for_extension, path_extension, unsupported_message};

/// One definition or reference hit. Lines are 1-based; `column` is the 0-based
/// byte column where the defining/used identifier starts.
#[derive(Debug)]
pub struct SymbolHit {
	/// First line of the definition, or the line of the reference.
	pub line: usize,
	/// Lines the definition spans; 1 for references.
	pub line_count: usize,
	pub column: usize,
	/// References only: the hit is the defining identifier itself.
	pub is_definition: bool,
	/// Enclosing named containers, outermost first (e.g. "impl Store › fn flush").
	/// None at file top level.
	pub breadcrumb: Option<String>,
}

/// Separates the owner from the name in an `Owner::name` spec.
const OWNER_SEPARATOR: &str = "::";

/// Name filter for symbol queries. `*` in the name is a wildcard
/// (e.g. `handle_*`, `*Config`); anything else matches exactly. A spec written
/// `Owner::name` also names the type or module that declares the symbol: the
/// text after the last `::` is the name, the segment before it the owner.
#[derive(Clone)]
pub struct NameMatcher {
	owner: Option<String>,
	name_spec: String,
	wildcard: Option<regex::Regex>,
}

impl NameMatcher {
	pub fn new(spec: &str) -> Result<Self, String> {
		let (owner, name_spec) = match spec.rsplit_once(OWNER_SEPARATOR) {
			Some((qualifier, name_spec)) => {
				// Only the innermost owner is compared: declarations carry the
				// simple name of their owner, not its full path.
				let owner = qualifier
					.rsplit_once(OWNER_SEPARATOR)
					.map_or(qualifier, |(_, innermost)| innermost);
				if owner.is_empty() || name_spec.is_empty() {
					return Err(format!(
						"Invalid symbol {spec:?}: write an owner-qualified name as `Owner::name` (e.g. \"Store::flush\"), both parts non-empty."
					));
				}
				(Some(owner.to_string()), name_spec)
			}
			None => (None, spec),
		};
		let wildcard = if name_spec.contains('*') {
			let re = format!(
				"^{}$",
				name_spec.split('*').map(regex::escape).collect::<Vec<_>>().join(".*")
			);
			Some(regex::Regex::new(&re).map_err(|e| format!("Invalid symbol wildcard {spec:?}: {e}"))?)
		} else {
			None
		};
		Ok(NameMatcher {
			owner,
			name_spec: name_spec.to_string(),
			wildcard,
		})
	}

	/// Whether `name` satisfies the name part of the spec; the owner is checked
	/// separately, against the declaration (see [`NameMatcher::owner`]).
	pub fn matches(&self, name: &str) -> bool {
		match &self.wildcard {
			Some(re) => re.is_match(name),
			None => self.name_spec == name,
		}
	}

	/// The owner of an `Owner::name` spec; `None` for a bare name.
	pub fn owner(&self) -> Option<&str> {
		self.owner.as_deref()
	}

	/// The name part of the spec as written, without the owner.
	pub fn name_spec(&self) -> &str {
		&self.name_spec
	}

	/// Whether the name part contains a wildcard. Wildcard definitions are always
	/// previewed; an exact name may return the complete definition.
	pub fn is_wildcard(&self) -> bool {
		self.wildcard.is_some()
	}
}

/// Find symbol definitions by name: every node of a definition kind whose
/// declared name satisfies `matcher`. The error is the outline's unsupported
/// message — a single file with no grammar is a caller error.
pub fn find_definitions(path_label: &str, contents: &str, matcher: &NameMatcher) -> Result<Vec<SymbolHit>, String> {
	symbol_hits_by_language(language(path_label)?, contents, matcher, false)
}

/// Find references by name: every identifier usage whose text satisfies
/// `matcher`. Definition sites are flagged so the caller can tag them.
pub fn find_references(path_label: &str, contents: &str, matcher: &NameMatcher) -> Result<Vec<SymbolHit>, String> {
	symbol_hits_by_language(language(path_label)?, contents, matcher, true)
}

/// Definitions or references of `matcher`, by language. Markdown has no
/// grammar (its headings are the definitions); a language with nothing to
/// navigate is an error, and one that holds the code of others (a Svelte
/// component) searches those blocks.
fn symbol_hits_by_language(
	language: &str,
	contents: &str,
	matcher: &NameMatcher,
	references: bool,
) -> Result<Vec<SymbolHit>, String> {
	if language == "markdown" {
		// A heading has no owner, so it never satisfies an `Owner::name` definition.
		if !references && matcher.owner().is_some() {
			return Ok(Vec::new());
		}
		return Ok(markdown_heading_hits(contents, matcher));
	}
	let lang = languages::get_language(language)
		.ok_or_else(|| format!("No grammar implementation for language '{language}'."))?;
	if !lang.has_navigable_symbols() {
		// Say so instead of reporting a miss indistinguishable from a wrong name.
		return Err(format!(
			"symbol navigation is not supported for {language} files — use flags: \"s\" for an outline or `content` for text"
		));
	}
	if let Some(blocks) = lang.script_blocks(contents) {
		return Ok(script_block_hits(blocks, matcher, references));
	}
	let Some((tree, declarations)) = parse_tree(lang.as_ref(), contents)? else {
		return Ok(Vec::new());
	};
	Ok(tree_hits(lang.as_ref(), &tree, &declarations, matcher, references))
}

/// Some outline names are synthesized (e.g. Rust's `Trait for Type`) and
/// have no single defining token. Never mark an unrelated child in their place.
fn visit_definition_names(
	lang: &dyn Language,
	node: Node,
	contents: &str,
	visit: &mut dyn FnMut(&str, Option<Node>, Node),
) {
	if lang.visit_binding_nodes(node, contents, &mut |site, span| {
		if let Some(name) = lang
			.extra_reference_name(site, contents)
			.or_else(|| site.utf8_text(contents.as_bytes()).ok())
		{
			visit(name, Some(site), span);
		}
	}) {
		return;
	}
	if let Some(name) = lang.extract_declaration_name(node, contents) {
		let site = node
			.child_by_field_name("name")
			.filter(|site| site.utf8_text(contents.as_bytes()).ok() == Some(name.as_str()));
		visit(&name, site, node);
	}
}

fn tree_hits(
	lang: &dyn Language,
	tree: &tree_sitter::Tree,
	contents: &str,
	matcher: &NameMatcher,
	references: bool,
) -> Vec<SymbolHit> {
	let def_kinds = lang.definition_kinds();
	let containers = lang.container_kinds();
	let mut hits = Vec::new();
	// Preorder visits declarations before their names: keep only matching sites
	// until visited, never tag another occurrence just because it has the same text.
	let mut pending_sites = HashSet::new();
	for node in descendants(tree.root_node()) {
		if def_kinds.contains(&node.kind()) {
			visit_definition_names(lang, node, contents, &mut |name, site, span| {
				if !matcher.matches(name) {
					return;
				}
				if references {
					if let Some(site) = site {
						pending_sites.insert(site.id());
					}
				} else {
					// An undeclared owner (None) never equals the queried one.
					if matcher
						.owner()
						.is_some_and(|owner| lang.extract_symbol_owner(node, contents).as_deref() != Some(owner))
					{
						return;
					}
					let start = span.start_position();
					hits.push(SymbolHit {
						line: start.row + 1,
						line_count: span.end_position().row - start.row + 1,
						column: start.column,
						is_definition: true,
						breadcrumb: breadcrumb_for(lang, node, contents, containers),
					});
				}
			});
		}
		if !references {
			continue;
		}
		let is_definition = !pending_sites.is_empty() && pending_sites.remove(&node.id());
		if !is_definition {
			if !node.is_named() {
				continue;
			}
			let name = if node.child_count() == 0 && is_identifier_kind(node.kind()) {
				node.utf8_text(contents.as_bytes()).ok()
			} else {
				lang.extra_reference_name(node, contents)
			};
			if !name.is_some_and(|name| matcher.matches(name)) {
				continue;
			}
		}
		let start = node.start_position();
		hits.push(SymbolHit {
			line: start.row + 1,
			line_count: 1,
			column: start.column,
			is_definition,
			breadcrumb: breadcrumb_for(lang, node, contents, containers),
		});
	}
	hits
}

/// Per-line enclosing-symbol breadcrumbs for a whole file: entry `i` is the
/// chain of containers enclosing line `i+1`. None when the file has no
/// grammar, no containers, or cannot be parsed — breadcrumbs are decoration
/// and must never fail the search that asked for them.
pub fn line_breadcrumbs(path_label: &str, contents: &str) -> Option<Vec<Option<String>>> {
	let language = language(path_label).ok()?;
	let lang = languages::get_language(language)?;
	let containers = lang.container_kinds();
	if containers.is_empty() {
		return None;
	}
	let (tree, declarations) = parse_tree(lang.as_ref(), contents).ok()??;
	let contents = declarations.as_ref();
	let line_count = contents.lines().count();
	// One pass: collect the containers with their breadcrumb (pre-order, so
	// start rows are non-decreasing), then sweep the rows once with a stack of
	// open containers — repainting every container's full row range made
	// nested files O(lines·depth).
	let mut spans: Vec<(usize, usize, String)> = Vec::new();
	for node in descendants(tree.root_node()) {
		if let Some((_, label)) = containers.iter().find(|(kind, _)| *kind == node.kind()) {
			let start = node.start_position().row;
			let end = node.end_position().row;
			spans.push((
				start,
				end,
				container_breadcrumb(lang.as_ref(), node, contents, containers, label),
			));
		}
	}
	let mut out = vec![None; line_count];
	let mut active: Vec<&(usize, usize, String)> = Vec::new();
	let mut next_span = 0usize;
	for (row, slot) in out.iter_mut().enumerate() {
		while active.last().is_some_and(|(_, end, _)| *end < row) {
			active.pop();
		}
		while next_span < spans.len() && spans[next_span].0 == row {
			active.push(&spans[next_span]);
			next_span += 1;
		}
		// Tree ranges nest, so the open spans form a chain and the top is the
		// innermost — the chain a repaint would have left on this row.
		if let Some((_, _, breadcrumb)) = active.last() {
			*slot = Some(breadcrumb.clone());
		}
	}
	Some(out)
}

fn language(path_label: &str) -> Result<&'static str, String> {
	let extension = path_extension(path_label);
	language_for_extension(&extension).ok_or_else(|| unsupported_message(&extension))
}

/// The syntax tree of `contents`, and the text it was parsed from (see
/// `languages::parse_declarations`).
fn parse_tree<'a>(lang: &dyn Language, contents: &'a str) -> Result<Option<(tree_sitter::Tree, Cow<'a, str>)>, String> {
	let mut parser = Parser::new();
	parser
		.set_language(&lang.get_ts_language())
		.map_err(|e| format!("tree-sitter grammar mismatch for {}: {e}", lang.name()))?;
	// None only without input or on cancellation; both are impossible here.
	Ok(languages::parse_declarations(lang, &mut parser, contents))
}

/// Pre-order walk of every node (parents before children), cursor-based so
/// both the recursion depth and the per-child cost stay linear: `child(i)` is
/// O(i), which made wide files quadratic.
fn descendants(root: Node) -> Vec<Node> {
	let mut out = Vec::new();
	let mut cursor = root.walk();
	'walk: loop {
		out.push(cursor.node());
		if cursor.goto_first_child() {
			continue 'walk;
		}
		loop {
			if cursor.goto_next_sibling() {
				continue 'walk;
			}
			if !cursor.goto_parent() {
				return out;
			}
		}
	}
}

fn is_identifier_kind(kind: &str) -> bool {
	// Covers identifier/type_identifier/field_identifier/property_identifier
	// (most grammars), `name` (PHP), `constant` (Ruby).
	kind.contains("identifier") || kind == "name" || kind == "constant"
}

/// Markdown definitions are its headings — the outline's own extraction, so
/// the two agree on what a heading is (fenced code excluded).
fn markdown_heading_hits(contents: &str, matcher: &NameMatcher) -> Vec<SymbolHit> {
	signature_extractor::markdown_headings(contents)
		.filter(|h| matcher.matches(h.name))
		.map(|h| SymbolHit {
			line: h.line,
			line_count: 1,
			column: h.column,
			is_definition: true,
			breadcrumb: None,
		})
		.collect()
}

/// The blocks of other languages a file holds (a Svelte component's
/// scripts): each block's text is searched with its own grammar and the hits
/// mapped back to the file's coordinates (the block is a contiguous slice of
/// the file).
fn script_block_hits(blocks: Vec<ScriptBlock>, matcher: &NameMatcher, references: bool) -> Vec<SymbolHit> {
	let mut hits = Vec::new();
	for (language, script, start_row, start_column) in blocks {
		let Ok(block_hits) = symbol_hits_by_language(language, &script, matcher, references) else {
			continue;
		};
		hits.extend(block_hits.into_iter().map(|mut hit| {
			// The script's line k is the file's line start_row + k; only the
			// script's first line carries the tag's column offset.
			if hit.line == 1 {
				hit.column += start_column;
			}
			hit.line += start_row;
			hit
		}));
	}
	hits.sort_by_key(|hit| hit.line);
	hits
}

/// Breadcrumb of the containers enclosing `node` (not `node` itself),
/// outermost first.
fn breadcrumb_for(lang: &dyn Language, node: Node, contents: &str, containers: &[(&str, &str)]) -> Option<String> {
	let mut parts = Vec::new();
	let mut ancestor = node.parent();
	while let Some(current) = ancestor {
		if let Some((_, label)) = containers.iter().find(|(kind, _)| *kind == current.kind()) {
			let name = lang
				.extract_declaration_name(current, contents)
				.unwrap_or_else(|| "_".to_string());
			parts.push(format!("{label} {name}"));
		}
		ancestor = current.parent();
	}
	if parts.is_empty() {
		return None;
	}
	parts.reverse();
	Some(parts.join(" › "))
}

/// Breadcrumb of the container chain down to `node` itself, outermost first.
/// `label` is the display label of `node`'s own kind — the caller matched it
/// against `containers` already.
fn container_breadcrumb(
	lang: &dyn Language,
	node: Node,
	contents: &str,
	containers: &[(&str, &str)],
	label: &str,
) -> String {
	let mut parts = Vec::new();
	let mut ancestor = node.parent();
	while let Some(current) = ancestor {
		if let Some((_, ancestor_label)) = containers.iter().find(|(kind, _)| *kind == current.kind()) {
			let name = lang
				.extract_declaration_name(current, contents)
				.unwrap_or_else(|| "_".to_string());
			parts.push(format!("{ancestor_label} {name}"));
		}
		ancestor = current.parent();
	}
	parts.reverse();
	let name = lang
		.extract_declaration_name(node, contents)
		.unwrap_or_else(|| "_".to_string());
	parts.push(format!("{label} {name}"));
	parts.join(" › ")
}

#[cfg(test)]
#[path = "symbols_tests.rs"]
mod symbols_tests;
