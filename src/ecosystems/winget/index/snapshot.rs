use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::storage::atomic::atomic_write;

const SNAPSHOT_DIR: &str = "snapshots";
const STAGING_DIR: &str = "staging";
const CURRENT_FILE: &str = "current.toml";
const DESCRIPTOR_FILE: &str = "snapshot.toml";
const CATALOG_FILE: &str = "catalog/index.db";

#[derive(Clone, Debug)]
pub(crate) struct SnapshotStore {
    inner: Arc<StoreInner>,
}

#[derive(Debug)]
struct StoreInner {
    data_dir: PathBuf,
    leases: Mutex<BTreeMap<LeaseKey, usize>>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct LeaseKey {
    source: String,
    revision: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PublishInput {
    pub(crate) source_fingerprint: String,
    pub(crate) created_at_unix_secs: u64,
    pub(crate) index_schema_version: String,
    pub(crate) manifest_commit: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct SnapshotDescriptor {
    pub(crate) source_fingerprint: String,
    pub(crate) revision: String,
    pub(crate) created_at_unix_secs: u64,
    pub(crate) catalog_sha256: String,
    pub(crate) index_schema_version: String,
    pub(crate) manifest_commit: String,
}

#[derive(Deserialize, Serialize)]
struct CurrentPointer {
    revision: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SnapshotLease {
    inner: Arc<StoreInner>,
    key: LeaseKey,
    path: PathBuf,
    descriptor: SnapshotDescriptor,
}

#[derive(Debug)]
pub(crate) struct StagingSnapshot {
    inner: Arc<StoreInner>,
    source: String,
    revision: String,
    path: PathBuf,
    active: bool,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct PruneReport {
    pub(crate) removed_revisions: u64,
    pub(crate) failed_revisions: u64,
}

#[derive(Debug, Error)]
pub(crate) enum SnapshotError {
    #[error("snapshot source `{0}` is invalid")]
    InvalidSource(String),
    #[error("snapshot source fingerprint does not match current configuration")]
    SourceMismatch,
    #[error("snapshot metadata is invalid: {0}")]
    InvalidMetadata(String),
    #[error("snapshot is incomplete: {0}")]
    Incomplete(String),
    #[error("snapshot storage failed: {0}")]
    Io(#[from] io::Error),
    #[error("snapshot metadata could not be decoded: {0}")]
    Decode(#[from] toml::de::Error),
    #[error("snapshot metadata could not be encoded: {0}")]
    Encode(#[from] toml::ser::Error),
}

impl SnapshotStore {
    pub(crate) fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                data_dir: data_dir.into(),
                leases: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    pub(crate) fn begin_staging(&self, source: &str) -> Result<StagingSnapshot, SnapshotError> {
        validate_source(source)?;
        let revision = next_revision();
        let path = source_root(&self.inner.data_dir, source)
            .join(STAGING_DIR)
            .join(&revision);
        fs::create_dir_all(path.join("catalog"))?;
        fs::create_dir_all(path.join("manifests"))?;
        Ok(StagingSnapshot {
            inner: self.inner.clone(),
            source: source.to_owned(),
            revision,
            path,
            active: true,
        })
    }

    pub(crate) fn open_current(
        &self,
        source: &str,
        expected_source_fingerprint: &str,
    ) -> Result<Option<SnapshotLease>, SnapshotError> {
        validate_source(source)?;
        let mut leases = self.inner.leases.lock().expect("snapshot lease lock");
        let pointer_path = source_root(&self.inner.data_dir, source).join(CURRENT_FILE);
        let pointer = match fs::read_to_string(pointer_path) {
            Ok(contents) => toml::from_str::<CurrentPointer>(&contents)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        validate_revision(&pointer.revision)?;
        let path = source_root(&self.inner.data_dir, source).join(&pointer.revision);
        let descriptor = read_descriptor(&path)?;
        if descriptor.revision != pointer.revision {
            return Err(SnapshotError::InvalidMetadata(
                "pointer and snapshot revisions differ".to_owned(),
            ));
        }
        if descriptor.source_fingerprint != expected_source_fingerprint {
            return Err(SnapshotError::SourceMismatch);
        }
        validate_snapshot_files(&path)?;
        let key = LeaseKey {
            source: source.to_owned(),
            revision: pointer.revision,
        };
        *leases.entry(key.clone()).or_default() += 1;
        Ok(Some(SnapshotLease {
            inner: self.inner.clone(),
            key,
            path,
            descriptor,
        }))
    }

    pub(crate) fn cleanup_staging(&self) -> Result<u64, SnapshotError> {
        let _leases = self.inner.leases.lock().expect("snapshot lease lock");
        remove_staging_directories(&self.inner.data_dir)
    }

    pub(crate) fn prune(
        &self,
        source: &str,
        now_unix_secs: u64,
        metadata_retention_secs: u64,
    ) -> Result<PruneReport, SnapshotError> {
        validate_source(source)?;
        let leases = self.inner.leases.lock().expect("snapshot lease lock");
        let root = source_root(&self.inner.data_dir, source);
        let pointer = match fs::read_to_string(root.join(CURRENT_FILE)) {
            Ok(contents) => toml::from_str::<CurrentPointer>(&contents)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(PruneReport::default());
            }
            Err(error) => return Err(error.into()),
        };
        validate_revision(&pointer.revision)?;

        let mut snapshots = Vec::new();
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == STAGING_DIR || !is_valid_revision(&name) {
                continue;
            }
            let descriptor = match read_descriptor(&entry.path()) {
                Ok(descriptor) if descriptor.revision == name => descriptor,
                Ok(_) => {
                    return Err(SnapshotError::InvalidMetadata(format!(
                        "revision directory `{name}` contains a mismatched descriptor"
                    )));
                }
                Err(error) => return Err(error),
            };
            snapshots.push((entry.path(), descriptor));
        }
        snapshots.sort_by_key(|(_, descriptor)| descriptor.created_at_unix_secs);

        let previous = snapshots
            .iter()
            .rev()
            .find(|(_, descriptor)| descriptor.revision != pointer.revision)
            .map(|(_, descriptor)| descriptor.revision.clone());
        let cutoff = now_unix_secs.saturating_sub(metadata_retention_secs);
        let mut removable = Vec::new();
        for (path, descriptor) in snapshots {
            if descriptor.revision == pointer.revision
                || previous.as_deref() == Some(descriptor.revision.as_str())
                || descriptor.created_at_unix_secs >= cutoff
            {
                continue;
            }
            let key = LeaseKey {
                source: source.to_owned(),
                revision: descriptor.revision,
            };
            if leases.get(&key).copied().unwrap_or_default() != 0 {
                continue;
            }
            removable.push(path);
        }
        drop(leases);
        let mut report = PruneReport::default();
        for path in removable {
            match fs::remove_dir_all(&path) {
                Ok(()) => report.removed_revisions += 1,
                Err(_) => report.failed_revisions += 1,
            }
        }
        Ok(report)
    }
}

impl StagingSnapshot {
    pub(crate) fn catalog_path(&self) -> PathBuf {
        self.path.join("catalog/index.db")
    }

    pub(crate) fn manifests_path(&self) -> PathBuf {
        self.path.join("manifests")
    }

    pub(crate) fn source_package_path(&self) -> PathBuf {
        self.path.join("source.msix")
    }

    pub(crate) fn publish(
        mut self,
        input: PublishInput,
    ) -> Result<SnapshotDescriptor, SnapshotError> {
        fs::create_dir_all(self.path.join("catalog"))?;
        fs::create_dir_all(self.path.join("manifests"))?;
        let catalog_path = self.catalog_path();
        if !catalog_path.is_file() {
            return Err(SnapshotError::Incomplete(
                "catalog/index.db is missing".to_owned(),
            ));
        }
        match fs::remove_file(self.source_package_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let catalog_sha256 = sha256_file(&catalog_path)?;
        let descriptor = SnapshotDescriptor {
            source_fingerprint: input.source_fingerprint,
            revision: self.revision.clone(),
            created_at_unix_secs: input.created_at_unix_secs,
            catalog_sha256,
            index_schema_version: input.index_schema_version,
            manifest_commit: input.manifest_commit,
        };
        let encoded = toml::to_string(&descriptor)?;
        atomic_write(&self.path.join(DESCRIPTOR_FILE), encoded.as_bytes())?;
        validate_snapshot_files(&self.path)?;

        let leases = self.inner.leases.lock().expect("snapshot lease lock");
        let root = source_root(&self.inner.data_dir, &self.source);
        let destination = root.join(&self.revision);
        if destination.exists() {
            return Err(SnapshotError::Incomplete(format!(
                "revision `{}` already exists",
                self.revision
            )));
        }
        fs::rename(&self.path, &destination)?;
        let pointer = toml::to_string(&CurrentPointer {
            revision: self.revision.clone(),
        })?;
        if let Err(error) = atomic_write(&root.join(CURRENT_FILE), pointer.as_bytes()) {
            let _ = fs::remove_dir_all(&destination);
            return Err(error.into());
        }
        self.active = false;
        drop(leases);
        Ok(descriptor)
    }
}

impl Drop for StagingSnapshot {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

impl SnapshotLease {
    pub(crate) fn descriptor(&self) -> &SnapshotDescriptor {
        &self.descriptor
    }

    pub(crate) fn catalog_path(&self) -> PathBuf {
        self.path.join("catalog/index.db")
    }

    pub(crate) fn manifests_path(&self) -> PathBuf {
        self.path.join("manifests")
    }
}

impl Drop for SnapshotLease {
    fn drop(&mut self) {
        let mut leases = self.inner.leases.lock().expect("snapshot lease lock");
        if let Some(count) = leases.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                leases.remove(&self.key);
            }
        }
    }
}

fn source_root(data_dir: &Path, source: &str) -> PathBuf {
    data_dir
        .join("stores/winget")
        .join(SNAPSHOT_DIR)
        .join(source)
}

fn read_descriptor(path: &Path) -> Result<SnapshotDescriptor, SnapshotError> {
    let contents = match fs::read_to_string(path.join(DESCRIPTOR_FILE)) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(SnapshotError::Incomplete(
                "snapshot.toml is missing".to_owned(),
            ));
        }
        Err(error) => return Err(error.into()),
    };
    Ok(toml::from_str(&contents)?)
}

fn validate_snapshot_files(path: &Path) -> Result<(), SnapshotError> {
    if !path.join(CATALOG_FILE).is_file() {
        return Err(SnapshotError::Incomplete(
            "catalog/index.db is missing".to_owned(),
        ));
    }
    if !path.join("manifests").is_dir() {
        return Err(SnapshotError::Incomplete(
            "manifests directory is missing".to_owned(),
        ));
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, SnapshotError> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn remove_staging_directories(data_dir: &Path) -> Result<u64, SnapshotError> {
    let root = data_dir.join("stores/winget").join(SNAPSHOT_DIR);
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut removed = 0;
    let mut first_error = None;
    for entry in entries {
        let staging = entry?.path().join(STAGING_DIR);
        if !staging.is_dir() {
            continue;
        }
        for child in fs::read_dir(staging)? {
            let child = child?;
            if child.file_type()?.is_dir() {
                match fs::remove_dir_all(child.path()) {
                    Ok(()) => removed += 1,
                    Err(error) => {
                        if first_error.is_none() {
                            first_error = Some(error);
                        }
                    }
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error.into()),
        None => Ok(removed),
    }
}

fn validate_source(source: &str) -> Result<(), SnapshotError> {
    if source.is_empty()
        || source.starts_with('.')
        || source
            .chars()
            .any(|character| !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_')))
    {
        return Err(SnapshotError::InvalidSource(source.to_owned()));
    }
    Ok(())
}

fn validate_revision(revision: &str) -> Result<(), SnapshotError> {
    if !is_valid_revision(revision) {
        return Err(SnapshotError::InvalidMetadata(
            "revision is not a safe path component".to_owned(),
        ));
    }
    Ok(())
}

fn is_valid_revision(revision: &str) -> bool {
    !revision.is_empty()
        && !revision.starts_with('.')
        && revision
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn next_revision() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("snapshot-{nanos:032x}-{sequence:016x}")
}

#[cfg(test)]
mod tests {
    use std::{fs, time::UNIX_EPOCH};

    use tempfile::tempdir;

    use super::{PublishInput, SnapshotError, SnapshotStore};

    fn input(created_at_unix_secs: u64) -> PublishInput {
        PublishInput {
            source_fingerprint: "local|https://winget.example/cache|true".to_owned(),
            created_at_unix_secs,
            index_schema_version: "test-schema".to_owned(),
            manifest_commit: "0123456789abcdef".to_owned(),
        }
    }

    fn publish(store: &SnapshotStore, created_at_unix_secs: u64) -> super::SnapshotDescriptor {
        let staging = store.begin_staging("local").expect("staging snapshot");
        fs::write(staging.catalog_path(), b"catalog bytes").expect("catalog");
        fs::write(staging.manifests_path().join("manifest.yaml"), b"manifest").expect("manifest");
        staging
            .publish(input(created_at_unix_secs))
            .expect("published snapshot")
    }

    #[test]
    fn pointer_is_visible_only_after_a_complete_snapshot_is_published() {
        let directory = tempdir().expect("data directory");
        let store = SnapshotStore::new(directory.path());

        let first = store.begin_staging("local").expect("staging snapshot");
        assert!(store.cleanup_staging().expect("staging cleanup") >= 1);
        assert!(
            store
                .open_current("local", "local|https://winget.example/cache|true")
                .expect("empty store")
                .is_none()
        );
        drop(first);

        let descriptor = publish(&store, 100);
        let lease = store
            .open_current("local", "local|https://winget.example/cache|true")
            .expect("open snapshot")
            .expect("published snapshot");
        assert_eq!(lease.descriptor(), &descriptor);
        assert!(lease.catalog_path().is_file());
        assert!(lease.manifests_path().join("manifest.yaml").is_file());
    }

    #[test]
    fn an_incomplete_candidate_does_not_replace_the_current_snapshot() {
        let directory = tempdir().expect("data directory");
        let store = SnapshotStore::new(directory.path());
        let first = publish(&store, 100);

        let staging = store.begin_staging("local").expect("staging snapshot");
        let error = staging.publish(input(200)).expect_err("catalog is missing");
        assert!(matches!(error, SnapshotError::Incomplete(_)));

        let lease = store
            .open_current("local", "local|https://winget.example/cache|true")
            .expect("open snapshot")
            .expect("old snapshot remains current");
        assert_eq!(lease.descriptor().revision, first.revision);
    }

    #[test]
    fn source_fingerprint_mismatch_is_unready() {
        let directory = tempdir().expect("data directory");
        let store = SnapshotStore::new(directory.path());
        publish(&store, 100);

        let error = store
            .open_current("local", "local|https://other.example/cache|true")
            .expect_err("source mismatch");
        assert!(matches!(error, SnapshotError::SourceMismatch));
    }

    #[test]
    fn retention_keeps_current_previous_and_leased_snapshots() {
        let directory = tempdir().expect("data directory");
        let store = SnapshotStore::new(directory.path());
        let old = publish(&store, 100);
        let leased = store
            .open_current("local", "local|https://winget.example/cache|true")
            .expect("open old current")
            .expect("old snapshot");
        let previous = publish(&store, 200);
        let current = publish(&store, 300);
        let report = store.prune("local", 1_000, 500).expect("prune snapshots");

        assert_eq!(report.removed_revisions, 0);
        assert!(
            directory
                .path()
                .join(format!("stores/winget/snapshots/local/{}", old.revision))
                .is_dir()
        );
        drop(leased);
        let report = store.prune("local", 1_000, 500).expect("prune snapshots");
        assert_eq!(report.removed_revisions, 1);
        assert!(
            !directory
                .path()
                .join(format!("stores/winget/snapshots/local/{}", old.revision))
                .exists()
        );
        assert!(
            directory
                .path()
                .join(format!(
                    "stores/winget/snapshots/local/{}",
                    previous.revision
                ))
                .is_dir()
        );
        assert!(
            directory
                .path()
                .join(format!(
                    "stores/winget/snapshots/local/{}",
                    current.revision
                ))
                .is_dir()
        );
    }

    #[test]
    fn startup_cleanup_removes_abandoned_staging_directories() {
        let directory = tempdir().expect("data directory");
        let store = SnapshotStore::new(directory.path());
        let staged = store.begin_staging("local").expect("staging snapshot");
        let path = staged.catalog_path();
        std::mem::forget(staged);

        assert_eq!(store.cleanup_staging().expect("cleanup"), 1);
        assert!(!path.exists());
        assert!(SystemTimeNow::now_unix_secs() > 0);
    }

    struct SystemTimeNow;

    impl SystemTimeNow {
        fn now_unix_secs() -> u64 {
            UNIX_EPOCH.elapsed().unwrap_or_default().as_secs()
        }
    }
}
