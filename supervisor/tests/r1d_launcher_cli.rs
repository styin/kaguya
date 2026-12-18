//! Black-box CLI tests for `kaguya-supervisor` resolution, diagnostics,
//! `resolve-plan`, redaction, and nonmutating preflight.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use uuid::Uuid;

const SECRET_LITERAL: &str = "r1d-literal-secret-never-print";
const SECRET_ENV_VAL: &str = "r1d-env-ref-secret-never-print";

struct SupervisorFixture {
    root: PathBuf,
    runtime: PathBuf,
    settings: PathBuf,
    data_root: PathBuf,
    unrelated_cwd: PathBuf,
    instance_id: String,
    session_id: String,
}

impl SupervisorFixture {
    fn new(selected: bool) -> Self {
        let root = std::env::temp_dir().join(format!(
            "kaguya supervisor CLI {} with spaces",
            Uuid::new_v4()
        ));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let settings = root.join("component settings/gateway.toml");
        let sources = root.join("init sources");
        let data_root = root.join("portable data");
        let unrelated_cwd = root.join("unrelated cwd");
        for dir in [settings.parent().unwrap(), &sources, &unrelated_cwd] {
            fs::create_dir(dir).unwrap();
        }
        fs::create_dir(root.join("workspace")).unwrap();
        fs::write(sources.join("SOUL.md"), "soul\n").unwrap();
        fs::write(sources.join("IDENTITY.md"), "identity\n").unwrap();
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
"#,
        )
        .unwrap();

        let instance_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let manifest_line = if selected {
            let inst_dir = data_root.join("instances").join(&instance_id);
            fs::create_dir_all(&inst_dir).unwrap();
            fs::write(
                inst_dir.join("instance.toml"),
                format!(
                    "schema_version = 1\ninstance_id = \"{instance_id}\"\ndefault_session_id = \"{session_id}\"\n"
                ),
            )
            .unwrap();
            fs::write(inst_dir.join("SOUL.md"), "soul\n").unwrap();
            fs::write(inst_dir.join("IDENTITY.md"), "identity\n").unwrap();
            format!("[instance]\nmanifest = \"instances/{instance_id}/instance.toml\"\n")
        } else {
            String::new()
        };

        let runtime = root.join("kaguya.runtime.toml");
        fs::write(
            &runtime,
            format!(
                r#"profile = "app"
gateway_settings = "component settings/gateway.toml"
supervisor_addr = "127.0.0.1:3901"

[paths]
mode = "portable"
portable_root = "portable data"

{manifest_line}

[llm]
base_url = "http://localhost:1234"
health_path = "/v1/models"

[profiles.app.processes.gateway]
enabled = true
launch = "eager"
criticality = "required"
cwd = "."
[profiles.app.processes.gateway.command]
program = "kaguya-gateway"
shell = false
[profiles.app.processes.gateway.env]
LITERAL_KEY = "{SECRET_LITERAL}"
ENV_KEY = {{ env = "R1D_CLI_SECRET_REF" }}
[profiles.app.processes.gateway.bind]
websocket = "127.0.0.1:18080"
grpc = "0.0.0.0:15051"
[profiles.app.processes.gateway.endpoints]
websocket = "http://127.0.0.1:18080"
grpc = "http://127.0.0.1:15051"

[profiles.app.processes.voice_stack]
enabled = true
launch = "eager"
criticality = "required"
cwd = "."
[profiles.app.processes.voice_stack.command]
program = "python"
args = ["main.py"]
shell = false
[profiles.app.processes.voice_stack.bind]
talker_grpc = "0.0.0.0:15053"
listener_grpc = "0.0.0.0:15055"
listener_audio = "0.0.0.0:15056"
[profiles.app.processes.voice_stack.endpoints]
talker_grpc = "http://127.0.0.1:15053"
listener_grpc = "http://127.0.0.1:15055"
listener_audio = "127.0.0.1:15056"

[profiles.app.processes.llm_server]
enabled = true
launch = "external"
criticality = "degraded_usable"
"#
            ),
        )
        .unwrap();

        Self {
            root,
            runtime,
            settings,
            data_root,
            unrelated_cwd,
            instance_id,
            session_id,
        }
    }

    fn run(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kaguya-supervisor"));
        cmd.current_dir(&self.unrelated_cwd)
            .env_remove("KAGUYA_RUNTIME_CONFIG")
            .env_remove("KAGUYA_RUNTIME_PROFILE")
            .env_remove("KAGUYA_GATEWAY_BIN")
            .env("R1D_CLI_SECRET_REF", SECRET_ENV_VAL)
            .env("RUST_LOG", "off")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().unwrap()
    }
}

impl Drop for SupervisorFixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn collect(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            if path.is_dir() {
                out.insert(rel, None);
                collect(root, &path, out);
            } else {
                out.insert(rel, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    collect(root, root, &mut out);
    out
}

fn parse_ok_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains(SECRET_LITERAL));
    assert!(!stderr.contains(SECRET_LITERAL));
    assert!(!stdout.contains(SECRET_ENV_VAL));
    assert!(!stderr.contains(SECRET_ENV_VAL));
    serde_json::from_str(&stdout).unwrap()
}

#[test]
fn resolve_plan_validate_and_show_config_are_read_only_redacted_and_coherent() {
    let fixture = SupervisorFixture::new(true);
    let before = snapshot(&fixture.root);
    let rt = fixture.runtime.to_str().unwrap();

    let plan = parse_ok_json(fixture.run(&["resolve-plan", "--runtime-config", rt], &[]));
    assert_eq!(plan["schema_version"], 1);
    assert_eq!(plan["supervisor_addr"], "127.0.0.1:3901");
    assert_eq!(plan["supervisor_origin"], "http://127.0.0.1:3901");
    assert_eq!(plan["gateway_http_target"], "http://127.0.0.1:18080");
    assert_eq!(plan["gateway_ws_target"], "ws://127.0.0.1:18080");
    assert_eq!(plan["scope"]["instance_id"], fixture.instance_id);
    assert_eq!(plan["scope"]["session_id"], fixture.session_id);
    assert_eq!(
        plan["processes"]["gateway"]["command"]["args"],
        serde_json::json!(["run", "--startup-config", "-"])
    );
    assert_eq!(
        plan["processes"]["voice_stack"]["command"]["args"],
        serde_json::json!(["main.py", "--startup-config", "-"])
    );

    let gw_service = parse_ok_json(fixture.run(
        &[
            "resolve-plan",
            "--service",
            "gateway",
            "--runtime-config",
            rt,
        ],
        &[],
    ));
    assert_eq!(gw_service, plan["services"]["gateway"]);
    assert_eq!(gw_service["schema_version"], 1);

    let voice_service = parse_ok_json(fixture.run(
        &[
            "resolve-plan",
            "--service",
            "voice_stack",
            "--runtime-config",
            rt,
        ],
        &[],
    ));
    assert_eq!(voice_service, plan["services"]["voice_stack"]);
    assert_eq!(voice_service["llm_base_url"], "http://localhost:1234");
    assert_eq!(voice_service["disable_dotenv"], true);
    assert_eq!(voice_service["bind"]["listener_audio_port"], 15056);

    let show = parse_ok_json(fixture.run(&["show-config", "--runtime-config", rt], &[]));
    let validate = parse_ok_json(fixture.run(&["validate-config", "--runtime-config", rt], &[]));
    assert_eq!(show, validate);
    assert_eq!(show, plan["diagnostics"]);

    assert_eq!(snapshot(&fixture.root), before);
}

#[test]
fn wrapper_init_and_fork_pass_resolved_paths_and_strip_ambient_kaguya_env() {
    let fixture = SupervisorFixture::new(false);
    let capture = fixture.root.join("captured.txt");
    let mock_bin = if cfg!(windows) {
        let p = fixture.root.join("mock gateway.cmd");
        fs::write(
            &p,
            format!(
                "@echo off\r\n> \"{}\" echo AMBIENT=%KAGUYA_AMBIENT%\r\n>> \"{}\" echo ARGS=%*\r\necho {{}}\r\n",
                capture.display(),
                capture.display()
            ),
        )
        .unwrap();
        p
    } else {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let p = fixture.root.join("mock gateway.sh");
        fs::write(
            &p,
            format!(
                "#!/bin/sh\n{{\n  printf 'AMBIENT=%s\\n' \"$KAGUYA_AMBIENT\"\n  printf 'ARGS=%s\\n' \"$*\"\n}} > \"{}\"\nprintf '{{}}\\n'\n",
                capture.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    };

    let rt = fixture.runtime.to_str().unwrap();
    let mock_str = mock_bin.to_str().unwrap();

    let _ = parse_ok_json(fixture.run(
        &["init-instance", "--runtime-config", rt],
        &[
            ("KAGUYA_GATEWAY_BIN", mock_str),
            ("KAGUYA_AMBIENT", "must-be-stripped"),
        ],
    ));
    let recorded = fs::read_to_string(&capture).unwrap();
    assert!(
        recorded.contains("AMBIENT=\n") || recorded.contains("AMBIENT=\r\n"),
        "{recorded}"
    );
    assert!(!recorded.contains("must-be-stripped"), "{recorded}");
    assert!(recorded.contains("init-instance"), "{recorded}");
    assert!(recorded.contains("--data-root"), "{recorded}");
    assert!(recorded.contains("--settings"), "{recorded}");
    assert!(
        recorded.contains(fixture.data_root.to_str().unwrap()),
        "{recorded}"
    );
    assert!(
        recorded.contains(fixture.settings.to_str().unwrap()),
        "{recorded}"
    );
}

#[test]
fn wrapper_init_validates_runtime_topology_even_when_gateway_bin_override_is_set() {
    let fixture = SupervisorFixture::new(false);
    // Remove [llm] while voice_stack remains enabled so RuntimeConfig validation fails.
    let broken_toml = fs::read_to_string(&fixture.runtime).unwrap().replace(
        "[llm]\nbase_url = \"http://localhost:1234\"\nhealth_path = \"/v1/models\"",
        "",
    );
    fs::write(&fixture.runtime, broken_toml).unwrap();

    let output = fixture.run(
        &[
            "init-instance",
            "--dry-run",
            "--runtime-config",
            fixture.runtime.to_str().unwrap(),
        ],
        &[("KAGUYA_GATEWAY_BIN", "nonexistent-should-not-run")],
    );
    assert!(
        !output.status.success(),
        "expected init-instance to reject broken topology even with KAGUYA_GATEWAY_BIN set"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[llm]"), "unexpected stderr: {stderr}");
}
