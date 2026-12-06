//! Kaguya Gateway entry point.
//!
//! Accepts a versioned startup configuration (`--startup-config <path|->`)
//! for `run` and `validate-config`, or explicit resolved path flags for
//! `init-instance` and `fork-instance`. Deployment selection and resolution
//! belong to `kaguya-supervisor`.

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use kaguya_gateway::{
    config::{resolve_path, GatewayConfig, GatewayStartupConfig},
    instance,
};

#[derive(Debug, PartialEq, Eq)]
enum GatewayCommand {
    Run {
        startup_config: String,
    },
    ValidateConfig {
        startup_config: String,
    },
    InitInstance {
        dry_run: bool,
        data_root: PathBuf,
        settings: PathBuf,
    },
    ForkInstance {
        data_root: PathBuf,
        source_manifest: PathBuf,
    },
    Help,
}

fn parse_cli(args: impl IntoIterator<Item = OsString>) -> Result<GatewayCommand> {
    let mut args = args.into_iter().collect::<Vec<_>>().into_iter();
    let Some(first) = args.next() else {
        bail!(
            "subcommand required (run, validate-config, init-instance, fork-instance); use --help"
        );
    };
    let subcommand = first.to_str().context("command is not Unicode")?;
    if matches!(subcommand, "--help" | "-h") {
        return Ok(GatewayCommand::Help);
    }

    let mut startup_config: Option<String> = None;
    let mut dry_run = false;
    let mut data_root: Option<PathBuf> = None;
    let mut settings: Option<PathBuf> = None;
    let mut source_manifest: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        let text = arg.to_str().context("flag is not Unicode")?;
        if matches!(text, "--help" | "-h") {
            return Ok(GatewayCommand::Help);
        }
        let (flag, inline_val) = match text.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (text, None),
        };
        let next_str =
            |args: &mut std::vec::IntoIter<OsString>, inline: Option<&str>| -> Result<String> {
                match inline {
                    Some(v) => {
                        if v.trim().is_empty() {
                            bail!("{flag} requires a non-empty value");
                        }
                        Ok(v.to_string())
                    }
                    None => {
                        let val = args
                            .next()
                            .with_context(|| format!("{flag} requires a value"))?;
                        let val = val
                            .into_string()
                            .map_err(|_| anyhow::anyhow!("{flag} value is not Unicode"))?;
                        if val.trim().is_empty() {
                            bail!("{flag} requires a non-empty value");
                        }
                        Ok(val)
                    }
                }
            };
        match flag {
            "--startup-config" => {
                if startup_config.is_some() {
                    bail!("--startup-config was supplied twice");
                }
                startup_config = Some(next_str(&mut args, inline_val)?);
            }
            "--dry-run" => {
                if inline_val.is_some() {
                    bail!("--dry-run takes no value");
                }
                dry_run = true;
            }
            "--data-root" => {
                if data_root.is_some() {
                    bail!("--data-root was supplied twice");
                }
                data_root = Some(PathBuf::from(next_str(&mut args, inline_val)?));
            }
            "--settings" => {
                if settings.is_some() {
                    bail!("--settings was supplied twice");
                }
                settings = Some(PathBuf::from(next_str(&mut args, inline_val)?));
            }
            "--source-manifest" => {
                if source_manifest.is_some() {
                    bail!("--source-manifest was supplied twice");
                }
                source_manifest = Some(PathBuf::from(next_str(&mut args, inline_val)?));
            }
            _ => bail!("unknown flag '{flag}'; use --help"),
        }
    }

    match subcommand {
        "run" => {
            if dry_run || data_root.is_some() || settings.is_some() || source_manifest.is_some() {
                bail!("run accepts --startup-config <path|-> only");
            }
            Ok(GatewayCommand::Run {
                startup_config: startup_config.context("run requires --startup-config <path|->")?,
            })
        }
        "validate-config" => {
            if dry_run || data_root.is_some() || settings.is_some() || source_manifest.is_some() {
                bail!("validate-config accepts --startup-config <path|-> only");
            }
            Ok(GatewayCommand::ValidateConfig {
                startup_config: startup_config
                    .context("validate-config requires --startup-config <path|->")?,
            })
        }
        "init-instance" => {
            if startup_config.is_some() || source_manifest.is_some() {
                bail!("init-instance accepts --data-root, --settings, and optional --dry-run");
            }
            let cwd = std::env::current_dir()?;
            let data_root = resolve_path(
                &cwd,
                &data_root.context("init-instance requires --data-root")?,
            )?;
            let settings = resolve_path(
                &cwd,
                &settings.context("init-instance requires --settings")?,
            )?;
            Ok(GatewayCommand::InitInstance {
                dry_run,
                data_root,
                settings,
            })
        }
        "fork-instance" => {
            if dry_run || startup_config.is_some() || settings.is_some() {
                bail!("fork-instance accepts --data-root and --source-manifest only");
            }
            let cwd = std::env::current_dir()?;
            let data_root = resolve_path(
                &cwd,
                &data_root.context("fork-instance requires --data-root")?,
            )?;
            let source_manifest = resolve_path(
                &cwd,
                &source_manifest.context("fork-instance requires --source-manifest")?,
            )?;
            Ok(GatewayCommand::ForkInstance {
                data_root,
                source_manifest,
            })
        }
        other => bail!("unknown command '{other}'; use --help"),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "kaguya_gateway=info".into()),
        )
        .init();

    let command = parse_cli(std::env::args_os().skip(1))?;
    match command {
        GatewayCommand::Help => {
            println!(
                "kaguya-gateway\n\n\
                 Usage:\n  \
                   kaguya-gateway run --startup-config <path|->\n  \
                   kaguya-gateway validate-config --startup-config <path|->\n  \
                   kaguya-gateway init-instance [--dry-run] --data-root <path> --settings <path>\n  \
                   kaguya-gateway fork-instance --data-root <path> --source-manifest <path>"
            );
            return Ok(());
        }
        GatewayCommand::Run { startup_config } => {
            let startup = GatewayStartupConfig::load_from_arg(&startup_config)?;
            let config = GatewayConfig::load(&startup.settings_path)?;
            return kaguya_gateway::app::run(startup, config).await;
        }
        GatewayCommand::ValidateConfig { startup_config } => {
            let startup = GatewayStartupConfig::load_from_arg(&startup_config)?;
            let expected_scope = startup.validate()?;
            let config = GatewayConfig::load(&startup.settings_path)?;
            let (identity, _) = instance::inspect(&startup.manifest_path)?;
            if identity.scope()? != expected_scope {
                bail!("instance manifest scope does not match startup configuration");
            }
            let report = serde_json::json!({
                "schema_version": startup.schema_version,
                "valid": true,
                "scope": {
                    "instance_id": identity.instance_id,
                    "session_id": identity.default_session_id,
                },
                "manifest_path": startup.manifest_path,
                "settings_path": startup.settings_path,
                "capabilities": startup.capabilities,
                "workspace_root": config.files.workspace_root,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        GatewayCommand::InitInstance {
            dry_run: true,
            data_root,
            settings,
        } => {
            let config = GatewayConfig::load(&settings)?;
            instance::check_init(&data_root, &config.init_templates)?;
            let report = serde_json::json!({
                "operation": "init-instance",
                "dry_run": true,
                "instance_id": serde_json::Value::Null,
                "data_root": data_root,
                "settings_path": settings,
                "instances_directory": data_root.join("instances"),
                "initialization_sources": {
                    "soul_path": config.init_templates.soul_path,
                    "persona_identity_path": config.init_templates.identity_path,
                },
                "selection_changed": false,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        GatewayCommand::InitInstance {
            dry_run: false,
            data_root,
            settings,
        } => {
            let config = GatewayConfig::load(&settings)?;
            let (identity, manifest) = instance::init_instance(&data_root, &config.init_templates)?;
            let report = serde_json::json!({
                "operation": "init-instance",
                "status": "created",
                "instance_id": identity.instance_id,
                "default_session_id": identity.default_session_id,
                "manifest": manifest,
                "instance_directory": manifest.parent(),
                "manifest_reference": format!("instances/{}/instance.toml", identity.instance_id),
                "selection_changed": false,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        GatewayCommand::ForkInstance {
            data_root,
            source_manifest,
        } => {
            let (identity, manifest) = instance::fork_instance(&data_root, &source_manifest)?;
            let report = serde_json::json!({
                "operation": "fork-instance",
                "status": "created",
                "instance_id": identity.instance_id,
                "default_session_id": identity.default_session_id,
                "manifest": manifest,
                "instance_directory": manifest.parent(),
                "manifest_reference": format!("instances/{}/instance.toml", identity.instance_id),
                "selection_changed": false,
            });
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
    }
}
