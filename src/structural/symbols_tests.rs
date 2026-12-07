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

//! Unit tests for symbol navigation: definitions, references, breadcrumbs.

use super::super::languages;
use super::{find_definitions, find_references, line_breadcrumbs, NameMatcher};
use crate::structural::outline;

const RUST_SOURCE: &str = "\
use std::io;

pub struct Store {
	data: Vec<u8>,
}

impl Store {
	pub fn flush(&mut self) -> io::Result<()> {
		self.data.clear();
		Ok(())
	}

	fn drain(&mut self) {
		self.flush();
	}
}

fn main() {
	let mut store = Store { data: Vec::new() };
	store.flush();
	Store::drain(&mut store);
}
";

#[test]
fn name_matcher_exact_and_wildcards() {
	let exact = NameMatcher::new("flush").unwrap();
	assert!(exact.matches("flush"));
	assert!(!exact.matches("flushed"));
	assert!(!exact.is_wildcard());

	let prefix = NameMatcher::new("hand*").unwrap();
	assert!(prefix.matches("handle"));
	assert!(prefix.matches("handle_request"));
	// `*` spans zero characters too, as in a shell glob.
	assert!(prefix.matches("hand"));
	assert!(!prefix.matches("sand"));
	assert!(prefix.is_wildcard());

	let suffix = NameMatcher::new("*Config").unwrap();
	assert!(suffix.matches("AppConfig"));
	assert!(suffix.matches("Config"));
	assert!(!suffix.matches("AppConfiguration"));

	let both = NameMatcher::new("*er*").unwrap();
	assert!(both.matches("server"));
	assert!(!both.matches("svr"));
}

#[test]
fn rust_definitions_by_exact_name_and_wildcard() {
	let hits = find_definitions("a.rs", RUST_SOURCE, &NameMatcher::new("flush").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	let hit = &hits[0];
	assert_eq!(hit.line, 8);
	assert_eq!(hit.line_count, 4);
	assert_eq!(hit.column, 1);
	assert_eq!(hit.breadcrumb.as_deref(), Some("impl Store"));

	let hits = find_definitions("a.rs", RUST_SOURCE, &NameMatcher::new("*").unwrap()).unwrap();
	// Include the named field and the local binding, but no uses.
	assert_eq!(
		hits.iter().map(|h| h.line).collect::<Vec<_>>(),
		[3, 4, 7, 8, 13, 18, 19]
	);
}

#[test]
fn definitions_across_python_typescript_and_go() {
	let py = "class Greeter:\n    def greet(self):\n        return 1\n\ndef main():\n    return Greeter()\n";
	let hits = find_definitions("a.py", py, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 2);
	assert_eq!(hits[0].breadcrumb.as_deref(), Some("class Greeter"));

	let ts = "interface Config {\n  name: string;\n}\n\nfunction load(): Config {\n  return { name: \"\" };\n}\n";
	let hits = find_definitions("a.ts", ts, &NameMatcher::new("load").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 5);
	assert_eq!(hits[0].breadcrumb, None);

	let go = "type Server struct {\n\tAddr string\n}\n\nfunc (s *Server) Listen() error {\n\treturn nil\n}\n";
	let hits = find_definitions("a.go", go, &NameMatcher::new("Listen").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 5);
}

#[test]
fn references_flag_definition_sites() {
	let hits = find_references("a.rs", RUST_SOURCE, &NameMatcher::new("flush").unwrap()).unwrap();
	// def line 8, usage in drain (line 14), usage in main (line 20).
	assert_eq!(hits.len(), 3);
	assert!(hits.iter().any(|h| h.line == 8 && h.is_definition));
	assert!(hits.iter().any(|h| h.line == 14 && !h.is_definition));
	assert!(hits.iter().any(|h| h.line == 20 && !h.is_definition));
	// The def-site identifier sits inside `fn flush`, so its breadcrumb is
	// the full chain — matching octocode's reference rendering.
	assert_eq!(
		hits.iter().find(|h| h.line == 8).unwrap().breadcrumb.as_deref(),
		Some("impl Store › fn flush")
	);
	assert_eq!(
		hits.iter().find(|h| h.line == 20).unwrap().breadcrumb.as_deref(),
		Some("fn main")
	);
}

#[test]
fn references_of_a_type_name() {
	let hits = find_references("a.rs", RUST_SOURCE, &NameMatcher::new("Store").unwrap()).unwrap();
	// struct Store (def), impl Store, Store { data: ... } in main, Store::drain.
	assert!(hits.iter().any(|h| h.is_definition && h.line == 3));
	assert_eq!(hits.len(), 4);
}

#[test]
fn line_breadcrumbs_track_innermost_container() {
	let breadcrumbs = line_breadcrumbs("a.rs", RUST_SOURCE).unwrap();
	// Line 1 (`use`) is top level; line 8 opens fn flush inside impl Store.
	assert_eq!(breadcrumbs[0], None);
	assert_eq!(breadcrumbs[7].as_deref(), Some("impl Store › fn flush"));
	assert_eq!(breadcrumbs[10].as_deref(), Some("impl Store › fn flush"));
	// Blank line 12 between methods is still inside impl Store.
	assert_eq!(breadcrumbs[11].as_deref(), Some("impl Store"));
	assert_eq!(breadcrumbs[17].as_deref(), Some("fn main"));
}

#[test]
fn line_breadcrumbs_none_without_containers_or_grammar() {
	assert!(line_breadcrumbs("a.md", "# Heading\n\ntext\n").is_none());
	assert!(line_breadcrumbs("a.css", "body { color: red; }\n").is_none());
	assert!(line_breadcrumbs("a.txt", "fn main() {}\n").is_none());
}

#[test]
fn unsupported_extension_is_an_error_for_a_single_file() {
	let err = find_definitions("a.txt", "fn main() {}", &NameMatcher::new("main").unwrap()).unwrap_err();
	assert!(err.starts_with("No grammar for extension 'txt'."), "{err}");
	assert!(err.contains("Supported languages:"));
	assert!(find_references("a.txt", "x", &NameMatcher::new("x").unwrap()).is_err());
}

#[test]
fn css_and_json_symbol_navigation_is_a_guided_error() {
	// css/json outlines are structural but name no navigable symbols: a
	// single-file lookup says so instead of reporting a plain miss.
	for (label, language) in [("a.css", "css"), ("a.scss", "css"), ("a.json", "json")] {
		let matcher = NameMatcher::new("x").unwrap();
		let err = find_definitions(label, "x", &matcher).unwrap_err();
		assert_eq!(
			err,
			format!(
				"symbol navigation is not supported for {language} files — use flags: \"s\" for an outline or `content` for text"
			)
		);
		assert!(find_references(label, "x", &matcher).is_err());
	}
}

/// Maximum node depth of a parse, computed iteratively (the test itself must
/// not overflow on the deep fixtures it validates).
fn max_tree_depth(language: &str, contents: &str) -> usize {
	let lang = languages::get_language(language).unwrap();
	let mut parser = tree_sitter::Parser::new();
	parser.set_language(&lang.get_ts_language()).unwrap();
	let tree = parser.parse(contents, None).unwrap();
	let mut max = 0;
	let mut stack = vec![(tree.root_node(), 1usize)];
	while let Some((node, depth)) = stack.pop() {
		max = max.max(depth);
		let mut cursor = node.walk();
		if cursor.goto_first_child() {
			loop {
				stack.push((cursor.node(), depth + 1));
				if !cursor.goto_next_sibling() {
					break;
				}
			}
		}
	}
	max
}

/// Every structural walk (outline, definitions, references, breadcrumbs)
/// must complete on a pathologically deep parse — tree-sitter itself handles
/// the depth, so only a recursive walker can abort here. Runs in the test
/// thread, not a spawned one with a bigger stack.
fn assert_deep_file_completes_all_walks(label: &str, language: &str, contents: &str) {
	assert!(
		max_tree_depth(language, contents) >= 5_000,
		"fixture must actually nest deeply for {label}"
	);
	outline(label, contents).unwrap();
	let matcher = NameMatcher::new("deep").unwrap();
	for result in [
		find_definitions(label, contents, &matcher),
		find_references(label, contents, &matcher),
	] {
		match result {
			Ok(_) => {}
			// css answers with the guided navigation error — that too proves
			// the walk completed instead of aborting.
			Err(e) if e.starts_with("symbol navigation is not supported") => {}
			Err(e) => panic!("{e}"),
		}
	}
	line_breadcrumbs(label, contents);
}

#[test]
fn deep_nesting_rust_completes_all_walks() {
	let contents = format!("fn deep() {}{}", "{".repeat(10_000), "}".repeat(10_000));
	assert_deep_file_completes_all_walks("a.rs", "rust", &contents);
	// The walks must not merely return: the deep function is still found.
	let matcher = NameMatcher::new("deep").unwrap();
	assert_eq!(find_definitions("a.rs", &contents, &matcher).unwrap().len(), 1);
	assert_eq!(find_references("a.rs", &contents, &matcher).unwrap().len(), 1);
	assert!(outline("a.rs", &contents)
		.unwrap()
		.iter()
		.any(|item| item.name == "deep"));
}

#[test]
fn deep_nesting_javascript_completes_all_walks() {
	let contents = format!("function deep() {}{}", "{".repeat(10_000), "}".repeat(10_000));
	assert_deep_file_completes_all_walks("a.js", "javascript", &contents);
	let matcher = NameMatcher::new("deep").unwrap();
	assert_eq!(find_definitions("a.js", &contents, &matcher).unwrap().len(), 1);
}

#[test]
fn deep_nesting_css_completes_all_walks() {
	// Nested rule sets: the css grammar supports nesting, so `a{a{a{...`
	// parses as rule_set > block > rule_set > ... — one level per brace.
	let contents = format!("{}{}", "a{".repeat(10_000), "}".repeat(10_000));
	assert_deep_file_completes_all_walks("a.css", "css", &contents);
}

#[test]
fn hundred_thousand_sibling_file_walks_within_a_generous_bound() {
	// 100k top-level nodes: the pre-fix `child(i)` walk was O(siblings²)
	// (minutes in debug); the cursor walk is linear. The bound is loose so a
	// loaded machine cannot flake it — a regression lands orders of magnitude
	// above it, not near it.
	let contents = "// filler\n".repeat(100_000);
	let matcher = NameMatcher::new("zzz_absent").unwrap();
	let start = std::time::Instant::now();
	let definitions = find_definitions("a.rs", &contents, &matcher).unwrap();
	let references = find_references("a.rs", &contents, &matcher).unwrap();
	let breadcrumbs = line_breadcrumbs("a.rs", &contents);
	assert!(definitions.is_empty());
	assert!(references.is_empty());
	assert!(breadcrumbs.is_some());
	assert!(
		start.elapsed().as_secs() < 60,
		"walks took {:?} on a 100k-sibling file",
		start.elapsed()
	);
}

#[test]
fn cpp_names_are_the_declared_symbol_not_the_return_type() {
	let src = "int add(int a, int b) {\n\treturn a + b;\n}\n";
	for label in ["a.c", "a.cpp"] {
		let hits = find_definitions(label, src, &NameMatcher::new("add").unwrap()).unwrap();
		assert_eq!(hits.len(), 1, "{label}");
		assert_eq!(hits[0].line, 1, "{label}");
		let hits = find_definitions(label, src, &NameMatcher::new("int").unwrap()).unwrap();
		assert!(hits.is_empty(), "the return type is not the name: {label}");
		let references = find_references(label, src, &NameMatcher::new("add").unwrap()).unwrap();
		assert_eq!(references.len(), 1, "{label}");
		assert_eq!(references[0].breadcrumb.as_deref(), Some("fn add"), "{label}");
	}
}

#[test]
fn cpp_header_conventions_are_searched_for_definitions() {
	let src = "inline int add(int a, int b) {\n\treturn a + b;\n}\n";
	for label in ["a.hh", "a.h++", "a.ipp", "a.tpp", "a.inl"] {
		let hits = find_definitions(label, src, &NameMatcher::new("add").unwrap()).unwrap();
		assert_eq!(hits.len(), 1, "{label}");
		assert_eq!(hits[0].line, 1, "{label}");
	}
}

#[test]
fn cpp_qualified_operator_and_destructor_names() {
	let src = "int Foo::bar() {\n\treturn 0;\n}\n\nFoo::~Foo() {\n}\n\nFoo Foo::operator+(const Foo& other) {\n\treturn *this;\n}\n";
	for name in ["bar", "~Foo", "operator+"] {
		let hits = find_definitions("a.cpp", src, &NameMatcher::new(name).unwrap()).unwrap();
		assert_eq!(hits.len(), 1, "looking for {name}");
	}
}

#[test]
fn definition_names_across_go_php_swift_and_elixir() {
	let go = "type Server struct {\n\tAddr string\n}\n\nfunc (s *Server) Listen() error {\n\treturn nil\n}\n";
	let hits = find_definitions("a.go", go, &NameMatcher::new("Listen").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 5);

	let php = "<?php\nclass Greeter {\n\tpublic function greet(): void {\n\t\techo \"hi\";\n\t}\n}\n";
	let hits = find_definitions("a.php", php, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 3);
	assert_eq!(hits[0].breadcrumb.as_deref(), Some("class Greeter"));

	let swift = "class Greeter {\n\tfunc greet() {}\n}\n";
	let hits = find_definitions("a.swift", swift, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].breadcrumb.as_deref(), Some("class Greeter"));

	let elixir = "defmodule Greeter do\n\tdef greet do\n\t\t:ok\n\tend\nend\n";
	let hits = find_definitions("a.ex", elixir, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 2);
	let references = find_references("a.ex", elixir, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(references.len(), 1);
	assert!(references[0].is_definition);
}

#[test]
fn typescript_namespace_containers_form_breadcrumbs() {
	let src = "namespace Util {\n\texport function load(): void {\n\t\treturn;\n\t}\n}\nconst done = true;\n";
	let references = find_references("a.ts", src, &NameMatcher::new("load").unwrap()).unwrap();
	assert_eq!(references.len(), 1);
	assert_eq!(
		references[0].breadcrumb.as_deref(),
		Some("namespace Util › function load")
	);
	let breadcrumbs = line_breadcrumbs("a.ts", src).unwrap();
	assert_eq!(breadcrumbs[2].as_deref(), Some("namespace Util › function load"));
	// The line after the namespace closes is top level again.
	assert_eq!(breadcrumbs[5], None);
}

#[test]
fn record_enum_and_union_containers_form_breadcrumbs() {
	let java = "record Point(int x) {\n\tint get() {\n\t\treturn x;\n\t}\n}\n";
	let references = find_references("a.java", java, &NameMatcher::new("get").unwrap()).unwrap();
	assert_eq!(references.len(), 1);
	assert_eq!(references[0].breadcrumb.as_deref(), Some("record Point › method get"));

	let php = "<?php\nenum Suit {\n\tcase Hearts;\n\tpublic function label(): string {\n\t\treturn \"h\";\n\t}\n}\n";
	let references = find_references("a.php", php, &NameMatcher::new("label").unwrap()).unwrap();
	assert_eq!(references.len(), 1);
	assert_eq!(references[0].breadcrumb.as_deref(), Some("enum Suit › method label"));

	let cpp = "union Value {\n\tint get() {\n\t\treturn 1;\n\t}\n};\n";
	let references = find_references("a.cpp", cpp, &NameMatcher::new("get").unwrap()).unwrap();
	assert_eq!(references.len(), 1);
	assert_eq!(references[0].breadcrumb.as_deref(), Some("union Value › fn get"));
}

#[test]
fn markdown_headings_are_symbol_definitions() {
	let src = "# Installation\n\n## Setup\n\nRun the installer.\n";
	let hits = find_definitions("a.md", src, &NameMatcher::new("Installation").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 1);
	assert!(hits[0].is_definition);
	let hits = find_definitions("a.md", src, &NameMatcher::new("*").unwrap()).unwrap();
	assert_eq!(hits.len(), 2);
	let references = find_references("a.md", src, &NameMatcher::new("Setup").unwrap()).unwrap();
	assert_eq!(references.len(), 1);
	assert!(references[0].is_definition);
}

#[test]
fn markdown_heading_columns_preserve_indentation_and_utf8_byte_offsets() {
	let src = "##\u{2003}Café\r\n  # indented\r\n~~~md\r\n# fenced\r\n~~~\r\n\t## last";
	let hits = find_definitions("a.md", src, &NameMatcher::new("*").unwrap()).unwrap();
	assert_eq!(
		hits.iter().map(|h| (h.line, h.column)).collect::<Vec<_>>(),
		[(1, 5), (2, 2), (6, 1)]
	);
}

#[test]
fn svelte_symbols_resolve_in_script_blocks_at_file_coordinates() {
	let src = "<script>\n\tfunction greet() {\n\t\treturn \"hi\";\n\t}\n\n\tlet message = greet();\n</script>\n\n<h1>title</h1>\n";
	let hits = find_definitions("a.svelte", src, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 2);
	let references = find_references("a.svelte", src, &NameMatcher::new("greet").unwrap()).unwrap();
	assert_eq!(references.len(), 2);
	assert!(references.iter().any(|hit| hit.line == 2 && hit.is_definition));
	assert!(references.iter().any(|hit| hit.line == 6 && !hit.is_definition));

	let ts = "<script lang=\"ts\">\n\texport function load(): void {}\n</script>\n";
	let hits = find_definitions("a.svelte", ts, &NameMatcher::new("load").unwrap()).unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0].line, 2);
}

const WRAPPED_SOURCE: &str = "\
struct Pool;
impl Pool {
    cfg_x! {
        pub fn spawn(&self) {}
    }
}
cfg_rt! {
    pub fn f() {}
    cfg_net! {
        pub fn g() {}
    }
}
lazy_static! {
    static ref TABLE: u32 = make();
}
";

#[test]
fn items_inside_a_brace_macro_are_declarations_at_their_file_lines() {
	let find = |name: &str| find_definitions("a.rs", WRAPPED_SOURCE, &NameMatcher::new(name).unwrap()).unwrap();
	let spawn = find("spawn");
	assert_eq!(spawn.len(), 1);
	assert_eq!(spawn[0].line, 4);
	assert_eq!(spawn[0].breadcrumb.as_deref(), Some("impl Pool"));
	assert_eq!(find("f")[0].line, 8);
	// A wrapper inside a wrapper.
	assert_eq!(find("g")[0].line, 10);
	// The static a `lazy_static!`-shaped body declares is a real name.
	let table = find("TABLE");
	assert_eq!(table.len(), 1);
	assert_eq!(table[0].line, 14);

	let references = find_references("a.rs", WRAPPED_SOURCE, &NameMatcher::new("spawn").unwrap()).unwrap();
	assert!(references.iter().any(|hit| hit.line == 4 && hit.is_definition));
	assert_eq!(
		line_breadcrumbs("a.rs", WRAPPED_SOURCE).unwrap()[3].as_deref(),
		Some("impl Pool › fn spawn")
	);

	let names: Vec<String> = outline("a.rs", WRAPPED_SOURCE)
		.unwrap()
		.into_iter()
		.map(|item| item.name)
		.collect();
	for expected in ["spawn", "f", "g"] {
		assert!(names.iter().any(|name| name == expected), "{expected} in {names:?}");
	}
}

/// A definition and one use must survive both lookups, but only the binding is a definition.
fn check_symbol_pair(label: &str, src: &str, name: &str, declaration: usize, usage: usize) {
	let matcher = NameMatcher::new(name).unwrap();
	let defs = find_definitions(label, src, &matcher).unwrap();
	assert_eq!(
		defs.iter().map(|h| h.line).collect::<Vec<_>>(),
		[declaration],
		"{label}: {name}"
	);
	let refs = find_references(label, src, &matcher).unwrap();
	assert_eq!(
		refs.iter().map(|h| (h.line, h.is_definition)).collect::<Vec<_>>(),
		[(declaration, true), (usage, false)],
		"{label}: {name}"
	);
}

#[test]
fn symbol_parity_across_code_grammars() {
	for (ext, src, declaration, usage) in [
		("rs", "fn probe() {}\nfn run(){ probe(); } // probe", 1, 2),
		("py", "def probe(): pass\nprobe() # probe", 1, 2),
		("js", "function probe() {}\nprobe('probe');", 1, 2),
		("ts", "function probe() {}\nprobe(); // probe", 1, 2),
		("tsx", "function probe() {}\nprobe(); // probe", 1, 2),
		("svelte", "<script>function probe() {}\nprobe();</script>probe", 1, 2),
		("go", "package a\nfunc probe() {}\nfunc run(){ probe() } // probe", 2, 3),
		(
			"java",
			"class A { void probe() {}\nvoid run(){ probe(); } } // probe",
			1,
			2,
		),
		("rb", "def probe\nend\nprobe() # probe", 1, 3),
		("lua", "function probe() end\nprobe() -- probe", 1, 2),
		("swift", "func probe() {}\nprobe() // probe", 1, 2),
		("php", "<?php function probe() {}\nprobe(); // probe", 1, 2),
	] {
		check_symbol_pair(&format!("f.{ext}"), src, "probe", declaration, usage);
	}
}

#[test]
fn symbol_parity_bash_only_command_words() {
	check_symbol_pair(
		"f.sh",
		"my-probe() { :; }\nX=1 my-probe\necho my-probe 'my-probe' # my-probe\n",
		"my-probe",
		1,
		2,
	);
}

#[test]
fn symbol_parity_cpp_declarators_and_unions() {
	for label in ["f.c", "f.cpp"] {
		check_symbol_pair(
			label,
			"int *probe(void) {return 0;}\nvoid run(){ probe(); }",
			"probe",
			1,
			2,
		);
		let union = "union Probe { int x; };\nunion Probe *p;";
		check_symbol_pair(label, union, "Probe", 1, 2);
	}
	check_symbol_pair("f.cpp", "int Owner::probe() {\nreturn probe(); }", "probe", 1, 2);
}

#[test]
fn symbol_parity_js_binding_patterns() {
	let src = "const {key: [first, {nested = fallback}], plain, ...rest} = source;\nuse(first, nested, plain, rest);";
	for label in ["f.js", "f.ts", "f.tsx"] {
		for name in ["first", "nested", "plain", "rest"] {
			check_symbol_pair(label, src, name, 1, 2);
		}
		let all = find_definitions(label, src, &NameMatcher::new("*").unwrap()).unwrap();
		assert_eq!(all.len(), 4, "{label}: wildcard counts each binding");
		for name in ["key", "fallback", "source"] {
			let m = NameMatcher::new(name).unwrap();
			assert!(find_definitions(label, src, &m).unwrap().is_empty(), "{label}: {name}");
			let refs = find_references(label, src, &m).unwrap();
			assert_eq!(refs.len(), 1);
			assert!(!refs[0].is_definition);
		}
	}
}

#[test]
fn symbol_parity_go_repeated_bindings() {
	for declaration in ["var first, probe int", "const first, probe = 1, 2"] {
		let src = format!("package a\n{declaration}\nfunc run(){{ print(probe) }}");
		check_symbol_pair("f.go", &src, "probe", 2, 3);
	}
}

#[test]
fn symbol_parity_elixir_recursive_use_is_not_a_definition() {
	check_symbol_pair(
		"f.ex",
		"defmodule A do\n def probe(n) when n > 0 do\n probe(n-1) # probe\n end\nend",
		"probe",
		2,
		3,
	);
}

#[test]
fn symbol_parity_module_extensions() {
	for ext in ["cjs", "cts", "mts"] {
		check_symbol_pair(&format!("f.{ext}"), "function probe() {}\nprobe();", "probe", 1, 2);
	}
}

#[test]
fn symbol_parity_bash_quotes_in_command_position_only() {
	let src = r#"x(){ :; }
'x'
"x"
echo "x" 'x'
"${x}"
"#;
	let hits = find_references("a.sh", src, &NameMatcher::new("x").unwrap()).unwrap();
	assert_eq!(
		hits.iter().map(|h| (h.line, h.is_definition)).collect::<Vec<_>>(),
		[(1, true), (2, false), (3, false)]
	);
}

#[test]
fn navigation_forms_types_and_members() {
	for (label, src, name, def, usage) in [
		(
			"p.php",
			"<?php\nenum Probe { case Ready; }\n$x = Probe::Ready;",
			"Probe",
			2,
			3,
		),
		("p.java", "@interface Probe {}\n@Probe class C {}", "Probe", 1, 2),
		(
			"p.java",
			"enum State { Probe }\nclass C { State s = State.Probe; }",
			"Probe",
			1,
			2,
		),
		("p.swift", "typealias Probe = Int\nlet x: Probe = 1", "Probe", 1, 2),
		(
			"p.swift",
			"protocol S {\n func probe() -> Int\n}\nfunc run(_ s: any S) { _ = s.probe() }",
			"probe",
			2,
			4,
		),
		(
			"p.rs",
			"trait S {\n fn probe(&self);\n}\nfn run(s: &dyn S) { s.probe(); }",
			"probe",
			2,
			4,
		),
		(
			"p.rs",
			"enum E { Probe(u8) }\nfn run() { let _ = E::Probe(1); }",
			"Probe",
			1,
			2,
		),
		("p.go", "package p\ntype (\n Probe = int\n)\nvar x Probe", "Probe", 3, 5),
	] {
		check_symbol_pair(label, src, name, def, usage);
	}
}

#[test]
fn navigation_forms_lua_method_site_is_the_member_not_the_table() {
	for sep in [".", ":"] {
		let src = format!("function M.T{sep}probe() end\nM.T{sep}probe()");
		check_symbol_pair("p.lua", &src, "probe", 1, 2);
		for receiver in ["M", "T"] {
			assert!(find_references("p.lua", &src, &NameMatcher::new(receiver).unwrap())
				.unwrap()
				.iter()
				.all(|h| !h.is_definition));
		}
	}
}

#[test]
fn navigation_forms_elixir_module_aliases() {
	for (decl, call, name) in [
		("Probe", "Probe", "Probe"),
		("MyApp.Probe", "MyApp.Probe", "MyApp.Probe"),
		("Elixir.MyApp.Probe", "MyApp.Probe", "MyApp.Probe"),
	] {
		let src = format!("defmodule {decl} do\n def run(), do: :ok\nend\n{call}.run()\n# {name}\n");
		check_symbol_pair("p.ex", &src, name, 1, 4);
	}
}

#[test]
fn navigation_forms_python_assignments_and_explicit_import_aliases() {
	for (src, name) in [
		("Probe: int = source\nprint(Probe)", "Probe"),
		("a, [probe, *rest] = source\nprint(probe)", "probe"),
		("a = probe = source\nprint(probe)", "probe"),
		("import pkg.mod as probe\nprobe.run()", "probe"),
		("from math import sqrt as probe\nprobe(4)", "probe"),
	] {
		check_symbol_pair("p.py", src, name, 1, 2);
	}
	let src = "obj.probe = source\nitems[index] = value\nfrom mod import orig as local";
	for name in ["obj", "probe", "source", "items", "index", "value", "mod", "orig"] {
		assert!(
			find_definitions("p.py", src, &NameMatcher::new(name).unwrap())
				.unwrap()
				.is_empty(),
			"{name}"
		);
	}
}

#[test]
fn navigation_forms_js_parameters_bind_names_not_defaults_keys_or_types() {
	for label in ["p.js", "p.ts", "p.tsx"] {
		for src in [
			"function run(probe) {\n return probe; }",
			"const run = probe =>\n probe;",
			"function run({key: [probe = fallback]}, ...rest) {\n return probe; }",
		] {
			check_symbol_pair(label, src, "probe", 1, 2);
		}
		check_symbol_pair(label, "function run(\n  probe\n) {\n return probe; }", "probe", 2, 4);
		let src = "function a(probe) { return probe; }\nfunction b(probe) { return probe; }";
		let hits = find_references(label, src, &NameMatcher::new("probe").unwrap()).unwrap();
		assert_eq!(
			hits.iter().map(|h| h.is_definition).collect::<Vec<_>>(),
			[true, false, true, false]
		);
	}
	let src = "function run({key: probe = fallback}: Shape, optional?: Type) { return probe; }";
	for name in ["key", "fallback", "Shape", "Type"] {
		assert!(
			find_definitions("p.ts", src, &NameMatcher::new(name).unwrap())
				.unwrap()
				.is_empty(),
			"{name}"
		);
	}
	assert_eq!(
		find_definitions("p.ts", src, &NameMatcher::new("optional").unwrap())
			.unwrap()
			.len(),
		1
	);
}

#[test]
fn navigation_forms_typescript_overloads_include_signatures_and_implementation() {
	for label in ["p.ts", "p.tsx"] {
		for src in [
			"interface S { probe(): number }\nfunction run(s: S) { return s.probe(); }",
			"abstract class S { abstract probe(): number }\nfunction run(s: S) { return s.probe(); }",
		] {
			check_symbol_pair(label, src, "probe", 1, 2);
		}
		let src = "function probe(x: number): number;\nfunction probe(x: number) { return x; }\nprobe(4);";
		let m = NameMatcher::new("probe").unwrap();
		assert_eq!(
			find_definitions(label, src, &m)
				.unwrap()
				.iter()
				.map(|h| h.line)
				.collect::<Vec<_>>(),
			[1, 2]
		);
		assert_eq!(
			find_references(label, src, &m)
				.unwrap()
				.iter()
				.map(|h| (h.line, h.is_definition))
				.collect::<Vec<_>>(),
			[(1, true), (2, true), (3, false)]
		);
	}
}

#[test]
fn rust_audit_binding_definitions_and_uses() {
	for (src, def, usage) in [
		("fn run(items: Vec<u8>) { for Probe in items {\n drop(Probe); } }", 1, 2),
		(
			"fn run(arg: Option<u8>) { if let Some(Probe) = arg {\n drop(Probe); } }",
			1,
			2,
		),
		(
			"fn run(arg: Option<u8>) { match arg { Some(Probe) if allowed() => {\n drop(Probe); }, _ => {} } }",
			1,
			2,
		),
		("fn run() { let f = |Probe: u8|\n Probe; }", 1, 2),
		("fn run() { let f = |(Probe, _)|\n Probe; }", 1, 2),
		("trait Api { type Probe; }\nfn call<T: Api>(_: T::Probe) {}", 1, 2),
		("struct Row { Probe: u8 }\nfn read(row: Row) -> u8 { row.Probe }", 1, 2),
		("fn run(Probe: u8) {\n let _ = Probe; }", 1, 2),
		(
			"fn run(input: (u8,u8)) {\n let (_, Probe) = input;\n let _ = Probe; }",
			2,
			3,
		),
		("use std::fmt::{Debug as Probe};\nfn run<T: Probe>() {}", 1, 2),
		("fn run<Probe>() {\n let _: Option<Probe> = None; }", 1, 2),
		("fn run<const Probe: usize>() {\n let _ = [(); Probe]; }", 1, 2),
		(
			"fn run(s: Shape) {\n let Shape { field: Some((Probe, _)), .. } = s else { return; };\n drop(Probe); }",
			2,
			3,
		),
		(
			"fn run(s: Shape) {\n let Shape { ref Probe, .. } = s;\n drop(Probe); }",
			2,
			3,
		),
	] {
		check_symbol_pair("src/lib.rs", src, "Probe", def, usage);
	}
	let src = "use source::Original as Alias;\nfn run(arg: Shape) { let Shape { field: Option::Some(x), .. } = arg else { return; }; }";
	for name in ["source", "Original", "Shape", "field", "Option", "Some", "_"] {
		assert!(
			find_definitions("a.rs", src, &NameMatcher::new(name).unwrap())
				.unwrap()
				.is_empty(),
			"{name}"
		);
	}
}

const OWNED_PHP: &str = "<?php\nclass WsProxy {\n\tpublic static function authenticate() {}\n\tpublic function handle_open() {}\n\tpublic function handle_close() {}\n}\nclass Other {\n\tpublic function authenticate() {}\n}\n";

const OWNED_RUST: &str = "trait AiProvider {\n\tfn get_model_pricing(&self);\n}\nstruct OpenRouterProvider;\nimpl AiProvider for OpenRouterProvider {\n\tfn get_model_pricing(&self) {}\n}\nstruct Other;\nimpl AiProvider for Other {\n\tfn get_model_pricing(&self) {}\n}\n";

fn definition_lines(label: &str, src: &str, spec: &str) -> Vec<usize> {
	find_definitions(label, src, &NameMatcher::new(spec).unwrap())
		.unwrap()
		.iter()
		.map(|hit| hit.line)
		.collect()
}

#[test]
fn name_matcher_splits_owner_at_the_last_separator() {
	let bare = NameMatcher::new("flush").unwrap();
	assert_eq!(bare.owner(), None);
	assert_eq!(bare.name_spec(), "flush");

	let owned = NameMatcher::new("Store::flush").unwrap();
	assert_eq!(owned.owner(), Some("Store"));
	assert_eq!(owned.name_spec(), "flush");
	// The owner never takes part in the name test.
	assert!(owned.matches("flush"));
	assert!(!owned.matches("Store::flush"));
	assert!(!owned.is_wildcard());

	// Only the innermost owner segment counts.
	assert_eq!(NameMatcher::new("app::Store::flush").unwrap().owner(), Some("Store"));

	let wildcard = NameMatcher::new("Store::*").unwrap();
	assert_eq!(wildcard.owner(), Some("Store"));
	assert!(wildcard.is_wildcard());
	assert!(wildcard.matches("anything"));
}

#[test]
fn malformed_owner_qualified_names_are_errors() {
	for spec in ["::name", "Owner::", "::", "A::::b"] {
		let Err(message) = NameMatcher::new(spec) else {
			panic!("{spec:?} must be rejected");
		};
		assert!(message.contains("Owner::name"), "{spec:?}: {message}");
	}
}

#[test]
fn owner_qualified_php_definition_keeps_only_that_owners_member() {
	assert_eq!(definition_lines("a.php", OWNED_PHP, "WsProxy::authenticate"), [3]);
	assert_eq!(definition_lines("a.php", OWNED_PHP, "Other::authenticate"), [8]);
	// A bare name still finds every declaration of it.
	assert_eq!(definition_lines("a.php", OWNED_PHP, "authenticate"), [3, 8]);
}

#[test]
fn owner_qualified_wildcards_list_one_owners_members() {
	assert_eq!(definition_lines("a.php", OWNED_PHP, "WsProxy::*"), [3, 4, 5]);
	assert_eq!(definition_lines("a.php", OWNED_PHP, "WsProxy::handle_*"), [4, 5]);
	assert!(definition_lines("a.php", OWNED_PHP, "Other::handle_*").is_empty());
}

#[test]
fn a_wrong_or_missing_owner_gives_no_definition() {
	assert!(definition_lines("a.php", OWNED_PHP, "Nobody::authenticate").is_empty());
	// A top-level declaration has no owner to match.
	assert!(definition_lines("a.php", OWNED_PHP, "Other::WsProxy").is_empty());
	assert!(definition_lines("a.php", OWNED_PHP, "WsProxy::WsProxy").is_empty());
	assert!(definition_lines("a.md", "# Setup\n", "Docs::Setup").is_empty());
}

#[test]
fn owner_of_a_trait_impl_is_the_implementing_type() {
	assert_eq!(
		definition_lines("a.rs", OWNED_RUST, "OpenRouterProvider::get_model_pricing"),
		[6]
	);
	assert_eq!(definition_lines("a.rs", OWNED_RUST, "Other::get_model_pricing"), [10]);
	assert_eq!(
		definition_lines("a.rs", OWNED_RUST, "AiProvider::get_model_pricing"),
		[2]
	);
	assert!(definition_lines("a.rs", OWNED_RUST, "Missing::get_model_pricing").is_empty());
}

#[test]
fn references_with_an_owner_match_the_name_by_spelling() {
	let owned = find_references("a.php", OWNED_PHP, &NameMatcher::new("WsProxy::authenticate").unwrap()).unwrap();
	let bare = find_references("a.php", OWNED_PHP, &NameMatcher::new("authenticate").unwrap()).unwrap();
	assert_eq!(
		owned.iter().map(|hit| hit.line).collect::<Vec<_>>(),
		bare.iter().map(|hit| hit.line).collect::<Vec<_>>()
	);
	assert!(!owned.is_empty());
}

#[test]
fn svelte_script_blocks_apply_the_owner() {
	let src = "<script>\nclass A {\n\tgo() {}\n}\nclass B {\n\tgo() {}\n}\n</script>";
	assert_eq!(definition_lines("a.svelte", src, "go"), [3, 6]);
	assert_eq!(definition_lines("a.svelte", src, "A::go"), [3]);
	assert_eq!(definition_lines("a.svelte", src, "B::go"), [6]);
}
