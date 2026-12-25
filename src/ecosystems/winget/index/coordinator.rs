use std::{path::PathBuf, sync::Arc, time::Duration};

use tokio::{
    sync::{Semaphore, watch},
    task::JoinHandle,
};

use crate::{
    SourceConfig, SourcePool,
    audit::{AuditDetails, AuditSink},
    logging,
};

use super::{
    repository::GitNetworkConfig,
    snapshot::SnapshotStore,
    sync::{
        IndexSyncError, OFFICIAL_WINGET_MANIFEST_REPOSITORY, SyncEnvironment, synchronize_source,
    },
};

const INITIAL_RETRY_SECS: u64 = 60;

#[derive(Clone)]
pub(crate) struct WingetIndexCoordinator {
    store: SnapshotStore,
    pool: Arc<SourcePool>,
    sources: Vec<SourceConfig>,
    data_dir: PathBuf,
    refresh_interval: Duration,
    git_timeout: Duration,
    network: GitNetworkConfig,
}

impl WingetIndexCoordinator {
    pub(crate) fn new(
        store: SnapshotStore,
        pool: Arc<SourcePool>,
        sources: Vec<SourceConfig>,
        data_dir: PathBuf,
        refresh_interval: Duration,
        git_timeout: Duration,
        network: GitNetworkConfig,
    ) -> Self {
        Self {
            store,
            pool,
            sources,
            data_dir,
            refresh_interval,
            git_timeout,
            network,
        }
    }

    pub(crate) fn cleanup_staging(&self) -> Result<u64, String> {
        self.store
            .cleanup_staging()
            .map_err(|error| error.to_string())
    }

    pub(crate) fn prune(
        &self,
        now_unix_secs: u64,
        metadata_retention_secs: u64,
    ) -> Result<(u64, u64), String> {
        let mut removed = 0_u64;
        let mut failed = 0_u64;
        for source in &self.sources {
            let report = self
                .store
                .prune(&source.name, now_unix_secs, metadata_retention_secs)
                .map_err(|error| error.to_string())?;
            removed = removed.saturating_add(report.removed_revisions);
            failed = failed.saturating_add(report.failed_revisions);
        }
        Ok((removed, failed))
    }

    pub(crate) fn spawn(self, shutdown: watch::Receiver<bool>) -> Vec<JoinHandle<()>> {
        let semaphore = Arc::new(Semaphore::new(1));
        let mut handles = Vec::with_capacity(self.sources.len());
        let environment = SyncEnvironment {
            data_dir: self.data_dir.clone(),
            manifest_repository: OFFICIAL_WINGET_MANIFEST_REPOSITORY.to_owned(),
            network: self.network,
            git_timeout: self.git_timeout,
        };
        for source in self.sources {
            let store = self.store.clone();
            let pool = self.pool.clone();
            let refresh_interval = self.refresh_interval;
            let environment = environment.clone();
            let semaphore = semaphore.clone();
            let mut shutdown = shutdown.clone();
            handles.push(tokio::spawn(async move {
                run_source(
                    store,
                    pool,
                    source,
                    environment,
                    refresh_interval,
                    semaphore,
                    &mut shutdown,
                )
                .await;
            }));
        }
        handles
    }
}

async fn run_source(
    store: SnapshotStore,
    pool: Arc<SourcePool>,
    source: SourceConfig,
    environment: SyncEnvironment,
    refresh_interval: Duration,
    semaphore: Arc<Semaphore>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let audit = AuditSink::new(environment.data_dir.clone());
    let mut failures = 0_u32;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let permit = match wait_for_permit(semaphore.clone(), shutdown).await {
            Some(permit) => permit,
            None => break,
        };
        let result =
            synchronize_source(&store, &pool, &source, &environment, shutdown.clone()).await;
        drop(permit);
        let delay = match result {
            Ok(descriptor) => {
                failures = 0;
                record_sync(&audit, &source.name, "winget_index_sync", "published", None);
                logging::info(format!(
                    "published Winget index snapshot `{}` for source `{}` with manifest commit {}",
                    descriptor.revision, source.name, descriptor.manifest_commit
                ));
                refresh_interval
            }
            Err(IndexSyncError::Cancelled) => break,
            Err(error) => {
                failures = failures.saturating_add(1);
                record_sync(
                    &audit,
                    &source.name,
                    "winget_index_sync_failed",
                    "failed",
                    Some("sync_failed"),
                );
                logging::error(format!(
                    "Winget index synchronization for `{}` failed: {error}",
                    source.name
                ));
                retry_delay(refresh_interval, failures)
            }
        };
        if wait_or_shutdown(delay, shutdown).await {
            break;
        }
    }
}

fn retry_delay(refresh_interval: Duration, failures: u32) -> Duration {
    let exponent = failures.saturating_sub(1).min(32);
    let seconds = INITIAL_RETRY_SECS
        .saturating_mul(1_u64 << exponent)
        .min(refresh_interval.as_secs().max(1));
    Duration::from_secs(seconds)
}

async fn wait_for_permit(
    semaphore: Arc<Semaphore>,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    tokio::select! {
        permit = semaphore.acquire_owned() => permit.ok(),
        _ = wait_until_shutdown(shutdown) => None,
    }
}

async fn wait_or_shutdown(duration: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = wait_until_shutdown(shutdown) => true,
    }
}

async fn wait_until_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

fn record_sync(
    audit: &AuditSink,
    source_name: &str,
    event: &str,
    cache_status: &str,
    failure_category: Option<&str>,
) {
    if let Err(error) = audit.record_detailed(
        event,
        &format!("{source_name}/current"),
        if failure_category.is_some() {
            "failed"
        } else {
            "success"
        },
        AuditDetails {
            ecosystem: Some("winget"),
            entry_name: Some(source_name),
            object_key: Some("catalog_snapshot"),
            selected_proxy: Some(source_name),
            object_type: Some("catalog_snapshot"),
            cache_status: Some(cache_status),
            failure_category,
            count: None,
        },
    ) {
        logging::error(format!("Winget index audit write failed: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use tempfile::tempdir;
    use tokio::sync::watch;
    use url::Url;

    use super::{
        GitNetworkConfig, SnapshotStore, SourceConfig, SourcePool, WingetIndexCoordinator,
        retry_delay,
    };
    use crate::{SourceGraph, SourceType};

    #[test]
    fn retry_delay_grows_then_caps_at_the_refresh_interval() {
        let refresh = Duration::from_secs(86_400);
        assert_eq!(retry_delay(refresh, 1), Duration::from_secs(60));
        assert_eq!(retry_delay(refresh, 2), Duration::from_secs(120));
        assert_eq!(retry_delay(refresh, 20), refresh);
        assert_eq!(
            retry_delay(Duration::from_secs(5), 1),
            Duration::from_secs(5)
        );
    }

    #[tokio::test]
    async fn shutdown_prevents_an_idle_coordinator_from_starting_network_work() {
        let directory = tempdir().expect("data directory");
        let source = SourceConfig {
            name: "local".to_owned(),
            source_type: SourceType::Index,
            base_url: Some(
                Url::parse("https://cdn.winget.microsoft.com/cache").expect("source URL"),
            ),
            require_https: true,
            members: Vec::new(),
        };
        let pool = Arc::new(
            SourcePool::new(
                "winget",
                SourceGraph::new(vec![source.clone()]).expect("source graph"),
            )
            .expect("source pool"),
        );
        let coordinator = WingetIndexCoordinator::new(
            SnapshotStore::new(directory.path()),
            pool,
            vec![source],
            directory.path().to_path_buf(),
            Duration::from_secs(60),
            Duration::from_secs(60),
            GitNetworkConfig::default(),
        );
        let (sender, receiver) = watch::channel(false);
        sender.send(true).expect("shutdown");
        let handles = coordinator.spawn(receiver);

        for handle in handles {
            handle.await.expect("coordinator task");
        }
    }
}
