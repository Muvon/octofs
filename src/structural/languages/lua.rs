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

//! Lua grammar: named function declarations, plus the graph facts
//! (`require` imports, module-return exports, calls, owners).

use super::{parse_call_target, path_ends_with_name, CallTarget, CalleeSyntax, Language};
use super::{BodyOpen, SymbolKind};
use super::{PatternGrammar, DOLLAR_EXPANDO};
use crate::structural::graph::registry::{resolve_relative_path, FileRegistry};
use crate::structural::graph::symbols::ImportBinding;
use tree_sitter::Node;

pub(crate) struct Lua {}

// `obj:method()` passes the receiver as the first argument.
const CALLEE_SYNTAX: CalleeSyntax = CalleeSyntax {
	member_separators: &[":", "."],
	self_receivers: &["self"],
	..CalleeSyntax::DOTTED
};

fn function_name_node(node: Node) -> Option<Node> {
	let name = node.child_by_field_name("name")?;
	match name.kind() {
		"identifier" => Some(name),
		"dot_index_expression" => name.child_by_field_name("field"),
		"method_index_expression" => name.child_by_field_name("method"),
		_ => None,
	}
}

impl Language for Lua {
	fn name(&self) -> &'static str {
		"lua"
	}

	fn extensions(&self) -> &'static [&'static str] {
		&["lua"]
	}

	fn container_kinds(&self) -> &'static [(&'static str, &'static str)] {
		&[("function_declaration", "function")]
	}

	fn definition_kinds(&self) -> &'static [&'static str] {
		&["function_declaration"]
	}

	fn get_ts_language(&self) -> tree_sitter::Language {
		tree_sitter_lua::LANGUAGE.into()
	}

	fn pattern_grammar(&self) -> Option<PatternGrammar> {
		Some(PatternGrammar {
			name: self.name(),
			grammar: self.get_ts_language(),
			expando: DOLLAR_EXPANDO,
		})
	}

	// `require("m")`, `require 'm'` and the long-string form `require [[m]]`:
	// the name is the last segment of the module path.
	fn line_may_import(&self, line: &str, name: &str) -> bool {
		path_ends_with_name(line, name, "\"']")
	}

	fn get_outline_kinds(&self) -> Vec<&'static str> {
		// `function_definition` is anonymous in this grammar; named local and
		// table methods are represented by `function_declaration`.
		vec!["function_declaration"]
	}

	fn extract_declaration_name(&self, node: Node, contents: &str) -> Option<String> {
		// The `name` field holds a possibly dotted path (`M.foo`); the item is
		// named by its last segment.
		function_name_node(node)?
			.utf8_text(contents.as_bytes())
			.ok()
			.map(str::to_owned)
	}

	fn visit_binding_nodes(&self, node: Node, _contents: &str, visit: &mut dyn FnMut(Node, Node)) -> bool {
		if let Some(site) = function_name_node(node) {
			visit(site, node);
		}
		true
	}

	fn body_open(&self) -> BodyOpen {
		BodyOpen::FirstLine
	}

	fn comment_starts(&self) -> &'static [&'static str] {
		&["--"]
	}

	// `require("a.b")` names the module `a/b`.
	fn import_name_separators(&self) -> &'static [char] {
		&['.', '/']
	}

	// `require("a.b")` finds `a/b/init.lua` when there is no `a/b.lua`.
	fn is_directory_index(&self, path: &str) -> bool {
		path.rsplit('/').next() == Some(LUA_INDEX_FILE)
	}

	fn declaration_keywords(&self) -> &'static [&'static str] {
		&["local"]
	}

	fn callable_keywords(&self) -> &'static [&'static str] {
		&["function"]
	}

	fn symbol_kind(&self, node: Node, _contents: &str) -> SymbolKind {
		match node.kind() {
			"function_declaration" => SymbolKind::Function,
			_ => SymbolKind::Other,
		}
	}

	fn get_symbol_kinds(&self) -> Vec<&'static str> {
		// `function_definition` is anonymous in this grammar.
		vec!["function_declaration"]
	}

	// `function M.encode()` is owned by `M`.
	fn extract_symbol_owner(&self, node: Node, contents: &str) -> Option<String> {
		let name = node.child_by_field_name("name")?;
		let text = name.utf8_text(contents.as_bytes()).ok()?;
		parse_call_target(text, &CALLEE_SYNTAX).and_then(|target| target.qualifier)
	}

	fn extract_imports_exports(&self, node: Node, contents: &str) -> (Vec<String>, Vec<String>) {
		let mut imports = Vec::new();
		let mut exports = Vec::new();

		match node.kind() {
			"function_call" => {
				if get_function_call_name(node, contents).as_deref() == Some("require") {
					if let Some(module_name) = get_require_module_name(node, contents) {
						imports.push(module_name);
					}
				}
			}
			"return_statement" if is_module_level_return(node) => {
				let mut cursor = node.walk();
				for child in node.children(&mut cursor) {
					match child.kind() {
						"expression_list" => extract_exports_from_expression_list(child, contents, &mut exports),
						"table_constructor" => extract_exports_from_table(child, contents, &mut exports),
						"identifier" => {
							if let Ok(name) = child.utf8_text(contents.as_bytes()) {
								exports.push(name.to_string());
							}
						}
						_ => {}
					}
				}
			}
			_ => {}
		}

		(imports, exports)
	}

	// `local m = require("a.b")` binds `m` to the module: `m.f()` calls `f`
	// of that file, whatever the module's own name is.
	fn extract_import_bindings(&self, node: Node, contents: &str, imports: &[String]) -> Vec<ImportBinding> {
		let (Some(module), Some(local_name)) = (imports.first(), variable_receiving(node, contents)) else {
			return Vec::new();
		};
		vec![ImportBinding {
			local_name,
			imported_name: None,
			import_path: module.clone(),
		}]
	}

	fn extract_function_calls(&self, node: Node, contents: &str) -> Vec<CallTarget> {
		if node.kind() != "function_call" {
			return Vec::new();
		}
		let Some(func_node) = node.child_by_field_name("name") else {
			return Vec::new();
		};
		let Ok(text) = func_node.utf8_text(contents.as_bytes()) else {
			return Vec::new();
		};
		let name = text.trim();
		// `require` is an import, not a call.
		if name == "require" {
			return Vec::new();
		}
		parse_call_target(name, &CALLEE_SYNTAX).into_iter().collect()
	}

	fn resolve_import(&self, import_path: &str, source_file: &str, all_files: &FileRegistry) -> Option<String> {
		// `./module` and `../utils`: resolve_relative_path joins against the
		// source directory and normalizes `..` itself.
		if import_path.starts_with("./") || import_path.starts_with("../") {
			let relative_path = resolve_relative_path(source_file, import_path);
			return all_files.find_exact_file(&format!("{relative_path}.{LUA_EXTENSION}"));
		}

		// Dotted module names (`utils.helpers`) map to directories; the last
		// segment is a file or an `init.lua`. Lua's `package.path` usually
		// starts at the project root, but a sibling module also resolves, so
		// the requiring file's directory is tried first, then the root.
		let module_path = import_path.replace('.', "/");
		if module_path.is_empty() {
			return None;
		}
		let source_dir = source_file
			.rsplit_once(['/', '\\'])
			.map_or("", |(directory, _)| directory);
		[source_dir, ""]
			.into_iter()
			.find_map(|base_dir| find_lua_module(&module_path, base_dir, all_files))
	}
}

const LUA_EXTENSION: &str = "lua";

/// The file that stands for its directory in a `require`.
const LUA_INDEX_FILE: &str = "init.lua";

fn join_path(base: &str, part: &str) -> String {
	if base.is_empty() {
		part.to_string()
	} else {
		format!("{base}/{part}")
	}
}

/// `a/b/c` below `base_dir` as `c.lua` or `c/init.lua`.
fn find_lua_module(module_path: &str, base_dir: &str, registry: &FileRegistry) -> Option<String> {
	let module_base = join_path(base_dir, module_path);
	registry
		.find_exact_file(&format!("{module_base}.{LUA_EXTENSION}"))
		.or_else(|| registry.find_exact_file(&format!("{module_base}/{LUA_INDEX_FILE}")))
}

/// The plain variable that takes the value of the call `node` in an
/// assignment (`local m = require(...)`): the variable at the same position
/// as the call in the value list. A field (`M.k = ...`) is no local name.
fn variable_receiving(node: Node, contents: &str) -> Option<String> {
	let values = node.parent().filter(|parent| parent.kind() == "expression_list")?;
	let assignment = values
		.parent()
		.filter(|parent| parent.kind() == "assignment_statement")?;
	let mut cursor = values.walk();
	let position = values.named_children(&mut cursor).position(|value| value == node)?;
	let variables = assignment
		.named_children(&mut assignment.walk())
		.find(|child| child.kind() == "variable_list")?;
	let mut variable_cursor = variables.walk();
	let variable = variables.named_children(&mut variable_cursor).nth(position)?;
	if variable.kind() != "identifier" {
		return None;
	}
	variable.utf8_text(contents.as_bytes()).ok().map(str::to_string)
}

/// First identifier child of a `function_call`: the callee name.
fn get_function_call_name(node: Node, contents: &str) -> Option<String> {
	let mut cursor = node.walk();
	let child = node.children(&mut cursor).find(|child| child.kind() == "identifier")?;
	child.utf8_text(contents.as_bytes()).ok().map(str::to_string)
}

/// The first string argument of a `require(...)` call, unquoted.
fn get_require_module_name(node: Node, contents: &str) -> Option<String> {
	let mut cursor = node.walk();
	let arguments = node.children(&mut cursor).find(|child| child.kind() == "arguments")?;
	let mut argument_cursor = arguments.walk();
	let string = arguments
		.children(&mut argument_cursor)
		.find(|child| child.kind() == "string")?;
	let text = string.utf8_text(contents.as_bytes()).ok()?;
	Some(text.trim_matches('"').trim_matches('\'').to_string())
}

/// A `return` outside every function body is the module's export statement.
fn is_module_level_return(node: Node) -> bool {
	let mut current = node.parent();
	while let Some(parent) = current {
		match parent.kind() {
			"function_declaration" | "function_definition" | "local_function" => return false,
			"chunk" => return true,
			_ => current = parent.parent(),
		}
	}
	true
}

fn extract_exports_from_expression_list(node: Node, contents: &str, exports: &mut Vec<String>) {
	let mut cursor = node.walk();
	for child in node.children(&mut cursor) {
		match child.kind() {
			"identifier" => {
				if let Ok(name) = child.utf8_text(contents.as_bytes()) {
					exports.push(name.to_string());
				}
			}
			"table_constructor" => extract_exports_from_table(child, contents, exports),
			_ => {}
		}
	}
}

fn extract_exports_from_table(node: Node, contents: &str, exports: &mut Vec<String>) {
	let mut cursor = node.walk();
	for field in node.children(&mut cursor) {
		if field.kind() != "field" {
			continue;
		}
		let mut field_cursor = field.walk();
		for child in field.children(&mut field_cursor) {
			if child.kind() == "identifier" {
				if let Ok(name) = child.utf8_text(contents.as_bytes()) {
					if is_valid_lua_identifier(name) {
						exports.push(name.to_string());
					}
				}
			}
		}
	}
}

fn is_valid_lua_identifier(text: &str) -> bool {
	const LUA_KEYWORDS: &[&str] = &[
		"and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local", "nil", "not",
		"or", "repeat", "return", "then", "true", "until", "while",
	];
	if LUA_KEYWORDS.contains(&text) {
		return false;
	}
	let mut chars = text.chars();
	matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
		&& chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
#[path = "lua_tests.rs"]
mod lua_tests;
