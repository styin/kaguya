//! Black-box checks for Gateway's `--startup-config <path|->` and explicit
//! `init-instance` / `fork-instance` CLI, plus Supervisor → Gateway contract handoff.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use kaguya_supervisor::config::{resolve_deployment_from_selection, GatewayStartupConfig};
use kaguya_supervisor::deployment::DeploymentSelection;
use serde_json::Value;
use uuid::Uuid;

const SECRET: &str = "deployment-test-secret-must-not-be-printed";

struct Fixture {
    root: PathBuf,
    runtime: PathBuf,
    settings: PathBuf,
    sources: PathBuf,
    data_root: PathBuf,
    unrelated_cwd: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("kaguya CLI {} with spaces", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let settings = root.join("component settings/gateway.toml");
        let sources = root.join("init sources");
        let data_root = root.join("portable data");
        let unrelated_cwd = root.join("unrelated working directory");
        for directory in [settings.parent().unwrap(), &sources, &unrelated_cwd] {
            fs::create_dir(directory).unwrap();
        }
        fs::create_dir(root.join("workspace")).unwrap();
        fs::write(sources.join("SOUL.md"), "source soul\n").unwrap();
        fs::write(sources.join("IDENTITY.md"), "source persona identity\n").unwrap();
        fs::write(
            &settings,
            r#"[init_templates]
soul_path = "../init sources/SOUL.md"
identity_path = "../init sources/IDENTITY.md"
[files]
workspace_root = "../workspace"
[history]
max_recent_messages = 10
[silence]
soft_prompt_secs = 1
follow_up_secs = 2
context_shift_secs = 3
[rag]
top_k = 4
"#,
        )
        .unwrap();
        let fixture = Self {
            runtime: root.join("selected deployment.toml"),
            root,
            settings,
            sources,
            data_root,
            unrelated_cwd,
        };
        fixture.select_manifest(None);
        fixture
    }

    fn select_manifest(&self, reference: Option<&str>) {
        let instance = reference
            .map(|reference| format!("[instance]\nmanifest = {reference:?}\n"))
            .unwrap_or_default();
        fs::write(
            &self.runtime,
            format!(
                r#"profile = "app"
gateway_settings = "component settings/gateway.toml"
supervisor_addr = "127.0.0.1:3001"
[paths]
mode = "portable"
portable_root = "portable data"
{instance}
[llm]
base_url = "http://localhost:1234"
[profiles.app.processes.gateway]
launch = "eager"
criticality = "required"
[profiles.app.processes.gateway.command]
program = "kaguya-gateway"
[profiles.app.processes.gateway.env]
TOKEN = "{SECRET}"
[profiles.app.processes.gateway.bind]
websocket = "127.0.0.1:18080"
grpc = "127.0.0.1:15051"
[profiles.app.processes.gateway.endpoints]
websocket = "http://127.0.0.1:18080"
grpc = "http://127.0.0.1:15051"
[profiles.app.processes.external]
enabled = false
[profiles.app.processes.external.command]
program = "echo"
args = ["{SECRET}"]
shell = false
[profiles.app.processes.external.env]
TOKEN = "{SECRET}"
[profiles.direct.processes]
"#
            ),
        )
        .unwrap();
    }

    fn gateway_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kaguya-gateway"));
        command
            .current_dir(&self.unrelated_cwd)
            .env("RUST_LOG", "off")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn invoke_gateway(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        let mut command = self.gateway_command();
        command.args(args);
        if stdin_bytes.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        run(command, stdin_bytes)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let temporary = std::env::temp_dir().canonicalize().unwrap();
        assert!(self.root.starts_with(temporary));
        assert!(self
            .root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("kaguya CLI "));
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn run(mut command: Command, stdin_bytes: Option<&[u8]>) -> Output {
    let mut child = command.spawn().unwrap();
    if let Some(bytes) = stdin_bytes {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(bytes).unwrap();
        drop(stdin);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "CLI command did not terminate: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn successful_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(SECRET));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(SECRET));
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "expected JSON stdout ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn collect(root: &Path, directory: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                entries.insert(relative, None);
                collect(root, &path, entries);
            } else {
                entries.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut entries = BTreeMap::new();
    collect(root, root, &mut entries);
    entries
}

fn json_path(value: &Value) -> PathBuf {
    PathBuf::from(value.as_str().expect("absolute JSON path"))
}

fn assert_instance_data(directory: &Path) {
    assert_eq!(
        fs::read_to_string(directory.join("SOUL.md")).unwrap(),
        "source soul\n"
    );
    assert_eq!(
        fs::read_to_string(directory.join("IDENTITY.md")).unwrap(),
        "source persona identity\n"
    );
    let database = rusqlite::Connection::open_with_flags(
        directory.join("kaguya.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let value: String = database
        .query_row("SELECT value FROM retained", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "kept");
    assert!(!directory.join("owner.toml").exists());
    assert!(!directory.join("instances").exists());
}

#[test]
fn gateway_init_dry_run_init_fork_and_startup_config_file_and_stdin_work() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.root);
    let data_root_str = fixture.data_root.to_str().unwrap();
    let settings_str = fixture.settings.to_str().unwrap();

    let dry = successful_json(fixture.invoke_gateway(
        &[
            "init-instance",
            "--dry-run",
            "--data-root",
            data_root_str,
            "--settings",
            settings_str,
        ],
        None,
    ));
    assert_eq!(dry["operation"], "init-instance");
    assert_eq!(dry["dry_run"], true);
    assert!(dry["instance_id"].is_null());
    assert_eq!(
        json_path(&dry["instances_directory"]),
        fixture.data_root.join("instances")
    );
    assert_eq!(
        json_path(&dry["initialization_sources"]["soul_path"]),
        fixture.sources.join("SOUL.md")
    );
    assert_eq!(snapshot(&fixture.root), before);

    let initialized = successful_json(fixture.invoke_gateway(
        &[
            "init-instance",
            "--data-root",
            data_root_str,
            "--settings",
            settings_str,
        ],
        None,
    ));
    assert_eq!(initialized["operation"], "init-instance");
    assert_eq!(initialized["status"], "created");
    assert_eq!(initialized["selection_changed"], false);
    let instance_id = initialized["instance_id"].as_str().unwrap();
    let session_id = initialized["default_session_id"].as_str().unwrap();
    let directory = fixture.data_root.join("instances").join(instance_id);
    let manifest = directory.join("instance.toml");
    assert_eq!(json_path(&initialized["manifest"]), manifest);
    assert_eq!(
        initialized["manifest_reference"],
        format!("instances/{instance_id}/instance.toml")
    );

    let database = rusqlite::Connection::open(directory.join("kaguya.db")).unwrap();
    database
        .execute_batch("CREATE TABLE retained(value TEXT); INSERT INTO retained VALUES ('kept');")
        .unwrap();
    drop(database);
    assert_instance_data(&directory);

    // Resolve deployment via Supervisor and validate Gateway via both stdin and file startup configs.
    fixture.select_manifest(initialized["manifest_reference"].as_str());
    let selection = DeploymentSelection::load(&fixture.runtime, Some("app".into())).unwrap();
    let resolved =
        resolve_deployment_from_selection(selection, Vec::<(OsString, OsString)>::new()).unwrap();
    let gw_startup: GatewayStartupConfig = resolved.gateway_startup.clone().unwrap();
    let startup_bytes = serde_json::to_vec(&gw_startup).unwrap();
    let startup_file = fixture.root.join("gateway startup.json");
    fs::write(&startup_file, &startup_bytes).unwrap();

    let data_before = snapshot(&directory);
    let via_stdin = successful_json(fixture.invoke_gateway(
        &["validate-config", "--startup-config", "-"],
        Some(&startup_bytes),
    ));
    let via_file = successful_json(fixture.invoke_gateway(
        &[
            "validate-config",
            "--startup-config",
            startup_file.to_str().unwrap(),
        ],
        None,
    ));
    assert_eq!(via_stdin, via_file);
    assert_eq!(via_stdin["valid"], true);
    assert_eq!(via_stdin["scope"]["instance_id"], instance_id);
    assert_eq!(via_stdin["scope"]["session_id"], session_id);
    assert_eq!(snapshot(&directory), data_before);

    // Scope mismatch must fail closed on Gateway startup validation.
    let mut wrong_scope = gw_startup.clone();
    wrong_scope.scope.session_id = Uuid::new_v4().to_string();
    let mismatch = fixture.invoke_gateway(
        &["validate-config", "--startup-config", "-"],
        Some(&serde_json::to_vec(&wrong_scope).unwrap()),
    );
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("does not match"));

    // Fork preserves source and creates independent identity/data.
    let forked = successful_json(fixture.invoke_gateway(
        &[
            "fork-instance",
            "--data-root",
            data_root_str,
            "--source-manifest",
            manifest.to_str().unwrap(),
        ],
        None,
    ));
    assert_ne!(forked["instance_id"], initialized["instance_id"]);
    assert_instance_data(&json_path(&forked["instance_directory"]));
    assert_instance_data(&directory);
}

#[test]
fn gateway_settings_validation_rejects_removed_or_invalid_settings() {
    let fixture = Fixture::new();
    let settings = fs::read_to_string(&fixture.settings).unwrap();
    let data_root_str = fixture.data_root.to_str().unwrap();
    let settings_str = fixture.settings.to_str().unwrap();

    for extra in [
        "db_path = 'old.db'\n",
        "rrf_k = 0\n",
        "rrf_k = nan\n",
        "[server]\nws_addr = '127.0.0.1:8080'\ngrpc_addr = '0.0.0.0:50051'\n",
        "[supervisor]\nurl = 'http://127.0.0.1:3001'\n",
        "[runtime]\nprofile = 'ignored'\n",
    ] {
        fs::write(&fixture.settings, format!("{settings}{extra}")).unwrap();
        let before = snapshot(&fixture.root);
        let output = fixture.invoke_gateway(
            &[
                "init-instance",
                "--dry-run",
                "--data-root",
                data_root_str,
                "--settings",
                settings_str,
            ],
            None,
        );
        assert!(!output.status.success(), "must reject {extra}");
        assert_eq!(snapshot(&fixture.root), before);
    }
}

#[test]
fn read_only_diagnostics_preserve_stale_staging_dirs_and_init_cleans_them() {
    let fixture = Fixture::new();
    let instances_dir = fixture.data_root.join("instances");
    let stale_dir = instances_dir.join(".staging-deadbeef-1234");
    fs::create_dir_all(&stale_dir).unwrap();
    fs::write(stale_dir.join(".init.lock"), b"").unwrap();
    fs::write(stale_dir.join("instance.toml"), b"broken partial").unwrap();

    let data_root_str = fixture.data_root.to_str().unwrap();
    let settings_str = fixture.settings.to_str().unwrap();
    let before = snapshot(&fixture.root);

    let dry = successful_json(fixture.invoke_gateway(
        &[
            "init-instance",
            "--dry-run",
            "--data-root",
            data_root_str,
            "--settings",
            settings_str,
        ],
        None,
    ));
    assert_eq!(dry["dry_run"], true);
    assert_eq!(snapshot(&fixture.root), before);

    let initialized = successful_json(fixture.invoke_gateway(
        &[
            "init-instance",
            "--data-root",
            data_root_str,
            "--settings",
            settings_str,
        ],
        None,
    ));
    let published_dir = json_path(&initialized["instance_directory"]);
    assert!(!stale_dir.exists());
    assert!(published_dir.join("instance.toml").is_file());
    assert!(published_dir.join("SOUL.md").is_file());
    assert!(published_dir.join("IDENTITY.md").is_file());
    assert!(!published_dir.join(".init.lock").exists());
}
