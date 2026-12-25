use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use thiserror::Error;
use tokio::sync::watch;
use url::Url;

use crate::{SourceConfig, upstream::SourcePool};

use super::{
    archive::{ArchiveError, extract_source_package},
    catalog::{Catalog, CatalogError},
    repository::{
        GitNetworkConfig, ManifestRepositoryError, synchronize_manifest_tree,
        synchronize_manifest_tree_unchecked,
    },
    snapshot::{PublishInput, SnapshotDescriptor, SnapshotError, SnapshotStore},
};

pub(crate) const OFFICIAL_WINGET_MANIFEST_REPOSITORY: &str =
    "https://github.com/microsoft/winget-pkgs.git";
const MAX_SOURCE_PACKAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub(crate) struct SyncEnvironment {
    pub(crate) data_dir: PathBuf,
    pub(crate) manifest_repository: String,
    pub(crate) network: GitNetworkConfig,
    pub(crate) git_timeout: Duration,
}

#[derive(Debug, Error)]
pub(crate) enum IndexSyncError {
    #[error(transparent)]
    Source(#[from] crate::upstream::SourcePoolError),
    #[error(transparent)]
    Archive(#[from] ArchiveError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Repository(#[from] ManifestRepositoryError),
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Winget catalog and manifest snapshot are incompatible: {0}")]
    Incompatible(String),
    #[error("Winget index synchronization was cancelled")]
    Cancelled,
    #[error("Winget index synchronization task failed: {0}")]
    Task(String),
}

pub(crate) async fn synchronize_source(
    store: &SnapshotStore,
    pool: &SourcePool,
    source: &SourceConfig,
    environment: &SyncEnvironment,
    mut shutdown: watch::Receiver<bool>,
) -> Result<SnapshotDescriptor, IndexSyncError> {
    if *shutdown.borrow() {
        return Err(IndexSyncError::Cancelled);
    }
    let response = tokio::select! {
        _ = wait_for_shutdown(&mut shutdown) => {
            return Err(IndexSyncError::Cancelled);
        }
        response = pool.fetch_index_path_limited(
            &source.name,
            "source.msix",
            crate::upstream::FetchOperation::Metadata,
            MAX_SOURCE_PACKAGE_BYTES,
        ) => response?,
    };
    assemble_snapshot(store, source, response.body, environment, shutdown).await
}

pub(super) async fn assemble_snapshot(
    store: &SnapshotStore,
    source: &SourceConfig,
    source_package: Vec<u8>,
    environment: &SyncEnvironment,
    shutdown: watch::Receiver<bool>,
) -> Result<SnapshotDescriptor, IndexSyncError> {
    if *shutdown.borrow() {
        return Err(IndexSyncError::Cancelled);
    }
    let staging = store.begin_staging(&source.name)?;
    let package_path = staging.source_package_path();
    let write_path = package_path.clone();
    tokio::task::spawn_blocking(move || fs::write(&write_path, source_package))
        .await
        .map_err(|error| IndexSyncError::Task(error.to_string()))??;
    let catalog_path = staging.catalog_path();
    let schema =
        tokio::task::spawn_blocking(move || extract_source_package(&package_path, &catalog_path))
            .await
            .map_err(|error| IndexSyncError::Task(error.to_string()))??;
    let commit = if cfg!(test) && !environment.manifest_repository.contains("://") {
        synchronize_manifest_tree_unchecked(
            &source.name,
            &environment.manifest_repository,
            &environment.data_dir,
            &staging.manifests_path(),
            &environment.network,
            environment.git_timeout,
            shutdown.clone(),
        )
        .await?
    } else {
        let repository = Url::parse(&environment.manifest_repository)
            .map_err(|_| ManifestRepositoryError::InvalidRepositoryUrl)?;
        synchronize_manifest_tree(
            &source.name,
            &repository,
            &environment.data_dir,
            &staging.manifests_path(),
            &environment.network,
            environment.git_timeout,
            shutdown.clone(),
        )
        .await?
    };
    if *shutdown.borrow() {
        return Err(IndexSyncError::Cancelled);
    }

    let catalog_path = staging.catalog_path();
    let manifests_path = staging.manifests_path();
    let source_fingerprint = source.fingerprint();
    let created_at_unix_secs = unix_now();
    let staged = tokio::task::spawn_blocking(move || {
        validate_catalog_against_manifests(&catalog_path, &manifests_path)?;
        Ok::<_, IndexSyncError>(PublishInput {
            source_fingerprint,
            created_at_unix_secs,
            index_schema_version: schema.version(),
            manifest_commit: commit,
        })
    })
    .await
    .map_err(|error| IndexSyncError::Task(error.to_string()))??;
    if *shutdown.borrow() {
        return Err(IndexSyncError::Cancelled);
    }

    tokio::task::spawn_blocking(move || staging.publish(staged))
        .await
        .map_err(|error| IndexSyncError::Task(error.to_string()))?
        .map_err(Into::into)
}

fn validate_catalog_against_manifests(
    catalog_path: &Path,
    manifests_root: &Path,
) -> Result<(), IndexSyncError> {
    let catalog = Catalog::open(catalog_path)?;
    for location in catalog.all_manifest_locations()? {
        let directory = manifests_root.join(&location.relative_directory);
        let version_manifest = directory.join(format!("{}.yaml", location.package_identifier));
        if !version_manifest.is_file() {
            return Err(IndexSyncError::Incompatible(format!(
                "version manifest `{}` is missing",
                version_manifest.display()
            )));
        }
        let installer_manifest =
            directory.join(format!("{}.installer.yaml", location.package_identifier));
        if !installer_manifest.is_file() {
            return Err(IndexSyncError::Incompatible(format!(
                "installer manifest `{}` is missing",
                installer_manifest.display()
            )));
        }
        let locale_prefix = format!("{}.locale.", location.package_identifier);
        let has_locale = fs::read_dir(&directory)?.any(|entry| {
            entry.is_ok_and(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with(&locale_prefix) && name.ends_with(".yaml")
            })
        });
        if !has_locale {
            return Err(IndexSyncError::Incompatible(format!(
                "locale manifest for `{}` is missing",
                directory.display()
            )));
        }
    }
    Ok(())
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File},
        io::Write,
        process::Command,
        time::Duration,
    };

    use tempfile::tempdir;
    use tokio::sync::watch;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    use super::{IndexSyncError, SyncEnvironment, assemble_snapshot};
    use crate::{
        SourceConfig, SourceType,
        ecosystems::winget::index::{
            GitNetworkConfig, catalog::create_test_catalog, snapshot::SnapshotStore,
        },
    };

    #[tokio::test]
    async fn publishes_only_a_complete_catalog_and_manifest_snapshot() {
        let root = tempdir().expect("test directory");
        let repository = root.path().join("manifest-source");
        let package_bytes = source_package(&root.path().join("fixture"));
        write_manifest_repository(&repository);
        let data_dir = root.path().join("data");
        let store = SnapshotStore::new(&data_dir);
        let source = source();
        let (_sender, receiver) = watch::channel(false);
        let environment = environment(&data_dir, repository.to_string_lossy().as_ref());

        let descriptor = assemble_snapshot(
            &store,
            &source,
            package_bytes.clone(),
            &environment,
            receiver,
        )
        .await
        .expect("complete snapshot");

        assert_eq!(descriptor.index_schema_version, "1.7");
        assert_eq!(descriptor.manifest_commit.len(), 40);
        let lease = store
            .open_current("local", &source.fingerprint())
            .expect("open snapshot")
            .expect("current snapshot");
        assert_eq!(lease.descriptor(), &descriptor);
        assert!(lease.catalog_path().is_file());
        assert!(
            lease
                .manifests_path()
                .join("V/Vendor/Tool/9.0/Vendor.Tool.yaml")
                .is_file()
        );
        assert!(
            !lease
                .catalog_path()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join("source.msix")
                .exists()
        );
    }

    #[tokio::test]
    async fn a_manifest_skew_failure_leaves_the_previous_snapshot_current() {
        let root = tempdir().expect("test directory");
        let repository = root.path().join("manifest-source");
        let package_bytes = source_package(&root.path().join("fixture"));
        write_manifest_repository(&repository);
        let data_dir = root.path().join("data");
        let store = SnapshotStore::new(&data_dir);
        let source = source();
        let (sender, receiver) = watch::channel(false);
        let environment = environment(&data_dir, repository.to_string_lossy().as_ref());
        let first = assemble_snapshot(
            &store,
            &source,
            package_bytes.clone(),
            &environment,
            receiver,
        )
        .await
        .expect("initial snapshot");

        fs::remove_file(repository.join("manifests/V/Vendor/Tool/9.0/Vendor.Tool.installer.yaml"))
            .expect("remove manifest");
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-m", "manifest skew"]);
        let error = assemble_snapshot(
            &store,
            &source,
            package_bytes,
            &environment,
            sender.subscribe(),
        )
        .await
        .expect_err("incompatible snapshot");
        assert!(matches!(error, IndexSyncError::Incompatible(_)));
        let lease = store
            .open_current("local", &source.fingerprint())
            .expect("open snapshot")
            .expect("old snapshot");
        assert_eq!(lease.descriptor().revision, first.revision);
    }

    fn source() -> SourceConfig {
        SourceConfig {
            name: "local".to_owned(),
            source_type: SourceType::Index,
            base_url: Some(
                url::Url::parse("https://cdn.winget.microsoft.com/cache").expect("source URL"),
            ),
            require_https: true,
            members: Vec::new(),
        }
    }

    fn environment(data_dir: &std::path::Path, repository: &str) -> SyncEnvironment {
        SyncEnvironment {
            data_dir: data_dir.to_path_buf(),
            manifest_repository: repository.to_owned(),
            network: GitNetworkConfig::default(),
            git_timeout: Duration::from_secs(30),
        }
    }

    fn source_package(directory: &std::path::Path) -> Vec<u8> {
        fs::create_dir_all(directory).expect("fixture directory");
        let database = directory.join("index.db");
        create_test_catalog(&database);
        let package_path = directory.join("source.msix");
        let file = File::create(&package_path).expect("package");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .start_file("Public/index.db", options)
            .expect("zip entry");
        writer
            .write_all(&fs::read(&database).expect("database bytes"))
            .expect("zip contents");
        writer.finish().expect("zip finish");
        fs::read(package_path).expect("package bytes")
    }

    fn write_manifest_repository(repository: &std::path::Path) {
        for version in ["9.0", "10.0"] {
            let directory = repository.join(format!("manifests/V/Vendor/Tool/{version}"));
            fs::create_dir_all(&directory).expect("manifest directory");
            fs::write(
                directory.join("Vendor.Tool.yaml"),
                format!(
                    "PackageIdentifier: Vendor.Tool\nPackageVersion: {version}\nDefaultLocale: en-US\nManifestType: version\nManifestVersion: 1.10.0\n"
                ),
            )
            .expect("version manifest");
            fs::write(
                directory.join("Vendor.Tool.installer.yaml"),
                format!(
                    "PackageIdentifier: Vendor.Tool\nPackageVersion: {version}\nInstallerType: exe\nInstallers:\n- Architecture: x64\n  InstallerUrl: https://downloads.example.com/tool.exe\n  InstallerSha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nManifestType: installer\nManifestVersion: 1.10.0\n"
                ),
            )
            .expect("installer manifest");
            fs::write(
                directory.join("Vendor.Tool.locale.en-US.yaml"),
                format!(
                    "PackageIdentifier: Vendor.Tool\nPackageVersion: {version}\nPackageLocale: en-US\nPublisher: Vendor\nPackageName: Tool\nShortDescription: Tool application\nManifestType: defaultLocale\nManifestVersion: 1.10.0\n"
                ),
            )
            .expect("locale manifest");
        }
        git(repository, &["init"]);
        git(repository, &["config", "user.name", "Stacktory Test"]);
        git(
            repository,
            &["config", "user.email", "stacktory@example.invalid"],
        );
        git(repository, &["add", "."]);
        git(repository, &["commit", "-m", "initial manifests"]);
    }

    fn git(repository: &std::path::Path, arguments: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(repository)
            .args(arguments)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
