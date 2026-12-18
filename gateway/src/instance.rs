//! Instance identity, portable data, explicit creation/forking, and active leases.
//! The selected instance-local manifest is the only durable identity authority.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config::{toml_error, InitTemplatesConfig};
use kaguya_protocol::session_scope::SessionScope;

const SCHEMA_VERSION: u32 = 1;
const STAGING_PREFIX: &str = ".staging-";
const STAGING_LOCK_SUFFIX: &str = ".lock";

fn staging_lock_path(staging_dir: &Path) -> PathBuf {
    let name = staging_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    staging_dir.with_file_name(format!("{name}{STAGING_LOCK_SUFFIX}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceIdentity {
    pub schema_version: u32,
    pub instance_id: String,
    pub default_session_id: String,
}

#[derive(Debug, Clone)]
pub struct InstancePaths {
    pub root: PathBuf,
    pub soul: PathBuf,
    pub persona_identity: PathBuf,
    pub rag_db: PathBuf,
}

/// File handles retain OS locks until Gateway or the explicit operation drops
/// the lease. Lock files are synchronization resources, not identity metadata.
pub struct InstanceLease {
    _instance_lock: File,
    _data_lock: File,
    pub identity: InstanceIdentity,
    pub paths: InstancePaths,
}

impl InstanceIdentity {
    /// The runtime scope this manifest selects.
    pub fn scope(&self) -> Result<SessionScope> {
        SessionScope::parse(&self.instance_id, &self.default_session_id)
    }

    fn new() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            instance_id: Uuid::new_v4().to_string(),
            default_session_id: Uuid::new_v4().to_string(),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            bail!("unsupported instance manifest schema version");
        }
        self.scope()?;
        Ok(())
    }
}

pub fn validate_manifest_location(manifest: &Path, instance_id: &str) -> Result<PathBuf> {
    let parent = manifest
        .parent()
        .context("instance manifest has no parent")?;
    if manifest.file_name() != Some(std::ffi::OsStr::new("instance.toml"))
        || parent.file_name() != Some(std::ffi::OsStr::new(instance_id))
    {
        bail!(
            "instance manifest must be named instance.toml inside its declared InstanceId directory"
        );
    }
    Ok(parent.to_path_buf())
}

impl InstancePaths {
    fn from_manifest(manifest: &Path, identity: &InstanceIdentity) -> Result<Self> {
        let root = validate_manifest_location(manifest, &identity.instance_id)?;
        Ok(Self {
            soul: root.join("SOUL.md"),
            persona_identity: root.join("IDENTITY.md"),
            rag_db: root.join("kaguya.db"),
            root,
        })
    }
}

fn readable_file(path: &Path, description: &str) -> Result<()> {
    if !path.is_file() {
        bail!(
            "{description} is missing or not a regular file: {}",
            path.display()
        );
    }
    File::open(path).with_context(|| format!("{description} is unreadable: {}", path.display()))?;
    Ok(())
}

/// Read-only inspection: no leases, directories, SQLite connections, or runtime
/// files are created by validation or effective-selection diagnostics.
pub fn inspect(manifest: &Path) -> Result<(InstanceIdentity, InstancePaths)> {
    let content = fs::read_to_string(manifest).with_context(|| {
        format!(
            "instance manifest missing or unreadable: {}",
            manifest.display()
        )
    })?;
    let identity: InstanceIdentity = toml::from_str(&content)
        .map_err(|error| toml_error("instance manifest", &content, &error))?;
    identity.validate()?;
    let paths = InstancePaths::from_manifest(manifest, &identity)?;
    readable_file(&paths.soul, "instance SOUL.md")?;
    readable_file(&paths.persona_identity, "instance persona IDENTITY.md")?;
    if paths.rag_db.try_exists()? {
        readable_file(&paths.rag_db, "instance RAG database")?;
    }
    Ok((identity, paths))
}

/// Check `init-instance` preconditions without creating anything.
pub fn check_init(data_root: &Path, templates: &InitTemplatesConfig) -> Result<()> {
    if data_root.try_exists()? && !data_root.is_dir() {
        bail!("data root exists but is not a directory");
    }
    readable_file(&templates.soul_path, "initial persona SOUL.md source")?;
    readable_file(
        &templates.identity_path,
        "initial persona IDENTITY.md source",
    )?;
    Ok(())
}

/// Per-user directory for instance-ID locks. It must not follow `TMPDIR`,
/// which differs between launch contexts and would let a restored copy of
/// the same instance run twice.
fn instance_lock_dir() -> Result<PathBuf> {
    let dir = dirs::data_local_dir()
        .context("cannot determine the per-user data directory for instance locks")?
        .join("kaguya")
        .join("instance-locks");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(dir)
}

fn acquire_locks(identity: InstanceIdentity, paths: InstancePaths) -> Result<InstanceLease> {
    let instance_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(instance_lock_dir()?.join(format!("{}.lock", identity.instance_id)))?;
    instance_lock
        .try_lock()
        .context("instance identity is already owned by another local Gateway process")?;
    let data_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.root.join(".owner.lock"))?;
    data_lock
        .try_lock()
        .context("instance data directory is already owned by another Gateway process")?;
    Ok(InstanceLease {
        _instance_lock: instance_lock,
        _data_lock: data_lock,
        identity,
        paths,
    })
}

pub fn load_required(manifest: &Path, expected_scope: SessionScope) -> Result<InstanceLease> {
    let (identity, paths) = inspect(manifest)?;
    if identity.scope()? != expected_scope {
        bail!("instance manifest scope does not match startup configuration");
    }
    acquire_locks(identity, paths)
}

fn copy_file_durable(source: &Path, target: &Path) -> Result<()> {
    let mut input = File::open(source)
        .with_context(|| format!("failed to open source file: {}", source.display()))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .with_context(|| format!("failed to create staged file: {}", target.display()))?;
    std::io::copy(&mut input, &mut output)?;
    output.sync_all()?;
    Ok(())
}

fn copy_db(source: &Path, target: &Path, rebind_session: Option<(&str, &str)>) -> Result<()> {
    if !source.try_exists()? {
        return Ok(());
    }
    let destination = target
        .to_str()
        .context("SQLite snapshot destination is not Unicode")?;
    let connection =
        rusqlite::Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.execute("VACUUM main INTO ?1", [destination])?;
    drop(connection);
    if let Some((old_session_id, new_session_id)) = rebind_session {
        let staged = rusqlite::Connection::open(target)?;
        staged.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )?;
        let user_version: u32 = staged.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if user_version > crate::storage::CURRENT_SCHEMA_VERSION {
            bail!(
                "unsupported kaguya.db schema version {user_version} (max supported: {})",
                crate::storage::CURRENT_SCHEMA_VERSION
            );
        }
        let has_event_records: bool = staged.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'event_records')",
            [],
            |row| row.get(0),
        )?;
        if has_event_records {
            staged.execute(
                "UPDATE event_records SET session_id = ?1 WHERE session_id = ?2",
                rusqlite::params![new_session_id, old_session_id],
            )?;
        }
        drop(staged);
    }
    let synced = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .with_context(|| {
            format!(
                "failed to open staged database for sync: {}",
                target.display()
            )
        })?;
    synced.sync_all()?;
    Ok(())
}

fn fsync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Remove unlocked `.staging-*` directories (and orphan unlocked `.staging-*.lock`
/// files) left behind by interrupted `init-instance` or `fork-instance` runs.
/// Must never be called by read-only diagnostic commands.
fn cleanup_stale_staging_dirs(instances_dir: &Path) -> Result<()> {
    if !instances_dir.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(instances_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with(STAGING_PREFIX) {
            continue;
        }
        let path = entry.path();
        if let Some(stem) = name_str.strip_suffix(STAGING_LOCK_SUFFIX) {
            if !path.is_file() || instances_dir.join(stem).try_exists()? {
                continue;
            }
            let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            if file.try_lock().is_err() {
                continue;
            }
            drop(file);
            let _ = fs::remove_file(&path);
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let lock_path = staging_lock_path(&path);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path);
        let Ok(file) = lock_file else {
            continue;
        };
        if file.try_lock().is_err() {
            // Another init/fork process actively owns this staging directory.
            continue;
        }
        // Hold the sibling lock while removing the staging directory so no concurrent
        // publication can race with cleanup, then drop the handle and unlink the lock file.
        fs::remove_dir_all(&path).with_context(|| {
            format!(
                "failed to clean up stale staging directory: {}",
                path.display()
            )
        })?;
        drop(file);
        let _ = fs::remove_file(&lock_path);
    }
    Ok(())
}

struct StagingDir {
    path: PathBuf,
    lock_path: PathBuf,
    lock: Option<File>,
    published: bool,
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
        self.lock.take();
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn verify_staged_directory(
    staging_dir: &Path,
    expected: &InstanceIdentity,
    expect_db: bool,
) -> Result<()> {
    let manifest = staging_dir.join("instance.toml");
    let content = fs::read_to_string(&manifest).with_context(|| {
        format!(
            "staged instance manifest missing or unreadable: {}",
            manifest.display()
        )
    })?;
    let loaded: InstanceIdentity = toml::from_str(&content)
        .map_err(|error| toml_error("staged instance manifest", &content, &error))?;
    loaded.validate()?;
    if loaded != *expected {
        bail!("staged instance failed identity readback");
    }
    readable_file(&staging_dir.join("SOUL.md"), "staged instance SOUL.md")?;
    readable_file(
        &staging_dir.join("IDENTITY.md"),
        "staged instance persona IDENTITY.md",
    )?;
    if expect_db {
        let staged_db = staging_dir.join("kaguya.db");
        readable_file(&staged_db, "staged instance RAG database")?;
        let conn = rusqlite::Connection::open_with_flags(
            &staged_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if check != "ok" {
            bail!("staged instance RAG database failed integrity check: {check}");
        }
    }
    Ok(())
}

/// Stage persona files, manifest, and optional SQLite snapshot in a sibling
/// `.staging-<instance_id>-<nonce>` directory guarded by a sibling
/// `.staging-<instance_id>-<nonce>.lock` file held across atomic `fs::rename`.
/// Failed writes never mint a replacement identity as recovery.
fn create_instance(
    data_root: &Path,
    identity: InstanceIdentity,
    soul: &Path,
    persona: &Path,
    db: Option<(&Path, &str)>,
) -> Result<(InstanceIdentity, PathBuf)> {
    readable_file(soul, "persona SOUL.md source")?;
    readable_file(persona, "persona IDENTITY.md source")?;
    let expect_db = match db {
        Some((db_path, _)) if db_path.try_exists()? => {
            readable_file(db_path, "RAG snapshot source")?;
            true
        }
        _ => false,
    };
    let instances_dir = data_root.join("instances");
    let final_dir = instances_dir.join(&identity.instance_id);
    let manifest = final_dir.join("instance.toml");
    let _paths = InstancePaths::from_manifest(&manifest, &identity)?;
    if final_dir.try_exists()? {
        bail!(
            "new instance directory already exists: {}",
            final_dir.display()
        );
    }

    fs::create_dir_all(&instances_dir)?;
    cleanup_stale_staging_dirs(&instances_dir)?;

    let staging_path = instances_dir.join(format!(
        "{STAGING_PREFIX}{}-{}",
        identity.instance_id,
        Uuid::new_v4().simple()
    ));
    let lock_path = staging_lock_path(&staging_path);
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lock_path)?;
    lock_file
        .try_lock()
        .context("failed to acquire staging initialization lock")?;
    let mut staging = StagingDir {
        path: staging_path,
        lock_path,
        lock: Some(lock_file),
        published: false,
    };
    fs::create_dir(&staging.path)
        .context("staging directory already exists or cannot be created")?;

    copy_file_durable(soul, &staging.path.join("SOUL.md"))?;
    copy_file_durable(persona, &staging.path.join("IDENTITY.md"))?;
    if expect_db {
        if let Some((db_path, source_session_id)) = db {
            copy_db(
                db_path,
                &staging.path.join("kaguya.db"),
                Some((source_session_id, identity.default_session_id.as_str())),
            )?;
        }
    }

    let staged_manifest = staging.path.join("instance.toml");
    {
        use std::io::Write;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged_manifest)?;
        output.write_all(toml::to_string(&identity)?.as_bytes())?;
        output.sync_all()?;
    }

    verify_staged_directory(&staging.path, &identity, expect_db)?;

    // Keep the sibling lock held across directory fsync and atomic rename so
    // concurrent `cleanup_stale_staging_dirs` cannot delete the staging dir,
    // while still permitting NTFS directory rename on Windows.
    fsync_dir(&staging.path)?;
    fs::rename(&staging.path, &final_dir).context("failed to publish staged instance directory")?;
    staging.published = true;
    fsync_dir(&instances_dir)?;
    drop(staging);

    let verified = inspect(&manifest)?;
    if verified.0 != identity {
        bail!("created instance failed identity readback");
    }
    Ok((identity, manifest))
}

pub fn init_instance(
    data_root: &Path,
    templates: &InitTemplatesConfig,
) -> Result<(InstanceIdentity, PathBuf)> {
    check_init(data_root, templates)?;
    create_instance(
        data_root,
        InstanceIdentity::new(),
        &templates.soul_path,
        &templates.identity_path,
        None,
    )
}

/// Copy the selected instance's data under new instance/session IDs.
pub fn fork_instance(
    data_root: &Path,
    source_manifest: &Path,
) -> Result<(InstanceIdentity, PathBuf)> {
    if data_root.try_exists()? && !data_root.is_dir() {
        bail!("data_root must be a directory");
    }
    let (identity, paths) = inspect(source_manifest)?;
    let source = acquire_locks(identity, paths)?;
    create_instance(
        data_root,
        InstanceIdentity::new(),
        &source.paths.soul,
        &source.paths.persona_identity,
        Some((
            &source.paths.rag_db,
            source.identity.default_session_id.as_str(),
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GatewayConfig;

    #[test]
    fn invalid_instance_identifiers_are_rejected() {
        let mut identity = InstanceIdentity::new();
        identity.instance_id = "invalid".into();
        assert!(identity.validate().is_err());
        identity.instance_id = Uuid::new_v4().to_string();
        identity.default_session_id = identity.instance_id.clone();
        assert!(identity.validate().is_err());
        identity.default_session_id = Uuid::new_v4().to_string();
        identity.schema_version = 2;
        assert!(identity.validate().is_err());
    }

    #[test]
    fn local_manifest_init_fork_and_locks_preserve_data() {
        let root = std::env::temp_dir().join(format!("kaguya instance {} spaces", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let data_root = root.join("data");
        fs::write(root.join("soul.md"), "original soul").unwrap();
        fs::write(root.join("persona.md"), "original persona identity").unwrap();
        let mut config = GatewayConfig::default();
        config.init_templates.soul_path = root.join("soul.md");
        config.init_templates.identity_path = root.join("persona.md");
        check_init(&data_root, &config.init_templates).unwrap();
        assert!(!data_root.exists());
        let (identity, manifest) = init_instance(&data_root, &config.init_templates).unwrap();
        let expected_scope = identity.scope().unwrap();
        let (loaded, paths) = inspect(&manifest).unwrap();
        assert_eq!(loaded, identity);
        assert!(
            !paths.rag_db.exists(),
            "initialization starts without old data"
        );
        let db = rusqlite::Connection::open(&paths.rag_db).unwrap();
        db.execute_batch(
            "CREATE TABLE retained (value TEXT); INSERT INTO retained VALUES ('preserved');",
        )
        .unwrap();
        drop(db);
        assert_eq!(paths.root, manifest.parent().unwrap());
        assert!(!paths.root.join("owner.toml").exists());
        assert!(!paths.root.join("instances").exists());
        assert!(!paths.root.join(".owner.lock").exists());
        assert!(!instance_lock_dir()
            .unwrap()
            .join(format!("{}.lock", identity.instance_id))
            .exists());
        let wrong_scope =
            SessionScope::parse(&Uuid::new_v4().to_string(), &identity.default_session_id).unwrap();
        assert!(load_required(&manifest, wrong_scope).is_err());
        let lease = load_required(&manifest, expected_scope).unwrap();
        // Read-only validation is usable even while the running instance holds
        // leases; it checks metadata without attempting to acquire ownership.
        assert_eq!(inspect(&manifest).unwrap().0, identity);
        assert!(load_required(&manifest, expected_scope).is_err());
        assert!(fork_instance(&data_root, &manifest).is_err());
        let restored_root = root.join("restored");
        let restored_directory = restored_root
            .join("data/instances")
            .join(&identity.instance_id);
        fs::create_dir_all(&restored_directory).unwrap();
        let restored_manifest = restored_directory.join("instance.toml");
        fs::copy(&manifest, &restored_manifest).unwrap();
        fs::copy(&paths.soul, restored_directory.join("SOUL.md")).unwrap();
        fs::copy(
            &paths.persona_identity,
            restored_directory.join("IDENTITY.md"),
        )
        .unwrap();
        assert!(load_required(&restored_manifest, expected_scope).is_err());
        drop(lease);
        let restored_lease = load_required(&restored_manifest, expected_scope).unwrap();
        assert!(load_required(&manifest, expected_scope).is_err());
        drop(restored_lease);
        let data_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .open(paths.root.join(".owner.lock"))
            .unwrap();
        data_lock.try_lock().unwrap();
        assert!(load_required(&manifest, expected_scope)
            .err()
            .unwrap()
            .to_string()
            .contains("data directory"));
        drop(data_lock);
        let mut changed = identity.clone();
        changed.default_session_id = Uuid::new_v4().to_string();
        fs::write(&manifest, toml::to_string(&changed).unwrap()).unwrap();
        assert_eq!(inspect(&manifest).unwrap().0, changed);
        let data_before_fork = fs::read(&manifest).unwrap();
        let (independent, new_manifest) = fork_instance(&data_root, &manifest).unwrap();
        assert_ne!(independent.instance_id, identity.instance_id);
        assert_ne!(independent.default_session_id, changed.default_session_id);
        assert_eq!(fs::read(&manifest).unwrap(), data_before_fork);
        let connection =
            rusqlite::Connection::open(new_manifest.parent().unwrap().join("kaguya.db")).unwrap();
        let retained: String = connection
            .query_row("SELECT value FROM retained", [], |row| row.get(0))
            .unwrap();
        assert_eq!(retained, "preserved");
        drop(connection);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_existing_manifest_and_wrong_directory_fail_read_only() {
        let root = std::env::temp_dir().join(format!("kaguya inspect {}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let identity = InstanceIdentity::new();
        let manifest = root.join("instance.toml");
        fs::write(&manifest, toml::to_string(&identity).unwrap()).unwrap();
        assert!(inspect(&manifest).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn instance_locks_live_in_a_per_user_directory_not_tmpdir() {
        let dir = instance_lock_dir().unwrap();
        assert!(dir.ends_with(Path::new("kaguya").join("instance-locks")));
        assert!(!dir.starts_with(std::env::temp_dir()));
    }

    #[test]
    fn init_and_fork_clean_unlocked_staging_dirs_and_preserve_locked_staging_dirs() {
        let root = std::env::temp_dir().join(format!("kaguya staging {}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let data_root = root.join("data");
        fs::write(root.join("soul.md"), "original soul").unwrap();
        fs::write(root.join("persona.md"), "original persona identity").unwrap();
        let mut config = GatewayConfig::default();
        config.init_templates.soul_path = root.join("soul.md");
        config.init_templates.identity_path = root.join("persona.md");

        let instances_dir = data_root.join("instances");
        fs::create_dir_all(&instances_dir).unwrap();
        let stale = instances_dir.join(format!("{STAGING_PREFIX}stale-1111"));
        let stale_lock = staging_lock_path(&stale);
        fs::create_dir(&stale).unwrap();
        fs::write(&stale_lock, b"").unwrap();
        fs::write(stale.join("partial.tmp"), b"interrupted").unwrap();

        let orphan_lock =
            instances_dir.join(format!("{STAGING_PREFIX}orphan-9999{STAGING_LOCK_SUFFIX}"));
        fs::write(&orphan_lock, b"").unwrap();

        let active = instances_dir.join(format!("{STAGING_PREFIX}active-2222"));
        let active_lock_path = staging_lock_path(&active);
        fs::create_dir(&active).unwrap();
        let active_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&active_lock_path)
            .unwrap();
        active_lock.try_lock().unwrap();

        // Read-only precondition check must never touch staging directories.
        check_init(&data_root, &config.init_templates).unwrap();
        assert!(stale.exists());
        assert!(stale_lock.exists());
        assert!(orphan_lock.exists());
        assert!(active.exists());

        let (_identity, manifest) = init_instance(&data_root, &config.init_templates).unwrap();
        let instance_dir = manifest.parent().unwrap();
        assert!(
            !stale.exists(),
            "unlocked stale staging dir must be cleaned"
        );
        assert!(
            !stale_lock.exists(),
            "unlocked stale staging lock must be cleaned"
        );
        assert!(
            !orphan_lock.exists(),
            "orphan unlocked staging lock must be cleaned"
        );
        assert!(active.exists(), "locked staging dir must be preserved");
        assert!(
            active_lock_path.exists(),
            "locked staging sibling lock must be preserved"
        );
        assert!(!instance_dir.join("kaguya.db").exists());

        // Fork must likewise clean any unlocked stale staging dir while preserving locked ones.
        let stale_fork = instances_dir.join(format!("{STAGING_PREFIX}fork-stale-3333"));
        let stale_fork_lock = staging_lock_path(&stale_fork);
        fs::create_dir(&stale_fork).unwrap();
        fs::write(&stale_fork_lock, b"").unwrap();
        assert!(inspect(&manifest).is_ok());
        assert!(stale_fork.exists());

        let (_, _forked_manifest) = fork_instance(&data_root, &manifest).unwrap();
        assert!(!stale_fork.exists());
        assert!(!stale_fork_lock.exists());
        assert!(active.exists());

        drop(active_lock);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verify_staged_directory_rejects_corrupted_btree_page() {
        let root = std::env::temp_dir().join(format!("kaguya-corrupt-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let identity = InstanceIdentity::new();
        fs::write(
            root.join("instance.toml"),
            toml::to_string(&identity).unwrap(),
        )
        .unwrap();
        fs::write(root.join("SOUL.md"), "soul").unwrap();
        fs::write(root.join("IDENTITY.md"), "identity").unwrap();
        let db_path = root.join("kaguya.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
                 CREATE INDEX idx_items_body ON items(body);",
            )
            .unwrap();
            for i in 0..200 {
                conn.execute(
                    "INSERT INTO items (body) VALUES (?1)",
                    [format!("payload-{i:04}-{}", "x".repeat(120))],
                )
                .unwrap();
            }
        }
        verify_staged_directory(&root, &identity, true).unwrap();

        // Corrupt a B-tree page well past the 100-byte header on page 1.
        let mut bytes = fs::read(&db_path).unwrap();
        assert!(bytes.len() >= 4096 * 4);
        for b in &mut bytes[4096 * 2..4096 * 2 + 256] {
            *b = 0xFF;
        }
        fs::write(&db_path, &bytes).unwrap();

        let err = verify_staged_directory(&root, &identity, true).unwrap_err();
        assert!(
            err.to_string().contains("integrity check"),
            "unexpected error: {err}"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_staged_creation_leaves_no_partial_instance_or_staging_dir() {
        let root = std::env::temp_dir().join(format!("kaguya stage-fail {}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("gateway.toml"), "# component fixture").unwrap();
        fs::write(root.join("soul.md"), "soul").unwrap();
        fs::write(root.join("persona.md"), "persona").unwrap();
        // Invalid SQLite content forces `copy_db` to fail inside staging.
        fs::write(root.join("corrupt.db"), b"not a sqlite file").unwrap();
        let data_root = root.join("data");
        let fixed = InstanceIdentity::new();
        let instances_dir = data_root.join("instances");

        let err = create_instance(
            &data_root,
            fixed.clone(),
            &root.join("soul.md"),
            &root.join("persona.md"),
            Some((&root.join("corrupt.db"), fixed.default_session_id.as_str())),
        )
        .unwrap_err();
        assert!(!err.to_string().is_empty());
        assert!(!instances_dir.join(&fixed.instance_id).exists());
        let entries: Vec<_> = fs::read_dir(&instances_dir).unwrap().collect();
        assert!(
            entries.is_empty(),
            "failed staged creation must leave zero published or staging directories"
        );

        // Missing source fails before creating any directories.
        let missing_fixed = InstanceIdentity::new();
        assert!(create_instance(
            &data_root,
            missing_fixed.clone(),
            &root.join("missing.md"),
            &root.join("persona.md"),
            None,
        )
        .is_err());
        assert!(!instances_dir.join(&missing_fixed.instance_id).exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn fork_instance_rebinds_event_records_session_id_and_preserves_soft_delete() {
        use crate::rag::store::{MemoryEntry, MemoryType, RagStore};
        use crate::storage::events::{
            EventOutcome, EventStore, GenerationCompletion, UserInputChannel,
        };
        use crate::storage::KaguyaDb;

        let root = std::env::temp_dir().join(format!("kaguya-fork-events-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let data_root = root.join("data");
        fs::write(root.join("soul.md"), "soul").unwrap();
        fs::write(root.join("persona.md"), "persona").unwrap();
        let mut config = GatewayConfig::default();
        config.init_templates.soul_path = root.join("soul.md");
        config.init_templates.identity_path = root.join("persona.md");

        let (src_id, src_manifest) = init_instance(&data_root, &config.init_templates).unwrap();
        let src_db_path = src_manifest.parent().unwrap().join("kaguya.db");
        let (inp_id, gen_id) = {
            let db = KaguyaDb::open(&src_db_path).unwrap();
            let store = EventStore::new(db.clone(), src_id.default_session_id.clone(), 10);
            let rag = RagStore::from_db(db);
            let inp = store
                .record_user_input("I prefer Rust", UserInputChannel::Typed, None, None, None)
                .await
                .unwrap();
            let gen_rec = store
                .begin_generation(&[inp.id.clone()], &[])
                .await
                .unwrap();
            store
                .complete_generation(&GenerationCompletion {
                    generation_id: gen_rec.id.clone(),
                    outcome: EventOutcome::Completed,
                    content: Some("Noted your Rust preference.".into()),
                    unspoken_text: None,
                    interrupt_reason: None,
                    emotions: vec![],
                    retrieved_memory_ids: vec![],
                })
                .await
                .unwrap();
            rag.insert_memory_with_sources(
                &MemoryEntry {
                    id: "mem-fork-1".into(),
                    content: "User prefers Rust".into(),
                    memory_type: MemoryType::Preference,
                    created_at: 1000,
                },
                &[inp.id.clone(), gen_rec.id.clone()],
            )
            .await
            .unwrap();
            (inp.id, gen_rec.id)
        };

        let (fork_id, fork_manifest) = fork_instance(&data_root, &src_manifest).unwrap();
        let fork_dir = fork_manifest.parent().unwrap();
        assert!(!fork_dir.join("kaguya.db-wal").exists());
        assert!(!fork_dir.join("kaguya.db-shm").exists());

        let fork_db = KaguyaDb::open(fork_dir.join("kaguya.db")).unwrap();
        let fork_store = EventStore::new(fork_db.clone(), fork_id.default_session_id.clone(), 10);
        let fork_rag = RagStore::from_db(fork_db);

        let replay = fork_store.transcript_replay(0).await.unwrap();
        assert_eq!(replay.entries.len(), 2);
        let prompt = fork_store.recent_for_prompt(None).await.unwrap();
        assert_eq!(prompt.len(), 2);
        assert!(fork_rag.get_memory("mem-fork-1").await.is_some());

        // Soft-deleting both source records in the fork cascades only within the fork DB.
        assert_eq!(fork_store.soft_delete_record(&inp_id).await.unwrap(), 0);
        assert_eq!(fork_store.soft_delete_record(&gen_id).await.unwrap(), 1);
        assert!(fork_rag.get_memory("mem-fork-1").await.is_none());

        drop(fork_rag);
        drop(fork_store);
        let src_db = KaguyaDb::open(&src_db_path).unwrap();
        let src_store = EventStore::new(src_db.clone(), src_id.default_session_id, 10);
        let src_rag = RagStore::from_db(src_db);
        assert_eq!(
            src_store.transcript_replay(0).await.unwrap().entries.len(),
            2
        );
        assert!(src_rag.get_memory("mem-fork-1").await.is_some());

        drop(src_rag);
        drop(src_store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fork_instance_rejects_file_data_root_before_acquiring_locks() {
        let root = std::env::temp_dir().join(format!("kaguya-fork-file-{}", Uuid::new_v4()));
        let src_data_root = root.join("src-data");
        let file_data_root = root.join("not-a-dir");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("SOUL.md"), "soul").unwrap();
        fs::write(root.join("IDENTITY.md"), "identity").unwrap();
        fs::write(&file_data_root, "regular file").unwrap();

        let templates = InitTemplatesConfig {
            soul_path: root.join("SOUL.md"),
            identity_path: root.join("IDENTITY.md"),
        };
        let (_src_id, src_manifest) = init_instance(&src_data_root, &templates).unwrap();
        let src_dir = src_manifest.parent().unwrap();
        assert!(!src_dir.join(".instance.lock").exists());

        let err = fork_instance(&file_data_root, &src_manifest).unwrap_err();
        assert!(
            err.to_string().contains("data_root must be a directory"),
            "{err}"
        );
        assert!(
            !src_dir.join(".instance.lock").exists(),
            "fork_instance should reject file data_root before creating source lock files"
        );

        fs::remove_dir_all(root).unwrap();
    }
}
