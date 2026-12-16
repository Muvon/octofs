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

//! Unit tests for symbol result rendering: full vs preview definitions,
//! reference grouping, compact modes, truncation.

use super::*;
use crate::utils::line_hash::line_id;

fn hit(line: usize, line_count: usize, is_definition: bool, breadcrumb: Option<&str>) -> SymbolHit {
	SymbolHit {
		line,
		line_count,
		column: 0,
		is_definition,
		breadcrumb: breadcrumb.map(str::to_string),
	}
}

#[test]
fn small_exact_definitions_render_in_full_with_real_ids() {
	let contents = "fn small() {\n\t1\n}\n";
	let hits = vec![hit(1, 3, true, None)];
	let (body, omitted) = render_definition_hits(contents, &hits, true, MAX_RESULT_BYTES);
	assert_eq!(omitted, 0);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines.len(), 3);
	// The ids are exactly those of a normal view of the same lines.
	assert_eq!(lines[0], format!("{} fn small() {{", line_id(1, "fn small() {")));
	assert_eq!(lines[2], format!("{} }}", line_id(3, "}")));
}

#[test]
fn long_definitions_render_a_bounded_preview() {
	// 40-line fn: 4 preview lines, the omitted-lines marker, the last line.
	let mut contents = String::from("fn big() {\n");
	for i in 1..=38 {
		contents.push_str(&format!("\tlet v{i} = {i};\n"));
	}
	contents.push_str("}\n");
	let hits = vec![hit(1, 40, true, None)];
	let (body, omitted) = render_definition_hits(&contents, &hits, true, MAX_RESULT_BYTES);
	assert_eq!(omitted, 0);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines.len(), 6);
	assert_eq!(lines[4], "… 35 lines omitted …");
	assert_eq!(lines[5], format!("{} }}", line_id(40, "}")));
}

#[test]
fn wildcard_definitions_always_render_a_preview() {
	// Six lines, wildcard: 4 preview lines, marker, last line — even though
	// an exact name would have returned the whole definition.
	let contents = "fn six() {\n\t2\n\t3\n\t4\n\t5\n}\n";
	let hits = vec![hit(1, 6, true, None)];
	let (body, _) = render_definition_hits(contents, &hits, false, MAX_RESULT_BYTES);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines.len(), 6);
	assert_eq!(lines[4], "… 1 lines omitted …");
	assert_eq!(lines[5], format!("{} }}", line_id(6, "}")));
}

#[test]
fn nested_definitions_carry_their_breadcrumb_header() {
	let contents = "impl Store {\n\tpub fn flush(&mut self) {\n\t\tself.clear();\n\t}\n}\n";
	let hits = vec![hit(2, 3, true, Some("impl Store"))];
	let (body, _) = render_definition_hits(contents, &hits, true, MAX_RESULT_BYTES);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines[0], "[impl Store]");
	assert_eq!(
		lines[1],
		format!(
			"{} \tpub fn flush(&mut self) {{",
			line_id(2, "\tpub fn flush(&mut self) {")
		)
	);
}

#[test]
fn references_group_by_breadcrumb_and_tag_definition_sites() {
	let contents = "fn flush() {\n\tok\n}\nfn drain() {\n\tflush();\n}\n";
	let hits = vec![hit(1, 1, true, Some("fn flush")), hit(5, 1, false, Some("fn drain"))];
	let (body, omitted) = render_reference_hits(contents, &hits, 0, MAX_RESULT_BYTES);
	assert_eq!(omitted, 0);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines[0], "[fn flush] [def]");
	assert_eq!(lines[1], format!("{} fn flush() {{", line_id(1, "fn flush() {")));
	assert_eq!(lines[2], "[fn drain]");
	assert_eq!(lines[3], format!("{} \tflush();", line_id(5, "\tflush();")));
}

#[test]
fn top_level_definition_sites_get_a_bare_def_header() {
	let contents = "const MAX: usize = 1;\n\nfn main() {\n\tlet x = MAX;\n}\n";
	let hits = vec![hit(1, 1, true, None), hit(4, 1, false, Some("fn main"))];
	let (body, _) = render_reference_hits(contents, &hits, 0, MAX_RESULT_BYTES);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines[0], "[def]");
	assert_eq!(
		lines[1],
		format!("{} const MAX: usize = 1;", line_id(1, "const MAX: usize = 1;"))
	);
	assert_eq!(lines[2], "[fn main]");
}

#[test]
fn reference_context_expands_and_never_repeats_a_line() {
	let contents = "1\n2\n3\n4\n5\n6\n";
	// Hits on lines 2 and 5 with one context line each: ranges (1,3) and
	// (4,6) merge into every line exactly once.
	let hits = vec![hit(2, 1, false, None), hit(5, 1, false, None)];
	let (body, _) = render_reference_hits(contents, &hits, 1, MAX_RESULT_BYTES);
	let lines: Vec<&str> = body.split('\n').collect();
	assert_eq!(lines.len(), 6);
	for (i, line) in lines.iter().enumerate() {
		assert_eq!(
			*line,
			format!("{} {}", line_id(i + 1, contents.lines().nth(i).unwrap()), i + 1)
		);
	}
}

#[test]
fn count_and_files_only_bodies() {
	let contents = "fn a() {\n}\n";
	let hits = vec![hit(1, 2, true, None)];
	let matcher = NameMatcher::new("a").unwrap();
	let count = ViewFlags {
		output: SearchOutput::Count,
		..ViewFlags::default()
	};
	assert_eq!(
		render_hits_body("a.rs", contents, &hits, &matcher, count, 0),
		Some(SymbolAnswer {
			text: "1".to_string(),
			result: SymbolResult {
				hits: vec![SymbolLocation::path_only("a.rs")],
				more: 0
			}
		})
	);
	let files_only = ViewFlags {
		output: SearchOutput::FilesOnly,
		..ViewFlags::default()
	};
	assert_eq!(
		render_hits_body("a.rs", contents, &hits, &matcher, files_only, 0),
		Some(SymbolAnswer {
			text: String::new(),
			result: SymbolResult {
				hits: vec![SymbolLocation::path_only("a.rs")],
				more: 0
			}
		})
	);
	assert_eq!(render_hits_body("a.rs", contents, &[], &matcher, count, 0), None);
}

#[test]
fn budget_truncation_counts_omitted_hits() {
	let contents = "fn big() {\n\t2\n\t3\n}\n";
	let hits = vec![hit(1, 4, true, None)];
	// A budget that cannot hold even one block: everything is omitted.
	let (body, omitted) = render_definition_hits(contents, &hits, true, 260);
	assert!(body.is_empty());
	assert_eq!(omitted, 1);
}

#[test]
fn no_match_message_names_the_symbol_and_suggests_alternatives() {
	let defs = no_symbol_matches(ViewFlags::default(), "flush", "in a.rs");
	assert!(
		defs.starts_with("No definitions found for symbol \"flush\" in a.rs."),
		"{defs}"
	);
	assert!(defs.contains("Try a `*` wildcard"), "{defs}");
	let refs = no_symbol_matches(
		ViewFlags {
			references: true,
			..ViewFlags::default()
		},
		"flush",
		"under src",
	);
	assert!(
		refs.starts_with("No references found for symbol \"flush\" under src."),
		"{refs}"
	);
}

#[test]
fn directory_join_reports_empty_and_compact_results() {
	let empty = join_symbol_blocks("src", Vec::new(), ViewFlags::default(), "flush").text;
	assert!(
		empty.starts_with("No definitions found for symbol \"flush\" under src."),
		"{empty}"
	);
	let compact = ViewFlags {
		output: SearchOutput::Count,
		..ViewFlags::default()
	};
	let joined = join_symbol_blocks(
		"src",
		vec![SymbolAnswer::message("a.rs\t1"), SymbolAnswer::message("b.rs\t2")],
		compact,
		"flush",
	);
	assert_eq!(joined.text, "a.rs\t1\nb.rs\t2");
}

#[tokio::test]
async fn unfiltered_exact_root_lookup_gets_complete_paths_without_a_second_walk() {
	let dir = tempfile::tempdir().unwrap();
	let root = tokio::fs::canonicalize(dir.path()).await.unwrap();
	for (path, text) in [
		("first.md", "# Needle"),
		("last.rs", "struct Needle;"),
		("miss.rs", "fn miss() {}"),
	] {
		tokio::fs::write(root.join(path), text).await.unwrap();
	}
	let matcher = NameMatcher::new("Needle").unwrap();
	let candidates = |unfiltered| indexed_candidates(&root, &root, &matcher, false, unfiltered);
	assert!(
		matches!(candidates(true).await.unwrap(), DirectoryCandidates::Files(files) if files == ["first.md", "last.rs"])
	);
	assert!(
		matches!(candidates(false).await.unwrap(), DirectoryCandidates::Walk(Some(files)) if files == HashSet::from(["last.rs".to_string()]))
	);
}

// ── Structured results ──────────────────────────────────────────────────

const GRAPH_MAIN: &str = "mod util;\nuse crate::util::helper;\n\nfn main() {\n\thelper();\n}\n";
const GRAPH_UTIL: &str = "pub fn helper() {\n\tinner();\n}\n\nfn inner() {}\n";

fn location(path: &str, line: usize, name: &str) -> SymbolLocation {
	SymbolLocation {
		path: path.to_string(),
		line: Some(line),
		name: Some(name.to_string()),
	}
}

async fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
	let root = tempfile::tempdir().unwrap();
	for (relative, content) in files {
		let full = root.path().join(relative);
		tokio::fs::create_dir_all(full.parent().unwrap()).await.unwrap();
		tokio::fs::write(full, content).await.unwrap();
	}
	root
}

async fn answer_in(root: &tempfile::TempDir, params: serde_json::Value) -> SymbolAnswer {
	let mut call = McpToolCall::test_call("symbol", params);
	call.workdir = root.path().to_path_buf();
	execute_symbol(&call).await.unwrap()
}

fn listed(answer: &SymbolAnswer) -> (&[SymbolLocation], usize) {
	(&answer.result.hits, answer.result.more)
}

#[tokio::test]
async fn a_definition_lists_its_line_and_enclosing_names() {
	let src = "impl Store {\n\tpub fn flush(&mut self) {\n\t}\n}\n";
	let root = project(&[("store.rs", src)]).await;
	let answer = answer_in(&root, serde_json::json!({ "path": "store.rs", "name": "flush" })).await;
	let expected_text = format!(
		"[impl Store]\n{} \tpub fn flush(&mut self) {{\n{} \t}}",
		line_id(2, "\tpub fn flush(&mut self) {"),
		line_id(3, "\t}")
	);
	assert_eq!(answer.text, expected_text);
	assert_eq!(listed(&answer), (&[location("store.rs", 2, "impl Store")][..], 0));
}

#[tokio::test]
async fn references_list_one_hit_per_usage_in_text_order() {
	let src = "impl Store {\n\tpub fn flush(&mut self) {\n\t\tOk(())\n\t}\n\tfn drain(&mut self) {\n\t\tself.flush();\n\t}\n}\n\nfn main() {\n\tstore.flush();\n}\n";
	let root = project(&[("store.rs", src)]).await;
	let answer = answer_in(
		&root,
		serde_json::json!({ "path": "store.rs", "name": "flush", "relation": "references" }),
	)
	.await;
	assert!(
		answer.text.starts_with("[impl Store › fn flush] [def]\n"),
		"{}",
		answer.text
	);
	assert_eq!(
		listed(&answer),
		(
			&[
				location("store.rs", 2, "impl Store › fn flush"),
				location("store.rs", 6, "impl Store › fn drain"),
				location("store.rs", 11, "fn main"),
			][..],
			0
		)
	);
}

#[tokio::test]
#[serial_test::serial]
async fn a_directory_search_lists_every_file_and_counts_per_file_rows() {
	let root = project(&[
		("a.rs", "fn needle() {}\n"),
		("b.rs", "fn other() {}\nfn needle() {}\n"),
	])
	.await;
	let lines = answer_in(&root, serde_json::json!({ "name": "needle" })).await;
	assert_eq!(
		listed(&lines),
		(
			&[
				SymbolLocation {
					path: "a.rs".to_string(),
					line: Some(1),
					name: None
				},
				SymbolLocation {
					path: "b.rs".to_string(),
					line: Some(2),
					name: None
				},
			][..],
			0
		)
	);
	let count = answer_in(&root, serde_json::json!({ "name": "needle", "flags": "c" })).await;
	assert_eq!(count.text, "a.rs\t1\nb.rs\t1");
	assert_eq!(
		listed(&count),
		(
			&[SymbolLocation::path_only("a.rs"), SymbolLocation::path_only("b.rs")][..],
			0
		)
	);
}

#[tokio::test]
#[serial_test::serial]
async fn callers_list_the_calling_functions_and_a_repeat_keeps_the_structure() {
	let root = project(&[("src/main.rs", GRAPH_MAIN), ("src/util.rs", GRAPH_UTIL)]).await;
	let params = serde_json::json!({ "relation": "callers", "name": "helper" });
	let first = answer_in(&root, params.clone()).await;
	assert!(
		first.text.starts_with("depth 1:\n  src/main.rs:4  function  main"),
		"{}",
		first.text
	);
	assert_eq!(listed(&first), (&[location("src/main.rs", 4, "main")][..], 0));
	// The second call is answered from the cache of finished answers.
	assert_eq!(answer_in(&root, params).await, first);
}

#[tokio::test]
#[serial_test::serial]
async fn imports_list_files_by_path_and_external_imports_by_their_import_string() {
	let root = project(&[
		("src/main.rs", GRAPH_MAIN),
		("src/util.rs", GRAPH_UTIL),
		("src/ext.rs", "use serde::Serialize;\n\nfn run() {}\n"),
	])
	.await;
	let internal = answer_in(
		&root,
		serde_json::json!({ "relation": "imports", "path": "src/main.rs" }),
	)
	.await;
	assert!(internal.text.contains("src/util.rs  file"), "{}", internal.text);
	assert_eq!(listed(&internal), (&[SymbolLocation::path_only("src/util.rs")][..], 0));
	let external = answer_in(
		&root,
		serde_json::json!({ "relation": "imports", "path": "src/ext.rs" }),
	)
	.await;
	assert!(
		external.text.contains("external: serde::Serialize"),
		"{}",
		external.text
	);
	assert_eq!(
		listed(&external),
		(&[SymbolLocation::path_only("serde::Serialize")][..], 0)
	);
}

#[tokio::test]
#[serial_test::serial]
async fn a_path_lists_the_nodes_of_its_chain_in_order() {
	let root = project(&[("src/main.rs", GRAPH_MAIN), ("src/util.rs", GRAPH_UTIL)]).await;
	let answer = answer_in(
		&root,
		serde_json::json!({ "relation": "path", "name": "main", "to": "inner" }),
	)
	.await;
	assert!(
		answer
			.text
			.contains("src/main.rs:4 main -calls-> src/util.rs:1 helper -calls-> src/util.rs:5 inner"),
		"{}",
		answer.text
	);
	assert_eq!(
		listed(&answer),
		(
			&[
				location("src/main.rs", 4, "main"),
				location("src/util.rs", 1, "helper"),
				location("src/util.rs", 5, "inner"),
			][..],
			0
		)
	);
}

#[tokio::test]
#[serial_test::serial]
async fn empty_answers_are_successes_with_no_hits() {
	let root = project(&[("src/main.rs", GRAPH_MAIN), ("src/util.rs", GRAPH_UTIL)]).await;
	for (params, text) in [
		(
			serde_json::json!({ "path": "src/util.rs", "name": "missing" }),
			"No definitions found for symbol \"missing\"",
		),
		(
			serde_json::json!({ "relation": "callers", "name": "missing" }),
			"No definition of \"missing\"",
		),
		(
			serde_json::json!({ "relation": "callers", "name": "main" }),
			"No callers found for \"main\"",
		),
		(
			serde_json::json!({ "relation": "path", "name": "main", "to": "inner", "depth": 1 }),
			"No path from \"main\" to \"inner\"",
		),
	] {
		let answer = answer_in(&root, params).await;
		assert!(answer.text.starts_with(text), "{}", answer.text);
		assert_eq!(answer.result, SymbolResult::default(), "{}", answer.text);
	}
}

#[tokio::test]
#[serial_test::serial]
async fn a_name_with_too_many_definitions_lists_the_definitions() {
	let files: Vec<(String, String)> = (0..42)
		.map(|n| (format!("src/m{n:02}.rs"), "pub fn new() {}\n".to_string()))
		.collect();
	let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
	let root = project(&refs).await;
	let answer = answer_in(&root, serde_json::json!({ "relation": "callers", "name": "new" })).await;
	assert!(answer.text.starts_with("`new` has 42 definitions"), "{}", answer.text);
	assert_eq!(answer.result.hits.len(), 40);
	assert_eq!(answer.result.more, 2);
	assert_eq!(answer.result.hits[0], location("src/m00.rs", 1, "new"));
}

#[test]
fn files_cut_from_the_text_only_count_towards_more() {
	let one = |path: &str| SymbolResult {
		hits: vec![SymbolLocation::path_only(path)],
		more: 0,
	};
	let cut_inside = SymbolResult {
		hits: vec![SymbolLocation::path_only("b.rs")],
		more: 3,
	};
	let merged = SymbolResult::merge(vec![one("a.rs"), cut_inside, one("c.rs")], 2);
	assert_eq!(
		merged,
		SymbolResult {
			hits: vec![SymbolLocation::path_only("a.rs"), SymbolLocation::path_only("b.rs")],
			more: 4
		}
	);
}

#[test]
fn absent_optional_fields_are_left_out_of_the_json() {
	let value = serde_json::to_value(SymbolResult {
		hits: vec![SymbolLocation::path_only("a.rs"), location("a.rs", 3, "f")],
		more: 0,
	})
	.unwrap();
	assert_eq!(
		value,
		serde_json::json!({
			"hits": [{ "path": "a.rs" }, { "path": "a.rs", "line": 3, "name": "f" }],
			"more": 0
		})
	);
}
