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

//! MCP server handlers, session state, and tool parameter schemas.

use std::collections::HashMap;
use std::sync::Arc;

use rmcp::{
	handler::server::{wrapper::Parameters, ServerHandler},
	model::{
		CacheScope, CallToolResponse, CallToolResult, CancelTaskParams, ContentBlock, CreateTaskResult,
		CustomNotification, DetailedTask, ExperimentalCapabilities, GetTaskParams, GetTaskResult, Implementation,
		JsonObject, ListResourcesResult, ListToolsResult, MetaObject, PaginatedRequestParams, ProtocolVersion,
		ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, RequestId, Resource, ResourceContents,
		ServerCapabilities, ServerConfig, ServerNotification, SubscribeRequestParams, SubscriptionFilter, Task,
		TaskPayload, TaskStatus, TextContent, UnsubscribeRequestParams, UpdateTaskParams,
	},
	schemars,
	service::{Peer, RequestContext, SubscriptionContext, SubscriptionSink},
	tool, tool_handler, tool_router, ErrorData, RoleServer,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::fs;
use super::request_ctx;
use super::McpToolCall;

/// Most sessions one connection keeps state for. Octomind multiplexes every
/// session of a long-lived daemon over one connection and MCP has no session-end
/// signal, so the least recently used session is dropped beyond this.
const MAX_TRACKED_SESSIONS: usize = 64;

/// Workdir and delta-view cache of one client session.
#[derive(Debug)]
struct SessionState {
	/// Root that relative paths resolve against.
	workdir: PathBuf,
	/// Present only for clients that report a `context_epoch`: a delta is safe
	/// only when the client says when the model lost what it was served.
	view_cache: Option<Arc<fs::delta::ViewCache>>,
	/// Client context generation the view cache was filled under.
	context_epoch: std::sync::atomic::AtomicU64,
	last_used: std::sync::atomic::AtomicU64,
}

/// Sessions served over this connection, keyed by `experimental.session.session_id`;
/// `None` is a client that sends no session context.
#[derive(Debug, Default)]
struct Sessions {
	states: std::sync::Mutex<HashMap<Option<String>, Arc<SessionState>>>,
	clock: std::sync::atomic::AtomicU64,
}

impl Sessions {
	/// State for `id` anchored at `root`. A session whose anchor moved, or whose
	/// client started or stopped reporting a context epoch, starts over; one
	/// whose context epoch changed keeps its workdir but loses its view cache.
	fn get(&self, id: Option<String>, root: PathBuf, context_epoch: Option<u64>) -> Arc<SessionState> {
		use std::sync::atomic::Ordering;
		let now = self.clock.fetch_add(1, Ordering::Relaxed);
		let mut states = self.states.lock().expect("sessions lock poisoned");
		if let Some(state) = states
			.get(&id)
			.filter(|state| state.workdir == root && state.view_cache.is_some() == context_epoch.is_some())
		{
			state.last_used.store(now, Ordering::Relaxed);
			if let (Some(cache), Some(epoch)) = (&state.view_cache, context_epoch) {
				if state.context_epoch.swap(epoch, Ordering::Relaxed) != epoch {
					cache.clear();
				}
			}
			return state.clone();
		}
		if !states.contains_key(&id) && states.len() >= MAX_TRACKED_SESSIONS {
			let oldest = states
				.iter()
				.min_by_key(|(_, state)| state.last_used.load(Ordering::Relaxed))
				.map(|(key, _)| key.clone());
			if let Some(oldest) = oldest {
				states.remove(&oldest);
			}
		}
		let state = Arc::new(SessionState {
			workdir: root,
			view_cache: context_epoch.map(|_| Arc::new(fs::delta::ViewCache::default())),
			context_epoch: std::sync::atomic::AtomicU64::new(context_epoch.unwrap_or_default()),
			last_used: std::sync::atomic::AtomicU64::new(now),
		});
		states.insert(id, state.clone());
		state
	}
}

/// Active `subscriptions/listen` streams opened by this session's client.
///
/// Sinks are registered when a client listens and removed when the stream
/// ends (client cancellation, transport close, or graceful teardown).
/// Background-job completion is delivered through matching sinks — the
/// 2026-07-28 contract path — and falls back to an unsolicited push for
/// clients that never opened a stream (see the `shell` tool's notifier).
#[derive(Debug, Default)]
struct SubscriptionRegistry {
	/// The guard is never held across an `.await`: sinks are cloned out first.
	sinks: std::sync::Mutex<Vec<SubscriptionSink>>,
}

impl SubscriptionRegistry {
	fn register(&self, sink: SubscriptionSink) {
		if let Ok(mut sinks) = self.sinks.lock() {
			sinks.push(sink);
		}
	}

	fn unregister(&self, id: &RequestId) {
		if let Ok(mut sinks) = self.sinks.lock() {
			sinks.retain(|sink| sink.id() != id);
		}
	}

	/// Sinks whose accepted filter covers `uri`, cloned out so no lock is held
	/// while sending.
	fn sinks_for(&self, uri: &str) -> Vec<SubscriptionSink> {
		self.sinks
			.lock()
			.map(|sinks| {
				sinks
					.iter()
					.filter(|sink| {
						sink.accepted()
							.resource_subscriptions
							.as_ref()
							.is_some_and(|uris| uris.iter().any(|u| u == uri))
					})
					.cloned()
					.collect()
			})
			.unwrap_or_default()
	}
}

fn background_job_finished(uri: &str) -> bool {
	fs::background::job_id_from_uri(uri)
		.and_then(fs::background::status)
		.is_some_and(|status| matches!(status, fs::background::JobStatus::Exited(_)))
}

/// Deliver a completion to every matching live subscription. Failed sinks are
/// removed immediately so they cannot suppress the legacy peer fallback.
async fn notify_subscriptions(subscriptions: &SubscriptionRegistry, uri: &str) -> bool {
	let mut delivered = false;
	for sink in subscriptions.sinks_for(uri) {
		let id = sink.id().clone();
		match sink.notify_resource_updated(uri).await {
			Ok(()) => delivered = true,
			Err(error) => {
				debug!("subscription delivery for {uri} failed: {error}");
				subscriptions.unregister(&id);
			}
		}
	}
	delivered
}

async fn notify_peer_resource_updated(peer: &Peer<RoleServer>, uri: &str) {
	if let Err(error) = peer
		.notify_resource_updated(rmcp::model::ResourceUpdatedNotificationParam::new(uri))
		.await
	{
		warn!(
			"background job notification for {uri} could not be delivered: {error}; \
			 completion remains available through the job resource"
		);
	}
}

/// Claude Code ignores `resources/updated` for the model (it only evicts its read
/// cache), so a job's exit would never wake the session. Its one server-to-model
/// push is a channel: a server declaring the `claude/channel` experimental
/// capability sends `notifications/claude/channel`, and Claude Code injects the
/// content as `<channel source="octofs" job="…">` into the session, starting a turn.
/// It accepts channels only from servers the user enabled (`--channels`, or
/// `--dangerously-load-development-channels server:<name>` for a local server), in
/// interactive sessions, on pre-2026-07-28 connections; other clients ignore it.
const CLAUDE_CHANNEL_CAPABILITY: &str = "claude/channel";
const CLAUDE_CHANNEL_NOTIFICATION: &str = "notifications/claude/channel";

/// Push a finished job to Claude Code as a channel message carrying what
/// `resources/read` returns for it: the exit code and the finished foreground result.
async fn notify_claude_channel(peer: &Peer<RoleServer>, uri: &str) {
	let Some(id) = fs::background::job_id_from_uri(uri) else {
		return;
	};
	let Some(body) = fs::background::resource_text(id) else {
		return;
	};
	let params = serde_json::json!({ "content": body, "meta": { "job": id } });
	let notification = CustomNotification::new(CLAUDE_CHANNEL_NOTIFICATION, Some(params));
	if let Err(error) = peer
		.send_notification(ServerNotification::CustomNotification(notification))
		.await
	{
		warn!("background job channel message for {uri} could not be delivered: {error}");
	}
}

/// Before 2026-07-28 a server may push notifications nobody subscribed to; the
/// 2026-07-28 revision routes every notification through a listen stream, and
/// Claude Code drops channels on such a connection.
fn allows_unsolicited_notifications(context: &RequestContext<RoleServer>) -> bool {
	!context
		.protocol_version()
		.is_some_and(|version| version >= ProtocolVersion::V_2026_07_28)
}

/// SEP-2663 tasks: a client that declared `io.modelcontextprotocol/tasks` gets a
/// promoted shell job as a task whose id is the job id. The client polls
/// `tasks/get` itself and hands the finished result to its model like any tool
/// result, so no completion push is needed — the one path that reaches the model
/// of a 2026-07-28 Claude Code session, which drops every unsolicited message.
/// The extension belongs to the 2026-07-28 revision, so older connections never
/// get a task.
fn client_supports_tasks(context: &RequestContext<RoleServer>) -> bool {
	!allows_unsolicited_notifications(context)
		&& context
			.client_capabilities()
			.is_some_and(|capabilities| capabilities.supports_tasks())
}

/// Jobs run for seconds to hours; a couple of seconds keeps the result prompt
/// without flooding the connection.
const TASK_POLL_INTERVAL_MS: u64 = 2_000;

fn rfc3339(unix: u64) -> String {
	let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix);
	chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The resource-link name and task status message for a job: the command, so a
/// client can describe it ("make reldebug … still running") without re-deriving it.
fn job_label(command: &str) -> String {
	let label: String = command.trim().chars().take(80).collect();
	if label.is_empty() {
		"background shell job".to_string()
	} else {
		format!("shell: {label}")
	}
}

/// Base task fields for a job. Unlimited TTL: jobs stay readable until shutdown.
/// A running job's state is unchanged since creation; its progress rides in the
/// status message.
fn job_task(id: &str, view: &fs::background::JobView, progress: bool) -> Task {
	let updated = view.finished_unix.unwrap_or(view.started_unix);
	Task::new(id, TaskStatus::Working, rfc3339(view.started_unix), rfc3339(updated))
		.with_status_message(job_status_message(view, progress))
		.with_poll_interval_ms(TASK_POLL_INTERVAL_MS)
}

/// What a client shows for a job. While it runs: its PID and the command that
/// kills it — the stop the foreground reply always offered, usable from any
/// shell, alongside `tasks/cancel` — and, with `progress`, the latest output
/// line, so a stuck job is visible without reading its log. No elapsed time:
/// the task's `createdAt` already carries it, and a ticking counter makes every
/// poll of an idle job look like new state to clients that compare statuses.
fn job_status_message(view: &fs::background::JobView, progress: bool) -> String {
	let label = job_label(&view.command);
	if view.status != fs::background::JobStatus::Running {
		return label;
	}
	let stop = if cfg!(target_os = "windows") {
		format!("taskkill /PID {} /T /F", view.pid)
	} else {
		format!("kill -- -{}", view.pid)
	};
	let mut message = format!("{label} · PID {} (stop: {stop})", view.pid);
	if progress {
		if let Some(line) = view.output.lines().rev().map(str::trim).find(|line| !line.is_empty()) {
			let line: String = line.chars().take(120).collect();
			message.push_str(&format!(" · {line}"));
		}
	}
	message
}

/// The result a foreground `shell` call returns for the same exit: the output on
/// success, an error result led by the exit code otherwise. `edit_tail` (the result
/// of the edit whose `check` the command is) follows the output.
fn job_result(code: i32, output: &str, edit_tail: &str, hints: &[String]) -> JsonObject {
	let result = if code == 0 {
		CallToolResult::success(with_hints(
			vec![ContentBlock::text(format!("{output}{edit_tail}"))],
			hints,
		))
	} else {
		CallToolResult::error(with_hints(
			vec![ContentBlock::text(format!(
				"Command failed with exit code {code}\n\n{output}{edit_tail}"
			))],
			hints,
		))
	};
	match serde_json::to_value(result) {
		Ok(serde_json::Value::Object(map)) => map,
		_ => JsonObject::new(),
	}
}

fn unknown_task(id: &str) -> ErrorData {
	ErrorData::invalid_params(format!("unknown task: {id}"), None)
}

/// How often a running foreground `shell` command reports liveness. Well below
/// any sane client idle timeout so a single missed beat cannot cancel the call.
const SHELL_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// Edit output and hints retained for the eventual result of a promoted task.
type TaskHints = HashMap<String, (String, Vec<String>)>;

/// MCP server with per-session working directory isolation.
#[derive(Debug, Clone)]
pub struct OctofsServer {
	/// Root for sessions that send no usable `experimental.session.workdir`.
	root: PathBuf,
	/// Workdir and view cache per client session on this connection.
	sessions: Arc<Sessions>,
	/// Listen streams opened by this client, for contract-clean delivery of
	/// background-job completion notifications.
	subscriptions: Arc<SubscriptionRegistry>,
	/// What a shell call that became a task adds to the task's result, keyed by job id:
	/// the result of the edit whose `check` it runs, and the hints raised when it started.
	/// The task's result is built after that request ended, so they are kept for it.
	task_hints: Arc<std::sync::Mutex<TaskHints>>,
}

impl OctofsServer {
	/// Create a new server instance with the given session root directory.
	pub fn new() -> Self {
		Self::with_root(super::get_session_root_directory())
	}

	/// Create a server instance rooted at an explicit directory. HTTP sessions
	/// each build their own instance this way; tests use it to isolate the
	/// per-cwd background-job guard from sibling tests.
	pub fn with_root(root: PathBuf) -> Self {
		Self {
			root,
			sessions: Arc::new(Sessions::default()),
			subscriptions: Arc::new(SubscriptionRegistry::default()),
			task_hints: Arc::default(),
		}
	}

	/// The calling session's state, from the octomind session context in the
	/// client capabilities (`experimental.session`: `session_id`, `workdir`,
	/// `context_epoch`).
	///
	/// `context_epoch` is the client's context generation: it changes whenever
	/// the client compacts or rewrites content the model already received, so
	/// whole-file views served before it may no longer be in the model's context
	/// and must not be answered with a delta. A client that sends no epoch gives
	/// no such guarantee and is always served whole files.
	///
	/// Resolved on every request: modern clients (2026-07-28) carry capabilities
	/// in each request's `_meta`, and one connection can serve many sessions;
	/// legacy clients set them once in the `initialize` handshake —
	/// `RequestContext::client_capabilities()` resolves both.
	fn session(&self, context: &RequestContext<RoleServer>) -> Arc<SessionState> {
		let Some(session) = client_session(context) else {
			return self.sessions.get(None, self.root.clone(), None);
		};
		let id = session.get("session_id").and_then(|v| v.as_str()).map(str::to_string);
		let root = match session.get("workdir").and_then(|v| v.as_str()) {
			Some(workdir) if Path::new(workdir).is_absolute() && Path::new(workdir).is_dir() => PathBuf::from(workdir),
			workdir => {
				debug!("Session workdir {workdir:?} is not an absolute directory path, using the server root");
				self.root.clone()
			}
		};
		let context_epoch = session.get("context_epoch").and_then(|v| v.as_u64());
		self.sessions.get(id, root, context_epoch)
	}

	/// Whether the client lets this session use `shell`: `experimental.session.shell`
	/// is `false` when the client filters `shell` out of the session's tools. `check`
	/// runs a shell command, so without this an edit tool would bypass that filter.
	/// Only an explicit `false` denies; clients that send no session context or no
	/// `shell` field keep the full tool set.
	///
	/// Resolved on every request, never cached in the session state: the client's
	/// grant can change between requests.
	fn shell_granted(context: &RequestContext<RoleServer>) -> bool {
		client_session(context).and_then(|session| session.get("shell").and_then(|v| v.as_bool())) != Some(false)
	}

	/// Whether a script the model wrote makes this call: `experimental.session.script`
	/// is `true` for the calls a client makes on a script's behalf. The result goes to
	/// the script, and the model sees only what the script prints. So `view` neither
	/// records the file as seen by the model nor answers with a delta. Nothing else
	/// differs: `shell` checks a script's command like any other.
	fn for_script(context: &RequestContext<RoleServer>) -> bool {
		client_session(context).and_then(|session| session.get("script").and_then(|v| v.as_bool())) == Some(true)
	}

	/// Run `params.command` exactly as the `shell` tool runs it. `preface` (the result of
	/// an edit whose `check` this command is) leads the command's output; when the command
	/// becomes a task, it follows the output in the task's result instead. `preface_hints`,
	/// that edit's hints, go out with the command's own.
	async fn run_shell(
		&self,
		context: RequestContext<RoleServer>,
		params: ShellParams,
		preface: String,
		preface_hints: Vec<String>,
	) -> Result<CallToolResponse, String> {
		let session = self.session(&context);
		let workdir = session.workdir.clone();
		let call = McpToolCall {
			tool_name: "shell".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir,
		};
		let edit_tail = if preface.is_empty() {
			String::new()
		} else {
			format!("\n\n{preface}")
		};
		let lead = move |text: String| {
			if preface.is_empty() {
				text
			} else {
				format!("{preface}\n\n{text}")
			}
		};
		// Heartbeat while a command is inside the foreground window, so the MCP
		// idle timeout does not cancel a call that is silent by nature. Anything
		// still running at the boundary is returned as a background resource or a
		// task, so there is no held-open call after promotion.
		let progress_token = context.meta.get_progress_token();
		let peer = context.peer.clone();
		// A background job outlives this call; when it exits, emit
		// `resources/updated` for its resource URI so the client can read the
		// output. Two delivery paths, by what the client set up: 2026-07-28
		// clients that opened a `subscriptions/listen` stream get the
		// notification on it (tagged with their subscription id by the sink);
		// everyone else gets the unsolicited push the pre-2026-07-28 spec
		// allowed. On pre-2026-07-28 connections the exit also goes out as a Claude
		// Code channel message, the only push that reaches its model. A client that
		// takes the job as a task polls for its exit instead, so it gets only the
		// pushes it subscribed to. The peer and registry handles are captured here
		// and hidden behind an opaque callback so the fs layer stays protocol-free.
		let completion_peer = context.peer.clone();
		let subscriptions = self.subscriptions.clone();
		let as_task = client_supports_tasks(&context);
		let push_channel = !as_task && allows_unsolicited_notifications(&context);
		let notifier: fs::shell::BackgroundNotify = Box::new(move |uri| {
			tokio::spawn(async move {
				if !notify_subscriptions(&subscriptions, &uri).await && !as_task {
					notify_peer_resource_updated(&completion_peer, &uri).await;
				}
				if push_channel {
					notify_claude_channel(&completion_peer, &uri).await;
				}
			});
		});
		let name = job_label(&params.command);
		let task_hints = self.task_hints.clone();
		let exec = request_ctx::with_request_context(session.view_cache.clone(), async move {
			let outcome = fs::execute_shell_command(&call, Some(notifier))
				.await
				.map_err(|e| e.to_string())?;
			let mut hints = preface_hints;
			hints.extend(request_ctx::drain_hints());
			let Some(uri) = outcome.resource_uri else {
				let content = with_hints(vec![ContentBlock::text(lead(outcome.text))], &hints);
				return Ok(CallToolResult::success(content).into());
			};
			if as_task {
				if let Some(id) = fs::background::job_id_from_uri(&uri) {
					if let Some(view) = fs::background::read(id) {
						if !hints.is_empty() || !edit_tail.is_empty() {
							if let Ok(mut task_hints) = task_hints.lock() {
								task_hints.insert(id.to_string(), (edit_tail, hints));
							}
						}
						return Ok(CreateTaskResult::new(job_task(id, &view, false)).into());
					}
				}
			}
			// A ResourceLink is the protocol-native "watch this" signal: the
			// client follows it generically, with no octofs-specific
			// knowledge, so shell can be served by any MCP server.
			let content = with_hints(
				vec![
					ContentBlock::text(lead(outcome.text)),
					ContentBlock::resource_link(Resource::new(uri, name)),
				],
				&hints,
			);
			Ok::<CallToolResponse, String>(CallToolResult::success(content).into())
		});
		tokio::pin!(exec);
		let mut beats = 0.0_f64;
		loop {
			tokio::select! {
				biased;
				done = &mut exec => return done,
				_ = tokio::time::sleep(SHELL_HEARTBEAT_INTERVAL) => {
					let Some(token) = progress_token.clone() else { continue };
					beats += 1.0;
					let _ = peer
						.notify_progress(
							rmcp::model::ProgressNotificationParam::new(token, beats)
								.with_message("command still running"),
						)
						.await;
				}
			}
		}
	}

	/// An edit tool's response: its result alone, or with `check` the result followed by
	/// that command run through [`Self::run_shell`]. The edit is already written, so a
	/// check that fails or is refused still returns the edit result, followed by the
	/// failure (`shell` reports a non-zero exit as an error).
	async fn edit_response(
		&self,
		context: RequestContext<RoleServer>,
		result: String,
		hints: Vec<String>,
		check: Option<String>,
	) -> Result<CallToolResponse, String> {
		let Some(command) = check else {
			return Ok(CallToolResult::success(with_hints(vec![ContentBlock::text(result)], &hints)).into());
		};
		let edited = format!("{result}\n\nCheck: ");
		match self
			.run_shell(context, ShellParams { command }, result, hints.clone())
			.await
		{
			Ok(response) => Ok(response),
			Err(error) => {
				Ok(CallToolResult::success(with_hints(vec![ContentBlock::text(edited + &error)], &hints)).into())
			}
		}
	}
}

impl Default for OctofsServer {
	fn default() -> Self {
		Self::new()
	}
}

/// The octomind session context a client sends in its capabilities
/// (`experimental.session`), per request or once in a legacy handshake.
fn client_session(context: &RequestContext<RoleServer>) -> Option<JsonObject> {
	context
		.client_capabilities()
		.and_then(|capabilities| capabilities.experimental)
		.and_then(|mut experimental| experimental.remove("session"))
}

use std::path::{Path, PathBuf};

/// The `check` sentence of the edit tools lives here, not in their `#[tool]`
/// descriptions: list_tools appends it only for sessions that may use `shell`.
const EDIT_CHECK_DESCRIPTION: &str = "Optional `check` (most edits omit it; on a related set, only the last edit): a shell command (such as the test that covers the change) run after the edit is written, exactly as `shell` runs it; its output follows the edit result. It does not run when the edit fails; a failing or refused check leaves the edit in place, so fix the cause instead of redoing the edit.";
const CHECK_NEEDS_SHELL: &str =
	"`check` needs the `shell` tool, which this session does not grant; remove `check` and run the edit alone";

/// JSON Schema `contentMediaType` of every parameter octofs runs as a shell command
/// (`shell`'s `command`, an edit tool's `check`). The schema is the only place a client
/// can learn that a call executes a command, whatever the parameter is named.
pub(crate) const SHELL_COMMAND_MEDIA_TYPE: &str = "application/x-sh";

/// Drop the `check` parameter from an edit tool's input schema.
fn remove_check_property(schema: &mut JsonObject) {
	if let Some(properties) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
		properties.remove("check");
	}
	if let Some(required) = schema.get_mut("required").and_then(|r| r.as_array_mut()) {
		required.retain(|name| name.as_str() != Some("check"));
	}
}

#[tool_router]
impl OctofsServer {
	#[tool(
		title = "View",
		annotations(
			read_only_hint = true,
			destructive_hint = false,
			idempotent_hint = true,
			open_world_hint = false
		),
		description = "Read files, list directories, search content. Use pattern for filenames; `flags: i` needs content, \
			`ast: true` needs a code pattern in content, and `flags: s` alone outlines code. Lines render as `N:hh content`: the line id \
			`N:hh`, one space, then the line as stored, indentation included. Copy `N:hh` verbatim — it \
			is the line id `batch_edit` takes; content sent to edit tools is raw text without `N:hh` \
			prefixes; `.spill` files (saved tool output) are shown as stored. Listings are \
			gitignore-aware, one `path\tNL\t~Nt` (lines, ~tokens) per file. `flags` selects \
			grep/ls-style output (counts, paths only, matched text, sizes) or, with `s`, a structural \
			outline: the signature/declaration lines of a file, or of every supported file under a \
			directory, with bodies elided — far fewer tokens than full content. Content-search groups \
			carry their enclosing symbol; to navigate by symbol name use the `symbol` tool. An image \
			file (png, jpg, gif, webp by extension) comes back as the image itself when it is the only \
			path of the call; `start`/`end` and `content` do not apply to it. Re-viewing a whole file \
			may return only the hunks changed since your last view (or an unchanged marker); `full: \
			true` requests complete content. One call reads several spans (`ranges`) or several paths \
			(`path: \"a.rs|b.rs\"`); several files come back as one `path:` section each."
	)]
	async fn view(
		&self,
		context: RequestContext<RoleServer>,
		Parameters(params): Parameters<ViewParams>,
	) -> Result<CallToolResponse, String> {
		let session = self.session(&context);
		let workdir = session.workdir.clone();
		let call = McpToolCall {
			tool_name: "view".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir,
		};
		let view_cache = if Self::for_script(&context) {
			None
		} else {
			session.view_cache.clone()
		};
		request_ctx::with_request_context(view_cache, async move {
			if let Some(image) = fs::execute_view_image(&call).await.map_err(|e| e.to_string())? {
				let content = vec![ContentBlock::image(image.base64, image.mime)];
				return Ok(CallToolResult::success(with_hints(content, &request_ctx::drain_hints())).into());
			}
			let result = fs::execute_view(&call).await.map_err(|e| e.to_string())?;
			let content = with_hints(vec![ContentBlock::text(result)], &request_ctx::drain_hints());
			Ok::<CallToolResponse, String>(CallToolResult::success(content).into())
		})
		.await
	}

	#[tool(
		title = "Symbol",
		output_schema = rmcp::handler::server::tool::schema_for_output::<fs::symbols::SymbolResult>(),
		annotations(
			read_only_hint = true,
			destructive_hint = false,
			idempotent_hint = true,
			open_world_hint = false
		),
		description = "Answer code-structure questions across the repo for one name or a list in one call: where it is \
			defined, its callers and callees, every reference, what implements or extends it, what a file imports. Prefer \
			it to text search for these. Look up a symbol by `name` (not `pattern`, which filters filenames). \
			Imports take `path` instead; a path query takes `name` and `to`. `relation` picks what comes back. \
			`definition` (default) returns the symbol's source and `references` matches by spelling (including unrelated bindings) \
			in a file or under a directory, as `N:hh content` lines whose ids feed `batch_edit`. The \
			graph relations list one hop per line as `path:line  kind  Owner::name`, grouped by `depth \
			N:`: `callers` and `callees` follow calls, `supertypes` and `subtypes` follow \
			extends/implements, `imports` and `imported_by` follow the imports of the file in `path` (no \
			`name`), the relation `path` finds the shortest chain from `name` to `to` over calls, \
			extends and implements (not imports): it searches from both ends, one level at a time, and \
			says \"No path\" only when the search finished. Graph relations are local only, cover the \
			whole session workdir, and are resolved by name and imports, not types, so same-name symbols \
			can be confused and dynamic calls missed; `(guess)` marks a hop matched by name alone \
			(repository-wide, ambiguous or unknown receiver). A name imported through a file that \
			re-exports it (`index.ts`, `__init__.py`; also under another name) is followed up to three \
			files deep. Every relation parses only the files that mention the names it follows, at most \
			600 per query and for at most 800 ms, and files over 1 MB are left out and named in a \
			closing line. For a very common name, or a chain that needs more files, the result is \
			partial and a closing line says so; repeat the same query to examine the rest (parsed files \
			are kept), or narrow it with `path` or `Owner::name` (a name spelled in over 3000 files is \
			not traced without one). A list shows at most 100 results, most certain first, and a closing \
			line counts the rest. For plain text use `view` with `content`."
	)]
	async fn symbol(
		&self,
		context: RequestContext<RoleServer>,
		Parameters(params): Parameters<SymbolParams>,
	) -> Result<CallToolResponse, String> {
		let session = self.session(&context);
		let workdir = session.workdir.clone();
		let call = McpToolCall {
			tool_name: "symbol".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir,
		};
		request_ctx::with_request_context(session.view_cache.clone(), async move {
			let answer = fs::execute_symbol(&call).await.map_err(|e| e.to_string())?;
			let content = with_hints(vec![ContentBlock::text(answer.text)], &request_ctx::drain_hints());
			let mut result = CallToolResult::success(content);
			result.structured_content = Some(serde_json::to_value(&answer.result).map_err(|e| e.to_string())?);
			Ok::<CallToolResponse, String>(result.into())
		})
		.await
	}

	#[tool(
		title = "Text Edit",
		annotations(
			read_only_hint = false,
			destructive_hint = true,
			idempotent_hint = false,
			open_world_hint = false
		),
		description = "str_replace: edits example: {\"command\":\"str_replace\",\"edits\":[{\"path\":\"a.txt\",\"old_str\":\"one\",\"new_str\":\"two\"}]}. \
			Replacements [{path?, old_str, new_str, replace_all?}] apply in order, atomically \
			across files; each path defaults to the call's path. A single replacement can instead use \
			path, old_str, new_str, and optional replace_all at the call level. Text is raw file text \
			(real newlines, no `N:hh` prefixes); old_str must match exactly once, or set replace_all: \
			true. On multiple matches the error lists their line ids; on none it lists the closest \
			matches, for batch_edit. create: new file — fails if it exists unless overwrite: true; parent directories are \
			made. delete: remove a file (not a directory). undo_edit: revert the last edit to path (10 \
			levels, delete included). Use batch_edit for replacements or insertions addressed by line \
			ids."
	)]
	async fn text_edit(
		&self,
		context: RequestContext<RoleServer>,
		Parameters(mut params): Parameters<TextEditParams>,
	) -> Result<CallToolResponse, String> {
		let check = params.check.take();
		if check.is_some() && !Self::shell_granted(&context) {
			return Err(CHECK_NEEDS_SHELL.to_string());
		}
		let session = self.session(&context);
		let workdir = session.workdir.clone();
		let call = McpToolCall {
			tool_name: "text_edit".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir,
		};
		let (result, hints) = request_ctx::with_request_context(session.view_cache.clone(), async move {
			let result = fs::execute_text_edit(&call).await.map_err(|e| format!("{e:#}"))?;
			Ok::<(String, Vec<String>), String>((result, request_ctx::drain_hints()))
		})
		.await?;
		self.edit_response(context, result, hints, check).await
	}

	#[tool(
		title = "Batch Edit",
		annotations(
			read_only_hint = false,
			destructive_hint = true,
			idempotent_hint = false,
			open_world_hint = false
		),
		description = "Apply insert/replace operations to one file atomically. Targets are line ids (\"12:xx\": the \
			line number and its hash together; a hash alone is rejected) copied exactly from view or \
			edit output. An id you copied earlier still works after your other edits to the file while \
			its line is unchanged: do not change its number or view the file again. A rejected id \
			returns the current content with fresh ids; use those. All targets refer to the file before \
			this call and must not overlap; do not adjust ids for earlier operations in this call. Group \
			edits to the same file in one call. The result diff carries fresh ids for the lines it \
			shows; removed lines and the middle of a long added block show as an id range. A trailing \
			`shift:` line says how far the lines after each edit moved. Content is the new lines only, \
			without the unchanged lines around the range. To copy lines instead of retyping them, give \
			an operation `copy_from` in place of `content`; a move adds a replace of the old range with \
			\"\" (a range of another file is removed by a separate call on that file). A file that does \
			not exist yet takes only `copy_from` inserts at 0 or -1, which create it."
	)]
	async fn batch_edit(
		&self,
		context: RequestContext<RoleServer>,
		Parameters(mut params): Parameters<BatchEditParams>,
	) -> Result<CallToolResponse, String> {
		let check = params.check.take();
		if check.is_some() && !Self::shell_granted(&context) {
			return Err(CHECK_NEEDS_SHELL.to_string());
		}
		let session = self.session(&context);
		let workdir = session.workdir.clone();
		let call = McpToolCall {
			tool_name: "batch_edit".to_string(),
			parameters: serde_json::to_value(&params).unwrap_or_default(),
			tool_id: String::new(),
			workdir,
		};
		let (result, hints) = request_ctx::with_request_context(session.view_cache.clone(), async move {
			let result = fs::execute_batch_edit(&call).await.map_err(|e| e.to_string())?;
			Ok::<(String, Vec<String>), String>((result, request_ctx::drain_hints()))
		})
		.await?;
		self.edit_response(context, result, hints, check).await
	}

	#[tool(
		title = "Shell",
		annotations(
			read_only_hint = false,
			destructive_hint = true,
			idempotent_hint = false,
			open_world_hint = true
		),
		description = "Run a shell command: builds, tests, git, project CLIs, reading, searching and editing files. \
			A numbered file line in the output (`grep -n`, `rg -n`, `nl -ba`, `cat -n`, `awk '{print \
			NR\": \"$0}'`) comes back as `N:hh content`, the line id `batch_edit` takes; a line printed \
			without its number has none. Bare `sleep` and the monitoring programs `watch`/`top`/`htop` \
			at the start of a command, alone, after `cd dir &&` or `;`, as a pipeline head, or inside \
			`ssh host '…'` — are rejected and nothing in the call runs. Runs on the local machine in the \
			session's workdir; `cd <other> && …` changes directory for that call only. A remote (ssh://) \
			workdir disables shell. Output is terminal-clean (ANSI and progress redraws stripped, \
			repeated lines collapsed with a count; pipe through `od -c` or `xxd` for exact bytes); a \
			non-zero exit returns as an error with the output. Large recognized test/build output is \
			digested with its full output path appended. A command still running after ~10s continues as \
			a background job: carry on with other work, its exit code and foreground-style output are \
			delivered when it finishes where the client's task or notification integration supports \
			that. The call then returns a task or a job link, depending on the client; `view` on a job \
			link is a single look at status and output so far (a server's startup log, a long build's \
			progress): it returns at once and is not a way to wait, so calling it in a loop only costs \
			requests. Unrelated commands run concurrently; an identical command in the same directory is \
			rejected while it runs."
	)]
	async fn shell(
		&self,
		context: RequestContext<RoleServer>,
		Parameters(params): Parameters<ShellParams>,
	) -> Result<CallToolResponse, String> {
		self.run_shell(context, params, String::new(), Vec::new()).await
	}
}

/// Collapse `"type": [T, "null"]` to `T` and `anyOf: [X, {"type": "null"}]` to
/// `X` throughout a tool schema, merging the surviving branch into the parent
/// so field-level keys (description) win.
///
/// schemars emits those nullable forms for every `Option<T>` parameter. Serving
/// stacks build their tool-call grammar from `"type"` and some read it as a
/// plain string: given the array form they fall through to the string branch and
/// constrain the model to emit the argument as text — `"3"` instead of `3` —
/// which rmcp then rejects while deserializing parameters. Measured on Alibaba
/// Model Studio's Qwen path and on CoreWeave; the same weights on Parasail,
/// Chutes and DeepInfra are unaffected.
///
/// Lossless: optionality is carried by `required`. Genuine multi-branch unions
/// (the `string | integer` line endpoints) have nothing to collapse to and are
/// left alone — `parse_endpoint` accepts either form anyway.
fn strip_null_variants(value: &mut serde_json::Value) {
	match value {
		serde_json::Value::Object(obj) => {
			for nested in obj.values_mut() {
				strip_null_variants(nested);
			}

			let collapsed_type = obj.get_mut("type").and_then(|t| t.as_array_mut()).and_then(|types| {
				types.retain(|t| t.as_str() != Some("null"));
				(types.len() == 1).then(|| types[0].clone())
			});
			if let Some(single) = collapsed_type {
				obj.insert("type".to_string(), single);
			}

			for key in ["anyOf", "oneOf"] {
				let only = obj.get_mut(key).and_then(|v| v.as_array_mut()).and_then(|variants| {
					variants.retain(|v| v.get("type").and_then(|t| t.as_str()) != Some("null"));
					(variants.len() == 1).then(|| variants[0].clone())
				});
				if let Some(serde_json::Value::Object(only)) = only {
					obj.remove(key);
					for (k, v) in only {
						obj.entry(k).or_insert(v);
					}
				}
			}
		}
		serde_json::Value::Array(items) => {
			for item in items.iter_mut() {
				strip_null_variants(item);
			}
		}
		_ => {}
	}
}

/// schemars emits keys no model acts on: `$schema`, the `format` of every integer
/// (`int64`, `uint` — `minimum` already bounds the unsigned ones) and `default: null`
/// on every optional field. Always-loaded tool definitions ride on every request, so
/// they are dropped. Keyword-aware: under `properties`/`$defs` the keys are names,
/// so a parameter called `format` or `default` survives.
fn strip_generator_noise(schema: &mut serde_json::Map<String, serde_json::Value>) {
	schema.remove("$schema");
	schema.remove("format");
	if schema.get("default").is_some_and(serde_json::Value::is_null) {
		schema.remove("default");
	}
	for (key, value) in schema.iter_mut() {
		match (key.as_str(), value) {
			("properties" | "$defs", serde_json::Value::Object(named)) => {
				for sub in named.values_mut() {
					if let serde_json::Value::Object(sub) = sub {
						strip_generator_noise(sub);
					}
				}
			}
			(_, serde_json::Value::Object(sub)) => strip_generator_noise(sub),
			(_, serde_json::Value::Array(items)) => {
				for item in items {
					if let serde_json::Value::Object(sub) = item {
						strip_generator_noise(sub);
					}
				}
			}
			_ => {}
		}
	}
}

/// 2026-07-28 makes `ttlMs` and `cacheScope` required on list and read results;
/// older protocol versions don't define them. rmcp's generated `list_tools` sets
/// them, so the overrides below must too — a strict 2026-07-28 client (Claude
/// Code's `server/discover` runtime) rejects the result and loads no tools at all.
fn supports_cache_hints(context: &RequestContext<RoleServer>) -> bool {
	context
		.protocol_version()
		.is_some_and(|version| version >= ProtocolVersion::V_2026_07_28)
}

#[tool_handler(router = Self::tool_router())]
impl ServerHandler for OctofsServer {
	fn get_info(&self) -> ServerConfig {
		ServerConfig::new(
			// Resources (read/list) advertise automatically promoted shell jobs
			// as handles. `subscribe` is advertised because resource updates are
			// deliverable both ways: on a `subscriptions/listen` stream (the
			// 2026-07-28 contract path, see `listen` below) and as the
			// unsolicited push legacy clients expect (the `shell` notifier's
			// fallback path). `claude/channel` lets Claude Code sessions that
			// enabled octofs as a channel receive job exits (see
			// `notify_claude_channel`). The tasks extension hands promoted shell
			// jobs to clients that declare it (see `client_supports_tasks`).
			ServerCapabilities::builder()
				.enable_experimental_with(ExperimentalCapabilities::from([(
					CLAUDE_CHANNEL_CAPABILITY.to_string(),
					JsonObject::new(),
				)]))
				.enable_tools()
				.enable_resources()
				.enable_resources_subscribe()
				.enable_tasks()
				.build(),
		)
		// Not `Implementation::from_build_env()`: that is a plain fn in rmcp, so its
		// `env!` reads rmcp's crate name and version, not ours.
		.with_server_info(Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")))
		.with_protocol_version(ProtocolVersion::V_2026_07_28)
		.with_instructions(
			"Tools for file reading, search, editing, copying, shell execution, and code exploration \
				 (outlines, syntax-tree search, and the `symbol` tool for definitions, references, callers, \
				 callees, imports and type hierarchies, computed from the files on disk). File lines render \
				 as `N:hh content`: the line id `N:hh` (the line number and its hash together; a hash alone \
				 names no line), one space, then the line as stored, indentation included. Copy the id \
				 verbatim for line-addressed edits; content sent to edit tools is raw text without `N:hh` \
				 prefixes. Edit results include fresh ids and line shifts for follow-up edits; an earlier id \
				 still works while its line is unchanged: do not change its number. Relative paths resolve \
				 against the session's workdir. Request every independent call in one response instead of one \
				 per turn, and put replacements that do not depend on each other's result into one \
				 `text_edit` call."
				.to_string(),
		)
	}

	async fn list_tools(
		&self,
		_request: Option<PaginatedRequestParams>,
		context: RequestContext<RoleServer>,
	) -> Result<ListToolsResult, ErrorData> {
		let shell_granted = Self::shell_granted(&context);
		let tools = Self::tool_router()
			.list_all()
			.into_iter()
			.map(|mut tool| {
				let mut schema = tool.input_schema.as_ref().clone();
				for value in schema.values_mut() {
					strip_null_variants(value);
				}
				strip_generator_noise(&mut schema);
				if tool.name == "text_edit" || tool.name == "batch_edit" {
					if shell_granted {
						if let Some(description) = tool.description.as_mut() {
							*description = format!("{description} {EDIT_CHECK_DESCRIPTION}").into();
						}
					} else {
						remove_check_property(&mut schema);
					}
				}
				tool.input_schema = Arc::new(schema);
				tool
			})
			.collect();
		let result = ListToolsResult::with_all_items(tools);
		if !supports_cache_hints(&context) {
			return Ok(result);
		}
		// ttl 0 matches rmcp's generated handler. The list depends on the session's
		// `shell` grant, so a cache must never share it between sessions.
		Ok(result.with_ttl_ms(0).with_cache_scope(CacheScope::Private))
	}

	// Background shell jobs are surfaced as resources: each promoted command is
	// `octofs://jobs/<id>`, readable for its status and retained output. On exit the
	// job's wait task emits `resources/updated` for that URI (see the `shell`
	// handler's notifier), so a client learns a build finished without polling.
	async fn list_resources(
		&self,
		_request: Option<PaginatedRequestParams>,
		context: RequestContext<RoleServer>,
	) -> Result<ListResourcesResult, ErrorData> {
		let resources = fs::background::list()
			.into_iter()
			.map(|job| {
				let state = match job.status() {
					fs::background::JobStatus::Running => "running",
					fs::background::JobStatus::Exited(_) => "finished",
				};
				Resource::new(
					fs::background::resource_uri(&job.id),
					format!("background shell job ({state}): {}", job.command),
				)
			})
			.collect();
		let result = ListResourcesResult::with_all_items(resources);
		if !supports_cache_hints(&context) {
			return Ok(result);
		}
		// Jobs come and go and belong to this session: never fresh, never shared.
		Ok(result.with_ttl_ms(0).with_cache_scope(CacheScope::Private))
	}

	async fn read_resource(
		&self,
		request: ReadResourceRequestParams,
		context: RequestContext<RoleServer>,
	) -> Result<ReadResourceResponse, ErrorData> {
		let uri = request.uri;
		let id = fs::background::job_id_from_uri(&uri)
			.ok_or_else(|| ErrorData::resource_not_found(format!("Not a job URI: {uri}"), None))?;
		let body = fs::background::resource_text(id)
			.ok_or_else(|| ErrorData::resource_not_found(format!("No such background job: {uri}"), None))?;
		let result = ReadResourceResult::new(vec![ResourceContents::text(body, uri)]);
		if !supports_cache_hints(&context) {
			return Ok(result.into());
		}
		// A running job's tail changes between reads, and it is this session's job.
		Ok(result.with_ttl_ms(0).with_cache_scope(CacheScope::Private).into())
	}

	// 2026-07-28 change notifications are opt-in: the client opens a
	// `subscriptions/listen` stream filtered to what it wants, and the SDK
	// acknowledges the accepted subset before `listen` runs. Accept whatever
	// the client asked for — the SDK intersects it with the capabilities
	// advertised in `get_info` (resources.subscribe gates URI subscriptions).
	fn accepted_subscription_filter(&self, requested: &SubscriptionFilter) -> Option<SubscriptionFilter> {
		Some(requested.clone())
	}

	// Keep the sink registered for the life of the stream so background-job
	// completion can be delivered on it. `cancelled` resolves on client
	// cancellation, transport close, or graceful teardown — however the
	// stream ends, the sink is removed. A sink whose stream died between
	// registration and delivery self-reports as closed on send.
	async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
		let sink = context.sink().clone();
		let id = sink.id().clone();
		let uris = sink.accepted().resource_subscriptions.clone().unwrap_or_default();
		self.subscriptions.register(sink.clone());

		// Registration happens before this check. If the job exits concurrently,
		// either its completion path sees this sink or this replay sees the exited
		// state (possibly both, which is safe for a change notification).
		for uri in uris.into_iter().filter(|uri| background_job_finished(uri)) {
			if let Err(error) = sink.notify_resource_updated(uri.clone()).await {
				debug!("late subscription replay for {uri} failed: {error}");
				self.subscriptions.unregister(&id);
				notify_peer_resource_updated(&context.request_context().peer, &uri).await;
			}
		}
		context.cancelled().await;
		self.subscriptions.unregister(&id);
		Ok(())
	}

	// Legacy (pre-2026-07-28) clients that see `subscribe` advertised may run
	// the `resources/subscribe` handshake. Normal delivery is the unsolicited
	// push sent on job exit. If that happened before this subscription arrived,
	// replay it now from the retained job state.
	async fn subscribe(
		&self,
		request: SubscribeRequestParams,
		context: RequestContext<RoleServer>,
	) -> Result<(), ErrorData> {
		if background_job_finished(&request.uri) {
			notify_peer_resource_updated(&context.peer, &request.uri).await;
		}
		Ok(())
	}

	async fn unsubscribe(
		&self,
		_request: UnsubscribeRequestParams,
		_context: RequestContext<RoleServer>,
	) -> Result<(), ErrorData> {
		Ok(())
	}

	// SEP-2663: every task is a background shell job, so its state comes straight
	// from the job registry. A running job is `working`; an exited one carries the
	// result a foreground call would have returned, or `cancelled` if a client
	// stopped it.
	async fn get_task(
		&self,
		request: GetTaskParams,
		_context: RequestContext<RoleServer>,
	) -> Result<GetTaskResult, ErrorData> {
		let id = request.task_id;
		let view = fs::background::read(&id).ok_or_else(|| unknown_task(&id))?;
		let payload = match view.status {
			fs::background::JobStatus::Running => TaskPayload::Working,
			fs::background::JobStatus::Exited(_) if view.cancel_requested => TaskPayload::Cancelled,
			fs::background::JobStatus::Exited(code) => {
				let (edit_tail, hints) = self
					.task_hints
					.lock()
					.ok()
					.and_then(|task_hints| task_hints.get(&id).cloned())
					.unwrap_or_default();
				TaskPayload::Completed {
					result: job_result(code, &view.output, &edit_tail, &hints),
				}
			}
		};
		Ok(GetTaskResult::new(DetailedTask::new(
			job_task(&id, &view, true),
			payload,
		)))
	}

	// A shell task never asks for input, so there is nothing to answer; the spec
	// has servers ignore responses to requests that are not outstanding.
	async fn update_task(
		&self,
		request: UpdateTaskParams,
		_context: RequestContext<RoleServer>,
	) -> Result<(), ErrorData> {
		fs::background::status(&request.task_id)
			.map(|_| ())
			.ok_or_else(|| unknown_task(&request.task_id))
	}

	async fn cancel_task(
		&self,
		request: CancelTaskParams,
		_context: RequestContext<RoleServer>,
	) -> Result<(), ErrorData> {
		fs::background::cancel(&request.task_id)
			.await
			.ok_or_else(|| unknown_task(&request.task_id))
	}

	// The default `initialize` (legacy clients) and `discover` (2026-07-28
	// clients) implementations handle version negotiation; the session
	// workdir from client capabilities is applied per-request in
	// `OctofsServer::session`, which covers both eras.
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod server_tests;

/// `_meta` key that marks a text block as hints for the model, not tool output.
const HINT_META_KEY: &str = "io.muvon/hint";

/// `content` followed by `hints` (guidance for the model) in a text block of their own,
/// marked with [`HINT_META_KEY`]. Appended to the output text, they would break output a
/// program parses (`JSON.parse` in a script); a client that hands output to a program keeps
/// the marked block for the model.
fn with_hints(mut content: Vec<ContentBlock>, hints: &[String]) -> Vec<ContentBlock> {
	if !hints.is_empty() {
		let text = hints
			.iter()
			.map(|hint| format!("⚠️ {hint}"))
			.collect::<Vec<_>>()
			.join("\n");
		let meta = MetaObject(JsonObject::from_iter([(HINT_META_KEY.to_string(), true.into())]));
		content.push(ContentBlock::Text(TextContent::new(text).with_meta(meta)));
	}
	content
}
// ── Tool parameter schemas ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[schemars(extend("if" = {"not":{"required":["path"]}}))]
#[schemars(extend("then" = {"required":["ranges"],"properties":{"ranges":{"items":{"required":["path"]}}}}))]
#[schemars(extend("dependentSchemas" = {
	"ast": {
		"if": {"properties":{"ast":{"const":true}}},
		"then": {"required":["content"], "properties":{
			"content":{"pattern":r"\S"}, "regex":{"const":false}, "flags":{"pattern":"^[-ncl]*$"},
			"start":false, "end":false, "ranges":false
		}}
	},
	"flags": {
		"if":{"properties":{"flags":{"pattern":"s"}}},
		"then":{"properties":{"flags":{"pattern":"^[-ns]*$"}, "content":false, "start":false, "end":false, "ranges":false}},
		"else":{
			"if":{"properties":{"flags":{"pattern":"[ciov]"}}},
			"then":{"required":["content"], "properties":{"content":{"pattern":r"\S"}}}
		}
	}
}))]
#[schemars(extend("examples" = [
	{"path":"src","pattern":"*.rs"},
	{"path":"src","content":"error","flags":"i"},
	{"path":"src","ast":true,"content":"$OBJ.unwrap()"},
	{"path":"src","flags":"s"}
]))]
pub struct ViewParams {
	/// File or directory. `a|b` names several paths (max 32): each is viewed with the call's
	/// other parameters, or all are searched with `content`. Remote:
	/// ssh://[user@]host[:port]/path (host may be an ~/.ssh/config alias); `ssh://host` is the
	/// login home, `ssh://host/~/dir` is relative to it. Omit only when every range names its own file.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(extend("pattern" = r"\S"))]
	pub path: Option<String>,
	/// First line (inclusive): line id or integer (negative counts from the end, -1 = last).
	/// Default: line 1.
	#[serde(default)]
	#[schemars(schema_with = "line_endpoint_schema")]
	pub start: Option<serde_json::Value>,
	/// Last line (inclusive), same forms as `start`. Default: end of file; omit both `start` and
	/// `end` for the whole file.
	#[serde(default)]
	#[schemars(schema_with = "line_endpoint_schema")]
	pub end: Option<serde_json::Value>,
	/// Several line spans in one read, e.g. `[{"start": 10, "end": 20}, {"path": "b.rs",
	/// "start": "80:xx", "end": 95}]`. Spans of one file are sorted and overlapping or adjacent
	/// ones merged; gaps show as `[... N lines omitted]`. Not combined with `start`/`end` or
	/// `content`.
	#[serde(default)]
	#[schemars(length(min = 1))]
	pub ranges: Option<Vec<ViewRange>>,
	/// Filename filter, not search text. Ripgrep -g globs: without `/` a name at any depth,
	/// with `/` the relative path; `*`, `**`, `?`, `[abc]`, `{rs,toml}`, leading `!`; `|`
	/// joins ordered globs (later wins), e.g. `**/*.rs|!target/**`. Applied after
	/// gitignore/hidden filtering; one line, max 4096 bytes, 64 globs.
	#[serde(default)]
	pub pattern: Option<String>,
	/// Locate code: searches the whole file/tree (`start`/`end` ignored) for a literal
	/// substring, a Rust regex with `regex: true` (`(?i)` case-insensitive; alternation for
	/// related terms), or an ast-grep pattern with `ast: true`.
	#[serde(default)]
	pub content: Option<String>,
	/// Treat `content` as an ast-grep pattern matched against the syntax tree,
	/// e.g. `fn $NAME($$$ARGS)` or `$OBJ.unwrap()`. Default: false.
	#[serde(default)]
	pub ast: Option<bool>,
	/// Treat `content` as a regex. Default: false.
	#[serde(default)]
	pub regex: Option<bool>,
	/// Directory depth bound. Default: unlimited, except a bare remote listing (no
	/// `pattern`/`content`) stops at the root entries. Searches walk the whole tree unless set.
	#[serde(default)]
	pub max_depth: Option<usize>,
	/// Include dotfiles and dot-directories.
	#[serde(default)]
	pub include_hidden: Option<bool>,
	/// Lines around each `content` match. Default: 0.
	#[serde(default)]
	pub context: Option<usize>,
	/// Letters as in grep and ls. With `content`: `c` count of matching lines per file, `l`
	/// paths of matching files only, `o` matched text only (as `N text`), `v` non-matching
	/// lines, `i` ignore case (letters combine: `vc`, `il`). Without `content`: `l` adds size
	/// in bytes and modification time (UTC) to each listed file, or returns them for `path`
	/// itself when it is a file.
	/// `s` (alone, no `content`/`start`/`end`/`ranges`): the structural outline.
	#[serde(default)]
	#[schemars(extend("pattern" = "^[-cilnosv]*$"))]
	pub flags: Option<String>,
	/// Not a parameter of `view`: kept only so a call that still passes `symbol` reaches
	/// the error naming the `symbol` tool, instead of serde dropping the key and the call
	/// silently reading the path. Left out of the schema.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub symbol: Option<serde_json::Value>,
	/// Not a parameter of `view`: kept only so a call that passes `paths` reaches the error
	/// naming the `|`-joined `path`, instead of serde dropping the key and the call failing
	/// with a bare "Missing `path`". Left out of the schema.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(skip)]
	pub paths: Option<serde_json::Value>,
	/// Return the complete file when re-viewing a whole file, e.g. after losing earlier context.
	/// No effect on ranges or searches; output limits unchanged.
	#[serde(default)]
	pub full: Option<bool>,
}

/// What a `symbol` call returns about the symbol.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SymbolRelation {
	Definition,
	References,
	Callers,
	Callees,
	Imports,
	ImportedBy,
	Supertypes,
	Subtypes,
	Path,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[schemars(extend("if" = {"required":["relation"],"properties":{"relation":{"enum":["imports","imported_by"]}}}))]
#[schemars(extend("then" = {"required":["path"],"properties":{"path":{"pattern":r"\S"},"name":false,"to":false}}))]
#[schemars(extend("else" = {
	"required":["name"], "properties":{"name":{"pattern":r"\S"}},
	"if":{"required":["relation"],"properties":{"relation":{"const":"path"}}},
	"then":{"required":["to"],"properties":{"to":{"pattern":r"\S"}}}, "else":{"properties":{"to":false}}
}))]
pub struct SymbolParams {
	/// Symbol name, or `Owner::name`; a list looks up several in one call, each answer under its
	/// name (not with relation `path`). `*` wildcards (e.g. "handle_*") work with `definition` and
	/// `references` only. Required, except for `imports` and `imported_by`, which take a file.
	#[serde(default)]
	pub name: Option<SymbolNames>,
	/// `definition`/`references`: file or directory to search (default: the workdir; ssh:// works).
	/// Graph relations: narrows which definitions of `name` start the query, or is the file for
	/// `imports`/`imported_by`; must be inside the workdir, which is always the graph's scope.
	#[serde(default)]
	pub path: Option<String>,
	/// What to return. Default: `definition`.
	#[serde(default)]
	pub relation: Option<SymbolRelation>,
	/// Graph relations only: how many hops to follow, 1 to 5. Default: 1 (`path`: 5).
	#[serde(default)]
	pub depth: Option<usize>,
	/// `path` only (and required there): the symbol to reach from `name`.
	#[serde(default)]
	pub to: Option<String>,
	/// Filename glob filter for `definition`/`references` in a directory, not a symbol name.
	#[serde(default)]
	pub pattern: Option<String>,
	/// `definition`/`references` in a directory: directory depth bound. Default: unlimited.
	#[serde(default)]
	pub max_depth: Option<usize>,
	/// `definition`/`references` in a directory: include dotfiles and dot-directories.
	#[serde(default)]
	pub include_hidden: Option<bool>,
	/// `references`: lines around each reference. Default: 0.
	#[serde(default)]
	pub context: Option<usize>,
	/// `definition`/`references`: `c` match count per file, `l` matching file paths only.
	#[serde(default)]
	pub flags: Option<String>,
}

/// The `name` of a `symbol` call: one name, or several looked up in one call.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum SymbolNames {
	One(String),
	Several(Vec<String>),
}

/// One span of a multi-range `view` read.
#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ViewRange {
	/// File of this span. Required without a top-level path; otherwise defaults to the call's path(s).
	#[schemars(extend("pattern" = r"\S"))]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	/// First line (inclusive). Default: line 1.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(schema_with = "line_endpoint_schema")]
	pub start: Option<serde_json::Value>,
	/// Last line (inclusive). Default: end of file.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(schema_with = "line_endpoint_schema")]
	pub end: Option<serde_json::Value>,
}

/// JSON schema for a read position (view `start`/`end`, batch_edit `copy_from` `start`/`end`).
///
/// A line id string "N:hh" copied from view output, or a plain integer line number:
/// only reads take plain numbers. `anyOf` (not `oneOf`) is used because it has strictly
/// wider cross-stack support.
fn line_endpoint_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
	schemars::json_schema!({
		"description": "Line id \"N:hh\" from view/edit output, or an integer line number (negative counts from the end). Edit targets require ids.",
		"anyOf": [
			{ "type": "string" },
			{ "type": "integer", "format": "int64" }
		],
		"examples": ["12:xx", -1]
	})
}

// Canonical id printed by view: one-based line number and two ASCII hash letters.
const EDIT_LINE_ID_PATTERN: &str = "^[1-9][0-9]*:[A-Za-z]{2}$";

/// A replace endpoint always names a verified line, never a file boundary.
fn line_id_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
	schemars::json_schema!({
		"description": "Line id \"N:hh\" from view/edit output.",
		"type": "string",
		"pattern": EDIT_LINE_ID_PATTERN,
		"examples": ["12:xx"]
	})
}

/// JSON schema for an edit position (op `start`): a line id, or the
/// anchors 0 (file start) / -1 (end). Edits reject every other plain number, so the
/// schema does not offer them.
fn edit_anchor_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
	schemars::json_schema!({
		"description": "Line id \"N:hh\" from view/edit output, or 0 (file start) / -1 (end) where an insert position is allowed.",
		"anyOf": [
			{ "type": "string", "pattern": EDIT_LINE_ID_PATTERN },
			{ "type": "integer", "enum": [0, -1] }
		],
		"examples": ["12:xx", -1]
	})
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextReplacement {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	// `old_text` and `new_text` are deprecated: the names before the 2026-12 rename to those
	// of Anthropic's text editor tool. Still accepted so prompts and clients written for them
	// keep working; a serde alias stays out of the schema.
	#[serde(alias = "old_text")]
	pub old_str: String,
	#[serde(alias = "new_text")]
	pub new_str: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replace_all: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextEditCommand {
	Create,
	StrReplace,
	Delete,
	UndoEdit,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct TextEditParams {
	/// Ordered exact replacements; each old_str must match once unless replace_all.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub edits: Option<Vec<TextReplacement>>,
	/// Operation. Default: `str_replace` when `old_str` or `edits` is given, `create` when only
	/// `file_text` is given.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub command: Option<TextEditCommand>,
	/// File path (ssh://user@host:port/path for remote).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub path: Option<String>,
	/// File content for `create`.
	// Deprecated alias `content`: see `TextReplacement`.
	#[serde(default, alias = "content")]
	pub file_text: Option<String>,
	/// `create`: replace the file when it already exists. Default: false.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub overwrite: Option<bool>,
	/// `str_replace`: exact text to find (single edit).
	// Deprecated alias `old_text`: see `TextReplacement`.
	#[serde(default, alias = "old_text")]
	pub old_str: Option<String>,
	/// `str_replace`: replacement text (single edit).
	// Deprecated alias `new_text`: see `TextReplacement`.
	#[serde(default, alias = "new_text")]
	pub new_str: Option<String>,
	/// `str_replace`: replace every occurrence (rename-style). Default: false.
	#[serde(default)]
	pub replace_all: Option<bool>,
	/// Shell command run after a successful edit, exactly as `shell` runs it (see the tool
	/// description).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(extend("contentMediaType" = SHELL_COMMAND_MEDIA_TYPE))]
	pub check: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum BatchEditOperation {
	#[schemars(extend("not" = {"required":["end"]}))]
	Insert {
		/// Insert after this line id, or at 0 (file start) / -1 (end).
		#[schemars(schema_with = "edit_anchor_schema")]
		start: serde_json::Value,
		#[serde(flatten)]
		payload: BatchEditPayload,
	},
	Replace {
		/// First line to replace (inclusive), as a line id from this file.
		#[schemars(schema_with = "line_id_schema")]
		start: serde_json::Value,
		/// Last line to replace (inclusive), as a line id. Default: start.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		#[schemars(schema_with = "line_id_schema")]
		end: Option<serde_json::Value>,
		#[serde(flatten)]
		payload: BatchEditPayload,
	},
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct BatchEditPayload {
	/// Raw text to insert or replace with, no `N:hh` prefixes. Omit it when `copy_from` is set.
	#[serde(
		default,
		deserialize_with = "string_or_lines",
		skip_serializing_if = "Option::is_none"
	)]
	pub content: Option<String>,
	/// Lines to copy in place of typing `content`: a range of any file, this one as it was
	/// before the call.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub copy_from: Option<CopySource>,
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CopySource {
	/// File to copy from (ssh://user@host:port/path for remote).
	pub path: String,
	/// First line to copy (inclusive): line id or integer.
	#[schemars(schema_with = "line_endpoint_schema")]
	pub start: serde_json::Value,
	/// Last line to copy (inclusive): line id or integer. Default: `start`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(schema_with = "line_endpoint_schema")]
	pub end: Option<serde_json::Value>,
}

/// Accept content as a string or as a list of lines. A list names exactly one
/// block of text, so joining it beats rejecting the call and being re-sent the
/// same edit as a string.
fn string_or_lines<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
	D: serde::Deserializer<'de>,
{
	match serde_json::Value::deserialize(deserializer)? {
		serde_json::Value::Null => Ok(None),
		serde_json::Value::String(s) => Ok(Some(s)),
		serde_json::Value::Array(items) => items
			.iter()
			.map(|item| match item {
				serde_json::Value::String(s) => Ok(s.as_str()),
				other => Err(serde::de::Error::custom(format!(
					"content list must hold strings, found {other}"
				))),
			})
			.collect::<Result<Vec<_>, _>>()
			.map(|lines| Some(lines.join("\n"))),
		other => Err(serde::de::Error::custom(format!(
			"content must be a string or a list of lines, found {other}"
		))),
	}
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct BatchEditParams {
	/// File to edit (ssh://user@host:port/path for remote).
	pub path: String,
	/// Operations on this one file (max 50).
	#[schemars(length(min = 1, max = 50))]
	pub operations: Vec<BatchEditOperation>,
	/// Shell command run after a successful edit, exactly as `shell` runs it (see the tool
	/// description).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(extend("contentMediaType" = SHELL_COMMAND_MEDIA_TYPE))]
	pub check: Option<String>,
}

/// The tool edits one file, so callers sometimes carry `path` on each operation
/// instead of at the top level. When every operation names the same file that is
/// the file to edit, so it is hoisted rather than refused; disagreeing paths stay
/// an error because no single target is named.
impl<'de> Deserialize<'de> for BatchEditParams {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		#[derive(Deserialize)]
		struct Raw {
			#[serde(default)]
			path: Option<String>,
			operations: Vec<serde_json::Value>,
			#[serde(default)]
			check: Option<String>,
		}

		let mut raw = Raw::deserialize(deserializer)?;
		let mut target = raw.path;
		for op in &mut raw.operations {
			let Some(value) = op.as_object_mut().and_then(|obj| obj.remove("path")) else {
				continue;
			};
			let serde_json::Value::String(path) = value else {
				return Err(serde::de::Error::custom("operation path must be a string"));
			};
			match &target {
				Some(target) if target != &path => {
					return Err(serde::de::Error::custom(
						"batch_edit edits a single file: all supplied paths must agree; issue one batch_edit per file",
					))
				}
				None => target = Some(path),
				_ => {}
			}
		}
		let path = target.ok_or_else(|| serde::de::Error::missing_field("path"))?;

		let operations = raw
			.operations
			.into_iter()
			.map(serde_json::from_value::<BatchEditOperation>)
			.collect::<Result<Vec<_>, _>>()
			.map_err(serde::de::Error::custom)?;

		Ok(BatchEditParams {
			path,
			operations,
			check: raw.check,
		})
	}
}

#[derive(Debug, Clone, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ShellParams {
	/// Command line for `sh -c` (`cmd /C` on Windows). No stdin or TTY is available;
	/// commands requiring input need their non-interactive options.
	#[schemars(extend("contentMediaType" = SHELL_COMMAND_MEDIA_TYPE))]
	pub command: String,
}

// ── Server implementation ───────────────────────────────────────────────────────
