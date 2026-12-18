//! Gateway-local configuration and launcher startup payload (`schema_version = 1`).
//!
//! [`GatewayConfig`] owns Gateway's component settings (`[init_templates]`, `[files]`,
//! `[history]`, `[silence]`, `[rag]`). Deployment resolution, topology, binds,
//! and endpoints arrive via [`GatewayStartupConfig`] (`--startup-config <path|->`).

use std::io::Read as _;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use kaguya_protocol::session_scope::SessionScope;
use serde::{Deserialize, Serialize};

pub const STARTUP_CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
    pub init_templates: InitTemplatesConfig,
    pub files: FilesConfig,
    pub history: HistoryConfig,
    pub silence: SilenceConfig,
    #[serde(default)]
    pub rag: RagConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitTemplatesConfig {
    pub soul_path: PathBuf,
    pub identity_path: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesConfig {
    pub workspace_root: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryConfig {
    pub max_recent_messages: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SilenceConfig {
    pub soft_prompt_secs: u64,
    pub follow_up_secs: u64,
    pub context_shift_secs: u64,
    /// Gate the proactive silence-triggered LLM dispatch (P4 SilenceExceeded).
    /// Timers themselves keep running — tiers still tick and emit events for
    /// telemetry — but the dispatch is suppressed when this is `false`.
    #[serde(default = "default_silence_enabled")]
    pub enabled: bool,
}

fn default_silence_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RagConfig {
    pub embedding_url: Option<String>,
    pub top_k: usize,
    /// Reciprocal-rank fusion denominator offset; must be finite and positive.
    #[serde(default = "default_rrf_k")]
    pub rrf_k: f64,
    /// Hard cap on stored memory content length (chars). Defensive only;
    /// real voice utterances never approach this. Prevents pathological
    /// inputs (paste-bombs, adversarial content) from poisoning the index.
    /// `None` = unlimited.
    #[serde(default = "default_max_storage_chars")]
    pub max_storage_chars: Option<usize>,
    /// Per-RetrievalResult.content cap injected into the talker prompt.
    /// `None` = unlimited (let the model's context budget govern). Set to
    /// bound per-generation prompt cost when many retrievals fire.
    #[serde(default)]
    pub max_chars_per_result: Option<usize>,
    /// Per-row cap on the "Recent Context" section of the exported
    /// memory_md (the long-term-persona prefix delivered via UpdatePersona).
    /// `None` = unlimited.
    #[serde(default)]
    pub max_chars_per_md_entry: Option<usize>,
}

fn default_rrf_k() -> f64 {
    60.0
}

fn default_max_storage_chars() -> Option<usize> {
    Some(4096)
}

impl Default for RagConfig {
    fn default() -> Self {
        Self {
            embedding_url: None,
            top_k: 10,
            rrf_k: default_rrf_k(),
            max_storage_chars: default_max_storage_chars(),
            max_chars_per_result: None,
            max_chars_per_md_entry: None,
        }
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            init_templates: InitTemplatesConfig {
                soul_path: "config/SOUL.md".into(),
                identity_path: "config/IDENTITY.md".into(),
            },
            files: FilesConfig {
                workspace_root: ".".into(),
            },
            history: HistoryConfig {
                max_recent_messages: 50,
            },
            silence: SilenceConfig {
                soft_prompt_secs: 3,
                follow_up_secs: 8,
                context_shift_secs: 30,
                enabled: true,
            },
            rag: RagConfig::default(),
        }
    }
}

impl GatewayConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = resolve_path(&std::env::current_dir()?, path.as_ref())?;
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read Gateway settings {}", path.display()))?;
        let mut config = toml::from_str::<Self>(&content).map_err(|error| {
            toml_error(
                format_args!("Gateway settings {}", path.display()),
                &content,
                &error,
            )
        })?;
        anyhow::ensure!(
            config.rag.rrf_k.is_finite() && config.rag.rrf_k > 0.0,
            "rag.rrf_k must be finite and positive"
        );
        let base = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Gateway settings file has no parent"))?;
        config.init_templates.soul_path = resolve_path(base, &config.init_templates.soul_path)?;
        config.init_templates.identity_path =
            resolve_path(base, &config.init_templates.identity_path)?;
        config.files.workspace_root = resolve_path(base, &config.files.workspace_root)?;
        Ok(config)
    }
}

// ── Launcher Startup Payload Contract (schema_version = 1) ─────────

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

impl GatewayStartupConfig {
    pub fn load_from_arg(arg: &str) -> Result<Self> {
        let content = if arg == "-" {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("failed reading --startup-config from stdin")?;
            buf
        } else {
            let path = resolve_path(&std::env::current_dir()?, Path::new(arg))?;
            std::fs::read_to_string(&path).with_context(|| {
                format!("failed reading --startup-config file {}", path.display())
            })?
        };
        Self::parse_json(&content)
    }

    pub fn parse_json(json: &str) -> Result<Self> {
        let parsed: Self = serde_json::from_str(json)
            .map_err(|err| anyhow::anyhow!("invalid Gateway startup config JSON: {err}"))?;
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn validate(&self) -> Result<SessionScope> {
        if self.schema_version != STARTUP_CONFIG_SCHEMA_VERSION {
            bail!(
                "unsupported Gateway startup config schema_version {} (expected {STARTUP_CONFIG_SCHEMA_VERSION})",
                self.schema_version
            );
        }
        let scope = SessionScope::parse(&self.scope.instance_id, &self.scope.session_id)?;
        validate_normalized_abs_path(&self.manifest_path, "manifest_path")?;
        validate_normalized_abs_path(&self.settings_path, "settings_path")?;
        self.bind
            .ws_addr
            .parse::<SocketAddr>()
            .context("startup config bind.ws_addr must be a valid socket address")?;
        self.bind
            .grpc_addr
            .parse::<SocketAddr>()
            .context("startup config bind.grpc_addr must be a valid socket address")?;
        for (name, value) in [
            ("supervisor_url", &self.endpoints.supervisor_url),
            ("talker_addr", &self.endpoints.talker_addr),
            ("listener_grpc_addr", &self.endpoints.listener_grpc_addr),
            ("listener_audio_addr", &self.endpoints.listener_audio_addr),
            ("reasoner_addr", &self.endpoints.reasoner_addr),
        ] {
            if value.trim().is_empty() {
                bail!("startup config endpoints.{name} must not be empty");
            }
        }
        Ok(scope)
    }
}

/// Resolve declared paths without creating them; drive-relative Windows paths are rejected.
pub fn resolve_path(base: &Path, declared: &Path) -> Result<PathBuf> {
    if declared.as_os_str().is_empty() {
        bail!("configured path must not be empty");
    }
    if !declared.is_absolute()
        && (declared.has_root()
            || declared
                .components()
                .any(|c| matches!(c, Component::Prefix(_))))
    {
        bail!("path must be absolute or relative to its documented configuration base");
    }
    let joined = if declared.is_absolute() {
        declared.to_path_buf()
    } else {
        base.join(declared)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_none() {
                    bail!("path escapes its filesystem root");
                }
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn validate_normalized_abs_path(path: &Path, label: &str) -> Result<()> {
    if !path.is_absolute() {
        bail!("startup config {label} must be absolute");
    }
    let has_dot_component = path.components().any(|c| match c {
        Component::CurDir | Component::ParentDir => true,
        Component::Normal(seg) => seg == "." || seg == "..",
        _ => false,
    });
    let has_raw_dot_segment = path.to_str().is_some_and(|raw| {
        raw.split(|ch| ch == '/' || (cfg!(windows) && ch == '\\'))
            .any(|seg| seg == "." || seg == "..")
    });
    if has_dot_component || has_raw_dot_segment {
        bail!("startup config {label} must be normalized without '.' or '..' components");
    }
    Ok(())
}

/// Describe a TOML error by location and kind without echoing configured values.
pub fn toml_error(
    what: impl std::fmt::Display,
    content: &str,
    error: &toml::de::Error,
) -> anyhow::Error {
    let first_line = error.message().lines().next().unwrap_or_default();
    let reason = if ["unknown field", "missing field", "duplicate key"]
        .iter()
        .any(|prefix| first_line.starts_with(prefix))
    {
        first_line
    } else {
        "invalid value or syntax"
    };
    match error.span() {
        Some(span) => {
            let before = content.get(..span.start).unwrap_or(content);
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            anyhow::anyhow!("invalid {what}: {reason} at line {line}, column {column}")
        }
        None => anyhow::anyhow!("invalid {what}: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_component_settings_parse_and_reject_removed_sections() {
        let toml = r#"
            [init_templates]
            soul_path = "SOUL.md"
            identity_path = "IDENTITY.md"

            [files]
            workspace_root = "."

            [history]
            max_recent_messages = 50

            [silence]
            soft_prompt_secs = 3
            follow_up_secs = 8
            context_shift_secs = 30
        "#;

        let config: GatewayConfig = toml::from_str(toml).expect("config should parse");
        assert_eq!(config.history.max_recent_messages, 50);

        for bad in [
            format!("{toml}\n[server]\nws_addr = '127.0.0.1:8080'\ngrpc_addr = '0.0.0.0:50051'\n"),
            format!("{toml}\n[supervisor]\nurl = 'http://127.0.0.1:3001'\n"),
            format!("{toml}\n[files]\nworkspace_root = '.'\nsoul_path = 'SOUL.md'\n"),
            format!("{toml}\n[rag]\ntop_k = 5\nextra = true\n"),
        ] {
            assert!(toml::from_str::<GatewayConfig>(&bad).is_err());
        }
    }

    #[test]
    fn startup_config_validates_schema_version_scope_and_unknown_fields() {
        let base_dir = std::env::temp_dir().canonicalize().unwrap();
        let valid = GatewayStartupConfig {
            schema_version: 1,
            scope: StartupScope {
                instance_id: uuid::Uuid::new_v4().to_string(),
                session_id: uuid::Uuid::new_v4().to_string(),
            },
            manifest_path: base_dir.join("instances/id/instance.toml"),
            settings_path: base_dir.join("gateway.toml"),
            bind: GatewayBindConfig {
                ws_addr: "127.0.0.1:8080".into(),
                grpc_addr: "0.0.0.0:50051".into(),
            },
            endpoints: GatewayEndpointsConfig {
                supervisor_url: "http://127.0.0.1:3001".into(),
                talker_addr: "http://127.0.0.1:50053".into(),
                listener_grpc_addr: "http://127.0.0.1:50055".into(),
                listener_audio_addr: "127.0.0.1:50056".into(),
                reasoner_addr: "http://127.0.0.1:50054".into(),
            },
            capabilities: GatewayCapabilitiesConfig {
                listener_enabled: true,
                talker_expected: true,
                reasoner_expected: false,
            },
        };
        let encoded = serde_json::to_string(&valid).unwrap();
        GatewayStartupConfig::parse_json(&encoded).unwrap();

        let mut bad_version = valid.clone();
        bad_version.schema_version = 2;
        assert!(bad_version.validate().is_err());

        let mut bad_extra: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        bad_extra["extra"] = serde_json::json!(true);
        assert!(GatewayStartupConfig::parse_json(&bad_extra.to_string()).is_err());

        let non_verbatim = std::env::temp_dir();
        for unnormalized in [
            PathBuf::from(format!(
                "{}/instances/../id/instance.toml",
                base_dir.display()
            )),
            PathBuf::from(format!(
                "{}/instances/./id/instance.toml",
                base_dir.display()
            )),
            PathBuf::from(format!(
                "{}/instances/../id/instance.toml",
                non_verbatim.display()
            )),
            PathBuf::from(format!(
                "{}/instances/./id/instance.toml",
                non_verbatim.display()
            )),
        ] {
            let mut bad_manifest = valid.clone();
            bad_manifest.manifest_path = unnormalized;
            assert!(
                bad_manifest.validate().is_err(),
                "expected rejection for {:?}",
                bad_manifest.manifest_path
            );
        }

        let mut bad_settings = valid.clone();
        bad_settings.settings_path =
            PathBuf::from(format!("{}/sub/../gateway.toml", base_dir.display()));
        assert!(bad_settings.validate().is_err());
    }

    #[test]
    fn checked_in_gateway_toml_parses_strictly() {
        let gateway_toml = Path::new(env!("CARGO_MANIFEST_DIR")).join("gateway.toml");
        let cfg = GatewayConfig::load(&gateway_toml).unwrap();
        assert!(cfg.init_templates.soul_path.is_file());
        assert!(cfg.init_templates.identity_path.is_file());
        assert!(cfg.files.workspace_root.is_dir());
    }
}
