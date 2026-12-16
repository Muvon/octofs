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

//! End-to-end delivery tests for background-job completion, over a real
//! in-memory MCP connection (duplex transport, full rmcp client + server).
//!
//! Covers both delivery paths a client can end up on:
//! - the 2026-07-28 contract path: a `subscriptions/listen` stream carries the
//!   update, and no unsolicited duplicate is sent;
//! - the legacy fallback: with no listen stream, the unsolicited
//!   `resources/updated` push is delivered to the client handler — what
//!   pre-2026-07-28 clients receive.

use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::ServerHandler;
use rmcp::model::{
	CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams, ClientCapabilities,
	ClientConfig, ContentBlock, DetailedTask, ErrorCode, GetTaskParams, Implementation, InputResponses,
	ProtocolVersion, ReadResourceRequestParams, SubscribeRequestParams, SubscriptionFilter, TaskPayload, TaskStatus,
	UpdateTaskParams,
};
use rmcp::service::{ClientLifecycleMode, ClientServiceExt, NotificationContext, RunningService};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::json;
use tokio::sync::Mutex;

use super::{OctofsServer, Sessions, MAX_TRACKED_SESSIONS};

/// Minimal client that records unsolicited `resources/updated` pushes and Claude
/// Code channel messages, optionally declaring the SEP-2663 tasks extension.
#[derive(Clone, Debug)]
struct RecordingClient {
	unsolicited: Arc<Mutex<Vec<String>>>,
	channel: Arc<Mutex<Vec<serde_json::Value>>>,
	protocol_version: ProtocolVersion,
	tasks: bool,
}

impl ClientHandler for RecordingClient {
	fn get_info(&self) -> ClientConfig {
		let capabilities = if self.tasks {
			ClientCapabilities::builder().enable_tasks().build()
		} else {
			ClientCapabilities::default()
		};
		ClientConfig::new(capabilities, Implementation::new("octofs-test-client", "0.0.0"))
			.with_protocol_version(self.protocol_version.clone())
	}

	async fn on_resource_updated(
		&self,
		params: rmcp::model::ResourceUpdatedNotificationParam,
		_context: NotificationContext<RoleClient>,
	) {
		self.unsolicited.lock().await.push(params.uri);
	}

	async fn on_custom_notification(
		&self,
		notification: rmcp::model::CustomNotification,
		_context: NotificationContext<RoleClient>,
	) {
		if notification.method == "notifications/claude/channel" {
			self.channel.lock().await.push(notification.params.unwrap_or_default());
		}
	}
}

/// Connect a client with the requested protocol lifecycle to a fresh server
/// instance over an in-memory duplex transport.
///
/// The returned JoinHandle keeps the server task — and its RunningService —
/// alive for the test's lifetime: dropping a RunningService cancels the
/// connection, and `serve()` blocks until the handshake completes, so it must
/// run concurrently with the client.
async fn connect_with_lifecycle(
	protocol_version: ProtocolVersion,
	lifecycle: ClientLifecycleMode,
	tasks: bool,
) -> (
	RunningService<RoleClient, RecordingClient>,
	tokio::task::JoinHandle<()>,
	Arc<Mutex<Vec<String>>>,
) {
	let (client_io, server_io) = tokio::io::duplex(4096);
	let server_task = tokio::spawn(async move {
		// A per-test temp root keeps identical background commands from sibling
		// tests independent. The TempDir lives inside this task, so it is cleaned
		// up only after the connection closes.
		let root = tempfile::tempdir().expect("temp session root");
		let server = OctofsServer::with_root(root.path().to_path_buf())
			.serve(server_io)
			.await
			.expect("serve server");
		server.waiting().await.expect("server connection closed");
	});
	let unsolicited = Arc::new(Mutex::new(Vec::new()));
	let client = tokio::time::timeout(
		Duration::from_secs(5),
		RecordingClient {
			unsolicited: unsolicited.clone(),
			channel: Arc::new(Mutex::new(Vec::new())),
			protocol_version,
			tasks,
		}
		.serve_with_lifecycle(client_io, lifecycle),
	)
	.await
	.expect("client handshake within 5s")
	.expect("serve client");
	(client, server_task, unsolicited)
}

async fn connect() -> (
	RunningService<RoleClient, RecordingClient>,
	tokio::task::JoinHandle<()>,
	Arc<Mutex<Vec<String>>>,
) {
	connect_with_lifecycle(
		ProtocolVersion::V_2026_07_28,
		ClientLifecycleMode::Auto {
			preferred_versions: vec![ProtocolVersion::V_2026_07_28],
			legacy_version: None,
		},
		false,
	)
	.await
}

async fn connect_legacy() -> (
	RunningService<RoleClient, RecordingClient>,
	tokio::task::JoinHandle<()>,
	Arc<Mutex<Vec<String>>>,
) {
	connect_with_lifecycle(ProtocolVersion::V_2025_11_25, ClientLifecycleMode::Initialize, false).await
}

async fn connect_with_tasks() -> (
	RunningService<RoleClient, RecordingClient>,
	tokio::task::JoinHandle<()>,
	Arc<Mutex<Vec<String>>>,
) {
	connect_with_lifecycle(
		ProtocolVersion::V_2026_07_28,
		ClientLifecycleMode::Auto {
			preferred_versions: vec![ProtocolVersion::V_2026_07_28],
			legacy_version: None,
		},
		true,
	)
	.await
}

/// A ~2s command in each platform's native bounded-wait form; the POSIX loop
/// keeps `sleep` inside the shell guard's documented leniency.
fn two_second_command() -> &'static str {
	if cfg!(target_os = "windows") {
		"ping -n 3 127.0.0.1"
	} else {
		"for i in 1 2; do sleep 1; done"
	}
}

/// Start a ~2s job and return the resource link advertised when the test-only
/// foreground window automatically promotes it.
async fn start_job(client: &RunningService<RoleClient, RecordingClient>) -> String {
	let serde_json::Value::Object(arguments) = json!({"command": two_second_command()}) else {
		unreachable!("literal object argument")
	};
	let params = CallToolRequestParams::new("shell").with_arguments(arguments);
	let result = client.call_tool(params).await.expect("call shell");
	result
		.content
		.iter()
		.find_map(|block| match block {
			ContentBlock::ResourceLink(link) => Some(link.uri.clone()),
			_ => None,
		})
		.unwrap_or_else(|| {
			panic!(
				"promoted shell advertises a resource link; got is_error={:?} content={:?}",
				result.is_error, result.content
			)
		})
}

async fn wait_for_job_exit(uri: &str) {
	let id = crate::mcp::fs::background::job_id_from_uri(uri).expect("job URI");
	let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
	loop {
		if matches!(
			crate::mcp::fs::background::status(id),
			Some(crate::mcp::fs::background::JobStatus::Exited(_))
		) {
			return;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"background job {uri} never finished"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
}

async fn wait_for_unsolicited(unsolicited: &Arc<Mutex<Vec<String>>>, uri: &str) {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
	loop {
		if unsolicited.lock().await.iter().any(|notified| notified == uri) {
			return;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"unsolicited push for {uri} never arrived"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn job_completion_is_delivered_on_the_listen_stream() {
	let (client, _server_task, unsolicited) = connect().await;
	let uri = start_job(&client).await;

	let mut filter = SubscriptionFilter::new();
	filter.resource_subscriptions = Some(vec![uri.clone()]);
	let mut subscription = tokio::time::timeout(Duration::from_secs(5), client.peer().listen(filter))
		.await
		.expect("listen establishes")
		.expect("listen succeeds");
	assert!(
		subscription
			.acknowledged()
			.resource_subscriptions
			.as_ref()
			.is_some_and(|uris| uris.contains(&uri)),
		"server must acknowledge the requested URI"
	);

	let notification = tokio::time::timeout(Duration::from_secs(15), subscription.next())
		.await
		.expect("update arrives on the stream")
		.expect("stream alive")
		.expect("valid notification");
	match notification {
		rmcp::model::ServerNotification::ResourceUpdatedNotification(update) => {
			assert_eq!(update.params.uri, uri);
		}
		other => panic!("expected a resource update, got {other:?}"),
	}
	assert!(
		unsolicited.lock().await.is_empty(),
		"stream delivery must not duplicate as an unsolicited push"
	);
	subscription.cancel().await.expect("cancel subscription");
}

#[tokio::test(flavor = "multi_thread")]
async fn job_completion_falls_back_to_unsolicited_push_without_a_stream() {
	let (client, _server_task, unsolicited) = connect().await;
	let uri = start_job(&client).await;

	// No listen stream — the server must fall back to the unsolicited push
	// that pre-2026-07-28 clients rely on.
	wait_for_unsolicited(&unsolicited, &uri).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn finished_job_is_replayed_to_a_late_listen_stream() {
	let (client, _server_task, _unsolicited) = connect().await;
	let uri = start_job(&client).await;
	wait_for_job_exit(&uri).await;

	let mut filter = SubscriptionFilter::new();
	filter.resource_subscriptions = Some(vec![uri.clone()]);
	let mut subscription = tokio::time::timeout(Duration::from_secs(5), client.peer().listen(filter))
		.await
		.expect("late listen establishes")
		.expect("late listen succeeds");
	let notification = tokio::time::timeout(Duration::from_secs(5), subscription.next())
		.await
		.expect("finished job is replayed")
		.expect("stream alive")
		.expect("valid notification");
	match notification {
		rmcp::model::ServerNotification::ResourceUpdatedNotification(update) => {
			assert_eq!(update.params.uri, uri);
		}
		other => panic!("expected a resource update, got {other:?}"),
	}
	subscription.cancel().await.expect("cancel subscription");
}

#[tokio::test(flavor = "multi_thread")]
#[allow(deprecated)]
async fn finished_job_is_replayed_to_a_late_legacy_subscription() {
	let (client, _server_task, unsolicited) = connect_legacy().await;
	let uri = start_job(&client).await;
	wait_for_job_exit(&uri).await;
	// Drain the original completion push first. Otherwise it could arrive after
	// `clear` and make the replay assertion pass without the subscribe handler.
	wait_for_unsolicited(&unsolicited, &uri).await;
	unsolicited.lock().await.clear();

	client
		.subscribe(SubscribeRequestParams::new(uri.clone()))
		.await
		.expect("legacy subscription succeeds");
	wait_for_unsolicited(&unsolicited, &uri).await;
}

/// Claude Code wakes its model only on channel messages, so on a pre-2026-07-28
/// connection a job's exit also goes out as one, carrying the job resource text.
#[tokio::test(flavor = "multi_thread")]
async fn job_completion_is_pushed_as_a_claude_channel_message_on_legacy_connections() {
	let (client, _server_task, unsolicited) = connect_legacy().await;
	let info = client.peer_info().expect("server info");
	assert!(
		info.capabilities
			.experimental
			.as_ref()
			.is_some_and(|experimental| experimental.contains_key("claude/channel")),
		"the claude/channel capability must be advertised"
	);
	let uri = start_job(&client).await;
	wait_for_unsolicited(&unsolicited, &uri).await;

	let id = crate::mcp::fs::background::job_id_from_uri(&uri).expect("job URI");
	let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
	let message = loop {
		if let Some(message) = client.service().channel.lock().await.first().cloned() {
			break message;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"channel message for {uri} never arrived"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	};
	assert_eq!(message["meta"]["job"], id, "{message}");
	let content = message["content"].as_str().expect("text content");
	assert!(content.starts_with(&format!("job {id}\n")), "{content}");
	assert!(content.contains("status: exited with code 0"), "{content}");
}

/// Clients log and display `serverInfo`, so it must name octofs and its release,
/// not the rmcp library it is built on.
#[tokio::test(flavor = "multi_thread")]
async fn server_info_identifies_octofs_not_rmcp() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;
	let info = client.peer_info().expect("server info");
	let server = info.server_info.as_ref().expect("initialize carries serverInfo");
	assert_eq!(server.name, "octofs");
	assert_eq!(server.version, env!("CARGO_PKG_VERSION"));
}

/// 2026-07-28 carries no unsolicited notifications and Claude Code drops channels
/// on such a connection, so none is sent there.
#[tokio::test(flavor = "multi_thread")]
async fn no_claude_channel_message_on_2026_07_28_connections() {
	let (client, _server_task, unsolicited) = connect().await;
	let uri = start_job(&client).await;
	wait_for_unsolicited(&unsolicited, &uri).await;
	// The channel message would follow the resources/updated push from the same task.
	tokio::time::sleep(Duration::from_millis(500)).await;
	assert!(client.service().channel.lock().await.is_empty());
}

/// Call `shell` as a tasks client and return the id of the task the promoted job
/// was handed over as.
async fn start_task(client: &RunningService<RoleClient, RecordingClient>, command: &str) -> String {
	let serde_json::Value::Object(arguments) = json!({ "command": command }) else {
		unreachable!("literal object argument")
	};
	let params = CallToolRequestParams::new("shell").with_arguments(arguments);
	match client.call_tool_once(params).await.expect("call shell") {
		CallToolResponse::Task(created) => {
			assert_eq!(created.task.status, TaskStatus::Working);
			assert!(created.task.poll_interval_ms.is_some(), "{created:?}");
			assert!(
				created
					.task
					.status_message
					.as_deref()
					.is_some_and(|message| message.contains(" (stop: ")),
				"a running job's status names how to kill it: {created:?}"
			);
			created.task.task_id
		}
		other => panic!("a promoted job is handed over as a task; got {other:?}"),
	}
}

async fn wait_for_terminal_task(client: &RunningService<RoleClient, RecordingClient>, id: &str) -> DetailedTask {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
	loop {
		let result = client.get_task(GetTaskParams::new(id)).await.expect("tasks/get");
		if result.task.status().is_terminal() {
			return result.task;
		}
		assert!(tokio::time::Instant::now() < deadline, "task {id} never finished");
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
}

fn completed_result(task: DetailedTask) -> CallToolResult {
	let TaskPayload::Completed { result } = task.payload else {
		panic!("expected a completed task, got {task:?}");
	};
	serde_json::from_value(serde_json::Value::Object(result)).expect("result is a CallToolResult")
}

fn result_text(result: &CallToolResult) -> String {
	result
		.content
		.iter()
		.find_map(|block| block.as_text().map(|text| text.text.clone()))
		.expect("text result")
}

/// The text of the block `with_hints` marks as hints, if the result has one.
fn hint_text(result: &CallToolResult) -> Option<String> {
	result.content.iter().find_map(|block| {
		let text = block.as_text()?;
		let marked = text
			.meta
			.as_ref()
			.is_some_and(|meta| meta.0.get(super::HINT_META_KEY) == Some(&serde_json::Value::Bool(true)));
		marked.then(|| text.text.clone())
	})
}

/// A client that declared the tasks extension gets the promoted job as a task
/// and its result by polling, with no completion pushed at it.
#[tokio::test(flavor = "multi_thread")]
async fn promoted_job_is_handed_to_a_tasks_client_as_a_task() {
	let (client, _server_task, unsolicited) = connect_with_tasks().await;
	let info = client.peer_info().expect("server info");
	assert!(
		info.capabilities.supports_tasks(),
		"the tasks extension must be advertised"
	);
	let id = start_task(&client, two_second_command()).await;

	let task = wait_for_terminal_task(&client, &id).await;
	assert!(
		task.task
			.status_message
			.as_deref()
			.is_some_and(|message| message.starts_with("shell: ")),
		"{task:?}"
	);
	let result = completed_result(task);
	assert_ne!(result.is_error, Some(true), "{result:?}");

	// A push would follow the exit the poll just observed.
	tokio::time::sleep(Duration::from_millis(500)).await;
	assert!(unsolicited.lock().await.is_empty());
	assert!(client.service().channel.lock().await.is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn failed_job_task_result_is_an_error_led_by_the_exit_code() {
	let (client, _server_task, _unsolicited) = connect_with_tasks().await;
	let id = start_task(&client, "for i in 1 2; do sleep 1; done; echo built; exit 3").await;

	let result = completed_result(wait_for_terminal_task(&client, &id).await);
	assert_eq!(result.is_error, Some(true), "{result:?}");
	let text = result_text(&result);
	assert!(text.starts_with("Command failed with exit code 3"), "{text}");
	assert!(text.contains("built"), "{text}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_task_stops_the_job_and_reports_cancelled() {
	let (client, _server_task, _unsolicited) = connect_with_tasks().await;
	let id = start_task(
		&client,
		"for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do sleep 1; done",
	)
	.await;

	let started = tokio::time::Instant::now();
	client
		.cancel_task(CancelTaskParams::new(id.clone()))
		.await
		.expect("tasks/cancel");
	let task = wait_for_terminal_task(&client, &id).await;
	assert_eq!(task.status(), TaskStatus::Cancelled, "{task:?}");
	assert!(
		started.elapsed() < Duration::from_secs(10),
		"cancel must stop the job, not wait it out"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_task_id_is_invalid_params() {
	let (client, _server_task, _unsolicited) = connect_with_tasks().await;
	for error in [
		client.get_task(GetTaskParams::new("0-0")).await.expect_err("tasks/get"),
		client
			.cancel_task(CancelTaskParams::new("0-0"))
			.await
			.expect_err("tasks/cancel"),
		client
			.update_task(UpdateTaskParams::new("0-0", InputResponses::new()))
			.await
			.expect_err("tasks/update"),
	] {
		match error {
			rmcp::ServiceError::McpError(error) => {
				assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{error:?}")
			}
			other => panic!("expected an MCP error, got {other:?}"),
		}
	}
}

/// No shell task asks for input, so a client's responses are acknowledged and
/// change nothing.
#[tokio::test(flavor = "multi_thread")]
async fn update_on_a_known_task_is_acknowledged() {
	let (client, _server_task, _unsolicited) = connect_with_tasks().await;
	let id = start_task(&client, two_second_command()).await;
	client
		.update_task(UpdateTaskParams::new(id.clone(), InputResponses::new()))
		.await
		.expect("tasks/update");
	let result = completed_result(wait_for_terminal_task(&client, &id).await);
	assert_ne!(result.is_error, Some(true), "{result:?}");
}

/// The tasks extension belongs to the 2026-07-28 revision: an older connection
/// keeps the resource link even when its client declared tasks.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_client_declaring_tasks_still_gets_a_resource_link() {
	let (client, _server_task, _unsolicited) =
		connect_with_lifecycle(ProtocolVersion::V_2025_11_25, ClientLifecycleMode::Initialize, true).await;
	let uri = start_job(&client).await;
	assert!(uri.starts_with("octofs://jobs/"), "{uri}");
}

/// Hints raised when the command started would be lost with the request that
/// raised them; the task's result carries them instead. The live path is an
/// edit's `check`: the edit result follows the command's output, and its hint
/// comes in a block of its own.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn launch_hints_reach_the_task_result() {
	let (client, _server_task, _unsolicited) = connect_with_tasks().await;
	let create = client
		.call_tool(
			CallToolRequestParams::new("text_edit").with_arguments(
				json!({ "command": "create", "path": "hinted.txt", "file_text": "alpha   beta\n" })
					.as_object()
					.unwrap()
					.clone(),
			),
		)
		.await
		.expect("create");
	assert_ne!(create.is_error, Some(true), "{:?}", create.content);
	// The single-space old_str misses the file's run of spaces exactly, so the
	// edit lands through the whitespace-normalized match and raises a hint; the
	// check outlives the foreground window, so the call is handed over as a task.
	let edit = json!({
		"command": "str_replace",
		"path": "hinted.txt",
		"old_str": "alpha beta",
		"new_str": "alpha gamma",
		"check": two_second_command(),
	});
	let params = CallToolRequestParams::new("text_edit").with_arguments(edit.as_object().unwrap().clone());
	let id = match client.call_tool_once(params).await.expect("edit with check") {
		CallToolResponse::Task(created) => created.task.task_id,
		other => panic!("a promoted check is handed over as a task; got {other:?}"),
	};

	let result = completed_result(wait_for_terminal_task(&client, &id).await);
	let text = result_text(&result);
	assert!(!text.contains("⚠️"), "hints stay out of the output: {text}");
	let hints = hint_text(&result).expect("hint block");
	assert!(hints.contains("whitespace normalized"), "{hints}");
}

#[test]
fn task_timestamps_are_rfc3339_utc() {
	assert_eq!(super::rfc3339(0), "1970-01-01T00:00:00Z");
	assert_eq!(super::rfc3339(1_792_000_000), "2026-10-14T17:46:40Z");
}

#[test]
fn job_label_names_the_command_within_bounds() {
	assert_eq!(super::job_label("  cargo test  "), "shell: cargo test");
	assert_eq!(super::job_label("   "), "background shell job");
	assert_eq!(super::job_label(&"x".repeat(200)), format!("shell: {}", "x".repeat(80)));
}

#[test]
fn running_job_status_names_its_pid_kill_command_and_progress() {
	use crate::mcp::fs::background::{JobStatus, JobView};
	let view = |status| JobView {
		command: "cargo test".to_string(),
		status,
		output: "compiling\nrunning 12 tests\n\n".to_string(),
		truncated: false,
		started_unix: 0,
		finished_unix: None,
		cancel_requested: false,
		pid: 4242,
	};
	let stop = if cfg!(target_os = "windows") {
		"taskkill /PID 4242 /T /F"
	} else {
		"kill -- -4242"
	};

	let running = view(JobStatus::Running);
	let created = super::job_status_message(&running, false);
	assert_eq!(created, format!("shell: cargo test · PID 4242 (stop: {stop})"));
	assert_eq!(
		super::job_status_message(&running, true),
		format!("{created} · running 12 tests"),
		"an idle job polls to the same status: no elapsed counter"
	);
	assert_eq!(
		super::job_status_message(&view(JobStatus::Exited(0)), true),
		"shell: cargo test",
		"a finished job has nothing left to kill"
	);
}

#[test]
fn job_result_frames_an_exit_like_a_foreground_call() {
	let parse = |object| {
		serde_json::from_value::<CallToolResult>(serde_json::Value::Object(object)).expect("result is a CallToolResult")
	};
	let succeeded = parse(super::job_result(0, "done", "", &[]));
	assert_ne!(succeeded.is_error, Some(true));
	assert_eq!(result_text(&succeeded), "done");
	assert_eq!(succeeded.content.len(), 1, "no hints, no hint block");

	let failed = parse(super::job_result(2, "boom", "\n\nedited", &["hint".to_string()]));
	assert_eq!(failed.is_error, Some(true));
	assert_eq!(
		result_text(&failed),
		"Command failed with exit code 2\n\nboom\n\nedited"
	);
	assert_eq!(hint_text(&failed).as_deref(), Some("⚠️ hint"));
}

/// 2026-07-28 requires `ttlMs` and `cacheScope` on list and read results. A
/// strict client (Claude Code's `server/discover` runtime) rejects results
/// without them and never loads octofs's tools.
#[tokio::test(flavor = "multi_thread")]
async fn results_carry_cache_hints_on_2026_07_28() {
	let (client, _server_task, _unsolicited) = connect().await;

	let tools = client.list_tools(None).await.expect("list tools");
	assert_eq!(tools.ttl_ms, Some(0));
	assert_eq!(tools.cache_scope, Some(CacheScope::Private));

	let uri = start_job(&client).await;
	let resources = client.list_resources(None).await.expect("list resources");
	assert_eq!(resources.ttl_ms, Some(0));
	assert_eq!(resources.cache_scope, Some(CacheScope::Private));

	let read = client
		.read_resource(ReadResourceRequestParams::new(uri))
		.await
		.expect("read job resource");
	assert_eq!(read.ttl_ms, Some(0));
	assert_eq!(read.cache_scope, Some(CacheScope::Private));
}

/// The hints don't exist before 2026-07-28, so legacy results stay unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_results_carry_no_cache_hints() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;

	let tools = client.list_tools(None).await.expect("list tools");
	assert_eq!(tools.ttl_ms, None);
	assert_eq!(tools.cache_scope, None);

	let uri = start_job(&client).await;
	let resources = client.list_resources(None).await.expect("list resources");
	assert_eq!(resources.ttl_ms, None);
	assert_eq!(resources.cache_scope, None);

	let read = client
		.read_resource(ReadResourceRequestParams::new(uri))
		.await
		.expect("read job resource");
	assert_eq!(read.ttl_ms, None);
	assert_eq!(read.cache_scope, None);
}

/// A job link reads through `view` exactly as through `resources/read`: models try
/// `view` on it first, and a client's resource reader may be deferred.
#[tokio::test(flavor = "multi_thread")]
async fn view_reads_a_job_link_like_resources_read() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;
	let uri = start_job(&client).await;
	wait_for_job_exit(&uri).await;

	let read = client
		.read_resource(ReadResourceRequestParams::new(uri.clone()))
		.await
		.expect("read job resource");
	let expected = match &read.contents[0] {
		rmcp::model::ResourceContents::TextResourceContents { text, .. } => text.clone(),
		other => panic!("job resource is text, got {other:?}"),
	};
	assert!(expected.contains("status: exited with code 0"), "{expected}");

	let view = |path: String| {
		let serde_json::Value::Object(arguments) = json!({ "path": path }) else {
			unreachable!("literal object argument")
		};
		client.call_tool(CallToolRequestParams::new("view").with_arguments(arguments))
	};
	let result = view(uri.clone()).await.expect("call view");
	assert_ne!(result.is_error, Some(true), "{:?}", result.content);
	let text = result
		.content
		.iter()
		.find_map(|block| match block {
			ContentBlock::Text(text) => Some(text.text.clone()),
			_ => None,
		})
		.expect("text result");
	assert_eq!(text, expected);

	let missing = view("octofs://jobs/0-0".to_string()).await.expect("call view");
	assert_eq!(missing.is_error, Some(true), "unknown job id is an error");
}

/// The tool handlers are thin wrappers: build McpToolCall from the session
/// workdir, run the execute fn, append hints. Drive them end-to-end through
/// the MCP connection so the wrapper lines count as covered.
#[tokio::test(flavor = "multi_thread")]
async fn tool_handlers_text_edit_batch_edit_copy_from_round_trip() {
	let (client, _server_task, _unsolicited) = connect().await;

	let call = |tool: &'static str, arguments: serde_json::Map<String, serde_json::Value>| {
		client.call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
	};

	// text_edit create
	let create = call(
		"text_edit",
		json!({
			"command": "create",
			"path": "wrapper.txt",
			"file_text": "alpha\nbeta\n"
		})
		.as_object()
		.unwrap()
		.clone(),
	)
	.await
	.expect("text_edit create");
	assert_ne!(create.is_error, Some(true), "{:?}", create.content);

	// View the file to obtain line ids for batch_edit.
	let viewed = call(
		"view",
		json!({ "path": "wrapper.txt", "full": true })
			.as_object()
			.unwrap()
			.clone(),
	)
	.await
	.expect("view wrapper");
	let text = viewed
		.content
		.iter()
		.find_map(|block| match block {
			ContentBlock::Text(text) => Some(text.text.clone()),
			_ => None,
		})
		.expect("view result text");
	let id = text
		.lines()
		.find(|l| l.contains("alpha"))
		.and_then(|l| l.split(' ').next())
		.unwrap_or_else(|| panic!("no alpha line id in view output: {text}"));
	let edit = call(
		"batch_edit",
		json!({
			"path": "wrapper.txt",
			"operations": [
				{ "operation": "replace", "start": id, "content": "ALPHA" }
			]
		})
		.as_object()
		.unwrap()
		.clone(),
	)
	.await
	.expect("batch_edit");
	assert_ne!(edit.is_error, Some(true), "{:?}", edit.content);

	// batch_edit copy_from: copy the edited line into a new file
	let copy = call(
		"batch_edit",
		json!({
			"path": "copied.txt",
			"operations": [
				{ "operation": "insert", "start": -1, "copy_from": { "path": "wrapper.txt", "start": 1 } }
			]
		})
		.as_object()
		.unwrap()
		.clone(),
	)
	.await
	.expect("batch_edit copy_from");
	assert_ne!(copy.is_error, Some(true), "{:?}", copy.content);

	// Verify the copy landed via view
	let view = call("view", json!({ "path": "copied.txt" }).as_object().unwrap().clone())
		.await
		.expect("view copied");
	let text = view
		.content
		.iter()
		.find_map(|block| match block {
			ContentBlock::Text(text) => Some(text.text.clone()),
			_ => None,
		})
		.expect("view result text");
	assert!(text.contains("ALPHA"), "copied content: {text}");

	// Error path: batch_edit with a stale line id must surface the error.
	let stale = call(
		"batch_edit",
		json!({
			"path": "wrapper.txt",
			"operations": [
				{ "operation": "replace", "start": "99:zz", "content": "x" }
			]
		})
		.as_object()
		.unwrap()
		.clone(),
	)
	.await
	.expect("batch_edit stale returns a response");
	assert_eq!(stale.is_error, Some(true), "stale id must error");
}

/// `view` reads several files in one call: a `|` list in `path`, or `ranges` spans that
/// name their own file. Driven through the MCP connection, so the served schema has to
/// accept both forms.
#[tokio::test(flavor = "multi_thread")]
async fn view_reads_several_files_in_one_call() {
	let (client, _server_task, _unsolicited) = connect().await;

	let call = |tool: &'static str, arguments: serde_json::Value| {
		client.call_tool(CallToolRequestParams::new(tool).with_arguments(arguments.as_object().unwrap().clone()))
	};
	let text_of = |content: &[ContentBlock]| {
		content
			.iter()
			.find_map(|block| match block {
				ContentBlock::Text(text) => Some(text.text.clone()),
				_ => None,
			})
			.expect("view result text")
	};

	for (path, content) in [("several_a.txt", "a1\na2\n"), ("several_b.txt", "b1\nb2\n")] {
		let created = call(
			"text_edit",
			json!({ "command": "create", "path": path, "file_text": content }),
		)
		.await
		.expect("text_edit create");
		assert_ne!(created.is_error, Some(true), "{:?}", created.content);
	}

	let listed = call("view", json!({ "path": "several_a.txt|several_b.txt", "full": true }))
		.await
		.expect("view path list");
	assert_ne!(listed.is_error, Some(true), "{:?}", listed.content);
	let listed = text_of(&listed.content);
	assert!(listed.starts_with("several_a.txt:\n1:"), "{listed}");
	assert!(listed.contains("\n\nseveral_b.txt:\n1:"), "{listed}");

	let ranged = call(
		"view",
		json!({ "path": "several_a.txt", "ranges": [{ "start": 2 }, { "path": "several_b.txt", "end": 1 }] }),
	)
	.await
	.expect("view ranges of two files");
	assert_ne!(ranged.is_error, Some(true), "{:?}", ranged.content);
	let ranged = text_of(&ranged.content);
	assert!(ranged.starts_with("several_a.txt:\n2:"), "{ranged}");
	assert!(ranged.contains("\n\nseveral_b.txt:\n1:"), "{ranged}");
}

#[tokio::test(flavor = "multi_thread")]
async fn audited_view_ranges_without_default_path() {
	let (client, _server_task, _unsolicited) = connect().await;
	let file = tempfile::NamedTempFile::new().unwrap();
	tokio::fs::write(file.path(), "first\nsecond\n").await.unwrap();
	let call = |arguments: serde_json::Value| {
		client.call_tool(CallToolRequestParams::new("view").with_arguments(arguments.as_object().unwrap().clone()))
	};
	let named = call(json!({"ranges": [{"path": file.path(), "start": 2}]}))
		.await
		.unwrap();
	assert_ne!(named.is_error, Some(true), "{:?}", named.content);
	assert!(
		matches!(&named.content[0], ContentBlock::Text(t) if t.text.contains("second") && !t.text.contains("first"))
	);
	for bad in [
		json!({}),
		json!({"ranges":[]}),
		json!({"ranges":[{"path":file.path()}, {"start":1}]}),
	] {
		let result = call(bad).await.unwrap();
		assert_eq!(result.is_error, Some(true), "{:?}", result.content);
	}
}

#[tokio::test(flavor = "multi_thread")]
async fn audited_batch_target_conflict_never_writes() {
	let (client, _server_task, _unsolicited) = connect().await;
	let root = tempfile::tempdir().unwrap();
	let a = root.path().join("a");
	let b = root.path().join("b");
	for file in [&a, &b] {
		tokio::fs::write(file, "original\n").await.unwrap();
	}
	for path in [json!(b), json!(3)] {
		let args = json!({"path": a, "operations":[
			{"operation":"insert", "start":0, "content":"first"},
			{"operation":"insert", "start":-1, "path":path, "content":"last"}
		]});
		let result = client
			.call_tool(CallToolRequestParams::new("batch_edit").with_arguments(args.as_object().unwrap().clone()))
			.await
			.unwrap();
		assert_eq!(result.is_error, Some(true), "{:?}", result.content);
		for file in [&a, &b] {
			assert_eq!(tokio::fs::read(file).await.unwrap(), b"original\n");
		}
	}
}

/// A span of `ranges` defaults every field, so a caller names only what differs: the
/// file, the first line or the last.
#[tokio::test(flavor = "multi_thread")]
async fn view_range_items_take_an_optional_path_and_require_nothing() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;
	let tools = client.list_tools(None).await.expect("list tools");
	let view = tools.tools.iter().find(|tool| tool.name == "view").expect("view tool");
	let range = &view.input_schema["$defs"]["ViewRange"];
	let properties = range["properties"].as_object().expect("range properties");
	for name in ["path", "start", "end"] {
		assert!(properties.contains_key(name), "a span takes `{name}`: {range}");
	}
	assert!(
		range
			.get("required")
			.and_then(|required| required.as_array())
			.is_none_or(|required| required.is_empty()),
		"every field of a span has a default: {range}"
	);
}

/// Keep relation and mode requirements on the *served* schemas, after the client-facing
/// normalization. A serializer that drops these still generates valid-looking flat objects.
#[tokio::test(flavor = "multi_thread")]
async fn served_schemas_keep_conditional_tool_arguments() {
	let (client, _server_task, _) = connect_legacy().await;
	let tools = client.list_tools(None).await.unwrap();
	let schema = |name: &str| &tools.tools.iter().find(|t| t.name == name).unwrap().input_schema;
	let view = schema("view");
	assert_eq!(view["if"]["not"]["required"], json!(["path"]));
	assert_eq!(
		view["then"]["properties"]["ranges"]["items"]["required"],
		json!(["path"])
	);
	assert_eq!(view["properties"]["ranges"]["minItems"], 1);
	let modes = &view["dependentSchemas"];
	assert_eq!(modes["ast"]["then"]["required"], json!(["content"]));
	assert_eq!(modes["flags"]["then"]["properties"]["content"], false);
	assert_eq!(modes["flags"]["else"]["then"]["required"], json!(["content"]));

	let symbol = schema("symbol");
	assert_eq!(
		symbol["if"]["properties"]["relation"]["enum"],
		json!(["imports", "imported_by"])
	);
	assert_eq!(symbol["then"]["required"], json!(["path"]));
	assert_eq!(symbol["else"]["required"], json!(["name"]));
	assert_eq!(symbol["else"]["if"]["properties"]["relation"]["const"], "path");
	assert_eq!(symbol["else"]["then"]["required"], json!(["to"]));
	for guard in [
		&symbol["then"]["properties"]["path"],
		&symbol["else"]["properties"]["name"],
		&symbol["else"]["then"]["properties"]["to"],
	] {
		let pattern = regex::Regex::new(guard["pattern"].as_str().unwrap()).unwrap();
		assert!(!pattern.is_match("") && !pattern.is_match(" ") && pattern.is_match("a"));
	}
}

/// `check` runs as `shell` after the edit lands and its output follows the edit result;
/// a failed edit never runs it.
#[tokio::test(flavor = "multi_thread")]
async fn edit_check_runs_after_a_written_edit_only() {
	let (client, _server_task, _unsolicited) = connect().await;
	let call = |tool: &'static str, arguments: serde_json::Value| {
		client.call_tool(CallToolRequestParams::new(tool).with_arguments(arguments.as_object().unwrap().clone()))
	};
	let text = |result: &rmcp::model::CallToolResult| {
		result
			.content
			.iter()
			.filter_map(|block| match block {
				ContentBlock::Text(text) => Some(text.text.clone()),
				_ => None,
			})
			.collect::<String>()
	};

	call(
		"text_edit",
		json!({ "command": "create", "path": "checked.txt", "file_text": "one\n" }),
	)
	.await
	.expect("create");
	let edited = call(
		"text_edit",
		json!({ "command": "str_replace", "path": "checked.txt", "old_str": "one", "new_str": "one\ntwo", "check": "wc -l checked.txt" }),
	)
	.await
	.expect("edit with check");
	assert_ne!(edited.is_error, Some(true), "{:?}", edited.content);
	let output = text(&edited);
	let check_at = output
		.find("2 checked.txt")
		.unwrap_or_else(|| panic!("check output missing: {output}"));
	assert!(check_at > 0, "the edit result leads the check output: {output}");

	let red = call(
		"text_edit",
		json!({ "command": "str_replace", "path": "checked.txt", "old_str": "two", "new_str": "three", "check": "false" }),
	)
	.await
	.expect("edit with failing check");
	assert_ne!(
		red.is_error,
		Some(true),
		"the edit landed, so the call succeeds: {:?}",
		red.content
	);
	let output = text(&red);
	assert!(output.contains("Check: Command failed with exit code 1"), "{output}");

	let failed = call(
		"batch_edit",
		json!({
			"path": "checked.txt",
			"operations": [{ "operation": "replace", "start": "99:zz", "content": "x" }],
			"check": "touch check-ran.txt"
		}),
	)
	.await
	.expect("failed edit returns a response");
	assert_eq!(failed.is_error, Some(true), "stale id must error");
	let probe = call("view", json!({ "path": "check-ran.txt" }))
		.await
		.expect("view probe");
	assert_eq!(probe.is_error, Some(true), "the check must not run after a failed edit");
}

// A model that names one edit in a shape the schema did not anticipate is still
// naming one edit; these coercions keep that from costing a round-trip.
#[test]
fn batch_edit_accepts_content_as_a_list_of_lines() {
	let params: super::BatchEditParams = serde_json::from_value(serde_json::json!({
		"path": "src/lib.rs",
		"operations": [{
			"operation": "replace",
			"start": "7:56",
			"end": "7:56",
			"content": ["use a::B;", "use c::D;"],
		}],
	}))
	.expect("list content is joined");
	let super::BatchEditOperation::Replace { payload, .. } = &params.operations[0] else {
		panic!("expected replace")
	};
	assert_eq!(payload.content.as_deref(), Some("use a::B;\nuse c::D;"));
}

#[test]
fn batch_edit_hoists_a_path_carried_on_every_operation() {
	let params: super::BatchEditParams = serde_json::from_value(serde_json::json!({
		"operations": [
			{"operation": "replace", "start": "7:56", "content": "a", "path": "src/lib.rs"},
			{"operation": "insert", "start": 0, "content": "b", "path": "src/lib.rs"},
		],
	}))
	.expect("a single agreed path is the target");
	assert_eq!(params.path, "src/lib.rs");
	assert_eq!(params.operations.len(), 2);
}

#[test]
fn batch_edit_rejects_operations_naming_different_files() {
	let err = serde_json::from_value::<super::BatchEditParams>(serde_json::json!({
		"operations": [
			{"operation": "replace", "start": "7:56", "content": "a", "path": "src/one.rs"},
			{"operation": "replace", "start": "9:aa", "content": "b", "path": "src/two.rs"},
		],
	}))
	.expect_err("no single target is named");
	assert!(err.to_string().contains("single file"), "got: {err}");
}

/// Only reads take plain line numbers: a replace end is only ever a line id, and edit
/// positions (op `start`) offer no integers but the anchors 0/-1.
#[test]
fn edit_schemas_allow_integers_only_as_anchors() {
	let anchors = serde_json::json!([0, -1]);
	let copy = serde_json::to_value(rmcp::schemars::schema_for!(super::CopySource)).expect("schema json");
	let copy_start = copy["properties"]["start"]["anyOf"]
		.as_array()
		.expect("copy_from start anyOf")
		.iter()
		.find(|variant| variant["type"] == "integer")
		.expect("copy_from start takes line numbers");
	assert!(copy_start.get("enum").is_none(), "copy_from start: {copy_start}");
	let schema = serde_json::to_value(rmcp::schemars::schema_for!(super::BatchEditOperation)).expect("schema json");
	let variants = schema["oneOf"]
		.as_array()
		.expect("operation discriminates insert and replace");
	let properties = |operation: &str| {
		&variants
			.iter()
			.find(|v| v["properties"]["operation"]["const"] == operation)
			.unwrap()["properties"]
	};
	let replace = properties("replace");
	let pattern = regex::Regex::new(replace["start"]["pattern"].as_str().expect("id pattern")).unwrap();
	for key in ["start", "end"] {
		assert_eq!(replace[key]["type"], "string");
		assert!(replace[key].get("anyOf").is_none());
		assert_eq!(replace[key]["pattern"], pattern.as_str());
	}
	for (id, valid) in [("1:zA", true), ("1:??", false), ("0:aa", false), ("aa", false)] {
		assert_eq!(pattern.is_match(id), valid, "{id}");
	}
	let insert = properties("insert");
	assert!(insert.get("end").is_none());
	let start = insert["start"]["anyOf"].as_array().expect("insert positions");
	assert!(start
		.iter()
		.any(|v| v["type"] == "string" && v["pattern"] == pattern.as_str()));
	assert!(start.iter().any(|v| v["type"] == "integer" && v["enum"] == anchors));
}

#[test]
fn generator_noise_is_stripped_but_parameters_named_like_it_survive() {
	let serde_json::Value::Object(mut schema) = serde_json::json!({
		"$schema": "https://json-schema.org/draft/2020-12/schema",
		"type": "object",
		"properties": {
			"context": {"type": "integer", "format": "uint", "minimum": 0, "default": null},
			"mode": {"type": "string", "default": "fast"},
			"format": {"type": "string", "default": null},
			"start": {"anyOf": [{"type": "string"}, {"type": "integer", "format": "int64"}]},
		},
		"$defs": {"Op": {"type": "integer", "format": "int64"}},
	}) else {
		unreachable!("literal object")
	};
	super::strip_generator_noise(&mut schema);
	assert_eq!(
		serde_json::Value::Object(schema),
		serde_json::json!({
			"type": "object",
			"properties": {
				"context": {"type": "integer", "minimum": 0},
				"mode": {"type": "string", "default": "fast"},
				"format": {"type": "string"},
				"start": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
			},
			"$defs": {"Op": {"type": "integer"}},
		})
	);
}

/// The served tool list carries no generator noise and keeps every parameter.
#[tokio::test(flavor = "multi_thread")]
async fn served_tool_schemas_carry_no_generator_noise() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;
	let tools = client.list_tools(None).await.expect("list tools");
	assert_eq!(tools.tools.len(), 5);
	for tool in &tools.tools {
		let schema = serde_json::to_string(tool.input_schema.as_ref()).expect("schema json");
		assert!(
			!schema.contains("\"$schema\"") && !schema.contains("\"format\"") && !schema.contains("\"default\":null"),
			"{}: {schema}",
			tool.name
		);
	}
	let view = tools.tools.iter().find(|tool| tool.name == "view").expect("view tool");
	let properties = view.input_schema["properties"].as_object().expect("view properties");
	for name in [
		"path",
		"start",
		"end",
		"ranges",
		"pattern",
		"content",
		"regex",
		"max_depth",
		"context",
		"full",
	] {
		assert!(properties.contains_key(name), "view keeps `{name}`");
	}
}

/// Every parameter octofs runs as a shell command says so in its schema, and no other
/// parameter does: a client reads the mark instead of knowing octofs's parameter names.
#[tokio::test(flavor = "multi_thread")]
async fn executed_parameters_are_marked_as_shell_commands() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;
	let tools = client.list_tools(None).await.expect("list tools");
	let mut marked = Vec::new();
	for tool in &tools.tools {
		let properties = tool.input_schema["properties"].as_object().expect("properties");
		for (name, schema) in properties {
			if schema.get("contentMediaType").and_then(|media| media.as_str()) == Some(super::SHELL_COMMAND_MEDIA_TYPE)
			{
				assert_eq!(schema["type"], "string", "{}.{name}", tool.name);
				marked.push(format!("{}.{name}", tool.name));
			}
		}
	}
	marked.sort();
	assert_eq!(marked, ["batch_edit.check", "shell.command", "text_edit.check"]);
}

fn context_with_session(
	peer: &rmcp::Peer<rmcp::RoleServer>,
	session: serde_json::Value,
) -> rmcp::service::RequestContext<rmcp::RoleServer> {
	let mut context = rmcp::service::RequestContext::new(rmcp::model::RequestId::Number(1), peer.clone());
	let capabilities: ClientCapabilities =
		serde_json::from_value(json!({ "experimental": { "session": session } })).expect("session capabilities");
	context.meta.set_client_capabilities(capabilities);
	context
}

fn session_context(
	peer: &rmcp::Peer<rmcp::RoleServer>,
	id: &str,
	workdir: &std::path::Path,
	context_epoch: Option<u64>,
) -> rmcp::service::RequestContext<rmcp::RoleServer> {
	context_with_session(
		peer,
		json!({"session_id": id, "workdir": workdir, "context_epoch": context_epoch}),
	)
}

/// Octomind shares one connection between its sessions: each keeps its own
/// anchor and view cache.
#[tokio::test]
async fn sessions_sharing_a_connection_keep_their_own_workdir() {
	let root = tempfile::tempdir().expect("server root");
	let first = tempfile::tempdir().expect("first workdir");
	let second = tempfile::tempdir().expect("second workdir");
	let server = OctofsServer::with_root(root.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server.clone(), transport, None);
	let peer = service.peer();

	let a = server.session(&session_context(peer, "a", first.path(), Some(0)));
	let b = server.session(&session_context(peer, "b", second.path(), Some(0)));
	assert_eq!(a.workdir, first.path());
	assert_eq!(b.workdir, second.path());
	assert!(!Arc::ptr_eq(
		a.view_cache.as_ref().expect("a view cache"),
		b.view_cache.as_ref().expect("b view cache")
	));

	let again = server.session(&session_context(peer, "a", first.path(), Some(0)));
	assert!(Arc::ptr_eq(&a, &again), "a revisited session keeps its state");

	let moved = server.session(&session_context(peer, "a", second.path(), Some(0)));
	assert_eq!(moved.workdir, second.path(), "a moved anchor starts over");

	let anonymous = server.session(&rmcp::service::RequestContext::new(
		rmcp::model::RequestId::Number(2),
		peer.clone(),
	));
	assert_eq!(anonymous.workdir, root.path());
}

#[test]
fn least_recently_used_session_is_dropped_at_capacity() {
	let sessions = Sessions::default();
	let root = std::path::PathBuf::from("/");
	let first = sessions.get(Some("0".to_string()), root.clone(), None);
	for index in 1..MAX_TRACKED_SESSIONS {
		sessions.get(Some(index.to_string()), root.clone(), None);
	}
	let touched = sessions.get(Some("0".to_string()), root.clone(), None);
	assert!(Arc::ptr_eq(&first, &touched));

	sessions.get(Some("new".to_string()), root, None);
	let states = sessions.states.lock().expect("sessions lock");
	assert_eq!(states.len(), MAX_TRACKED_SESSIONS);
	assert!(states.contains_key(&Some("0".to_string())));
	assert!(!states.contains_key(&Some("1".to_string())));
}

/// Deltas are opt-in: only a client that reports a `context_epoch` gets them,
/// and a new epoch (the client compacted or rewrote what the model was served)
/// serves the next whole-file view in full again while the session keeps its
/// state. A client without an epoch is always served whole files.
#[tokio::test]
async fn view_deltas_follow_the_client_context_epoch() {
	let dir = tempfile::tempdir().expect("workdir");
	let file = dir.path().join("f.txt");
	std::fs::write(&file, "one\n").expect("write file");
	let server = OctofsServer::with_root(dir.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server.clone(), transport, None);
	let peer = service.peer();
	let view = |id: &str, epoch: Option<u64>| {
		let state = server.session(&session_context(peer, id, dir.path(), epoch));
		let call = crate::mcp::McpToolCall::test_call("view", json!({"path": file.to_string_lossy()}));
		async move {
			crate::mcp::request_ctx::with_request_context(state.view_cache.clone(), async {
				crate::mcp::fs::execute_view(&call).await.expect("view")
			})
			.await
		}
	};
	let unchanged = "[unchanged since you last viewed";

	assert!(view("plain", None).await.ends_with(" one"));
	assert!(view("plain", None).await.ends_with(" one"), "no epoch, no delta");

	assert!(view("s", Some(0)).await.ends_with(" one"));
	assert!(view("s", Some(0)).await.starts_with(unchanged));
	let before = server.session(&session_context(peer, "s", dir.path(), Some(0)));

	assert!(view("s", Some(1)).await.ends_with(" one"), "new epoch serves in full");
	assert!(view("s", Some(1)).await.starts_with(unchanged));
	let after = server.session(&session_context(peer, "s", dir.path(), Some(1)));
	assert!(Arc::ptr_eq(&before, &after), "a new epoch keeps the session");
}

/// A client marks the calls a script makes (`experimental.session.script`). What
/// a script views goes to the script, so it is served whole every time and is
/// not counted as seen by the model: the model's own first view is whole too.
#[tokio::test]
async fn a_script_view_is_not_recorded_as_seen_by_the_model() {
	let dir = tempfile::tempdir().expect("workdir");
	let file = dir.path().join("f.txt");
	std::fs::write(&file, "one\n").expect("write file");
	let server = OctofsServer::with_root(dir.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server.clone(), transport, None);
	let peer = service.peer();
	let model = session_context(peer, "s", dir.path(), Some(0));
	let script = context_with_session(
		peer,
		json!({"session_id": "s", "workdir": dir.path(), "context_epoch": 0, "script": true}),
	);
	assert!(OctofsServer::for_script(&script));
	assert!(!OctofsServer::for_script(&model));
	assert!(!OctofsServer::for_script(&rmcp::service::RequestContext::new(
		rmcp::model::RequestId::Number(1),
		peer.clone()
	)));

	let view_call = || crate::mcp::McpToolCall::test_call("view", json!({"path": file.to_string_lossy()}));
	// What `OctofsServer::view` does for a call `for_script` is true for.
	let script_view = || {
		let call = view_call();
		async move {
			crate::mcp::request_ctx::with_request_context(None, async {
				crate::mcp::fs::execute_view(&call).await.expect("view")
			})
			.await
		}
	};
	let model_view = || {
		let call = view_call();
		let cache = server.session(&model).view_cache.clone();
		async move {
			crate::mcp::request_ctx::with_request_context(cache, async {
				crate::mcp::fs::execute_view(&call).await.expect("view")
			})
			.await
		}
	};

	assert!(script_view().await.ends_with(" one"));
	assert!(
		script_view().await.ends_with(" one"),
		"a script is never answered with a delta"
	);
	assert!(
		model_view().await.ends_with(" one"),
		"the model has not seen the file yet"
	);
	assert!(model_view().await.starts_with("[unchanged since you last viewed"));
	assert!(script_view().await.ends_with(" one"));
}

#[test]
fn strip_null_variants_collapses_nullable_types_and_unions() {
	let mut schema = serde_json::json!({
		"path": {"type": ["string", "null"]},
		"start": {"anyOf": [{"type": "string"}, {"type": "integer"}, {"type": "null"}]},
		"items": {"type": "array", "items": {"type": ["integer", "null"]}},
		"kept": {"type": ["string", "integer"]},
	});
	super::strip_null_variants(&mut schema);
	assert_eq!(
		schema,
		serde_json::json!({
			"path": {"type": "string"},
			"start": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
			"items": {"type": "array", "items": {"type": "integer"}},
			"kept": {"type": ["string", "integer"]},
		})
	);
	// A single-variant anyOf collapses into the parent, keeping its keys.
	let mut schema = serde_json::json!({"end": {"anyOf": [{"type": "string", "description": "d"}, {"type": "null"}]}});
	super::strip_null_variants(&mut schema);
	assert_eq!(schema["end"]["type"], "string");
	assert_eq!(schema["end"]["description"], "d");
	assert!(schema["end"].get("anyOf").is_none());
}

#[test]
fn batch_edit_rejects_non_string_list_content_and_missing_path() {
	// A list holding a non-string element is a clear error, not silent loss.
	let err = serde_json::from_value::<super::BatchEditParams>(serde_json::json!({
		"path": "f",
		"operations": [{"operation": "insert", "start": 0, "content": ["a", 3]}],
	}))
	.expect_err("non-string list element");
	assert!(err.to_string().contains("content list must hold strings"), "got: {err}");

	// Non-string, non-list content is rejected too.
	let err = serde_json::from_value::<super::BatchEditParams>(serde_json::json!({
		"path": "f",
		"operations": [{"operation": "insert", "start": 0, "content": 42}],
	}))
	.expect_err("numeric content");
	assert!(
		err.to_string().contains("content must be a string or a list of lines"),
		"got: {err}"
	);

	// No path anywhere is a missing-field error.
	let err = serde_json::from_value::<super::BatchEditParams>(serde_json::json!({
		"operations": [{"operation": "insert", "start": 0, "content": "a"}],
	}))
	.expect_err("no path named");
	assert!(err.to_string().contains("path"), "got: {err}");

	// A malformed operation body surfaces serde's error.
	let err = serde_json::from_value::<super::BatchEditParams>(serde_json::json!({
		"path": "f",
		"operations": [{"operation": "teleport", "start": 0, "content": "a"}],
	}))
	.expect_err("unknown operation");
	assert!(!err.to_string().is_empty());
}

#[tokio::test]
async fn text_edit_lists_edits_first_and_has_no_apply_patch() {
	let (client, _server_task, _unsolicited) = connect().await;
	let tools = client.list_tools(None).await.unwrap();
	let tool = tools.tools.iter().find(|t| t.name == "text_edit").unwrap();
	let schema = serde_json::to_string(&tool.input_schema).unwrap();
	assert!(!schema.contains("apply_patch"));
	assert!(tool.input_schema["properties"].get("patch").is_none());
	assert!(tool.input_schema["properties"].get("edits").is_some());
	let description = tool.description.as_ref().unwrap();
	let example = description
		.strip_prefix("str_replace: edits example: ")
		.expect("lead with the edits form")
		.split_once(". ")
		.expect("complete example")
		.0;
	let args: super::TextEditParams = serde_json::from_str(example).expect("callable example");
	assert!(matches!(args.command, Some(super::TextEditCommand::StrReplace)));
	assert_eq!(args.edits.unwrap().len(), 1);
	assert!(!description.contains("apply_patch"));
}

/// Request context whose `experimental.session` carries the given `shell` value (omitted for `None`).
fn shell_context(
	peer: &rmcp::Peer<rmcp::RoleServer>,
	shell: Option<serde_json::Value>,
) -> rmcp::service::RequestContext<rmcp::RoleServer> {
	let mut session = json!({ "session_id": "s" });
	if let Some(shell) = shell {
		session["shell"] = shell;
	}
	context_with_session(peer, session)
}

#[tokio::test]
async fn shell_is_granted_unless_the_session_says_false() {
	let root = tempfile::tempdir().expect("server root");
	let server = OctofsServer::with_root(root.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server, transport, None);
	let peer = service.peer();

	for (shell, granted) in [
		(None, true),
		(Some(json!(true)), true),
		(Some(json!(false)), false),
		(Some(json!("no")), true),
	] {
		assert_eq!(
			OctofsServer::shell_granted(&shell_context(peer, shell.clone())),
			granted,
			"{shell:?}"
		);
	}
	let anonymous = rmcp::service::RequestContext::new(rmcp::model::RequestId::Number(2), peer.clone());
	assert!(
		OctofsServer::shell_granted(&anonymous),
		"no session context keeps `check`"
	);
}

/// `check` is advertised only to sessions that may use `shell`.
#[tokio::test]
async fn edit_tools_advertise_check_only_when_shell_is_granted() {
	let root = tempfile::tempdir().expect("server root");
	let server = OctofsServer::with_root(root.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server.clone(), transport, None);
	let peer = service.peer();
	let sentence = "Optional `check`";

	for (shell, granted) in [(None, true), (Some(json!(true)), true), (Some(json!(false)), false)] {
		let result = server
			.list_tools(None, shell_context(peer, shell.clone()))
			.await
			.expect("list tools");
		for name in ["text_edit", "batch_edit"] {
			let tool = result.tools.iter().find(|tool| tool.name == name).expect("edit tool");
			let has_property = tool.input_schema["properties"].get("check").is_some();
			let has_sentence = tool.description.as_ref().expect("description").contains(sentence);
			assert_eq!(has_property, granted, "{name} property with shell {shell:?}");
			assert_eq!(has_sentence, granted, "{name} sentence with shell {shell:?}");
			if let Some(required) = tool.input_schema.get("required").and_then(|r| r.as_array()) {
				assert!(
					granted || !required.iter().any(|n| n == "check"),
					"{name} requires check"
				);
			}
		}
	}
}

/// Without `shell`, an edit that names `check` fails before anything is written.
#[tokio::test]
async fn edit_with_check_is_refused_when_shell_is_not_granted() {
	use rmcp::handler::server::wrapper::Parameters;

	let root = tempfile::tempdir().expect("server root");
	let file = root.path().join("f.txt");
	std::fs::write(&file, "one\n").expect("seed file");
	let server = OctofsServer::with_root(root.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server.clone(), transport, None);
	let peer = service.peer();
	let denied = || shell_context(peer, Some(json!(false)));

	let text_edit: super::TextEditParams = serde_json::from_value(
		json!({ "command": "str_replace", "path": "f.txt", "old_str": "one", "new_str": "two", "check": "true" }),
	)
	.expect("text_edit params");
	let error = server
		.text_edit(denied(), Parameters(text_edit))
		.await
		.expect_err("check refused");
	assert!(error.contains("`check` needs the `shell` tool"), "{error}");
	assert_eq!(std::fs::read_to_string(&file).expect("read"), "one\n");

	let batch_edit: super::BatchEditParams = serde_json::from_value(
		json!({ "path": "f.txt", "operations": [{ "operation": "insert", "start": 0, "content": "x\n" }], "check": "true" }),
	)
	.expect("batch_edit params");
	let error = server
		.batch_edit(denied(), Parameters(batch_edit))
		.await
		.expect_err("check refused");
	assert!(error.contains("`check` needs the `shell` tool"), "{error}");
	assert_eq!(std::fs::read_to_string(&file).expect("read"), "one\n");
}

#[tokio::test]
async fn a_view_call_with_the_moved_symbol_parameter_or_flag_is_rejected_after_real_deserialization() {
	// The key must survive the tool's own parameter struct: serde drops an
	// unknown field, which would turn the call into a silent listing.
	for arguments in [
		json!({ "path": "src", "symbol": "foo" }),
		json!({ "path": "src", "flags": "r" }),
	] {
		let params: super::ViewParams = serde_json::from_value(arguments).expect("view params");
		let call = crate::mcp::McpToolCall {
			tool_name: "view".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir: std::env::temp_dir(),
		};
		let error = crate::mcp::fs::execute_view(&call).await.expect_err("rejected");
		assert!(error.to_string().contains("`symbol` tool"), "{error}");
	}
}

/// `text_edit` without `command` infers `str_replace` or `create` from the other
/// parameters; `delete` and `undo_edit` are never inferred.
#[tokio::test(flavor = "multi_thread")]
async fn text_edit_infers_a_missing_command() {
	let (client, _server_task, _unsolicited) = connect().await;
	let call = |tool: &'static str, arguments: serde_json::Value| {
		client.call_tool(CallToolRequestParams::new(tool).with_arguments(arguments.as_object().unwrap().clone()))
	};

	let created = call(
		"text_edit",
		json!({ "path": "inferred.txt", "file_text": "one\ntwo\n" }),
	)
	.await
	.expect("create without command");
	assert_ne!(created.is_error, Some(true), "{:?}", created.content);

	let replaced = call(
		"text_edit",
		json!({ "path": "inferred.txt", "old_str": "one", "new_str": "uno" }),
	)
	.await
	.expect("single replacement without command");
	assert_ne!(replaced.is_error, Some(true), "{:?}", replaced.content);

	let batched = call(
		"text_edit",
		json!({ "edits": [{ "path": "inferred.txt", "old_str": "two", "new_str": "dos" }] }),
	)
	.await
	.expect("edits without command");
	assert_ne!(batched.is_error, Some(true), "{:?}", batched.content);

	let viewed = call("view", json!({ "path": "inferred.txt", "full": true }))
		.await
		.expect("view");
	let text = result_text(&viewed);
	assert!(text.contains("uno") && text.contains("dos"), "{text}");

	let explicit = call(
		"text_edit",
		json!({ "command": "str_replace", "path": "inferred.txt", "old_str": "uno", "new_str": "eins" }),
	)
	.await
	.expect("explicit command");
	assert_ne!(explicit.is_error, Some(true), "{:?}", explicit.content);

	let bare = call("text_edit", json!({ "path": "inferred.txt" }))
		.await
		.expect("bare path");
	assert_eq!(bare.is_error, Some(true));
	assert!(
		result_text(&bare).contains("Missing `command`: one of create, str_replace, delete, undo_edit."),
		"{:?}",
		bare.content
	);

	let tools = client.list_tools(None).await.unwrap();
	let schema = &tools.tools.iter().find(|t| t.name == "text_edit").unwrap().input_schema;
	let required = schema
		.get("required")
		.and_then(|r| r.as_array())
		.cloned()
		.unwrap_or_default();
	assert!(!required.contains(&json!("command")), "{required:?}");
	assert!(schema["properties"].get("command").is_some());
}

/// The names `text_edit` had before the rename are deprecated aliases: accepted on
/// input, absent from the schema.
#[tokio::test(flavor = "multi_thread")]
async fn text_edit_accepts_its_deprecated_parameter_names() {
	let (client, _server_task, _unsolicited) = connect().await;
	let call = |arguments: serde_json::Value| {
		let arguments = arguments.as_object().unwrap().clone();
		client.call_tool(CallToolRequestParams::new("text_edit").with_arguments(arguments))
	};

	let created = call(json!({ "path": "legacy.txt", "content": "one\ntwo\n" }))
		.await
		.expect("create with content");
	assert_ne!(created.is_error, Some(true), "{:?}", created.content);

	let replaced = call(json!({ "path": "legacy.txt", "old_text": "one", "new_text": "uno" }))
		.await
		.expect("replace with old_text");
	assert_ne!(replaced.is_error, Some(true), "{:?}", replaced.content);

	let batched = call(json!({ "edits": [{ "path": "legacy.txt", "old_text": "two", "new_text": "dos" }] }))
		.await
		.expect("edits with old_text");
	assert_ne!(batched.is_error, Some(true), "{:?}", batched.content);

	let tools = client.list_tools(None).await.unwrap();
	let text_edit = tools.tools.iter().find(|t| t.name == "text_edit").unwrap();
	let schema = serde_json::to_string(&text_edit.input_schema).unwrap();
	for deprecated in ["old_text", "new_text", "\"content\""] {
		assert!(!schema.contains(deprecated), "{deprecated} leaked into the schema");
	}
}

/// `view` has no `paths` parameter: the call must reach the error that names the
/// `|`-joined `path`, with or without a `path`, and for an image path too.
#[tokio::test]
async fn a_view_call_with_paths_is_rejected_with_the_joined_path_after_real_deserialization() {
	for arguments in [
		json!({ "paths": ["a.rs", "b.rs"] }),
		json!({ "path": "c.rs", "paths": ["a.rs", "b.rs"] }),
		json!({ "path": "pic.png", "paths": ["a.rs", "b.rs"] }),
	] {
		let params: super::ViewParams = serde_json::from_value(arguments).expect("view params");
		let call = crate::mcp::McpToolCall {
			tool_name: "view".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir: std::env::temp_dir(),
		};
		let error = crate::mcp::fs::execute_view(&call).await.expect_err("rejected");
		assert!(error.to_string().contains("`view` has no `paths` parameter"), "{error}");
		assert!(error.to_string().contains("path: \"a.rs|b.rs\""), "{error}");
		let image = crate::mcp::fs::execute_view_image(&call)
			.await
			.expect_err("image path rejected");
		assert!(image.to_string().contains("`paths`"), "{image}");
	}
}

/// `symbol` serves the output schema of the type it serializes: the one rmcp builds for
/// outputs (serialized form, no top-level title), with every field documented.
#[tokio::test(flavor = "multi_thread")]
async fn symbol_declares_the_output_schema_of_its_result_type() {
	let (client, _server_task, _unsolicited) = connect_legacy().await;
	let tools = client.list_tools(None).await.expect("list tools");
	let symbol = tools
		.tools
		.iter()
		.find(|tool| tool.name == "symbol")
		.expect("symbol tool");
	let declared = symbol
		.output_schema
		.as_deref()
		.expect("symbol declares an outputSchema");
	let generated = rmcp::handler::server::tool::schema_for_output::<super::fs::symbols::SymbolResult>();
	assert_eq!(declared, generated.as_ref());
	assert_eq!(declared["type"], "object");
	assert_eq!(declared["required"], json!(["hits", "more"]));
	assert_eq!(declared["$defs"]["SymbolLocation"]["required"], json!(["path"]));
	for (field, schema) in [
		("hits", &declared["properties"]["hits"]),
		("more", &declared["properties"]["more"]),
		("path", &declared["$defs"]["SymbolLocation"]["properties"]["path"]),
		("line", &declared["$defs"]["SymbolLocation"]["properties"]["line"]),
		("name", &declared["$defs"]["SymbolLocation"]["properties"]["name"]),
	] {
		assert!(
			schema["description"].is_string(),
			"{field} has no description: {schema}"
		);
	}
	for tool in tools.tools.iter().filter(|tool| tool.name != "symbol") {
		assert!(tool.output_schema.is_none(), "{} declares an outputSchema", tool.name);
	}
}

/// A successful `symbol` call carries `structuredContent` next to the unchanged text; a failed
/// one carries none.
#[tokio::test]
async fn symbol_returns_structured_content_next_to_the_text() {
	use rmcp::handler::server::wrapper::Parameters;

	let root = tempfile::tempdir().expect("server root");
	std::fs::write(root.path().join("store.rs"), "fn flush() {\n}\n").expect("seed file");
	let server = OctofsServer::with_root(root.path().to_path_buf());
	let (transport, _client) = tokio::io::duplex(4096);
	let service = rmcp::service::serve_directly(server.clone(), transport, None);
	let peer = service.peer();
	let symbol = |params: serde_json::Value| {
		let params: super::SymbolParams = serde_json::from_value(params).expect("symbol params");
		server.symbol(shell_context(peer, None), Parameters(params))
	};

	let CallToolResponse::Complete(result) = symbol(json!({ "name": "flush", "path": "store.rs" }))
		.await
		.expect("symbol call")
	else {
		panic!("symbol answers with a complete result");
	};
	assert_ne!(result.is_error, Some(true));
	let ContentBlock::Text(text) = &result.content[0] else {
		panic!("symbol text comes first: {:?}", result.content);
	};
	assert!(text.text.contains("fn flush() {"), "{}", text.text);
	let structured: super::fs::symbols::SymbolResult =
		serde_json::from_value(result.structured_content.expect("structuredContent")).expect("typed result");
	assert_eq!(
		structured,
		super::fs::symbols::SymbolResult {
			hits: vec![super::fs::symbols::SymbolLocation {
				path: "store.rs".to_string(),
				line: Some(1),
				name: None,
			}],
			more: 0,
		}
	);

	let error = symbol(json!({ "name": "flush", "path": "missing.rs" }))
		.await
		.expect_err("a missing path is an error result");
	assert!(error.contains("Path not found"), "{error}");
}
