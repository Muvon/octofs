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

//! Cross-module filesystem tool integration tests.

#[cfg(test)]
mod tests {
	use crate::mcp::fs::core::{execute_batch_edit, execute_view, execute_view_image};
	use crate::mcp::fs::execute_symbol;

	use crate::mcp::fs::remote::PathSource;
	use crate::mcp::McpToolCall;
	use serde_json::json;
	use tempfile::NamedTempFile;
	use tokio::fs;

	async fn create_test_file(content: &str) -> NamedTempFile {
		let temp_file = NamedTempFile::new().unwrap();
		fs::write(temp_file.path(), content).await.unwrap();
		temp_file
	}

	async fn create_test_rs_file(content: &str) -> NamedTempFile {
		// The outline mode dispatches on the extension, so outline tests need a
		// real .rs suffix — NamedTempFile::new() has a random one.
		let temp_file = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
		fs::write(temp_file.path(), content).await.unwrap();
		temp_file
	}

	#[tokio::test]
	async fn audited_invalid_utf8_is_not_a_permission_error() {
		let file = NamedTempFile::new().unwrap();
		fs::write(file.path(), [0xff]).await.unwrap();
		let call = McpToolCall::test_call("view", json!({"path": file.path(), "start": 1}));
		let message = execute_view(&call).await.unwrap_err().to_string();
		assert!(
			message.contains("UTF-8") && !message.contains("Permission denied"),
			"{message}"
		);
	}

	#[tokio::test]
	async fn view_image_path_is_served_as_an_image_and_never_as_text() {
		let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
		let file = tempfile::Builder::new().suffix(".png").tempfile().unwrap();
		fs::write(file.path(), png).await.unwrap();
		let call = McpToolCall::test_call("view", json!({ "path": file.path().to_string_lossy() }));
		let image = execute_view_image(&call).await.unwrap().expect("image block");
		assert_eq!(image.mime, "image/png");
		// The text path is what the server falls back to: on image bytes it must fail,
		// never render base64 or garbage as lines.
		assert!(execute_view(&call).await.is_err());

		let text = create_test_file("plain\n").await;
		let call = McpToolCall::test_call("view", json!({ "path": text.path().to_string_lossy() }));
		assert!(execute_view_image(&call).await.unwrap().is_none());
	}

	#[tokio::test]
	async fn shell_digest_spills_full_real_output_on_success_and_failure() {
		use crate::mcp::fs::digest::mod_tests::{COMPLETION_TIMEOUT, FIXTURES};
		use crate::mcp::fs::{background, digest, execute_shell_command};

		let root = tempfile::tempdir().unwrap();
		for fixture in &FIXTURES[..2] {
			let command = fixture.replay(root.path()).await;
			let mut call = McpToolCall::test_call("shell", json!({ "command": command }));
			call.workdir = root.path().to_path_buf();
			let cache = std::sync::Arc::new(crate::mcp::fs::delta::ViewCache::default());
			let (sender, receiver) = tokio::sync::oneshot::channel();
			let notify = Box::new(move |uri: String| {
				sender.send(uri).unwrap();
			});
			let result = crate::mcp::request_ctx::with_request_context(
				Some(cache.clone()),
				execute_shell_command(&call, Some(notify)),
			)
			.await;
			let text = match result {
				Ok(outcome) => {
					if let Some(uri) = outcome.resource_uri {
						// PowerShell startup can exceed the test foreground window.
						let completed = tokio::time::timeout(COMPLETION_TIMEOUT, receiver)
							.await
							.unwrap()
							.unwrap();
						assert_eq!(completed, uri);
						let view = background::read(background::job_id_from_uri(&uri).unwrap()).unwrap();
						assert_eq!(view.status, background::JobStatus::Exited(fixture.exit_code));
						assert!(!view.truncated);
						view.output
					} else {
						assert_eq!(fixture.exit_code, 0);
						outcome.text
					}
				}
				Err(error) => {
					assert_ne!(fixture.exit_code, 0);
					let text = error.to_string();
					assert!(text.starts_with(&format!("Command failed with exit code {}\n\n", fixture.exit_code)));
					text
				}
			};
			assert!(text.contains("\n\nstderr:\n"), "stream label retained");
			let (_, marker) = text.rsplit_once("\n[digest: ").expect("digest marker");
			let (_, path) = marker.split_once(" — full output: ").unwrap();
			let path = path.strip_suffix(']').unwrap();
			let (stdout, stderr) = fixture.cleaned();
			assert_eq!(
				fs::read_to_string(path).await.unwrap(),
				digest::join_streams(&stdout, &stderr)
			);
			let expected = digest::digest(&stdout, &stderr, std::path::Path::new(path)).unwrap();
			assert!(text.ends_with(&expected));
			let view_call = McpToolCall::test_call("view", json!({ "path": path }));
			let view = crate::mcp::request_ctx::with_request_context(Some(cache), execute_view(&view_call))
				.await
				.expect("view full spill");
			assert!(view.contains("test passing_test_number_000 ... ok"));
			fs::remove_file(path).await.unwrap();
		}
	}

	// Composite line id "N:hh" for line `n` (1-indexed) of `content` — what a view
	// of that content would render as the id prefix.
	fn lid(content: &str, n: usize) -> String {
		let lines: Vec<&str> = content.lines().collect();
		crate::utils::line_hash::line_id(n, lines[n - 1])
	}

	// Full rendered view line "N:hh text" for line text `s` at position `n`.
	fn idl(n: usize, s: &str) -> String {
		format!("{} {}", crate::utils::line_hash::line_id(n, s), s)
	}

	#[tokio::test]
	async fn test_batch_edit_stale_id_rejected_with_fresh_context() {
		// Ids are captured against the ORIGINAL content, then the file changes
		// externally — the edit must fail per-target with a self-healing error.
		let original = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let stale_id = lid(original, 2); // id of "beta"

		fs::write(temp_file.path(), "alpha\nCHANGED\ngamma\n").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": stale_id,
					"content": "REPLACED"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		assert!(err.contains("does not match"), "got: {err}");
		// The error carries the fresh content and its current id — retargetable
		// without a re-view.
		assert!(err.contains("CHANGED"), "fresh content shown: {err}");
		let changed = "alpha\nCHANGED\ngamma\n";
		assert!(err.contains(&lid(changed, 2)), "fresh id shown: {err}");

		// Nothing was applied.
		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "alpha\nCHANGED\ngamma\n");

		// str_replace is content-addressed — it still works after external changes.
		crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), "CHANGED", "BETA", false)
			.await
			.unwrap();
		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "alpha\nBETA\ngamma\n");
	}

	#[tokio::test]
	async fn test_batch_edit_stale_id_reports_moved_content() {
		// The target line's content moved down; the stale error must point at the
		// new location by hash.
		let original = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let stale_id = lid(original, 2); // id of "beta" at line 2

		let shifted = "alpha\nINSERTED\nbeta\ngamma\n";
		fs::write(temp_file.path(), shifted).await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": stale_id,
					"content": "REPLACED"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		assert!(err.contains("does not match"), "got: {err}");
		assert!(err.contains(&lid(shifted, 3)), "moved location shown: {err}");
	}

	fn batch_edit_call(path: &str, operations: serde_json::Value) -> McpToolCall {
		McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({ "path": path, "operations": operations }),
		}
	}

	#[tokio::test]
	async fn test_batch_edit_id_from_before_an_earlier_edit_above_still_resolves() {
		// Two edits sent with ids from the same view: the first inserts above the
		// second's target, so the second's id is one line off but names unchanged content.
		let original = "alpha\nbeta\ngamma\ndelta\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();

		execute_batch_edit(&batch_edit_call(
			&path,
			json!([{ "operation": "insert", "start": lid(original, 1), "content": "NEW" }]),
		))
		.await
		.unwrap();

		execute_batch_edit(&batch_edit_call(
			&path,
			json!([{ "operation": "replace", "start": lid(original, 3), "end": lid(original, 4), "content": "TAIL" }]),
		))
		.await
		.unwrap();

		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "alpha\nNEW\nbeta\nTAIL\n");
	}

	#[tokio::test]
	async fn test_batch_edit_id_from_two_edits_back_still_resolves() {
		let original = "alpha\nbeta\ngamma\ndelta\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();

		for content in ["ONE", "TWO"] {
			execute_batch_edit(&batch_edit_call(
				&path,
				json!([{ "operation": "insert", "start": 0, "content": content }]),
			))
			.await
			.unwrap();
		}

		execute_batch_edit(&batch_edit_call(
			&path,
			json!([{ "operation": "insert", "start": lid(original, 4), "content": "END" }]),
		))
		.await
		.unwrap();

		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "TWO\nONE\nalpha\nbeta\ngamma\ndelta\nEND\n");
	}

	#[tokio::test]
	async fn test_batch_edit_id_of_a_line_an_earlier_edit_changed_stays_stale() {
		let original = "alpha\nbeta\ngamma\ndelta\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();

		execute_batch_edit(&batch_edit_call(
			&path,
			json!([{ "operation": "replace", "start": lid(original, 3), "content": "CHANGED\nMORE" }]),
		))
		.await
		.unwrap();

		// "gamma" is gone, and a range reaching into the change is not what the caller saw.
		for (start, end) in [(3, 3), (2, 4), (3, 4)] {
			let err = execute_batch_edit(&batch_edit_call(
				&path,
				json!([{ "operation": "replace", "start": lid(original, start), "end": lid(original, end), "content": "X" }]),
			))
			.await
			.unwrap_err()
			.to_string();
			assert!(err.contains("stale or invalid targets"), "{start}..{end}: {err}");
		}

		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "alpha\nbeta\nCHANGED\nMORE\ndelta\n");
	}

	#[tokio::test]
	async fn test_batch_edit_id_two_versions_place_differently_stays_stale() {
		// Line 3 is "dup" in both earlier versions, but a different "dup" each time:
		// the id cannot say which one the caller meant.
		let original = "a\ndup\ndup\nz\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();

		for content in ["top", "top2"] {
			execute_batch_edit(&batch_edit_call(
				&path,
				json!([{ "operation": "insert", "start": 0, "content": content }]),
			))
			.await
			.unwrap();
		}

		let err = execute_batch_edit(&batch_edit_call(
			&path,
			json!([{ "operation": "replace", "start": lid(original, 3), "content": "X" }]),
		))
		.await
		.unwrap_err()
		.to_string();
		assert!(err.contains("stale or invalid targets"), "got: {err}");

		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "top2\ntop\na\ndup\ndup\nz\n");
	}

	#[tokio::test]
	async fn test_view_missing_path_names_what_exists_nearby() {
		let dir = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(dir.path().join("src/core")).unwrap();
		std::fs::write(dir.path().join("src/core/state.rs"), "x\n").unwrap();

		let view = |path: &str| McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path }),
		};

		let wrong_dir = execute_view(&view("src/util/state.rs")).await.unwrap_err().to_string();
		assert!(
			wrong_dir.starts_with("Path not found: src/util/state.rs (resolved to "),
			"got: {wrong_dir}"
		);
		assert!(
			wrong_dir.contains("nearest existing directory: src"),
			"got: {wrong_dir}"
		);
		assert!(
			wrong_dir.contains("same name elsewhere: src/core/state.rs"),
			"got: {wrong_dir}"
		);

		let no_such_name = execute_view(&view("missing.rs")).await.unwrap_err().to_string();
		assert!(
			no_such_name.ends_with("; nearest existing directory: ."),
			"got: {no_such_name}"
		);
	}

	#[tokio::test]
	async fn test_batch_edit_reports_both_stale_endpoints_at_once() {
		// A replace whose start AND end ids are both wrong must report both in one
		// error; reporting only the first costs the caller a second failed round.
		let content = "alpha\nbeta\ngamma\ndelta\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		// Line numbers paired with a neighbour's hash — the slip seen in the wild.
		let wrong_start = format!("2:{}", crate::utils::line_hash::line_hash("alpha"));
		let wrong_end = format!("3:{}", crate::utils::line_hash::line_hash("delta"));

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path.clone(),
				"operations": [{
					"operation": "replace",
					"start": wrong_start.as_str(),
					"end": wrong_end.as_str(),
					"content": "REPLACED"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		assert!(err.contains(&format!("\"{wrong_start}\"")), "start reported: {err}");
		assert!(err.contains(&format!("\"{wrong_end}\"")), "end reported: {err}");
		assert!(err.contains(&path), "file named: {err}");
		assert_eq!(fs::read_to_string(temp_file.path()).await.unwrap(), content);
	}

	#[tokio::test]
	async fn test_file_lock_map_is_bounded() {
		use crate::mcp::fs::text_editing;

		// Acquire (and immediately drop) far more locks than the sweep threshold —
		// dead entries must be evicted instead of accumulating forever.
		for i in 0..1200 {
			let p = std::env::temp_dir().join(format!("octofs_lock_bound_test_{i}"));
			let lock = text_editing::acquire_file_lock(&PathSource::from(&p)).await.unwrap();
			drop(lock);
		}
		let len = text_editing::file_lock_map_len();
		assert!(len < 1200, "lock map not swept: {len} entries");
	}

	// Helper: run a single-replace batch_edit (targets given as line numbers,
	// converted to composite ids the way a model would copy them from view output)
	// and assert file content
	async fn test_batch_replace(content: &str, start_line: usize, end_line: usize, new_str: &str, expected: &str) {
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, start_line), "end": lid(content, end_line),
					"content": new_str
				}]
			}),
		};
		execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, expected, "Content mismatch");
	}

	#[tokio::test]
	async fn test_replace_single_line() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"REPLACED",
			"line 1\nREPLACED\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_multiple_lines() {
		test_batch_replace(
			"line 1\nline 2\nline 3\nline 4\n",
			2,
			3,
			"SINGLE REPLACEMENT",
			"line 1\nSINGLE REPLACEMENT\nline 4\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_with_multiline_content() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"FIRST\nSECOND",
			"line 1\nFIRST\nSECOND\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_first_line() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			1,
			1,
			"NEW FIRST",
			"NEW FIRST\nline 2\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_last_line() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			3,
			3,
			"NEW LAST",
			"line 1\nline 2\nNEW LAST\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_all_lines() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			1,
			3,
			"EVERYTHING REPLACED",
			"EVERYTHING REPLACED\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_no_final_newline() {
		test_batch_replace("line 1\nline 2\nline 3", 2, 2, "REPLACED", "line 1\nREPLACED\nline 3").await;
	}

	#[tokio::test]
	async fn test_replace_crlf_line_endings() {
		// CRLF files keep their line endings after a batch_edit
		test_batch_replace(
			"line 1\r\nline 2\r\nline 3\r\n",
			2,
			2,
			"REPLACED",
			"line 1\r\nREPLACED\r\nline 3\r\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_empty_content_deletes_lines() {
		// Empty content removes the targeted lines entirely
		test_batch_replace("line 1\nline 2\nline 3\n", 2, 2, "", "line 1\nline 3\n").await;
	}

	#[tokio::test]
	async fn test_replace_single_line_file() {
		test_batch_replace("only line", 1, 1, "REPLACED", "REPLACED").await;
	}

	#[tokio::test]
	async fn test_replace_unicode() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"🚀 Hello 世界 🎉",
			"line 1\n🚀 Hello 世界 🎉\nline 3\n",
		)
		.await;
	}
	#[tokio::test]
	async fn test_replace_special_chars() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"!@#$%^&*()[]{} ;':\",./<>?",
			"line 1\n!@#$%^&*()[]{} ;':\",./<>?\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_content_with_quotes() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"\"quoted value\"",
			"line 1\n\"quoted value\"\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_content_with_tabs() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"\tindented line",
			"line 1\n\tindented line\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_content_with_embedded_newlines() {
		test_batch_replace(
			"line 1\nline 2\nline 3\n",
			2,
			2,
			"hello\nworld\ntest",
			"line 1\nhello\nworld\ntest\nline 3\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_replace_no_false_positive_on_structural_noise() {
		// Lines that are pure structural noise (}, );, ], etc.) must NOT trigger
		// duplicate detection even when they appear at the boundary of the range.
		let content = "fn foo() {\n\tlet x = 1;\n}\nfn bar() {\n\tlet y = 2;\n}\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 4), "end": lid(content, 6),
					// First line of content is `}` — same as line 3 (just before range).
					// Must NOT be blocked because `}` is structural noise.
					"content": "}\nfn bar() {\n\tlet y = 99;\n}"
				}]
			}),
		};
		execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "fn foo() {\n\tlet x = 1;\n}\n}\nfn bar() {\n\tlet y = 99;\n}\n");
	}

	#[tokio::test]
	async fn test_replace_compound_closer_is_not_noise() {
		// `});` is a compound closer — NOT structural noise. At a range boundary it is a
		// repeated neighbour line, so it is dropped from the content, not written twice.
		let content = "foo(\n\tbar(),\n});\nbaz();\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 4), "end": lid(content, 4),
					// First content line is `});` — same as line 3 (just before the range).
					"content": "});\nnew_baz();"
				}]
			}),
		};
		execute_batch_edit(&call).await.unwrap();
		let actual = tokio::fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "foo(\n\tbar(),\n});\nnew_baz();\n");
	}

	#[tokio::test]
	async fn test_replace_drops_a_line_repeating_the_one_before_the_range() {
		// The first content line repeats the line just before the range: it is context the
		// caller sent along, so it is dropped and the edit applied, with a note saying so.
		let content = "line 1\nline 2\nline 3\nline 4\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 3), "end": lid(content, 4),
					"content": "line 2\nnew line 3\nnew line 4"
				}]
			}),
		};
		let hints = crate::mcp::request_ctx::with_request_context(None, async {
			execute_batch_edit(&call).await.unwrap();
			crate::mcp::request_ctx::drain_hints()
		})
		.await;
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nnew line 3\nnew line 4\n");
		assert!(
			hints
				.iter()
				.any(|hint| hint.starts_with("op 0: dropped the first line") && hint.contains("line 2")),
			"{hints:?}"
		);
	}

	#[tokio::test]
	async fn test_replace_drops_a_line_repeating_the_one_after_the_range() {
		// The last content line repeats the line just after the range.
		let content = "line 1\nline 2\nline 3\nline 4\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 1), "end": lid(content, 2),
					"content": "new line 1\nnew line 2\nline 3"
				}]
			}),
		};
		let hints = crate::mcp::request_ctx::with_request_context(None, async {
			execute_batch_edit(&call).await.unwrap();
			crate::mcp::request_ctx::drain_hints()
		})
		.await;
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "new line 1\nnew line 2\nline 3\nline 4\n");
		assert!(
			hints
				.iter()
				.any(|hint| hint.starts_with("op 0: dropped the last line") && hint.contains("line 3")),
			"{hints:?}"
		);
	}

	#[tokio::test]
	async fn test_replace_rejects_content_that_only_repeats_a_neighbour() {
		// Nothing would be left after dropping the repeat: deleting the range or keeping it
		// is a guess, so the call fails and the file stays as it was.
		let content = "line 1\nline 2\nline 3\nline 4\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 3), "end": lid(content, 3),
					"content": "line 2"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		assert!(err.contains("content only repeats the line next to the range"), "{err}");
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	#[tokio::test]
	async fn test_replace_no_false_duplicate_warning() {
		// Genuinely different content must not be blocked
		let content = "line 1\nline 2\nline 3\nline 4\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 2), "end": lid(content, 3),
					"content": "new line 2\nnew line 3"
				}]
			}),
		};
		let text = execute_batch_edit(&call).await.unwrap();
		// Diff is returned as the result string
		assert!(!text.is_empty());
	}

	// ── Insert duplicate-detection tests ────────────────────────────────────────

	#[tokio::test]
	async fn test_insert_single_line_duplicate_blocked() {
		// Inserting a single non-noise line that already exists immediately after
		// the insert point must be rejected.
		// File: line 1 / line 2 / line 3
		// Insert after line 1: "line 2"  →  would duplicate existing line 2.
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "insert",
					"start": lid(content, 1),
					"content": "line 2"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err();
		assert!(
			err.to_string().contains("Duplicate line detected"),
			"single-line insert duplicate must be blocked: {}",
			err
		);
		// File must be unchanged
		let actual = tokio::fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	#[tokio::test]
	async fn test_insert_single_line_noise_allowed() {
		// A single structural-noise line (}) inserted where } already follows
		// must NOT be blocked — noise is exempt from single-line checks.
		let content = "fn foo() {\n\tlet x = 1;\n}\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "insert",
					"start": lid(content, 2),
					"content": "}"
				}]
			}),
		};
		execute_batch_edit(&call).await.unwrap();
	}

	#[tokio::test]
	async fn test_insert_multi_line_duplicate_blocked() {
		// Inserting ≥2 lines that already exist verbatim immediately after the
		// insert point must be rejected — no noise exemption for multi-line blocks.
		// File: line 1 / line 2 / line 3 / line 4
		// Insert after line 1: "line 2\nline 3"  →  duplicates lines 2-3.
		let content = "line 1\nline 2\nline 3\nline 4\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "insert",
					"start": lid(content, 1),
					"content": "line 2\nline 3"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err();
		assert!(
			err.to_string().contains("Duplicate block detected"),
			"multi-line insert duplicate must be blocked: {}",
			err
		);
		// File must be unchanged
		let actual = tokio::fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	#[tokio::test]
	async fn test_insert_multi_line_noise_block_blocked() {
		// Even a block of pure structural noise (≥2 lines) that already exists
		// verbatim must be blocked — no noise exemption for multi-line blocks.
		// File: fn foo() { / } / } / end
		// Insert after line 1: "}\n}"  →  duplicates lines 2-3.
		let content = "fn foo() {\n}\n}\nend\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "insert",
					"start": lid(content, 1),
					"content": "}\n}"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err();
		assert!(
			err.to_string().contains("Duplicate block detected"),
			"multi-line noise block insert duplicate must be blocked: {}",
			err
		);
		let actual = tokio::fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	#[tokio::test]
	async fn test_insert_multi_line_new_content_allowed() {
		// A multi-line insert with genuinely new content must succeed.
		let content = "line 1\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "insert",
					"start": lid(content, 1),
					"content": "line 2a\nline 2b"
				}]
			}),
		};
		execute_batch_edit(&call).await.unwrap();
		let actual = tokio::fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2a\nline 2b\nline 3\n");
	}

	// ── End insert duplicate-detection tests ─────────────────────────────────

	#[tokio::test]
	async fn test_replace_diff_output_present() {
		// batch_edit must return a diff with fresh line ids so the AI can verify
		// the edit and chain follow-ups without re-viewing
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 2), "end": lid(content, 2),
					"content": "REPLACED"
				}]
			}),
		};
		let diff = execute_batch_edit(&call).await.unwrap();
		let removed = format!("-{} (1 line)", lid(content, 2));
		assert!(diff.contains(&removed), "diff must show removed line: {diff}");
		let new_content = "line 1\nREPLACED\nline 3\n";
		let added = format!("+{} REPLACED", lid(new_content, 2));
		assert!(diff.contains(&added), "diff must show added line with fresh id: {diff}");
	}

	#[tokio::test]
	async fn test_edits_collapse_removed_lines_and_report_shift() {
		// batch_edit: 2 lines -> 4 (+2) and one inserted line after line 5 (+1, cumulative +3).
		let content = "l1\nl2\nl3\nl4\nl5\nl6\nl7\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [
					{"operation": "replace", "start": lid(content, 2), "end": lid(content, 3), "content": "a\nb\nc\nd"},
					{"operation": "insert", "start": lid(content, 5), "content": "x"}
				]
			}),
		};
		let diff = execute_batch_edit(&call).await.unwrap();
		let removed = format!("-{}..{} (2 lines)", lid(content, 2), lid(content, 3));
		assert!(diff.contains(&removed), "collapsed removal: {diff}");
		assert!(!diff.contains(" l2"), "removed content is not echoed: {diff}");
		let note = format!(
			"shift: lines after {} +2, after {} +3",
			lid(content, 3),
			lid(content, 5)
		);
		assert!(diff.ends_with(&note), "shift note: {diff}");
		assert_eq!(
			fs::read_to_string(temp_file.path()).await.unwrap(),
			"l1\na\nb\nc\nd\nl4\nl5\nx\nl6\nl7\n"
		);

		// str_replace: 1 line -> 3 (+2); no note when nothing follows the edit.
		let content = "one\ntwo\nthree\n";
		let temp_file = create_test_file(content).await;
		let source = PathSource::from(temp_file.path());
		let diff = crate::mcp::fs::text_editing::str_replace_spec(&source, "two", "2a\n2b\n2c", false)
			.await
			.unwrap();
		assert!(diff.contains(&format!("-{} (1 line)", lid(content, 2))), "{diff}");
		assert!(
			diff.ends_with(&format!("shift: lines after {} +2", lid(content, 2))),
			"{diff}"
		);
		let diff = crate::mcp::fs::text_editing::str_replace_spec(&source, "three", "3a\n3b", false)
			.await
			.unwrap();
		assert!(!diff.contains("shift:"), "nothing follows the last line: {diff}");
	}

	#[tokio::test]
	async fn test_replace_plain_number_rejected() {
		// Replace targets must be verifiable line ids — bare numbers are refused
		// with guidance (they carry no content hash to verify against).
		let temp_file = create_test_file("line 1\nline 2\nline 3\n").await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": 2, "end": 2,
					"content": "NEW"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		assert!(err.contains("line ids"), "got: {err}");
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nline 3\n");
	}

	// ========== STR_REPLACE TESTS ==========

	async fn test_str_replace(content: &str, old_str: &str, new_str: &str, expected: &str) {
		let temp_file = create_test_file(content).await;

		crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), old_str, new_str, false)
			.await
			.unwrap();

		// Check file content
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, expected, "Content mismatch");
	}

	#[tokio::test]
	async fn test_str_replace_basic() {
		test_str_replace(
			"Hello world\nThis is a test\nGoodbye universe",
			"world",
			"universe",
			"Hello universe\nThis is a test\nGoodbye universe",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_mid_line_diff_shows_final_lines() {
		// A match that starts or ends mid-line rewrites whole lines: each `+` line must
		// show the final line its fresh id belongs to, not the fragment that was sent.
		let temp_file = create_test_file("let a = 1;\nlet b = 2;\nlet c = 3;\n").await;
		let diff = crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"1;\nlet b",
			"10;\nlet bb",
			false,
		)
		.await
		.unwrap();
		let after = "let a = 10;\nlet bb = 2;\nlet c = 3;\n";
		assert_eq!(fs::read_to_string(temp_file.path()).await.unwrap(), after);
		assert!(diff.contains(&format!("+{} let a = 10;\n", lid(after, 1))), "{diff}");
		assert!(diff.contains(&format!("+{} let bb = 2;\n", lid(after, 2))), "{diff}");
	}

	#[tokio::test]
	async fn test_str_replace_diff_collapses_long_exact_replacement() {
		// An exact match writes the sent text verbatim, so a long block echoes its first
		// and last line and the middle as its fresh id range, like batch_edit.
		let temp_file = create_test_file("a\nb\nc\n").await;
		let source = PathSource::from(temp_file.path());
		let diff = crate::mcp::fs::text_editing::str_replace_spec(&source, "b", "B1\nB2\nB3\nB4\nB5", false)
			.await
			.unwrap();
		let id = crate::utils::line_hash::line_id;
		assert!(diff.contains(&format!("+{}\n", idl(2, "B1"))), "{diff}");
		assert!(
			diff.contains(&format!("+{}..{} (3 lines as sent)\n", id(3, "B2"), id(5, "B4"))),
			"{diff}"
		);
		assert!(diff.contains(&format!("+{}\n", idl(6, "B5"))), "{diff}");
		assert!(!diff.contains(" B3"), "middle lines are not echoed: {diff}");

		// A short replacement is echoed whole.
		let diff = crate::mcp::fs::text_editing::str_replace_spec(&source, "c", "C1\nC2", false)
			.await
			.unwrap();
		assert!(diff.contains(&format!("+{}\n", idl(7, "C1"))), "{diff}");
		assert!(diff.contains(&format!("+{}", idl(8, "C2"))), "{diff}");
	}

	#[tokio::test]
	async fn test_str_replace_multiline_old() {
		test_str_replace(
			"line 1\nline 2\nline 3\nline 4",
			"line 2\nline 3",
			"REPLACED",
			"line 1\nREPLACED\nline 4",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_multiline_new() {
		test_str_replace(
			"line 1\nREPLACE_ME\nline 3",
			"REPLACE_ME",
			"new line 1\nnew line 2",
			"line 1\nnew line 1\nnew line 2\nline 3",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_with_quotes() {
		test_str_replace(
			"let x = \"old_value\";",
			"\"old_value\"",
			"\"new_value\"",
			"let x = \"new_value\";",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_with_actual_newlines() {
		// Test replacing content that contains actual newlines
		test_str_replace(
			"hello\nworld\ntest",
			"hello\nworld",
			"goodbye\nuniverse",
			"goodbye\nuniverse\ntest",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_with_literal_backslash_n() {
		// Test replacing literal \n characters (not actual newlines)
		test_str_replace(
			"hello\\nworld\\ntest",
			"hello\\nworld",
			"goodbye\\nuniverse",
			"goodbye\\nuniverse\\ntest",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_with_tabs() {
		test_str_replace(
			"function() {\n\told_code();\n}",
			"\told_code();",
			"\tnew_code();\n\tmore_code();",
			"function() {\n\tnew_code();\n\tmore_code();\n}",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_with_special_chars() {
		test_str_replace("regex = /[a-z]+/g;", "/[a-z]+/g", "/[A-Z]+/i", "regex = /[A-Z]+/i;").await;
	}

	#[tokio::test]
	async fn test_str_replace_with_unicode() {
		test_str_replace("Hello 世界! 🚀", "世界", "Universe", "Hello Universe! 🚀").await;
	}

	#[tokio::test]
	async fn test_str_replace_windows_line_endings() {
		test_str_replace(
			"line 1\r\nline 2\r\nline 3\r\n",
			"line 2",
			"REPLACED",
			"line 1\r\nREPLACED\r\nline 3\r\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_crlf_multiline_old_str() {
		// Regression: a multi-line old_str with \n endings on a CRLF file used to
		// fuzzy-"match", write the file back unchanged, and report success.
		test_str_replace(
			"line 1\r\nline 2\r\nline 3\r\nline 4\r\n",
			"line 2\nline 3",
			"REPLACED",
			"line 1\r\nREPLACED\r\nline 4\r\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_crlf_fuzzy_preserves_endings() {
		// Fuzzy (whitespace-normalized) path on a CRLF file must apply for real
		// and keep the endings.
		let temp_file = create_test_file("fn hello() {\r\n    let x = 1;\r\n}\r\n").await;

		crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"fn hello() {\n\tlet x = 1;\n}",
			"fn hello() {\n    let x = 2;\n}",
			false,
		)
		.await
		.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "fn hello() {\r\n    let x = 2;\r\n}\r\n");
	}

	#[tokio::test]
	async fn test_str_replace_preserves_mixed_line_endings() {
		let original = "alpha\nbeta\r\ngamma\ndelta\r\nepsilon\n";
		let temp_file = create_test_file(original).await;

		crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), "gamma", "GAMMA", false)
			.await
			.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\nbeta\r\nGAMMA\ndelta\r\nepsilon\n");
		assert_eq!(actual.matches("\r\n").count(), original.matches("\r\n").count());
	}

	#[tokio::test]
	async fn test_str_replace_keeps_all_crlf() {
		test_str_replace(
			"alpha\r\nbeta\r\ngamma\r\n",
			"beta",
			"BETA",
			"alpha\r\nBETA\r\ngamma\r\n",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_keeps_pure_lf() {
		let temp_file = create_test_file("alpha\nbeta\ngamma\n").await;
		crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), "beta", "BETA", false)
			.await
			.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\nBETA\ngamma\n");
		assert!(!actual.contains('\r'));
	}

	#[tokio::test]
	async fn test_str_replace_strips_final_cr_from_new_str() {
		test_str_replace("alpha\nbeta\ngamma\n", "beta", "BETA\r", "alpha\nBETA\ngamma\n").await;
	}

	#[tokio::test]
	async fn test_str_replace_replace_all() {
		let temp_file = create_test_file("foo(a)\nbar()\nfoo(b)\nbaz()\nfoo(c)\n").await;

		let result =
			crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), "foo(", "qux(", true)
				.await
				.unwrap();

		assert!(result.contains("Replaced 3 occurrences"), "got: {result}");
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "qux(a)\nbar()\nqux(b)\nbaz()\nqux(c)\n");
		// Landing sites carry fresh line ids
		let after = "qux(a)\nbar()\nqux(b)\nbaz()\nqux(c)\n";
		assert!(result.contains(&lid(after, 1)), "site ids: {result}");
		assert!(result.contains(&lid(after, 3)), "site ids: {result}");
		assert!(result.contains(&lid(after, 5)), "site ids: {result}");
	}

	#[tokio::test]
	async fn test_str_replace_multiple_matches_suggests_replace_all() {
		let temp_file = create_test_file("x foo x foo x\n").await;

		let err =
			crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), "foo", "bar", false)
				.await
				.unwrap_err();

		assert!(
			err.to_string().contains("replace_all"),
			"error should suggest replace_all: {err}"
		);
	}

	#[tokio::test]
	async fn test_str_replace_escaped_literal_recovery() {
		// old_str arrives double-escaped (literal backslash-n); the unescaped form
		// matches uniquely and is applied instead of erroring.
		let temp_file = create_test_file("alpha\nbeta\ngamma\n").await;

		crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"alpha\\nbeta",
			"ALPHA\\nBETA",
			false,
		)
		.await
		.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "ALPHA\nBETA\ngamma\n");
	}

	#[tokio::test]
	async fn test_str_replace_escaped_tab_recovery() {
		let temp_file = create_test_file("key:\tvalue\nother\n").await;

		crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"key:\\tvalue",
			"key:\\tNEW",
			false,
		)
		.await
		.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "key:\tNEW\nother\n");
	}

	#[tokio::test]
	async fn test_str_replace_complex_code() {
		let old_code = "fn old_function() {\n    println!(\"old\");\n}";
		let new_code = "fn new_function() {\n    println!(\"new\");\n    return 42;\n}";

		test_str_replace(
			"// Some comment\nfn old_function() {\n    println!(\"old\");\n}\n// End",
			old_code,
			new_code,
			"// Some comment\nfn new_function() {\n    println!(\"new\");\n    return 42;\n}\n// End",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_with_control_chars() {
		test_str_replace(
			"data\x00null\x01control",
			"\x00null\x01",
			"\x02new\x03",
			"data\x02new\x03control",
		)
		.await;
	}

	#[tokio::test]
	async fn test_str_replace_error_no_match() {
		let temp_file = create_test_file("Hello world").await;

		let err = crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"not_found",
			"replacement",
			false,
		)
		.await
		.unwrap_err();

		// Should return error for no match
		assert!(
			err.to_string().contains("No exact match found"),
			"Should contain no match error message, got: {}",
			err
		);
	}

	#[tokio::test]
	async fn test_str_replace_error_multiple_matches() {
		let temp_file = create_test_file("test test test").await;

		let err = crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"test",
			"replacement",
			false,
		)
		.await
		.unwrap_err();

		// Should return error for multiple matches
		assert!(
			err.to_string().contains("Found 3 matches"),
			"Should contain multiple matches error message"
		);
	}

	#[tokio::test]
	async fn test_str_replace_byte_level_verification() {
		let temp_file = create_test_file("hello\nworld\ntest").await;

		// Replace with content containing actual newlines
		crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"world",
			"new\nline",
			false,
		)
		.await
		.unwrap();

		// Read and verify byte content
		let actual_bytes = fs::read(temp_file.path()).await.unwrap();
		let expected_bytes = b"hello\nnew\nline\ntest";

		assert_eq!(actual_bytes, expected_bytes, "Byte-level content mismatch");

		// Verify the newline characters are actual newlines (byte value 10)
		assert_eq!(actual_bytes[5], 10u8, "First newline should be byte 10");
		assert_eq!(actual_bytes[9], 10u8, "Second newline should be byte 10");
		assert_eq!(actual_bytes[14], 10u8, "Third newline should be byte 10");
	}

	#[tokio::test]
	async fn test_list_files_basic_functionality() {
		use crate::mcp::fs::directory::list_directory;
		use std::fs;
		use tempfile::TempDir;

		// Create a temporary directory with many files
		let temp_dir = TempDir::new().unwrap();
		let temp_path = temp_dir.path();

		// Create 30 test files
		for i in 1..=30 {
			let file_path = temp_path.join(format!("test_file_{:02}.txt", i));
			fs::write(&file_path, format!("Content of file {}", i)).unwrap();
		}

		// Test basic file listing functionality
		let call = McpToolCall {
			tool_name: "view".to_string(),
			parameters: json!({
				"directory": temp_path.to_str().unwrap(),
				"pattern": "*.txt"
			}),
			tool_id: "test-call-id".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
		};

		let output = list_directory(
			&call,
			call.parameters.get("directory").and_then(|v| v.as_str()).unwrap_or("."),
		)
		.await
		.unwrap();

		// Should list all 30 files
		let file_lines: Vec<&str> = output.lines().filter(|l| !l.is_empty()).collect();
		assert_eq!(file_lines.len(), 30, "Should list 30 files, got: {}", output);

		// Test with different pattern
		let call_limited = McpToolCall {
			tool_name: "view".to_string(),
			parameters: json!({
				"directory": temp_path.to_str().unwrap(),
				"pattern": "*_01.txt"
			}),
			tool_id: "test-call-id".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
		};

		let output_limited = list_directory(
			&call_limited,
			call_limited
				.parameters
				.get("directory")
				.and_then(|v| v.as_str())
				.unwrap_or("."),
		)
		.await
		.unwrap();

		// Should find only one file matching the pattern
		let limited_lines: Vec<&str> = output_limited.lines().filter(|l| !l.is_empty()).collect();
		assert_eq!(limited_lines.len(), 1, "Should find 1 file, got: {}", output_limited);
		assert!(limited_lines[0].contains("test_file_01.txt"));
	}

	#[tokio::test]
	async fn test_list_files_content_search_preserves_format() {
		use crate::mcp::fs::directory::list_directory;
		use std::fs;
		use tempfile::TempDir;

		// Create a temporary directory with test files containing searchable content
		let temp_dir = TempDir::new().unwrap();
		let temp_path = temp_dir.path();

		// Create test files with specific content
		let file1_path = temp_path.join("test1.rs");
		fs::write(
			&file1_path,
			"fn main() {\n    println!(\"Hello, world!\");\n    let x = 42;\n}\n",
		)
		.unwrap();

		let file2_path = temp_path.join("test2.rs");
		fs::write(
			&file2_path,
			"pub fn helper() {\n    println!(\"Helper function\");\n}\n\nfn main() {\n    helper();\n}\n",
		)
		.unwrap();

		// Test content search with line numbers
		let call = McpToolCall {
			tool_name: "view".to_string(),
			parameters: json!({
				"directory": temp_path.to_str().unwrap(),
				"content": "println!",
				"max_lines": 0  // unlimited
			}),
			tool_id: "test-call-id".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
		};

		let output = list_directory(
			&call,
			call.parameters.get("directory").and_then(|v| v.as_str()).unwrap_or("."),
		)
		.await
		.unwrap();

		println!("Content search output:\n{}", output);

		// Should contain filenames and line numbers
		assert!(
			output.contains("test1.rs:") || output.contains("test2.rs:"),
			"Should contain filenames: {}",
			output
		);

		// Test content search with context
		let call_with_context = McpToolCall {
			tool_name: "view".to_string(),
			parameters: json!({
				"directory": temp_path.to_str().unwrap(),
				"content": "println!",
				"context": 1,
				"max_lines": 0
			}),
			tool_id: "test-call-id".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
		};

		let output_with_context = list_directory(
			&call_with_context,
			call_with_context
				.parameters
				.get("directory")
				.and_then(|v| v.as_str())
				.unwrap_or("."),
		)
		.await
		.unwrap();

		println!("Content search with context:\n{}", output_with_context);

		// With context, should have more lines
		let lines_no_context = output.lines().count();
		let lines_with_context = output_with_context.lines().count();
		assert!(
			lines_with_context >= lines_no_context,
			"Context should add more lines: {} vs {}",
			lines_with_context,
			lines_no_context
		);
	}

	#[tokio::test]
	async fn test_list_files_vs_content_search_different_output() {
		use crate::mcp::fs::directory::list_directory;
		use std::fs;
		use tempfile::TempDir;

		// Create a temporary directory with test files
		let temp_dir = TempDir::new().unwrap();
		let temp_path = temp_dir.path();

		// Create test files
		for i in 1..=5 {
			let file_path = temp_path.join(format!("test_{}.rs", i));
			fs::write(
				&file_path,
				format!("fn test_{}() {{\n    println!(\"Test {}\");\n}}\n", i, i),
			)
			.unwrap();
		}

		// Test 1: File listing (should return just filenames)
		let file_list_call = McpToolCall {
			tool_name: "view".to_string(),
			parameters: json!({
				"directory": temp_path.to_str().unwrap(),
				"pattern": "*.rs"
			}),
			tool_id: "test-call-id".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
		};

		let file_list_str = list_directory(
			&file_list_call,
			file_list_call
				.parameters
				.get("directory")
				.and_then(|v| v.as_str())
				.unwrap_or("."),
		)
		.await
		.unwrap();

		// Test 2: Content search (should return formatted matches)
		let content_search_call = McpToolCall {
			tool_name: "view".to_string(),
			parameters: json!({
				"directory": temp_path.to_str().unwrap(),
				"content": "println!"
			}),
			tool_id: "test-call-id".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
		};

		let content_search_str = list_directory(
			&content_search_call,
			content_search_call
				.parameters
				.get("directory")
				.and_then(|v| v.as_str())
				.unwrap_or("."),
		)
		.await
		.unwrap();

		println!("File listing output:\n{}", file_list_str);
		println!("Content search output:\n{}", content_search_str);

		// File listing should just be filenames
		assert!(file_list_str.contains("test_1.rs"));
		// Check that file listing doesn't contain line-id prefixes
		let line_id_pattern = regex::Regex::new(r"(?m)^\d+:[A-Za-z]{2} ").unwrap();
		assert!(!line_id_pattern.is_match(&file_list_str)); // No line ids

		// Content search should render matches with `N:hh content` line ids
		assert!(line_id_pattern.is_match(&content_search_str)); // Line ids
		assert!(content_search_str.contains("println!")); // Actual content
	}

	// ===============================
	// BATCH_EDIT TESTS - NEW REVOLUTIONARY ARCHITECTURE
	// ===============================

	// Convert integer start/end targets in test ops to composite ids computed
	// against `content` — the way a model copies ids from view output. Insert
	// anchors 0 and -1 stay integers (file start / append). Out-of-range and
	// negative replace targets get a synthetic id so the tool's own validation
	// (not the test helper) reports them.
	fn ops_with_ids(content: &str, operations: serde_json::Value) -> serde_json::Value {
		let total = content.lines().count() as i64;
		let mut ops = operations;
		if let Some(arr) = ops.as_array_mut() {
			for op in arr {
				let is_insert = op.get("operation").and_then(|v| v.as_str()) == Some("insert");
				for key in ["start", "end"] {
					if let Some(n) = op.get(key).and_then(|v| v.as_i64()) {
						if is_insert && (n == 0 || n == -1) {
							continue;
						}
						// Non-positive replace targets stay integers so the tool's
						// own "line ids required" rejection fires deterministically.
						if !is_insert && n < 1 {
							continue;
						}
						op[key] = if n >= 1 && n <= total {
							json!(lid(content, n as usize))
						} else {
							// Beyond EOF: synthetic id — fails on the position check.
							json!(format!("{}:aa", n))
						};
					}
				}
			}
		}
		ops
	}

	async fn create_batch_edit_call(path: &str, operations: serde_json::Value) -> McpToolCall {
		McpToolCall {
			tool_id: "test_batch_edit".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": operations
			}),
		}
	}

	#[tokio::test]
	async fn test_batch_edit_preserves_mixed_line_endings() {
		let original = "alpha\nbeta\r\ngamma\ndelta\r\nepsilon\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				original,
				json!([{"operation": "replace", "start": 3, "content": "GAMMA"}]),
			),
		)
		.await;

		execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\nbeta\r\nGAMMA\ndelta\r\nepsilon\n");
		assert_eq!(actual.matches("\r\n").count(), original.matches("\r\n").count());
	}

	#[tokio::test]
	async fn test_batch_edit_keeps_all_crlf() {
		let original = "alpha\r\nbeta\r\ngamma\r\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				original,
				json!([{"operation": "replace", "start": 2, "content": "BETA"}]),
			),
		)
		.await;

		execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\r\nBETA\r\ngamma\r\n");
		assert_eq!(actual.matches("\r\n").count(), 3);
	}

	#[tokio::test]
	async fn test_batch_edit_keeps_pure_lf() {
		let original = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				original,
				json!([{"operation": "replace", "start": 2, "content": "BETA"}]),
			),
		)
		.await;

		execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\nBETA\ngamma\n");
		assert!(!actual.contains('\r'));
	}

	#[tokio::test]
	async fn test_batch_edit_strips_final_cr_from_content() {
		let original = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(original).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				original,
				json!([{"operation": "replace", "start": 2, "content": "BETA\r"}]),
			),
		)
		.await;

		execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\nBETA\ngamma\n");
		assert!(!actual.contains('\r'));
	}

	#[tokio::test]
	async fn test_batch_edit_single_insert() {
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "insert",
				"start": 2,
				"content": "inserted line"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Verify file content
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		let expected = "line 1\nline 2\ninserted line\nline 3\n";
		assert_eq!(actual, expected, "Content should match expected after insert");
	}

	#[tokio::test]
	async fn test_batch_edit_multiple_operations_original_line_numbers() {
		// Test the CORE FEATURE: all operations use ORIGINAL line numbers
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "insert",
				"start": 1,
				"content": "inserted after line 1"
			},
			{
				"operation": "replace",
				"start": 3, "end": 3,
				"content": "replaced original line 3"
			},
			{
				"operation": "insert",
				"start": 5,
				"content": "inserted after original line 5"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Verify file content - operations applied in reverse order to maintain line stability
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		let expected = "line 1\ninserted after line 1\nline 2\nreplaced original line 3\nline 4\nline 5\ninserted after original line 5\n";
		assert_eq!(
			actual, expected,
			"Content should reflect all operations using original line numbers"
		);
	}

	#[tokio::test]
	async fn test_batch_edit_insert_and_replace_same_line_no_conflict() {
		// Insert after line N and replace line N are NOT conflicting:
		// insert operates on the gap after line N, replace changes line N's content.
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "insert",
				"start": 2,
				"content": "inserted after line 2"
			},
			{
				"operation": "replace",
				"start": 2, "end": 2,
				"content": "replaced line 2"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Replace line 2 first, then insert after it
		// line 1 / replaced line 2 / inserted after line 2 / line 3
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nreplaced line 2\ninserted after line 2\nline 3\n");
	}

	#[tokio::test]
	async fn test_batch_edit_overlapping_replace_ranges() {
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Overlapping replace ranges: [2,3] and [3,4]
		let operations = json!([
			{
				"operation": "replace",
				"start": 2, "end": 3,
				"content": "replaced 2-3"
			},
			{
				"operation": "replace",
				"start": 3, "end": 4,
				"content": "replaced 3-4"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();

		assert!(
			err.to_string().contains("overlapping ranges"),
			"Should detect overlap: {}",
			err
		);
	}

	#[tokio::test]
	async fn test_batch_edit_missing_path() {
		let operations = json!([
			{
				"operation": "insert",
				"start": 1,
				"content": "test"
			}
		]);

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "text_edit".to_string(),
			parameters: json!({
				"command": "batch_edit",
				"operations": operations
				// Missing "path"
			}),
		};

		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();

		assert!(
			err.to_string().contains("Missing required 'path' parameter"),
			"Should indicate missing path: {}",
			err
		);
	}

	#[tokio::test]
	async fn test_batch_edit_invalid_operation_type() {
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "invalid_op",
				"start": 1,
				"content": "test"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();

		let msg = err.to_string();
		assert!(
			msg.contains("No operations were applied"),
			"Should indicate nothing was applied: {}",
			msg
		);
		assert!(
			msg.contains("are malformed"),
			"Should indicate parsing failure: {}",
			msg
		);
	}

	#[tokio::test]
	async fn test_batch_edit_plain_line_number_error_names_the_id_and_content() {
		// A plain number is still refused (it carries no hash), but the error must
		// name the id it almost certainly meant, with that line's content to confirm
		// against — otherwise the caller re-reads the file just to learn one id and
		// re-issues the whole batch.
		let content = "alpha\nbravo\ncharlie\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		for operations in [
			json!([{"operation": "replace", "start": 2, "content": "x"}]),
			json!([{"operation": "insert", "start": 2, "content": "x"}]),
		] {
			let call = create_batch_edit_call(&path, operations).await;
			let msg = crate::mcp::fs::core::execute_batch_edit(&call)
				.await
				.unwrap_err()
				.to_string();
			assert!(msg.contains("line 2 is currently"), "no id hint: {msg}");
			assert!(msg.contains("bravo"), "hint omits the content: {msg}");
		}

		// Out-of-range numbers have no line to name, so no hint is invented.
		let call = create_batch_edit_call(&path, json!([{"operation": "replace", "start": 99, "content": "x"}])).await;
		let msg = crate::mcp::fs::core::execute_batch_edit(&call)
			.await
			.unwrap_err()
			.to_string();
		assert!(!msg.contains("is currently"), "invented a hint: {msg}");
	}

	#[tokio::test]
	async fn test_batch_edit_is_atomic_when_one_op_is_malformed() {
		// One valid replace + one malformed op: NOTHING must be applied.
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{"operation": "replace", "start": 1, "content": "changed"},
			{"operation": "bogus", "start": 2, "content": "x"}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		assert!(err.to_string().contains("No operations were applied"));

		let content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(content, "line 1\nline 2\n", "valid op must NOT be applied");
	}

	#[tokio::test]
	async fn test_batch_edit_comprehensive_scenario() {
		// Test a comprehensive scenario with multiple operation types
		let content = "# Header\nfunction main() {\n    console.log('hello');\n    return 0;\n}\n// Footer\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "insert",
				"start": 1,
				"content": "// Added by batch_edit"
			},
			{
				"operation": "replace",
				"start": 3, "end": 3,
				"content": "    console.log('Hello, World!');\n    console.log('Batch edit works!');"
			},
			{
				"operation": "insert",
				"start": 6,
				"content": "// End of file"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Verify file content
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		let expected = "# Header\n// Added by batch_edit\nfunction main() {\n    console.log('Hello, World!');\n    console.log('Batch edit works!');\n    return 0;\n}\n// Footer\n// End of file\n";
		assert_eq!(actual, expected, "Should handle comprehensive batch edit scenario");
	}

	#[tokio::test]
	async fn test_batch_edit_with_undo_functionality() {
		// Test that batch_edit properly stores history for undo functionality
		let content = "original line 1\noriginal line 2\noriginal line 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Perform batch edit operations
		let operations = json!([
			{
				"operation": "insert",
				"start": 1,
				"content": "inserted after line 1"
			},
			{
				"operation": "replace",
				"start": 3, "end": 3,
				"content": "replaced original line 3"
			}
		]);

		let batch_call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&batch_call).await.unwrap();

		// Verify file content after batch edit
		let content_after_batch = fs::read_to_string(temp_file.path()).await.unwrap();
		let expected_after_batch =
			"original line 1\ninserted after line 1\noriginal line 2\nreplaced original line 3\n";
		assert_eq!(
			content_after_batch, expected_after_batch,
			"Content should reflect batch edit changes"
		);

		// Now test undo functionality
		let undo_text = crate::mcp::fs::core::undo_edit(&PathSource::from(temp_file.path()))
			.await
			.unwrap();

		// Verify file content is restored to original
		let content_after_undo = fs::read_to_string(temp_file.path()).await.unwrap();
		let expected_original = "original line 1\noriginal line 2\noriginal line 3\n";
		assert_eq!(
			content_after_undo, expected_original,
			"Content should be restored to original after undo"
		);

		// Verify undo result message
		assert!(
			undo_text.contains("Successfully undid the last edit"),
			"Should contain undo confirmation message, got: {}",
			undo_text
		);
	}

	// ===== BATCH_EDIT EDGE CASE & PROTECTION TESTS =====

	#[tokio::test]
	async fn test_batch_edit_insert_at_beginning() {
		// line_range=0 inserts before the first line
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "insert", "start": 0, "content": "line 0"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 0\nline 1\nline 2\n");
	}

	#[tokio::test]
	async fn test_batch_edit_insert_at_end() {
		// line_range=N (last line) appends after the last line
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "insert", "start": 2, "content": "line 3"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nline 3\n");
	}

	#[tokio::test]
	async fn test_batch_edit_insert_negative_index() {
		// line_range=-1 inserts after the last line (same as N)
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "insert", "start": -1, "content": "appended"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nappended\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_out_of_bounds() {
		// Replacing a line beyond the file length must return an error, not corrupt the file
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 99, "end": 99, "content": "oops"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		// File must be unchanged
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nline 3\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_start_greater_than_end() {
		// start > end is invalid and must be rejected before touching the file
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 3, "end": 1, "content": "bad"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nline 3\n");
	}

	#[tokio::test]
	async fn test_batch_edit_empty_operations_array() {
		// An empty operations array should return an error (nothing to do)
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(&path, ops_with_ids(content, json!([]))).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
	}

	#[tokio::test]
	async fn test_batch_edit_file_not_found() {
		// Non-existent file must return a clear error without panicking
		let call = create_batch_edit_call(
			"/tmp/octofs_nonexistent_file_xyz_12345.txt",
			json!([{"operation": "insert", "start": 1, "content": "test"}]),
		)
		.await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		let msg = err.to_string();
		assert!(
			msg.contains("not found") || msg.contains("No such file"),
			"error should mention file not found: {}",
			msg
		);
	}

	#[tokio::test]
	async fn test_batch_edit_multiple_non_overlapping_replaces() {
		// Multiple replace ops on non-overlapping ranges must all apply correctly
		// using ORIGINAL line numbers
		let content = "a\nb\nc\nd\ne\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "A"},
					{"operation": "replace", "start": 3, "end": 3, "content": "C"},
					{"operation": "replace", "start": 5, "end": 5, "content": "E"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nb\nC\nd\nE\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_expand_lines() {
		// Replace 1 line with 3 lines (file grows)
		let content = "before\nTARGET\nafter\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 2, "end": 2, "content": "new1\nnew2\nnew3"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "before\nnew1\nnew2\nnew3\nafter\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_shrink_lines() {
		// Replace 3 lines with 1 line (file shrinks)
		let content = "before\nA\nB\nC\nafter\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 2, "end": 4, "content": "SINGLE"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "before\nSINGLE\nafter\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_empty_deletes_lines() {
		// Empty content in replace removes the targeted lines entirely
		let content = "keep\ndelete me\nalso keep\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 2, "end": 2, "content": ""}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "keep\nalso keep\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_last_line_by_id() {
		// The last line is targeted by its id like any other line
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 3, "end": 3, "content": "LAST"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\nLAST\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_end_null_is_single_line() {
		// JSON null `end` means "omitted" → single-line replace. The server
		// round-trips params through the typed struct, which re-serializes an
		// omitted `end` as null — both forms must behave identically.
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Exact server path: BatchEditParams → serde_json::to_value → execute.
		let params: crate::mcp::server::BatchEditParams = serde_json::from_value(json!({
			"path": path,
			"operations": [{
				"operation": "replace",
				"start": lid(content, 2),
				"content": "REPLACED"
			}]
		}))
		.unwrap();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: serde_json::to_value(&params).unwrap(),
		};
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nREPLACED\nline 3\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_explicit_end_null_raw_params() {
		// A raw `"end": null` (client-filled optional) is also a single-line replace.
		let content = "line 1\nline 2\nline 3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			json!([{
				"operation": "replace",
				"start": lid(content, 2),
				"end": null,
				"content": "REPLACED"
			}]),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nREPLACED\nline 3\n");
	}

	#[tokio::test]
	async fn test_batch_edit_start_null_reports_missing_start() {
		// JSON null `start` is reported as missing, not as an unparseable line value.
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			json!([{
				"operation": "replace",
				"start": null,
				"content": "X"
			}]),
		)
		.await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call)
			.await
			.unwrap_err()
			.to_string();
		assert!(err.contains("Missing 'start' field"), "got: {err}");
	}

	#[tokio::test]
	async fn test_batch_edit_concurrent_writes_atomicity() {
		// Concurrent batch_edits on the same file must not interleave or corrupt.
		// The file lock ensures only one write happens at a time.
		let temp_file = create_test_file("line 1\nline 2\nline 3\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Fire 10 concurrent inserts — each appends a unique marker after line 1.
		// The file lock guarantees they serialize; the file must not be corrupted.
		let mut handles = Vec::new();
		for i in 0..10 {
			let p = path.clone();
			handles.push(tokio::spawn(async move {
				let call = McpToolCall {
					tool_id: format!("concurrent_{}", i),
					tool_name: "batch_edit".to_string(),
					parameters: json!({
						"path": p,
						"operations": [{"operation": "insert", "start": 0, "content": format!("marker_{}", i)}]
					}),
					workdir: std::env::current_dir().unwrap_or_default(),
				};
				crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap()
			}));
		}
		for handle in handles {
			// Each individual call must succeed (unwrap panics on Err)
			handle.await.unwrap();
		}
		// File must be valid UTF-8 and contain all original lines
		let final_content = fs::read_to_string(temp_file.path()).await.unwrap();
		assert!(
			final_content.contains("line 1"),
			"original content must survive concurrent writes"
		);
		assert!(
			final_content.contains("line 2"),
			"original content must survive concurrent writes"
		);
		assert!(
			final_content.contains("line 3"),
			"original content must survive concurrent writes"
		);
	}

	#[tokio::test]
	async fn test_lock_key_collapses_aliased_paths() {
		// `acquire_file_lock` keys its map by path string. If two equivalent
		// paths produce different keys, they get separate locks and concurrent
		// writes corrupt the file. Verify aliased forms collapse to one key.
		let dir = tempfile::tempdir().unwrap();
		let abs = dir.path().join("aliased.txt");
		fs::write(&abs, "x").await.unwrap();

		let raw = abs.clone();
		let with_dot = dir.path().join(".").join("aliased.txt");
		let with_double_slash = std::path::PathBuf::from(format!("{}//aliased.txt", dir.path().to_string_lossy()));

		let key_raw = crate::mcp::fs::text_editing::lock_key_for(&raw);
		let key_dot = crate::mcp::fs::text_editing::lock_key_for(&with_dot);
		let key_slash = crate::mcp::fs::text_editing::lock_key_for(&with_double_slash);

		assert_eq!(key_raw, key_dot, "`./x` must share a lock with `x`");
		assert_eq!(key_raw, key_slash, "`x//y` must share a lock with `x/y`");
	}

	#[tokio::test]
	async fn test_batch_edit_diff_shows_removed_and_added() {
		// The diff output must contain both -N: (removed) and +N: (added) markers
		let content = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 2, "end": 2, "content": "BETA_NEW"}]),
			),
		)
		.await;
		let diff = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		assert!(diff.contains("-2:"), "diff must show removed line: {}", diff);
		assert!(diff.contains("+2:"), "diff must show added line: {}", diff);
		assert!(
			diff.contains("(1 line)") && !diff.contains(" beta"),
			"removed line collapses to its id, content not echoed: {}",
			diff
		);
		assert!(diff.contains("BETA_NEW"), "diff must show new content: {}", diff);
	}

	#[tokio::test]
	async fn test_batch_edit_diff_collapses_long_added_block() {
		// The model just sent the added content: a long block echoes its first and last
		// line in full and the middle as its fresh id range; short blocks stay whole.
		let content = "a\nb\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 1, "content": "n1\nn2\nn3\nn4\nn5\nn6"},
					{"operation": "insert", "start": -1, "content": "t1\nt2\nt3"}
				]),
			),
		)
		.await;
		let diff = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let id = crate::utils::line_hash::line_id;
		assert!(diff.contains(&format!("+{}\n", idl(2, "n1"))), "{diff}");
		assert!(
			diff.contains(&format!("+{}..{} (4 lines as sent)\n", id(3, "n2"), id(6, "n5"))),
			"{diff}"
		);
		assert!(diff.contains(&format!("+{}\n", idl(7, "n6"))), "{diff}");
		assert!(!diff.contains(" n3"), "middle lines are not echoed: {diff}");
		for (n, s) in [(9, "t1"), (10, "t2"), (11, "t3")] {
			assert!(diff.contains(&format!("+{}", idl(n, s))), "{diff}");
		}

		// The collapsed range's ids are real fresh ids: they target a follow-up edit.
		let call = create_batch_edit_call(
			&path,
			json!([{"operation": "replace", "start": id(3, "n2"), "end": id(6, "n5"), "content": "mid"}]),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		assert_eq!(
			fs::read_to_string(temp_file.path()).await.unwrap(),
			"a\nn1\nmid\nn6\nb\nt1\nt2\nt3\n"
		);
	}

	#[tokio::test]
	async fn test_batch_edit_insert_and_replace_combined() {
		// Mix insert + replace in one call using original line numbers
		let content = "fn foo() {\n    old_body();\n}\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 0, "content": "// generated"},
					{"operation": "replace", "start": 2, "end": 2, "content": "    new_body();"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "// generated\nfn foo() {\n    new_body();\n}\n");
	}

	#[tokio::test]
	async fn test_batch_edit_preserves_no_trailing_newline() {
		// Files without a trailing newline must stay that way after editing
		let content = "line 1\nline 2";
		let temp_file = create_test_file(content).await; // no trailing \n
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 1, "end": 1, "content": "LINE ONE"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "LINE ONE\nline 2"); // no trailing newline preserved
	}

	#[tokio::test]
	async fn test_batch_edit_replace_line_zero_is_invalid() {
		// Line 0 is not valid for replace (1-indexed); must return a clear error
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 0, "end": 1, "content": "bad"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		// File must be unchanged
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\n");
	}

	// ===== MULTI-OPERATION LINE OFFSET CORRECTNESS TESTS =====

	#[tokio::test]
	async fn test_batch_edit_replace_1_with_10_then_replace_later_line() {
		// Replace line 2 (1 line) with 10 lines, then replace line 5 (original).
		// Operation 2 must still target original line 5, NOT shifted line 14.
		let content = "L1\nL2\nL3\nL4\nL5\nL6\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 2, "end": 2, "content": "N1\nN2\nN3\nN4\nN5\nN6\nN7\nN8\nN9\nN10"},
					{"operation": "replace", "start": 5, "end": 5, "content": "REPLACED_L5"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// Line 5 (original) replaced, line 2 expanded to 10 lines
		assert_eq!(
			actual,
			"L1\nN1\nN2\nN3\nN4\nN5\nN6\nN7\nN8\nN9\nN10\nL3\nL4\nREPLACED_L5\nL6\n"
		);
	}

	#[tokio::test]
	async fn test_batch_edit_shrink_3_to_1_then_replace_later_line() {
		// Replace lines 2-4 (3 lines) with 1 line, then replace line 6 (original).
		// Operation 2 must still target original line 6.
		let content = "L1\nL2\nL3\nL4\nL5\nL6\nL7\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 2, "end": 4, "content": "MERGED"},
					{"operation": "replace", "start": 6, "end": 6, "content": "REPLACED_L6"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "L1\nMERGED\nL5\nREPLACED_L6\nL7\n");
	}

	#[tokio::test]
	async fn test_batch_edit_inserts_and_replaces_mixed() {
		// Insert at beginning + replace middle + insert at end — all using original line numbers
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 0, "content": "HEADER"},
					{"operation": "replace", "start": 3, "end": 3, "content": "C_NEW"},
					{"operation": "insert", "start": 5, "content": "FOOTER"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "HEADER\nA\nB\nC_NEW\nD\nE\nFOOTER\n");
	}

	#[tokio::test]
	async fn test_batch_edit_insert_into_empty_file() {
		// Inserting into an empty file (0 lines) with line_range=0
		let content = "";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "insert", "start": 0, "content": "first line\nsecond line"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "first line\nsecond line");
	}

	#[tokio::test]
	async fn test_batch_edit_empty_insert_adds_a_blank_line() {
		// Inserting "" means a blank line; applying nothing while reporting success made
		// callers follow up with a second edit. Replacing with "" still deletes.
		let content = "a\nb\nc\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 1, "content": ""},
					{"operation": "replace", "start": 3, "end": 3, "content": ""}
				]),
			),
		)
		.await;
		let diff = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		assert_eq!(fs::read_to_string(temp_file.path()).await.unwrap(), "a\n\nb\n");
		assert!(diff.contains(&format!("+{}", idl(2, ""))), "{diff}");
	}

	#[tokio::test]
	async fn test_blank_final_line_survives_a_missing_trailing_newline() {
		// A blank last line exists only through its terminator: dropping it to keep the
		// file's missing trailing newline deleted the line the diff had just reported.
		for (content, anchor, expected, added) in [("", 0, "\n", 1), ("a", 1, "a\n\n", 2)] {
			let temp_file = create_test_file(content).await;
			let path = temp_file.path().to_string_lossy().to_string();
			let call = create_batch_edit_call(
				&path,
				ops_with_ids(
					content,
					json!([{"operation": "insert", "start": anchor, "content": ""}]),
				),
			)
			.await;
			let diff = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
			assert_eq!(fs::read_to_string(temp_file.path()).await.unwrap(), expected);
			assert!(diff.contains(&format!("+{}", idl(added, ""))), "{diff}");
		}

		// str_replace built its diff from the sent line count and indexed past the
		// shortened file: a panic after the write, which aborts a release build.
		for (content, old, new, expected, added) in [("a", "a", "\n", "\n", 1), ("x\ny", "y", "y\n\n", "x\ny\n\n", 3)] {
			let temp_file = create_test_file(content).await;
			let diff =
				crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), old, new, false)
					.await
					.unwrap();
			assert_eq!(fs::read_to_string(temp_file.path()).await.unwrap(), expected);
			assert!(diff.contains(&format!("+{}", idl(added, ""))), "{diff}");
		}
	}

	#[tokio::test]
	async fn test_batch_edit_replace_all_lines_with_different_count() {
		// Replace all 3 lines with 5 lines
		let content = "old1\nold2\nold3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([{"operation": "replace", "start": 1, "end": 3, "content": "new1\nnew2\nnew3\nnew4\nnew5"}]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "new1\nnew2\nnew3\nnew4\nnew5\n");
	}

	#[tokio::test]
	async fn test_batch_edit_three_replaces_expand_shrink_same() {
		// Op1: expand line 1 (1→3), Op2: shrink lines 4-5 (2→1), Op3: same-size line 7 (1→1)
		let content = "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "X1\nX2\nX3"},
					{"operation": "replace", "start": 4, "end": 5, "content": "MERGED_45"},
					{"operation": "replace", "start": 7, "end": 7, "content": "SAME_7"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "X1\nX2\nX3\nL2\nL3\nMERGED_45\nL6\nSAME_7\nL8\n");
	}

	#[tokio::test]
	async fn test_batch_edit_insert_after_last_and_replace_first() {
		// Insert after last line + replace first line in same batch
		let content = "first\nmiddle\nlast\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": -1, "content": "appended"},
					{"operation": "replace", "start": 1, "end": 1, "content": "FIRST"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "FIRST\nmiddle\nlast\nappended\n");
	}

	// ===== EDGE CASE & ERROR PROTECTION TESTS =====

	#[tokio::test]
	async fn test_batch_edit_content_null_gives_clear_error() {
		// content: null (not a string) must return a clear error
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(content, json!([{"operation": "insert", "start": 1, "content": null}])),
		)
		.await;
		// Should fail because content is null, not a string
		// The parsing loop returns "Missing 'content' field" for non-string content
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		// File must be unchanged
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\n");
	}

	#[tokio::test]
	async fn test_batch_edit_missing_operation_field() {
		// Operation object without 'operation' field
		let content = "line 1\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(&path, ops_with_ids(content, json!([{"start": 1, "content": "test"}]))).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
	}

	#[tokio::test]
	async fn test_batch_edit_unsupported_operation_type() {
		// Invalid operation type (not insert or replace)
		let content = "line 1\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(content, json!([{"operation": "delete", "start": 1, "content": "test"}])),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
	}

	#[tokio::test]
	async fn test_batch_edit_max_operations_exceeded() {
		// 51 operations should be rejected (max is 50)
		let content = "line 1\nline 2\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let ops: Vec<serde_json::Value> = (0..51)
			.map(|i| json!({"operation": "insert", "start": 0, "content": format!("op_{}", i)}))
			.collect();
		let call = create_batch_edit_call(&path, ops_with_ids(content, json!(ops))).await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		let msg = err.to_string();
		assert!(
			msg.contains("Too many operations"),
			"error should mention too many operations: {}",
			msg
		);
		// File must be unchanged
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nline 2\n");
	}

	#[tokio::test]
	async fn test_batch_edit_large_file_scattered_operations() {
		// 1000-line file with 5 scattered operations — verify correctness
		let mut content = String::new();
		for i in 1..=1000 {
			content.push_str(&format!("line {}\n", i));
		}
		let temp_file = create_test_file(&content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				&content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "FIRST"},
					{"operation": "replace", "start": 250, "end": 250, "content": "LINE_250"},
					{"operation": "replace", "start": 500, "end": 500, "content": "LINE_500"},
					{"operation": "replace", "start": 750, "end": 750, "content": "LINE_750"},
					{"operation": "replace", "start": 1000, "end": 1000, "content": "LAST"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		let lines: Vec<&str> = actual.lines().collect();
		assert_eq!(lines[0], "FIRST");
		assert_eq!(lines[1], "line 2"); // untouched
		assert_eq!(lines[249], "LINE_250");
		assert_eq!(lines[499], "LINE_500");
		assert_eq!(lines[749], "LINE_750");
		assert_eq!(lines[999], "LAST");
		assert_eq!(lines.len(), 1000); // same line count (1:1 replacements)
	}

	#[tokio::test]
	async fn test_batch_edit_expand_early_shrink_late_verify_all_lines() {
		// Expand line 1 (1→5) + shrink lines 8-10 (3→1) — verify every line
		let content = "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "E1\nE2\nE3\nE4\nE5"},
					{"operation": "replace", "start": 8, "end": 10, "content": "SHRUNK"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "E1\nE2\nE3\nE4\nE5\nL2\nL3\nL4\nL5\nL6\nL7\nSHRUNK\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_single_id_without_end() {
		// A replace with only `start` (no `end`) means replace that one line
		let content = "A\nB\nC\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{"operation": "replace", "start": lid(content, 2), "content": "B_NEW"}]
			}),
		};
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nB_NEW\nC\n");
	}

	// ===== MIXED INSERT+REPLACE ORIGINAL-LINE-NUMBER CORRECTNESS TESTS =====
	// These tests verify that when inserts and replaces are combined,
	// ALL operations reference ORIGINAL line numbers regardless of how
	// earlier operations expand/shrink the file.

	#[tokio::test]
	async fn test_batch_edit_insert_adjacent_lines_no_conflict() {
		// Two inserts at adjacent (but different) lines must NOT conflict
		let content = "A\nB\nC\nD\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 1, "content": "after_A"},
					{"operation": "insert", "start": 3, "content": "after_C"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nafter_A\nB\nC\nafter_C\nD\n");
	}

	#[tokio::test]
	async fn test_batch_edit_insert_after_line_and_replace_next_line() {
		// Insert after line 2 + replace line 3: non-conflicting adjacent ops
		let content = "A\nB\nC\nD\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 2, "content": "INSERTED"},
					{"operation": "replace", "start": 3, "end": 3, "content": "C_NEW"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// Insert after B, replace C with C_NEW
		assert_eq!(actual, "A\nB\nINSERTED\nC_NEW\nD\n");
	}

	#[tokio::test]
	async fn test_batch_edit_expand_replace_then_insert_before() {
		// Replace line 4 with 5 lines (expand), insert after line 1.
		// The insert must use original line 1, not be affected by the expansion.
		let content = "L1\nL2\nL3\nL4\nL5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 4, "end": 4, "content": "X1\nX2\nX3\nX4\nX5"},
					{"operation": "insert", "start": 1, "content": "HEADER"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "L1\nHEADER\nL2\nL3\nX1\nX2\nX3\nX4\nX5\nL5\n");
	}

	#[tokio::test]
	async fn test_batch_edit_delete_and_insert_nearby() {
		// Delete line 3 (empty replace) + insert after line 1
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 3, "end": 3, "content": ""},
					{"operation": "insert", "start": 1, "content": "NEW"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// C deleted, NEW inserted after A
		assert_eq!(actual, "A\nNEW\nB\nD\nE\n");
	}

	#[tokio::test]
	async fn test_batch_edit_two_inserts_same_line_conflicts() {
		// Two inserts after the same line must conflict
		let content = "A\nB\nC\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 2, "content": "first"},
					{"operation": "insert", "start": 2, "content": "second"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		// File must be unchanged
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nB\nC\n");
	}

	#[tokio::test]
	async fn test_batch_edit_replace_first_and_last_line() {
		// Replace first + last line in same batch — boundary test
		let content = "FIRST\nM1\nM2\nM3\nLAST\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "NEW_FIRST"},
					{"operation": "replace", "start": 5, "end": 5, "content": "NEW_LAST"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "NEW_FIRST\nM1\nM2\nM3\nNEW_LAST\n");
	}

	#[tokio::test]
	async fn test_batch_edit_multiline_insert_with_expand_replace() {
		// Multi-line insert at beginning + expanding replace in middle
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 0, "content": "H1\nH2\nH3"},
					{"operation": "replace", "start": 3, "end": 3, "content": "C1\nC2\nC3\nC4"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "H1\nH2\nH3\nA\nB\nC1\nC2\nC3\nC4\nD\nE\n");
	}

	#[tokio::test]
	async fn test_batch_edit_four_ops_insert_replace_delete_insert() {
		// 4 mixed operations: insert at 0, replace line 2, delete line 4, insert after line 6
		let content = "L1\nL2\nL3\nL4\nL5\nL6\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 0, "content": "HEADER"},
					{"operation": "replace", "start": 2, "end": 2, "content": "L2_NEW"},
					{"operation": "replace", "start": 4, "end": 4, "content": ""},
					{"operation": "insert", "start": 6, "content": "FOOTER"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// HEADER at top, L2→L2_NEW, L4 deleted, FOOTER after L6
		assert_eq!(actual, "HEADER\nL1\nL2_NEW\nL3\nL5\nL6\nFOOTER\n");
	}

	#[tokio::test]
	async fn test_batch_edit_expand_early_insert_late_verify_positions() {
		// Replace line 1 with 4 lines (expand by 3), then insert after line 5 (original).
		// The insert must land after original line 5, not be shifted by the expansion.
		let content = "L1\nL2\nL3\nL4\nL5\nL6\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "R1\nR2\nR3\nR4"},
					{"operation": "insert", "start": 5, "content": "AFTER_L5"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// Line 1 expanded to 4 lines, insert after original line 5
		assert_eq!(actual, "R1\nR2\nR3\nR4\nL2\nL3\nL4\nL5\nAFTER_L5\nL6\n");
	}

	#[tokio::test]
	async fn test_batch_edit_shrink_early_insert_late_verify_positions() {
		// Replace lines 1-3 with 1 line (shrink by 2), then insert after line 5 (original).
		let content = "L1\nL2\nL3\nL4\nL5\nL6\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 3, "content": "MERGED"},
					{"operation": "insert", "start": 5, "content": "AFTER_L5"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// Lines 1-3 merged, insert after original line 5
		assert_eq!(actual, "MERGED\nL4\nL5\nAFTER_L5\nL6\n");
	}

	#[tokio::test]
	async fn test_batch_edit_ops_given_in_reverse_order() {
		// Operations given in reverse order (high line first, low line last)
		// Must produce same result as forward order — order in JSON shouldn't matter
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 5, "content": "FOOTER"},
					{"operation": "replace", "start": 3, "end": 3, "content": "C_NEW"},
					{"operation": "insert", "start": 0, "content": "HEADER"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "HEADER\nA\nB\nC_NEW\nD\nE\nFOOTER\n");
	}

	#[tokio::test]
	async fn test_batch_edit_real_world_two_replaces_different_sizes() {
		// Real-world scenario from the log: two replace operations where
		// op1 replaces 24 lines with 28 lines, op2 replaces 10 lines with 12 lines.
		// Both use original line numbers.
		let mut content = String::new();
		for i in 1..=50 {
			content.push_str(&format!("line {}\n", i));
		}
		let temp_file = create_test_file(&content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Op1: replace lines 10-15 (6 lines) with 10 lines (expand by 4)
		// Op2: replace lines 30-35 (6 lines) with 3 lines (shrink by 3)
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				&content,
				json!([
					{"operation": "replace", "start": 10, "end": 15, "content": "R1\nR2\nR3\nR4\nR5\nR6\nR7\nR8\nR9\nR10"},
					{"operation": "replace", "start": 30, "end": 35, "content": "S1\nS2\nS3"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		let lines: Vec<&str> = actual.lines().collect();

		// Lines 1-9 unchanged
		for (i, line) in lines.iter().take(9).enumerate() {
			assert_eq!(*line, format!("line {}", i + 1), "line {} should be unchanged", i + 1);
		}
		// Lines 10-19 are R1-R10 (expanded from 6 to 10)
		for i in 0..10 {
			assert_eq!(lines[9 + i], format!("R{}", i + 1));
		}
		// Lines 16-29 (original) are now at positions 20-33
		for i in 16..=29 {
			assert_eq!(lines[9 + 10 + (i - 16)], format!("line {}", i));
		}
		// S1-S3 (shrunk from 6 to 3)
		let s_start = 9 + 10 + 14; // 33
		assert_eq!(lines[s_start], "S1");
		assert_eq!(lines[s_start + 1], "S2");
		assert_eq!(lines[s_start + 2], "S3");
		// Lines 36-50 (original) follow
		for i in 36..=50 {
			let pos = s_start + 3 + (i - 36);
			assert_eq!(lines[pos], format!("line {}", i));
		}
		// Total: 9 + 10 + 14 + 3 + 15 = 51 lines
		assert_eq!(lines.len(), 51);
	}

	#[tokio::test]
	async fn test_batch_edit_five_scattered_inserts() {
		// 5 inserts at different positions in a 10-line file
		let content = "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 0, "content": "I0"},
					{"operation": "insert", "start": 2, "content": "I2"},
					{"operation": "insert", "start": 5, "content": "I5"},
					{"operation": "insert", "start": 8, "content": "I8"},
					{"operation": "insert", "start": 10, "content": "I10"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "I0\nL1\nL2\nI2\nL3\nL4\nL5\nI5\nL6\nL7\nL8\nI8\nL9\nL10\nI10\n");
	}

	#[tokio::test]
	async fn test_batch_edit_error_does_not_modify_file() {
		// If one operation in a batch has an error (e.g., out-of-bounds),
		// the ENTIRE batch must be rejected and the file must remain unchanged.
		let content = "A\nB\nC\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "A_NEW"},
					{"operation": "replace", "start": 99, "end": 99, "content": "INVALID"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		// File MUST be completely unchanged — atomicity guarantee
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nB\nC\n");
	}

	#[tokio::test]
	async fn test_batch_edit_multiline_insert_between_two_replaces() {
		// Replace line 1, multi-line insert after line 3, replace line 5
		let content = "L1\nL2\nL3\nL4\nL5\nL6\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "FIRST"},
					{"operation": "insert", "start": 3, "content": "I1\nI2\nI3"},
					{"operation": "replace", "start": 5, "end": 5, "content": "FIFTH"}
				]),
			),
		)
		.await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "FIRST\nL2\nL3\nI1\nI2\nI3\nL4\nFIFTH\nL6\n");
	}
	// ===== NEGATIVE LINE INDEXING TESTS =====

	#[tokio::test]
	async fn test_text_edit_view_negative_indexing() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("test.txt");

		// Create a file with 5 lines
		fs::write(&file_path, "line 1\nline 2\nline 3\nline 4\nline 5\n")
			.await
			.unwrap();

		// Test -1 (last line)
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": -1, "end": -1
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(
			content.contains(&idl(5, "line 5")),
			"Should show last line: {}",
			content
		);

		// Test -2 (second-to-last line)
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": -2, "end": -2
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(
			content.contains(&idl(4, "line 4")),
			"Should show second-to-last line: {}",
			content
		);

		// Test range with negative indices
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": -3, "end": -1
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(content.contains(&idl(3, "line 3")), "Should show line 3: {}", content);
		assert!(content.contains(&idl(4, "line 4")), "Should show line 4: {}", content);
		assert!(content.contains(&idl(5, "line 5")), "Should show line 5: {}", content);

		// Test mixed positive and negative indices
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": 2, "end": -2
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(content.contains(&idl(2, "line 2")), "Should show line 2: {}", content);
		assert!(content.contains(&idl(3, "line 3")), "Should show line 3: {}", content);
		assert!(content.contains(&idl(4, "line 4")), "Should show line 4: {}", content);
	}

	#[tokio::test]
	async fn test_text_edit_view_negative_indexing_clamps_out_of_bounds() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("test.txt");

		// Create a file with 3 lines
		fs::write(&file_path, "line 1\nline 2\nline 3\n").await.unwrap();

		// Negative start beyond file length — should clamp to line 1 and return content
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": -5, "end": -1
			}),
		};

		let content = execute_view(&call).await.expect("should clamp, not error");
		assert!(
			content.contains(&idl(1, "line 1"))
				&& content.contains(&idl(2, "line 2"))
				&& content.contains(&idl(3, "line 3")),
			"Should return all 3 lines after clamp: {content}"
		);
	}

	#[tokio::test]
	async fn test_batch_edit_negative_replace_rejected() {
		// Negative (and any plain-number) replace targets are not verifiable —
		// they must be rejected with guidance toward line ids, file untouched.
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("test.txt");
		let original = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		fs::write(&file_path, original).await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"operations": [
					{
						"operation": "replace",
						"start": -1, "end": -1,
						"content": "LAST LINE REPLACED"
					}
				]
			}),
		};

		let err = execute_batch_edit(&call).await.unwrap_err();
		assert!(
			err.to_string().contains("line ids"),
			"Should point at line ids: {}",
			err
		);
		let content = fs::read_to_string(&file_path).await.unwrap();
		assert_eq!(content, original, "File must be unchanged");
	}

	#[tokio::test]
	async fn test_batch_edit_negative_insert_anchor_rejected() {
		// Insert anchors other than 0 / -1 / a line id are rejected.
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("test.txt");
		let original = "line 1\nline 2\nline 3\n";
		fs::write(&file_path, original).await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"operations": [
					{
						"operation": "insert",
						"start": -2,
						"content": "SHOULD FAIL"
					}
				]
			}),
		};

		let err = execute_batch_edit(&call).await.unwrap_err();
		assert!(
			err.to_string().contains("not verifiable"),
			"Should reject unverifiable anchor: {}",
			err
		);
		let content = fs::read_to_string(&file_path).await.unwrap();
		assert_eq!(content, original, "File must be unchanged");
	}

	#[tokio::test]
	async fn test_negative_indexing_edge_cases() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("test.txt");

		// Test with single line file
		fs::write(&file_path, "only line\n").await.unwrap();

		// Test -1 on single line file
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": -1, "end": -1
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(
			content.contains(&idl(1, "only line")),
			"Should show the only line: {}",
			content
		);

		// Test -2 on single line file (should clamp to line 1 and return the only line)
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": -2, "end": -1
			}),
		};

		let content = execute_view(&call).await.expect("should clamp, not error");
		assert!(
			content.contains(&idl(1, "only line")),
			"Should clamp and return the only line: {content}"
		);
	}

	// ===== VIEW TOOL: DIRECTORY DISPATCH TESTS =====

	#[tokio::test]
	async fn test_view_directory_lists_files() {
		// view with a directory path must list files (not error with "missing directory param")
		let temp_dir = tempfile::TempDir::new().unwrap();
		fs::write(temp_dir.path().join("alpha.rs"), "fn a() {}").await.unwrap();
		fs::write(temp_dir.path().join("beta.rs"), "fn b() {}").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": temp_dir.path().to_string_lossy() }),
		};

		let output = execute_view(&call).await.unwrap();
		assert!(
			output.contains("alpha.rs") || output.contains("beta.rs"),
			"Should list files: {output}"
		);
	}

	#[tokio::test]
	async fn test_view_directory_content_search() {
		// view with path=dir + content= must search file contents, not error
		let temp_dir = tempfile::TempDir::new().unwrap();
		fs::write(temp_dir.path().join("foo.rs"), "fn hello_world() {}")
			.await
			.unwrap();
		fs::write(temp_dir.path().join("bar.rs"), "fn unrelated() {}")
			.await
			.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": temp_dir.path().to_string_lossy(),
				"content": "hello_world"
			}),
		};

		let output = execute_view(&call).await.unwrap();
		assert!(output.contains("hello_world"), "Should find match: {output}");
	}

	#[tokio::test]
	async fn test_view_directory_pattern_filter() {
		// view with path=dir + pattern= must filter by filename glob
		let temp_dir = tempfile::TempDir::new().unwrap();
		fs::write(temp_dir.path().join("main.rs"), "fn main() {}")
			.await
			.unwrap();
		fs::write(temp_dir.path().join("config.toml"), "[package]")
			.await
			.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": temp_dir.path().to_string_lossy(),
				"pattern": "*.toml"
			}),
		};

		let output = execute_view(&call).await.unwrap();
		// Should find exactly one .toml file
		assert!(output.contains("config.toml"), "Should list config.toml: {}", output);
	}

	#[tokio::test]
	async fn test_view_file_path_reads_content() {
		// view with a file path must return file content, not try directory listing
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("hello.txt");
		fs::write(&file_path, "line one\nline two\n").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": file_path.to_string_lossy() }),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(content.contains(&idl(1, "line one")), "Should show line 1: {content}");
		assert!(content.contains(&idl(2, "line two")), "Should show line 2: {content}");
	}

	#[tokio::test]
	async fn test_view_missing_path_errors() {
		// view with no paths must return a clear error, not panic
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({}),
		};

		let err = execute_view(&call).await.unwrap_err();
		let msg = err.to_string();
		assert!(msg.contains("path"), "Error should mention 'paths': {msg}");
	}

	#[tokio::test]
	async fn test_batch_edit_four_operations_original_line_numbers() {
		// Test the CRITICAL SCENARIO: 4 batch operations using ORIGINAL line numbers
		// This test verifies that line shifts from earlier operations don't affect later ones
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nline 9\nline 10\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 2, "end": 2,
				"content": "REPLACED LINE 2"
			},
			{
				"operation": "insert",
				"start": 4,
				"content": "INSERTED AFTER ORIGINAL LINE 4"
			},
			{
				"operation": "replace",
				"start": 6, "end": 7,
				"content": "REPLACED ORIGINAL LINES 6-7"
			},
			{
				"operation": "insert",
				"start": 9,
				"content": "INSERTED AFTER ORIGINAL LINE 9"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Verify file content - ALL operations should use ORIGINAL line positions
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Expected result if operations are applied to ORIGINAL line numbers:
		// - Replace line 2 with "REPLACED LINE 2"
		// - Insert after line 4 (original): "INSERTED AFTER ORIGINAL LINE 4"
		// - Replace lines 6-7 (original) with "REPLACED ORIGINAL LINES 6-7"
		// - Insert after line 9 (original): "INSERTED AFTER ORIGINAL LINE 9"
		let expected = "line 1\nREPLACED LINE 2\nline 3\nline 4\nINSERTED AFTER ORIGINAL LINE 4\nline 5\nREPLACED ORIGINAL LINES 6-7\nline 8\nline 9\nINSERTED AFTER ORIGINAL LINE 9\nline 10\n";

		assert_eq!(
			actual, expected,
			"Content should reflect all 4 operations using original line numbers.\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_overlapping_operations_should_fail() {
		// CRITICAL TEST: Overlapping operations should be detected and rejected
		// This prevents undefined behavior when operations affect the same lines
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// These operations overlap: both affect line 3
		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 3, // affects lines 1, 2, 3
				"content": "REPLACED 1-3"
			},
			{
				"operation": "replace",
				"start": 3, "end": 5, // affects lines 3, 4, 5 - OVERLAPS with line 3!
				"content": "REPLACED 3-5"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();

		let content = err.to_string();
		assert!(
			content.contains("Conflicting operations"),
			"Should detect conflict: {}",
			content
		);
	}

	#[tokio::test]
	async fn test_batch_edit_insert_and_replace_same_line_succeeds() {
		// Insert after line N and replace line N should SUCCEED (not conflict).
		// Insert operates on the gap after line N, replace changes line N's content.
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "insert",
				"start": 2,
				"content": "INSERTED AFTER 2"
			},
			{
				"operation": "replace",
				"start": 2, "end": 2,
				"content": "REPLACED 2"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Replace line 2 first (REPLACED 2), then insert INSERTED AFTER 2 after it
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "line 1\nREPLACED 2\nINSERTED AFTER 2\nline 3\nline 4\nline 5\n");
	}

	#[tokio::test]
	async fn test_batch_edit_expansion_operations_atomic() {
		// CRITICAL TEST: Operations that expand content (1 line -> 4 lines) should work atomically
		// This tests the scenario you mentioned: replace 1 line with 4 lines
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 1, // replace line 1 with 4 lines
				"content": "NEW LINE 1A\nNEW LINE 1B\nNEW LINE 1C\nNEW LINE 1D"
			},
			{
				"operation": "replace",
				"start": 5, "end": 5, // replace line 5 with 3 lines
				"content": "NEW LINE 5A\nNEW LINE 5B\nNEW LINE 5C"
			},
			{
				"operation": "insert",
				"start": 3, // insert after original line 3
				"content": "INSERTED AFTER ORIGINAL 3"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Verify content - all operations should use ORIGINAL line positions
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Expected: operations applied to original positions regardless of expansion
		let expected = "NEW LINE 1A\nNEW LINE 1B\nNEW LINE 1C\nNEW LINE 1D\nline 2\nline 3\nINSERTED AFTER ORIGINAL 3\nline 4\nNEW LINE 5A\nNEW LINE 5B\nNEW LINE 5C\n";

		assert_eq!(
			actual, expected,
			"Content should reflect atomic operations on original positions.\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_complex_mixed_operations() {
		// COMPREHENSIVE TEST: Mix of inserts, single replacements, and multi-line replacements
		let content = "A\nB\nC\nD\nE\nF\nG\nH\nI\nJ\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "insert",
				"start": 1, // insert after line 1 (A)
				"content": "AFTER_A"
			},
			{
				"operation": "replace",
				"start": 2, "end": 4, // replace B,C,D with single line
				"content": "BCD_REPLACED"
			},
			{
				"operation": "insert",
				"start": 6, // insert after F
				"content": "AFTER_F"
			},
			{
				"operation": "replace",
				"start": 8, "end": 8, // replace H
				"content": "H1\nH2\nH3" // expand to 3 lines
			},
			{
				"operation": "insert",
				"start": 10, // insert after J (last line)
				"content": "FOOTER"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Verify content
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Expected result based on original line positions:
		// - A (line 1 unchanged)
		// - Insert after line 1: AFTER_A
		// - Replace lines 2-4 (B,C,D): BCD_REPLACED
		// - E (line 5 unchanged)
		// - F (line 6 unchanged)
		// - Insert after line 6: AFTER_F
		// - G (line 7 unchanged)
		// - Replace line 8 (H): H1\nH2\nH3
		// - I (line 9 unchanged)
		// - J (line 10 unchanged)
		// - Insert after line 10: FOOTER
		let expected = "A\nAFTER_A\nBCD_REPLACED\nE\nF\nAFTER_F\nG\nH1\nH2\nH3\nI\nJ\nFOOTER\n";

		assert_eq!(
			actual, expected,
			"Complex mixed operations should work atomically.\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_edge_case_adjacent_operations() {
		// EDGE CASE: Operations on adjacent lines (should NOT conflict)
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 1, // replace line 1
				"content": "REPLACED 1"
			},
			{
				"operation": "replace",
				"start": 2, "end": 2, // replace line 2 (adjacent, should be OK)
				"content": "REPLACED 2"
			},
			{
				"operation": "insert",
				"start": 3, // insert after line 3
				"content": "AFTER 3"
			},
			{
				"operation": "replace",
				"start": 4, "end": 4, // replace line 4 (should be OK)
				"content": "REPLACED 4"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		let expected = "REPLACED 1\nREPLACED 2\nline 3\nAFTER 3\nREPLACED 4\nline 5\n";

		assert_eq!(
			actual, expected,
			"Adjacent operations should work correctly.\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_your_exact_scenario_should_fail() {
		// YOUR EXACT SCENARIO: replace line 1 with 4 lines AND replace line 3 with 4 lines
		// This should FAIL because both operations affect overlapping content
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 1, // replace line 1 with 4 lines
				"content": "NEW1A\nNEW1B\nNEW1C\nNEW1D"
			},
			{
				"operation": "replace",
				"start": 3, "end": 3, // replace line 3 with 4 lines - this is OK, no overlap
				"content": "NEW3A\nNEW3B\nNEW3C\nNEW3D"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		// Expected: line 1 -> 4 lines, line 2 unchanged, line 3 -> 4 lines, lines 4-5 unchanged
		let expected = "NEW1A\nNEW1B\nNEW1C\nNEW1D\nline 2\nNEW3A\nNEW3B\nNEW3C\nNEW3D\nline 4\nline 5\n";

		assert_eq!(
			actual, expected,
			"Your scenario should work when lines don't overlap.\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_overlapping_ranges_should_fail() {
		// CRITICAL: Overlapping ranges should be detected and rejected
		let content = "line 1\nline 2\nline 3\nline 4\nline 5\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 3, // replace lines 1-3
				"content": "REPLACED_1_TO_3"
			},
			{
				"operation": "replace",
				"start": 3, "end": 5, // replace lines 3-5 - OVERLAPS at line 3!
				"content": "REPLACED_3_TO_5"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		let content = err.to_string();
		assert!(
			content.contains("Conflicting operations"),
			"Should detect overlap at line 3: {}",
			content
		);
	}

	#[tokio::test]
	async fn test_batch_edit_ultimate_stress_test() {
		// ULTIMATE STRESS TEST: Multiple expansion operations with no conflicts
		// This verifies the algorithm is truly atomic and handles original line positions correctly
		let content = "A\nB\nC\nD\nE\nF\nG\nH\nI\nJ\nK\nL\nM\nN\nO\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 1, // A -> 3 lines
				"content": "A1\nA2\nA3"
			},
			{
				"operation": "replace",
				"start": 3, "end": 3, // C -> 5 lines
				"content": "C1\nC2\nC3\nC4\nC5"
			},
			{
				"operation": "insert",
				"start": 5, // insert after E
				"content": "AFTER_E1\nAFTER_E2"
			},
			{
				"operation": "replace",
				"start": 7, "end": 9, // G,H,I -> 2 lines
				"content": "GHI_1\nGHI_2"
			},
			{
				"operation": "insert",
				"start": 12, // insert after L
				"content": "AFTER_L"
			},
			{
				"operation": "replace",
				"start": 15, "end": 15, // O -> 4 lines
				"content": "O1\nO2\nO3\nO4"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Expected result using ORIGINAL line positions:
		// Line 1 (A) -> A1,A2,A3
		// Line 2 (B) -> B
		// Line 3 (C) -> C1,C2,C3,C4,C5
		// Line 4 (D) -> D
		// Line 5 (E) -> E + AFTER_E1,AFTER_E2
		// Line 6 (F) -> F
		// Lines 7-9 (G,H,I) -> GHI_1,GHI_2
		// Line 10 (J) -> J
		// Line 11 (K) -> K
		// Line 12 (L) -> L + AFTER_L
		// Line 13 (M) -> M
		// Line 14 (N) -> N
		// Line 15 (O) -> O1,O2,O3,O4
		let expected = "A1\nA2\nA3\nB\nC1\nC2\nC3\nC4\nC5\nD\nE\nAFTER_E1\nAFTER_E2\nF\nGHI_1\nGHI_2\nJ\nK\nL\nAFTER_L\nM\nN\nO1\nO2\nO3\nO4\n";

		assert_eq!(
			actual, expected,
			"Ultimate stress test with expansions should work atomically.\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_extreme_expansions_and_contractions() {
		// EXTREME TEST: Mix massive expansions (1->10 lines) and contractions (5->1 line)
		// This is the most aggressive test of original line indexing
		let content = "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nL9\nL10\nL11\nL12\nL13\nL14\nL15\nL16\nL17\nL18\nL19\nL20\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 1, // L1 -> 10 LINES (massive expansion)
				"content": "EXP1_1\nEXP1_2\nEXP1_3\nEXP1_4\nEXP1_5\nEXP1_6\nEXP1_7\nEXP1_8\nEXP1_9\nEXP1_10"
			},
			{
				"operation": "replace",
				"start": 3, "end": 7, // L3,L4,L5,L6,L7 -> 1 LINE (massive contraction)
				"content": "CONTRACTED_3_TO_7"
			},
			{
				"operation": "replace",
				"start": 9, "end": 9, // L9 -> 8 LINES (big expansion)
				"content": "EXP9_1\nEXP9_2\nEXP9_3\nEXP9_4\nEXP9_5\nEXP9_6\nEXP9_7\nEXP9_8"
			},
			{
				"operation": "replace",
				"start": 12, "end": 16, // L12,L13,L14,L15,L16 -> 2 LINES (contraction)
				"content": "CONTRACT_12_16_A\nCONTRACT_12_16_B"
			},
			{
				"operation": "insert",
				"start": 18, // insert after L18 -> 6 LINES
				"content": "INS18_1\nINS18_2\nINS18_3\nINS18_4\nINS18_5\nINS18_6"
			},
			{
				"operation": "replace",
				"start": 20, "end": 20, // L20 -> 12 LINES (extreme expansion)
				"content": "EXP20_1\nEXP20_2\nEXP20_3\nEXP20_4\nEXP20_5\nEXP20_6\nEXP20_7\nEXP20_8\nEXP20_9\nEXP20_10\nEXP20_11\nEXP20_12"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Expected result using ORIGINAL line positions (critical test):
		// Line 1 (L1) -> 10 lines
		// Line 2 (L2) -> unchanged
		// Lines 3-7 (L3,L4,L5,L6,L7) -> 1 line
		// Line 8 (L8) -> unchanged
		// Line 9 (L9) -> 8 lines
		// Line 10 (L10) -> unchanged
		// Line 11 (L11) -> unchanged
		// Lines 12-16 (L12,L13,L14,L15,L16) -> 2 lines
		// Line 17 (L17) -> unchanged
		// Line 18 (L18) -> unchanged + 6 inserted lines
		// Line 19 (L19) -> unchanged
		// Line 20 (L20) -> 12 lines
		let expected = "EXP1_1\nEXP1_2\nEXP1_3\nEXP1_4\nEXP1_5\nEXP1_6\nEXP1_7\nEXP1_8\nEXP1_9\nEXP1_10\nL2\nCONTRACTED_3_TO_7\nL8\nEXP9_1\nEXP9_2\nEXP9_3\nEXP9_4\nEXP9_5\nEXP9_6\nEXP9_7\nEXP9_8\nL10\nL11\nCONTRACT_12_16_A\nCONTRACT_12_16_B\nL17\nL18\nINS18_1\nINS18_2\nINS18_3\nINS18_4\nINS18_5\nINS18_6\nL19\nEXP20_1\nEXP20_2\nEXP20_3\nEXP20_4\nEXP20_5\nEXP20_6\nEXP20_7\nEXP20_8\nEXP20_9\nEXP20_10\nEXP20_11\nEXP20_12\n";

		assert_eq!(
			actual, expected,
			"CRITICAL: Extreme expansions/contractions must use original line positions!\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	#[tokio::test]
	async fn test_batch_edit_massive_file_with_extreme_operations() {
		// MASSIVE FILE TEST: 50 lines with extreme operations throughout
		let mut content = String::new();
		for i in 1..=50 {
			content.push_str(&format!("LINE_{:02}\n", i));
		}
		let temp_file = create_test_file(&content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 5, "end": 5, // 1 line -> 15 lines (extreme expansion)
				"content": "E5_01\nE5_02\nE5_03\nE5_04\nE5_05\nE5_06\nE5_07\nE5_08\nE5_09\nE5_10\nE5_11\nE5_12\nE5_13\nE5_14\nE5_15"
			},
			{
				"operation": "replace",
				"start": 10, "end": 20, // 11 lines -> 1 line (extreme contraction)
				"content": "MEGA_CONTRACTION_10_TO_20"
			},
			{
				"operation": "insert",
				"start": 25, // insert 8 lines after line 25
				"content": "I25_1\nI25_2\nI25_3\nI25_4\nI25_5\nI25_6\nI25_7\nI25_8"
			},
			{
				"operation": "replace",
				"start": 30, "end": 35, // 6 lines -> 20 lines (massive expansion)
				"content": "M30_01\nM30_02\nM30_03\nM30_04\nM30_05\nM30_06\nM30_07\nM30_08\nM30_09\nM30_10\nM30_11\nM30_12\nM30_13\nM30_14\nM30_15\nM30_16\nM30_17\nM30_18\nM30_19\nM30_20"
			},
			{
				"operation": "replace",
				"start": 40, "end": 49, // 10 lines -> 2 lines (big contraction)
				"content": "BIG_CONTRACT_A\nBIG_CONTRACT_B"
			},
			{
				"operation": "insert",
				"start": 50, // insert 5 lines after last line
				"content": "FINAL_1\nFINAL_2\nFINAL_3\nFINAL_4\nFINAL_5"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(&content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Build expected result step by step using ORIGINAL line positions
		let mut expected_lines = Vec::new();

		// Lines 1-4: unchanged
		for i in 1..=4 {
			expected_lines.push(format!("LINE_{:02}", i));
		}

		// Line 5: 1->15 expansion
		for i in 1..=15 {
			expected_lines.push(format!("E5_{:02}", i));
		}

		// Lines 6-9: unchanged
		for i in 6..=9 {
			expected_lines.push(format!("LINE_{:02}", i));
		}

		// Lines 10-20: 11->1 contraction
		expected_lines.push("MEGA_CONTRACTION_10_TO_20".to_string());

		// Lines 21-24: unchanged
		for i in 21..=24 {
			expected_lines.push(format!("LINE_{:02}", i));
		}

		// Line 25: unchanged + 8 insertions
		expected_lines.push("LINE_25".to_string());
		for i in 1..=8 {
			expected_lines.push(format!("I25_{}", i));
		}

		// Lines 26-29: unchanged
		for i in 26..=29 {
			expected_lines.push(format!("LINE_{:02}", i));
		}

		// Lines 30-35: 6->20 expansion
		for i in 1..=20 {
			expected_lines.push(format!("M30_{:02}", i));
		}

		// Lines 36-39: unchanged
		for i in 36..=39 {
			expected_lines.push(format!("LINE_{:02}", i));
		}

		// Lines 40-49: 10->2 contraction
		expected_lines.push("BIG_CONTRACT_A".to_string());
		expected_lines.push("BIG_CONTRACT_B".to_string());

		// Line 50: unchanged + 5 insertions
		expected_lines.push("LINE_50".to_string());
		for i in 1..=5 {
			expected_lines.push(format!("FINAL_{}", i));
		}

		let expected = expected_lines.join("\n") + "\n";

		assert_eq!(
			actual,
			expected,
			"MASSIVE FILE: All operations must use original line positions!\nActual length: {}, Expected length: {}",
			actual.lines().count(),
			expected.lines().count()
		);
	}

	#[tokio::test]
	async fn test_batch_edit_pathological_case_all_expansions() {
		// PATHOLOGICAL CASE: Every single operation is a massive expansion
		// This is the ultimate test of original line preservation
		let content = "A\nB\nC\nD\nE\nF\nG\nH\nI\nJ\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let operations = json!([
			{
				"operation": "replace",
				"start": 1, "end": 1, // A -> 7 lines
				"content": "A1\nA2\nA3\nA4\nA5\nA6\nA7"
			},
			{
				"operation": "replace",
				"start": 3, "end": 3, // C -> 5 lines
				"content": "C1\nC2\nC3\nC4\nC5"
			},
			{
				"operation": "replace",
				"start": 5, "end": 5, // E -> 9 lines
				"content": "E1\nE2\nE3\nE4\nE5\nE6\nE7\nE8\nE9"
			},
			{
				"operation": "replace",
				"start": 7, "end": 7, // G -> 12 lines
				"content": "G01\nG02\nG03\nG04\nG05\nG06\nG07\nG08\nG09\nG10\nG11\nG12"
			},
			{
				"operation": "replace",
				"start": 9, "end": 9, // I -> 6 lines
				"content": "I1\nI2\nI3\nI4\nI5\nI6"
			}
		]);

		let call = create_batch_edit_call(&path, ops_with_ids(content, operations)).await;
		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();

		// Expected: every expansion uses ORIGINAL line position
		let expected = "A1\nA2\nA3\nA4\nA5\nA6\nA7\nB\nC1\nC2\nC3\nC4\nC5\nD\nE1\nE2\nE3\nE4\nE5\nE6\nE7\nE8\nE9\nF\nG01\nG02\nG03\nG04\nG05\nG06\nG07\nG08\nG09\nG10\nG11\nG12\nH\nI1\nI2\nI3\nI4\nI5\nI6\nJ\n";

		assert_eq!(
			actual, expected,
			"PATHOLOGICAL: All expansions must preserve original positions!\nActual:\n{}\nExpected:\n{}",
			actual, expected
		);
	}

	// BUG CONFIRMATION: insert after line N + replace line N should NOT conflict
	// Insert after N = put content between line N and N+1
	// Replace N = change line N's content
	// These are independent operations.
	#[tokio::test]
	async fn test_batch_edit_insert_after_n_and_replace_n_no_conflict() {
		let content = "AAA\nBBB\nCCC\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 2, "content": "INSERTED"},
					{"operation": "replace", "start": 2, "end": 2, "content": "REPLACED"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Expected: replace line 2 (BBB→REPLACED), then insert INSERTED after line 2
		// Result: AAA / REPLACED / INSERTED / CCC
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "AAA\nREPLACED\nINSERTED\nCCC\n");
	}

	// Insert after N + replace range that INCLUDES N → should succeed
	// Insert goes into gap after line N, replace changes lines including N
	#[tokio::test]
	async fn test_batch_edit_insert_inside_replace_range_conflicts() {
		// Inserting after line 3 while lines 2-4 are replaced: the anchor line is
		// being rewritten, so the landing spot would be a guess — reject, apply nothing.
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 3, "content": "NEW"},
					{"operation": "replace", "start": 2, "end": 4, "content": "X\nY\nZ"}
				]),
			),
		)
		.await;

		let err = crate::mcp::fs::core::execute_batch_edit(&call)
			.await
			.unwrap_err()
			.to_string();
		assert!(
			err.contains("Conflicting operations") && err.contains("inside the range"),
			"got: {err}"
		);
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	// Insert after 0 + replace line 1 → should succeed
	// Insert at beginning, replace first line — independent operations
	#[tokio::test]
	async fn test_batch_edit_insert_at_zero_replace_line_one() {
		let content = "FIRST\nSECOND\nTHIRD\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 0, "content": "HEADER"},
					{"operation": "replace", "start": 1, "end": 1, "content": "REPLACED_FIRST"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Reverse-order: replace(1,1) pos=1 > insert(0) pos=0
		// Replace first: REPLACED_FIRST / SECOND / THIRD
		// Insert at 0: HEADER / REPLACED_FIRST / SECOND / THIRD
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "HEADER\nREPLACED_FIRST\nSECOND\nTHIRD\n");
	}

	// Two replaces with overlapping ranges → should conflict
	#[tokio::test]
	async fn test_batch_edit_two_replaces_overlapping_conflict() {
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 3, "content": "X"},
					{"operation": "replace", "start": 3, "end": 5, "content": "Y"}
				]),
			),
		)
		.await;

		let err = crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap_err();
		let result_str = err.to_string();
		assert!(
			result_str.contains("overlapping ranges"),
			"overlapping replaces [1,3] and [3,5] should conflict: {}",
			result_str
		);

		// File should be unchanged (atomic rejection)
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nB\nC\nD\nE\n");
	}

	// Insert + replace same line with multi-line content → verify correct output
	#[tokio::test]
	async fn test_batch_edit_insert_replace_same_line_multiline_content() {
		let content = "A\nB\nC\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 2, "content": "I1\nI2\nI3"},
					{"operation": "replace", "start": 2, "end": 2, "content": "R1\nR2"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Reverse-order: both at pos 2, replace sorts first
		// Replace line 2 (B → R1,R2): A / R1 / R2 / C
		// Insert after line 2 (I1,I2,I3 after R2): A / R1 / R2 / I1 / I2 / I3 / C
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nR1\nR2\nI1\nI2\nI3\nC\n");
	}

	// Multiple inserts at different lines + replace spanning middle → should succeed
	#[tokio::test]
	async fn test_batch_edit_multiple_inserts_with_spanning_replace() {
		let content = "A\nB\nC\nD\nE\nF\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 1, "content": "AFTER_A"},
					{"operation": "replace", "start": 3, "end": 4, "content": "REPLACED_CD"},
					{"operation": "insert", "start": 5, "content": "AFTER_E"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Reverse-order processing:
		// 1. insert after 5 (pos=5): A/B/C/D/E/AFTER_E/F
		// 2. replace [3,4] (pos=3): A/B/REPLACED_CD/E/AFTER_E/F
		// 3. insert after 1 (pos=1): A/AFTER_A/B/REPLACED_CD/E/AFTER_E/F
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nAFTER_A\nB\nREPLACED_CD\nE\nAFTER_E\nF\n");
	}

	// Two replaces with adjacent (non-overlapping) ranges → should succeed
	#[tokio::test]
	async fn test_batch_edit_two_replaces_adjacent_no_conflict() {
		let content = "A\nB\nC\nD\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 2, "content": "X\nY"},
					{"operation": "replace", "start": 3, "end": 4, "content": "W\nZ"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "X\nY\nW\nZ\n");
	}

	// Insert after last line + replace last line → should succeed
	#[tokio::test]
	async fn test_batch_edit_insert_after_last_replace_last() {
		let content = "A\nB\nC\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "insert", "start": 3, "content": "FOOTER"},
					{"operation": "replace", "start": 3, "end": 3, "content": "REPLACED_C"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Same pos=3: replace first (C→REPLACED_C), then insert FOOTER after
		// A / B / REPLACED_C / FOOTER
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "A\nB\nREPLACED_C\nFOOTER\n");
	}

	// Delete lines 2-3 + insert after line 2 → conflict: the anchor line is
	// inside the deleted range, so where NEW lands would be a guess. Reject,
	// apply nothing.
	#[tokio::test]
	async fn test_batch_edit_insert_inside_delete_range_conflicts() {
		let content = "A\nB\nC\nD\nE\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 2, "end": 3, "content": ""},
					{"operation": "insert", "start": 2, "content": "NEW"}
				]),
			),
		)
		.await;

		let err = crate::mcp::fs::core::execute_batch_edit(&call)
			.await
			.unwrap_err()
			.to_string();
		assert!(
			err.contains("Conflicting operations") && err.contains("inside the range"),
			"got: {err}"
		);
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	// Stress test: insert at every gap + replace every other line
	#[tokio::test]
	async fn test_batch_edit_interleaved_inserts_and_replaces() {
		let content = "L1\nL2\nL3\nL4\nL5\nL6\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = create_batch_edit_call(
			&path,
			ops_with_ids(
				content,
				json!([
					{"operation": "replace", "start": 1, "end": 1, "content": "R1"},
					{"operation": "insert", "start": 1, "content": "I1"},
					{"operation": "replace", "start": 3, "end": 3, "content": "R3"},
					{"operation": "insert", "start": 3, "content": "I3"},
					{"operation": "replace", "start": 5, "end": 5, "content": "R5"},
					{"operation": "insert", "start": 5, "content": "I5"}
				]),
			),
		)
		.await;

		crate::mcp::fs::core::execute_batch_edit(&call).await.unwrap();

		// Processing order (reverse by pos, replace before insert at same pos):
		// pos=5 replace: L1/L2/L3/L4/R5/L6
		// pos=5 insert:  L1/L2/L3/L4/R5/I5/L6
		// pos=3 replace: L1/L2/R3/L4/R5/I5/L6
		// pos=3 insert:  L1/L2/R3/I3/L4/R5/I5/L6
		// pos=1 replace: R1/L2/R3/I3/L4/R5/I5/L6
		// pos=1 insert:  R1/I1/L2/R3/I3/L4/R5/I5/L6
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "R1\nI1\nL2\nR3\nI3\nL4\nR5\nI5\nL6\n");
	}

	// ========== FUZZY MATCHING TESTS ==========

	#[tokio::test]
	async fn test_str_replace_fuzzy_whitespace_match() {
		// Extra spaces in old_str should still match via fuzzy fallback
		let temp_file = create_test_file("fn hello() {\n    let x = 1;\n}").await;

		// Use old_str with different whitespace (tabs instead of spaces)
		crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"fn hello() {\n\tlet x = 1;\n}",
			"fn hello() {\n    let x = 2;\n}",
			false,
		)
		.await
		.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "fn hello() {\n    let x = 2;\n}");
	}

	#[tokio::test]
	async fn test_str_replace_fuzzy_indentation_adjustment() {
		// old_str has no indentation, file content has 4-space indentation
		let temp_file = create_test_file("class Foo {\n    def bar():\n        pass\n}").await;

		// Match with no indentation - fuzzy should find it and adjust new_str indentation
		crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"def bar():\n    pass",
			"def baz():\n    return 42",
			false,
		)
		.await
		.unwrap();

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "class Foo {\n    def baz():\n        return 42\n}");
	}

	#[tokio::test]
	async fn test_str_replace_error_shows_closest_matches() {
		let temp_file = create_test_file("fn hello_world() {}\nfn hello_earth() {}\nfn goodbye() {}").await;

		let err = crate::mcp::fs::text_editing::str_replace_spec(
			&PathSource::from(temp_file.path()),
			"fn hello_word() {}",
			"fn replaced() {}",
			false,
		)
		.await
		.unwrap_err();

		// Should fail but show closest matches
		let content = err.to_string();
		assert!(
			content.contains("Closest matches"),
			"Should show closest matches in error: {}",
			content
		);
	}

	#[tokio::test]
	async fn test_str_replace_multi_level_undo() {
		let temp_file = create_test_file("version 1").await;

		// Make 3 edits
		for (old, new) in [
			("version 1", "version 2"),
			("version 2", "version 3"),
			("version 3", "version 4"),
		] {
			crate::mcp::fs::text_editing::str_replace_spec(&PathSource::from(temp_file.path()), old, new, false)
				.await
				.unwrap();
		}

		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "version 4");

		// Undo 3 times - should go back to version 1
		for expected in ["version 3", "version 2", "version 1"] {
			crate::mcp::fs::core::undo_edit(&PathSource::from(temp_file.path()))
				.await
				.unwrap();
			let actual = fs::read_to_string(temp_file.path()).await.unwrap();
			assert_eq!(actual, expected);
		}

		// 4th undo should fail - no more history
		crate::mcp::fs::core::undo_edit(&PathSource::from(temp_file.path()))
			.await
			.unwrap_err();
	}

	// ── Line-id tests ──────────────────────────────────────────────────────────

	#[tokio::test]
	async fn test_hash_stability_after_edit() {
		// Unchanged lines keep their content hashes after an edit; changed lines don't.
		use crate::utils::line_hash::line_hash;
		assert_eq!(line_hash("alpha"), line_hash("alpha"));
		assert_eq!(line_hash("gamma"), line_hash("gamma"));
		assert_ne!(line_hash("beta"), line_hash("MODIFIED"));
	}

	#[tokio::test]
	async fn test_batch_edit_with_id_line_range() {
		// Composite-id targets work for replace
		let content = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 2), "end": lid(content, 2),
					"content": "BETA_REPLACED"
				}]
			}),
		};

		execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "alpha\nBETA_REPLACED\ngamma\n");
	}

	#[tokio::test]
	async fn test_batch_edit_id_insert() {
		// Composite-id anchors work for insert
		let content = "first\nsecond\nthird\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "insert",
					"start": lid(content, 1),
					"content": "INSERTED"
				}]
			}),
		};

		execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "first\nINSERTED\nsecond\nthird\n");
	}

	#[tokio::test]
	async fn test_batch_edit_id_multi_line_replace() {
		// Id range replace across multiple lines
		let content = "a\nb\nc\nd\ne\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 2), "end": lid(content, 4),
					"content": "REPLACED"
				}]
			}),
		};

		execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "a\nREPLACED\ne\n");
	}

	#[tokio::test]
	async fn test_batch_edit_invalid_id_string() {
		let content = "hello\nworld\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": "zzzz", "end": "zzzz",
					"content": "nope"
				}]
			}),
		};

		let result = execute_batch_edit(&call).await;
		assert!(result.is_err());
		let err = result.unwrap_err().to_string();
		assert!(err.contains("line id"), "Error should explain the id format: {}", err);
	}

	#[tokio::test]
	async fn test_batch_edit_swapped_id_range_error() {
		// When start and end ids are swapped, the error must suggest the correct order
		let content = "line1\nline2\nline3\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Intentionally swap: pass line3's id as start, line1's id as end
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 3), "end": lid(content, 1),
					"content": "nope"
				}]
			}),
		};

		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		// Error must explain the reversal and suggest the correct order
		assert!(err.contains("reversed"), "Error should say range is reversed: {}", err);
		assert!(err.contains("swap them"), "Error should suggest correct order: {}", err);
		assert!(
			err.contains(&lid(content, 1)) && err.contains(&lid(content, 3)),
			"Error should contain both ids: {}",
			err
		);
		// File must be unchanged
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, content);
	}

	#[tokio::test]
	async fn test_batch_edit_duplicate_content_lines_position_disambiguates() {
		// Duplicate content lines share a content hash, but the position part of
		// the composite id makes each target unambiguous.
		let content = "}\n}\n}\nfn foo() {\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Replace only the second "}" (line 2) using its id
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": lid(content, 2), "end": lid(content, 2),
					"content": "// replaced"
				}]
			}),
		};

		execute_batch_edit(&call).await.unwrap();
		let actual = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(actual, "}\n// replaced\n}\nfn foo() {\n");
	}

	// ── view content search on a file ────────────────────────────────────────

	#[tokio::test]
	async fn test_view_file_content_search_basic() {
		let temp_file = create_test_file("alpha\nbeta\ngamma\ndelta\nepsilon\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "content": "gamma" }),
		};
		let output = execute_view(&call).await.unwrap();

		// Must contain the matched line with a number prefix (no "-" marker)
		assert!(output.contains(&idl(3, "gamma")), "expected '3:gamma', got: {output}");
		// Must NOT contain rg-style separators
		assert!(!output.contains("gamma:"), "must not have rg colon format: {output}");
		assert!(!output.contains("-gamma"), "must not have rg dash format: {output}");
	}

	#[tokio::test]
	async fn test_view_file_content_search_no_match_reports_no_matches() {
		let temp_file = create_test_file("alpha\nbeta\ngamma\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "content": "zzznomatch" }),
		};
		let output = execute_view(&call).await.unwrap();
		assert!(
			output.contains("No matches for pattern \"zzznomatch\""),
			"no match should say so explicitly, got: {output}"
		);
		assert!(
			!output.contains("alpha"),
			"no-match output must not leak file content: {output}"
		);
	}

	#[tokio::test]
	async fn test_view_file_content_search_with_context() {
		let temp_file = create_test_file("alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "content": "gamma", "context": 1 }),
		};
		let output = execute_view(&call).await.unwrap();

		// Match + 1 context line on each side
		assert!(output.contains(&idl(2, "beta")), "context before: {output}");
		assert!(output.contains(&idl(3, "gamma")), "match line: {output}");
		assert!(output.contains(&idl(4, "delta")), "context after: {output}");
		// Context lines must NOT have a "-" prefix
		assert!(!output.contains("-beta"), "no rg dash prefix on context: {output}");
		assert!(!output.contains("-delta"), "no rg dash prefix on context: {output}");
	}

	fn view_call(workdir: &std::path::Path, parameters: serde_json::Value) -> McpToolCall {
		McpToolCall {
			tool_id: "test".to_string(),
			workdir: workdir.to_path_buf(),
			tool_name: "view".to_string(),
			parameters,
		}
	}

	fn flags_fixture() -> tempfile::TempDir {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("a.txt"), "TODO one\nplain\nTODO two\n").unwrap();
		std::fs::write(dir.path().join("b.txt"), "plain\nTODO three\n").unwrap();
		std::fs::write(dir.path().join("c.txt"), "nothing here\n").unwrap();
		dir
	}

	#[tokio::test]
	async fn test_view_flags_count_and_files_only_over_a_directory() {
		let dir = flags_fixture();

		let counts = execute_view(&view_call(
			dir.path(),
			json!({ "path": ".", "content": "TODO", "flags": "c" }),
		))
		.await
		.unwrap();
		assert_eq!(counts, "a.txt\t2\nb.txt\t1");

		let files = execute_view(&view_call(
			dir.path(),
			json!({ "path": ".", "content": "TODO", "flags": "l" }),
		))
		.await
		.unwrap();
		assert_eq!(files, "a.txt\nb.txt");

		let without = execute_view(&view_call(
			dir.path(),
			json!({ "path": ".", "content": "TODO", "flags": "vl" }),
		))
		.await
		.unwrap();
		assert_eq!(without, "a.txt\nb.txt\nc.txt", "every file has a line without TODO");

		let ignoring_case = execute_view(&view_call(
			dir.path(),
			json!({ "path": ".", "content": "todo", "flags": "il" }),
		))
		.await
		.unwrap();
		assert_eq!(ignoring_case, "a.txt\nb.txt");
	}

	#[tokio::test]
	async fn test_view_flags_on_a_single_file() {
		let dir = flags_fixture();

		let count = execute_view(&view_call(
			dir.path(),
			json!({ "path": "a.txt", "content": "TODO", "flags": "c" }),
		))
		.await
		.unwrap();
		assert_eq!(count, "a.txt\t2");

		let zero = execute_view(&view_call(
			dir.path(),
			json!({ "path": "c.txt", "content": "TODO", "flags": "c" }),
		))
		.await
		.unwrap();
		assert_eq!(zero, "c.txt\t0");

		let only = execute_view(&view_call(
			dir.path(),
			json!({ "path": "a.txt", "content": "TODO \\w+", "regex": true, "flags": "o" }),
		))
		.await
		.unwrap();
		assert_eq!(only, "1 TODO one\n3 TODO two");

		let inverted = execute_view(&view_call(
			dir.path(),
			json!({ "path": "a.txt", "content": "TODO", "flags": "v" }),
		))
		.await
		.unwrap();
		assert_eq!(inverted, idl(2, "plain"));

		// `i` ignores case for a literal and for a regex; without it the search is exact.
		for params in [
			json!({ "path": "a.txt", "content": "todo", "flags": "ic" }),
			json!({ "path": "a.txt", "content": "^todo", "regex": true, "flags": "ic" }),
		] {
			let ignoring_case = execute_view(&view_call(dir.path(), params)).await.unwrap();
			assert_eq!(ignoring_case, "a.txt\t2");
		}
		let exact = execute_view(&view_call(
			dir.path(),
			json!({ "path": "a.txt", "content": "todo", "flags": "c" }),
		))
		.await
		.unwrap();
		assert_eq!(exact, "a.txt\t0");

		// grep's `n` is accepted and changes nothing: lines are numbered either way.
		let numbered = execute_view(&view_call(
			dir.path(),
			json!({ "path": "a.txt", "content": "plain", "flags": "-n" }),
		))
		.await
		.unwrap();
		assert_eq!(numbered, idl(2, "plain"));
	}

	#[tokio::test]
	async fn test_view_flags_compact_rows_across_search_roots() {
		let dir = flags_fixture();
		let out = execute_view(&view_call(
			dir.path(),
			json!({ "path": "a.txt|b.txt", "content": "TODO", "flags": "c" }),
		))
		.await
		.unwrap();
		assert_eq!(out, "a.txt\t2\nb.txt\t1");
	}

	#[tokio::test]
	async fn test_view_flag_l_adds_size_and_mtime_to_listing_and_file() {
		let dir = flags_fixture();

		let listing = execute_view(&view_call(dir.path(), json!({ "path": ".", "flags": "l" })))
			.await
			.unwrap();
		let row: Vec<&str> = listing.lines().next().unwrap().split('\t').collect();
		assert_eq!(&row[..4], ["a.txt", "3L", "~7t", "24"], "got: {listing}");
		assert!(row[4].ends_with('Z') && row[4].contains('T'), "mtime is UTC: {listing}");

		let plain = execute_view(&view_call(dir.path(), json!({ "path": "." })))
			.await
			.unwrap();
		assert_eq!(
			plain.lines().next().unwrap(),
			"a.txt\t3L\t~7t",
			"default listing is unchanged"
		);

		let file = execute_view(&view_call(dir.path(), json!({ "path": "b.txt", "flags": "l" })))
			.await
			.unwrap();
		let row: Vec<&str> = file.split('\t').collect();
		assert_eq!(&row[..2], ["b.txt", "17"], "got: {file}");
		assert!(!file.contains("TODO"), "the file is not read: {file}");
	}

	#[tokio::test]
	async fn test_view_flags_errors_name_the_misuse() {
		let dir = flags_fixture();

		let unknown = execute_view(&view_call(
			dir.path(),
			json!({ "path": ".", "content": "TODO", "flags": "w" }),
		))
		.await
		.unwrap_err()
		.to_string();
		assert!(unknown.contains("Unknown view flag 'w'"), "got: {unknown}");

		let no_search = execute_view(&view_call(dir.path(), json!({ "path": ".", "flags": "i" })))
			.await
			.unwrap_err()
			.to_string();
		assert!(no_search.contains("apply to a `content` search"), "got: {no_search}");

		let listing = execute_view(&view_call(dir.path(), json!({ "path": ".", "flags": "c" })))
			.await
			.unwrap_err()
			.to_string();
		assert!(listing.contains("apply to a `content` search"), "got: {listing}");

		let file = execute_view(&view_call(dir.path(), json!({ "path": "a.txt", "flags": "v" })))
			.await
			.unwrap_err()
			.to_string();
		assert!(file.contains("apply to a `content` search"), "got: {file}");
	}

	#[tokio::test]
	async fn test_view_file_content_search_multiple_matches_separated() {
		let temp_file = create_test_file("alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		// "eta" matches line 7 (eta) and line 8 (theta contains eta)
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "content": "eta" }),
		};
		let output = execute_view(&call).await.unwrap();

		assert!(output.contains(&idl(7, "eta")), "first match: {output}");
		assert!(output.contains(&idl(8, "theta")), "second match: {output}");
	}

	#[tokio::test]
	async fn test_view_file_content_search_blocks_have_no_separator() {
		// Non-adjacent blocks follow each other directly: the line numbers show the gap.
		let temp_file = create_test_file("a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "content": "^(a|j)$", "regex": true }),
		};
		let output = execute_view(&call).await.unwrap();
		assert_eq!(output, format!("{}\n{}", idl(1, "a"), idl(10, "j")));
	}

	#[tokio::test]
	async fn test_view_file_content_search_context_same_format_as_view_lines() {
		// The output format must be identical to what view with lines= produces
		let temp_file = create_test_file("alpha\nbeta\ngamma\ndelta\nepsilon\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		// Get the line via content search
		let search_call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "content": "gamma" }),
		};
		let search_output = execute_view(&search_call).await.unwrap();

		// Get the same line via lines range
		let lines_call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": path, "start": 3, "end": 3 }),
		};
		let lines_output = execute_view(&lines_call).await.unwrap();

		// The matched line must appear in both outputs with the same prefix format
		// (lines_output may include surrounding context lines, so we check the specific line)
		let search_line = search_output.lines().find(|l| l.contains("gamma")).unwrap_or("");
		let lines_line = lines_output.lines().find(|l| l.contains("gamma")).unwrap_or("");

		assert_eq!(
			search_line, lines_line,
			"content search and lines view must produce identical line format"
		);
	}

	#[tokio::test]
	async fn test_view_single_file_with_line_range() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("test.txt");
		fs::write(&file_path, "line 1\nline 2\nline 3\nline 4\nline 5\n")
			.await
			.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_path.to_string_lossy(),
				"start": 2, "end": 4
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(content.contains(&idl(2, "line 2")), "Should show line 2: {content}");
		assert!(content.contains(&idl(3, "line 3")), "Should show line 3: {content}");
		assert!(content.contains(&idl(4, "line 4")), "Should show line 4: {content}");
	}

	#[tokio::test]
	async fn test_view_rejects_path_array() {
		// Multi-file view was removed: an array path errors and points to parallel calls.
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_a = temp_dir.path().join("a.txt");
		let file_b = temp_dir.path().join("b.txt");
		fs::write(&file_a, "a1\na2\n").await.unwrap();
		fs::write(&file_b, "b1\nb2\n").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": [file_a.to_string_lossy(), file_b.to_string_lossy()]
			}),
		};

		let err = execute_view(&call).await.unwrap_err();
		assert!(
			err.to_string().contains("join them with `|`"),
			"an array path is rejected with the form that reads several paths: {err}"
		);
	}

	#[tokio::test]
	async fn test_view_start_only_reads_to_eof() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_a = temp_dir.path().join("a.txt");
		// 20 distinct lines so the smart renderer elides the gap before `start`.
		let body: String = (1..=20).map(|i| format!("L{i:02}\n")).collect();
		fs::write(&file_a, &body).await.unwrap();

		// start only → from that line to end of file (earlier lines elided).
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_a.to_string_lossy(),
				"start": 10
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(
			content.contains(&idl(10, "L10")) && content.contains(&idl(20, "L20")),
			"start-only should show from line 10 to EOF: {content}"
		);
		assert!(
			content.ends_with("[end of file, 20 lines total]"),
			"range to EOF ends with the total-line marker: {content}"
		);
		assert!(
			!content.contains("L05"),
			"line 5 should be elided, not shown: {content}"
		);
	}

	#[tokio::test]
	async fn test_view_whole_file_when_no_range() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_a = temp_dir.path().join("a.txt");
		fs::write(&file_a, "a1\na2\na3\n").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": file_a.to_string_lossy() }),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(
			content.contains(&idl(1, "a1")) && content.contains(&idl(3, "a3")),
			"No range should show the whole file: {content}"
		);
	}

	#[tokio::test]
	async fn test_view_lines_flat_range_works() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_a = temp_dir.path().join("a.txt");
		fs::write(&file_a, "a1\na2\na3\na4\na5\n").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file_a.to_string_lossy(),
				"start": 2, "end": 4
			}),
		};

		let content = execute_view(&call).await.unwrap();
		assert!(
			content.contains(&idl(2, "a2")) && content.contains(&idl(4, "a4")),
			"Flat range should show lines 2-4: {content}"
		);
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn test_atomic_write_preserves_executable_bit() {
		use crate::mcp::fs::text_editing::atomic_write;
		use std::os::unix::fs::PermissionsExt;

		let temp_dir = tempfile::TempDir::new().unwrap();
		let file_path = temp_dir.path().join("script.sh");
		fs::write(&file_path, "#!/bin/sh\necho old\n").await.unwrap();
		fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o755))
			.await
			.unwrap();

		atomic_write(&PathSource::from(&file_path), "#!/bin/sh\necho new\n")
			.await
			.unwrap();

		let mode = fs::metadata(&file_path).await.unwrap().permissions().mode() & 0o777;
		assert_eq!(mode, 0o755, "atomic_write must preserve original mode (got {mode:o})");
	}
	#[tokio::test]
	async fn test_text_edit_delete_removes_file_and_supports_undo() {
		let temp_file = create_test_file("hello world\n").await;
		let path = temp_file.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "text_edit".to_string(),
			parameters: json!({
				"command": "delete",
				"path": path,
			}),
		};
		let result = crate::mcp::fs::core::execute_text_edit(&call).await.unwrap();
		assert!(result.contains("Successfully deleted"), "got: {result}");
		assert!(!temp_file.path().exists(), "file should be gone");

		let undo_call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "text_edit".to_string(),
			parameters: json!({
				"command": "undo_edit",
				"path": path,
			}),
		};
		crate::mcp::fs::core::execute_text_edit(&undo_call).await.unwrap();
		let restored = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(restored, "hello world\n");
	}

	#[tokio::test]
	async fn test_text_edit_create_overwrites_only_when_asked_and_supports_undo() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let path = temp_dir.path().join("note.txt").to_string_lossy().to_string();
		let edit = |parameters: serde_json::Value| {
			let call = McpToolCall::test_call("text_edit", parameters);
			async move { crate::mcp::fs::core::execute_text_edit(&call).await }
		};

		edit(json!({ "command": "create", "path": path, "file_text": "first\n" }))
			.await
			.unwrap();

		let refused = edit(json!({ "command": "create", "path": path, "file_text": "second\n" }))
			.await
			.unwrap_err()
			.to_string();
		assert!(refused.contains("overwrite: true"), "got: {refused}");
		assert_eq!(fs::read_to_string(&path).await.unwrap(), "first\n");

		let replaced = edit(json!({
			"command": "create",
			"path": path,
			"file_text": "second\n",
			"overwrite": true
		}))
		.await
		.unwrap();
		assert!(replaced.contains("overwritten"), "got: {replaced}");
		assert_eq!(fs::read_to_string(&path).await.unwrap(), "second\n");

		edit(json!({ "command": "undo_edit", "path": path })).await.unwrap();
		assert_eq!(fs::read_to_string(&path).await.unwrap(), "first\n");

		// On a path that does not exist yet, overwrite is a plain create.
		let fresh = temp_dir.path().join("fresh.txt").to_string_lossy().to_string();
		edit(json!({ "command": "create", "path": fresh, "file_text": "x", "overwrite": true }))
			.await
			.unwrap();
		assert_eq!(fs::read_to_string(&fresh).await.unwrap(), "x");

		let directory = temp_dir.path().to_string_lossy().to_string();
		let not_a_file = edit(json!({
			"command": "create",
			"path": directory,
			"file_text": "x",
			"overwrite": true
		}))
		.await
		.unwrap_err()
		.to_string();
		assert!(not_a_file.contains("is a directory"), "got: {not_a_file}");
	}

	#[tokio::test]
	async fn test_text_edit_delete_missing_file_errors() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let path = temp_dir.path().join("nope.txt").to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "text_edit".to_string(),
			parameters: json!({
				"command": "delete",
				"path": path,
			}),
		};
		let err = crate::mcp::fs::core::execute_text_edit(&call).await.unwrap_err();
		assert!(err.to_string().contains("does not exist"), "got: {err}");
	}

	#[tokio::test]
	async fn test_text_edit_delete_directory_errors() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let path = temp_dir.path().to_string_lossy().to_string();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "text_edit".to_string(),
			parameters: json!({
				"command": "delete",
				"path": path,
			}),
		};
		let err = crate::mcp::fs::core::execute_text_edit(&call).await.unwrap_err();
		assert!(err.to_string().contains("directory"), "got: {err}");
	}

	// ── Regex + encoding tests for view content search ─────────────────────────

	#[tokio::test]
	async fn test_view_regex_alternation_in_directory() {
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		stdfs::write(dir.path().join("a.txt"), "TODO: fix\nok\nFIXME: bug\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": dir.path().to_str().unwrap(),
				"content": "TODO|FIXME",
				"regex": true,
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("TODO: fix"), "got: {out}");
		assert!(out.contains("FIXME: bug"), "got: {out}");
	}

	#[tokio::test]
	async fn test_view_regex_case_insensitive() {
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		stdfs::write(dir.path().join("log.txt"), "ok\nERROR: boom\nError again\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": dir.path().to_str().unwrap(),
				"content": "(?i)error",
				"regex": true,
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("ERROR: boom"), "got: {out}");
		assert!(out.contains("Error again"), "got: {out}");
	}

	#[tokio::test]
	async fn test_view_regex_invalid_pattern_errors() {
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		std::fs::write(dir.path().join("a.txt"), "anything\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": dir.path().to_str().unwrap(),
				"content": "[unclosed",
				"regex": true,
			}),
		};
		let err = execute_view(&call).await.unwrap_err();
		assert!(err.to_string().to_lowercase().contains("regex"), "got: {err}");
	}

	#[tokio::test]
	async fn test_view_literal_treats_regex_chars_as_text() {
		// Regression guard: with regex=false the pattern "()" must match literal parens.
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		stdfs::write(dir.path().join("a.rs"), "fn main()\nlet x = 1;\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": dir.path().to_str().unwrap(),
				"content": "main()",
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("fn main()"), "got: {out}");
	}

	#[tokio::test]
	async fn test_view_finds_match_in_latin1_file() {
		// Latin-1 byte 0xE9 = "é". std::fs::read_to_string would have failed;
		// from_utf8_lossy replaces it with U+FFFD but preserves line layout
		// so the search still finds surrounding ASCII content.
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		let mut bytes = b"caf".to_vec();
		bytes.push(0xE9); // é in Latin-1, invalid UTF-8
		bytes.extend_from_slice(b" MARKER here\nplain ascii\n");
		stdfs::write(dir.path().join("non_utf8.txt"), &bytes).unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": dir.path().to_str().unwrap(),
				"content": "MARKER",
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("MARKER here"), "got: {out}");
	}

	#[tokio::test]
	async fn test_view_single_file_regex_search() {
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		let file = dir.path().join("code.rs");
		stdfs::write(&file, "fn alpha() {}\nfn beta() {}\nstruct Gamma;\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file.to_str().unwrap(),
				"content": r"^fn \w+",
				"regex": true,
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("fn alpha"), "got: {out}");
		assert!(out.contains("fn beta"), "got: {out}");
		assert!(!out.contains("Gamma"), "regex anchored to fn — got: {out}");
	}

	#[tokio::test]
	async fn test_view_parallel_scan_preserves_order() {
		// Many files: confirm hits returned in deterministic alphabetic order.
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		for i in 0..40 {
			stdfs::write(
				dir.path().join(format!("file_{i:03}.txt")),
				format!("HIT line in file {i}\n"),
			)
			.unwrap();
		}

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": dir.path().to_str().unwrap(),
				"content": "HIT",
			}),
		};
		let out = execute_view(&call).await.unwrap();

		// Verify ordering: file_000 must appear before file_039.
		let p000 = out.find("file_000.txt").expect("file_000 missing");
		let p039 = out.find("file_039.txt").expect("file_039 missing");
		assert!(p000 < p039, "ordering not preserved");
		// All 40 files should have been matched.
		assert_eq!(out.matches("HIT line").count(), 40);
	}

	#[tokio::test]
	async fn test_view_refuses_a_result_too_large_to_deliver() {
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		let line = format!("needle {}\n", "x".repeat(1024 * 1024 - 8));
		let write_files = |range: std::ops::Range<usize>| {
			for i in range {
				stdfs::write(dir.path().join(format!("f{i}.txt")), &line).unwrap();
			}
		};
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": dir.path().to_str().unwrap(), "content": "needle" }),
		};

		// Under the limit the result comes back whole, long lines included.
		write_files(0..7);
		let out = execute_view(&call).await.unwrap();
		assert_eq!(out.matches("needle").count(), 7);
		assert!(out.len() > 7 * 1024 * 1024);

		// Past it the call fails with the size, instead of a message the client's
		// transport would drop along with the whole connection.
		write_files(7..9);
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(err.starts_with("Result is 9.0 MB, too large"), "err: {err}");
		assert!(err.contains("Narrow `path`, `pattern` or `content`"), "err: {err}");
	}

	#[tokio::test]
	async fn test_view_content_search_accepts_pipe_separated_literal_roots() {
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		stdfs::create_dir(dir.path().join("docs")).unwrap();
		stdfs::create_dir(dir.path().join("scripts")).unwrap();
		stdfs::write(dir.path().join("docs/guide.md"), "before\nupdate_benchmark.py\nafter\n").unwrap();
		stdfs::write(dir.path().join("scripts/run.py"), "# update_benchmark.py\n").unwrap();
		stdfs::write(dir.path().join("BENCHMARK.md"), "Use update_benchmark.py here.\n").unwrap();
		stdfs::write(dir.path().join("outside.txt"), "update_benchmark.py\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": "docs|scripts|BENCHMARK.md",
				"content": "update_benchmark.py",
				"context": 1,
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("docs/guide.md"), "got: {out}");
		assert!(out.contains("scripts/run.py"), "got: {out}");
		assert!(out.contains("BENCHMARK.md:"), "got: {out}");
		assert!(out.contains("before") && out.contains("after"), "got: {out}");
		assert!(!out.contains("outside.txt"), "got: {out}");
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn test_view_existing_pipe_path_takes_precedence_over_search_roots() {
		use std::fs as stdfs;
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		stdfs::write(dir.path().join("left|right"), "unique needle\n").unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": "left|right",
				"content": "needle",
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("unique needle"), "got: {out}");
	}

	#[tokio::test]
	async fn test_view_path_list_reads_each_path_in_its_own_section() {
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		tokio::fs::write(dir.path().join("a.txt"), "a1\na2\na3\n")
			.await
			.unwrap();
		tokio::fs::write(dir.path().join("b.txt"), "b1\nb2\n").await.unwrap();
		let view = |parameters: serde_json::Value| McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters,
		};

		// Whole files, one section each, in the order named.
		let out = execute_view(&view(json!({ "path": "a.txt | b.txt" }))).await.unwrap();
		assert!(out.starts_with(&format!("a.txt:\n{}", idl(1, "a1"))), "{out}");
		assert!(out.contains(&format!("\n\nb.txt:\n{}", idl(1, "b1"))), "{out}");
		assert!(out.contains(&idl(3, "a3")) && out.contains(&idl(2, "b2")), "{out}");

		// The call's other parameters apply to every path.
		let out = execute_view(&view(json!({ "path": "a.txt|b.txt", "start": 2, "end": 2 })))
			.await
			.unwrap();
		assert!(out.contains(&idl(2, "a2")) && out.contains(&idl(2, "b2")), "{out}");
		assert!(!out.contains(&idl(1, "a1")) && !out.contains(&idl(3, "a3")), "{out}");

		// A span without `path` reads every path of the list; one with `path` reads that file.
		let spans = json!([{ "start": 2, "end": 2 }, { "path": "a.txt", "start": 3 }]);
		let out = execute_view(&view(json!({ "path": "a.txt|b.txt", "ranges": spans })))
			.await
			.unwrap();
		assert!(
			out.starts_with(&format!("a.txt:\n{}\n{}", idl(2, "a2"), idl(3, "a3"))),
			"{out}"
		);
		assert!(out.contains(&format!("\n\nb.txt:\n{}", idl(2, "b2"))), "{out}");

		// A path that cannot be read is reported in its section; the others still come back.
		let out = execute_view(&view(json!({ "path": "a.txt|gone.txt" }))).await.unwrap();
		assert!(out.contains(&idl(1, "a1")), "{out}");
		assert!(out.contains("gone.txt:\nPath not found: gone.txt"), "{out}");

		// Nothing readable is an error that names every path.
		let err = execute_view(&view(json!({ "path": "docs|scripts" })))
			.await
			.unwrap_err()
			.to_string();
		assert!(
			err.contains("docs:\nPath not found") && err.contains("scripts:\nPath not found"),
			"got: {err}"
		);
	}

	#[tokio::test]
	async fn test_view_path_list_lists_directories_and_names_images() {
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		tokio::fs::create_dir(dir.path().join("sub")).await.unwrap();
		tokio::fs::write(dir.path().join("sub/inner.txt"), "inner\n")
			.await
			.unwrap();
		tokio::fs::write(dir.path().join("pic.png"), b"\x89PNG\r\n\x1a\n")
			.await
			.unwrap();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": "sub|pic.png" }),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.starts_with("sub:\n") && out.contains("inner.txt"), "{out}");
		assert!(
			out.contains("pic.png:\nimage file: view it in a call of its own"),
			"{out}"
		);
	}

	#[tokio::test]
	async fn test_view_path_list_ties_each_hint_to_its_path() {
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		tokio::fs::write(dir.path().join("a.txt"), "a1\na2\na3\n")
			.await
			.unwrap();
		tokio::fs::write(dir.path().join("b.txt"), "b1\nb2\n").await.unwrap();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": "a.txt|b.txt", "start": 1, "end": 50 }),
		};
		let hints = crate::mcp::request_ctx::with_request_context(None, async {
			execute_view(&call).await.unwrap();
			crate::mcp::request_ctx::drain_hints()
		})
		.await;
		for expected in ["a.txt: Range clamped to [1, 3]", "b.txt: Range clamped to [1, 2]"] {
			assert!(
				hints.iter().any(|hint| hint.starts_with(expected)),
				"expected {expected:?} in {hints:?}"
			);
		}
	}

	#[tokio::test]
	async fn test_view_rejects_an_empty_path() {
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		tokio::fs::write(dir.path().join("a.txt"), "needle here\n")
			.await
			.unwrap();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": "", "content": "needle" }),
		};
		let err = execute_view(&call).await.expect_err("an empty path names nothing");
		assert!(
			err.to_string().contains("path"),
			"the error has to name the parameter: {err}"
		);
	}

	#[tokio::test]
	async fn test_view_pipe_search_rejects_unsafe_or_wasteful_root_lists() {
		use tempfile::TempDir;

		let dir = TempDir::new().unwrap();
		let too_many = (0..33).map(|i| format!("root{i}")).collect::<Vec<_>>().join("|");
		let oversized = format!("{}|other", "a".repeat(8192));
		let long_missing = format!("{}|other", "a".repeat(8000));
		for (path, expected) in [
			("docs||scripts".to_string(), "non-empty"),
			("docs|docs".to_string(), "duplicate path"),
			("docs|\nsecret".to_string(), "control characters"),
			(too_many, "32-path limit"),
			(oversized, "8192-byte limit"),
			(long_missing, "No search root found"),
		] {
			let call = McpToolCall {
				tool_id: "test".to_string(),
				workdir: dir.path().to_path_buf(),
				tool_name: "view".to_string(),
				parameters: json!({ "path": path, "content": "needle" }),
			};
			let err = execute_view(&call).await.unwrap_err().to_string();
			assert!(err.contains(expected), "expected {expected:?}, got: {err}");
			assert!(err.len() < 500, "error echoed oversized input: {} bytes", err.len());
		}

		// Roots are alternatives: probing "a|b" where only one exists searches the one
		// that does instead of failing the whole call.
		let first_root = dir.path().join("first");
		tokio::fs::create_dir(&first_root).await.unwrap();
		tokio::fs::write(first_root.join("f.txt"), "needle here\n")
			.await
			.unwrap();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": "first|missing", "content": "needle" }),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains("needle"), "present root not searched: {out}");

		// Preflight still precedes the search: with no root present the roots are
		// reported rather than the invalid regex that would be used later.
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": "gone|missing",
				"content": "[",
				"regex": true
			}),
		};
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(err.contains("No search root found"), "got: {err}");
		assert!(!err.contains("Invalid regex"), "searched before preflight: {err}");
	}

	// ===== SIMPLIFIED LINE-TARGETING COVERAGE =====

	#[tokio::test]
	async fn test_batch_edit_rejects_mixed_number_and_id() {
		// A replace with a numeric `start` and an id `end` (or vice versa) must be
		// rejected, and the file left untouched.
		let content = "alpha\nbeta\ngamma\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [{
					"operation": "replace",
					"start": 2, "end": lid(content, 2),
					"content": "NOPE"
				}]
			}),
		};
		let err = execute_batch_edit(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("line ids"),
			"should reject plain-number replace targets: {err}"
		);
		let after = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(after, content, "file must be unchanged on rejected op");
	}

	#[tokio::test]
	async fn test_view_with_id_endpoints() {
		// view start/end accept line ids; the position part selects the span.
		// Out-of-range lines never render; a trailing marker reports what remains.
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("v.txt");
		let body: String = (1..=20).map(|i| format!("v{i}\n")).collect();
		fs::write(&file, &body).await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({
				"path": file.to_string_lossy(),
				"start": lid(&body, 10),
				"end": lid(&body, 10)
			}),
		};
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains(&idl(10, "v10")), "should render line 10: {out}");
		assert!(!out.contains(&idl(5, "v5")), "elided line 5 must not render: {out}");
		assert!(
			out.ends_with("[... 10 more lines, 20 total]"),
			"trailing range marker present: {out}"
		);
	}

	#[tokio::test]
	async fn test_view_start_after_end_reads_the_named_range() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("v.txt");
		fs::write(&file, "a\nb\nc\nd\ne\n").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": file.to_string_lossy(), "start": 4, "end": 2 }),
		};
		// Transposed endpoints still name exactly one range, so it is served rather
		// than costing a round-trip to be told to swap two numbers.
		let out = execute_view(&call).await.unwrap();
		assert!(
			out.contains(" b") && out.contains(" c") && out.contains(" d"),
			"expected lines 2..4: {out}"
		);
		assert!(!out.contains(" a") && !out.contains(" e"), "range not honoured: {out}");
	}

	fn view_ranges_call(file: &std::path::Path, extra: serde_json::Value) -> McpToolCall {
		let mut parameters = json!({ "path": file.to_string_lossy() });
		if let (Some(target), Some(extra)) = (parameters.as_object_mut(), extra.as_object()) {
			target.extend(extra.clone());
		}
		McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters,
		}
	}

	#[tokio::test]
	async fn test_view_ranges_reads_several_spans_in_one_call() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("r.txt");
		let body: String = (1..=20).map(|i| format!("L{i:02}\n")).collect();
		fs::write(&file, &body).await.unwrap();

		// Unsorted, with a line id endpoint: spans render in file order.
		let call = view_ranges_call(
			&file,
			json!({ "ranges": [{ "start": 15, "end": 16 }, { "start": crate::utils::line_hash::line_id(3, "L03"), "end": 4 }] }),
		);
		let out = execute_view(&call).await.unwrap();
		let expected = [
			idl(3, "L03"),
			idl(4, "L04"),
			"[... 10 lines omitted]".to_string(),
			idl(15, "L15"),
			idl(16, "L16"),
			"[... 4 more lines, 20 total]".to_string(),
		]
		.join("\n");
		assert_eq!(out, expected);
	}

	#[tokio::test]
	async fn test_view_ranges_merges_overlapping_and_adjacent_spans() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("r.txt");
		fs::write(&file, "a\nb\nc\nd\ne\nf\n").await.unwrap();

		let call = view_ranges_call(
			&file,
			json!({ "ranges": [{ "start": 1, "end": 2 }, { "start": 3, "end": 3 }, { "start": 2, "end": 4 }, { "start": -1, "end": -1 }] }),
		);
		let out = execute_view(&call).await.unwrap();
		assert_eq!(out.matches(" b").count(), 1, "overlap must render once: {out}");
		assert!(
			out.contains(&format!("{}\n[... 1 lines omitted]\n{}", idl(4, "d"), idl(6, "f"))),
			"{out}"
		);
		assert!(out.ends_with("[end of file, 6 lines total]"), "{out}");
	}

	#[tokio::test]
	async fn test_view_ranges_rejects_malformed_or_conflicting_input() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("r.txt");
		fs::write(&file, "a\nb\nc\n").await.unwrap();

		let cases = [
			(json!({ "ranges": [] }), "at least one span"),
			(json!({ "ranges": [5] }), "`ranges[0]` must be an object"),
			(
				json!({ "ranges": [{ "start": 1, "end": "x:zz" }] }),
				"Invalid 'ranges[0].end'",
			),
			(json!({ "ranges": { "start": 1, "end": 2 } }), "must be an array"),
			(
				json!({ "ranges": [{ "start": 1, "end": 2 }], "start": 1 }),
				"cannot be combined with `start`/`end`",
			),
			(
				json!({ "ranges": [{ "start": 1, "end": 2 }], "content": "a" }),
				"cannot be combined with `content`",
			),
			(
				json!({ "ranges": [{ "start": 1, "end": 2 }], "flags": "s" }),
				"`start`/`end`/`ranges`",
			),
		];
		for (extra, expected) in cases {
			let err = execute_view(&view_ranges_call(&file, extra.clone()))
				.await
				.unwrap_err()
				.to_string();
			assert!(err.contains(expected), "{extra}: expected {expected:?} in {err}");
		}
	}

	#[tokio::test]
	async fn test_view_ranges_on_empty_file_is_graceful() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("empty.txt");
		fs::write(&file, "").await.unwrap();

		let call = view_ranges_call(&file, json!({ "ranges": [{ "start": 2, "end": 5 }] }));
		assert_eq!(execute_view(&call).await.unwrap(), "[empty file, 0 lines]");
	}

	#[tokio::test]
	async fn test_view_ranges_default_to_the_first_and_last_line() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("r.txt");
		fs::write(&file, "a\nb\nc\nd\ne\nf\n").await.unwrap();

		let call = view_ranges_call(&file, json!({ "ranges": [{ "end": 2 }, { "start": 5 }] }));
		let out = execute_view(&call).await.unwrap();
		let expected = format!(
			"{}\n{}\n[... 2 lines omitted]\n{}\n{}",
			idl(1, "a"),
			idl(2, "b"),
			idl(5, "e"),
			idl(6, "f")
		);
		assert!(out.starts_with(&expected), "{out}");
		assert!(out.ends_with("[end of file, 6 lines total]"), "{out}");
	}

	#[tokio::test]
	async fn test_view_ranges_reads_spans_of_several_files() {
		let temp_dir = tempfile::TempDir::new().unwrap();
		let first = temp_dir.path().join("first.txt");
		let second = temp_dir.path().join("second.txt");
		let body = |tag: &str| (1..=9).map(|i| format!("{tag}{i}\n")).collect::<String>();
		fs::write(&first, body("f")).await.unwrap();
		fs::write(&second, body("s")).await.unwrap();
		let first_path = first.to_string_lossy().to_string();
		let second_path = second.to_string_lossy().to_string();

		// A span names its file; one without `path` reads the call's `path`. Files come
		// back in the order they first appear, each with its spans sorted and merged.
		let call = view_ranges_call(
			&first,
			json!({ "ranges": [
				{ "path": second_path, "start": 2, "end": 3 },
				{ "start": 8 },
				{ "path": second_path, "end": 1 },
			] }),
		);
		let out = execute_view(&call).await.unwrap();
		let second_section = format!(
			"{second_path}:\n{}\n{}\n{}\n[... 6 more lines, 9 total]",
			idl(1, "s1"),
			idl(2, "s2"),
			idl(3, "s3")
		);
		let first_section = format!("\n\n{first_path}:\n{}\n{}", idl(8, "f8"), idl(9, "f9"));
		assert!(out.starts_with(&second_section), "{out}");
		assert!(out.contains(&first_section), "{out}");
		assert!(out.ends_with("[end of file, 9 lines total]"), "{out}");

		// A file that cannot be read is reported in its section beside the others.
		let call = view_ranges_call(
			&first,
			json!({ "ranges": [{ "start": 1, "end": 1 }, { "path": "/nonexistent/gone.txt" }] }),
		);
		let out = execute_view(&call).await.unwrap();
		assert!(out.contains(&idl(1, "f1")), "{out}");
		assert!(out.contains("/nonexistent/gone.txt:\nPath not found"), "{out}");

		// The rules of `ranges` are checked once for the call, with the caller's indexes.
		let cases = [
			(
				json!({ "ranges": [{ "path": second_path, "start": 1 }], "content": "s" }),
				"cannot be combined with `content`",
			),
			(
				json!({ "ranges": [{ "path": second_path }, { "start": "x:zz" }] }),
				"Invalid 'ranges[1].start'",
			),
			(
				json!({ "ranges": [{ "path": "" }] }),
				"`ranges[0].path` must be a non-empty path string",
			),
		];
		for (extra, expected) in cases {
			let err = execute_view(&view_ranges_call(&first, extra.clone()))
				.await
				.unwrap_err()
				.to_string();
			assert!(err.contains(expected), "{extra}: expected {expected:?} in {err}");
		}
	}

	#[tokio::test]
	async fn test_view_nonexistent_path_names_path_and_resolution() {
		let temp_dir = tempfile::TempDir::new().unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: temp_dir.path().to_path_buf(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": "app/src/Plugin", "pattern": "Model.php" }),
		};
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("Path not found") && err.contains("app/src/Plugin"),
			"error must name the missing path: {err}"
		);
		assert!(
			err.contains(temp_dir.path().to_string_lossy().as_ref()),
			"error must show the resolved absolute path: {err}"
		);
	}

	#[tokio::test]
	async fn test_view_range_on_empty_file_is_graceful() {
		// An explicit marker distinguishes an empty file from a missing tool response.
		let temp_dir = tempfile::TempDir::new().unwrap();
		let file = temp_dir.path().join("empty.txt");
		fs::write(&file, "").await.unwrap();

		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "view".to_string(),
			parameters: json!({ "path": file.to_string_lossy(), "start": 5, "end": 10 }),
		};
		let out = execute_view(&call).await.unwrap();
		assert_eq!(out, "[empty file, 0 lines]");
	}

	#[tokio::test]
	async fn test_batch_edit_multi_op_diff_uses_final_positions() {
		// Regression: with two replaces where the earlier one changes the line count, the
		// diff for the later op must reference its FINAL line position, not its original one.
		let content = "a\nb\nc\nd\n";
		let temp_file = create_test_file(content).await;
		let path = temp_file.path().to_string_lossy().to_string();
		let call = McpToolCall {
			tool_id: "test".to_string(),
			workdir: std::env::current_dir().unwrap_or_default(),
			tool_name: "batch_edit".to_string(),
			parameters: json!({
				"path": path,
				"operations": [
					{"operation": "replace", "start": lid(content, 1), "end": lid(content, 1), "content": "X\nY"},
					{"operation": "replace", "start": lid(content, 3), "end": lid(content, 3), "content": "Z"}
				]
			}),
		};
		let diff = execute_batch_edit(&call).await.unwrap();

		// On-disk content is correct: a→X,Y (line-count +1) shifts c→Z to line 4.
		let after = fs::read_to_string(temp_file.path()).await.unwrap();
		assert_eq!(after, "X\nY\nb\nZ\nd\n");

		// Diff reflects final positions with fresh ids: X@1, Y@2, Z@4 — never the
		// pre-shift Z@3.
		assert!(diff.contains(&format!("+{}", idl(1, "X"))), "diff: {diff}");
		assert!(diff.contains(&format!("+{}", idl(2, "Y"))), "diff: {diff}");
		assert!(diff.contains(&format!("+{}", idl(4, "Z"))), "diff: {diff}");
		assert!(
			!diff.contains(&format!("+{}", idl(3, "Z"))),
			"stale pre-shift position in diff: {diff}"
		);
	}

	// ── Remote filesystem integration tests ─────────────────────────────
	//
	// These tests exercise the full remote I/O path (SFTP over SSH) against a
	// real host. They are gated behind the `OCTOFS_TEST_SSH_HOST` environment
	// variable so CI without an SSH target skips them automatically.
	//
	// To run locally:
	//   OCTOFS_TEST_SSH_HOST=host \
	//   OCTOFS_TEST_SSH_USER=user \
	//   OCTOFS_TEST_SSH_PORT=2222 \
	//   OCTOFS_TEST_SSH_KEY=/path/to/key \
	//   cargo test remote_
	// Without OCTOFS_TEST_SSH_HOST every test below returns immediately, so the
	// suite stays green on machines with no SSH server (CI starts one).
	fn remote_test_prefix() -> Option<String> {
		let host = std::env::var("OCTOFS_TEST_SSH_HOST").ok()?;
		let user = std::env::var("OCTOFS_TEST_SSH_USER")
			.unwrap_or_else(|_| std::env::var("USER").unwrap_or_else(|_| "root".to_string()));
		let port = std::env::var("OCTOFS_TEST_SSH_PORT").unwrap_or_else(|_| "22".to_string());
		// Unique per-test temp dir under /tmp to avoid collisions.
		let pid = std::process::id();
		Some(format!("ssh://{user}@{host}:{port}/tmp/octofs_test_{pid}"))
	}

	/// Initialize the SFTP pool once for all remote tests.
	fn ensure_sftp_pool() {
		use std::sync::Once;
		static INIT: Once = Once::new();
		INIT.call_once(|| {
			let key_path = std::env::var("OCTOFS_TEST_SSH_KEY").ok();
			let config = crate::mcp::fs::remote::SshConfig {
				key_path,
				timeout: std::time::Duration::from_secs(30),
			};
			crate::mcp::fs::remote::init_sftp_pool(config);
		});
	}

	/// Create a fresh remote test directory and return its ssh:// prefix.
	async fn setup_remote_dir() -> String {
		ensure_sftp_pool();
		let prefix = remote_test_prefix().expect("OCTOFS_TEST_SSH_HOST not set");
		let source = crate::mcp::fs::remote::parse_path_source(&prefix);
		crate::mcp::fs::remote::io_create_dir_all(&source)
			.await
			.expect("Failed to create remote test dir");
		prefix
	}

	/// Clean up the remote test directory.
	async fn cleanup_remote_dir(prefix: &str) {
		// Best-effort: remove files we created. SFTP rmdir is not exposed,
		// so we rely on /tmp being cleaned by the host OS.
		let _ = prefix;
	}

	/// One runtime for every remote test: the global SFTP pool caches a session
	/// whose background tasks are bound to the runtime that created it. A
	/// per-test runtime (what `#[tokio::test]` builds) drops those tasks when the
	/// first test finishes, and every later test reusing the cached session
	/// fails with "sender dropped". One shared runtime keeps the pool alive.
	fn remote_runtime() -> &'static tokio::runtime::Runtime {
		static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
		RUNTIME.get_or_init(|| {
			tokio::runtime::Builder::new_multi_thread()
				.enable_all()
				.build()
				.expect("remote test runtime")
		})
	}

	#[test]
	fn remote_view_create_and_read() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/hello.txt");

			// Create a file via text_edit
			let call = McpToolCall::test_call(
				"text_edit",
				json!({
					"command": "create",
					"path": file_path,
					"file_text": "line one\nline two\nline three\n"
				}),
			);
			let result = crate::mcp::fs::core::execute_text_edit(&call).await;
			assert!(result.is_ok(), "create failed: {:?}", result.err());

			// View it back
			let view_call = McpToolCall::test_call(
				"view",
				json!({
					"path": file_path
				}),
			);
			let content = execute_view(&view_call).await.expect("view failed");
			assert!(content.contains("line one"), "content: {content}");
			assert!(content.contains("line three"), "content: {content}");

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_str_replace() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/replace.txt");

			// Create initial content
			let call = McpToolCall::test_call(
				"text_edit",
				json!({
					"command": "create",
					"path": file_path,
					"file_text": "alpha\nbeta\ngamma\n"
				}),
			);
			crate::mcp::fs::core::execute_text_edit(&call).await.unwrap();

			// Replace beta -> BETA
			let source = crate::mcp::fs::remote::parse_path_source(&file_path);
			let diff = crate::mcp::fs::text_editing::str_replace_spec(&source, "beta", "BETA", false)
				.await
				.expect("str_replace failed");
			assert!(diff.contains("BETA"), "diff: {diff}");

			// Verify on disk
			let content = crate::mcp::fs::remote::io_read_to_string(&source).await.unwrap();
			assert!(content.contains("BETA"), "content: {content}");
			assert!(!content.contains("beta"), "content: {content}");

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_batch_edit() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/batch.txt");

			// Create initial content
			let remote_content = "one\ntwo\nthree\nfour\nfive\n";
			let call = McpToolCall::test_call(
				"text_edit",
				json!({
					"command": "create",
					"path": file_path,
					"file_text": remote_content
				}),
			);
			crate::mcp::fs::core::execute_text_edit(&call).await.unwrap();

			// Replace lines 2-3 (two -> TWO, three -> REPLACED) by line id
			let batch_call = McpToolCall::test_call(
				"batch_edit",
				json!({
					"path": file_path,
					"operations": [
						{
							"operation": "replace",
							"start": lid(remote_content, 2),
							"end": lid(remote_content, 3),
							"content": "TWO\nREPLACED"
						}
					]
				}),
			);
			let result = execute_batch_edit(&batch_call).await;
			assert!(result.is_ok(), "batch_edit failed: {:?}", result.err());

			// Verify
			let source = crate::mcp::fs::remote::parse_path_source(&file_path);
			let content = crate::mcp::fs::remote::io_read_to_string(&source).await.unwrap();
			assert!(content.contains("TWO"), "content: {content}");
			assert!(content.contains("REPLACED"), "content: {content}");
			assert!(!content.contains("two"), "content: {content}");
			assert!(!content.contains("three"), "content: {content}");

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_directory_listing() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;

			// Create a couple files
			for name in ["a.txt", "b.txt"] {
				let path = format!("{dir}/{name}");
				let call = McpToolCall::test_call(
					"text_edit",
					json!({
						"command": "create",
						"path": path,
						"file_text": "test\n"
					}),
				);
				crate::mcp::fs::core::execute_text_edit(&call).await.unwrap();
			}

			// List the directory
			let list_call = McpToolCall::test_call(
				"view",
				json!({
				"path": dir }),
			);
			let listing = execute_view(&list_call).await.expect("listing failed");
			assert!(listing.contains("a.txt"), "listing: {listing}");
			assert!(listing.contains("b.txt"), "listing: {listing}");

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_directory_listing_nested_pattern_content_hidden() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;

			// Nested tree: root files, a subdir with a file, a hidden file, and a
			// .gitignore that prunes one subtree.
			for (path, content) in [
				(format!("{dir}/root.rs"), "fn main() {}\n".to_string()),
				(format!("{dir}/nested/deep/leaf.rs"), "needle here\n".to_string()),
				(format!("{dir}/nested/other.md"), "plain\n".to_string()),
				(format!("{dir}/.hidden.txt"), "hidden\n".to_string()),
				(format!("{dir}/.gitignore"), "ignored_dir/\n".to_string()),
				(format!("{dir}/ignored_dir/skip.rs"), "skipped\n".to_string()),
			] {
				let call = McpToolCall::test_call(
					"text_edit",
					json!({
						"command": "create",
						"path": path,
						"file_text": content
					}),
				);
				crate::mcp::fs::core::execute_text_edit(&call).await.unwrap();
			}

			// Bare listing: root entries only (REMOTE_DEFAULT_MAX_DEPTH = 1), hidden
			// files excluded, .gitignore-pruned entries absent.
			let list_call = McpToolCall::test_call("view", json!({ "path": dir }));
			let listing = execute_view(&list_call).await.expect("listing failed");
			assert!(listing.contains("root.rs"), "listing: {listing}");
			assert!(!listing.contains("leaf.rs"), "bare listing must not recurse: {listing}");
			assert!(
				!listing.contains(".hidden.txt"),
				"hidden excluded by default: {listing}"
			);
			assert!(!listing.contains("ignored_dir"), "gitignored dir pruned: {listing}");

			// include_hidden reveals dotfiles.
			let hidden_call = McpToolCall::test_call("view", json!({ "path": dir, "include_hidden": true }));
			let listing = execute_view(&hidden_call).await.expect("hidden listing failed");
			assert!(listing.contains(".hidden.txt"), "hidden listing: {listing}");

			// Pattern search walks the whole tree and matches by glob.
			let pattern_call = McpToolCall::test_call("view", json!({ "path": dir, "pattern": "*.rs" }));
			let listing = execute_view(&pattern_call).await.expect("pattern listing failed");
			assert!(listing.contains("nested/deep/leaf.rs"), "pattern listing: {listing}");
			assert!(!listing.contains("other.md"), "pattern listing: {listing}");
			assert!(
				!listing.contains("ignored_dir/skip.rs"),
				"gitignore honored in search: {listing}"
			);

			// Content search walks the tree and reports the matching file.
			let content_call = McpToolCall::test_call("view", json!({ "path": dir, "content": "needle" }));
			let listing = execute_view(&content_call).await.expect("content listing failed");
			assert!(listing.contains("leaf.rs"), "content listing: {listing}");
			assert!(listing.contains("needle here"), "content listing: {listing}");

			// No match reports the explicit message, not an error.
			let nomatch_call = McpToolCall::test_call("view", json!({ "path": dir, "pattern": "*.nomatch" }));
			let listing = execute_view(&nomatch_call).await.expect("nomatch listing failed");
			assert!(
				listing.contains("No files matched pattern"),
				"nomatch listing: {listing}"
			);

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_undo_edit() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/undo.txt");

			// Create initial content
			let call = McpToolCall::test_call(
				"text_edit",
				json!({
					"command": "create",
					"path": file_path,
					"file_text": "original\n"
				}),
			);
			crate::mcp::fs::core::execute_text_edit(&call).await.unwrap();

			// Replace original -> modified
			let source = crate::mcp::fs::remote::parse_path_source(&file_path);
			crate::mcp::fs::text_editing::str_replace_spec(&source, "original", "modified", false)
				.await
				.unwrap();

			// Verify modification
			let content = crate::mcp::fs::remote::io_read_to_string(&source).await.unwrap();
			assert!(content.contains("modified"), "content: {content}");

			// Undo
			let undone = crate::mcp::fs::core::undo_edit(&source).await.expect("undo failed");
			assert!(undone.contains("Successfully undid"), "undone: {undone}");

			// Verify on disk
			let content = crate::mcp::fs::remote::io_read_to_string(&source).await.unwrap();
			assert!(content.contains("original"), "content: {content}");
			assert!(!content.contains("modified"), "content: {content}");

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_io_error_paths_and_metadata() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			use crate::mcp::fs::remote::{
				io_create_dir_all, io_exists, io_is_dir, io_is_file, io_metadata, io_read, io_read_to_string,
				io_remove_file, io_write, parse_path_source,
			};

			let dir = setup_remote_dir().await;

			// Missing file: read, metadata and remove all fail with an error.
			let missing = parse_path_source(&format!("{dir}/missing.txt"));
			assert!(io_read_to_string(&missing).await.is_err());
			assert!(io_read(&missing).await.is_err());
			assert!(io_metadata(&missing).await.is_err());
			assert!(io_remove_file(&missing).await.is_err());
			assert!(!io_exists(&missing).await.unwrap());
			assert!(!io_is_dir(&missing).await.unwrap_or(false));
			assert!(!io_is_file(&missing).await.unwrap_or(false));

			// Existing file: write then read round-trip, metadata, predicates.
			let file = parse_path_source(&format!("{dir}/data.txt"));
			io_write(&file, b"hello remote\n").await.unwrap();
			assert_eq!(io_read_to_string(&file).await.unwrap(), "hello remote\n");
			assert_eq!(io_read(&file).await.unwrap(), b"hello remote\n");
			assert!(io_exists(&file).await.unwrap());
			assert!(!io_is_dir(&file).await.unwrap());
			assert!(io_is_file(&file).await.unwrap());
			let meta = io_metadata(&file).await.unwrap();
			assert_eq!(meta.size, b"hello remote\n".len() as u64);
			assert!(!meta.is_dir);
			assert!(meta.is_file);

			// Remove then verify it is gone.
			io_remove_file(&file).await.unwrap();
			assert!(!io_exists(&file).await.unwrap());

			// create_dir_all on an existing directory succeeds (idempotent).
			let dir_source = parse_path_source(&dir);
			io_create_dir_all(&dir_source).await.unwrap();
			assert!(io_exists(&dir_source).await.unwrap());
			assert!(io_is_dir(&dir_source).await.unwrap());
			assert!(!io_is_file(&dir_source).await.unwrap());

			cleanup_remote_dir(&dir).await;
		})
	}

	#[test]
	fn remote_connect_and_auth_failures() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			use crate::mcp::fs::remote::{io_read_to_string, parse_path_source, SftpPool, SshConfig};
			use std::time::Duration;

			// A dedicated pool with a short timeout so failure cases return fast.
			let pool = SftpPool::new(SshConfig {
				key_path: None,
				timeout: Duration::from_secs(5),
			});

			// 1. Unreachable host: connect fails with a contextual error.
			let _dead = parse_path_source("ssh://octofs_no_such_host_invalid.invalid/x.txt");
			let err = match pool
				.get_or_connect("octofs_no_such_host_invalid.invalid", 22, "nobody", true, true)
				.await
			{
				Ok(_) => panic!("connect to invalid host must fail"),
				Err(e) => e,
			};
			let msg = format!("{err:#}");
			assert!(
				msg.contains("SSH connect to") || msg.contains("timed out"),
				"unexpected error: {msg}"
			);

			// 2. Auth failure against the real localhost sshd with a bogus user:
			// connect succeeds, every auth method is rejected, and the error
			// enumerates the reasons (agent + key files).
			let err = match pool
				.get_or_connect("localhost", 22, "octofs_no_such_user", true, true)
				.await
			{
				Ok(_) => panic!("auth with unknown user must fail"),
				Err(e) => e,
			};
			let msg = format!("{err:#}");
			assert!(
				msg.contains("SSH authentication failed for octofs_no_such_user@localhost"),
				"unexpected error: {msg}"
			);

			// 3. The same failure surfaces through the io_* layer with the
			// global pool (which must stay usable for the passing tests after).
			let bogus = parse_path_source("ssh://octofs_no_such_user@localhost/tmp/nope.txt");
			assert!(io_read_to_string(&bogus).await.is_err());

			// 4. The global pool still connects fine for the real user.
			ensure_sftp_pool();
			let prefix = remote_test_prefix().unwrap();
			let source = parse_path_source(&format!("{prefix}/auth_check.txt"));
			crate::mcp::fs::remote::io_write(&source, b"ok").await.unwrap();
			assert_eq!(io_read_to_string(&source).await.unwrap(), "ok");
		})
	}

	// ── Structural outline (`view` with flags: "s") ──────────────────────

	#[tokio::test]
	async fn view_outline_single_file_renders_view_line_ids() {
		let src = "mod foo {\n\tfn bar() {}\n}\nstruct Baz;\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call("view", json!({ "path": path, "flags": "s" }));
		let result = execute_view(&call).await.unwrap();
		let lines: Vec<&str> = result.lines().collect();
		assert_eq!(lines[0], format!("{path}\t4"));
		assert_eq!(lines[1], format!("{} mod foo {{", lid(src, 1)));
		assert_eq!(lines[2], format!("{} \tfn bar() {{}}", lid(src, 2)));
		// The mod's body opens on its own line, so its signature is one line;
		// line 3 (the closing brace) is body and never appears.
		assert_eq!(lines[3], format!("{} struct Baz;", lid(src, 4)));
		assert_eq!(lines.len(), 4);
	}

	#[tokio::test]
	async fn view_outline_does_not_register_a_whole_file_view() {
		let src = "fn main() {\n\tprintln!(\"body\");\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let cache = std::sync::Arc::new(crate::mcp::fs::delta::ViewCache::default());
		let outline_call = McpToolCall::test_call("view", json!({ "path": path, "flags": "s" }));
		let outline = crate::mcp::request_ctx::with_request_context(Some(cache.clone()), execute_view(&outline_call))
			.await
			.unwrap();
		assert!(outline.contains("fn main()"));
		// A whole-file view after the outline must still return the full content:
		// had the outline registered as a view, this would return only changed
		// hunks (nothing) instead of the body the outline elided.
		let full_call = McpToolCall::test_call("view", json!({ "path": path }));
		let full = crate::mcp::request_ctx::with_request_context(Some(cache), execute_view(&full_call))
			.await
			.unwrap();
		assert!(full.contains("println!(\"body\");"), "full view: {full}");
	}

	#[tokio::test]
	async fn view_outline_rejects_content_ranges_and_other_flags() {
		let file = create_test_file("fn a() {}\n").await;
		let path = file.path().to_string_lossy().to_string();

		let with_content = McpToolCall::test_call("view", json!({ "path": path, "flags": "s", "content": "fn" }));
		let err = execute_view(&with_content).await.unwrap_err().to_string();
		assert!(err.contains("drop `content`"), "got: {err}");

		let with_range = McpToolCall::test_call("view", json!({ "path": path, "flags": "s", "start": 1 }));
		let err = execute_view(&with_range).await.unwrap_err().to_string();
		assert!(err.contains("`start`/`end`"), "got: {err}");

		let with_end = McpToolCall::test_call("view", json!({ "path": path, "flags": "s", "end": 2 }));
		assert!(execute_view(&with_end).await.is_err());

		let with_letters = McpToolCall::test_call("view", json!({ "path": path, "flags": "sl" }));
		let err = execute_view(&with_letters).await.unwrap_err().to_string();
		assert!(err.contains("s cannot be combined"), "got: {err}");
	}

	#[tokio::test]
	async fn view_outline_unsupported_extension_names_it_and_lists_languages() {
		let file = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
		fs::write(file.path(), "plain text\n").await.unwrap();
		let call = McpToolCall::test_call("view", json!({ "path": file.path().to_string_lossy(), "flags": "s" }));
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(err.contains("'txt'"), "got: {err}");
		assert!(err.contains("Supported languages"), "got: {err}");
	}

	#[tokio::test]
	async fn view_outline_empty_and_broken_files() {
		let empty = tempfile::Builder::new().suffix(".rs").tempfile().unwrap();
		let call = McpToolCall::test_call("view", json!({ "path": empty.path().to_string_lossy(), "flags": "s" }));
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("No declarations found."), "got: {result}");

		let broken = create_test_rs_file("fn good() {}\nfn broken( {\n").await;
		let call = McpToolCall::test_call("view", json!({ "path": broken.path().to_string_lossy(), "flags": "s" }));
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("fn good() {}"), "got: {result}");
	}

	#[tokio::test]
	async fn view_outline_directory_honours_pattern_max_depth_and_gitignore() {
		let root = tempfile::tempdir().unwrap();
		fs::write(root.path().join(".gitignore"), "ignored.rs\n").await.unwrap();
		fs::write(root.path().join("a.rs"), "fn a() {}\n").await.unwrap();
		fs::write(root.path().join("ignored.rs"), "fn ignored() {}\n")
			.await
			.unwrap();
		fs::write(root.path().join("d.md"), "# Title\n").await.unwrap();
		fs::create_dir(root.path().join("sub")).await.unwrap();
		fs::write(root.path().join("sub/b.rs"), "fn b() {}\n").await.unwrap();
		fs::write(root.path().join("sub/c.txt"), "hello\n").await.unwrap();

		let mut call = McpToolCall::test_call("view", json!({ "path": ".", "flags": "s" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(result.contains("d.md:"), "got: {result}");
		assert!(result.contains("sub/b.rs:"), "got: {result}");
		assert!(!result.contains("ignored.rs"), "gitignored file listed: {result}");
		assert!(!result.contains("c.txt"), "unsupported file listed: {result}");

		let mut call = McpToolCall::test_call("view", json!({ "path": ".", "flags": "s", "pattern": "**/*.rs" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(!result.contains("d.md:"), "pattern ignored: {result}");

		let mut call = McpToolCall::test_call("view", json!({ "path": ".", "flags": "s", "max_depth": 1 }));
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(!result.contains("sub/b.rs"), "max_depth ignored: {result}");
	}

	#[tokio::test]
	async fn view_outline_directory_with_no_supported_files_says_so() {
		let root = tempfile::tempdir().unwrap();
		fs::write(root.path().join("c.txt"), "hello\n").await.unwrap();
		let mut call = McpToolCall::test_call("view", json!({ "path": ".", "flags": "s" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(
			result.starts_with("No supported files with declarations found"),
			"got: {result}"
		);
	}

	#[test]
	fn remote_view_outline_single_file() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/outline.rs");
			let source = crate::mcp::fs::remote::parse_path_source(&file_path);
			crate::mcp::fs::remote::io_write(&source, b"fn foo() {}\nfn bar() {}\n")
				.await
				.unwrap();

			let call = McpToolCall::test_call("view", json!({ "path": file_path, "flags": "s" }));
			let result = execute_view(&call).await.unwrap();
			assert!(result.starts_with(&format!("{file_path}\t2")), "got: {result}");
			assert!(result.contains("fn foo() {}"), "got: {result}");
			assert!(result.contains("fn bar() {}"), "got: {result}");

			cleanup_remote_dir(&dir).await;
		})
	}

	// ── `symbol` tool: definition / references ───────────────────────────

	#[tokio::test]
	async fn symbol_definitions_single_file_renders_view_line_ids() {
		let src = "pub struct Store {\n\tdata: Vec<u8>,\n}\n\nimpl Store {\n\tpub fn flush(&mut self) {\n\t\tself.data.clear();\n\t}\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call("symbol", json!({ "path": path, "name": "flush" }));
		let result = execute_symbol(&call).await.unwrap().text;
		// Exact name, definition ≤ 32 lines: the full body with the same ids a
		// plain view renders, headed by the enclosing-symbol breadcrumb.
		let expected = format!(
			"[impl Store]\n{} \tpub fn flush(&mut self) {{\n{} \t\tself.data.clear();\n{} \t}}",
			lid(src, 6),
			lid(src, 7),
			lid(src, 8)
		);
		assert_eq!(result, expected);

		// `definition` is the default and can be spelled out.
		let explicit = McpToolCall::test_call(
			"symbol",
			json!({ "path": path, "name": "flush", "relation": "definition" }),
		);
		assert_eq!(execute_symbol(&explicit).await.unwrap().text, expected);
	}

	#[tokio::test]
	async fn symbol_single_file_invalid_utf8_keeps_lossy_text_and_line_ids() {
		let file = create_test_rs_file("").await;
		fs::write(file.path(), b"fn needle() { /* \xff */ }").await.unwrap();
		let call = McpToolCall::test_call("symbol", json!({"path":file.path(), "name":"needle"}));
		let decoded = "fn needle() { /* \u{fffd} */ }";
		assert_eq!(
			execute_symbol(&call).await.unwrap().text,
			format!("{} {decoded}", lid(decoded, 1))
		);
	}

	#[tokio::test]
	async fn symbol_references_group_and_tag_definition_sites() {
		let src = "impl Store {\n\tpub fn flush(&mut self) {\n\t\tOk(())\n\t}\n\tfn drain(&mut self) {\n\t\tself.flush();\n\t}\n}\n\nfn main() {\n\tstore.flush();\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call(
			"symbol",
			json!({ "path": path, "name": "flush", "relation": "references" }),
		);
		let result = execute_symbol(&call).await.unwrap().text;
		let expected = format!(
			"[impl Store › fn flush] [def]\n{} \tpub fn flush(&mut self) {{\n\
[impl Store › fn drain]\n{} \t\tself.flush();\n\
[fn main]\n{} \tstore.flush();",
			lid(src, 2),
			lid(src, 6),
			lid(src, 11)
		);
		assert_eq!(result, expected);
	}

	#[tokio::test]
	async fn symbol_wildcard_previews_long_definitions() {
		let src = "fn handle_request() {\n\t1\n\t2\n\t3\n\t4\n\t5\n\t6\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call("symbol", json!({ "path": path, "name": "handle_*" }));
		let result = execute_symbol(&call).await.unwrap().text;
		// Wildcards always preview: first 4 lines, the omitted marker, last line.
		let expected = format!(
			"{} fn handle_request() {{\n{} \t1\n{} \t2\n{} \t3\n… 3 lines omitted …\n{} }}",
			lid(src, 1),
			lid(src, 2),
			lid(src, 3),
			lid(src, 4),
			lid(src, 8)
		);
		assert_eq!(result, expected);
	}

	#[tokio::test]
	async fn symbol_parity_workspace_counts_only_real_bindings_and_uses() {
		let root = tempfile::tempdir().unwrap();
		for (file, contents) in [
			("a.cjs", "const {key: probe = fallback} = source;\nprobe();"),
			("b.mts", "export function probe(): void {}\nprobe();"),
			("c.cts", "export function probe(): void {}\nprobe();"),
			("d.sh", "probe() { :; }\nprobe\necho probe"),
			("e.cpp", "union probe { int x; };\nunion probe *p;"),
			("other.js", "const {probe: local} = obj;"),
		] {
			fs::write(root.path().join(file), contents).await.unwrap();
		}
		for (relation, count) in [("definition", 1), ("references", 2)] {
			let mut call = McpToolCall::test_call("symbol", json!({"name":"probe","relation":relation,"flags":"c"}));
			call.workdir = root.path().to_owned();
			let result = execute_symbol(&call).await.unwrap().text;
			let mut expected: Vec<_> = ["a.cjs", "b.mts", "c.cts", "d.sh", "e.cpp"]
				.iter()
				.map(|file| format!("{file}\t{count}"))
				.collect();
			if relation == "references" {
				expected.push("other.js\t1".to_string());
			}
			assert_eq!(result, expected.join("\n"), "{relation}");
		}
	}

	#[tokio::test]
	async fn symbol_navigation_forms_match_in_workdir_and_single_file() {
		let root = tempfile::tempdir().unwrap();
		let cases = [
			("a.ex", "defmodule Probe do\nend\nProbe.run()", 1, 2),
			("b.py", "from math import sqrt as Probe\nProbe(4)", 1, 2),
			(
				"c.ts",
				"function Probe(): number;\nfunction Probe() { return 1; }\nProbe();",
				2,
				3,
			),
			(
				"d.js",
				"function a(Probe) { return Probe; }\nfunction b(Probe) { return Probe; }",
				2,
				4,
			),
			("e.lua", "function M:Probe() end\nM:Probe()", 1, 2),
			("f.go", "package p\ntype Probe = int\nvar x Probe", 1, 2),
		];
		for (path, src, _, _) in cases {
			fs::write(root.path().join(path), src).await.unwrap();
		}
		for relation in ["definition", "references"] {
			let mut call = McpToolCall::test_call("symbol", json!({"name":"Probe","relation":relation,"flags":"c"}));
			call.workdir = root.path().to_owned();
			let expected: Vec<_> = cases
				.iter()
				.map(|(path, _, defs, refs)| format!("{path}\t{}", if relation == "definition" { defs } else { refs }))
				.collect();
			assert_eq!(execute_symbol(&call).await.unwrap().text, expected.join("\n"));
			for ((path, _, _, _), row) in cases.iter().zip(expected) {
				call.parameters["path"] = json!(path);
				assert_eq!(execute_symbol(&call).await.unwrap().text, row);
			}
		}
	}

	#[tokio::test]
	async fn symbol_count_and_files_only_flags() {
		let src = "fn a() {}\nfn b() {}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let count = McpToolCall::test_call("symbol", json!({ "path": path, "name": "*", "flags": "c" }));
		let result = execute_symbol(&count).await.unwrap().text;
		assert_eq!(result, format!("{path}\t2"));
		let files_only = McpToolCall::test_call("symbol", json!({ "path": path, "name": "*", "flags": "l" }));
		let result = execute_symbol(&files_only).await.unwrap().text;
		assert_eq!(result, path);
	}

	#[tokio::test]
	async fn symbol_rejects_every_invalid_combination() {
		let file = create_test_rs_file("fn a() {}\n").await;
		let path = file.path().to_string_lossy().to_string();
		let cases: Vec<(serde_json::Value, &str)> = vec![
			// definition / references
			(
				json!({ "path": path, "name": "a", "flags": "o" }),
				"Unknown flag 'o' for `symbol`",
			),
			(
				json!({ "path": path, "name": "a", "flags": "v" }),
				"Unknown flag 'v' for `symbol`",
			),
			(
				json!({ "path": path, "name": "a", "flags": "s" }),
				"Unknown flag 's' for `symbol`",
			),
			(
				json!({ "path": path, "name": "a", "flags": "cl" }),
				"Flags c and l are alternatives",
			),
			(
				json!({ "path": path, "name": "a", "flags": "r" }),
				"relation \"references\"",
			),
			(json!({ "path": path, "name": "  " }), "needs `name`"),
			(json!({ "path": path }), "needs `name`"),
			(
				json!({ "path": path, "name": "a", "to": "b" }),
				"only valid with relation \"path\"",
			),
			(
				json!({ "path": path, "name": "a", "depth": 2 }),
				"`depth` applies to graph relations",
			),
			(json!({ "name": "a", "relation": "bogus" }), "Unknown relation"),
			// graph relations
			(json!({ "relation": "callers" }), "needs `name`"),
			(json!({ "relation": "callers", "name": "a*" }), "cannot contain `*`"),
			(
				json!({ "relation": "callers", "name": "a", "flags": "c" }),
				"definition and references only",
			),
			(
				json!({ "relation": "callees", "name": "a", "pattern": "*.rs" }),
				"definition and references only",
			),
			(
				json!({ "relation": "callees", "name": "a", "context": 2 }),
				"definition and references only",
			),
			(
				json!({ "relation": "supertypes", "name": "a", "to": "b" }),
				"only valid with relation \"path\"",
			),
			(json!({ "relation": "path", "name": "a" }), "needs `to`"),
			(
				json!({ "relation": "path", "name": "a", "to": "b*" }),
				"cannot contain `*`",
			),
			(
				json!({ "relation": "imports", "name": "a", "path": path }),
				"drop `name`",
			),
			(json!({ "relation": "imported_by" }), "needs `path`"),
			(
				json!({ "relation": "callers", "name": "a", "depth": "x" }),
				"`depth` must be",
			),
		];
		for (args, needle) in cases {
			let call = McpToolCall::test_call("symbol", args.clone());
			let err = execute_symbol(&call).await.unwrap_err().to_string();
			assert!(err.contains(needle), "case {args}: got {err}");
		}
	}

	#[tokio::test]
	async fn symbol_no_match_suggests_wildcard_and_content() {
		let file = create_test_rs_file("fn a() {}\n").await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call("symbol", json!({ "path": path, "name": "missing" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(
			result.starts_with(&format!("No definitions found for symbol \"missing\" in {path}.")),
			"got: {result}"
		);
		assert!(result.contains("Try a `*` wildcard"), "got: {result}");
	}

	#[tokio::test]
	async fn symbol_missing_path_names_the_resolution() {
		let root = tempfile::tempdir().unwrap();
		let mut call = McpToolCall::test_call("symbol", json!({ "path": "nope/a.rs", "name": "a" }));
		call.workdir = root.path().to_path_buf();
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(err.contains("Path not found: nope/a.rs"), "got: {err}");
	}

	#[tokio::test]
	async fn symbol_directory_honours_pattern_max_depth_and_gitignore() {
		let root = tempfile::tempdir().unwrap();
		fs::create_dir(root.path().join("sub")).await.unwrap();
		fs::write(root.path().join("a.rs"), "fn handle_a() {}\n").await.unwrap();
		fs::write(root.path().join("sub/b.rs"), "fn handle_b() {}\n")
			.await
			.unwrap();
		fs::write(root.path().join("c.txt"), "fn handle_c() {}\n")
			.await
			.unwrap();
		fs::write(root.path().join("e.py"), "def handle_e():\n\tpass\n")
			.await
			.unwrap();
		fs::write(root.path().join(".gitignore"), "ignored.rs\n").await.unwrap();
		fs::write(root.path().join("ignored.rs"), "fn handle_ignored() {}\n")
			.await
			.unwrap();

		// No `path`: the workdir is searched.
		let mut call = McpToolCall::test_call("symbol", json!({ "name": "handle_*" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(result.contains("sub/b.rs:"), "got: {result}");
		assert!(result.contains("handle_a"), "got: {result}");
		assert!(!result.contains("ignored.rs"), "gitignored file listed: {result}");
		assert!(!result.contains("c.txt"), "unsupported file listed: {result}");

		let mut call = McpToolCall::test_call("symbol", json!({ "path": ".", "name": "handle_*", "max_depth": 1 }));
		call.workdir = root.path().to_path_buf();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(!result.contains("sub/b.rs"), "max_depth ignored: {result}");

		let mut call = McpToolCall::test_call(
			"symbol",
			json!({ "path": ".", "name": "handle_*", "pattern": "**/*.rs" }),
		);
		call.workdir = root.path().to_path_buf();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(!result.contains("e.py"), "pattern ignored: {result}");
	}

	#[tokio::test]
	async fn symbol_trims_surrounding_whitespace() {
		let src = "pub struct Store {\n\tdata: Vec<u8>,\n}\n\nimpl Store {\n\tpub fn flush(&mut self) {\n\t\tself.data.clear();\n\t}\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let padded = McpToolCall::test_call("symbol", json!({ "path": path, "name": "  flush  " }));
		let padded_result = execute_symbol(&padded).await.unwrap().text;
		let plain = McpToolCall::test_call("symbol", json!({ "path": path, "name": "flush" }));
		let plain_result = execute_symbol(&plain).await.unwrap().text;
		assert_eq!(padded_result, plain_result);
		assert!(padded_result.contains("pub fn flush"), "got: {padded_result}");
	}

	#[tokio::test]
	async fn symbol_css_and_json_files_error_with_guidance() {
		let css = tempfile::Builder::new().suffix(".css").tempfile().unwrap();
		fs::write(css.path(), "body { color: red; }\n").await.unwrap();
		let call = McpToolCall::test_call(
			"symbol",
			json!({ "path": css.path().to_string_lossy().to_string(), "name": "body" }),
		);
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("symbol navigation is not supported for css files"),
			"got: {err}"
		);
		assert!(err.contains("flags: \"s\""), "got: {err}");

		let json = tempfile::Builder::new().suffix(".json").tempfile().unwrap();
		fs::write(json.path(), "{\"a\": 1}\n").await.unwrap();
		let call = McpToolCall::test_call(
			"symbol",
			json!({ "path": json.path().to_string_lossy().to_string(), "name": "a" }),
		);
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("symbol navigation is not supported for json files"),
			"got: {err}"
		);
	}

	#[tokio::test]
	async fn symbol_directory_skips_css_and_json_silently() {
		let root = tempfile::tempdir().unwrap();
		fs::write(root.path().join("a.css"), "body { color: red; }\n")
			.await
			.unwrap();
		fs::write(root.path().join("b.json"), "{\"a\": 1}\n").await.unwrap();
		fs::write(root.path().join("c.rs"), "fn handle_c() {}\n").await.unwrap();

		let mut call = McpToolCall::test_call("symbol", json!({ "path": ".", "name": "handle_*" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("c.rs:"), "got: {result}");
		assert!(result.contains("handle_c"), "got: {result}");
		assert!(!result.contains("a.css"), "css file listed: {result}");
		assert!(!result.contains("b.json"), "json file listed: {result}");
	}

	#[tokio::test]
	async fn symbol_root_lookup_refreshes_indexed_files_and_markdown_together() {
		let root = tempfile::tempdir().unwrap();
		let work = fs::canonicalize(root.path()).await.unwrap();
		fs::write(work.join("b.rs"), "fn Target() {}").await.unwrap();
		fs::write(work.join("c.md"), "# Target").await.unwrap();
		let mut call = symbol_in(&root, json!({"name":"Target", "flags":"l"}));
		call.workdir = work.clone();
		assert_eq!(execute_symbol(&call).await.unwrap().text, "b.rs\nc.md");
		fs::write(work.join("b.rs"), "fn Former() {}").await.unwrap();
		fs::rename(work.join("c.md"), work.join("a.md")).await.unwrap();
		fs::write(work.join("new.rs"), "fn Target() {}").await.unwrap();
		assert_eq!(execute_symbol(&call).await.unwrap().text, "a.md\nnew.rs");
		call.parameters["relation"] = json!("references");
		assert_eq!(execute_symbol(&call).await.unwrap().text, "a.md\nnew.rs");
		call.parameters["pattern"] = json!("*.absent");
		assert_eq!(
			execute_symbol(&call).await.unwrap().text,
			"No files matched pattern \"*.absent\"."
		);
	}

	#[tokio::test]
	async fn symbol_directory_is_not_narrowed_where_the_index_and_the_walker_differ() {
		let outer = tempfile::tempdir().unwrap();
		let work = outer.path().join("work");
		fs::create_dir_all(work.join("docs")).await.unwrap();
		fs::create_dir_all(work.join(".hidden")).await.unwrap();
		fs::create_dir_all(outer.path().join("sibling")).await.unwrap();
		fs::write(work.join("docs/guide.md"), "# Installation\n\nRun it.\n")
			.await
			.unwrap();
		fs::write(work.join("main.rs"), "fn handle_main() {}\n").await.unwrap();
		fs::write(work.join(".hidden/h.rs"), "fn hidden_fn() {}\n")
			.await
			.unwrap();
		fs::write(outer.path().join("sibling/b.rs"), "fn sibling_fn() {}\n")
			.await
			.unwrap();

		// A language the index leaves out (Markdown) is still searched.
		let mut call = McpToolCall::test_call("symbol", json!({ "path": ".", "name": "Installation" }));
		call.workdir = work.clone();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("# Installation"), "markdown heading: {result}");

		// A directory named explicitly outside the workdir (`..`) is walked.
		let mut call = McpToolCall::test_call("symbol", json!({ "path": "../sibling", "name": "sibling_fn" }));
		call.workdir = work.clone();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("sibling_fn"), "sibling directory: {result}");

		// A hidden directory named explicitly is walked.
		let mut call = McpToolCall::test_call("symbol", json!({ "path": ".hidden", "name": "hidden_fn" }));
		call.workdir = work.clone();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("hidden_fn"), "hidden directory: {result}");

		// The ordinary case still finds the file.
		let mut call = McpToolCall::test_call("symbol", json!({ "path": ".", "name": "handle_main" }));
		call.workdir = work;
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("handle_main"), "{result}");
	}

	#[tokio::test]
	async fn symbol_works_on_markdown_and_svelte() {
		let md = tempfile::Builder::new().suffix(".md").tempfile().unwrap();
		fs::write(md.path(), "# Installation\n\n## Setup\n\nRun the installer.\n")
			.await
			.unwrap();
		let call = McpToolCall::test_call(
			"symbol",
			json!({ "path": md.path().to_string_lossy().to_string(), "name": "Installation" }),
		);
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("# Installation"), "got: {result}");

		let svelte = tempfile::Builder::new().suffix(".svelte").tempfile().unwrap();
		fs::write(
			svelte.path(),
			"<script>\n\tfunction greet() {\n\t\treturn \"hi\";\n\t}\n</script>\n",
		)
		.await
		.unwrap();
		let call = McpToolCall::test_call(
			"symbol",
			json!({ "path": svelte.path().to_string_lossy().to_string(), "name": "greet" }),
		);
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("function greet"), "got: {result}");
	}

	#[tokio::test]
	async fn symbol_does_not_register_a_whole_file_view() {
		let src = "fn main() {\n\tprintln!(\"body\");\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let cache = std::sync::Arc::new(crate::mcp::fs::delta::ViewCache::default());
		let symbol_call = McpToolCall::test_call("symbol", json!({ "path": path, "name": "main" }));
		let symbol = crate::mcp::request_ctx::with_request_context(Some(cache.clone()), execute_symbol(&symbol_call))
			.await
			.unwrap()
			.text;
		assert!(symbol.contains("fn main()"));
		// A whole-file view after the symbol search must still return the full
		// content: had the symbol search registered as a view, this would return
		// only changed hunks (nothing) instead of the body the search elided.
		let full_call = McpToolCall::test_call("view", json!({ "path": path }));
		let full = crate::mcp::request_ctx::with_request_context(Some(cache), execute_view(&full_call))
			.await
			.unwrap();
		assert!(full.contains("println!(\"body\");"), "full view: {full}");
	}

	#[tokio::test]
	async fn view_rejects_symbol_and_the_r_flag_with_the_symbol_tool_call() {
		let src = "pub struct Store;\n\nimpl Store {\n\tpub fn flush(&mut self) {}\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();

		let call = McpToolCall::test_call("view", json!({ "path": path, "symbol": "flush" }));
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("moved to the `symbol` tool") && err.contains("\"flush\""),
			"got: {err}"
		);
		assert!(!err.contains("references"), "got: {err}");

		let call = McpToolCall::test_call("view", json!({ "path": path, "symbol": "flush", "flags": "r" }));
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(err.contains("relation: \"references\""), "got: {err}");

		let call = McpToolCall::test_call("view", json!({ "path": path, "flags": "r" }));
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("`symbol` tool") && err.contains("references"),
			"got: {err}"
		);

		let call = McpToolCall::test_call("view", json!({ "path": path, "symbol": null }));
		assert!(execute_view(&call).await.is_ok(), "null symbol is an unset field");

		let call = McpToolCall::test_call("view", json!({ "path": path, "unrelated": 1 }));
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("pub struct Store;"), "got: {result}");

		let view_schema = serde_json::to_value(rmcp::schemars::schema_for!(crate::mcp::server::ViewParams)).unwrap();
		assert!(view_schema["properties"].get("symbol").is_none(), "{view_schema}");
		let symbol_schema =
			serde_json::to_string(&rmcp::schemars::schema_for!(crate::mcp::server::SymbolParams)).unwrap();
		for relation in [
			"definition",
			"references",
			"callers",
			"callees",
			"imports",
			"imported_by",
			"supertypes",
			"subtypes",
			"path",
		] {
			assert!(
				symbol_schema.contains(&format!("\"{relation}\"")),
				"{relation} missing: {symbol_schema}"
			);
		}
	}

	// ── `symbol` tool: graph relations ───────────────────────────────────

	async fn graph_project(files: &[(&str, &str)]) -> tempfile::TempDir {
		let root = tempfile::tempdir().unwrap();
		for (relative, content) in files {
			let full = root.path().join(relative);
			fs::create_dir_all(full.parent().unwrap()).await.unwrap();
			fs::write(full, content).await.unwrap();
		}
		root
	}

	fn symbol_in(root: &tempfile::TempDir, params: serde_json::Value) -> McpToolCall {
		let mut call = McpToolCall::test_call("symbol", params);
		call.workdir = root.path().to_path_buf();
		call
	}

	#[tokio::test]
	async fn a_list_of_names_answers_each_under_its_name_with_merged_hits() {
		let root = graph_project(&[("src/lib.rs", "fn alpha() {}\nfn beta() {\n\talpha();\n}\n")]).await;
		let answer = execute_symbol(&symbol_in(&root, json!({"name": ["alpha", "beta"]})))
			.await
			.unwrap();
		assert!(answer.text.starts_with("alpha:\n"), "{}", answer.text);
		assert!(answer.text.contains("\n\nbeta:\n"), "{}", answer.text);
		let lines: Vec<Option<usize>> = answer.result.hits.iter().map(|hit| hit.line).collect();
		assert_eq!(lines, vec![Some(1), Some(2)]);
		assert_eq!(answer.result.more, 0);

		// One name in a list answers like the name alone, under its name.
		let alone = execute_symbol(&symbol_in(&root, json!({"name": "alpha"})))
			.await
			.unwrap();
		let listed = execute_symbol(&symbol_in(&root, json!({"name": ["alpha"]})))
			.await
			.unwrap();
		assert_eq!(listed.text, format!("alpha:\n{}", alone.text));
		assert_eq!(listed.result, alone.result);
	}

	#[tokio::test]
	async fn a_list_of_names_is_rejected_where_one_name_is_needed() {
		let root = graph_project(&[("src/lib.rs", "fn alpha() {}\n")]).await;
		for (params, needle) in [
			(json!({"name": []}), "empty list"),
			(json!({"name": ["alpha", " "]}), "list of non-empty strings"),
			(
				json!({"relation": "path", "name": ["alpha"], "to": "alpha"}),
				"takes one `name`",
			),
		] {
			let error = execute_symbol(&symbol_in(&root, params.clone()))
				.await
				.unwrap_err()
				.to_string();
			assert!(error.contains(needle), "{params}: {error}");
		}
	}

	#[tokio::test]
	async fn rust_audit_bodyless_declarations_are_callable_and_keep_the_trait_owner() {
		let src = "trait Api {\n fn read(&self);\n}\nunsafe extern \"C\" {\n fn raw();\n}\nfn run(api: &dyn Api){ api.read(); unsafe { raw(); } }";
		let root = graph_project(&[("src/lib.rs", src)]).await;
		for (name, qualified, line) in [("read", "Api::read", 2), ("raw", "raw", 5)] {
			let definition = execute_symbol(&symbol_in(&root, json!({"name":name,"flags":"c"})))
				.await
				.unwrap()
				.text;
			assert_eq!(definition, "src/lib.rs\t1");
			let callers = execute_symbol(&symbol_in(&root, json!({"relation":"callers","name":qualified})))
				.await
				.unwrap()
				.text;
			assert!(
				callers.contains("src/lib.rs:7  function  run"),
				"{qualified}: {callers}"
			);
			let callees = execute_symbol(&symbol_in(&root, json!({"relation":"callees","name":"run"})))
				.await
				.unwrap()
				.text;
			assert!(
				callees.contains(&format!("src/lib.rs:{line}  function  {qualified}")),
				"{callees}"
			);
		}
	}

	#[tokio::test]
	async fn symbol_owner_qualified_definition_selects_the_owners_files_and_members() {
		let root = graph_project(&[
			(
				"a.php",
				"<?php\nclass WsProxy {\n\tpublic static function authenticate() {}\n}\n",
			),
			(
				"b.php",
				"<?php\nclass Other {\n\tpublic function authenticate() {}\n}\n",
			),
			("c.rs", "fn authenticate() {}\n"),
		])
		.await;
		let files = |name: &str| symbol_in(&root, json!({"name": name, "flags": "l"}));

		assert_eq!(
			execute_symbol(&files("WsProxy::authenticate")).await.unwrap().text,
			"a.php"
		);
		assert_eq!(
			execute_symbol(&files("Other::authenticate")).await.unwrap().text,
			"b.php"
		);
		assert_eq!(
			execute_symbol(&files("authenticate")).await.unwrap().text,
			"a.php\nb.php\nc.rs"
		);

		let lines = execute_symbol(&symbol_in(&root, json!({"name": "WsProxy::authenticate"})))
			.await
			.unwrap()
			.text;
		assert!(lines.contains("[class WsProxy]"), "{lines}");
		assert!(!lines.contains("Other"), "{lines}");

		let miss = execute_symbol(&files("Nobody::authenticate")).await.unwrap().text;
		assert!(miss.starts_with("No definitions found"), "{miss}");

		for malformed in ["::authenticate", "WsProxy::"] {
			let err = execute_symbol(&files(malformed)).await.unwrap_err().to_string();
			assert!(err.contains("Owner::name"), "{malformed}: {err}");
		}
	}

	#[tokio::test]
	async fn symbol_references_with_an_owner_hint_that_they_match_by_spelling() {
		let root = graph_project(&[(
			"a.php",
			"<?php\nclass WsProxy {\n\tpublic function authenticate() {}\n}\n",
		)])
		.await;
		let hints_for = |params: serde_json::Value| {
			let call = symbol_in(&root, params);
			async move {
				crate::mcp::request_ctx::with_request_context(None, async {
					execute_symbol(&call).await.unwrap();
					crate::mcp::request_ctx::drain_hints()
				})
				.await
			}
		};

		let hints = hints_for(json!({"name": "WsProxy::authenticate", "relation": "references"})).await;
		assert_eq!(
			hints,
			["`references` matches by spelling: every `authenticate` is listed, not only those of `WsProxy`."]
		);
		assert!(hints_for(json!({"name": "authenticate", "relation": "references"}))
			.await
			.is_empty());
		assert!(hints_for(json!({"name": "WsProxy::authenticate"})).await.is_empty());
	}

	#[tokio::test]
	async fn language_audit_callable_declarations_are_real_callee_targets() {
		for (path, src, expected) in [
			(
				"a.js",
				"function* stream() {}\nfunction run(){ stream(); }",
				"1  function  stream",
			),
			(
				"a.mjs",
				"const stream = function* () {};\nfunction run(){ stream(); }",
				"1  function  stream",
			),
			(
				"a.ts",
				"interface Api {\n read(): void;\n}\nfunction run(a: Api){ a.read(); }",
				"2  function  Api::read (guess)",
			),
			(
				"a.tsx",
				"abstract class Api {\n abstract read(): void;\n}\nfunction run(a: Api){ a.read(); }",
				"2  function  Api::read (guess)",
			),
			(
				"a.swift",
				"protocol Api {\n func read()\n}\nfunc run(_ a: any Api){ a.read() }",
				"2  function  Api::read (guess)",
			),
			(
				"a.go",
				"package api\ntype Reader interface { Read() error }\nfunc run(r Reader) error { return r.Read() }",
				"2  function  Reader::Read (guess)",
			),
			(
				"a.d.ts",
				"declare function external(): void;\n",
				"1  function  external (guess)",
			),
		] {
			let root = graph_project(&[(path, src)]).await;
			if path == "a.d.ts" {
				fs::write(root.path().join("consumer.ts"), "function run(){ external(); }")
					.await
					.unwrap();
			}
			let out = execute_symbol(&symbol_in(&root, json!({"relation":"callees","name":"run"})))
				.await
				.unwrap()
				.text;
			assert_eq!(out, format!("depth 1:\n  {path}:{expected}"), "{path}");
		}
	}

	const GRAPH_MAIN: &str = "mod util;\nuse crate::util::helper;\n\nfn main() {\n\thelper();\n}\n";
	const GRAPH_UTIL: &str = "pub fn helper() {\n\tinner();\n}\n\nfn inner() {}\n";
	const GRAPH_MODEL: &str = "pub trait Shape {\n\tfn area(&self) -> f64;\n}\n\npub struct Square;\n\nimpl Shape for Square {\n\tfn area(&self) -> f64 {\n\t\t1.0\n\t}\n}\n";

	async fn rust_graph_project() -> tempfile::TempDir {
		graph_project(&[
			("src/main.rs", GRAPH_MAIN),
			("src/util.rs", GRAPH_UTIL),
			("src/model.rs", GRAPH_MODEL),
		])
		.await
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_callers_lists_calling_functions_by_depth() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "helper" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.starts_with("depth 1:\n"), "got: {result}");
		assert!(result.contains("src/main.rs:4  function  main"), "got: {result}");

		// Two levels up from `inner`: helper at depth 1, main at depth 2.
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "inner", "depth": 2 }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(
			result.contains("depth 1:\n  src/util.rs:1  function  helper"),
			"got: {result}"
		);
		assert!(
			result.contains("depth 2:\n  src/main.rs:4  function  main"),
			"got: {result}"
		);
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_callees_lists_called_functions() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "callees", "name": "main" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/util.rs:1  function  helper"), "got: {result}");
		assert!(!result.contains("inner"), "depth 1 reached depth 2: {result}");

		let call = symbol_in(&root, json!({ "relation": "callees", "name": "main", "depth": 2 }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(
			result.contains("depth 2:\n  src/util.rs:5  function  inner"),
			"got: {result}"
		);
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_imports_and_imported_by_follow_a_file() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "imports", "path": "src/main.rs" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/util.rs  file"), "got: {result}");

		let call = symbol_in(&root, json!({ "relation": "imported_by", "path": "src/util.rs" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/main.rs  file"), "got: {result}");

		// A directory is not a file node.
		let call = symbol_in(&root, json!({ "relation": "imports", "path": "src" }));
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(err.contains("not a source file"), "got: {err}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_imports_render_external_imports_by_their_import_string() {
		let root = graph_project(&[("src/main.rs", "use serde::Serialize;\n\nfn main() {}\n")]).await;
		let call = symbol_in(&root, json!({ "relation": "imports", "path": "src/main.rs" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("external: serde"), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_supertypes_and_subtypes_follow_extends_and_implements() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "supertypes", "name": "Square" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/model.rs:1  trait  Shape"), "got: {result}");

		let call = symbol_in(&root, json!({ "relation": "subtypes", "name": "Shape" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("Square"), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_path_renders_a_chain_between_two_symbols() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "path", "name": "main", "to": "inner" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(
			result.contains("src/main.rs:4 main -calls-> src/util.rs:1 helper -calls-> src/util.rs:5 inner"),
			"got: {result}"
		);

		// Too shallow to connect them: a diagnostic, not an empty string.
		let call = symbol_in(
			&root,
			json!({ "relation": "path", "name": "main", "to": "inner", "depth": 1 }),
		);
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(
			result.starts_with("No path from \"main\" to \"inner\" within depth 1"),
			"got: {result}"
		);
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_path_param_picks_which_same_name_definitions_start_the_query() {
		let root = graph_project(&[
			("src/a.rs", "pub fn dup() {}\n\npub fn call_a() {\n\tdup();\n}\n"),
			("src/b.rs", "pub fn dup() {}\n\npub fn call_b() {\n\tdup();\n}\n"),
		])
		.await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "dup" }));
		let result = execute_symbol(&call).await.unwrap().text;
		// Ambiguous name: one section per definition, each headed by its location.
		assert!(result.contains("src/a.rs:1 function dup"), "got: {result}");
		assert!(result.contains("src/b.rs:1 function dup"), "got: {result}");
		assert!(result.contains("call_a") && result.contains("call_b"), "got: {result}");

		let call = symbol_in(
			&root,
			json!({ "relation": "callers", "name": "dup", "path": "src/a.rs" }),
		);
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("call_a"), "got: {result}");
		assert!(
			!result.contains("call_b"),
			"path did not narrow the start nodes: {result}"
		);
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_zero_results_name_the_target_and_suggest_references() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "missing_fn" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.starts_with("No definition of \"missing_fn\""), "got: {result}");
		assert!(result.contains("relation \"references\""), "got: {result}");

		// Defined, but nothing calls `main`.
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "main" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(
			result.starts_with("No callers found for \"main\" within depth 1"),
			"got: {result}"
		);
		assert!(result.contains("relation \"references\""), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_reports_oversized_files_it_skipped() {
		let root = rust_graph_project().await;
		let big = vec![b'a'; crate::mcp::fs::graph::MAX_GRAPH_FILE_BYTES as usize + 1];
		fs::write(root.path().join("src/big.rs"), big).await.unwrap();
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "helper" }));
		let result = execute_symbol(&call).await.unwrap().text;
		let last = result.lines().last().unwrap();
		assert!(
			last.starts_with("[1 file(s) not in the graph: src/big.rs (over the 1 MB limit)"),
			"got: {result}"
		);
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_relations_accept_default_valued_parameters() {
		let root = rust_graph_project().await;
		let call = symbol_in(
			&root,
			json!({
				"relation": "callers", "name": "helper", "to": "", "path": "", "depth": 0,
				"flags": "", "context": 0, "pattern": "", "max_depth": 0, "include_hidden": false
			}),
		);
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("main"), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_callers_lists_the_file_for_a_call_outside_any_function() {
		let root = graph_project(&[("src/script.py", "def helper():\n\tpass\n\nhelper()\n")]).await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "helper" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/script.py:4  file"), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_imported_by_lists_the_importers_of_a_go_package_through_any_of_its_files() {
		let root = graph_project(&[
			("src/net/http/server.go", "package http\n\nfunc Serve() {}\n"),
			("src/net/http/client.go", "package http\n\nfunc Do() {}\n"),
			(
				"cmd/app/main.go",
				"package main\n\nimport \"net/http\"\n\nfunc main() {\n\thttp.Do()\n}\n",
			),
		])
		.await;
		for file in ["src/net/http/server.go", "src/net/http/client.go"] {
			let call = symbol_in(&root, json!({ "relation": "imported_by", "path": file }));
			let result = execute_symbol(&call).await.unwrap().text;
			assert!(result.contains("cmd/app/main.go"), "{file}: {result}");
		}
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_lists_the_definitions_of_a_name_that_has_too_many() {
		let files: Vec<(String, String)> = (0..12)
			.map(|n| (format!("src/m{n}.rs"), "pub fn new() {}\n".to_string()))
			.collect();
		let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
		let root = graph_project(&refs).await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "new" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.starts_with("`new` has 12 definitions"), "{result}");
		assert!(result.contains("src/m0.rs:1"), "{result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_sees_edits_between_calls() {
		let root = rust_graph_project().await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "helper" }));
		assert!(execute_symbol(&call).await.unwrap().text.contains("main"));

		fs::write(
			root.path().join("src/main.rs"),
			"mod util;\nuse crate::util::helper;\n\nfn entry_point() {\n\thelper();\n}\n",
		)
		.await
		.unwrap();
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("entry_point"), "stale graph served: {result}");
		assert!(!result.contains("function  main"), "stale graph served: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_imports_resolve_rust_modules_relative_to_their_module_root() {
		let root = graph_project(&[
			(
				"src/lib.rs",
				"mod store;\nmod net;\nuse store::Item;\n\npub fn root() {}\n",
			),
			("src/store.rs", "pub struct Item;\n"),
			(
				"src/net/mod.rs",
				"mod wire;\nuse super::store::Item;\nuse anyhow::Result;\n",
			),
			("src/net/wire.rs", "use super::Item;\n\npub fn send() {}\n"),
		])
		.await;

		// The crate root lists the sibling module files, nothing external.
		let call = symbol_in(&root, json!({ "relation": "imports", "path": "src/lib.rs" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/store.rs  file"), "got: {result}");
		assert!(result.contains("src/net/mod.rs  file"), "got: {result}");
		assert!(!result.contains("external:"), "got: {result}");

		// A directory module: `mod wire;` and `super::store` resolve, a third-party crate stays external.
		let call = symbol_in(&root, json!({ "relation": "imports", "path": "src/net/mod.rs" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/net/wire.rs  file"), "got: {result}");
		assert!(result.contains("src/store.rs  file"), "got: {result}");
		assert!(result.contains("external: anyhow::Result"), "got: {result}");

		// A sibling lists the module root that declares it.
		let call = symbol_in(&root, json!({ "relation": "imported_by", "path": "src/store.rs" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/lib.rs  file"), "got: {result}");
		assert!(result.contains("src/net/mod.rs  file"), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_follows_a_svelte_script_into_a_typescript_module() {
		let root = graph_project(&[
			("src/lib/math.ts", "export function double(x: number): number {\n\treturn x * 2;\n}\n"),
			(
				"src/App.svelte",
				"<script lang=\"ts\">\n\timport { double } from './lib/math';\n\n\tfunction run() {\n\t\treturn double(2);\n\t}\n</script>\n\n<p>{run()}</p>\n",
			),
		])
		.await;
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "double" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/App.svelte:"), "got: {result}");

		let call = symbol_in(&root, json!({ "relation": "imported_by", "path": "src/lib/math.ts" }));
		let result = execute_symbol(&call).await.unwrap().text;
		assert!(result.contains("src/App.svelte  file"), "got: {result}");
	}

	#[tokio::test]
	#[serial_test::serial]
	async fn symbol_graph_rejects_a_path_outside_the_workdir() {
		let root = rust_graph_project().await;
		let elsewhere = graph_project(&[("other.rs", "fn other() {}\n")]).await;
		let path = elsewhere.path().join("other.rs").to_string_lossy().to_string();
		let call = symbol_in(&root, json!({ "relation": "callers", "name": "other", "path": path }));
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(err.contains("outside the workdir"), "got: {err}");
		assert!(err.contains("cannot change the workdir"), "got: {err}");
	}

	#[tokio::test]
	async fn symbol_graph_relations_bail_on_remote_paths_and_workdirs() {
		let root = tempfile::tempdir().unwrap();
		let call = symbol_in(
			&root,
			json!({ "relation": "callers", "name": "a", "path": "ssh://host/~/proj/a.rs" }),
		);
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(err.contains("local machine"), "got: {err}");

		let mut call = McpToolCall::test_call("symbol", json!({ "relation": "callees", "name": "a" }));
		call.workdir = std::path::PathBuf::from("ssh://host/~/proj");
		let err = execute_symbol(&call).await.unwrap_err().to_string();
		assert!(err.contains("local machine"), "got: {err}");
		assert!(err.contains("definition"), "got: {err}");
	}

	#[tokio::test]
	async fn view_content_search_renders_breadcrumbs_and_compact_modes_do_not() {
		let src = "fn outer() {\n\tlet x = 1;\n}\n\nfn other() {\n\tlet y = 2;\n}\n";
		let file = create_test_rs_file(src).await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call("view", json!({ "path": path, "content": "let" }));
		let result = execute_view(&call).await.unwrap();
		let expected = format!(
			"[fn outer]\n{} \tlet x = 1;\n[fn other]\n{} \tlet y = 2;",
			lid(src, 2),
			lid(src, 6)
		);
		assert_eq!(result, expected);

		let count = McpToolCall::test_call("view", json!({ "path": path, "content": "let", "flags": "c" }));
		let result = execute_view(&count).await.unwrap();
		assert_eq!(result, format!("{path}\t2"));

		// No grammar: exactly the pre-breadcrumb rendering.
		let txt = create_test_file("fn outer() {\n\tlet x = 1;\n}\n").await;
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": txt.path().to_string_lossy(), "content": "let" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert_eq!(
			result,
			format!("{} \tlet x = 1;", lid("fn outer() {\n\tlet x = 1;\n}\n", 2))
		);
	}

	#[tokio::test]
	async fn view_large_file_hint_on_whole_views_of_supported_files() {
		// 401 lines of Rust: the hint fires on whole views only.
		let big: String = "fn line() {}\n".repeat(401);
		let file = create_test_rs_file(&big).await;
		let path = file.path().to_string_lossy().to_string();
		let cache = std::sync::Arc::new(crate::mcp::fs::delta::ViewCache::default());
		let call = McpToolCall::test_call("view", json!({ "path": path }));
		let (result, hints) = crate::mcp::request_ctx::with_request_context(Some(cache.clone()), async {
			let result = execute_view(&call).await.unwrap();
			(result, crate::mcp::request_ctx::drain_hints())
		})
		.await;
		assert!(result.contains("fn line()"));
		assert_eq!(
			hints,
			vec![
				"Large file: try flags: \"s\" for an outline, or the `symbol` tool to jump to a definition."
					.to_string()
			]
		);

		// A ranged view of the same file: no hint.
		let call = McpToolCall::test_call("view", json!({ "path": path, "start": 1, "end": 2 }));
		let (_, hints) = crate::mcp::request_ctx::with_request_context(Some(cache.clone()), async {
			let result = execute_view(&call).await.unwrap();
			(result, crate::mcp::request_ctx::drain_hints())
		})
		.await;
		assert!(hints.is_empty(), "ranged view hinted: {hints:?}");

		// A delta response (second whole view, unchanged): no hint.
		let call = McpToolCall::test_call("view", json!({ "path": path }));
		let (_, hints) = crate::mcp::request_ctx::with_request_context(Some(cache.clone()), async {
			let result = execute_view(&call).await.unwrap();
			(result, crate::mcp::request_ctx::drain_hints())
		})
		.await;
		assert!(hints.is_empty(), "delta view hinted: {hints:?}");

		// A large file without a grammar: no hint.
		let txt = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
		fs::write(txt.path(), &big).await.unwrap();
		let call = McpToolCall::test_call("view", json!({ "path": txt.path().to_string_lossy() }));
		let (_, hints) = crate::mcp::request_ctx::with_request_context(Some(cache), async {
			let result = execute_view(&call).await.unwrap();
			(result, crate::mcp::request_ctx::drain_hints())
		})
		.await;
		assert!(hints.is_empty(), "unsupported file hinted: {hints:?}");
	}

	#[test]
	fn remote_view_symbol_definitions_and_references() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/symbols.rs");
			let source = crate::mcp::fs::remote::parse_path_source(&file_path);
			crate::mcp::fs::remote::io_write(
			&source,
			b"impl Store {\n\tpub fn flush(&mut self) {\n\t\tOk(())\n\t}\n\tfn drain(&mut self) {\n\t\tself.flush();\n\t}\n}\n",
		)
		.await
		.unwrap();

			let call = McpToolCall::test_call("symbol", json!({ "path": file_path, "name": "flush" }));
			let result = execute_symbol(&call).await.unwrap().text;
			assert!(result.contains("[impl Store]"), "got: {result}");
			assert!(result.contains("pub fn flush"), "got: {result}");

			let call = McpToolCall::test_call(
				"symbol",
				json!({ "path": file_path, "name": "flush", "relation": "references" }),
			);
			let result = execute_symbol(&call).await.unwrap().text;
			assert!(result.contains("[def]"), "got: {result}");
			assert!(result.contains("self.flush();"), "got: {result}");

			cleanup_remote_dir(&dir).await;
		})
	}
	#[tokio::test]
	async fn view_ast_searches_rust_javascript_python_and_go_files() {
		let file = create_test_rs_file("fn a() {}\nfn b(x: u8, y: u8) {}\n").await;
		let path = file.path().to_string_lossy().to_string();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": path, "ast": true, "content": "fn $F($$$A) {}" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("fn a() {}"), "got: {result}");
		assert!(result.contains("fn b(x: u8, y: u8) {}"), "got: {result}");
		// Every rendered source line carries an N:hh id usable by batch_edit
		// (breadcrumb headers are the exception).
		assert!(
			result
				.lines()
				.filter(|l| !l.starts_with('['))
				.all(|l| l.split_once(' ').is_some_and(|(id, _)| id.contains(':'))),
			"got: {result}"
		);

		let js = tempfile::Builder::new().suffix(".js").tempfile().unwrap();
		fs::write(js.path(), "function a() {}\n").await.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": js.path().to_string_lossy(), "ast": true, "content": "function $F($$$A) {}" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("function a() {}"), "got: {result}");

		let py = tempfile::Builder::new().suffix(".py").tempfile().unwrap();
		fs::write(py.path(), "def a():\n    pass\n").await.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": py.path().to_string_lossy(), "ast": true, "content": "def $F($$$A):\n    $$$B" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("def a():"), "got: {result}");
		assert!(result.contains("    pass"), "multi-line span not rendered: {result}");

		let go = tempfile::Builder::new().suffix(".go").tempfile().unwrap();
		fs::write(go.path(), "func a() {}\n").await.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": go.path().to_string_lossy(), "ast": true, "content": "func $F($$$A) {}" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("func a() {}"), "got: {result}");
	}

	#[tokio::test]
	async fn view_ast_directory_honours_pattern_glob_and_c_and_l_flags() {
		let root = tempfile::tempdir().unwrap();
		fs::create_dir(root.path().join("sub")).await.unwrap();
		fs::write(root.path().join("a.rs"), "fn handle_a() {}\n").await.unwrap();
		fs::write(root.path().join("sub/b.rs"), "fn handle_b() {}\n")
			.await
			.unwrap();
		fs::write(root.path().join("e.py"), "def handle_e():\n    pass\n")
			.await
			.unwrap();
		fs::write(root.path().join("c.txt"), "fn handle_c() {}\n")
			.await
			.unwrap();

		let mut call = McpToolCall::test_call(
			"view",
			json!({ "path": ".", "ast": true, "content": "fn $F($$$A) {}", "pattern": "**/*.rs" }),
		);
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("a.rs:"), "got: {result}");
		assert!(result.contains("sub/b.rs:"), "got: {result}");
		assert!(result.contains("fn handle_a"), "got: {result}");
		assert!(!result.contains("e.py"), "glob ignored: {result}");
		assert!(!result.contains("c.txt"), "unsupported file listed: {result}");

		let mut call = McpToolCall::test_call(
			"view",
			json!({ "path": ".", "ast": true, "content": "fn $F($$$A) {}", "flags": "c" }),
		);
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("a.rs\t1"), "got: {result}");
		assert!(result.contains("sub/b.rs\t1"), "got: {result}");
		assert!(
			!result.contains("e.py"),
			"python fn does not match rust pattern: {result}"
		);

		let mut call = McpToolCall::test_call(
			"view",
			json!({ "path": ".", "ast": true, "content": "fn $F($$$A) {}", "flags": "l" }),
		);
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("a.rs"), "got: {result}");
		assert!(result.contains("sub/b.rs"), "got: {result}");
		assert!(
			!result.contains("fn handle"),
			"files-only mode rendered lines: {result}"
		);
	}

	#[tokio::test]
	async fn view_ast_rejects_incompatible_parameters_and_flags() {
		let file = create_test_rs_file("fn a() {}\n").await;
		let path = file.path().to_string_lossy().to_string();
		let cases = [
			(json!({ "path": path, "ast": true }), "`ast` requires `content`"),
			(
				json!({ "path": path, "ast": true, "content": "  " }),
				"non-empty `content`",
			),
			(
				json!({ "path": path, "ast": true, "content": "fn $F() {}", "regex": true }),
				"combined with `regex`",
			),
			(
				json!({ "path": path, "ast": true, "content": "fn $F() {}", "start": 1 }),
				"combined with `start`/`end`",
			),
			(
				json!({ "path": path, "ast": true, "content": "fn $F() {}", "flags": "s" }),
				"flag s cannot be combined with `ast`",
			),
			(
				json!({ "path": path, "ast": true, "content": "fn $F() {}", "flags": "v" }),
				"flag v cannot be combined with `ast`",
			),
			(
				json!({ "path": path, "ast": true, "content": "fn $F() {}", "flags": "o" }),
				"flag o cannot be combined with `ast`",
			),
			(
				json!({ "path": path, "ast": true, "content": "fn $F() {}", "flags": "i" }),
				"flag i cannot be combined with `ast`",
			),
		];
		for (params, message) in cases {
			let call = McpToolCall::test_call("view", params);
			let err = execute_view(&call).await.unwrap_err().to_string();
			assert!(err.contains(message), "expected {message:?}, got: {err}");
		}
	}

	#[tokio::test]
	async fn view_ast_zero_matches_yields_the_miss_diagnostic() {
		let file = create_test_rs_file("struct A;\n").await;
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": file.path().to_string_lossy(), "ast": true, "content": "fn $F($$$A) {}" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("No AST matches"), "got: {result}");
		assert!(result.contains("kind=function_item"), "got: {result}");
		assert!(result.contains("Try a plain `content` search"), "got: {result}");
	}

	#[tokio::test]
	async fn view_ast_reports_unparseable_pattern_once_per_language() {
		let root = tempfile::tempdir().unwrap();
		// `fn $F($$$A) {}` parses in rust but is two top-level nodes in python.
		fs::write(root.path().join("a.rs"), "fn a() {}\n").await.unwrap();
		fs::write(root.path().join("b.py"), "def b():\n    pass\n")
			.await
			.unwrap();
		fs::write(root.path().join("c.py"), "def c():\n    pass\n")
			.await
			.unwrap();
		let mut call = McpToolCall::test_call("view", json!({ "path": ".", "ast": true, "content": "fn $F($$$A) {}" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("fn a() {}"), "rust match missing: {result}");
		assert_eq!(result.matches("skipped python files").count(), 1, "got: {result}");
		assert!(result.contains("does not parse as python"), "got: {result}");
	}
	#[tokio::test]
	async fn view_ast_directory_zero_matches_names_every_searched_language() {
		let root = tempfile::tempdir().unwrap();
		// The pattern parses in rust but not python: the diagnostic must name
		// rust, and python may appear only in the skipped note — never in both.
		fs::write(root.path().join("a.py"), "def h():\n    pass\n")
			.await
			.unwrap();
		fs::write(root.path().join("b.rs"), "struct S;\n").await.unwrap();
		let mut call = McpToolCall::test_call(
			"view",
			json!({ "path": ".", "ast": true, "content": "fn $NAME($$$ARGS) { $$$BODY }" }),
		);
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(
			result.contains("No AST matches for pattern \"fn $NAME($$$ARGS) { $$$BODY }\" in rust."),
			"got: {result}"
		);
		assert_eq!(result.matches("skipped python files").count(), 1, "got: {result}");
		assert!(!result.contains("in python."), "got: {result}");
		assert!(!result.contains('µ'), "expando leaked: {result}");
	}

	#[tokio::test]
	async fn view_ast_directory_no_language_parses_yields_the_header() {
		let root = tempfile::tempdir().unwrap();
		fs::write(root.path().join("a.py"), "def h():\n    pass\n")
			.await
			.unwrap();
		let mut call = McpToolCall::test_call(
			"view",
			json!({ "path": ".", "ast": true, "content": "fn $NAME($$$ARGS) { $$$BODY }" }),
		);
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(
			result.contains(
				"No AST matches for pattern \"fn $NAME($$$ARGS) { $$$BODY }\": it does not parse in any searched language (python)."
			),
			"got: {result}"
		);
		assert!(result.contains("skipped python files"), "got: {result}");
	}

	#[tokio::test]
	async fn view_ast_searches_plain_c_files_with_the_c_grammar() {
		let file = tempfile::Builder::new().suffix(".c").tempfile().unwrap();
		fs::write(file.path(), "int add(int a, int b) { return a + b; }\n")
			.await
			.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": file.path().to_string_lossy(), "ast": true, "content": "int $NAME($$$ARGS) { $$$BODY }" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(
			result.contains("int add(int a, int b) { return a + b; }"),
			"got: {result}"
		);
	}

	#[tokio::test]
	async fn view_ast_single_file_unsupported_language_bails_with_guidance() {
		let css = tempfile::Builder::new().suffix(".css").tempfile().unwrap();
		fs::write(css.path(), "body { color: red; }\n").await.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": css.path().to_string_lossy(), "ast": true, "content": "$A" }),
		);
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(
			err.contains("AST pattern search is not supported for css files"),
			"got: {err}"
		);
		assert!(err.contains("flags: \"s\""), "got: {err}");

		let txt = tempfile::Builder::new().suffix(".txt").tempfile().unwrap();
		fs::write(txt.path(), "fn a() {}\n").await.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": txt.path().to_string_lossy(), "ast": true, "content": "fn $F() {}" }),
		);
		let err = execute_view(&call).await.unwrap_err().to_string();
		assert!(err.contains("No grammar for extension 'txt'"), "got: {err}");
	}

	#[tokio::test]
	async fn view_ast_directory_skips_unsupported_files_silently() {
		let root = tempfile::tempdir().unwrap();
		fs::write(root.path().join("a.rs"), "fn a() {}\n").await.unwrap();
		fs::write(root.path().join("b.css"), "body { color: red; }\n")
			.await
			.unwrap();
		fs::write(root.path().join("c.txt"), "fn c() {}\n").await.unwrap();
		let mut call = McpToolCall::test_call("view", json!({ "path": ".", "ast": true, "content": "fn $F($$$A) {}" }));
		call.workdir = root.path().to_path_buf();
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("fn a() {}"), "got: {result}");
		assert!(!result.contains("b.css"), "css file listed: {result}");
		assert!(!result.contains("c.txt"), "txt file listed: {result}");
	}

	#[tokio::test]
	async fn view_ast_offsets_svelte_script_blocks_to_file_coordinates() {
		let svelte = tempfile::Builder::new().suffix(".svelte").tempfile().unwrap();
		fs::write(
			svelte.path(),
			"<h1>hi</h1>\n<script>\n\tfunction greet() {}\n</script>\n",
		)
		.await
		.unwrap();
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": svelte.path().to_string_lossy(), "ast": true, "content": "function $F() {}" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("function greet() {}"), "got: {result}");
		assert!(result.starts_with("3:"), "not offset to file row 3: {result}");
	}

	#[tokio::test]
	async fn view_ast_caps_long_match_spans_with_an_elision_marker() {
		let mut src = String::from("fn a() {\n");
		for i in 0..40 {
			src.push_str(&format!("\tlet v{i} = {i};\n"));
		}
		src.push_str("}\n");
		let file = create_test_rs_file(&src).await;
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": file.path().to_string_lossy(), "ast": true, "content": "fn $F() { $$$A }" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(
			result.contains("… 12 lines omitted …"),
			"elision marker missing: {result}"
		);
		assert!(result.contains("let v0 = 0;"), "first span line missing: {result}");
		// The cap keeps the span's last line so the match's extent stays visible.
		assert!(
			result.lines().next_back().is_some_and(|l| l.ends_with('}')),
			"last span line missing: {result}"
		);
		assert!(!result.contains("let v30 = 30;"), "capped line rendered: {result}");
	}

	#[tokio::test]
	async fn view_ast_survives_ten_thousand_levels_of_nesting() {
		let deep = format!("fn f() {{ {}1{} }}", "(".repeat(10000), ")".repeat(10000));
		let file = create_test_rs_file(&deep).await;
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": file.path().to_string_lossy(), "ast": true, "content": "($A)" }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("fn f()"), "got: {result}");
	}

	#[tokio::test]
	async fn view_ast_renders_context_lines() {
		let file = create_test_rs_file("mod m {\n\tfn a() {}\n}\n").await;
		let call = McpToolCall::test_call(
			"view",
			json!({ "path": file.path().to_string_lossy(), "ast": true, "content": "fn $F($$$A) {}", "context": 1 }),
		);
		let result = execute_view(&call).await.unwrap();
		assert!(result.contains("[mod m › fn a]"), "breadcrumb missing: {result}");
		assert!(
			result.contains("mod m {") && result.contains("}"),
			"context lines missing: {result}"
		);
	}
	#[test]
	fn remote_view_ast_searches_a_remote_directory() {
		if remote_test_prefix().is_none() {
			return;
		}
		remote_runtime().block_on(async {
			let dir = setup_remote_dir().await;
			let file_path = format!("{dir}/ast.rs");
			let source = crate::mcp::fs::remote::parse_path_source(&file_path);
			crate::mcp::fs::remote::io_write(&source, b"fn a() {}\nfn b(x: u8) {}\n")
				.await
				.unwrap();

			let call = McpToolCall::test_call(
				"view",
				json!({ "path": file_path, "ast": true, "content": "fn $F($$$A) {}" }),
			);
			let result = execute_view(&call).await.unwrap();
			assert!(result.contains("fn a() {}"), "got: {result}");
			assert!(result.contains("fn b(x: u8) {}"), "got: {result}");

			let call = McpToolCall::test_call(
				"view",
				json!({ "path": dir, "ast": true, "content": "fn $F($$$A) {}", "flags": "c" }),
			);
			let result = execute_view(&call).await.unwrap();
			assert!(result.contains("ast.rs\t2"), "got: {result}");

			cleanup_remote_dir(&dir).await;
		})
	}

	async fn run_copy_batch(path: &std::path::Path, operations: serde_json::Value) -> anyhow::Result<String> {
		let call = McpToolCall::test_call(
			"batch_edit",
			json!({ "path": path.to_string_lossy(), "operations": operations }),
		);
		execute_batch_edit(&call).await
	}

	#[tokio::test]
	async fn copy_from_inserts_a_range_from_another_file_after_an_id_anchor() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		let source_content = "s1\ns2\ns3\ns4\n";
		let target_content = "a\nb\nc\n";
		fs::write(&source, source_content).await.unwrap();
		fs::write(&target, target_content).await.unwrap();

		run_copy_batch(
			&target,
			json!([{
				"operation": "insert",
				"start": lid(target_content, 2),
				"copy_from": { "path": source.to_string_lossy(), "start": lid(source_content, 2), "end": lid(source_content, 3) }
			}]),
		)
		.await
		.unwrap();

		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\nb\ns2\ns3\nc\n");
		assert_eq!(
			fs::read_to_string(&source).await.unwrap(),
			source_content,
			"source must stay unchanged"
		);
	}

	#[tokio::test]
	async fn copy_from_accepts_integer_and_negative_endpoints_and_defaults_end_to_start() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		fs::write(&source, "s1\ns2\ns3\ns4\n").await.unwrap();
		fs::write(&target, "a\nb\n").await.unwrap();

		run_copy_batch(
			&target,
			json!([
				{ "operation": "insert", "start": 0, "copy_from": { "path": source.to_string_lossy(), "start": 1 } },
				{ "operation": "insert", "start": -1, "copy_from": { "path": source.to_string_lossy(), "start": -2, "end": -1 } }
			]),
		)
		.await
		.unwrap();

		assert_eq!(fs::read_to_string(&target).await.unwrap(), "s1\na\nb\ns3\ns4\n");
	}

	#[tokio::test]
	async fn copy_from_replaces_a_range() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		let target_content = "a\nb\nc\nd\n";
		fs::write(&source, "x\ny\n").await.unwrap();
		fs::write(&target, target_content).await.unwrap();

		run_copy_batch(
			&target,
			json!([{
				"operation": "replace",
				"start": lid(target_content, 2),
				"end": lid(target_content, 3),
				"copy_from": { "path": source.to_string_lossy(), "start": 1, "end": 2 }
			}]),
		)
		.await
		.unwrap();

		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\nx\ny\nd\n");
	}

	#[tokio::test]
	async fn copy_from_same_file_moves_a_line_in_one_call() {
		// The source side reads the file as it was before the call, so the replace that
		// deletes the original does not disturb the copy.
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("f.txt");
		let content = "a\nb\nc\nd\n";
		fs::write(&file, content).await.unwrap();

		run_copy_batch(
			&file,
			json!([
				{ "operation": "insert", "start": -1, "copy_from": { "path": file.to_string_lossy(), "start": lid(content, 2) } },
				{ "operation": "replace", "start": lid(content, 2), "end": lid(content, 2), "content": "" }
			]),
		)
		.await
		.unwrap();

		assert_eq!(fs::read_to_string(&file).await.unwrap(), "a\nc\nd\nb\n");
	}

	#[tokio::test]
	async fn copy_from_may_duplicate_a_block_next_to_itself() {
		// Copied lines are deliberate duplication: duplicate-line detection must not fire.
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("f.txt");
		let content = "a\nb\nc\nd\n";
		fs::write(&file, content).await.unwrap();

		run_copy_batch(
			&file,
			json!([{
				"operation": "insert",
				"start": lid(content, 1),
				"copy_from": { "path": file.to_string_lossy(), "start": lid(content, 2), "end": lid(content, 3) }
			}]),
		)
		.await
		.unwrap();

		assert_eq!(fs::read_to_string(&file).await.unwrap(), "a\nb\nc\nb\nc\nd\n");
	}

	#[tokio::test]
	async fn copy_from_one_blank_line_stays_one_blank_line() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		let target_content = "a\nb\n";
		fs::write(&source, "x\n\ny\n").await.unwrap();
		fs::write(&target, target_content).await.unwrap();

		run_copy_batch(
			&target,
			json!([{ "operation": "insert", "start": lid(target_content, 1), "copy_from": { "path": source.to_string_lossy(), "start": 2 } }]),
		)
		.await
		.unwrap();
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\n\nb\n");

		// Replacing with a copied blank line leaves a blank line, not a deletion.
		let replaced = "a\n\nb\n";
		run_copy_batch(
			&target,
			json!([{ "operation": "replace", "start": lid(replaced, 3), "end": lid(replaced, 3), "copy_from": { "path": source.to_string_lossy(), "start": 2 } }]),
		)
		.await
		.unwrap();
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\n\n\n");
	}

	#[tokio::test]
	async fn copy_from_creates_a_missing_target_with_parent_dirs_and_trailing_newline() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("nested").join("deeper").join("t.txt");
		fs::write(&source, "s1\ns2\ns3\n").await.unwrap();

		run_copy_batch(
			&target,
			json!([{ "operation": "insert", "start": -1, "copy_from": { "path": source.to_string_lossy(), "start": 1, "end": 2 } }]),
		)
		.await
		.unwrap();
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "s1\ns2\n");

		let at_start = dir.path().join("start.txt");
		run_copy_batch(
			&at_start,
			json!([{ "operation": "insert", "start": 0, "copy_from": { "path": source.to_string_lossy(), "start": 3 } }]),
		)
		.await
		.unwrap();
		assert_eq!(fs::read_to_string(&at_start).await.unwrap(), "s3\n");
	}

	#[tokio::test]
	async fn copy_from_does_not_start_a_missing_file_for_other_operations() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		fs::write(&source, "s1\ns2\n").await.unwrap();
		let copy = json!({ "path": source.to_string_lossy(), "start": 1 });
		let expected = "only copy_from inserts at 0 or -1 start a missing file";

		let cases = [
			json!([{ "operation": "insert", "start": -1, "content": "typed\n" }]),
			json!([{ "operation": "insert", "start": "1:ab", "copy_from": copy }]),
			json!([{ "operation": "replace", "start": "1:ab", "end": "1:ab", "copy_from": copy }]),
			json!([
				{ "operation": "insert", "start": -1, "copy_from": copy },
				{ "operation": "insert", "start": 0, "content": "typed\n" }
			]),
		];
		for operations in cases {
			let missing_dir = dir.path().join("absent");
			let target = missing_dir.join("t.txt");
			let err = run_copy_batch(&target, operations).await.unwrap_err().to_string();
			assert!(err.contains("File not found") && err.contains(expected), "got: {err}");
			assert!(
				!missing_dir.exists(),
				"no directory may be created for a rejected batch"
			);
		}
	}

	#[tokio::test]
	async fn copy_from_rejects_content_together_with_copy_from_and_applies_nothing() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		fs::write(&source, "s1\n").await.unwrap();
		fs::write(&target, "a\nb\n").await.unwrap();

		let err = run_copy_batch(
			&target,
			json!([
				{ "operation": "insert", "start": 0, "copy_from": { "path": source.to_string_lossy(), "start": 1 } },
				{ "operation": "insert", "start": -1, "content": "x\n", "copy_from": { "path": source.to_string_lossy(), "start": 1 } }
			]),
		)
		.await
		.unwrap_err()
		.to_string();

		assert!(err.contains("Set 'content' or 'copy_from', not both"), "got: {err}");
		assert_eq!(
			fs::read_to_string(&target).await.unwrap(),
			"a\nb\n",
			"valid sibling op must not apply"
		);
	}

	#[tokio::test]
	async fn copy_from_missing_content_and_copy_from_is_rejected() {
		let dir = tempfile::tempdir().unwrap();
		let target = dir.path().join("t.txt");
		fs::write(&target, "a\n").await.unwrap();

		let err = run_copy_batch(&target, json!([{ "operation": "insert", "start": -1 }]))
			.await
			.unwrap_err()
			.to_string();

		assert!(err.contains("Missing 'content' or 'copy_from' field"), "got: {err}");
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\n");
	}

	#[tokio::test]
	async fn copy_from_stale_source_id_is_rejected_and_applies_nothing() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		let stale = lid("s1\ns2\n", 2);
		fs::write(&source, "s1\nchanged\n").await.unwrap();
		fs::write(&target, "a\n").await.unwrap();

		let err = run_copy_batch(
			&target,
			json!([{ "operation": "insert", "start": -1, "copy_from": { "path": source.to_string_lossy(), "start": stale } }]),
		)
		.await
		.unwrap_err()
		.to_string();

		assert!(err.contains("Invalid copy_from"), "got: {err}");
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\n");

		// A stale id must not start a missing target either.
		let new_target = dir.path().join("new.txt");
		let stale_for_new = lid("s1\ns2\n", 2);
		run_copy_batch(
			&new_target,
			json!([{ "operation": "insert", "start": -1, "copy_from": { "path": source.to_string_lossy(), "start": stale_for_new } }]),
		)
		.await
		.unwrap_err();
		assert!(!new_target.exists(), "target must not be created on a stale source id");
	}

	#[tokio::test]
	async fn copy_from_source_id_from_before_an_edit_of_the_source_still_names_its_line() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		let source_content = "s1\ns2\ns3\n";
		fs::write(&source, source_content).await.unwrap();
		fs::write(&target, "a\n").await.unwrap();
		let old_id = lid(source_content, 2);

		// Moves "s2" down a line; the edit leaves an undo snapshot to relocate through.
		run_copy_batch(&source, json!([{ "operation": "insert", "start": 0, "content": "s0" }]))
			.await
			.unwrap();

		run_copy_batch(
			&target,
			json!([{ "operation": "insert", "start": -1, "copy_from": { "path": source.to_string_lossy(), "start": old_id } }]),
		)
		.await
		.unwrap();

		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\ns2\n");
	}

	#[tokio::test]
	async fn copy_from_start_after_end_is_rejected() {
		let dir = tempfile::tempdir().unwrap();
		let source = dir.path().join("s.txt");
		let target = dir.path().join("t.txt");
		fs::write(&source, "s1\ns2\ns3\n").await.unwrap();
		fs::write(&target, "a\n").await.unwrap();

		let err = run_copy_batch(
			&target,
			json!([{ "operation": "insert", "start": -1, "copy_from": { "path": source.to_string_lossy(), "start": 3, "end": 1 } }]),
		)
		.await
		.unwrap_err()
		.to_string();

		assert!(
			err.contains("Invalid copy_from") && err.contains("is after end"),
			"got: {err}"
		);
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\n");
	}

	#[tokio::test]
	async fn copy_from_missing_source_file_is_rejected() {
		let dir = tempfile::tempdir().unwrap();
		let target = dir.path().join("t.txt");
		fs::write(&target, "a\n").await.unwrap();

		let err = run_copy_batch(
			&target,
			json!([{ "operation": "insert", "start": -1, "copy_from": { "path": dir.path().join("nope.txt").to_string_lossy(), "start": 1 } }]),
		)
		.await
		.unwrap_err()
		.to_string();

		assert!(err.contains("Invalid copy_from"), "got: {err}");
		assert_eq!(fs::read_to_string(&target).await.unwrap(), "a\n");
	}
}
