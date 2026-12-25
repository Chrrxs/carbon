use anyhow::{ensure, Context, Result};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
	fs,
	path::{Path, PathBuf},
	process::{Command, Stdio},
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc, Mutex,
	},
	thread,
	time::{Duration, Instant},
};

use crate::{studio_plugin, util};

#[cfg(target_os = "windows")]
use winsafe::{co::SW, EnumWindows};

const MCP_LAUNCH_TIMEOUT: Duration = Duration::from_secs(120);
const MCP_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MCP_INSTANCE_TIMEOUT: Duration = Duration::from_secs(120);
const MCP_PROTOCOL_VERSION: u64 = 3;
const DEFAULT_MCP_URL: &str = "http://127.0.0.1:58741";
const MCP_URL_ENV: &str = "CARBON_STUDIO_MCP_URL";
#[cfg(any(target_os = "linux", target_os = "windows"))]
const PROCESS_OBSERVER_POLL_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(any(target_os = "linux", target_os = "windows"))]
const PROCESS_EXIT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Listing every command line is slower than looking up one PID.
#[cfg(any(target_os = "linux", target_os = "windows"))]
const PLACE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(any(target_os = "linux", target_os = "windows"))]
const STUDIO_AUDIO_GUARD_SCRIPT: &str = include_str!("studio_audio_guard.ps1");
#[cfg(any(target_os = "linux", target_os = "windows"))]
const STUDIO_WINDOW_GUARD_SCRIPT: &str = include_str!("studio_window_guard.ps1");
#[cfg(any(target_os = "linux", target_os = "windows"))]
const STUDIO_WINDOW_GUARD_HOOK: &[u8] = include_bytes!("../native/carbon_studio_window_guard_hook.dll");
#[cfg(test)]
const STRICT_TEST_WINDOW_GUARD_HOOK: &[u8] =
	include_bytes!("../tests/fixtures/carbon_studio_window_guard_strict_hook.dll");

#[derive(Clone)]
struct McpLifecycle {
	endpoint: String,
	auth_token: Option<String>,
}

impl McpLifecycle {
	fn new(endpoint: String, auth_token: Option<String>) -> Self {
		Self { endpoint, auth_token }
	}

	fn launch(
		&self,
		path: &Path,
		studio_executable: &str,
		process_environment: Option<&Value>,
	) -> Result<ManagedLaunch> {
		let result = mcp_tool(
			&self.endpoint,
			self.auth_token.as_deref(),
			&mcp_launch_request(path, studio_executable, process_environment),
			MCP_LAUNCH_TIMEOUT,
		)
		.context("robloxstudio-mcp could not launch managed Roblox Studio")?;
		let (launch_id, process_id, creation_filetime) = match managed_launch_identity(&result) {
			Ok(identity) => identity,
			Err(error) => {
				let cleanup = result
					.get("launch_id")
					.and_then(Value::as_str)
					.filter(|launch_id| !launch_id.is_empty())
					.map(|launch_id| {
						mcp_tool(
							&self.endpoint,
							self.auth_token.as_deref(),
							&json!({"action": "close", "launch_id": launch_id}),
							MCP_LIFECYCLE_TIMEOUT,
						)
					});
				return match cleanup {
					Some(Ok(_)) => Err(error.context("invalid managed launch attestation; broker cleanup completed")),
					Some(Err(cleanup_error)) => Err(error.context(format!(
						"invalid managed launch attestation and broker cleanup also failed: {cleanup_error:#}"
					))),
					None => Err(error.context(
						"invalid managed launch attestation omitted launch_id; broker retains its ownership-completion lease for cleanup",
					)),
				};
			}
		};
		Ok(ManagedLaunch {
			lifecycle: self.clone(),
			launch_id,
			process_id,
			creation_filetime,
		})
	}
}

fn discover_mcp_lifecycle() -> Result<McpLifecycle> {
	let base_url = std::env::var(MCP_URL_ENV).unwrap_or_else(|_| DEFAULT_MCP_URL.to_owned());
	let health_url = mcp_health_url(&base_url)
		.with_context(|| format!("invalid robloxstudio-mcp URL from {MCP_URL_ENV}: {base_url:?}"))?;
	let health: Value = reqwest::blocking::Client::builder()
		.connect_timeout(MCP_PROBE_TIMEOUT)
		.timeout(MCP_PROBE_TIMEOUT)
		.build()?
		.get(&health_url)
		.header("Accept", "application/json")
		.send()
		.with_context(|| {
			format!(
				"managed Carbon serve requires robloxstudio-mcp lifecycle protocol {MCP_PROTOCOL_VERSION}, but {health_url} was unavailable"
			)
		})?
		.error_for_status()
		.context("robloxstudio-mcp health request failed")?
		.json()
		.context("robloxstudio-mcp health returned invalid JSON")?;
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		ensure_wine_broker(&health)
			.with_context(|| format!("robloxstudio-mcp at {base_url} cannot launch Studio under Wine"))?;
	}
	let endpoint = mcp_lifecycle_endpoint(&base_url, &health).with_context(|| {
		format!(
			"robloxstudio-mcp at {base_url} does not advertise lifecycle protocol {MCP_PROTOCOL_VERSION} with exact process identity"
		)
	})?;
	Ok(McpLifecycle::new(endpoint, load_mcp_auth_token()))
}

/// On a Wine host the broker must launch Studio through its own Wine
/// launcher; any other launcher would ignore Carbon's Wine prefix.
#[cfg(target_os = "linux")]
fn ensure_wine_broker(health: &Value) -> Result<()> {
	const WINE_LAUNCHER: &str = "wine-retained";
	let identity = health.pointer("/capabilities/studioLifecycle/processIdentity");
	let launcher = identity
		.and_then(|identity| identity.get("launcher"))
		.and_then(Value::as_str);
	if launcher == Some(WINE_LAUNCHER) {
		return Ok(());
	}
	let reason = identity
		.and_then(|identity| identity.get("reason"))
		.and_then(Value::as_str)
		.map(|reason| format!(" ({reason})"))
		.unwrap_or_default();
	anyhow::bail!(
		"a Linux Wine host requires the broker's {WINE_LAUNCHER:?} Studio launcher, but it advertises {}{reason}",
		launcher.map_or_else(|| "none".to_owned(), |launcher| format!("{launcher:?}"))
	)
}

fn mcp_health_url(base_url: &str) -> Result<String> {
	let mut url = reqwest::Url::parse(base_url.trim())?;
	ensure!(url.scheme() == "http", "Studio lifecycle MCP URL must use http");
	ensure!(
		matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1")),
		"Studio lifecycle MCP URL must use a loopback host"
	);
	ensure!(
		url.username().is_empty() && url.password().is_none(),
		"Studio lifecycle MCP URL must not contain credentials"
	);
	url.set_query(None);
	url.set_fragment(None);
	url.set_path("/health");
	Ok(url.into())
}

fn mcp_lifecycle_endpoint(base_url: &str, health: &Value) -> Option<String> {
	if health.get("status").and_then(Value::as_str) != Some("ok")
		|| health.get("service").and_then(Value::as_str) != Some("robloxstudio-mcp")
		|| health.get("serverName").and_then(Value::as_str) != Some("robloxstudio-mcp")
	{
		return None;
	}
	let capability = health.pointer("/capabilities/studioLifecycle")?;
	if capability.get("protocolVersion").and_then(Value::as_u64) != Some(MCP_PROTOCOL_VERSION)
		|| capability.get("endpoint").and_then(Value::as_str) != Some("/mcp/manage_instance")
		|| capability
			.pointer("/processIdentity/supported")
			.and_then(Value::as_bool)
			!= Some(true)
	{
		return None;
	}
	let mut url = reqwest::Url::parse(base_url.trim()).ok()?;
	if url.scheme() != "http"
		|| !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"))
		|| !url.username().is_empty()
		|| url.password().is_some()
	{
		return None;
	}
	url.set_query(None);
	url.set_fragment(None);
	url.set_path("/mcp/manage_instance");
	Some(url.into())
}

fn load_mcp_auth_token() -> Option<String> {
	if std::env::var("ROBLOX_STUDIO_NO_AUTH")
		.is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true"))
	{
		return None;
	}
	if let Ok(token) = std::env::var("ROBLOX_STUDIO_AUTH_TOKEN") {
		let token = token.trim().to_owned();
		if !token.is_empty() {
			return Some(token);
		}
	}
	let home = std::env::var_os("HOME")
		.or_else(|| std::env::var_os("USERPROFILE"))
		.map(PathBuf::from)
		.map(|path| path.join(".robloxstudio-mcp").join("auth-token"));
	home.and_then(|path| fs::read_to_string(path).ok())
		.map(|token| token.trim().to_owned())
		.filter(|token| !token.is_empty())
}

#[derive(Clone)]
struct ManagedLaunch {
	lifecycle: McpLifecycle,
	launch_id: String,
	process_id: u32,
	creation_filetime: u64,
}

impl ManagedLaunch {
	fn request(&self, action: &str) -> Result<Value> {
		mcp_tool(
			&self.lifecycle.endpoint,
			self.lifecycle.auth_token.as_deref(),
			&json!({"action": action, "launch_id": self.launch_id}),
			MCP_LIFECYCLE_TIMEOUT,
		)
		.with_context(|| format!("robloxstudio-mcp could not {action} Studio launch {}", self.launch_id))
	}

	fn has_exact_identity(&self, result: &Value) -> bool {
		result.get("launch_id").and_then(Value::as_str) == Some(self.launch_id.as_str())
			&& result.get("managed").and_then(Value::as_bool) == Some(true)
			&& result.get("source").and_then(Value::as_str) == Some("local_file")
			&& result.get("pid").and_then(Value::as_u64) == Some(u64::from(self.process_id))
			&& result
				.get("process_started_at_file_time")
				.and_then(Value::as_str)
				.and_then(|value| value.parse::<u64>().ok())
				== Some(self.creation_filetime)
			&& result.get("process_running").and_then(Value::as_bool) == Some(true)
	}

	fn authorize(&self) -> Result<()> {
		let result = self.request("authorize")?;
		ensure!(
			self.has_exact_identity(&result)
				&& matches!(
					result.get("state").and_then(Value::as_str),
					Some("launching" | "connected")
				) && result.get("process_authorized").and_then(Value::as_bool) == Some(true),
			"robloxstudio-mcp did not authorize the exact Studio process for launch {}",
			self.launch_id
		);
		Ok(())
	}

	fn complete(&self) -> Result<()> {
		let result = self.request("complete")?;
		ensure!(
			self.has_exact_identity(&result)
				&& matches!(
					result.get("state").and_then(Value::as_str),
					Some("launching" | "connected")
				) && result.get("process_authorized").and_then(Value::as_bool) == Some(true)
				&& result.get("process_ownership_released").and_then(Value::as_bool) == Some(true),
			"robloxstudio-mcp did not release ownership of the exact Studio process for launch {}",
			self.launch_id
		);
		Ok(())
	}

	fn connected_instance_id(&self) -> Result<String> {
		let deadline = Instant::now() + MCP_INSTANCE_TIMEOUT;
		loop {
			let request_error = match self.request("status") {
				Ok(result) => {
					if let Some(instance_id) = self.connected_instance_id_from_status(&result)? {
						return Ok(instance_id);
					}
					None
				}
				Err(error) => {
					log::debug!("waiting for Studio launch {} association: {error:#}", self.launch_id);
					Some(error)
				}
			};
			if Instant::now() >= deadline {
				let message = format!(
					"robloxstudio-mcp Studio launch {} did not report a final instance_id within {} seconds",
					self.launch_id,
					MCP_INSTANCE_TIMEOUT.as_secs()
				);
				return match request_error {
					Some(error) => Err(error).context(message),
					None => anyhow::bail!(message),
				};
			}
			thread::sleep(Duration::from_millis(100));
		}
	}

	fn connected_instance_id_from_status(&self, result: &Value) -> Result<Option<String>> {
		let state = result.get("state").and_then(Value::as_str).unwrap_or("unknown");
		ensure!(
			!matches!(state, "failed" | "exited"),
			"robloxstudio-mcp Studio launch {} entered state {state} before association",
			self.launch_id
		);
		ensure!(
			result.get("launch_id").and_then(Value::as_str) == Some(self.launch_id.as_str())
				&& result.get("managed").and_then(Value::as_bool) == Some(true)
				&& result.get("pid").and_then(Value::as_u64) == Some(u64::from(self.process_id))
				&& result.get("process_running").and_then(Value::as_bool) == Some(true),
			"robloxstudio-mcp did not report the exact running Studio process for launch {}",
			self.launch_id
		);
		if state != "connected" {
			return Ok(None);
		}
		Ok(Some(
			result
				.get("instance_id")
				.and_then(Value::as_str)
				.filter(|value| !value.is_empty())
				.map(str::to_owned)
				.context("robloxstudio-mcp connected Studio status did not include instance_id")?,
		))
	}

	fn close(&self) -> Result<()> {
		let result = self.request("close")?;
		ensure!(
			result.get("launch_id").and_then(Value::as_str) == Some(self.launch_id.as_str())
				&& matches!(
					result.get("close_status").and_then(Value::as_str),
					Some("closed" | "already_closed")
				) && result.get("process_running").and_then(Value::as_bool) == Some(false),
			"robloxstudio-mcp did not confirm exact closure of Studio launch {}",
			self.launch_id
		);
		Ok(())
	}
}

fn close_managed_launch(launch: &ManagedLaunch, studio_executable: &str) -> Result<()> {
	match launch.close() {
		Ok(()) => Ok(()),
		Err(broker_error) => terminate_process(launch.process_id, studio_executable, launch.creation_filetime)
			.with_context(|| {
				format!(
					"robloxstudio-mcp could not close Studio launch {} ({broker_error:#}); exact-process fallback also failed",
					launch.launch_id
				)
			}),
	}
}

fn authorize_managed_launch(launch: &ManagedLaunch) -> Result<()> {
	if let Err(error) = launch.authorize() {
		return match launch.close() {
			Ok(()) => Err(error.context("managed Studio launch authorization failed; broker cleanup completed")),
			Err(cleanup_error) => Err(error.context(format!(
				"managed Studio launch authorization failed and broker cleanup also failed: {cleanup_error:#}"
			))),
		};
	}
	Ok(())
}

fn complete_managed_launch(launch: &ManagedLaunch) -> Result<()> {
	if let Err(error) = launch.complete() {
		return match launch.close() {
			Ok(()) => Err(error.context("managed Studio ownership completion failed; broker cleanup completed")),
			Err(cleanup_error) => Err(error.context(format!(
				"managed Studio ownership completion failed and broker cleanup also failed: {cleanup_error:#}"
			))),
		};
	}
	Ok(())
}

fn associate_managed_launch(launch: &ManagedLaunch) -> Result<String> {
	match launch.connected_instance_id() {
		Ok(instance_id) => Ok(instance_id),
		Err(error) => match launch.close() {
			Ok(()) => Err(error.context("managed Studio association failed; broker cleanup completed")),
			Err(cleanup_error) => Err(error.context(format!(
				"managed Studio association failed and broker cleanup also failed: {cleanup_error:#}"
			))),
		},
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusMetadata {
	pub studio_executable: String,
	pub creation_filetime: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct StudioProcessIdentity {
	pub(crate) process_id: u32,
	pub(crate) studio_executable: String,
	pub(crate) creation_filetime: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct StudioDesktopPlacement {
	pub(crate) process: StudioProcessIdentity,
	pub(crate) desktop_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StudioAudioPolicy {
	Parked,
}

impl StudioAudioPolicy {
	fn as_str(self) -> &'static str {
		match self {
			Self::Parked => "muted",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StudioWindowPolicy {
	Parked,
}

impl StudioWindowPolicy {
	fn as_str(self) -> &'static str {
		match self {
			Self::Parked => "parked",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StudioParkingPolicy {
	Parked,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct StudioAudioPolicyReport {
	pub(crate) matched_sessions: usize,
	pub(crate) changed_sessions: usize,
	pub(crate) remaining_mismatched_sessions: usize,
	pub(crate) failed_sessions: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct StudioWindowPolicyReport {
	guarded_threads: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StudioParkingPolicyReport {
	pub(crate) audio: StudioAudioPolicyReport,
	pub(crate) guarded_threads: usize,
}

pub(crate) struct StudioFocusLock {
	_file: fs::File,
}

pub(crate) fn acquire_focus_lock() -> Result<StudioFocusLock> {
	let directory = util::get_carbon_dir()?;
	fs::create_dir_all(&directory)?;
	let path = directory.join("studio-focus.lock");
	let file = fs::OpenOptions::new()
		.create(true)
		.truncate(false)
		.read(true)
		.write(true)
		.open(&path)
		.with_context(|| format!("failed to open Carbon Studio focus lock {}", path.display()))?;
	file.lock()
		.context("failed to serialize Carbon Studio focus operations")?;
	Ok(StudioFocusLock { _file: file })
}

#[derive(Debug, Clone)]
pub struct StudioInfo {
	pub executable: PathBuf,
	pub version_text: String,
	pub version_components: [u32; 4],
	pub build_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VirtualDesktopTarget {
	name: String,
	id: String,
}

/// One exact Studio or Studio installer process. The creation time tells it
/// apart from a later process that reuses its PID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StudioProcess {
	pub(crate) process_id: u32,
	pub(crate) creation_filetime: u64,
}

#[derive(Clone)]
pub struct ManagedStudio {
	launch: ManagedLaunch,
	studio_executable: String,
	startup_guard: Arc<Mutex<Option<studio_plugin::Installation>>>,
	exit_confirmed: Arc<AtomicBool>,
}

impl ManagedStudio {
	pub fn process_id(&self) -> u32 {
		self.launch.process_id
	}

	pub fn launch_id(&self) -> &str {
		&self.launch.launch_id
	}

	pub fn owner(&self) -> &'static str {
		"robloxstudio-mcp"
	}

	pub fn focus_metadata(&self) -> Option<FocusMetadata> {
		Some(FocusMetadata {
			studio_executable: self.studio_executable.clone(),
			creation_filetime: self.launch.creation_filetime,
		})
	}

	pub(crate) fn process(&self) -> StudioProcess {
		StudioProcess {
			process_id: self.launch.process_id,
			creation_filetime: self.launch.creation_filetime,
		}
	}

	pub(crate) fn process_identity(&self) -> StudioProcessIdentity {
		StudioProcessIdentity {
			process_id: self.launch.process_id,
			studio_executable: self.studio_executable.clone(),
			creation_filetime: self.launch.creation_filetime,
		}
	}

	fn finish_startup(&self) -> Result<()> {
		let mut startup_guard = self.startup_guard.lock().unwrap();
		if startup_guard.is_none() {
			return Ok(());
		}
		complete_managed_launch(&self.launch)?;
		startup_guard.take();
		Ok(())
	}

	pub fn establish_instance_id(&self) -> Result<String> {
		let established = (|| {
			self.finish_startup()?;
			associate_managed_launch(&self.launch)
		})();
		match established {
			Ok(instance_id) => Ok(instance_id),
			Err(error) => match self.stop() {
				Ok(()) => Err(error),
				Err(cleanup_error) => Err(error.context(format!(
					"managed Studio startup cleanup also failed for launch {}: {cleanup_error:#}",
					self.launch_id()
				))),
			},
		}
	}

	/// A lost plugin or broker connection says nothing about unsaved edits.
	/// Only a native observation of this launch can bypass the final save.
	pub(crate) fn has_exited(&self) -> Result<bool> {
		if !self.exit_confirmed.load(Ordering::Acquire)
			&& managed_process_exited(self.launch.process_id, self.launch.creation_filetime)?
		{
			self.exit_confirmed.store(true, Ordering::Release);
		}
		Ok(self.exit_confirmed.load(Ordering::Acquire))
	}

	pub fn stop(&self) -> Result<()> {
		if self.exit_confirmed.load(Ordering::Acquire) {
			return Ok(());
		}
		close_managed_launch(&self.launch, &self.studio_executable)
	}
}

fn ensure_plugin() -> Result<studio_plugin::Installation> {
	let installation = studio_plugin::ensure_current()?;
	match installation.status {
		studio_plugin::InstallStatus::Current => {}
		studio_plugin::InstallStatus::Installed => {
			crate::carbon_info!("Installed Carbon Studio plugin at {}", installation.path.display());
		}
		studio_plugin::InstallStatus::Updated => {
			crate::carbon_info!("Updated Carbon Studio plugin at {}", installation.path.display());
		}
	}
	Ok(installation)
}

fn mcp_launch_request(path: &Path, studio_executable: &str, process_environment: Option<&Value>) -> Value {
	let mut request = json!({
		"action": "launch",
		"source": "local_file",
		"local_place_file": path,
		"studio_executable": studio_executable,
		"require_process_identity": true,
		"wait_for_connection": false,
	});
	if let Some(process_environment) = process_environment {
		request["process_environment"] = process_environment.clone();
	}
	request
}

/// Environment the broker must apply so Studio runs in Carbon's host context.
fn studio_process_environment() -> Result<Option<Value>> {
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		return crate::studio_wine::process_environment(|name| std::env::var_os(name)).map(Some);
	}
	Ok(None)
}

fn managed_launch_identity(result: &Value) -> Result<(String, u32, u64)> {
	let launch_id = result
		.get("launch_id")
		.and_then(Value::as_str)
		.filter(|value| !value.is_empty())
		.context("robloxstudio-mcp launch response did not include launch_id")?
		.to_owned();
	let process_id = result
		.get("pid")
		.and_then(Value::as_u64)
		.filter(|value| *value > 0)
		.and_then(|value| u32::try_from(value).ok())
		.context("robloxstudio-mcp launch response did not include a valid native Studio PID")?;
	let creation_filetime = result
		.get("process_started_at_file_time")
		.and_then(Value::as_str)
		.and_then(|value| value.parse::<u64>().ok())
		.filter(|value| *value > 0)
		.context("robloxstudio-mcp launch response did not include the native Studio process creation time")?;
	ensure!(
		result.get("managed").and_then(Value::as_bool) == Some(true)
			&& result.get("source").and_then(Value::as_str) == Some("local_file")
			&& result.get("state").and_then(Value::as_str) == Some("launching")
			&& result.get("process_running").and_then(Value::as_bool) == Some(true)
			&& result.get("process_authorized").and_then(Value::as_bool) == Some(false),
		"robloxstudio-mcp did not return a suspended managed local-file launch awaiting Carbon authorization"
	);
	Ok((launch_id, process_id, creation_filetime))
}

fn mcp_tool(endpoint: &str, auth_token: Option<&str>, payload: &Value, timeout: Duration) -> Result<Value> {
	let client = reqwest::blocking::Client::builder()
		.connect_timeout(timeout)
		.timeout(timeout)
		.build()?;
	let mut request = client.post(endpoint).header("Accept", "application/json").json(payload);
	if let Some(token) = auth_token {
		request = request.header("X-MCP-Auth", token);
	}
	let response = request
		.send()
		.with_context(|| format!("robloxstudio-mcp lifecycle request to {endpoint} failed"))?;
	let status = response.status();
	let body = response
		.bytes()
		.context("failed to read robloxstudio-mcp lifecycle response")?;
	ensure!(
		status.is_success(),
		"robloxstudio-mcp lifecycle request returned HTTP {status}"
	);
	parse_mcp_lifecycle_response(&body)
}

fn parse_mcp_lifecycle_response(body: &[u8]) -> Result<Value> {
	let result: Value = serde_json::from_slice(body).context("robloxstudio-mcp lifecycle response was invalid JSON")?;
	ensure!(
		result.as_object().is_some_and(|object| !object.is_empty()),
		"robloxstudio-mcp lifecycle response contained no direct structured JSON result"
	);
	ensure!(
		result.get("content").is_none() && result.get("structuredContent").is_none() && result.get("isError").is_none(),
		"robloxstudio-mcp lifecycle response used an unsupported protocol envelope"
	);
	ensure!(
		result.get("error").is_none_or(Value::is_null) && result.get("success").and_then(Value::as_bool) != Some(false),
		"robloxstudio-mcp rejected the lifecycle request"
	);
	Ok(result)
}

pub(crate) fn parse_version(raw: &str) -> Result<(String, [u32; 4])> {
	let sanitized = raw.replace(", ", ".").replace(',', ".").replace(' ', "");
	let parts = sanitized.split('.').collect::<Vec<_>>();
	ensure!(
		parts.len() == 4,
		"Studio version string '{raw}' does not have 4 components"
	);
	let components = [
		parts[0].parse().context("invalid version component 0")?,
		parts[1].parse().context("invalid version component 1")?,
		parts[2].parse().context("invalid version component 2")?,
		parts[3].parse().context("invalid version component 3")?,
	];
	Ok((format_version(components), components))
}

pub(crate) fn format_version(version: [u32; 4]) -> String {
	version.map(|component| component.to_string()).join(".")
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn windows_file_version(path: &str) -> Result<String> {
	let encoded = BASE64_STANDARD.encode(path.as_bytes());
	let script = format!(
		r#"$path = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')); (Get-Item -LiteralPath $path).VersionInfo.FileVersion"#
	);
	let output = powershell_command()?
		.args(["-NoProfile", "-NonInteractive", "-Command", &script])
		.output()
		.context("failed to read Roblox Studio file version")?;
	ensure!(
		output.status.success(),
		"failed to read Roblox Studio file version: {}",
		String::from_utf8_lossy(&output.stderr).trim()
	);
	Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// The Linux Wine host, active only outside WSL when
/// `ROBLOX_STUDIO_WINE_LAUNCHER` is set; an unusable launcher is an error.
#[cfg(target_os = "linux")]
pub(crate) fn wine_host() -> Result<Option<&'static crate::studio_wine::WineHost>> {
	crate::studio_wine::WineHost::current()
}

fn studio_info_at(executable: PathBuf, raw_version: &str) -> Result<StudioInfo> {
	let (version_text, version_components) = parse_version(raw_version)?;
	let build_id = executable
		.parent()
		.and_then(Path::file_name)
		.and_then(|name| name.to_str())
		.unwrap_or("custom")
		.to_owned();
	Ok(StudioInfo {
		executable,
		version_text,
		version_components,
		build_id,
	})
}

/// Every Studio executable installed on the Windows host with its raw file
/// version, most recently written first.
#[cfg(target_os = "linux")]
fn windows_host_studios() -> Result<Vec<(String, String)>> {
	let output = powershell_command()?
		.args([
			"-NoProfile",
			"-NonInteractive",
			"-Command",
			r#"Get-ChildItem "$env:LOCALAPPDATA/Roblox/Versions/*/RobloxStudioBeta.exe" -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | ForEach-Object { $_.FullName + [char]9 + $_.VersionInfo.FileVersion }; exit 0"#,
		])
		.output()
		.context("failed to locate Roblox Studio through PowerShell")?;
	ensure!(
		output.status.success(),
		"failed to locate Roblox Studio through PowerShell: {}",
		String::from_utf8_lossy(&output.stderr).trim()
	);
	String::from_utf8(output.stdout)?
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty())
		.map(|line| {
			let (native, raw_version) = line.split_once('\t').context("missing Studio file version")?;
			Ok((native.to_owned(), raw_version.to_owned()))
		})
		.collect()
}

#[cfg(target_os = "linux")]
fn windows_host_studio_info(native: &str, raw_version: &str) -> Result<StudioInfo> {
	let translated = Command::new("wslpath")
		.args(["-u", native])
		.output()
		.context("failed to translate Roblox Studio path")?;
	ensure!(translated.status.success(), "failed to translate Roblox Studio path");
	studio_info_at(PathBuf::from(String::from_utf8(translated.stdout)?.trim()), raw_version)
}

/// The installed Studio with exactly `version`. Several versions can be
/// installed at once, and the one that connects need not be the default.
pub(crate) fn installed_studio_with_version(version: [u32; 4]) -> Result<StudioInfo> {
	let default = get_studio_info()?;
	if default.version_components == version {
		return Ok(default);
	}
	#[cfg(target_os = "linux")]
	if wine_host()?.is_none() {
		for (native, raw_version) in windows_host_studios()? {
			if parse_version(&raw_version).is_ok_and(|(_, components)| components == version) {
				return windows_host_studio_info(&native, &raw_version);
			}
		}
	}
	anyhow::bail!(
		"Roblox Studio {} is not installed; found {}",
		format_version(version),
		default.version_text
	)
}

pub fn get_studio_info() -> Result<StudioInfo> {
	let configured = std::env::var_os("ROBLOX_STUDIO_EXE").map(PathBuf::from);
	if let Some(executable) = configured.as_ref() {
		ensure!(
			executable.is_file(),
			"ROBLOX_STUDIO_EXE does not exist: {}",
			executable.display()
		);
	}
	#[cfg(target_os = "linux")]
	if let Some(host) = wine_host()? {
		let executable = match configured {
			Some(executable) => executable,
			None => host.installed_studio()?,
		};
		let raw_version = crate::studio_wine::studio_file_version(&executable)?;
		return studio_info_at(executable, &raw_version);
	}
	if let Some(executable) = configured {
		#[cfg(target_os = "linux")]
		let native = windows_path(&executable, "Roblox Studio executable")?;
		#[cfg(not(target_os = "linux"))]
		let native = executable.to_string_lossy().into_owned();
		#[cfg(any(target_os = "linux", target_os = "windows"))]
		let raw_version = windows_file_version(&native)?;
		#[cfg(target_os = "macos")]
		let raw_version = macos_studio_version(&executable)?;
		return studio_info_at(executable, &raw_version);
	}

	#[cfg(target_os = "linux")]
	{
		ensure!(
			std::env::var_os("WSL_DISTRO_NAME").is_some(),
			"automatic Studio discovery on Linux requires WSL"
		);
		let studios = windows_host_studios()?;
		let (native, raw_version) = studios.first().context("Roblox Studio is not installed")?;
		windows_host_studio_info(native, raw_version)
	}

	#[cfg(target_os = "windows")]
	{
		use roblox_install::RobloxStudio;
		let executable = RobloxStudio::locate()?.application_path().to_owned();
		ensure!(executable.is_file(), "Roblox Studio executable not found");
		let raw_version = windows_file_version(&executable.to_string_lossy())?;
		let (version_text, version_components) = parse_version(&raw_version)?;
		let build_id = executable
			.parent()
			.and_then(Path::file_name)
			.and_then(|name| name.to_str())
			.unwrap_or("latest")
			.to_owned();
		return Ok(StudioInfo {
			executable,
			version_text,
			version_components,
			build_id,
		});
	}

	#[cfg(target_os = "macos")]
	{
		use roblox_install::RobloxStudio;
		let executable = RobloxStudio::locate()?.application_path().to_owned();
		ensure!(executable.is_file(), "Roblox Studio executable not found");
		let raw_version = macos_studio_version(&executable)?;
		let (version_text, version_components) = parse_version(&raw_version)?;
		return Ok(StudioInfo {
			executable,
			version_text,
			version_components,
			build_id: "RobloxStudio.app".to_owned(),
		});
	}

	#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
	anyhow::bail!("Roblox Studio is unsupported on this platform")
}

#[cfg(target_os = "macos")]
fn macos_studio_version(executable: &Path) -> Result<String> {
	let bundle = executable
		.ancestors()
		.find(|path| path.extension().is_some_and(|extension| extension == "app"))
		.context("Studio executable is not inside an app bundle")?;
	let plist = bundle.join("Contents/Info.plist");
	let output = Command::new("/usr/libexec/PlistBuddy")
		.args(["-c", "Print :CFBundleShortVersionString"])
		.arg(&plist)
		.output()?;
	ensure!(
		output.status.success(),
		"failed to read Studio version from {}",
		plist.display()
	);
	Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

#[cfg(target_os = "linux")]
fn windows_path(path: &Path, description: &str) -> Result<String> {
	let output = Command::new("wslpath").arg("-w").arg(path).output()?;
	ensure!(
		output.status.success(),
		"failed to translate the {description} path for Windows"
	);
	Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn broker_studio_executable(studio: &StudioInfo) -> Result<String> {
	#[cfg(target_os = "linux")]
	{
		if wine_host()?.is_some() {
			return Ok(studio.executable.to_string_lossy().into_owned());
		}
		windows_path(&studio.executable, "Roblox Studio executable")
	}
	#[cfg(not(target_os = "linux"))]
	{
		Ok(studio.executable.to_string_lossy().into_owned())
	}
}

pub(crate) fn requested_virtual_desktop_name(configured: &str) -> Option<&str> {
	let name = configured.trim();
	(!name.is_empty()).then_some(name)
}

fn resolve_requested_virtual_desktop(configured: &str) -> Result<Option<VirtualDesktopTarget>> {
	requested_virtual_desktop_name(configured)
		.map(resolve_virtual_desktop)
		.transpose()
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn virtual_desktop_lookup_script(name: &str) -> String {
	let encoded_name = BASE64_STANDARD.encode(name.as_bytes());
	format!(
		r#"
$ErrorActionPreference = 'Stop'
$name = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_name}'))
$root = 'Registry::HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops\Desktops'
$desktops = @(Get-ChildItem -LiteralPath $root -ErrorAction Stop | ForEach-Object {{
    $desktopName = (Get-ItemProperty -LiteralPath $_.PSPath -Name Name -ErrorAction SilentlyContinue).Name
    if (-not [string]::IsNullOrEmpty([string]$desktopName)) {{
        [PSCustomObject]@{{ Id = $_.PSChildName; Name = [string]$desktopName }}
    }}
}})
$matches = @($desktops | Where-Object {{ [string]::Equals($_.Name, $name, [StringComparison]::OrdinalIgnoreCase) }})
if ($matches.Count -eq 0) {{
    $available = @($desktops | ForEach-Object {{ $_.Name }}) -join ', '
    if ([string]::IsNullOrEmpty($available)) {{ $available = '(none)' }}
    throw "Windows virtual desktop '$name' was not found. Named desktops: $available"
}}
if ($matches.Count -gt 1) {{ throw "Windows virtual desktop name '$name' is ambiguous" }}
[Guid]::Parse($matches[0].Id).ToString('D')
"#
	)
}

fn resolve_virtual_desktop(name: &str) -> Result<VirtualDesktopTarget> {
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let script = virtual_desktop_lookup_script(name);
		let output = powershell_command()?
			.args(["-NoProfile", "-NonInteractive", "-Command", &script])
			.output()
			.context("failed to inspect Windows virtual desktops")?;
		ensure!(
			output.status.success(),
			"failed to resolve Windows virtual desktop {name:?}: {}",
			String::from_utf8_lossy(&output.stderr).trim()
		);
		let id = String::from_utf8(output.stdout)?.trim().to_owned();
		let id = uuid::Uuid::parse_str(&id)
			.with_context(|| format!("Windows returned an invalid identifier for virtual desktop {name:?}"))?
			.hyphenated()
			.to_string();
		Ok(VirtualDesktopTarget {
			name: name.to_owned(),
			id,
		})
	}

	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	{
		let _ = name;
		anyhow::bail!("studio_desktop is supported only when Carbon runs on Windows or WSL")
	}
}

// Windows' public IVirtualDesktopManager API rejects windows owned by another
// process. These minimal shell interfaces are the Windows 11 24H2+ layout used
// to move an exact external application view without switching desktops.
// Interface layout reference: https://github.com/MScholtes/VirtualDesktop
#[cfg(any(target_os = "linux", target_os = "windows"))]
const WINDOWS_VIRTUAL_DESKTOP_INTEROP: &str = r#"using System;
using System.Runtime.InteropServices;

[ComImport, Guid("372E1D3B-38D3-42E4-A15B-8AB2B178F513"), InterfaceType(ComInterfaceType.InterfaceIsIInspectable)]
interface IApplicationView {}

[ComImport, Guid("1841C6D7-4F9D-42C0-AF41-8747538F10E5"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IApplicationViewCollection
{
    int GetViews(out IntPtr array);
    int GetViewsByZOrder(out IntPtr array);
    int GetViewsByAppUserModelId(string id, out IntPtr array);
    [PreserveSig] int GetViewForHwnd(IntPtr hwnd, out IApplicationView view);
}

[ComImport, Guid("3F07F4BE-B107-441A-AF0F-39D82529072C"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IVirtualDesktop
{
    [return: MarshalAs(UnmanagedType.Bool)]
    bool IsViewVisible(IApplicationView view);
    Guid GetId();
}

[ComImport, Guid("53F5CA0B-158F-4124-900C-057158060B27"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IVirtualDesktopManagerInternal
{
    int GetCount();
    void MoveViewToDesktop(IApplicationView view, IVirtualDesktop desktop);
    bool CanViewMoveDesktops(IApplicationView view);
    IVirtualDesktop GetCurrentDesktop();
    void GetDesktops(out IntPtr desktops);
    [PreserveSig] int GetAdjacentDesktop(IVirtualDesktop from, int direction, out IVirtualDesktop desktop);
    void SwitchDesktop(IVirtualDesktop desktop);
    void SwitchDesktopAndMoveForegroundView(IVirtualDesktop desktop);
    IVirtualDesktop CreateDesktop();
    void MoveDesktop(IVirtualDesktop desktop, int index);
    void RemoveDesktop(IVirtualDesktop desktop, IVirtualDesktop fallback);
    IVirtualDesktop FindDesktop(ref Guid desktopId);
}

[ComImport, Guid("6D5140C1-7436-11CE-8034-00AA006009FA"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IServiceProvider10
{
    [return: MarshalAs(UnmanagedType.IUnknown)]
    object QueryService(ref Guid service, ref Guid interfaceId);
}

[ComImport, Guid("A5CD92FF-29BE-454C-8D04-D82879FB3F1B"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IVirtualDesktopManager
{
    [PreserveSig] int IsWindowOnCurrentVirtualDesktop(IntPtr topLevelWindow, out int onCurrentDesktop);
    [PreserveSig] int GetWindowDesktopId(IntPtr topLevelWindow, out Guid desktopId);
    [PreserveSig] int MoveWindowToDesktop(IntPtr topLevelWindow, ref Guid desktopId);
}

[ComImport, Guid("AA509086-5CA9-4C25-8F95-589D3C07B48A")]
class VirtualDesktopManager {}

public static class CarbonVirtualDesktopInterop
{
	const int TypeElementNotFound = unchecked((int)0x8002802B);

	[StructLayout(LayoutKind.Sequential)]
	struct FlashInfo
	{
		public UInt32 Size;
		public IntPtr Window;
		public UInt32 Flags;
		public UInt32 Count;
		public UInt32 Timeout;
	}

	delegate bool EnumWindowsCallback(IntPtr window, IntPtr parameter);

	[DllImport("user32.dll")]
	static extern bool EnumWindows(EnumWindowsCallback callback, IntPtr parameter);

	[DllImport("user32.dll")]
	static extern UInt32 GetWindowThreadProcessId(IntPtr window, out UInt32 processId);

	[DllImport("user32.dll")]
	static extern bool FlashWindowEx(ref FlashInfo info);

    static readonly Guid ImmersiveShell = new Guid("C2F03A33-21F5-47FA-B4BB-156362A2F239");
    static readonly Guid ManagerService = new Guid("C5E0CDCA-7B6E-41B2-9FC4-D93975CC467B");

    static void GetServices(out IVirtualDesktopManagerInternal manager, out IApplicationViewCollection views)
    {
        var shell = (IServiceProvider10)Activator.CreateInstance(Type.GetTypeFromCLSID(ImmersiveShell));
        var managerService = ManagerService;
        var managerInterface = typeof(IVirtualDesktopManagerInternal).GUID;
        var viewsInterface = typeof(IApplicationViewCollection).GUID;
        manager = (IVirtualDesktopManagerInternal)shell.QueryService(ref managerService, ref managerInterface);
        views = (IApplicationViewCollection)shell.QueryService(ref viewsInterface, ref viewsInterface);
    }

    public static bool TryMoveWindow(IntPtr hwnd, Guid desktopId)
    {
        IVirtualDesktopManagerInternal manager;
        IApplicationViewCollection views;
        GetServices(out manager, out views);

        var desktop = manager.FindDesktop(ref desktopId);
        if (desktop == null) throw new InvalidOperationException("Windows virtual desktop no longer exists");

        IApplicationView view;
        var result = views.GetViewForHwnd(hwnd, out view);
        if (result == TypeElementNotFound) return false;
        if (result != 0) Marshal.ThrowExceptionForHR(result);

        try
        {
            manager.MoveViewToDesktop(view, desktop);
        }
        catch (COMException error)
        {
            if (error.HResult == TypeElementNotFound) return false;
            throw;
        }

        var publicManager = (IVirtualDesktopManager)new VirtualDesktopManager();
        Guid actualDesktopId;
        result = publicManager.GetWindowDesktopId(hwnd, out actualDesktopId);
        if (result == TypeElementNotFound) return false;
        if (result != 0) Marshal.ThrowExceptionForHR(result);
        return actualDesktopId == desktopId;
    }

    public static void MoveWindow(IntPtr hwnd, Guid desktopId)
    {
        IVirtualDesktopManagerInternal manager;
        IApplicationViewCollection views;
        GetServices(out manager, out views);

        IApplicationView view;
        var result = views.GetViewForHwnd(hwnd, out view);
        if (result != 0) Marshal.ThrowExceptionForHR(result);

        var desktop = manager.FindDesktop(ref desktopId);
        if (desktop == null) throw new InvalidOperationException("Windows virtual desktop no longer exists");
        manager.MoveViewToDesktop(view, desktop);
    }

    public static Guid GetWindowDesktopId(IntPtr hwnd)
    {
        var manager = (IVirtualDesktopManager)new VirtualDesktopManager();
        Guid desktopId;
        var result = manager.GetWindowDesktopId(hwnd, out desktopId);
        if (result != 0) Marshal.ThrowExceptionForHR(result);
        return desktopId;
    }

    public static Guid GetCurrentDesktopId()
    {
        IVirtualDesktopManagerInternal manager;
        IApplicationViewCollection views;
        GetServices(out manager, out views);
        var desktop = manager.GetCurrentDesktop();
        if (desktop == null) throw new InvalidOperationException("Windows did not report the active virtual desktop");
        return desktop.GetId();
    }

	public static int StopFlashingForProcess(UInt32 processId)
	{
		var windows = 0;
		EnumWindows(delegate(IntPtr window, IntPtr parameter)
		{
			UInt32 windowProcessId;
			GetWindowThreadProcessId(window, out windowProcessId);
			if (windowProcessId != processId) return true;

			var info = new FlashInfo
			{
				Size = (UInt32)Marshal.SizeOf(typeof(FlashInfo)),
				Window = window,
				Flags = 0,
				Count = 0,
				Timeout = 0,
			};
			FlashWindowEx(ref info);
			windows++;
			return true;
		}, IntPtr.Zero);
		return windows;
	}
}
"#;

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn require_process_script(process_id: u32, executable: &str, creation_filetime: u64) -> String {
	let encoded = BASE64_STANDARD.encode(executable.as_bytes());
	format!(
		r#"
$expected = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))
$process = Get-Process -Id {process_id} -ErrorAction SilentlyContinue
if ($null -eq $process) {{ throw 'Roblox Studio process is no longer running' }}
$process.Refresh()
if (-not [string]::Equals($process.Path, $expected, [StringComparison]::OrdinalIgnoreCase)) {{ throw 'Roblox Studio process path no longer matches' }}
if ($process.StartTime.ToUniversalTime().ToFileTimeUtc() -ne {creation_filetime}) {{ throw 'Roblox Studio process creation time no longer matches' }}
"#
	)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn virtual_desktop_move_script(process_id: u32, executable: &str, creation_filetime: u64, desktop_id: &str) -> String {
	let validation = require_process_script(process_id, executable, creation_filetime);
	let encoded_id = BASE64_STANDARD.encode(desktop_id.as_bytes());
	format!(
		r#"
$ErrorActionPreference = 'Stop'
{validation}
$desktopIdText = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_id}'))
$desktopId = [Guid]::ParseExact($desktopIdText, 'D')
if ([Environment]::OSVersion.Version.Build -lt 26100) {{ throw 'studio_desktop requires Windows 11 24H2 or newer' }}
Add-Type -TypeDefinition @'
{interop}
'@
$moved = $false
for ($attempt = 0; $attempt -lt 300; $attempt++) {{
    if ($process.HasExited) {{ throw 'Roblox Studio exited before its window could be moved' }}
    $process.Refresh()
    $window = $process.MainWindowHandle
    if ($window -ne [IntPtr]::Zero -and [CarbonVirtualDesktopInterop]::TryMoveWindow($window, $desktopId)) {{
        $moved = $true
        break
    }}
    Start-Sleep -Milliseconds 100
}}
if (-not $moved) {{ throw 'Roblox Studio application view was not ready within 30 seconds' }}
"#,
		interop = WINDOWS_VIRTUAL_DESKTOP_INTEROP,
	)
}

fn move_process_to_virtual_desktop(
	process_id: u32,
	executable: &str,
	creation_filetime: u64,
	desktop: &VirtualDesktopTarget,
) -> Result<()> {
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let script = virtual_desktop_move_script(process_id, executable, creation_filetime, &desktop.id);
		let output = powershell_command()?
			.args(["-Sta", "-NoProfile", "-NonInteractive", "-Command", &script])
			.output()
			.context("failed to invoke Windows virtual desktop placement")?;
		ensure!(
			output.status.success(),
			"failed to move Roblox Studio to Windows virtual desktop {:?}: {}",
			desktop.name,
			String::from_utf8_lossy(&output.stderr).trim()
		);
		Ok(())
	}

	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	{
		let _ = (process_id, executable, creation_filetime, desktop);
		anyhow::bail!("studio_desktop is supported only when Carbon runs on Windows or WSL")
	}
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn install_windows_helper(stem: &str, extension: &str, contents: &[u8]) -> Result<PathBuf> {
	let digest = blake3::hash(contents).to_hex().to_string();
	let directory = util::get_carbon_dir()?.join("windows");
	fs::create_dir_all(&directory).with_context(|| {
		format!(
			"failed to create Carbon Windows helper directory {}",
			directory.display()
		)
	})?;
	let path = directory.join(format!("{stem}-{}.{}", &digest[..16], extension));
	if !path.exists() {
		let temporary = directory.join(format!(".{stem}-{}.tmp", uuid::Uuid::new_v4().simple()));
		fs::write(&temporary, contents)
			.with_context(|| format!("failed to stage Carbon Windows helper {}", temporary.display()))?;
		if let Err(error) = fs::rename(&temporary, &path) {
			if !path.exists() {
				let _ = fs::remove_file(&temporary);
				return Err(error)
					.with_context(|| format!("failed to install Carbon Windows helper {}", path.display()));
			}
			let _ = fs::remove_file(&temporary);
		}
	}
	let installed =
		fs::read(&path).with_context(|| format!("failed to verify Carbon Windows helper {}", path.display()))?;
	ensure!(
		installed == contents,
		"Carbon Windows helper at {} does not match this Carbon build",
		path.display()
	);
	Ok(path)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn install_studio_audio_guard_script() -> Result<PathBuf> {
	install_windows_helper("studio-audio-guard", "ps1", STUDIO_AUDIO_GUARD_SCRIPT.as_bytes())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn install_studio_window_guard_assets() -> Result<(PathBuf, PathBuf)> {
	let script = install_windows_helper("studio-window-guard", "ps1", STUDIO_WINDOW_GUARD_SCRIPT.as_bytes())?;
	let hook = install_windows_helper("studio-window-guard-hook", "dll", STUDIO_WINDOW_GUARD_HOOK)?;
	Ok((script, hook))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn native_windows_helper_path(path: &Path) -> Result<String> {
	#[cfg(target_os = "linux")]
	{
		windows_path(path, "Carbon Windows helper")
	}
	#[cfg(target_os = "windows")]
	{
		Ok(path.to_string_lossy().into_owned())
	}
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn studio_audio_guard_arguments(
	script_path: &str,
	process: &StudioProcessIdentity,
	mode: &str,
	policy: StudioAudioPolicy,
	connect_timeout: Duration,
) -> Vec<String> {
	vec![
		"-Mta".to_owned(),
		"-NoProfile".to_owned(),
		"-NonInteractive".to_owned(),
		"-ExecutionPolicy".to_owned(),
		"Bypass".to_owned(),
		"-File".to_owned(),
		script_path.to_owned(),
		"-Mode".to_owned(),
		mode.to_owned(),
		"-TargetProcessId".to_owned(),
		process.process_id.to_string(),
		"-ExecutableBase64".to_owned(),
		BASE64_STANDARD.encode(process.studio_executable.as_bytes()),
		"-CreationFileTime".to_owned(),
		process.creation_filetime.to_string(),
		"-Policy".to_owned(),
		policy.as_str().to_owned(),
		"-ConnectTimeoutMilliseconds".to_owned(),
		connect_timeout.as_millis().min(i32::MAX as u128).to_string(),
	]
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn invoke_studio_audio_guard(
	script_path: &str,
	process: &StudioProcessIdentity,
	policy: StudioAudioPolicy,
	connect_timeout: Duration,
) -> Result<StudioAudioPolicyReport> {
	let arguments = studio_audio_guard_arguments(script_path, process, "command", policy, connect_timeout);
	let output = powershell_command()?
		.args(arguments)
		.output()
		.context("failed to invoke the Carbon Studio audio guard")?;
	ensure!(
		output.status.success(),
		"Carbon Studio audio guard rejected the {} policy for PID {}: {}",
		policy.as_str(),
		process.process_id,
		String::from_utf8_lossy(&output.stderr).trim()
	);
	let stdout = String::from_utf8(output.stdout).context("Carbon Studio audio guard returned non-UTF-8 output")?;
	serde_json::from_str(stdout.trim()).context("Carbon Studio audio guard returned an invalid policy acknowledgement")
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn spawn_studio_audio_guard(
	script_path: &str,
	process: &StudioProcessIdentity,
	policy: StudioAudioPolicy,
) -> Result<()> {
	let arguments = studio_audio_guard_arguments(script_path, process, "spawn", policy, Duration::from_secs(10));
	let output = powershell_command()?
		.args(arguments)
		.output()
		.context("failed to start the persistent Carbon Studio audio guard")?;
	ensure!(
		output.status.success(),
		"failed to detach the persistent Carbon Studio audio guard for PID {}: {}",
		process.process_id,
		String::from_utf8_lossy(&output.stderr).trim()
	);
	Ok(())
}

fn set_studio_audio_policy(
	process: &StudioProcessIdentity,
	policy: StudioAudioPolicy,
) -> Result<StudioAudioPolicyReport> {
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let script = install_studio_audio_guard_script()?;
		let script = native_windows_helper_path(&script)?;
		if let Ok(report) = invoke_studio_audio_guard(&script, process, policy, Duration::from_millis(250)) {
			return verify_studio_audio_policy_report(process, policy, report);
		}
		spawn_studio_audio_guard(&script, process, policy)?;
		let report =
			invoke_studio_audio_guard(&script, process, policy, Duration::from_secs(10)).with_context(|| {
				format!(
					"failed to make Roblox Studio PID {} audio {}",
					process.process_id,
					policy.as_str()
				)
			})?;
		verify_studio_audio_policy_report(process, policy, report)
	}

	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	{
		let _ = (process, policy);
		anyhow::bail!("parked Studio audio is supported only when Carbon runs on Windows or WSL")
	}
}

fn verify_studio_audio_policy_report(
	process: &StudioProcessIdentity,
	policy: StudioAudioPolicy,
	report: StudioAudioPolicyReport,
) -> Result<StudioAudioPolicyReport> {
	ensure!(
		report.failed_sessions == 0,
		"Carbon Studio audio guard could not apply the {} policy to {} session(s) for PID {}",
		policy.as_str(),
		report.failed_sessions,
		process.process_id
	);
	ensure!(
		report.remaining_mismatched_sessions == 0,
		"Carbon Studio audio guard left {} session(s) outside the {} policy for PID {}",
		report.remaining_mismatched_sessions,
		policy.as_str(),
		process.process_id
	);
	Ok(report)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn studio_window_guard_arguments(
	script_path: &str,
	hook_path: &str,
	process: &StudioProcessIdentity,
	mode: &str,
	policy: StudioWindowPolicy,
	connect_timeout: Duration,
) -> Vec<String> {
	vec![
		"-Sta".to_owned(),
		"-NoProfile".to_owned(),
		"-NonInteractive".to_owned(),
		"-ExecutionPolicy".to_owned(),
		"Bypass".to_owned(),
		"-File".to_owned(),
		script_path.to_owned(),
		"-Mode".to_owned(),
		mode.to_owned(),
		"-TargetProcessId".to_owned(),
		process.process_id.to_string(),
		"-ExecutableBase64".to_owned(),
		BASE64_STANDARD.encode(process.studio_executable.as_bytes()),
		"-CreationFileTime".to_owned(),
		process.creation_filetime.to_string(),
		"-Policy".to_owned(),
		policy.as_str().to_owned(),
		"-HookLibrary".to_owned(),
		hook_path.to_owned(),
		"-ConnectTimeoutMilliseconds".to_owned(),
		connect_timeout.as_millis().min(i32::MAX as u128).to_string(),
	]
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn invoke_studio_window_guard(
	script_path: &str,
	hook_path: &str,
	process: &StudioProcessIdentity,
	policy: StudioWindowPolicy,
	connect_timeout: Duration,
) -> Result<StudioWindowPolicyReport> {
	let arguments = studio_window_guard_arguments(script_path, hook_path, process, "command", policy, connect_timeout);
	let output = powershell_command()?
		.args(arguments)
		.output()
		.context("failed to invoke the Carbon Studio window guard")?;
	ensure!(
		output.status.success(),
		"Carbon Studio window guard rejected the {} policy for PID {}: {}",
		policy.as_str(),
		process.process_id,
		String::from_utf8_lossy(&output.stderr).trim()
	);
	let stdout = String::from_utf8(output.stdout).context("Carbon Studio window guard returned non-UTF-8 output")?;
	serde_json::from_str(stdout.trim()).context("Carbon Studio window guard returned an invalid policy acknowledgement")
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn spawn_studio_window_guard(
	script_path: &str,
	hook_path: &str,
	process: &StudioProcessIdentity,
	policy: StudioWindowPolicy,
) -> Result<()> {
	let arguments = studio_window_guard_arguments(
		script_path,
		hook_path,
		process,
		"spawn",
		policy,
		Duration::from_secs(10),
	);
	let output = powershell_command()?
		.args(arguments)
		.output()
		.context("failed to start the persistent Carbon Studio window guard")?;
	ensure!(
		output.status.success(),
		"failed to detach the persistent Carbon Studio window guard for PID {}: {}",
		process.process_id,
		String::from_utf8_lossy(&output.stderr).trim()
	);
	Ok(())
}

fn set_studio_window_policy(
	process: &StudioProcessIdentity,
	policy: StudioWindowPolicy,
) -> Result<StudioWindowPolicyReport> {
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let (script, hook) = install_studio_window_guard_assets()?;
		let script = native_windows_helper_path(&script)?;
		let hook = native_windows_helper_path(&hook)?;
		let report = match invoke_studio_window_guard(&script, &hook, process, policy, Duration::from_millis(250)) {
			Ok(report) => report,
			Err(_) => {
				spawn_studio_window_guard(&script, &hook, process, policy)?;
				invoke_studio_window_guard(&script, &hook, process, policy, Duration::from_secs(10)).with_context(
					|| {
						format!(
							"failed to make Roblox Studio PID {} window policy {}",
							process.process_id,
							policy.as_str()
						)
					},
				)?
			}
		};
		Ok(report)
	}

	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	{
		let _ = (process, policy);
		anyhow::bail!("parked Studio window guarding is supported only when Carbon runs on Windows or WSL")
	}
}

pub(crate) fn set_studio_parking_policy(
	process: &StudioProcessIdentity,
	policy: StudioParkingPolicy,
) -> Result<StudioParkingPolicyReport> {
	match policy {
		StudioParkingPolicy::Parked => {
			let audio = set_studio_audio_policy(process, StudioAudioPolicy::Parked)
				.context("failed to enforce parked Studio audio")?;
			let window = set_studio_window_policy(process, StudioWindowPolicy::Parked)
				.context("failed to guard parked Studio window activation after muting it")?;
			Ok(StudioParkingPolicyReport {
				audio,
				guarded_threads: window.guarded_threads,
			})
		}
	}
}

#[cfg(target_os = "linux")]
fn wine_launch_process(
	host: &crate::studio_wine::WineHost,
	path: Option<&Path>,
	studio: &StudioInfo,
) -> Result<(u32, String, u64)> {
	let mut arguments = Vec::new();
	if let Some(path) = path {
		let place =
			fs::canonicalize(path).with_context(|| format!("Studio place does not exist: {}", path.display()))?;
		arguments.extend(["--task", "EditFile", "--localPlaceFile"].map(std::ffi::OsString::from));
		arguments.push(crate::studio_wine::wine_path(&place)?.into());
	}
	let (process_id, creation_filetime) = host.launch(&studio.executable, &arguments)?;
	Ok((
		process_id,
		studio.executable.to_string_lossy().into_owned(),
		creation_filetime,
	))
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn launch_process(path: Option<&Path>, studio: &StudioInfo) -> Result<(u32, String, u64)> {
	#[cfg(target_os = "linux")]
	if let Some(host) = wine_host()? {
		return wine_launch_process(host, path, studio);
	}
	#[cfg(target_os = "linux")]
	let executable = windows_path(&studio.executable, "Roblox Studio executable")?;
	#[cfg(target_os = "windows")]
	let executable = studio.executable.to_string_lossy().into_owned();
	#[cfg(target_os = "linux")]
	let place = path.map(|path| windows_path(path, "Studio place")).transpose()?;
	#[cfg(target_os = "windows")]
	let place = path.map(|path| path.to_string_lossy().into_owned());
	let encoded_executable = BASE64_STANDARD.encode(executable.as_bytes());
	let encoded_place = BASE64_STANDARD.encode(place.as_deref().unwrap_or("").as_bytes());
	let script = format!(
		r#"
$studio = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_executable}'))
$place = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_place}'))
if ([string]::IsNullOrEmpty($place)) {{
    $process = Start-Process -FilePath $studio -PassThru
}} else {{
    $quotedPlace = '"' + $place + '"'
    $process = Start-Process -FilePath $studio -ArgumentList @('--task', 'EditFile', '--localPlaceFile', $quotedPlace) -PassThru
}}
$process.WaitForInputIdle(30000) | Out-Null
$process.Refresh()
Write-Output ($process.Id.ToString() + [char]9 + $process.StartTime.ToUniversalTime().ToFileTimeUtc().ToString())
"#
	);
	let output = powershell_command()?
		.args(["-NoProfile", "-NonInteractive", "-Command", &script])
		.output()
		.context("failed to launch Roblox Studio")?;
	ensure!(
		output.status.success(),
		"Roblox Studio launch failed: {}",
		String::from_utf8_lossy(&output.stderr).trim()
	);
	let stdout = String::from_utf8(output.stdout)?;
	let mut fields = stdout.trim().split('\t');
	let process_id = fields
		.next()
		.context("Studio launch omitted its process ID")?
		.parse()
		.context("Studio launch returned an invalid process ID")?;
	let creation_filetime = fields
		.next()
		.context("Studio launch omitted its process creation time")?
		.parse()
		.context("Studio launch returned an invalid process creation time")?;
	Ok((process_id, executable, creation_filetime))
}

#[cfg(target_os = "macos")]
fn launch_process(path: Option<&Path>, studio: &StudioInfo) -> Result<(u32, String, u64)> {
	let mut command = Command::new(&studio.executable);
	if let Some(path) = path {
		command.arg("--task").arg("EditFile").arg("--localPlaceFile").arg(path);
	}
	let child = command
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()?;
	Ok((child.id(), studio.executable.to_string_lossy().into_owned(), 0))
}

pub fn launch(path: Option<PathBuf>, desktop_name: &str) -> Result<Option<u32>> {
	let desktop = resolve_requested_virtual_desktop(desktop_name)?;
	let _plugin = ensure_plugin()?;
	let studio = get_studio_info()?;
	let (process_id, studio_executable, creation_filetime) = launch_process(path.as_deref(), &studio)?;
	if let Some(desktop) = desktop.as_ref() {
		let process = StudioProcessIdentity {
			process_id,
			studio_executable: studio_executable.clone(),
			creation_filetime,
		};
		if let Err(error) = set_studio_parking_policy(&process, StudioParkingPolicy::Parked) {
			return match terminate_process(process_id, &studio_executable, creation_filetime) {
				Ok(()) => Err(error.context("Studio parking guard failed; exact-process cleanup completed")),
				Err(cleanup_error) => Err(error.context(format!(
					"Studio parking guard failed and exact-process cleanup also failed: {cleanup_error:#}"
				))),
			};
		}
		if let Err(error) = move_process_to_virtual_desktop(process_id, &studio_executable, creation_filetime, desktop)
		{
			return match terminate_process(process_id, &studio_executable, creation_filetime) {
				Ok(()) => Err(error.context("Studio desktop placement failed; exact-process cleanup completed")),
				Err(cleanup_error) => Err(error.context(format!(
					"Studio desktop placement failed and exact-process cleanup also failed: {cleanup_error:#}"
				))),
			};
		}
		crate::carbon_info!("Moved Roblox Studio to Windows desktop {:?}", desktop.name);
	}
	Ok(Some(process_id))
}

pub fn launch_managed(path: PathBuf, _studio_dir: &Path, desktop_name: &str) -> Result<ManagedStudio> {
	let desktop = resolve_requested_virtual_desktop(desktop_name)?;
	let installation = ensure_plugin()?;
	let studio = get_studio_info()?;
	let studio_executable = broker_studio_executable(&studio)?;
	let process_environment = studio_process_environment()?;
	let lifecycle = discover_mcp_lifecycle()?;
	let launch = lifecycle.launch(&path, &studio_executable, process_environment.as_ref())?;
	if desktop.is_some() {
		let process = StudioProcessIdentity {
			process_id: launch.process_id,
			studio_executable: studio_executable.clone(),
			creation_filetime: launch.creation_filetime,
		};
		if let Err(error) = set_studio_parking_policy(&process, StudioParkingPolicy::Parked) {
			return match close_managed_launch(&launch, &studio_executable) {
				Ok(()) => Err(error.context("managed Studio parking guard failed; cleanup completed")),
				Err(cleanup_error) => Err(error.context(format!(
					"managed Studio parking guard failed and cleanup also failed: {cleanup_error:#}"
				))),
			};
		}
	}
	authorize_managed_launch(&launch)?;
	if let Some(desktop) = desktop.as_ref() {
		if let Err(error) =
			move_process_to_virtual_desktop(launch.process_id, &studio_executable, launch.creation_filetime, desktop)
		{
			return match close_managed_launch(&launch, &studio_executable) {
				Ok(()) => Err(error.context("managed Studio desktop placement failed; cleanup completed")),
				Err(cleanup_error) => Err(error.context(format!(
					"managed Studio desktop placement failed and cleanup also failed: {cleanup_error:#}"
				))),
			};
		}
		crate::carbon_info!("Moved Roblox Studio to Windows desktop {:?}", desktop.name);
	}
	Ok(ManagedStudio {
		launch,
		studio_executable,
		startup_guard: Arc::new(Mutex::new(Some(installation))),
		exit_confirmed: Arc::new(AtomicBool::new(false)),
	})
}

/// Run a read-only PowerShell observer and return its answer, or `None` when
/// `abandon` gave up on it first. Only the observer is ever stopped, never the
/// Studio process it observes.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn observe_processes(script: &str, mut abandon: impl FnMut() -> bool) -> Result<Option<String>> {
	let mut observer = powershell_command()?
		.args(["-NoProfile", "-NonInteractive", "-Command", script])
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.context("failed to look up the Studio process")?;
	while observer.try_wait()?.is_none() {
		if abandon() {
			let _ = observer.kill();
			let _ = observer.wait();
			return Ok(None);
		}
		thread::sleep(PROCESS_OBSERVER_POLL_INTERVAL);
	}
	let output = observer.wait_with_output()?;
	ensure!(
		output.status.success(),
		"Studio process lookup failed: {}",
		output.status
	);
	Ok(Some(String::from_utf8_lossy(&output.stdout).trim().to_owned()))
}

/// A lookup that answers without waiting for a process. Interop can itself be
/// unavailable, so bound it.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn look_up_processes(script: &str, timeout: Duration) -> Result<String> {
	let deadline = Instant::now() + timeout;
	observe_processes(script, || Instant::now() >= deadline)?.context("Studio process lookup timed out")
}

/// On WSL the PID belongs to Windows, not to the Linux PID namespace.
/// A reused PID also means the original process is gone. Never interpret an
/// access error, missing interop, or a malformed reply as proof of exit.
fn managed_process_exited(process_id: u32, creation_filetime: u64) -> Result<bool> {
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		return crate::studio_wine::managed_process_exited(process_id, creation_filetime);
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let script = format!(
			r#"
$ErrorActionPreference = 'Stop'
try {{ $process = [Diagnostics.Process]::GetProcessById({process_id}) }}
catch [ArgumentException] {{ 'exited'; exit 0 }}
if ($process.HasExited -or $process.StartTime.ToFileTimeUtc() -ne {creation_filetime}) {{
    'exited'
}} else {{
    'running'
}}
"#
		);
		match look_up_processes(&script, PROCESS_EXIT_PROBE_TIMEOUT)?.as_str() {
			"exited" => Ok(true),
			"running" => Ok(false),
			_ => anyhow::bail!("unexpected Studio process lookup response"),
		}
	}
	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	{
		let _ = (process_id, creation_filetime);
		Ok(false)
	}
}

/// Block until this exact process has exited. Returns false when `abandon`
/// gave up first. As with any other lookup, a failure is not proof of exit.
pub(crate) fn wait_for_exit(process: StudioProcess, mut abandon: impl FnMut() -> bool) -> Result<bool> {
	let StudioProcess {
		process_id,
		creation_filetime,
	} = process;
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		return crate::studio_wine::wait_for_exit(process_id, creation_filetime, abandon);
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let script = format!(
			r#"
$ErrorActionPreference = 'Stop'
try {{ $process = [Diagnostics.Process]::GetProcessById({process_id}) }}
catch [ArgumentException] {{ 'exited'; exit 0 }}
if (-not $process.HasExited -and $process.StartTime.ToFileTimeUtc() -eq {creation_filetime}) {{
    $process.WaitForExit()
}}
'exited'
"#
		);
		match observe_processes(&script, &mut abandon)?.as_deref() {
			None => Ok(false),
			Some("exited") => Ok(true),
			Some(_) => anyhow::bail!("unexpected Studio process lookup response"),
		}
	}
	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	{
		let _ = (process_id, creation_filetime, &mut abandon);
		anyhow::bail!("watching Studio exit is unsupported on this platform")
	}
}

/// Find the Studio that was started on the served place, or the Studio
/// installer that will reopen it there: an update passes the place along on
/// every command line until the new build has it open. The local tests Studio
/// starts for a quick save name the place too, but hold no edits.
pub(crate) fn find_studio_with_place(place_file_name: &str) -> Result<Option<StudioProcess>> {
	ensure!(!place_file_name.is_empty(), "the served place has no file name");
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		return crate::studio_wine::find_studio_with_place(place_file_name);
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let answer = look_up_processes(&studio_with_place_script(place_file_name), PLACE_LOOKUP_TIMEOUT)?;
		if answer.is_empty() {
			return Ok(None);
		}
		let (process_id, creation_filetime) = answer
			.split_once('\t')
			.with_context(|| format!("unexpected Studio process: {answer}"))?;
		Ok(Some(StudioProcess {
			process_id: process_id.parse().context("invalid Studio PID")?,
			creation_filetime: creation_filetime.parse().context("invalid Studio creation time")?,
		}))
	}
	#[cfg(not(any(target_os = "linux", target_os = "windows")))]
	anyhow::bail!("finding the Studio that has a place open is unsupported on this platform")
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn studio_with_place_script(place_file_name: &str) -> String {
	let encoded_place = BASE64_STANDARD.encode(place_file_name.as_bytes());
	// WMI truncates the creation time, so read it from the process itself. That
	// fails when the process exits meanwhile, which leaves the lookup
	// inconclusive: it may just have passed the place on.
	format!(
		r#"
$ErrorActionPreference = 'Stop'
$place = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_place}'))
foreach ($candidate in Get-CimInstance Win32_Process -Filter "Name LIKE 'RobloxStudio%'") {{
    $commandLine = [string]$candidate.CommandLine
    if ($commandLine.IndexOf($place, [StringComparison]::OrdinalIgnoreCase) -lt 0) {{ continue }}
    if ($commandLine -match '(^|\s)--?task\s+(StartServer|StartClient)(\s|$)') {{ continue }}
    $process = [Diagnostics.Process]::GetProcessById($candidate.ProcessId)
    "$($process.Id)`t$($process.StartTime.ToFileTimeUtc())"
    exit 0
}}
"#
	)
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn validate_process_script(process_id: u32, executable: &str, creation_filetime: u64) -> String {
	let encoded = BASE64_STANDARD.encode(executable.as_bytes());
	format!(
		r#"
$expected = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))
$process = Get-Process -Id {process_id} -ErrorAction SilentlyContinue
if ($null -eq $process) {{ exit 0 }}
$process.Refresh()
if (-not [string]::Equals($process.Path, $expected, [StringComparison]::OrdinalIgnoreCase)) {{ exit 3 }}
if ($process.StartTime.ToUniversalTime().ToFileTimeUtc() -ne {creation_filetime}) {{ exit 3 }}
"#
	)
}

/// Count the local test server, and any test clients it started, that Studio
/// launched for a quick save of `studio` and that are still running. Only
/// processes created at or after `since` count, so an earlier user-started test
/// is ignored. Nothing is stopped: a test process stopped while it signs in can
/// revoke the credential every Studio on the host shares.
pub(crate) fn count_quick_save_test_sessions(
	studio: &StudioProcessIdentity,
	place_file_name: &str,
	since: std::time::SystemTime,
) -> Result<usize> {
	let since_filetime = crate::quick_save::filetime(since);
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		// Wine detaches child processes from their Linux parent, so the test
		// session is identified by its task and the served place it launched from.
		return crate::studio_wine::count_quick_save_test_sessions(place_file_name, since_filetime);
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let _ = place_file_name;
		let script = quick_save_test_session_script(studio, since_filetime);
		let output = powershell_command()?
			.args(["-NoProfile", "-NonInteractive", "-Command", &script])
			.output()
			.context("failed to list the Studio quick-save test processes")?;
		ensure!(
			output.status.success(),
			"listing the Studio quick-save test processes failed: {}",
			String::from_utf8_lossy(&output.stderr).trim()
		);
		let running = String::from_utf8_lossy(&output.stdout);
		let running = running.trim();
		return if running.is_empty() {
			Ok(0)
		} else {
			running
				.parse()
				.with_context(|| format!("unexpected quick-save test process count: {running}"))
		};
	}
	#[allow(unreachable_code)]
	{
		let _ = (studio, place_file_name, since_filetime);
		anyhow::bail!("watching Studio quick-save test sessions is unsupported on this platform")
	}
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn quick_save_test_session_script(studio: &StudioProcessIdentity, since_filetime: u64) -> String {
	let executable_name = studio
		.studio_executable
		.rsplit(['\\', '/'])
		.next()
		.unwrap_or(&studio.studio_executable);
	let encoded_name = BASE64_STANDARD.encode(executable_name.as_bytes());
	let process_id = studio.process_id;
	format!(
		r#"
{validation}
$name = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded_name}'))
$since = [DateTime]::FromFileTimeUtc({since_filetime})
function Get-CarbonTestSession([uint32]$parent, [string]$task) {{
	$pattern = '(^|\s)-task\s+' + $task + '(\s|$)'
	@(Get-CimInstance Win32_Process -Filter "ParentProcessId = $parent" | Where-Object {{
		[string]::Equals($_.Name, $name, [StringComparison]::OrdinalIgnoreCase) -and
		$_.CommandLine -match $pattern -and
		$_.CreationDate.ToUniversalTime() -ge $since
	}})
}}
$running = 0
foreach ($server in Get-CarbonTestSession {process_id} 'StartServer') {{
	$running += 1 + (Get-CarbonTestSession $server.ProcessId 'StartClient').Count
}}
Write-Output $running
"#,
		validation = validate_process_script(process_id, &studio.studio_executable, studio.creation_filetime)
	)
}

/// Stop exactly one Studio process, waiting until it has exited, while holding
/// Studio's credential locks. The user asked for this stop, so it proceeds even
/// past a Studio stuck holding them.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn terminate_process_script(process_id: u32, executable: &str, creation_filetime: u64) -> String {
	let stop = format!(
		"{}\nStop-Process -Id {process_id} -Force -ErrorAction Stop\n$null = $process.WaitForExit(15000)\n",
		validate_process_script(process_id, executable, creation_filetime)
	);
	crate::studio_credentials::guarded(&stop)
}

fn terminate_process(process_id: u32, executable: &str, creation_filetime: u64) -> Result<()> {
	#[cfg(target_os = "linux")]
	if wine_host()?.is_some() {
		return crate::studio_wine::terminate(process_id, creation_filetime);
	}
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	{
		let script = terminate_process_script(process_id, executable, creation_filetime);
		let output = powershell_command()?
			.args(["-NoProfile", "-NonInteractive", "-Command", &script])
			.output()?;
		ensure!(
			output.status.success(),
			"managed Roblox Studio process did not stop cleanly: {}",
			String::from_utf8_lossy(&output.stderr).trim()
		);
		Ok(())
	}

	#[cfg(target_os = "macos")]
	{
		let _ = executable;
		let _ = creation_filetime;
		let status = Command::new("kill").arg(process_id.to_string()).status()?;
		ensure!(status.success(), "managed Roblox Studio process did not stop cleanly");
		Ok(())
	}

	#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
	anyhow::bail!("Roblox Studio process termination is unsupported")
}

#[allow(unused_variables)]
pub fn is_running(title: Option<String>) -> Result<bool> {
	#[cfg(target_os = "windows")]
	{
		let running = EnumWindows(|hwnd| -> bool {
			if !hwnd.IsWindowVisible() {
				return true;
			}
			if let Ok(text) = hwnd.GetWindowText() {
				if title
					.as_ref()
					.is_some_and(|title| text == format!("{title} - Roblox Studio"))
					|| title.is_none() && text.contains("Roblox Studio")
				{
					return false;
				}
			}
			true
		})
		.is_err();
		return Ok(running);
	}
	#[cfg(target_os = "linux")]
	{
		if wine_host()?.is_some() {
			return crate::studio_wine::is_running();
		}
		let output = powershell_command()?
			.args([
				"-NoProfile",
				"-NonInteractive",
				"-Command",
				"if (Get-Process RobloxStudioBeta -ErrorAction SilentlyContinue) { exit 0 } else { exit 1 }",
			])
			.output()?;
		return Ok(output.status.success());
	}
	#[cfg(target_os = "macos")]
	{
		let output = Command::new("pgrep").arg("-x").arg("RobloxStudio").output()?;
		return Ok(output.status.success());
	}
	#[allow(unreachable_code)]
	Ok(false)
}

#[allow(unused_variables)]
pub fn focus(title: Option<String>) -> Result<()> {
	#[cfg(target_os = "windows")]
	{
		let result = EnumWindows(|hwnd| -> bool {
			if !hwnd.IsWindowVisible() {
				return true;
			}
			if let Ok(text) = hwnd.GetWindowText() {
				if title
					.as_ref()
					.is_some_and(|title| text == format!("{title} - Roblox Studio"))
					|| title.is_none() && text.contains("Roblox Studio")
				{
					hwnd.SetForegroundWindow();
					hwnd.ShowWindow(SW::RESTORE);
					return false;
				}
			}
			true
		});
		if let Err(error) = result {
			if error.raw() != 0 {
				anyhow::bail!("Failed to focus Roblox Studio: {error}");
			}
		}
		return Ok(());
	}
	#[cfg(target_os = "macos")]
	{
		let output = Command::new("osascript")
			.args(["-e", "tell application \"RobloxStudio\" to activate"])
			.output()?;
		ensure!(output.status.success(), "failed to focus Roblox Studio");
		return Ok(());
	}
	#[cfg(target_os = "linux")]
	{
		ensure!(
			wine_host()?.is_none(),
			"focusing a Roblox Studio window is unsupported on a Linux Wine host"
		);
		anyhow::bail!("focus by window title is unavailable on WSL; use carbon focus with a managed session");
	}
	#[allow(unreachable_code)]
	Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) fn powershell_command() -> Result<Command> {
	#[cfg(target_os = "linux")]
	{
		ensure!(
			wine_host()?.is_none(),
			"this Roblox Studio operation needs Windows PowerShell and is unsupported on a Linux Wine host"
		);
		ensure!(
			std::env::var_os("WSL_DISTRO_NAME").is_some(),
			"PowerShell interoperability requires WSL"
		);
		Ok(Command::new("powershell.exe"))
	}
	#[cfg(target_os = "windows")]
	{
		Ok(Command::new("powershell.exe"))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;
	use std::{
		io::{Read, Write},
		net::{TcpListener, TcpStream},
		sync::{Arc, Mutex as StdMutex},
		thread,
	};

	fn read_json_request(stream: &mut TcpStream) -> Value {
		let mut bytes = Vec::new();
		let mut buffer = [0_u8; 4096];
		loop {
			let read = stream.read(&mut buffer).unwrap();
			bytes.extend_from_slice(&buffer[..read]);
			let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
				continue;
			};
			let headers = String::from_utf8_lossy(&bytes[..header_end]);
			let content_length = headers
				.lines()
				.find_map(|line| {
					line.to_ascii_lowercase()
						.strip_prefix("content-length: ")
						.map(str::to_owned)
				})
				.unwrap()
				.parse::<usize>()
				.unwrap();
			let body_start = header_end + 4;
			if bytes.len() >= body_start + content_length {
				return serde_json::from_slice(&bytes[body_start..body_start + content_length]).unwrap();
			}
		}
	}

	fn write_json_body(mut stream: TcpStream, body: Value) {
		let body = serde_json::to_vec(&body).unwrap();
		write!(
			stream,
			"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			body.len()
		)
		.unwrap();
		stream.write_all(&body).unwrap();
	}

	fn write_json_result(stream: TcpStream, result: Value) {
		write_json_body(stream, result);
	}

	fn write_json_error(mut stream: TcpStream, status: &str) {
		let body = br#"{"error":"synthetic lifecycle failure"}"#;
		write!(
			stream,
			"HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			body.len()
		)
		.unwrap();
		stream.write_all(body).unwrap();
	}

	#[test]
	fn managed_launch_requires_broker_process_identity_before_connection() {
		let request = mcp_launch_request(
			Path::new("/tmp/carbon-managed.rbxl"),
			r"C:\Roblox\RobloxStudioBeta.exe",
			None,
		);

		assert_eq!(
			request,
			json!({
				"action": "launch",
				"source": "local_file",
				"local_place_file": "/tmp/carbon-managed.rbxl",
				"studio_executable": r"C:\Roblox\RobloxStudioBeta.exe",
				"require_process_identity": true,
				"wait_for_connection": false,
			})
		);
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn wine_host_launch_request_forwards_the_studio_prefix_environment() {
		let variables = [
			("WINEPREFIX", "/home/carbon/.wine-studio"),
			("DISPLAY", ":1"),
			("XAUTHORITY", "/run/user/1000/xauth"),
			("WAYLAND_DISPLAY", "wayland-0"),
			("XDG_RUNTIME_DIR", "/run/user/1000"),
			("HOME", "/home/carbon"),
		];
		let lookup = |name: &str| {
			variables
				.iter()
				.find(|(variable, _)| *variable == name)
				.map(|(_, value)| std::ffi::OsString::from(value))
		};
		let environment = crate::studio_wine::process_environment(lookup).unwrap();
		let request = mcp_launch_request(
			Path::new("/tmp/carbon-managed.rbxl"),
			"/home/carbon/.wine-studio/drive_c/Roblox/RobloxStudioBeta.exe",
			Some(&environment),
		);

		assert_eq!(
			request,
			json!({
				"action": "launch",
				"source": "local_file",
				"local_place_file": "/tmp/carbon-managed.rbxl",
				"studio_executable": "/home/carbon/.wine-studio/drive_c/Roblox/RobloxStudioBeta.exe",
				"require_process_identity": true,
				"wait_for_connection": false,
				"process_environment": {
					"set": {
						"WINEPREFIX": "/home/carbon/.wine-studio",
						"DISPLAY": ":1",
						"XAUTHORITY": "/run/user/1000/xauth",
						"WAYLAND_DISPLAY": "wayland-0",
						"XDG_RUNTIME_DIR": "/run/user/1000",
					},
				},
			})
		);

		let headless = crate::studio_wine::process_environment(|name: &str| {
			(name == "WINEPREFIX").then(|| std::ffi::OsString::from("/home/carbon/.wine-studio"))
		})
		.unwrap();
		assert_eq!(headless, json!({"set": {"WINEPREFIX": "/home/carbon/.wine-studio"}}));
		let error = crate::studio_wine::process_environment(|_: &str| None).unwrap_err();
		assert!(format!("{error:#}").contains("WINEPREFIX"));
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn wine_host_requires_the_broker_wine_launcher() {
		let health = |process_identity: Value| {
			json!({
				"capabilities": {
					"studioLifecycle": {
						"protocolVersion": 3,
						"endpoint": "/mcp/manage_instance",
						"processIdentity": process_identity,
					},
				},
			})
		};
		ensure_wine_broker(&health(json!({"supported": true, "launcher": "wine-retained"}))).unwrap();

		let unavailable = ensure_wine_broker(&health(json!({
			"supported": false,
			"launcher": "unavailable",
			"reason": "ROBLOX_STUDIO_WINE_LAUNCHER (/opt/studio-wine) is not an executable file.",
		})))
		.unwrap_err();
		let message = format!("{unavailable:#}");
		assert!(message.contains("wine-retained"), "{message}");
		assert!(message.contains("/opt/studio-wine"), "{message}");

		let windows =
			ensure_wine_broker(&health(json!({"supported": true, "launcher": "wsl-windows-retained"}))).unwrap_err();
		assert!(format!("{windows:#}").contains("wsl-windows-retained"));
		assert!(ensure_wine_broker(&json!({"status": "ok"})).is_err());
	}

	#[test]
	fn managed_launch_accepts_only_an_exact_suspended_broker_identity() {
		let response = json!({
			"launch_id": "launch-carbon-a",
			"managed": true,
			"source": "local_file",
			"state": "launching",
			"pid": 47312,
			"process_started_at_file_time": "133700123456",
			"process_running": true,
			"process_authorized": false,
		});

		assert_eq!(
			managed_launch_identity(&response).unwrap(),
			("launch-carbon-a".to_owned(), 47_312, 133_700_123_456)
		);

		let mut already_authorized = response.clone();
		already_authorized["process_authorized"] = json!(true);
		assert!(managed_launch_identity(&already_authorized).is_err());

		let mut no_creation_identity = response;
		no_creation_identity
			.as_object_mut()
			.unwrap()
			.remove("process_started_at_file_time");
		assert!(managed_launch_identity(&no_creation_identity).is_err());
	}

	#[test]
	fn mcp_tool_accepts_direct_structured_lifecycle_response() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}/mcp/manage_instance", listener.local_addr().unwrap());
		let expected = json!({
			"launch_id": "launch-carbon-direct",
			"managed": true,
			"state": "launching",
		});
		let server_expected = expected.clone();
		let server = thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			read_json_request(&mut stream);
			write_json_body(stream, server_expected);
		});

		let result = mcp_tool(
			&endpoint,
			None,
			&json!({"action": "status", "launch_id": "launch-carbon-direct"}),
			MCP_LIFECYCLE_TIMEOUT,
		);
		server.join().unwrap();

		assert_eq!(result.unwrap(), expected);
	}

	#[test]
	fn lifecycle_response_parser_rejects_non_direct_and_error_results() {
		let invalid_json = parse_mcp_lifecycle_response(b"not-json").unwrap_err();
		assert!(format!("{invalid_json:#}").contains("lifecycle response was invalid JSON"));

		for malformed in [json!([]), json!({})] {
			let body = serde_json::to_vec(&malformed).unwrap();
			let error = parse_mcp_lifecycle_response(&body).unwrap_err();
			assert!(format!("{error:#}").contains("contained no direct structured JSON result"));
		}

		for envelope in [
			json!({"content": []}),
			json!({"structuredContent": {"launch_id": "launch-carbon-envelope"}}),
			json!({"isError": true}),
		] {
			let body = serde_json::to_vec(&envelope).unwrap();
			let error = parse_mcp_lifecycle_response(&body).unwrap_err();
			assert!(format!("{error:#}").contains("unsupported protocol envelope"));
		}

		for rejected in [json!({"error": "direct lifecycle failure"}), json!({"success": false})] {
			let body = serde_json::to_vec(&rejected).unwrap();
			let error = parse_mcp_lifecycle_response(&body).unwrap_err();
			assert!(format!("{error:#}").contains("robloxstudio-mcp rejected the lifecycle request"));
		}
	}

	#[test]
	fn managed_lifecycle_returns_only_the_final_broker_instance_id() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}/mcp/manage_instance", listener.local_addr().unwrap());
		let observed = Arc::new(StdMutex::new(Vec::new()));
		let server_observed = Arc::clone(&observed);
		let server = thread::spawn(move || {
			let responses = [
				json!({
					"launch_id": "launch-carbon-a", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": false,
				}),
				json!({
					"launch_id": "launch-carbon-a", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": true,
				}),
				json!({
					"launch_id": "launch-carbon-a", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": true,
					"process_ownership_released": true,
				}),
				json!({
					"launch_id": "launch-carbon-a", "managed": true,
					"state": "launching", "pid": 47312,
					"process_running": true,
				}),
				json!({
					"launch_id": "launch-carbon-a", "instance_id": "anon:mcp-final",
					"managed": true, "state": "connected", "pid": 47312,
					"process_running": true, "roles": ["edit"],
				}),
			];
			for response in responses {
				let (mut stream, _) = listener.accept().unwrap();
				server_observed.lock().unwrap().push(read_json_request(&mut stream));
				write_json_result(stream, response);
			}
		});

		let lifecycle = McpLifecycle::new(endpoint, None);
		let launch = lifecycle
			.launch(
				Path::new("/tmp/carbon-managed.rbxl"),
				r"C:\Roblox\RobloxStudioBeta.exe",
				None,
			)
			.unwrap();
		launch.authorize().unwrap();
		launch.complete().unwrap();
		assert_eq!(launch.connected_instance_id().unwrap(), "anon:mcp-final");
		server.join().unwrap();

		let actions = observed
			.lock()
			.unwrap()
			.iter()
			.map(|request| request["action"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>();
		assert_eq!(actions, ["launch", "authorize", "complete", "status", "status"]);
	}

	#[test]
	fn managed_lifecycle_discovery_requires_protocol_v3_process_identity() {
		let mut health = json!({
			"status": "ok",
			"service": "robloxstudio-mcp",
			"serverName": "robloxstudio-mcp",
			"capabilities": {
				"studioLifecycle": {
					"protocolVersion": 3,
					"endpoint": "/mcp/manage_instance",
					"processIdentity": {"supported": true},
				}
			}
		});

		assert_eq!(
			mcp_lifecycle_endpoint("http://127.0.0.1:58741", &health).as_deref(),
			Some("http://127.0.0.1:58741/mcp/manage_instance")
		);

		health["capabilities"]["studioLifecycle"]["processIdentity"]["supported"] = json!(false);
		assert!(mcp_lifecycle_endpoint("http://127.0.0.1:58741", &health).is_none());
		health["capabilities"]["studioLifecycle"]["processIdentity"]["supported"] = json!(true);
		health["capabilities"]["studioLifecycle"]["protocolVersion"] = json!(2);
		assert!(mcp_lifecycle_endpoint("http://127.0.0.1:58741", &health).is_none());
	}

	#[test]
	fn managed_authorization_failure_closes_the_exact_broker_launch() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}/mcp/manage_instance", listener.local_addr().unwrap());
		let observed = Arc::new(StdMutex::new(Vec::new()));
		let server_observed = Arc::clone(&observed);
		let server = thread::spawn(move || {
			let (mut launch_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut launch_stream));
			write_json_result(
				launch_stream,
				json!({
					"launch_id": "launch-cleanup", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": false,
				}),
			);

			let (mut authorize_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut authorize_stream));
			write_json_error(authorize_stream, "500 Internal Server Error");

			let (mut close_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut close_stream));
			write_json_result(
				close_stream,
				json!({
					"launch_id": "launch-cleanup", "managed": true, "source": "local_file",
					"state": "failed", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": false, "close_status": "closed",
				}),
			);
		});

		let lifecycle = McpLifecycle::new(endpoint, None);
		let launch = lifecycle
			.launch(
				Path::new("/tmp/carbon-managed.rbxl"),
				r"C:\Roblox\RobloxStudioBeta.exe",
				None,
			)
			.unwrap();
		let error = authorize_managed_launch(&launch).unwrap_err();
		assert!(format!("{error:#}").contains("authorization failed"));
		server.join().unwrap();

		let actions = observed
			.lock()
			.unwrap()
			.iter()
			.map(|request| request["action"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>();
		assert_eq!(actions, ["launch", "authorize", "close"]);
	}

	#[test]
	fn managed_completion_failure_closes_the_exact_broker_launch() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}/mcp/manage_instance", listener.local_addr().unwrap());
		let observed = Arc::new(StdMutex::new(Vec::new()));
		let server_observed = Arc::clone(&observed);
		let server = thread::spawn(move || {
			let (mut launch_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut launch_stream));
			write_json_result(
				launch_stream,
				json!({
					"launch_id": "launch-completion-cleanup", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": false,
				}),
			);

			let (mut complete_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut complete_stream));
			write_json_error(complete_stream, "500 Internal Server Error");

			let (mut close_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut close_stream));
			write_json_result(
				close_stream,
				json!({
					"launch_id": "launch-completion-cleanup", "managed": true, "source": "local_file",
					"state": "failed", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": false, "close_status": "already_closed",
				}),
			);
		});

		let lifecycle = McpLifecycle::new(endpoint, None);
		let launch = lifecycle
			.launch(
				Path::new("/tmp/carbon-managed.rbxl"),
				r"C:\Roblox\RobloxStudioBeta.exe",
				None,
			)
			.unwrap();
		let error = complete_managed_launch(&launch).unwrap_err();
		assert!(format!("{error:#}").contains("ownership completion failed"));
		server.join().unwrap();

		let actions = observed
			.lock()
			.unwrap()
			.iter()
			.map(|request| request["action"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>();
		assert_eq!(actions, ["launch", "complete", "close"]);
	}

	#[test]
	fn managed_association_failure_closes_the_exact_broker_launch() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}/mcp/manage_instance", listener.local_addr().unwrap());
		let observed = Arc::new(StdMutex::new(Vec::new()));
		let server_observed = Arc::clone(&observed);
		let server = thread::spawn(move || {
			let (mut launch_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut launch_stream));
			write_json_result(
				launch_stream,
				json!({
					"launch_id": "launch-association-cleanup", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": false,
				}),
			);

			let (mut status_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut status_stream));
			write_json_result(
				status_stream,
				json!({
					"launch_id": "launch-association-cleanup", "managed": true,
					"state": "failed", "pid": 47312, "process_running": false,
					"failure_reason": "ambiguous association",
				}),
			);

			let (mut close_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut close_stream));
			write_json_result(
				close_stream,
				json!({
					"launch_id": "launch-association-cleanup", "managed": true, "source": "local_file",
					"state": "failed", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": false, "close_status": "already_closed",
				}),
			);
		});

		let lifecycle = McpLifecycle::new(endpoint, None);
		let launch = lifecycle
			.launch(
				Path::new("/tmp/carbon-managed.rbxl"),
				r"C:\Roblox\RobloxStudioBeta.exe",
				None,
			)
			.unwrap();
		let error = associate_managed_launch(&launch).unwrap_err();
		assert!(format!("{error:#}").contains("association failed"));
		server.join().unwrap();

		let actions = observed
			.lock()
			.unwrap()
			.iter()
			.map(|request| request["action"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>();
		assert_eq!(actions, ["launch", "status", "close"]);
	}

	#[test]
	fn invalid_launch_attestation_closes_by_launch_id() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}/mcp/manage_instance", listener.local_addr().unwrap());
		let observed = Arc::new(StdMutex::new(Vec::new()));
		let server_observed = Arc::clone(&observed);
		let server = thread::spawn(move || {
			let (mut launch_stream, _) = listener.accept().unwrap();
			server_observed
				.lock()
				.unwrap()
				.push(read_json_request(&mut launch_stream));
			write_json_result(
				launch_stream,
				json!({
					"launch_id": "launch-invalid-attestation", "managed": true, "source": "local_file",
					"state": "launching", "pid": 47312,
					"process_started_at_file_time": "133700123456",
					"process_running": true, "process_authorized": true,
				}),
			);

			listener.set_nonblocking(true).unwrap();
			let deadline = Instant::now() + Duration::from_millis(500);
			while Instant::now() < deadline {
				match listener.accept() {
					Ok((mut close_stream, _)) => {
						server_observed
							.lock()
							.unwrap()
							.push(read_json_request(&mut close_stream));
						write_json_result(
							close_stream,
							json!({
								"launch_id": "launch-invalid-attestation", "managed": true,
								"state": "failed", "pid": 47312,
								"process_running": false, "close_status": "closed",
							}),
						);
						return;
					}
					Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
						thread::sleep(Duration::from_millis(10));
					}
					Err(error) => panic!("unexpected fake broker accept error: {error}"),
				}
			}
		});

		let lifecycle = McpLifecycle::new(endpoint, None);
		assert!(lifecycle
			.launch(
				Path::new("/tmp/carbon-managed.rbxl"),
				r"C:\Roblox\RobloxStudioBeta.exe",
				None
			)
			.is_err());
		server.join().unwrap();

		let actions = observed
			.lock()
			.unwrap()
			.iter()
			.map(|request| request["action"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>();
		assert_eq!(actions, ["launch", "close"]);
	}

	#[test]
	fn blank_studio_desktop_disables_placement() {
		assert_eq!(requested_virtual_desktop_name(""), None);
		assert_eq!(requested_virtual_desktop_name("  \t"), None);
		assert_eq!(requested_virtual_desktop_name("  Studios  "), Some("Studios"));
		assert_eq!(resolve_requested_virtual_desktop("  ").unwrap(), None);
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn studio_audio_guard_persists_and_enforces_exact_process_policy() {
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("IAudioSessionNotification"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("RegisterSessionNotification"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("GetCount"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("EnumAudioEndpoints"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("GetProcessId"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("GetSessionInstanceIdentifier"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("GetMute"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("SetMute"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("eventContext"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("if (isMuted == muted)"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("remaining_mismatched_sessions"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("carbon-studio-audio-v4-"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("carbon-studio-audio-v3-"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("carbon-studio-audio-v2-"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("Set-PreviousGuardsAudible"));
		assert!(!STUDIO_AUDIO_GUARD_SCRIPT.contains("carbonOwnedMutes"));
		assert!(STUDIO_AUDIO_GUARD_SCRIPT.contains("Start-Process @start"));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn parked_audio_guard_runs_in_mta_with_an_encoded_exact_process_identity() {
		let executable = r"C:\Roblox\RobloxStudioBeta.exe";
		let process = StudioProcessIdentity {
			process_id: 47_312,
			studio_executable: executable.to_owned(),
			creation_filetime: 133_700_123_456,
		};
		let arguments = studio_audio_guard_arguments(
			r"C:\Carbon\studio-audio-guard.ps1",
			&process,
			"spawn",
			StudioAudioPolicy::Parked,
			Duration::from_secs(10),
		);
		let joined = arguments.join(" ");

		assert_eq!(arguments.first().map(String::as_str), Some("-Mta"));
		assert!(joined.contains("-Mode spawn"));
		assert!(joined.contains("-TargetProcessId 47312"));
		assert!(joined.contains("-CreationFileTime 133700123456"));
		assert!(joined.contains("-Policy muted"));
		assert!(joined.contains(&BASE64_STANDARD.encode(executable.as_bytes())));
		assert!(!joined.contains(executable));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn parked_window_guard_uses_an_exact_process_native_cbt_veto() {
		let executable = r"C:\Roblox\RobloxStudioBeta.exe";
		let process = StudioProcessIdentity {
			process_id: 47_312,
			studio_executable: executable.to_owned(),
			creation_filetime: 133_700_123_456,
		};
		let arguments = studio_window_guard_arguments(
			r"C:\Carbon\studio-window-guard.ps1",
			r"C:\Carbon\studio-window-guard-hook.dll",
			&process,
			"spawn",
			StudioWindowPolicy::Parked,
			Duration::from_secs(10),
		);
		let joined = arguments.join(" ");

		assert_eq!(arguments.first().map(String::as_str), Some("-Sta"));
		assert!(joined.contains("-Mode spawn"));
		assert!(joined.contains("-TargetProcessId 47312"));
		assert!(joined.contains("-CreationFileTime 133700123456"));
		assert!(joined.contains("-Policy parked"));
		assert!(joined.contains("-HookLibrary C:\\Carbon\\studio-window-guard-hook.dll"));
		assert!(joined.contains(&BASE64_STANDARD.encode(executable.as_bytes())));
		assert!(!joined.contains(executable));
		assert!(STUDIO_WINDOW_GUARD_SCRIPT.contains("SetWindowsHookExW"));
		assert!(STUDIO_WINDOW_GUARD_SCRIPT.contains("carbon-studio-window-v1-"));
		assert!(include_str!("../native/studio_window_guard_hook.rs").contains("CarbonWindowGuardHook"));
		assert!(STUDIO_WINDOW_GUARD_HOOK.starts_with(b"MZ"));
	}

	#[test]
	fn audio_policy_rejects_mismatched_sessions() {
		let process = StudioProcessIdentity {
			process_id: 47_312,
			studio_executable: r"C:\Roblox\RobloxStudioBeta.exe".to_owned(),
			creation_filetime: 133_700_123_456,
		};
		let error = verify_studio_audio_policy_report(
			&process,
			StudioAudioPolicy::Parked,
			StudioAudioPolicyReport {
				matched_sessions: 1,
				changed_sessions: 0,
				remaining_mismatched_sessions: 1,
				failed_sessions: 0,
			},
		)
		.unwrap_err();

		assert!(format!("{error:#}").contains("left 1 session(s) outside the muted policy for PID 47312"));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn parked_audio_guard_accepts_an_exact_suspended_process_identity() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}

		let temporary = tempfile::tempdir().unwrap();
		let guard_script = temporary.path().join("studio-audio-guard.ps1");
		let harness_script = temporary.path().join("studio-audio-guard-suspended.ps1");
		fs::write(&guard_script, STUDIO_AUDIO_GUARD_SCRIPT).unwrap();
		fs::write(
			&harness_script,
			include_str!("../tests/fixtures/studio_audio_guard_suspended.ps1"),
		)
		.unwrap();

		let guard_script = native_windows_helper_path(&guard_script).unwrap();
		let harness_script = native_windows_helper_path(&harness_script).unwrap();
		let output = powershell_command()
			.unwrap()
			.args([
				"-Mta",
				"-NoProfile",
				"-NonInteractive",
				"-ExecutionPolicy",
				"Bypass",
				"-File",
				&harness_script,
				"-GuardScript",
				&guard_script,
			])
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"suspended-process guard failed\nstdout:\n{}\nstderr:\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr),
		);

		let report: Value = serde_json::from_slice(&output.stdout).unwrap();
		assert_eq!(report["policy"], "muted");
		assert_eq!(report["matched_sessions"], 0);
		assert_eq!(report["changed_sessions"], 0);
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn focused_studio_audio_policy_forces_audible_across_session_replacement() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}

		let temporary = tempfile::tempdir().unwrap();
		let guard_script = temporary.path().join("studio-audio-guard.ps1");
		let harness_script = temporary.path().join("studio-audio-guard-replacement.ps1");
		fs::write(&guard_script, STUDIO_AUDIO_GUARD_SCRIPT).unwrap();
		fs::write(
			&harness_script,
			include_str!("../tests/fixtures/studio_audio_guard_replacement.ps1"),
		)
		.unwrap();

		let guard_script = native_windows_helper_path(&guard_script).unwrap();
		let harness_script = native_windows_helper_path(&harness_script).unwrap();
		let output = powershell_command()
			.unwrap()
			.args([
				"-Mta",
				"-NoProfile",
				"-NonInteractive",
				"-ExecutionPolicy",
				"Bypass",
				"-File",
				&harness_script,
				"-GuardScript",
				&guard_script,
			])
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"replacement-session guard failed\nstdout:\n{}\nstderr:\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr),
		);

		let report: Value = serde_json::from_slice(&output.stdout).unwrap();
		assert_eq!(report["policy"], "audible");
		assert_eq!(report["stable_session_preserved"], true);
		assert_eq!(report["instance_replaced"], true);
		assert_eq!(report["process_replaced"], true);
		assert_eq!(report["muted_after_restore"], false);
		assert_eq!(report["remaining_mismatched_sessions"], 0);
		assert_eq!(report["failed_sessions"], 0);
		assert_eq!(report["manual_mute_forced_audible"], true);
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn parked_studio_regressions_restore_inherited_audio_with_a_live_owner() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}

		let temporary = tempfile::tempdir().unwrap();
		let guard_script = temporary.path().join("studio-audio-guard.ps1");
		let harness_script = temporary.path().join("studio-audio-guard-replacement.ps1");
		fs::write(&guard_script, STUDIO_AUDIO_GUARD_SCRIPT).unwrap();
		fs::write(
			&harness_script,
			include_str!("../tests/fixtures/studio_audio_guard_replacement.ps1"),
		)
		.unwrap();

		let guard_script = native_windows_helper_path(&guard_script).unwrap();
		let harness_script = native_windows_helper_path(&harness_script).unwrap();
		let output = powershell_command()
			.unwrap()
			.args([
				"-Mta",
				"-NoProfile",
				"-NonInteractive",
				"-ExecutionPolicy",
				"Bypass",
				"-File",
				&harness_script,
				"-GuardScript",
				&guard_script,
				"-ConcurrentLiveOwner",
			])
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"concurrent-session guard failed\nstdout:\n{}\nstderr:\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr),
		);

		let report: Value = serde_json::from_slice(&output.stdout).unwrap();
		assert_eq!(report["policy"], "audible");
		assert_eq!(report["same_stable_session"], true);
		assert_eq!(report["different_session_instance"], true);
		assert_eq!(report["different_process"], true);
		assert_eq!(report["inherited_mute"], true);
		assert!(report["changed_sessions"].as_u64().is_some());
		assert_eq!(report["focused_muted_after_restore"], false);
		assert_eq!(report["parked_owner_muted_after_restore"], true);
		assert_eq!(report["parked_drift_reconciled"], true);
		assert_eq!(report["focused_drift_reconciled"], true);
		assert_eq!(report["remaining_mismatched_sessions"], 0);
		assert_eq!(report["failed_sessions"], 0);
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn parked_studio_regressions_install_and_remove_activation_veto() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}

		let temporary = tempfile::tempdir().unwrap();
		let guard_script = temporary.path().join("studio-window-guard.ps1");
		let hook_library = temporary.path().join("carbon-studio-window-guard-hook.dll");
		let harness_script = temporary.path().join("studio-window-guard-focus.ps1");
		fs::write(&guard_script, STUDIO_WINDOW_GUARD_SCRIPT).unwrap();
		fs::write(&hook_library, STRICT_TEST_WINDOW_GUARD_HOOK).unwrap();
		fs::write(
			&harness_script,
			include_str!("../tests/fixtures/studio_window_guard_focus.ps1"),
		)
		.unwrap();

		let guard_script = native_windows_helper_path(&guard_script).unwrap();
		let hook_library = native_windows_helper_path(&hook_library).unwrap();
		let harness_script = native_windows_helper_path(&harness_script).unwrap();
		let output = powershell_command()
			.unwrap()
			.args([
				"-Sta",
				"-NoProfile",
				"-NonInteractive",
				"-ExecutionPolicy",
				"Bypass",
				"-File",
				&harness_script,
				"-GuardScript",
				&guard_script,
				"-HookLibrary",
				&hook_library,
			])
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"window guard failed\nstdout:\n{}\nstderr:\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr),
		);

		let report: Value = serde_json::from_slice(&output.stdout).unwrap();
		assert_eq!(report["parked_policy"], "parked");
		assert!(report["parked_guarded_threads"].as_u64().unwrap() >= 1);
		assert_eq!(report["active_policy"], "active");
		assert_eq!(report["active_guarded_threads"], 0);
		assert_eq!(report["strict_hook_blocks_activation"], true);
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn quick_save_test_sessions_are_only_counted_never_stopped() {
		let studio = StudioProcessIdentity {
			process_id: 47_312,
			studio_executable: r"C:\Roblox\RobloxStudioBeta.exe".to_owned(),
			creation_filetime: 133_700_123_456,
		};
		let script = quick_save_test_session_script(&studio, 133_700_000_000);

		// A test server or client stopped while it signs in can revoke the
		// credential every Studio shares; the test ends itself instead.
		for stop in ["Stop-Process", "Kill(", "taskkill"] {
			assert!(
				!script.contains(stop),
				"the quick-save watch must not stop anything ({stop})"
			);
		}
		assert!(script.contains("'StartServer'") && script.contains("'StartClient'"));
		assert!(script.contains("Write-Output $running"));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn guarded_stop_scripts_are_valid_powershell() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}
		let studio = StudioProcessIdentity {
			process_id: 47_312,
			studio_executable: r"C:\Roblox\RobloxStudioBeta.exe".to_owned(),
			creation_filetime: 133_700_123_456,
		};
		for script in [
			quick_save_test_session_script(&studio, 133_700_000_000),
			studio_with_place_script("carbon-serve-0123.rbxl"),
			terminate_process_script(47_312, r"C:\Roblox\RobloxStudioBeta.exe", 133_700_123_456),
		] {
			let encoded = BASE64_STANDARD.encode(script.as_bytes());
			let output = powershell_command()
				.unwrap()
				.args([
					"-NoProfile",
					"-NonInteractive",
					"-Command",
					&format!(
						"$errors = $null; $script = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')); \
						 $null = [System.Management.Automation.Language.Parser]::ParseInput($script, [ref]$null, [ref]$errors); \
						 $errors | ForEach-Object {{ [Console]::Out.WriteLine($_.Message) }}"
					),
				])
				.output()
				.unwrap();
			assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
			assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "", "{script}");
		}
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn managed_studio_stops_only_while_holding_studio_credential_locks() {
		let script = terminate_process_script(47_312, r"C:\Roblox\RobloxStudioBeta.exe", 133_700_123_456);

		let stop = script
			.find("Stop-Process -Id 47312")
			.expect("the exact process is stopped");
		for name in crate::studio_credentials::CREDENTIAL_LOCKS {
			assert!(
				script.find(name).is_some_and(|lock| lock < stop),
				"{name} must be held first"
			);
		}
		assert!(script[stop..].contains("WaitForExit"));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn managed_exit_probe_distinguishes_running_reused_and_exited_windows_processes() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}
		// The stand-in exits on EOF. Neither the probe nor the test stops it.
		let mut child = powershell_command()
			.unwrap()
			.args([
				"-NoProfile",
				"-NonInteractive",
				"-Command",
				"$self = Get-Process -Id $PID; \
				 [Console]::Out.WriteLine(\"$PID`t$($self.StartTime.ToFileTimeUtc())\"); \
				 [Console]::Out.Flush(); $null = [Console]::ReadLine()",
			])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.unwrap();
		let mut line = String::new();
		std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line).unwrap();
		let (pid, started) = line.trim().split_once('\t').unwrap();
		let (pid, started) = (pid.parse().unwrap(), started.parse().unwrap());
		assert!(!managed_process_exited(pid, started).unwrap());
		assert!(managed_process_exited(pid, started - 1).unwrap());
		let process = |creation_filetime| StudioProcess {
			process_id: pid,
			creation_filetime,
		};
		assert!(wait_for_exit(process(started - 1), || false).unwrap());
		let deadline = Instant::now() + Duration::from_secs(3);
		assert!(!wait_for_exit(process(started), || Instant::now() >= deadline).unwrap());
		assert!(child.try_wait().unwrap().is_none());
		drop(child.stdin.take());
		assert!(child.wait().unwrap().success());
		assert!(managed_process_exited(pid, started).unwrap());
		assert!(wait_for_exit(process(started), || false).unwrap());
	}

	/// Start a stand-in for a Studio program from its own copy of `cmd.exe`. It
	/// carries `arguments` on its command line and exits when stdin closes.
	#[cfg(any(target_os = "linux", target_os = "windows"))]
	fn stand_in_studio(directory: &Path, program: &str, arguments: &str) -> std::process::Child {
		let executable = directory.join(program);
		if !executable.exists() {
			fs::copy(windows_test_path(r"C:\Windows\System32\cmd.exe"), &executable).unwrap();
		}
		Command::new(executable)
			.args(["/d", "/c", "set /p stop= & rem"])
			.args(arguments.split(' '))
			.stdin(Stdio::piped())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap()
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	fn windows_test_path(path: &str) -> PathBuf {
		#[cfg(target_os = "linux")]
		{
			let output = Command::new("wslpath").arg("-u").arg(path).output().unwrap();
			PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
		}
		#[cfg(target_os = "windows")]
		PathBuf::from(path)
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn the_served_place_is_found_in_studio_and_its_installer_but_not_in_test_sessions() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}
		let output = powershell_command()
			.unwrap()
			.args(["-NoProfile", "-NonInteractive", "-Command", "[IO.Path]::GetTempPath()"])
			.output()
			.unwrap();
		let directory = tempfile::Builder::new()
			.prefix("carbon-stand-in-studio-")
			.tempdir_in(windows_test_path(String::from_utf8(output.stdout).unwrap().trim()))
			.unwrap();
		let place = format!("carbon-serve-{}.rbxl", uuid::Uuid::new_v4().simple());
		let find = || find_studio_with_place(&place).unwrap();
		let close = |mut child: std::process::Child| {
			drop(child.stdin.take());
			child.wait().unwrap();
		};
		assert_eq!(find(), None);

		let test_server = stand_in_studio(
			directory.path(),
			"RobloxStudioCarbonTest.exe",
			&format!("-task StartServer -localProjectFile //wsl.localhost/tmp/{place}"),
		);
		let other_place = stand_in_studio(
			directory.path(),
			"RobloxStudioCarbonTest.exe",
			"--task EditFile --localPlaceFile //wsl.localhost/tmp/carbon-serve-other.rbxl",
		);
		assert_eq!(find(), None);

		let installer = stand_in_studio(
			directory.path(),
			"RobloxStudioCarbonTestInstaller.exe",
			&format!("version-1 -launchIntentString {{task:EditFile,localplacefile://wsl.localhost/tmp/{place}}}"),
		);
		let found = find().expect("the installer that reopens the place");
		assert!(!wait_for_exit(found, || true).unwrap());
		close(installer);
		assert!(wait_for_exit(found, || false).unwrap());

		let studio = stand_in_studio(
			directory.path(),
			"RobloxStudioCarbonTest.exe",
			&format!(
				"--task EditFile --localPlaceFile //wsl.localhost/tmp/{}",
				place.to_uppercase()
			),
		);
		let reopened = find().expect("the Studio that has the place open");
		assert_ne!(reopened, found);
		for child in [studio, test_server, other_place] {
			close(child);
		}
		assert_eq!(find(), None);
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn terminate_process_stops_the_exact_process_and_waits_for_its_exit() {
		#[cfg(target_os = "linux")]
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}
		let mut victim = powershell_command()
			.unwrap()
			.args([
				"-NoProfile",
				"-NonInteractive",
				"-Command",
				"$self = Get-Process -Id $PID; \
				 [Console]::Out.WriteLine(\"$PID`t$($self.Path)`t$($self.StartTime.ToUniversalTime().ToFileTimeUtc())\"); \
				 [Console]::Out.Flush(); Start-Sleep -Seconds 60",
			])
			.stdout(Stdio::piped())
			.spawn()
			.unwrap();
		let mut line = String::new();
		std::io::BufRead::read_line(&mut std::io::BufReader::new(victim.stdout.as_mut().unwrap()), &mut line).unwrap();
		let fields = line.trim().split('\t').collect::<Vec<_>>();
		let (process_id, executable, creation_filetime) =
			(fields[0].parse().unwrap(), fields[1], fields[2].parse().unwrap());

		let output = powershell_command()
			.unwrap()
			.args([
				"-NoProfile",
				"-NonInteractive",
				"-Command",
				&terminate_process_script(process_id, executable, creation_filetime),
			])
			.output()
			.unwrap();

		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		let status = victim.wait().unwrap();
		assert!(!status.success(), "the exact process must have been stopped");
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn virtual_desktop_lookup_uses_named_windows_desktops_without_command_injection() {
		let name = "Studios'); Stop-Process -Name RobloxStudioBeta; ('";
		let script = virtual_desktop_lookup_script(name);

		assert!(script.contains(
			r"Registry::HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops\Desktops"
		));
		assert!(script.contains("StringComparison]::OrdinalIgnoreCase"));
		assert!(script.contains(&BASE64_STANDARD.encode(name.as_bytes())));
		assert!(!script.contains(name));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn virtual_desktop_move_requires_exact_process_identity_and_verifies_the_result() {
		let executable = r"C:\Roblox\RobloxStudioBeta.exe";
		let script = virtual_desktop_move_script(
			47_312,
			executable,
			133_700_123_456,
			"eea15e23-9782-496d-9df6-b6bcbe874e58",
		);

		assert!(script.contains("Get-Process -Id 47312"));
		assert!(script.contains("133700123456"));
		assert!(script.contains(&BASE64_STANDARD.encode(executable.as_bytes())));
		assert!(!script.contains(executable));
		assert!(script.contains("MoveViewToDesktop"));
		assert!(script.contains("GetWindowDesktopId"));
		assert!(script.contains("OSVersion.Version.Build -lt 26100"));
	}

	#[cfg(any(target_os = "linux", target_os = "windows"))]
	#[test]
	fn virtual_desktop_launch_waits_for_a_registered_application_view() {
		let script = virtual_desktop_move_script(
			47_312,
			r"C:\Roblox\RobloxStudioBeta.exe",
			133_700_123_456,
			"eea15e23-9782-496d-9df6-b6bcbe874e58",
		);

		assert!(script.contains("TryMoveWindow($window, $desktopId)"));
		assert!(script.contains("$process.Refresh()"));
		assert!(script.contains("$window = $process.MainWindowHandle"));
		assert!(script.contains("Start-Sleep -Milliseconds 100"));
		assert!(script.contains("application view was not ready within 30 seconds"));
	}
}
