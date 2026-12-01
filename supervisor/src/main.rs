use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};

use anyhow::{bail, Context};
use kaguya_supervisor::{
    app::SupervisorApp,
    config::{
        resolve_deployment, validate_gateway_settings_syntax, ResolvedCommand,
        ResolvedRuntimeConfig, RuntimeConfig,
    },
    deployment::{lookup_env_var, DeploymentSelection, SupervisorCli, SupervisorCommand},
    server,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "kaguya_supervisor=info".into()),
        )
        .init();

    let cli = SupervisorCli::parse(std::env::args_os().skip(1))?;
    match cli.command {
        SupervisorCommand::Help => {
            println!(
                "Kaguya Supervisor\n\n\
                 Usage: kaguya-supervisor [run | resolve-plan [--service NAME] | validate-config | show-config | init-instance [--dry-run] | fork-instance] \
                 [--runtime-config PATH] [--profile NAME]\n\n\
                 resolve-plan, validate-config, and show-config are read-only.\n\
                 init-instance and fork-instance resolve paths in Supervisor and delegate instance writes to kaguya-gateway."
            );
            return Ok(());
        }
        SupervisorCommand::InitInstance { dry_run } => {
            let selection = DeploymentSelection::discover(cli.options)?;
            if selection.manifest.is_some() {
                bail!(
                    "deployment already selects an instance; initialize from an unselected deployment, or use fork-instance"
                );
            }
            let resolved_runtime = RuntimeConfig::load_selected(&selection)?;
            validate_gateway_settings_syntax(&selection)?;
            let (cmd, cwd) = resolve_gateway_invocation(&resolved_runtime)?;
            let mut args = vec!["init-instance".to_string()];
            if dry_run {
                args.push("--dry-run".to_string());
            }
            args.push("--data-root".to_string());
            args.push(path_to_string(&selection.data_root)?);
            args.push("--settings".to_string());
            args.push(path_to_string(&selection.gateway_settings)?);

            let gw_report = run_gateway_subcommand(&cmd, cwd.as_deref(), &args)?;
            if dry_run {
                let report = serde_json::json!({
                    "scope": "deployment-selection",
                    "operation": "init-instance",
                    "dry_run": true,
                    "instance_id": serde_json::Value::Null,
                    "instances_directory": gw_report["instances_directory"],
                    "initialization_sources": gw_report["initialization_sources"],
                    "selection": selection.selection_diagnostics(),
                    "sources": selection.sources,
                    "overridden_sources": selection.overridden_sources,
                });
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&gw_report)?);
            }
            return Ok(());
        }
        SupervisorCommand::ForkInstance => {
            let selection = DeploymentSelection::discover(cli.options)?;
            let source_manifest = selection.require_manifest()?.to_path_buf();
            let resolved_runtime = RuntimeConfig::load_selected(&selection)?;
            validate_gateway_settings_syntax(&selection)?;
            let (cmd, cwd) = resolve_gateway_invocation(&resolved_runtime)?;
            let args = vec![
                "fork-instance".to_string(),
                "--data-root".to_string(),
                path_to_string(&selection.data_root)?,
                "--source-manifest".to_string(),
                path_to_string(&source_manifest)?,
            ];
            let gw_report = run_gateway_subcommand(&cmd, cwd.as_deref(), &args)?;
            println!("{}", serde_json::to_string_pretty(&gw_report)?);
            return Ok(());
        }
        SupervisorCommand::ValidateConfig | SupervisorCommand::ShowConfig => {
            let resolved = resolve_deployment(cli.options)?;
            println!("{}", serde_json::to_string_pretty(&resolved.diagnostics())?);
            return Ok(());
        }
        SupervisorCommand::ResolvePlan { service } => {
            let resolved = resolve_deployment(cli.options)?;
            match service.as_deref() {
                None => {
                    println!("{}", serde_json::to_string_pretty(&resolved.plan_output())?);
                }
                Some("gateway") => {
                    let startup = resolved
                        .gateway_startup
                        .as_ref()
                        .context("gateway is not defined in the selected runtime profile")?;
                    println!("{}", serde_json::to_string_pretty(startup)?);
                }
                Some("voice_stack") => {
                    let startup = resolved
                        .voice_startup
                        .as_ref()
                        .context("voice_stack is not defined in the selected runtime profile")?;
                    println!("{}", serde_json::to_string_pretty(startup)?);
                }
                Some(other) => {
                    bail!(
                        "unknown or unsupported service '{other}' for resolve-plan; expected gateway or voice_stack"
                    );
                }
            }
            return Ok(());
        }
        SupervisorCommand::Run => {
            let resolved = resolve_deployment(cli.options)?;
            // Bind the control plane before launching Gateway. Gateway initializes its
            // SandboxClient during boot and must never race the Supervisor listener.
            let listener = tokio::net::TcpListener::bind(resolved.supervisor_addr).await?;
            let app = SupervisorApp::from_deployment(resolved)?;
            app.prewarm_sandbox().await;
            app.start_monitor();
            if supervisor_autostart() {
                app.start_app().await?;
            }

            tokio::select! {
                result = server::serve_on(app.clone(), listener) => result?,
                signal = tokio::signal::ctrl_c() => {
                    match signal {
                        Ok(()) => tracing::info!("OS shutdown signal received"),
                        Err(e) => tracing::warn!("failed to listen for OS shutdown signal: {e}"),
                    }
                    app.shutdown_app().await?;
                }
            }
            return Ok(());
        }
    }
}

fn path_to_string(path: &std::path::Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_string)
        .context("resolved path is not valid Unicode")
}

fn resolve_gateway_invocation(
    resolved_runtime: &ResolvedRuntimeConfig,
) -> anyhow::Result<(ResolvedCommand, Option<PathBuf>)> {
    if let Some(bin) = lookup_env_var("KAGUYA_GATEWAY_BIN") {
        let bin_str = bin
            .into_string()
            .map_err(|_| anyhow::anyhow!("KAGUYA_GATEWAY_BIN is not Unicode"))?;
        if !bin_str.trim().is_empty() {
            return Ok((
                ResolvedCommand {
                    program: bin_str,
                    args: Vec::new(),
                    shell: false,
                },
                None,
            ));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let sibling_name = if cfg!(windows) {
            "kaguya-gateway.exe"
        } else {
            "kaguya-gateway"
        };
        if let Some(parent) = exe.parent() {
            let candidate = parent.join(sibling_name);
            if candidate.is_file() {
                return Ok((
                    ResolvedCommand {
                        program: path_to_string(&candidate)?,
                        args: Vec::new(),
                        shell: false,
                    },
                    None,
                ));
            }
        }
    }
    let gw = resolved_runtime
        .config
        .processes
        .get("gateway")
        .context("gateway process is not defined in the selected deployment")?;
    let desc = gw
        .command
        .as_ref()
        .context("gateway process has no structured [command] descriptor")?;
    let cmd = desc.resolve_for_platform(
        "gateway",
        gw.cwd.as_deref(),
        &resolved_runtime.base_dir,
        cfg!(windows),
    )?;
    if cmd.shell {
        bail!("kaguya-gateway wrapper cannot invoke a shell=true gateway descriptor");
    }
    Ok((cmd, gw.cwd.clone()))
}

fn run_gateway_subcommand(
    base_cmd: &ResolvedCommand,
    cwd: Option<&std::path::Path>,
    subcommand_args: &[String],
) -> anyhow::Result<serde_json::Value> {
    let mut cmd = StdCommand::new(&base_cmd.program);
    cmd.args(&base_cmd.args);
    cmd.args(subcommand_args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    // Strip ambient KAGUYA_* variables so Gateway relies strictly on explicit CLI args.
    cmd.env_clear();
    for (key, value) in std::env::vars_os() {
        let key_str = key.to_string_lossy();
        if !key_str.to_ascii_uppercase().starts_with("KAGUYA_") {
            cmd.env(key, value);
        }
    }
    cmd.env("RUST_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = cmd
        .output()
        .with_context(|| format!("failed to invoke Gateway command '{}'", base_cmd.program))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        if detail.is_empty() {
            bail!("kaguya-gateway failed with status {}", output.status);
        }
        bail!("{detail}");
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .context("kaguya-gateway returned invalid JSON output")?;
    Ok(value)
}

fn supervisor_autostart() -> bool {
    std::env::var("KAGUYA_SUPERVISOR_AUTOSTART")
        .map(|value| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaguya_supervisor::config::{
        resolve_deployment_from_selection, validate_instance_readonly,
    };
    use std::path::PathBuf;

    struct DeploymentFixture {
        root: PathBuf,
        selection: DeploymentSelection,
    }

    impl DeploymentFixture {
        fn new(instance_id: Option<&str>) -> Self {
            let root = std::env::temp_dir().join(format!(
                "kaguya supervisor preflight {} with spaces",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir(&root).unwrap();
            std::fs::write(
                root.join("gateway.toml"),
                "[history]\nmax_recent_messages = 10\n",
            )
            .unwrap();
            let instance = instance_id
                .map(|id| format!("\n[instance]\nmanifest = \"instances/{id}/instance.toml\"\n"))
                .unwrap_or_default();
            let runtime = root.join("deployment.toml");
            std::fs::write(
                &runtime,
                format!(
                    "gateway_settings = \"gateway.toml\"\n[paths]\nmode = \"portable\"\nportable_root = \"data\"\n{instance}"
                ),
            )
            .unwrap();
            let selection = DeploymentSelection::load(&runtime, None).unwrap();
            Self { root, selection }
        }

        fn publish_instance(&self, instance_id: &str, schema_version: u32) {
            let manifest = self.selection.manifest.as_ref().unwrap();
            let dir = manifest.parent().unwrap();
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(
                manifest,
                format!(
                    "schema_version = {schema_version}\ninstance_id = \"{instance_id}\"\ndefault_session_id = \"{}\"\n",
                    uuid::Uuid::new_v4()
                ),
            )
            .unwrap();
            std::fs::write(dir.join("SOUL.md"), "soul").unwrap();
            std::fs::write(dir.join("IDENTITY.md"), "persona").unwrap();
        }
    }

    impl Drop for DeploymentFixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn preflight_requires_an_initialized_instance_and_writes_nothing() {
        let unset = DeploymentFixture::new(None);
        assert!(validate_gateway_settings_syntax(&unset.selection).is_ok());
        assert!(validate_instance_readonly(&unset.selection).is_err());
        assert!(!unset.selection.data_root.exists());

        let missing = DeploymentFixture::new(Some(&uuid::Uuid::new_v4().to_string()));
        assert!(validate_instance_readonly(&missing.selection).is_err());
        assert!(!missing.selection.data_root.exists());
    }

    #[test]
    fn preflight_checks_existing_identity_and_takes_no_lease() {
        let instance_id = uuid::Uuid::new_v4().to_string();
        let fixture = DeploymentFixture::new(Some(&instance_id));
        fixture.publish_instance(&instance_id, 1);
        let scope = validate_instance_readonly(&fixture.selection).unwrap();
        assert_eq!(scope.instance_id().to_string(), instance_id);
        let dir = fixture
            .selection
            .manifest
            .as_ref()
            .unwrap()
            .parent()
            .unwrap();
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 3);

        let rag_db = dir.join("kaguya.db");
        std::fs::create_dir(&rag_db).unwrap();
        assert!(validate_instance_readonly(&fixture.selection).is_err());
        std::fs::remove_dir(&rag_db).unwrap();
        // Preflight checks readability without opening a SQLite connection.
        std::fs::write(&rag_db, "readable database placeholder").unwrap();
        assert!(validate_instance_readonly(&fixture.selection).is_ok());
        std::fs::remove_file(rag_db).unwrap();

        let manifest = fixture.selection.manifest.as_ref().unwrap();
        let original = std::fs::read_to_string(manifest).unwrap();
        std::fs::write(
            manifest,
            format!("{original}unexpected = 'never-print-this'\n"),
        )
        .unwrap();
        let error = validate_instance_readonly(&fixture.selection).unwrap_err();
        assert!(!error.to_string().contains("never-print-this"));

        fixture.publish_instance(&instance_id, 2);
        assert!(validate_instance_readonly(&fixture.selection).is_err());
        fixture.publish_instance(&uuid::Uuid::new_v4().to_string(), 1);
        assert!(validate_instance_readonly(&fixture.selection).is_err());
        fixture.publish_instance(&instance_id, 1);
        std::fs::remove_file(dir.join("SOUL.md")).unwrap();
        assert!(validate_instance_readonly(&fixture.selection).is_err());
    }

    #[test]
    fn preflight_rejects_invalid_gateway_settings_syntax() {
        let fixture = DeploymentFixture::new(None);
        std::fs::write(
            &fixture.selection.gateway_settings,
            "token = 'never-print-this'\ninvalid = [",
        )
        .unwrap();
        let error = validate_gateway_settings_syntax(&fixture.selection).unwrap_err();
        assert!(!error.to_string().contains("never-print-this"));
    }

    #[test]
    fn resolve_deployment_rejects_missing_instance_without_mutation() {
        let fixture = DeploymentFixture::new(None);
        let err =
            resolve_deployment_from_selection(fixture.selection.clone(), Vec::new()).unwrap_err();
        assert!(err.to_string().contains("no instance is selected"));
        assert!(!fixture.selection.data_root.exists());
    }
}
