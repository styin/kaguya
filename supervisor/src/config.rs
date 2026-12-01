//! Runtime topology and deployment resolution for the Supervisor.
//!
//! `kaguya-supervisor` is the single resolver authority for `kaguya.runtime.toml`:
//! it validates the selected deployment once into a pinned [`ResolvedDeployment`]
//! snapshot, produces typed startup payloads (`schema_version = 1`) for managed
//! children, and emits redacted diagnostics and launch plans.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kaguya_protocol::session_scope::SessionScope;
use serde::{Deserialize, Serialize};

use crate::deployment::{
    lookup_env_from_iter, require_nonempty, resolve_path, toml_error, validate_manifest_location,
    DeploymentOptions, DeploymentSelection,
};
use crate::process::{ManagedProcessRestartPolicy, ManagedProcessSpec};

pub const STARTUP_CONFIG_SCHEMA_VERSION: u32 = 1;
pub const RESOLVE_PLAN_SCHEMA_VERSION: u32 = 1;
const DEFAULT_LLM_HEALTH_PATH: &str = "/v1/models";

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    pub profile: Option<String>,
    #[serde(default = "default_http_addr")]
    pub supervisor_addr: String,
    pub llm: Option<LlmConfig>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub processes: BTreeMap<String, ProcessSpec>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct RuntimeConfigFile {
    pub profile: Option<String>,
    #[allow(dead_code)]
    pub gateway_settings: Option<PathBuf>,
    #[allow(dead_code)]
    pub paths: Option<toml::Value>,
    #[allow(dead_code)]
    pub instance: Option<toml::Value>,
    #[serde(default = "default_http_addr")]
    pub supervisor_addr: String,
    pub llm: Option<LlmConfig>,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub processes: BTreeMap<String, ProcessSpec>,
    #[serde(default)]
    pub profiles: BTreeMap<String, RuntimeProfile>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct RuntimeProfile {
    #[serde(default)]
    pub processes: BTreeMap<String, ProcessSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    pub base_url: String,
    #[serde(default = "default_llm_health_path")]
    pub health_path: String,
}

fn default_llm_health_path() -> String {
    DEFAULT_LLM_HEALTH_PATH.to_string()
}

impl LlmConfig {
    pub fn validate(&self) -> Result<()> {
        let base = self.base_url.trim();
        if base.is_empty()
            || base.chars().any(char::is_whitespace)
            || (!base.starts_with("http://") && !base.starts_with("https://"))
        {
            bail!("llm.base_url must be a non-empty http:// or https:// URL without whitespace");
        }
        let path = self.health_path.trim();
        if path.is_empty() || !path.starts_with('/') || path.chars().any(char::is_whitespace) {
            bail!("llm.health_path must start with '/' and contain no whitespace");
        }
        Ok(())
    }

    pub fn normalized_base_url(&self) -> String {
        self.base_url.trim().trim_end_matches('/').to_string()
    }

    pub fn derived_health_url(&self) -> String {
        format!("{}{}", self.normalized_base_url(), self.health_path.trim())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandDescriptor {
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub shell: bool,
    pub unix: Option<PlatformCommandOverride>,
    pub windows: Option<PlatformCommandOverride>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlatformCommandOverride {
    pub program: Option<String>,
    pub args: Option<Vec<String>>,
    pub shell: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub shell: bool,
}

impl CommandDescriptor {
    pub fn validate_shape(&self, process_id: &str) -> Result<()> {
        if let Some(program) = &self.program {
            require_nonempty(program, &format!("process '{process_id}' command.program"))?;
        }
        for (platform_name, override_spec) in [("unix", &self.unix), ("windows", &self.windows)] {
            if let Some(ov) = override_spec {
                if let Some(program) = &ov.program {
                    require_nonempty(
                        program,
                        &format!("process '{process_id}' command.{platform_name}.program"),
                    )?;
                }
                let eff_shell = ov.shell.unwrap_or(self.shell);
                let eff_args = ov.args.as_ref().unwrap_or(&self.args);
                if eff_shell && !eff_args.is_empty() {
                    bail!(
                        "process '{process_id}' command.args must be empty when shell = true ({platform_name})"
                    );
                }
                let eff_program = ov.program.as_ref().or(self.program.as_ref());
                if eff_program.is_none() {
                    bail!("process '{process_id}' command.{platform_name} has no resolved program");
                }
            }
        }
        if self.unix.is_none() || self.windows.is_none() {
            // Check base form if at least one platform falls back to base.
            if self.program.is_none() {
                bail!(
                    "process '{process_id}' command.program is required when not overridden for both unix and windows"
                );
            }
            if self.shell && !self.args.is_empty() {
                bail!("process '{process_id}' command.args must be empty when shell = true");
            }
        }
        Ok(())
    }

    pub fn resolve_for_platform(
        &self,
        process_id: &str,
        cwd: Option<&Path>,
        base_dir: &Path,
        is_windows: bool,
    ) -> Result<ResolvedCommand> {
        let ov = if is_windows {
            self.windows.as_ref()
        } else {
            self.unix.as_ref()
        };
        let program = ov
            .and_then(|o| o.program.clone())
            .or_else(|| self.program.clone())
            .with_context(|| {
                format!("managed process '{process_id}' is missing command.program")
            })?;
        require_nonempty(&program, &format!("process '{process_id}' command.program"))?;
        let args = ov
            .and_then(|o| o.args.clone())
            .unwrap_or_else(|| self.args.clone());
        let shell = ov.and_then(|o| o.shell).unwrap_or(self.shell);
        if shell && !args.is_empty() {
            bail!("process '{process_id}' command.args must be empty when shell = true");
        }
        let resolved_program = if !shell
            && (program.contains('/') || program.contains('\\'))
            && !Path::new(&program).is_absolute()
        {
            let anchor = cwd.unwrap_or(base_dir);
            resolve_path(anchor, Path::new(&program))?
                .to_str()
                .context("resolved program path is not Unicode")?
                .to_string()
        } else {
            program
        };
        Ok(ResolvedCommand {
            program: resolved_program,
            args,
            shell,
        })
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum EnvValueSpec {
    Literal(String),
    EnvRef(EnvVarRef),
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EnvVarRef {
    pub env: String,
}

/// Declarative specification for a single process in the runtime topology.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProcessSpec {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub label: Option<String>,
    #[serde(default)]
    pub launch: LaunchMode,
    #[serde(default)]
    pub criticality: Criticality,
    #[serde(default)]
    pub restart: RestartPolicy,
    pub command: Option<CommandDescriptor>,
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, EnvValueSpec>,
    #[serde(default)]
    pub bind: BTreeMap<String, String>,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub capabilities: BTreeMap<String, CapabilitySpec>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub endpoints: BTreeMap<String, String>,
    pub health_url: Option<String>,
    pub poll_interval_ms: Option<u64>,
    #[serde(default)]
    pub max_restarts: Option<u32>,
    #[serde(default)]
    pub restart_window_secs: Option<u64>,
}

/// Gateway capability overrides validated in the deployment file and passed via startup config.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CapabilitySpec {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    pub criticality: Option<Criticality>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    Eager,
    OnDemand,
    External,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Criticality {
    Required,
    DegradedUsable,
    Optional,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    Never,
    OnFailure,
    KeepAlive,
}

// ── Versioned Child Startup Payloads (schema_version = 1) ──────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StartupScope {
    pub instance_id: String,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayBindConfig {
    pub ws_addr: String,
    pub grpc_addr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayEndpointsConfig {
    pub supervisor_url: String,
    pub talker_addr: String,
    pub listener_grpc_addr: String,
    pub listener_audio_addr: String,
    pub reasoner_addr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayCapabilitiesConfig {
    pub listener_enabled: bool,
    pub talker_expected: bool,
    pub reasoner_expected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayStartupConfig {
    pub schema_version: u32,
    pub scope: StartupScope,
    pub manifest_path: PathBuf,
    pub settings_path: PathBuf,
    pub bind: GatewayBindConfig,
    pub endpoints: GatewayEndpointsConfig,
    pub capabilities: GatewayCapabilitiesConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VoiceBindConfig {
    pub talker_grpc: String,
    pub listener_grpc: String,
    pub listener_audio_host: String,
    pub listener_audio_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct VoiceStartupConfig {
    pub schema_version: u32,
    pub scope: StartupScope,
    pub bind: VoiceBindConfig,
    pub llm_base_url: String,
    pub disable_dotenv: bool,
}

// ── Pinned Deployment Snapshot & Redacted Diagnostics/Plan ─────────

#[derive(Debug, Clone)]
pub struct ResolvedProcess {
    pub spec: ProcessSpec,
    pub base_command: Option<ResolvedCommand>,
    pub launch_command: Option<ResolvedCommand>,
    pub env: BTreeMap<String, String>,
    pub env_keys: Vec<String>,
    pub env_refs: BTreeMap<String, String>,
    pub stdin_payload: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct ResolvedDeployment {
    pub selection: DeploymentSelection,
    pub scope: SessionScope,
    pub supervisor_addr: SocketAddr,
    pub supervisor_origin: String,
    pub gateway_http_target: Option<String>,
    pub gateway_ws_target: Option<String>,
    pub config: RuntimeConfig,
    pub base_dir: PathBuf,
    pub processes: BTreeMap<String, ResolvedProcess>,
    pub gateway_startup: Option<GatewayStartupConfig>,
    pub voice_startup: Option<VoiceStartupConfig>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnosticsReport {
    pub scope: String,
    pub valid: bool,
    pub selection: DiagnosticsSelection,
    pub instance: DiagnosticsInstance,
    pub capabilities: DiagnosticsCapabilities,
    pub processes: BTreeMap<String, DiagnosticsProcess>,
    pub sources: BTreeMap<String, String>,
    pub overridden_sources: BTreeMap<String, Vec<String>>,
    pub launch_configuration_trust: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnosticsSelection {
    pub runtime_config: PathBuf,
    pub profile: Option<String>,
    pub gateway_settings: PathBuf,
    pub path_mode: &'static str,
    pub data_root: PathBuf,
    pub manifest: PathBuf,
    pub instance_directory: PathBuf,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnosticsInstance {
    pub instance_id: String,
    pub default_session_id: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnosticsCapabilities {
    pub sandbox_enabled: bool,
    pub sandbox_backend: &'static str,
    pub listener_enabled: bool,
    pub talker_expected: bool,
    pub reasoner_expected: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiagnosticsProcess {
    pub enabled: bool,
    pub launch: LaunchMode,
    pub criticality: Criticality,
    pub restart: RestartPolicy,
    pub cwd: Option<PathBuf>,
    pub has_command: bool,
    pub shell: Option<bool>,
    pub provides: Vec<String>,
    pub bind_keys: Vec<String>,
    pub endpoint_keys: Vec<String>,
    pub env_keys: Vec<String>,
    pub env_refs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlanProcessDescriptor {
    pub enabled: bool,
    pub launch: LaunchMode,
    pub criticality: Criticality,
    pub restart: RestartPolicy,
    pub cwd: Option<PathBuf>,
    pub command: Option<ResolvedCommand>,
    pub env_keys: Vec<String>,
    pub env_refs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlanServices {
    pub gateway: Option<GatewayStartupConfig>,
    pub voice_stack: Option<VoiceStartupConfig>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolvedPlanOutput {
    pub schema_version: u32,
    pub supervisor_addr: String,
    pub supervisor_origin: String,
    pub gateway_http_target: Option<String>,
    pub gateway_ws_target: Option<String>,
    pub scope: StartupScope,
    pub processes: BTreeMap<String, PlanProcessDescriptor>,
    pub services: PlanServices,
    pub diagnostics: DiagnosticsReport,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstanceManifest {
    schema_version: u32,
    instance_id: String,
    default_session_id: String,
}

/// Resolve the selected deployment once into a pinned snapshot shared across
/// `run`, `resolve-plan`, `validate-config`, and `show-config`.
pub fn resolve_deployment(options: DeploymentOptions) -> Result<ResolvedDeployment> {
    let selection = DeploymentSelection::discover(options)?;
    resolve_deployment_from_selection(selection, std::env::vars_os().collect())
}

pub fn resolve_deployment_from_selection(
    selection: DeploymentSelection,
    host_env: Vec<(OsString, OsString)>,
) -> Result<ResolvedDeployment> {
    let resolved_runtime = RuntimeConfig::load_selected(&selection)?;
    validate_gateway_settings_syntax(&selection)?;
    let scope = validate_instance_readonly(&selection)?;
    let supervisor_addr: SocketAddr = resolved_runtime
        .config
        .supervisor_addr
        .parse()
        .context("invalid supervisor_addr socket address")?;
    if supervisor_addr.port() == 0 {
        bail!("supervisor_addr must use an explicit non-zero port");
    }
    let supervisor_origin = format!("http://{supervisor_addr}");

    let startup_scope = StartupScope {
        instance_id: scope.instance_id().to_string(),
        session_id: scope.session_id().to_string(),
    };
    let manifest_path = selection.require_manifest()?.to_path_buf();

    let gateway_spec = resolved_runtime.config.processes.get("gateway");
    let voice_spec = resolved_runtime.config.processes.get("voice_stack");
    let reasoner_spec = resolved_runtime.config.processes.get("reasoner");

    let listener_enabled = voice_spec
        .map(|spec| {
            spec.enabled
                && spec
                    .capabilities
                    .get("listener")
                    .map(|cap| cap.enabled)
                    .unwrap_or(true)
        })
        .unwrap_or(true);
    let talker_expected = voice_spec.map(ProcessSpec::is_expected).unwrap_or(false);
    let reasoner_expected = reasoner_spec.map(ProcessSpec::is_expected).unwrap_or(false);

    let gateway_ws_endpoint = gateway_spec
        .filter(|g| g.enabled)
        .and_then(|s| s.endpoints.get("websocket"));
    let (gateway_http_target, gateway_ws_target) = match gateway_ws_endpoint {
        Some(endpoint) => {
            let (http_t, ws_t) = derive_http_and_ws_targets(endpoint)?;
            (Some(http_t), Some(ws_t))
        }
        None => (None, None),
    };

    let gateway_startup = if let Some(gw) = gateway_spec.filter(|g| g.enabled) {
        let ws_addr = gw
            .bind
            .get("websocket")
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:8080".into());
        let grpc_addr = gw
            .bind
            .get("grpc")
            .cloned()
            .unwrap_or_else(|| "0.0.0.0:50051".into());
        if gw.is_managed() {
            if !gw.bind.contains_key("websocket") || !gw.bind.contains_key("grpc") {
                bail!("managed gateway requires bind.websocket and bind.grpc");
            }
            if !gw.endpoints.contains_key("websocket") || !gw.endpoints.contains_key("grpc") {
                bail!("managed gateway requires endpoints.websocket and endpoints.grpc");
            }
        }
        ws_addr
            .parse::<SocketAddr>()
            .context("invalid gateway bind.websocket socket address")?;
        grpc_addr
            .parse::<SocketAddr>()
            .context("invalid gateway bind.grpc socket address")?;

        let talker_addr = voice_spec
            .filter(|v| v.enabled)
            .and_then(|v| v.endpoints.get("talker_grpc"))
            .cloned()
            .unwrap_or_else(|| "http://127.0.0.1:50053".into());
        let listener_grpc_addr = voice_spec
            .filter(|v| v.enabled)
            .and_then(|v| v.endpoints.get("listener_grpc"))
            .cloned()
            .unwrap_or_else(|| "http://127.0.0.1:50055".into());
        let listener_audio_addr = voice_spec
            .filter(|v| v.enabled)
            .and_then(|v| v.endpoints.get("listener_audio"))
            .cloned()
            .unwrap_or_else(|| "127.0.0.1:50056".into());
        let reasoner_addr = reasoner_spec
            .filter(|r| r.enabled)
            .and_then(|r| r.endpoints.get("grpc"))
            .cloned()
            .unwrap_or_else(|| "http://127.0.0.1:50054".into());

        Some(GatewayStartupConfig {
            schema_version: STARTUP_CONFIG_SCHEMA_VERSION,
            scope: startup_scope.clone(),
            manifest_path: manifest_path.clone(),
            settings_path: selection.gateway_settings.clone(),
            bind: GatewayBindConfig { ws_addr, grpc_addr },
            endpoints: GatewayEndpointsConfig {
                supervisor_url: supervisor_origin.clone(),
                talker_addr,
                listener_grpc_addr,
                listener_audio_addr,
                reasoner_addr,
            },
            capabilities: GatewayCapabilitiesConfig {
                listener_enabled,
                talker_expected,
                reasoner_expected,
            },
        })
    } else {
        None
    };

    let voice_startup = if let Some(voice) = voice_spec.filter(|v| v.enabled) {
        let llm = resolved_runtime
            .config
            .llm
            .as_ref()
            .context("[llm].base_url is required when voice_stack is configured")?;
        let talker_grpc = voice
            .bind
            .get("talker_grpc")
            .cloned()
            .unwrap_or_else(|| "0.0.0.0:50053".into());
        let listener_grpc = voice
            .bind
            .get("listener_grpc")
            .cloned()
            .unwrap_or_else(|| "0.0.0.0:50055".into());
        let listener_audio_raw = voice
            .bind
            .get("listener_audio")
            .map(String::as_str)
            .unwrap_or("0.0.0.0:50056");
        let (listener_audio_host, listener_audio_port) = parse_host_port(listener_audio_raw)
            .context("invalid voice_stack bind.listener_audio address")?;
        if voice.is_managed() {
            if !voice.bind.contains_key("talker_grpc")
                || !voice.bind.contains_key("listener_grpc")
                || !voice.bind.contains_key("listener_audio")
            {
                bail!(
                    "managed voice_stack requires bind.talker_grpc, bind.listener_grpc, and bind.listener_audio"
                );
            }
            if !voice.endpoints.contains_key("talker_grpc")
                || !voice.endpoints.contains_key("listener_grpc")
                || !voice.endpoints.contains_key("listener_audio")
            {
                bail!(
                    "managed voice_stack requires endpoints.talker_grpc, endpoints.listener_grpc, and endpoints.listener_audio"
                );
            }
        }
        Some(VoiceStartupConfig {
            schema_version: STARTUP_CONFIG_SCHEMA_VERSION,
            scope: startup_scope,
            bind: VoiceBindConfig {
                talker_grpc,
                listener_grpc,
                listener_audio_host,
                listener_audio_port,
            },
            llm_base_url: llm.normalized_base_url(),
            disable_dotenv: true,
        })
    } else {
        None
    };

    let mut processes = BTreeMap::new();
    for (id, spec) in &resolved_runtime.config.processes {
        let (env, env_keys, env_refs) = resolve_process_env(id, &spec.env, &host_env)?;
        let base_command = spec
            .command
            .as_ref()
            .map(|cmd| {
                cmd.resolve_for_platform(
                    id,
                    spec.cwd.as_deref(),
                    &resolved_runtime.base_dir,
                    cfg!(windows),
                )
            })
            .transpose()?;

        if spec.is_managed() && base_command.is_none() {
            bail!("managed process '{id}' requires a structured [command] descriptor");
        }

        let (launch_command, stdin_payload) = match (id.as_str(), base_command.clone()) {
            ("gateway", Some(mut cmd)) if spec.is_managed() => {
                if cmd.shell {
                    bail!("managed process 'gateway' does not allow shell = true");
                }
                let startup = gateway_startup
                    .as_ref()
                    .context("gateway startup config missing")?;
                let payload = serde_json::to_vec(startup)?;
                cmd.args
                    .extend(["run".into(), "--startup-config".into(), "-".into()]);
                (Some(cmd), Some(payload))
            }
            ("voice_stack", Some(mut cmd)) if spec.is_managed() => {
                if cmd.shell {
                    bail!("managed process 'voice_stack' does not allow shell = true");
                }
                let startup = voice_startup
                    .as_ref()
                    .context("voice_stack startup config missing")?;
                let payload = serde_json::to_vec(startup)?;
                cmd.args.extend(["--startup-config".into(), "-".into()]);
                (Some(cmd), Some(payload))
            }
            (_, cmd) => (cmd, None),
        };

        processes.insert(
            id.clone(),
            ResolvedProcess {
                spec: spec.clone(),
                base_command,
                launch_command,
                env,
                env_keys,
                env_refs,
                stdin_payload,
            },
        );
    }

    Ok(ResolvedDeployment {
        selection,
        scope,
        supervisor_addr,
        supervisor_origin,
        gateway_http_target,
        gateway_ws_target,
        config: resolved_runtime.config,
        base_dir: resolved_runtime.base_dir,
        processes,
        gateway_startup,
        voice_startup,
    })
}

impl ResolvedDeployment {
    pub fn diagnostics(&self) -> DiagnosticsReport {
        let manifest = self.selection.manifest.clone().unwrap_or_default();
        let instance_directory = manifest.parent().map(Path::to_path_buf).unwrap_or_default();
        let listener_enabled = self
            .gateway_startup
            .as_ref()
            .map(|g| g.capabilities.listener_enabled)
            .unwrap_or(true);
        let talker_expected = self
            .gateway_startup
            .as_ref()
            .map(|g| g.capabilities.talker_expected)
            .unwrap_or(false);
        let reasoner_expected = self
            .gateway_startup
            .as_ref()
            .map(|g| g.capabilities.reasoner_expected)
            .unwrap_or(false);

        let processes = self
            .processes
            .iter()
            .map(|(name, proc_entry)| {
                (
                    name.clone(),
                    DiagnosticsProcess {
                        enabled: proc_entry.spec.enabled,
                        launch: proc_entry.spec.launch,
                        criticality: proc_entry.spec.criticality,
                        restart: proc_entry.spec.restart,
                        cwd: proc_entry.spec.cwd.clone(),
                        has_command: proc_entry.launch_command.is_some(),
                        shell: proc_entry.launch_command.as_ref().map(|c| c.shell),
                        provides: proc_entry.spec.provides.clone(),
                        bind_keys: proc_entry.spec.bind.keys().cloned().collect(),
                        endpoint_keys: proc_entry.spec.endpoints.keys().cloned().collect(),
                        env_keys: proc_entry.env_keys.clone(),
                        env_refs: proc_entry.env_refs.clone(),
                    },
                )
            })
            .collect();

        DiagnosticsReport {
            scope: "deployment-config".into(),
            valid: true,
            selection: DiagnosticsSelection {
                runtime_config: self.selection.runtime_config.clone(),
                profile: self.selection.profile.clone(),
                gateway_settings: self.selection.gateway_settings.clone(),
                path_mode: self.selection.path_mode.as_str(),
                data_root: self.selection.data_root.clone(),
                manifest,
                instance_directory,
            },
            instance: DiagnosticsInstance {
                instance_id: self.scope.instance_id().to_string(),
                default_session_id: self.scope.session_id().to_string(),
            },
            capabilities: DiagnosticsCapabilities {
                sandbox_enabled: self.config.sandbox.enabled,
                sandbox_backend: match self.config.sandbox.backend {
                    SandboxBackendKind::Native => "native",
                    SandboxBackendKind::Docker => "docker",
                    SandboxBackendKind::Bubblewrap => "bubblewrap",
                    SandboxBackendKind::JobObject => "job_object",
                },
                listener_enabled,
                talker_expected,
                reasoner_expected,
            },
            processes,
            sources: self.selection.sources.clone(),
            overridden_sources: self.selection.overridden_sources.clone(),
            launch_configuration_trust:
                "deployment files contain trusted executable launch instructions",
        }
    }

    pub fn plan_output(&self) -> ResolvedPlanOutput {
        let processes = self
            .processes
            .iter()
            .map(|(name, proc_entry)| {
                (
                    name.clone(),
                    PlanProcessDescriptor {
                        enabled: proc_entry.spec.enabled,
                        launch: proc_entry.spec.launch,
                        criticality: proc_entry.spec.criticality,
                        restart: proc_entry.spec.restart,
                        cwd: proc_entry.spec.cwd.clone(),
                        command: proc_entry.launch_command.clone(),
                        env_keys: proc_entry.env_keys.clone(),
                        env_refs: proc_entry.env_refs.clone(),
                    },
                )
            })
            .collect();

        ResolvedPlanOutput {
            schema_version: RESOLVE_PLAN_SCHEMA_VERSION,
            supervisor_addr: self.supervisor_addr.to_string(),
            supervisor_origin: self.supervisor_origin.clone(),
            gateway_http_target: self.gateway_http_target.clone(),
            gateway_ws_target: self.gateway_ws_target.clone(),
            scope: StartupScope {
                instance_id: self.scope.instance_id().to_string(),
                session_id: self.scope.session_id().to_string(),
            },
            processes,
            services: PlanServices {
                gateway: self.gateway_startup.clone(),
                voice_stack: self.voice_startup.clone(),
            },
            diagnostics: self.diagnostics(),
        }
    }
}

/// Supervisor validates Gateway settings TOML syntax without duplicating its
/// component schema; Gateway validates its typed settings on `run` / `validate-config` / `init-instance`.
pub fn validate_gateway_settings_syntax(selection: &DeploymentSelection) -> Result<()> {
    let contents = std::fs::read_to_string(&selection.gateway_settings).map_err(|error| {
        anyhow::anyhow!(
            "cannot read selected Gateway settings {}: {error}",
            selection.gateway_settings.display()
        )
    })?;
    toml::from_str::<toml::Value>(&contents)
        .map_err(|error| toml_error("selected Gateway settings syntax", &contents, &error))?;
    Ok(())
}

/// Read-only preflight: no directories, ports, resource allocations, or leases.
pub fn validate_instance_readonly(selection: &DeploymentSelection) -> Result<SessionScope> {
    let manifest_path = selection.require_manifest()?;
    let contents = std::fs::read_to_string(manifest_path)?;
    let manifest: InstanceManifest = toml::from_str(&contents)
        .map_err(|error| toml_error("instance manifest", &contents, &error))?;
    if manifest.schema_version != 1 {
        bail!(
            "unsupported instance manifest schema version {}",
            manifest.schema_version
        );
    }
    let scope = SessionScope::parse(&manifest.instance_id, &manifest.default_session_id)?;
    let instance_dir = validate_manifest_location(manifest_path, &manifest.instance_id)?;
    for name in ["SOUL.md", "IDENTITY.md"] {
        let path = instance_dir.join(name);
        if !path.is_file() {
            bail!(
                "required persona path is not a regular file: {}",
                path.display()
            );
        }
        std::fs::read_to_string(&path).map_err(|error| {
            anyhow::anyhow!(
                "cannot read required persona file {}: {error}",
                path.display()
            )
        })?;
    }
    let rag_db = instance_dir.join("kaguya.db");
    if rag_db.try_exists()? {
        if !rag_db.is_file() {
            bail!(
                "instance RAG database is not a regular file: {}",
                rag_db.display()
            );
        }
        std::fs::File::open(&rag_db).map_err(|error| {
            anyhow::anyhow!(
                "cannot read instance RAG database {}: {error}",
                rag_db.display()
            )
        })?;
    }
    Ok(scope)
}

fn resolve_process_env(
    process_id: &str,
    declared: &BTreeMap<String, EnvValueSpec>,
    host_env: &[(OsString, OsString)],
) -> Result<(
    BTreeMap<String, String>,
    Vec<String>,
    BTreeMap<String, String>,
)> {
    let mut resolved = BTreeMap::new();
    let mut env_keys = Vec::new();
    let mut env_refs = BTreeMap::new();

    for (key, value_spec) in declared {
        require_nonempty(key, &format!("process '{process_id}' env key"))?;
        if key.to_ascii_uppercase().starts_with("KAGUYA_") {
            bail!(
                "process '{process_id}' env key '{key}' is reserved; KAGUYA_* variables cannot be set in process env"
            );
        }
        env_keys.push(key.clone());
        match value_spec {
            EnvValueSpec::Literal(value) => {
                resolved.insert(key.clone(), value.clone());
            }
            EnvValueSpec::EnvRef(EnvVarRef { env: var_name }) => {
                require_nonempty(
                    var_name,
                    &format!("process '{process_id}' env.{key}.env variable name"),
                )?;
                let Some(raw_val) = lookup_env_from_iter(var_name, host_env.iter().cloned()) else {
                    bail!(
                        "process '{process_id}' env.{key} references unset host environment variable '{var_name}'"
                    );
                };
                let val = raw_val.into_string().map_err(|_| {
                    anyhow::anyhow!(
                        "process '{process_id}' env.{key} references non-Unicode host environment variable '{var_name}'"
                    )
                })?;
                if val.trim().is_empty() {
                    bail!(
                        "process '{process_id}' env.{key} references empty host environment variable '{var_name}'"
                    );
                }
                env_refs.insert(key.clone(), var_name.clone());
                resolved.insert(key.clone(), val);
            }
        }
    }

    Ok((resolved, env_keys, env_refs))
}

pub(crate) fn derive_http_and_ws_targets(endpoint: &str) -> Result<(String, String)> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        bail!("gateway websocket endpoint must not be empty");
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        Ok((format!("http://{rest}"), format!("ws://{rest}")))
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        Ok((format!("https://{rest}"), format!("wss://{rest}")))
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        Ok((format!("http://{rest}"), format!("ws://{rest}")))
    } else if let Some(rest) = trimmed.strip_prefix("wss://") {
        Ok((format!("https://{rest}"), format!("wss://{rest}")))
    } else {
        Ok((format!("http://{trimmed}"), format!("ws://{trimmed}")))
    }
}

impl RuntimeConfig {
    pub fn load_selected(selection: &DeploymentSelection) -> Result<ResolvedRuntimeConfig> {
        let content = std::fs::read_to_string(&selection.runtime_config)?;
        let mut config = RuntimeConfigFile::parse(&content, selection.profile.clone())?;
        let base_dir = selection
            .runtime_config
            .parent()
            .ok_or_else(|| anyhow::anyhow!("selected runtime configuration has no parent"))?
            .to_path_buf();
        if !base_dir.is_absolute() {
            bail!("selected runtime configuration must be absolute");
        }
        for process in config.processes.values_mut() {
            if let Some(cwd) = &process.cwd {
                process.cwd = Some(resolve_path(&base_dir, cwd)?);
            }
        }
        Ok(ResolvedRuntimeConfig { config, base_dir })
    }

    pub fn gateway_grpc_endpoint(&self) -> Option<&str> {
        self.processes
            .get("gateway")
            .and_then(|gateway| gateway.endpoints.get("grpc"))
            .map(String::as_str)
    }
}

impl RuntimeConfigFile {
    fn parse(content: &str, profile_override: Option<String>) -> Result<RuntimeConfig> {
        let file = toml::from_str::<RuntimeConfigFile>(content)
            .map_err(|error| toml_error("Supervisor runtime topology", content, &error))?;
        if let Some(llm) = &file.llm {
            llm.validate()?;
        }
        let selected_profile = profile_override.or(file.profile.clone());
        let mut processes = if let Some(profile) = selected_profile.as_deref() {
            match file.profiles.get(profile) {
                Some(profile_config) => profile_config.processes.clone(),
                None => bail!("runtime profile '{profile}' is not defined"),
            }
        } else {
            if !file.profiles.is_empty() {
                bail!("runtime profile must be selected when named profiles are defined");
            }
            file.processes
        };
        validate_runtime_topology(&mut processes, file.llm.as_ref())?;

        Ok(RuntimeConfig {
            profile: selected_profile,
            supervisor_addr: file.supervisor_addr,
            llm: file.llm,
            sandbox: file.sandbox,
            processes,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRuntimeConfig {
    pub config: RuntimeConfig,
    pub base_dir: PathBuf,
}

impl ProcessSpec {
    pub fn label(&self, id: &str) -> String {
        self.label.clone().unwrap_or_else(|| display_name(id))
    }

    pub fn is_managed(&self) -> bool {
        self.enabled && self.launch != LaunchMode::External
    }

    pub fn is_eager_managed(&self) -> bool {
        self.is_managed() && self.launch == LaunchMode::Eager
    }

    pub fn is_expected(&self) -> bool {
        self.enabled
            && self.launch != LaunchMode::External
            && self.criticality != Criticality::Optional
    }

    pub fn process_spec(
        &self,
        id: &str,
        base_dir: &Path,
        command_override: Option<ResolvedCommand>,
        env_override: Option<BTreeMap<String, String>>,
        stdin_payload: Option<Vec<u8>>,
    ) -> Result<ManagedProcessSpec> {
        let command = match command_override {
            Some(cmd) => cmd,
            None => self
                .command
                .as_ref()
                .with_context(|| format!("managed process '{id}' is missing command"))?
                .resolve_for_platform(id, self.cwd.as_deref(), base_dir, cfg!(windows))?,
        };
        let env = match env_override {
            Some(env) => env,
            None => self
                .env
                .iter()
                .filter_map(|(k, v)| match v {
                    EnvValueSpec::Literal(s) => Some((k.clone(), s.clone())),
                    EnvValueSpec::EnvRef(_) => None,
                })
                .collect(),
        };
        Ok(ManagedProcessSpec::new(id.to_string(), command)
            .with_cwd(self.cwd.clone())
            .with_env(env)
            .with_stdin_payload(stdin_payload)
            .with_restart_policy(self.restart.into()))
    }

    pub fn poll_interval(&self) -> Duration {
        Duration::from_millis(self.poll_interval_ms.unwrap_or(5_000))
    }
}

impl From<RestartPolicy> for ManagedProcessRestartPolicy {
    fn from(value: RestartPolicy) -> Self {
        match value {
            RestartPolicy::Never => Self::Never,
            RestartPolicy::OnFailure => Self::OnFailure,
            RestartPolicy::KeepAlive => Self::KeepAlive,
        }
    }
}

impl Default for LaunchMode {
    fn default() -> Self {
        Self::External
    }
}

impl Default for Criticality {
    fn default() -> Self {
        Self::Optional
    }
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self::Never
    }
}

fn default_enabled() -> bool {
    true
}

// ── Supervisor-owned code-execution sandbox provider ───────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackendKind {
    #[default]
    Native,
    Docker,
    Bubblewrap,
    JobObject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxModeKind {
    #[default]
    SingleUser,
    Hosted,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SandboxConfig {
    #[serde(default = "sandbox_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub backend: SandboxBackendKind,
    #[serde(default)]
    pub mode: SandboxModeKind,
    #[serde(default = "sandbox_timeout")]
    pub default_timeout_secs: u64,
    #[serde(default = "sandbox_output")]
    pub max_output_bytes: usize,
    #[serde(default = "sandbox_image")]
    pub image: String,
    #[serde(default)]
    pub pool_size: usize,
    #[serde(default = "sandbox_memory")]
    pub memory_limit_mb: u64,
    #[serde(default = "sandbox_pids")]
    pub pids_limit: u64,
    #[serde(default = "sandbox_cpus")]
    pub cpus: f64,
    #[serde(default)]
    pub network: bool,
    #[serde(default = "sandbox_languages")]
    pub allowed_languages: Vec<String>,
}

fn sandbox_enabled() -> bool {
    true
}

fn sandbox_timeout() -> u64 {
    30
}

fn sandbox_output() -> usize {
    16 * 1024
}

fn sandbox_image() -> String {
    "kaguya-sandbox:latest".into()
}

fn sandbox_memory() -> u64 {
    512
}

fn sandbox_pids() -> u64 {
    128
}

fn sandbox_cpus() -> f64 {
    1.0
}

fn sandbox_languages() -> Vec<String> {
    vec!["python".into(), "node".into(), "bash".into()]
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: sandbox_enabled(),
            backend: SandboxBackendKind::default(),
            mode: SandboxModeKind::default(),
            default_timeout_secs: sandbox_timeout(),
            max_output_bytes: sandbox_output(),
            image: sandbox_image(),
            pool_size: 0,
            memory_limit_mb: sandbox_memory(),
            pids_limit: sandbox_pids(),
            cpus: sandbox_cpus(),
            network: false,
            allowed_languages: sandbox_languages(),
        }
    }
}

fn default_http_addr() -> String {
    "127.0.0.1:3001".to_string()
}

/// Strictly parse `host:port` (or `[ipv6]:port`) without scheme, path, or port 0.
pub fn parse_host_port(addr: &str) -> Result<(String, u16)> {
    let trimmed = addr.trim();
    if trimmed.is_empty()
        || trimmed.contains("://")
        || trimmed.contains('/')
        || trimmed.chars().any(char::is_whitespace)
    {
        bail!("address must be host:port without scheme or path");
    }
    let (host, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, port_str) = rest
            .split_once("]:")
            .context("IPv6 address must be [host]:port")?;
        (host, port_str)
    } else {
        let Some((host, port_str)) = trimmed.rsplit_once(':') else {
            bail!("address must include an explicit :port");
        };
        if host.contains(':') {
            bail!("unbracketed IPv6 host requires [host]:port");
        }
        (host, port_str)
    };
    if host.trim().is_empty() {
        bail!("host must not be empty");
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| anyhow::anyhow!("port must be a number between 1 and 65535"))?;
    if port == 0 {
        bail!("port must be between 1 and 65535");
    }
    Ok((host.to_string(), port))
}

fn validate_runtime_topology(
    processes: &mut BTreeMap<String, ProcessSpec>,
    llm: Option<&LlmConfig>,
) -> Result<()> {
    for (process_id, process) in processes.iter_mut() {
        if let Some(command) = &process.command {
            command.validate_shape(process_id)?;
        }
        for key in process.env.keys() {
            if key.trim().is_empty() {
                bail!("runtime process '{process_id}' env key must not be empty");
            }
            if key.to_ascii_uppercase().starts_with("KAGUYA_") {
                bail!(
                    "runtime process '{process_id}' env key '{key}' is reserved; KAGUYA_* variables cannot be configured in process env"
                );
            }
        }
        if process_id == "llm_server" {
            if process.health_url.is_some() {
                bail!(
                    "runtime process 'llm_server' must not set health_url; it is derived from [llm]"
                );
            }
            if process.enabled {
                let llm = llm.context("[llm] table is required when llm_server is configured")?;
                process.health_url = Some(llm.derived_health_url());
            }
        }
        if process_id == "voice_stack" && process.enabled && llm.is_none() {
            bail!("[llm] table is required when voice_stack is configured");
        }

        for (endpoint_name, bind_addr) in &process.bind {
            let Ok((_, bind_port)) = parse_host_port(bind_addr) else {
                bail!(
                    "runtime process '{process_id}' bind.{endpoint_name} must be a valid host:port with explicit non-zero port"
                );
            };
            let Some(connect_addr) = process.endpoints.get(endpoint_name) else {
                continue;
            };
            let Some(connect_port) = endpoint_port(connect_addr) else {
                bail!(
                    "runtime process '{process_id}' endpoints.{endpoint_name} has no explicit port"
                );
            };
            if bind_port.to_string() != connect_port {
                bail!(
                    "runtime process '{process_id}' bind/endpoints port mismatch for '{endpoint_name}'"
                );
            }
        }
    }
    Ok(())
}

fn endpoint_port(addr: &str) -> Option<String> {
    let after_scheme = addr.split_once("://").map_or(addr, |(_, rest)| rest);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = authority.strip_prefix('[') {
        return rest
            .split_once("]:")
            .map(|(_, port)| port.trim().to_string())
            .filter(|port| !port.is_empty());
    }
    authority
        .rsplit_once(':')
        .map(|(_, port)| port.trim().to_string())
        .filter(|port| !port.is_empty())
}

pub(crate) fn display_name(id: &str) -> String {
    id.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_capability_overrides_and_deny_unknown_fields_are_enforced() {
        let config = RuntimeConfigFile::parse(
            r#"
            [llm]
            base_url = "http://localhost:1234"
            [processes.voice_stack.capabilities.listener]
            enabled = false
            criticality = "optional"
            "#,
            None,
        )
        .unwrap();
        assert!(!config.processes["voice_stack"].capabilities["listener"].enabled);
        for content in [
            "unknown_root = true\n",
            "[processes.voice_stack]\nstale_setting = true\n",
            "[processes.voice_stack.capabilities.listener]\nstale_setting = true\n",
            "[sandbox]\nworkspace_root = '../old-workspace'\n",
            "[llm]\nbase_url = 'http://localhost:1234'\nextra = 1\n",
            "[processes.gateway.command]\nprogram = 'cargo'\nextra = true\n",
            "[processes.gateway]\ncommand_win32 = 'cargo'\n",
        ] {
            assert!(
                RuntimeConfigFile::parse(content, None).is_err(),
                "expected rejection for:\n{content}"
            );
        }
    }

    #[test]
    fn llm_derives_health_url_and_rejects_duplicate_health_url_on_llm_server() {
        let config = RuntimeConfigFile::parse(
            r#"
            [llm]
            base_url = "http://localhost:1234/"
            health_path = "/v1/models"
            [processes.llm_server]
            launch = "external"
            "#,
            None,
        )
        .unwrap();
        assert_eq!(
            config.processes["llm_server"].health_url.as_deref(),
            Some("http://localhost:1234/v1/models")
        );

        let err = RuntimeConfigFile::parse(
            r#"
            [llm]
            base_url = "http://localhost:1234"
            [processes.llm_server]
            launch = "external"
            health_url = "http://localhost:1234/v1/models"
            "#,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("llm_server"));
    }

    #[test]
    fn command_descriptor_resolves_relative_program_against_cwd_and_rejects_shell_args() {
        let base_dir = PathBuf::from(if cfg!(windows) {
            r"C:\repo\config"
        } else {
            "/repo/config"
        });
        let cwd = PathBuf::from(if cfg!(windows) {
            r"C:\repo\talker"
        } else {
            "/repo/talker"
        });
        let desc: CommandDescriptor = toml::from_str(
            r#"
            args = ["main.py"]
            shell = false
            [unix]
            program = ".venv/bin/python"
            [windows]
            program = '.venv\Scripts\python.exe'
            "#,
        )
        .unwrap();
        desc.validate_shape("voice_stack").unwrap();
        let unix_resolved = desc
            .resolve_for_platform("voice_stack", Some(&cwd), &base_dir, false)
            .unwrap();
        assert_eq!(unix_resolved.args, vec!["main.py"]);
        assert!(!unix_resolved.shell);
        if !cfg!(windows) {
            assert_eq!(unix_resolved.program, "/repo/talker/.venv/bin/python");
        }
        let win_resolved = desc
            .resolve_for_platform("voice_stack", Some(&cwd), &base_dir, true)
            .unwrap();
        assert!(!win_resolved.shell);
        if cfg!(windows) {
            assert_eq!(
                win_resolved.program,
                r"C:\repo\talker\.venv\Scripts\python.exe"
            );
        }

        let bad_shell: CommandDescriptor = toml::from_str(
            r#"
            program = "echo hi"
            args = ["extra"]
            shell = true
            "#,
        )
        .unwrap();
        assert!(bad_shell.validate_shape("bad").is_err());

        let single_platform_missing_base: CommandDescriptor = toml::from_str(
            r#"
            [unix]
            program = "python3"
            "#,
        )
        .unwrap();
        assert!(single_platform_missing_base
            .validate_shape("partial")
            .is_err());
    }

    #[test]
    fn rejects_kaguya_env_keys_and_resolves_secret_env_refs_without_leaks() {
        for key in ["KAGUYA_INSTANCE_ID", "kaguya_llm_base_url", "Kaguya_Custom"] {
            let content = format!("[processes.gateway.env]\n{key} = 'nope'\n");
            let err = RuntimeConfigFile::parse(&content, None).unwrap_err();
            assert!(err.to_string().contains("reserved"), "{err}");
        }

        let env_map = BTreeMap::from([(
            "API_TOKEN".into(),
            EnvValueSpec::EnvRef(EnvVarRef {
                env: "TEST_SECRET_TOKEN".into(),
            }),
        )]);
        let missing = resolve_process_env("gateway", &env_map, &[]).unwrap_err();
        assert!(missing.to_string().contains("TEST_SECRET_TOKEN"));

        let empty = resolve_process_env(
            "gateway",
            &env_map,
            &[(OsString::from("TEST_SECRET_TOKEN"), OsString::from("   "))],
        )
        .unwrap_err();
        assert!(empty.to_string().contains("empty"));

        let (resolved, keys, refs) = resolve_process_env(
            "gateway",
            &env_map,
            &[(
                OsString::from("TEST_SECRET_TOKEN"),
                OsString::from("super-secret-value"),
            )],
        )
        .unwrap();
        assert_eq!(resolved["API_TOKEN"], "super-secret-value");
        assert_eq!(keys, vec!["API_TOKEN"]);
        assert_eq!(refs["API_TOKEN"], "TEST_SECRET_TOKEN");
    }

    #[test]
    fn rejects_invalid_listener_audio_and_port_mismatches_without_echoing_addresses() {
        for bad_audio in [
            "0.0.0.0",
            "http://0.0.0.0:50056",
            "0.0.0.0:0",
            "0.0.0.0:abc",
        ] {
            let content = format!(
                "[llm]\nbase_url = 'http://localhost:1234'\n[processes.voice_stack.bind]\nlistener_audio = '{bad_audio}'\n"
            );
            let err = RuntimeConfigFile::parse(&content, None).unwrap_err();
            assert!(
                !err.to_string().contains(bad_audio),
                "bind address leaked into error: {err}"
            );
        }

        for (bind, endpoint) in [
            ("secret-bind-without-port", "http://host:50053"),
            ("0.0.0.0:50053", "https://never-print-this@host"),
            ("0.0.0.0:50053", "https://never-print-this@host:50054"),
        ] {
            let content = format!(
                "[llm]\nbase_url = 'http://localhost:1234'\n[processes.voice_stack.bind]\ntalker_grpc = '{bind}'\n[processes.voice_stack.endpoints]\ntalker_grpc = '{endpoint}'\n"
            );
            let error = RuntimeConfigFile::parse(&content, None)
                .unwrap_err()
                .to_string();
            assert!(!error.contains(bind), "bind appeared in error: {error}");
            assert!(
                !error.contains(endpoint),
                "endpoint appeared in error: {error}"
            );
            assert!(!error.contains("never-print-this"));
        }
    }

    #[test]
    fn resolve_deployment_pins_startup_payloads_and_redacts_secrets() {
        let root = std::env::temp_dir().join(format!(
            "kaguya r1d resolve {} spaces",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&root).unwrap();
        let instance_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let instance_dir = root.join("data/instances").join(&instance_id);
        std::fs::create_dir_all(&instance_dir).unwrap();
        std::fs::write(
            instance_dir.join("instance.toml"),
            format!(
                "schema_version = 1\ninstance_id = '{instance_id}'\ndefault_session_id = '{session_id}'\n"
            ),
        )
        .unwrap();
        std::fs::write(instance_dir.join("SOUL.md"), "soul").unwrap();
        std::fs::write(instance_dir.join("IDENTITY.md"), "identity").unwrap();
        std::fs::write(
            root.join("gateway.toml"),
            "[history]\nmax_recent_messages = 10\n",
        )
        .unwrap();
        let runtime = root.join("kaguya.runtime.toml");
        std::fs::write(
            &runtime,
            format!(
                r#"
                profile = "app"
                gateway_settings = "gateway.toml"
                supervisor_addr = "127.0.0.1:3001"
                [paths]
                mode = "portable"
                portable_root = "data"
                [instance]
                manifest = "instances/{instance_id}/instance.toml"
                [llm]
                base_url = "http://localhost:1234"
                [profiles.app.processes.gateway]
                launch = "eager"
                criticality = "required"
                cwd = "."
                [profiles.app.processes.gateway.command]
                program = "kaguya-gateway"
                [profiles.app.processes.gateway.env]
                LITERAL_SECRET = "never-print-literal"
                REF_SECRET = {{ env = "R1D_TEST_SECRET" }}
                [profiles.app.processes.gateway.bind]
                websocket = "127.0.0.1:18080"
                grpc = "0.0.0.0:15051"
                [profiles.app.processes.gateway.endpoints]
                websocket = "http://127.0.0.1:18080"
                grpc = "http://127.0.0.1:15051"
                [profiles.app.processes.voice_stack]
                launch = "eager"
                criticality = "required"
                [profiles.app.processes.voice_stack.command]
                program = "python"
                args = ["main.py"]
                [profiles.app.processes.voice_stack.bind]
                talker_grpc = "0.0.0.0:15053"
                listener_grpc = "0.0.0.0:15055"
                listener_audio = "0.0.0.0:15056"
                [profiles.app.processes.voice_stack.endpoints]
                talker_grpc = "http://127.0.0.1:15053"
                listener_grpc = "http://127.0.0.1:15055"
                listener_audio = "127.0.0.1:15056"
                [profiles.app.processes.llm_server]
                launch = "external"
                "#,
            ),
        )
        .unwrap();

        let selection = DeploymentSelection::load(&runtime, None).unwrap();
        let resolved = resolve_deployment_from_selection(
            selection,
            vec![(
                OsString::from("R1D_TEST_SECRET"),
                OsString::from("never-print-env-ref"),
            )],
        )
        .unwrap();

        assert_eq!(
            resolved.gateway_http_target.as_deref(),
            Some("http://127.0.0.1:18080")
        );
        assert_eq!(
            resolved.gateway_ws_target.as_deref(),
            Some("ws://127.0.0.1:18080")
        );
        let gw_cmd = resolved.processes["gateway"]
            .launch_command
            .as_ref()
            .unwrap();
        assert_eq!(gw_cmd.args, vec!["run", "--startup-config", "-"]);
        let voice_cmd = resolved.processes["voice_stack"]
            .launch_command
            .as_ref()
            .unwrap();
        assert_eq!(voice_cmd.args, vec!["main.py", "--startup-config", "-"]);
        assert_eq!(
            resolved
                .voice_startup
                .as_ref()
                .unwrap()
                .bind
                .listener_audio_port,
            15056
        );
        assert!(resolved.voice_startup.as_ref().unwrap().disable_dotenv);

        let diag_json = serde_json::to_string(&resolved.diagnostics()).unwrap();
        let plan_json = serde_json::to_string(&resolved.plan_output()).unwrap();
        for leaked in ["never-print-literal", "never-print-env-ref"] {
            assert!(!diag_json.contains(leaked));
            assert!(!plan_json.contains(leaked));
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    fn setup_minimal_deployment_root(toml_body: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("kaguya-r1d-val-{}", uuid::Uuid::new_v4()));
        let instance_id = uuid::Uuid::new_v4().to_string();
        let session_id = uuid::Uuid::new_v4().to_string();
        let instance_dir = root.join("data/instances").join(&instance_id);
        std::fs::create_dir_all(&instance_dir).unwrap();
        std::fs::write(
            instance_dir.join("instance.toml"),
            format!(
                "schema_version = 1\ninstance_id = '{instance_id}'\ndefault_session_id = '{session_id}'\n"
            ),
        )
        .unwrap();
        std::fs::write(instance_dir.join("SOUL.md"), "soul").unwrap();
        std::fs::write(instance_dir.join("IDENTITY.md"), "identity").unwrap();
        std::fs::write(
            root.join("gateway.toml"),
            "[history]\nmax_recent_messages = 10\n",
        )
        .unwrap();
        let runtime = root.join("kaguya.runtime.toml");
        let full = format!(
            r#"
            profile = "app"
            gateway_settings = "gateway.toml"
            supervisor_addr = "127.0.0.1:3001"
            [paths]
            mode = "portable"
            portable_root = "data"
            [instance]
            manifest = "instances/{instance_id}/instance.toml"
            {toml_body}
            "#
        );
        std::fs::write(&runtime, full).unwrap();
        (root, runtime)
    }

    #[test]
    fn disabled_voice_stack_does_not_require_llm_and_emits_no_startup_payload() {
        let (root, runtime) = setup_minimal_deployment_root(
            r#"
            [profiles.app.processes.gateway]
            launch = "eager"
            [profiles.app.processes.gateway.command]
            program = "kaguya-gateway"
            [profiles.app.processes.gateway.bind]
            websocket = "127.0.0.1:18080"
            grpc = "0.0.0.0:15051"
            [profiles.app.processes.gateway.endpoints]
            websocket = "ws://127.0.0.1:18080"
            grpc = "http://127.0.0.1:15051"
            [profiles.app.processes.voice_stack]
            enabled = false
            launch = "eager"
            "#,
        );
        let selection = DeploymentSelection::load(&runtime, None).unwrap();
        let resolved = resolve_deployment_from_selection(selection, vec![]).unwrap();
        assert!(resolved.voice_startup.is_none());
        assert_eq!(
            resolved.gateway_http_target.as_deref(),
            Some("http://127.0.0.1:18080")
        );
        assert_eq!(
            resolved.gateway_ws_target.as_deref(),
            Some("ws://127.0.0.1:18080")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn managed_voice_stack_requires_endpoints_and_managed_processes_enforce_commands_and_shell() {
        // Missing voice_stack endpoints.*
        let (root, runtime) = setup_minimal_deployment_root(
            r#"
            [llm]
            base_url = "http://localhost:1234"
            [profiles.app.processes.voice_stack]
            launch = "eager"
            [profiles.app.processes.voice_stack.command]
            program = "python"
            args = ["main.py"]
            [profiles.app.processes.voice_stack.bind]
            talker_grpc = "0.0.0.0:15053"
            listener_grpc = "0.0.0.0:15055"
            listener_audio = "0.0.0.0:15056"
            "#,
        );
        let err = resolve_deployment_from_selection(
            DeploymentSelection::load(&runtime, None).unwrap(),
            vec![],
        )
        .unwrap_err();
        assert!(err.to_string().contains("endpoints.talker_grpc"), "{err}");
        std::fs::remove_dir_all(root).unwrap();

        // Missing command on managed process
        let (root, runtime) = setup_minimal_deployment_root(
            r#"
            [profiles.app.processes.custom]
            launch = "eager"
            "#,
        );
        let err = resolve_deployment_from_selection(
            DeploymentSelection::load(&runtime, None).unwrap(),
            vec![],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("requires a structured [command]"),
            "{err}"
        );
        std::fs::remove_dir_all(root).unwrap();

        // shell = true rejected on managed gateway and voice_stack
        let (root, runtime) = setup_minimal_deployment_root(
            r#"
            [profiles.app.processes.gateway]
            launch = "eager"
            [profiles.app.processes.gateway.command]
            program = "kaguya-gateway"
            shell = true
            [profiles.app.processes.gateway.bind]
            websocket = "127.0.0.1:18080"
            grpc = "0.0.0.0:15051"
            [profiles.app.processes.gateway.endpoints]
            websocket = "http://127.0.0.1:18080"
            grpc = "http://127.0.0.1:15051"
            "#,
        );
        let err = resolve_deployment_from_selection(
            DeploymentSelection::load(&runtime, None).unwrap(),
            vec![],
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("does not allow shell = true"),
            "{err}"
        );
        std::fs::remove_dir_all(root).unwrap();

        // shell = true still allowed on custom managed process
        let (root, runtime) = setup_minimal_deployment_root(
            r#"
            [profiles.app.processes.custom]
            launch = "on_demand"
            [profiles.app.processes.custom.command]
            program = "echo ok"
            shell = true
            "#,
        );
        let resolved = resolve_deployment_from_selection(
            DeploymentSelection::load(&runtime, None).unwrap(),
            vec![],
        )
        .unwrap();
        assert!(
            resolved.processes["custom"]
                .launch_command
                .as_ref()
                .unwrap()
                .shell
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checked_in_runtime_toml_parses_both_profiles_with_shell_false() {
        let runtime_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../config/kaguya.runtime.toml")
            .canonicalize()
            .unwrap();
        let content = std::fs::read_to_string(&runtime_path).unwrap();
        for profile in ["app", "dev_standalone"] {
            let parsed = RuntimeConfigFile::parse(&content, Some(profile.into())).unwrap();
            assert_eq!(
                parsed.processes["llm_server"].health_url.as_deref(),
                Some("http://localhost:1234/v1/models")
            );
            for (name, proc_spec) in &parsed.processes {
                if let Some(cmd) = &proc_spec.command {
                    assert!(
                        !cmd.shell,
                        "checked-in profile '{profile}' process '{name}' must default to shell = false"
                    );
                }
            }
            if profile == "dev_standalone" {
                assert_eq!(parsed.processes["gateway"].launch, LaunchMode::OnDemand);
                assert_eq!(parsed.processes["voice_stack"].launch, LaunchMode::OnDemand);
            } else {
                assert_eq!(parsed.processes["gateway"].launch, LaunchMode::Eager);
                assert_eq!(parsed.processes["voice_stack"].launch, LaunchMode::Eager);
            }
        }
    }
}
