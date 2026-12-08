//! zotero-mcp-stdio: a stdio MCP server that AI apps launch, which forwards
//! tool calls to the MCP endpoint of a running Zotero.
//!
//! - It uses the profile of a running Zotero, or the default profile if
//!   Zotero isn't running (see profile.rs).
//! - Tool definitions come from `tools.json`, which Zotero writes into its
//!   profile directory, so the list is available even when Zotero isn't
//!   running. So do the server instructions, if Zotero gives any; otherwise
//!   the built-in ones are used. The file is checked again every minute and
//!   after each call, and the AI app is told when the list changes, e.g.
//!   because another Zotero version started.
//! - Tool calls are forwarded to `http://127.0.0.1:<port>/mcp`. The port and
//!   the command that starts Zotero come from the sidecar file Zotero writes
//!   into its profile directory on every launch.
//! - If Zotero isn't running, this server starts it and waits for it.
//! - Every failure becomes a tool result the model can relay. The exception
//!   is a panic: the release build aborts, and the AI app sees the server exit.

mod profile;
mod sidecar;
mod zotero;

use clap::Parser;
use rmcp::model::{
	CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation, InputRequiredResult,
	JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, RequestMetaObject, ServerCapabilities,
	ServerConfig, SubscriptionFilter, Tool,
};
use rmcp::service::{NotificationContext, RequestContext, SubscriptionContext};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

const DOWNLOAD_URL: &str = "https://www.zotero.org/download/";
const TOOLS_FILE: &str = "tools.json";
/// How often tools.json is checked for changes, besides after each call
const TOOLS_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Server instructions, unless `tools.json` has its own. Apps that load tool
/// definitions only when the model searches for them show these up front, so
/// they say what the tools are for, not how to use particular ones: Zotero
/// can change the tools without a new release of this server.
const DEFAULT_INSTRUCTIONS: &str = "Zotero is the user's reference manager: their library of \
	papers, books and other sources, with PDFs and other files, annotations, notes, collections \
	and tags. Use these tools to find and read the user's sources, cite them in a citation \
	style, and add or organize items in their library. They work on the Zotero app on the \
	user's computer, which is started if it isn't running.";

/// Stdio MCP server that connects AI apps to a running Zotero
#[derive(Parser)]
#[command(version)]
struct Options {
	/// Zotero profile directory, for when several Zoteros run at once
	/// [default: the profile of a running Zotero, or the default profile in
	/// profiles.ini]
	#[arg(long = "profile", value_name = "DIR")]
	profile_dir: Option<PathBuf>,
	/// Tool definitions [default: tools.json in the profile]
	#[arg(long = "tools", value_name = "FILE")]
	tools_file: Option<PathBuf>,
	/// Longest time one tool call may take, including starting Zotero. Calls
	/// can wait on a consent dialog in Zotero; past this, the model is told
	/// the outcome is unknown.
	#[arg(long, value_name = "SECONDS", default_value_t = 50.0)]
	call_timeout: f64,
}

#[derive(Debug, thiserror::Error)]
enum StartupError {
	#[error("no Zotero profile has tools.json; open Zotero once, or pass --tools")]
	NoToolsPath,
	#[error("can't read tool definitions from {path}: {source}")]
	ToolsUnreadable { path: PathBuf, source: std::io::Error },
	#[error("invalid tool definitions in {path}: {source}")]
	ToolsInvalid { path: PathBuf, source: serde_json::Error },
	#[error("invalid tool {name:?} in {path}: {reason}")]
	ToolInvalid {
		path: PathBuf,
		name: String,
		reason: &'static str,
	},
	#[error("--call-timeout must be a positive number of seconds")]
	BadTimeout,
	#[error(transparent)]
	Mcp(Box<rmcp::service::ServerInitializeError>),
	#[error(transparent)]
	Join(#[from] tokio::task::JoinError),
}

#[derive(serde::Deserialize)]
struct ToolsFile {
	/// Replaces [`DEFAULT_INSTRUCTIONS`]
	instructions: Option<String>,
	tools: Vec<Tool>,
}

/// The tools and instructions being served, and the tools.json they're from
struct Catalog {
	text: String,
	instructions: String,
	tools: Vec<Tool>,
}

/// The tools.json to use: `--tools`, or else the current profile's, or else
/// the first profile's that has one, e.g. if Zotero isn't running and has
/// only been used with MCP in another profile.
fn find_tools_file(tools_file: Option<&Path>, profiles: &[PathBuf]) -> Option<PathBuf> {
	if let Some(path) = tools_file {
		return Some(path.to_owned());
	}
	let in_profile = |dir: &PathBuf| dir.join(TOOLS_FILE);
	profile::current(profiles)
		.map(in_profile)
		.filter(|path| path.is_file())
		.or_else(|| profiles.iter().map(in_profile).find(|path| path.is_file()))
}

fn read_tools(path: &Path) -> Result<String, StartupError> {
	std::fs::read_to_string(path).map_err(|source| StartupError::ToolsUnreadable {
		path: path.to_owned(),
		source,
	})
}

fn parse_tools(path: &Path, text: String) -> Result<Catalog, StartupError> {
	let file: ToolsFile = serde_json::from_str(&text).map_err(|source| StartupError::ToolsInvalid {
		path: path.to_owned(),
		source,
	})?;
	// The MCP rules decoding doesn't check. Names are also sent as a header.
	let mut names = HashSet::new();
	for tool in &file.tools {
		let invalid = |reason| StartupError::ToolInvalid {
			path: path.to_owned(),
			name: tool.name.to_string(),
			reason,
		};
		let name_ok = (1..=128).contains(&tool.name.len())
			&& tool
				.name
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
		if !name_ok {
			return Err(invalid("names must be 1-128 letters, digits, '_', '-' or '.'"));
		}
		if !names.insert(&tool.name) {
			return Err(invalid("defined more than once"));
		}
		if tool.input_schema.get("type") != Some(&Value::from("object")) {
			return Err(invalid("inputSchema must have \"type\": \"object\""));
		}
	}
	Ok(Catalog {
		instructions: file.instructions.unwrap_or_else(|| DEFAULT_INSTRUCTIONS.to_owned()),
		tools: file.tools,
		text,
	})
}

struct Server {
	catalog: RwLock<Catalog>,
	/// From `--tools`
	tools_file: Option<PathBuf>,
	/// From `--profile`. Otherwise the profile is looked up on every call, so
	/// a profile created or started after this server started is found.
	profile_dir: Option<PathBuf>,
	/// Sent when the tool list changes
	tools_changed: watch::Sender<()>,
	client: zotero::Client,
	call_timeout: Duration,
	/// Held while starting Zotero, so concurrent calls start it once.
	launching: Mutex<()>,
}

impl Server {
	/// The profiles to choose from: `--profile`, or those in profiles.ini
	fn profiles(&self) -> std::io::Result<Vec<PathBuf>> {
		match &self.profile_dir {
			Some(dir) => Ok(vec![dir.clone()]),
			None => profile::profile_root().map_or(Ok(Vec::new()), |root| profile::profiles(&root)),
		}
	}

	/// Serve the current tools.json if it changed, and tell the AI app. A
	/// file that can't be used is logged, and the current tools stay.
	fn check_tools(&self) {
		let profiles = self.profiles().unwrap_or_else(|e| {
			tracing::warn!("{e}");
			Vec::new()
		});
		let Some(path) = find_tools_file(self.tools_file.as_deref(), &profiles) else {
			return;
		};
		let catalog = read_tools(&path).and_then(|text| {
			if text == self.catalog.read().unwrap().text {
				return Ok(None);
			}
			parse_tools(&path, text).map(Some)
		});
		match catalog {
			Ok(None) => {}
			Ok(Some(catalog)) => {
				tracing::info!("tools changed in {}", path.display());
				*self.catalog.write().unwrap() = catalog;
				self.tools_changed.send_replace(());
			}
			Err(e) => tracing::warn!("{e}"),
		}
	}

	/// The sidecar Zotero wrote, `Ok(None)` if there's none, or a message for
	/// the model if it exists but can't be used.
	fn read_sidecar(&self) -> Result<Option<sidecar::Sidecar>, String> {
		let unusable = |e: &dyn std::fmt::Display| {
			tracing::warn!("{e}");
			format!(
				"Zotero's connection settings can't be used ({e}). Ask the user to restart Zotero, which \
				rewrites them."
			)
		};
		let profiles = self.profiles().map_err(|e| unusable(&e))?;
		match profile::current(&profiles) {
			Some(dir) => sidecar::read(dir).map_err(|e| unusable(&e)),
			None => Ok(None),
		}
	}

	async fn forward(
		&self,
		request: &CallToolRequestParams,
		meta: &RequestMetaObject,
		client_info: Option<Implementation>,
		modern: bool,
		deadline: Instant,
	) -> Result<CallToolResponse, String> {
		let sidecar = self.read_sidecar()?.ok_or_else(not_set_up)?;
		let params = upstream_params(request, meta, client_info, modern);
		let send = |port, params| {
			self.client
				.request(port, "tools/call", Some(&request.name), params, deadline)
		};
		let mut result = send(sidecar.port, params.clone()).await;
		if matches!(result, Err(zotero::Error::NotRunning)) {
			let port = self.start_zotero(deadline).await?;
			result = send(port, params).await;
		}
		match result {
			Ok(value) => decode_result(value, modern),
			Err(zotero::Error::NotRunning) => Err("Zotero isn't running. Ask the user to open Zotero.".into()),
			Err(zotero::Error::NoEndpoint) => Err(
				"This version of Zotero doesn't support AI apps, or AI app access is turned off in Zotero's \
				settings. Ask the user to update Zotero or turn the setting on."
					.into(),
			),
			// The request reached Zotero, which may still carry it out. Zotero
			// can't undo an operation it has started, so the model must not
			// assume a retry is safe.
			Err(zotero::Error::Timeout) => Err(format!(
				"Zotero didn't respond within {} seconds. The request may be waiting for the user's approval \
				in a Zotero window, or may still be running, and it can still complete after this message. \
				Don't repeat this operation until you've asked the user whether it went through, or \
				inspected the state with a read tool.",
				self.call_timeout.as_secs_f64()
			)),
			Err(zotero::Error::Other(text)) => Err(text),
		}
	}

	/// Start Zotero if it isn't running and wait until it listens, returning
	/// its port.
	async fn start_zotero(&self, deadline: Instant) -> Result<u16, String> {
		let not_ready = || {
			format!(
				"Zotero is starting but wasn't ready within {} seconds. Nothing was sent to it, so it's safe \
				to call the tool again.",
				self.call_timeout.as_secs_f64()
			)
		};
		let _guard = tokio::time::timeout_at(deadline, self.launching.lock())
			.await
			.map_err(|_| not_ready())?;
		// Another call may have started Zotero while this one waited
		let sidecar = self.read_sidecar()?.ok_or_else(not_set_up)?;
		if zotero::Client::is_listening(sidecar.port, deadline).await {
			return Ok(sidecar.port);
		}
		let Some(launch) = &sidecar.launch else {
			return Err("Zotero isn't running. Ask the user to open Zotero.".into());
		};
		spawn_detached(&launch.command, &launch.args)
			.map_err(|e| format!("Zotero isn't running, and starting it failed ({e}). Ask the user to open Zotero."))?;
		let mut port = sidecar.port;
		while Instant::now() < deadline {
			// Zotero rewrites the sidecar as it starts, possibly with a new port
			if let Ok(Some(sidecar)) = self.read_sidecar() {
				port = sidecar.port;
			}
			if zotero::Client::is_listening(port, deadline).await {
				return Ok(port);
			}
			tokio::time::sleep_until(deadline.min(Instant::now() + Duration::from_millis(250))).await;
		}
		Err(not_ready())
	}
}

fn not_set_up() -> String {
	format!(
		"Zotero isn't set up for AI apps on this computer. If Zotero is installed, ask the user to open it \
		once. Otherwise, the user can download it from {DOWNLOAD_URL}"
	)
}

/// The `tools/call` params for Zotero: the client's request as received, with
/// the per-request `_meta` that 2026-07-28 requires.
///
/// `client_info` is how the AI app names itself: from this request's `_meta`,
/// or from `initialize` for a legacy client. Zotero keys per-app permissions on
/// its name.
fn upstream_params(
	request: &CallToolRequestParams,
	meta: &RequestMetaObject,
	client_info: Option<Implementation>,
	modern: bool,
) -> Value {
	let mut params = serde_json::to_value(request).expect("request params serialize");
	// rmcp moves the request's _meta into the request context
	let mut meta: JsonObject = meta.0.0.clone();
	meta.insert(
		"io.modelcontextprotocol/protocolVersion".into(),
		zotero::PROTOCOL_VERSION.into(),
	);
	if let Some(client_info) = client_info {
		meta.insert(
			"io.modelcontextprotocol/clientInfo".into(),
			serde_json::to_value(client_info).expect("client info serializes"),
		);
	}
	if !modern {
		// A legacy client can't take part in multi-round requests, so it's
		// described to Zotero as having no capabilities
		meta.insert("io.modelcontextprotocol/clientCapabilities".into(), json!({}));
	}
	meta.entry("io.modelcontextprotocol/clientCapabilities")
		.or_insert_with(|| json!({}));
	params["_meta"] = Value::Object(meta);
	params
}

fn decode_result(value: Value, modern: bool) -> Result<CallToolResponse, String> {
	let invalid = |e: serde_json::Error| format!("Unexpected tool result from Zotero: {e}");
	match value.get("resultType").and_then(Value::as_str) {
		// Zotero needs the client to supply input, e.g. an elicitation, and to
		// call again with the answers
		Some("input_required") if modern => serde_json::from_value::<InputRequiredResult>(value)
			.map(Into::into)
			.map_err(invalid),
		Some("input_required") => {
			Err("Zotero needs more input for this request, which this AI app doesn't support.".into())
		}
		Some("task") => Err("Zotero answered with a background task, which isn't supported yet.".into()),
		_ => serde_json::from_value::<CallToolResult>(value)
			.map(Into::into)
			.map_err(invalid),
	}
}

fn spawn_detached(command: &str, args: &[String]) -> std::io::Result<()> {
	let mut cmd = std::process::Command::new(command);
	cmd.args(args)
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null());
	#[cfg(unix)]
	{
		// Its own process group, so an AI app that stops its servers by
		// signalling their group doesn't take Zotero down too
		use std::os::unix::process::CommandExt;
		cmd.process_group(0);
	}
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const DETACHED_PROCESS: u32 = 0x0000_0008;
		const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
		cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
	}
	let mut child = cmd.spawn()?;
	// Reap the child when it exits, so it doesn't linger as a zombie
	std::thread::spawn(move || child.wait());
	Ok(())
}

impl ServerHandler for Server {
	fn get_info(&self) -> ServerConfig {
		let capabilities = ServerCapabilities::builder()
			.enable_tools()
			.enable_tool_list_changed()
			.build();
		let mut info = ServerConfig::new(capabilities);
		info.server_info = Implementation::new("zotero", env!("CARGO_PKG_VERSION"));
		info.with_instructions(self.catalog.read().unwrap().instructions.clone())
	}

	async fn list_tools(
		&self,
		_request: Option<PaginatedRequestParams>,
		_context: RequestContext<RoleServer>,
	) -> Result<ListToolsResult, McpError> {
		Ok(ListToolsResult::with_all_items(
			self.catalog.read().unwrap().tools.clone(),
		))
	}

	/// Tell a pre-2026 client when the tool list changes
	async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
		let mut changed = self.tools_changed.subscribe();
		let peer = context.peer;
		tokio::spawn(async move {
			while changed.changed().await.is_ok() {
				if peer.notify_tool_list_changed().await.is_err() {
					break;
				}
			}
		});
	}

	fn accepted_subscription_filter(&self, _requested: &SubscriptionFilter) -> Option<SubscriptionFilter> {
		Some(SubscriptionFilter::builder().tools_list_changed().build())
	}

	/// Tell a 2026-07-28 client that subscribed when the tool list changes
	async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
		let mut changed = self.tools_changed.subscribe();
		if context.accepted().tools_list_changed != Some(true) {
			context.cancelled().await;
			return Ok(());
		}
		loop {
			tokio::select! {
				() = context.cancelled() => return Ok(()),
				result = changed.changed() => {
					if result.is_err() || context.sink().notify_tool_list_changed().await.is_err() {
						return Ok(());
					}
				}
			}
		}
	}

	async fn call_tool(
		&self,
		request: CallToolRequestParams,
		context: RequestContext<RoleServer>,
	) -> Result<CallToolResponse, McpError> {
		let response = self.call_known_tool(request, context).await;
		// A call can be the first sign that a different Zotero is running
		self.check_tools();
		response
	}
}

impl Server {
	async fn call_known_tool(
		&self,
		request: CallToolRequestParams,
		context: RequestContext<RoleServer>,
	) -> Result<CallToolResponse, McpError> {
		let known = self
			.catalog
			.read()
			.unwrap()
			.tools
			.iter()
			.any(|tool| tool.name == request.name);
		if !known {
			return Err(McpError::invalid_params(
				format!("Unknown tool: {}", request.name),
				None,
			));
		}
		let modern = context
			.protocol_version()
			.is_some_and(|v| v.as_str() >= ProtocolVersion::V_2026_07_28.as_str());
		let deadline = Instant::now() + self.call_timeout;
		let result = tokio::select! {
			result = self.forward(&request, &context.meta, context.client_info(), modern, deadline) => result,
			// rmcp drops the response to a cancelled call but keeps running
			// this handler. Stop it, so a cancelled call doesn't start Zotero
			// or send the request later. One already sent can't be recalled.
			() = context.ct.cancelled() => return Err(McpError::internal_error("Cancelled", None)),
		};
		Ok(result.unwrap_or_else(|text| CallToolResult::error(vec![ContentBlock::text(text)]).into()))
	}
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
	// Logs go to stderr; stdout carries the MCP messages
	tracing_subscriber::fmt()
		.with_writer(std::io::stderr)
		.with_ansi(false)
		.with_target(false)
		.init();
	match run(Options::parse()).await {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(e) => {
			tracing::error!("{e}");
			std::process::ExitCode::FAILURE
		}
	}
}

async fn run(options: Options) -> Result<(), StartupError> {
	let call_timeout = Duration::try_from_secs_f64(options.call_timeout)
		.ok()
		.filter(|d| !d.is_zero())
		.ok_or(StartupError::BadTimeout)?;
	let mut server = Server {
		catalog: RwLock::new(Catalog {
			text: String::new(),
			instructions: String::new(),
			tools: Vec::new(),
		}),
		tools_file: options.tools_file,
		profile_dir: options.profile_dir,
		tools_changed: watch::channel(()).0,
		client: zotero::Client::new(),
		call_timeout,
		launching: Mutex::new(()),
	};
	// Fail at startup rather than serve an empty list: the AI app then shows
	// the server as failed, with this message in its log
	let profiles = server.profiles().unwrap_or_default();
	let tools_file = find_tools_file(server.tools_file.as_deref(), &profiles).ok_or(StartupError::NoToolsPath)?;
	server.catalog = RwLock::new(parse_tools(&tools_file, read_tools(&tools_file)?)?);
	let server = Arc::new(server);
	let checker = server.clone();
	tokio::spawn(async move {
		let mut interval = tokio::time::interval_at(Instant::now() + TOOLS_CHECK_INTERVAL, TOOLS_CHECK_INTERVAL);
		loop {
			interval.tick().await;
			checker.check_tools();
		}
	});
	let service = server
		.serve(rmcp::transport::stdio())
		.await
		.map_err(|e| StartupError::Mcp(Box::new(e)))?;
	service.waiting().await?;
	Ok(())
}
