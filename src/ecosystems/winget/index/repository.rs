use std::{ffi::OsString, fs::File, io, path::Path, process::Stdio, time::Duration};

use thiserror::Error;
use tokio::{process::Command, sync::watch, time::timeout};
use url::Url;

const MAX_MANIFEST_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct GitNetworkConfig {
    pub(crate) proxy_url: Option<Url>,
    pub(crate) no_proxy: Option<String>,
}

#[derive(Debug, Error)]
pub(crate) enum ManifestRepositoryError {
    #[error("Winget manifest repository URL must use HTTPS without credentials")]
    InvalidRepositoryUrl,
    #[error("Winget manifest Git command failed: {0}")]
    Git(String),
    #[error("Winget manifest synchronization timed out")]
    TimedOut,
    #[error("Winget manifest synchronization was cancelled")]
    Cancelled,
    #[error("Winget manifest archive is unsafe: {0}")]
    UnsafeArchive(String),
    #[error("Winget manifest storage failed: {0}")]
    Io(#[from] io::Error),
}

pub(crate) async fn synchronize_manifest_tree(
    source: &str,
    repository_url: &Url,
    data_dir: &Path,
    destination: &Path,
    network: &GitNetworkConfig,
    command_timeout: Duration,
    shutdown: watch::Receiver<bool>,
) -> Result<String, ManifestRepositoryError> {
    if repository_url.scheme() != "https"
        || repository_url.host_str().is_none()
        || !repository_url.username().is_empty()
        || repository_url.password().is_some()
        || repository_url.fragment().is_some()
    {
        return Err(ManifestRepositoryError::InvalidRepositoryUrl);
    }
    synchronize_manifest_tree_unchecked(
        source,
        repository_url.as_str(),
        data_dir,
        destination,
        network,
        command_timeout,
        shutdown,
    )
    .await
}

pub(super) async fn synchronize_manifest_tree_unchecked(
    source: &str,
    repository_url: &str,
    data_dir: &Path,
    destination: &Path,
    network: &GitNetworkConfig,
    command_timeout: Duration,
    shutdown: watch::Receiver<bool>,
) -> Result<String, ManifestRepositoryError> {
    if *shutdown.borrow() {
        return Err(ManifestRepositoryError::Cancelled);
    }
    let repository = data_dir
        .join("stores/winget/sync")
        .join(source)
        .join("repository.git");
    if let Some(parent) = repository.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    if repository.exists() && has_stale_git_state(&repository) {
        tokio::fs::remove_dir_all(&repository).await?;
    }

    let repository_valid = repository.is_dir()
        && run_git(
            &[
                "--git-dir",
                repository.to_string_lossy().as_ref(),
                "rev-parse",
                "--git-dir",
            ],
            network,
            command_timeout,
            shutdown.clone(),
        )
        .await
        .is_ok();
    if !repository_valid {
        if repository.exists() {
            tokio::fs::remove_dir_all(&repository).await?;
        }
        let repository_arg = repository.to_string_lossy().into_owned();
        run_git(
            &["init", "--bare", &repository_arg],
            network,
            command_timeout,
            shutdown.clone(),
        )
        .await?;
        let initialize = run_git(
            &[
                "-C",
                &repository_arg,
                "remote",
                "add",
                "origin",
                repository_url,
            ],
            network,
            command_timeout,
            shutdown.clone(),
        )
        .await;
        if let Err(error) = initialize {
            let _ = tokio::fs::remove_dir_all(&repository).await;
            return Err(error);
        }
    }

    let repository_arg = repository.to_string_lossy().into_owned();
    run_git(
        &[
            "-C",
            &repository_arg,
            "-c",
            "core.logAllRefUpdates=false",
            "fetch",
            "--depth=1",
            "--force",
            "origin",
            "+HEAD:refs/heads/current",
        ],
        network,
        command_timeout,
        shutdown.clone(),
    )
    .await?;
    let _ = run_git(
        &[
            "-C",
            &repository_arg,
            "-c",
            "core.logAllRefUpdates=false",
            "-c",
            "gc.autoPackLimit=4",
            "-c",
            "gc.pruneExpire=now",
            "gc",
            "--auto",
        ],
        network,
        command_timeout,
        shutdown.clone(),
    )
    .await;
    let commit = String::from_utf8(
        run_git(
            &["-C", &repository_arg, "rev-parse", "refs/heads/current"],
            network,
            command_timeout,
            shutdown.clone(),
        )
        .await?,
    )
    .map_err(|_| ManifestRepositoryError::Git("commit is not UTF-8".to_owned()))?;
    let commit = commit.trim().to_owned();
    if commit.len() < 40
        || !commit
            .chars()
            .all(|character| character.is_ascii_hexdigit())
    {
        return Err(ManifestRepositoryError::Git(
            "resolved commit is not a hexadecimal object id".to_owned(),
        ));
    }

    let archive_path = destination
        .parent()
        .ok_or_else(|| {
            ManifestRepositoryError::UnsafeArchive("destination has no parent".to_owned())
        })?
        .join("manifests.tar");
    let mut output_arg = OsString::from("--output=");
    output_arg.push(&archive_path);
    run_git_os(
        &[
            OsString::from("-C"),
            OsString::from(&repository_arg),
            OsString::from("archive"),
            OsString::from("--format=tar"),
            output_arg,
            OsString::from(&commit),
            OsString::from("--"),
            OsString::from("manifests"),
        ],
        network,
        command_timeout,
        shutdown,
    )
    .await?;

    let extraction = extract_manifest_archive(&archive_path, destination.parent().unwrap());
    let _ = tokio::fs::remove_file(&archive_path).await;
    extraction?;
    Ok(commit)
}

async fn run_git(
    arguments: &[&str],
    network: &GitNetworkConfig,
    command_timeout: Duration,
    shutdown: watch::Receiver<bool>,
) -> Result<Vec<u8>, ManifestRepositoryError> {
    let arguments = arguments
        .iter()
        .map(|argument| OsString::from(*argument))
        .collect::<Vec<_>>();
    run_git_os(&arguments, network, command_timeout, shutdown).await
}

async fn run_git_os(
    arguments: &[OsString],
    network: &GitNetworkConfig,
    command_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Vec<u8>, ManifestRepositoryError> {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "Never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    if let Some(proxy_url) = &network.proxy_url {
        command.env("HTTP_PROXY", proxy_url.as_str());
        command.env("HTTPS_PROXY", proxy_url.as_str());
    }
    if let Some(no_proxy) = &network.no_proxy {
        command.env("NO_PROXY", no_proxy);
    }
    let child = command
        .spawn()
        .map_err(|error| ManifestRepositoryError::Git(error.to_string()))?;
    let process_id = child.id().ok_or_else(|| {
        ManifestRepositoryError::Git("Git child process has no process id".to_owned())
    })?;
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    let output = tokio::select! {
        _ = wait_for_shutdown(&mut shutdown) => {
            terminate_process_tree(process_id).await;
            let _ = wait.await;
            return Err(ManifestRepositoryError::Cancelled);
        }
        result = timeout(command_timeout, &mut wait) => match result {
            Ok(output) => output,
            Err(_) => {
                terminate_process_tree(process_id).await;
                let _ = wait.await;
                return Err(ManifestRepositoryError::TimedOut);
            }
        }
    }
    .map_err(|error| ManifestRepositoryError::Git(error.to_string()))?;
    if !output.status.success() {
        return Err(ManifestRepositoryError::Git(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(output.stdout)
}

fn has_stale_git_state(repository: &Path) -> bool {
    fn scan(directory: &Path) -> io::Result<bool> {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".lock") || name.ends_with(".keep") || name.starts_with("tmp_pack_") {
                return Ok(true);
            }
            if entry.file_type()?.is_dir() && scan(&entry.path())? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    scan(repository).unwrap_or(true)
}

async fn terminate_process_tree(process_id: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &process_id.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(unix)]
    {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(process_id as i32),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = process_id;
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

fn extract_manifest_archive(
    archive_path: &Path,
    destination: &Path,
) -> Result<(), ManifestRepositoryError> {
    let file = File::open(archive_path)?;
    let mut archive = tar::Archive::new(file);
    let mut total = 0_u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        if entry_type.is_gnu_longname()
            || entry_type.is_gnu_longlink()
            || entry_type.is_pax_global_extensions()
            || entry_type.is_pax_local_extensions()
        {
            continue;
        }
        if !(entry_type.is_file() || entry_type.is_dir()) {
            return Err(ManifestRepositoryError::UnsafeArchive(
                "archive contains a non-file entry".to_owned(),
            ));
        }
        let path = entry.path()?.into_owned();
        let mut components = path.components();
        if !matches!(
            components.next(),
            Some(std::path::Component::Normal(component)) if component == "manifests"
        ) {
            return Err(ManifestRepositoryError::UnsafeArchive(format!(
                "entry `{}` is outside manifests",
                path.display()
            )));
        }
        if components.any(|component| !matches!(component, std::path::Component::Normal(_))) {
            return Err(ManifestRepositoryError::UnsafeArchive(format!(
                "entry `{}` contains an unsafe component",
                path.display()
            )));
        }
        total = total.saturating_add(entry.size());
        if total > MAX_MANIFEST_ARCHIVE_BYTES {
            return Err(ManifestRepositoryError::UnsafeArchive(
                "archive exceeds the extraction size limit".to_owned(),
            ));
        }
        if !entry.unpack_in(destination)? {
            return Err(ManifestRepositoryError::UnsafeArchive(format!(
                "entry `{}` escapes the snapshot",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command, time::Duration};

    use tempfile::tempdir;
    use tokio::sync::watch;

    use super::{GitNetworkConfig, synchronize_manifest_tree_unchecked};

    #[tokio::test]
    async fn exports_only_the_manifest_tree_from_the_pinned_commit() {
        let root = tempdir().expect("test directory");
        let repository = committed_source_repository(root.path());

        let data_dir = root.path().join("data");
        let destination = data_dir.join("snapshot/manifests");
        fs::create_dir_all(&destination).expect("destination");
        let (_sender, receiver) = watch::channel(false);
        let commit = synchronize_manifest_tree_unchecked(
            "local",
            repository.to_string_lossy().as_ref(),
            &data_dir,
            &destination,
            &GitNetworkConfig::default(),
            Duration::from_secs(30),
            receiver,
        )
        .await
        .expect("export");

        assert_eq!(commit.len(), 40);
        assert!(destination.join("a/b/1.0.0/package.yaml").is_file());
        assert!(!destination.join("README.md").exists());
        let bare = data_dir.join("stores/winget/sync/local/repository.git");
        let output = Command::new("git")
            .arg("-C")
            .arg(&bare)
            .args(["rev-parse", "refs/heads/current"])
            .output()
            .expect("read current ref");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), commit);
    }

    #[tokio::test]
    async fn rebuilds_a_repository_that_has_a_stale_lock() {
        let root = tempdir().expect("test directory");
        let repository = committed_source_repository(root.path());
        let data_dir = root.path().join("data");
        let destination = data_dir.join("snapshot/manifests");
        fs::create_dir_all(&destination).expect("destination");
        let (_sender, receiver) = watch::channel(false);
        synchronize_manifest_tree_unchecked(
            "local",
            repository.to_string_lossy().as_ref(),
            &data_dir,
            &destination,
            &GitNetworkConfig::default(),
            Duration::from_secs(30),
            receiver,
        )
        .await
        .expect("first export");

        let bare = data_dir.join("stores/winget/sync/local/repository.git");
        fs::write(bare.join("shallow.lock"), b"stale").expect("stale lock");
        let destination = data_dir.join("snapshot2/manifests");
        fs::create_dir_all(&destination).expect("destination");
        let (_sender, receiver) = watch::channel(false);
        synchronize_manifest_tree_unchecked(
            "local",
            repository.to_string_lossy().as_ref(),
            &data_dir,
            &destination,
            &GitNetworkConfig::default(),
            Duration::from_secs(30),
            receiver,
        )
        .await
        .expect("export after a stale lock");

        assert!(!bare.join("shallow.lock").exists());
        assert!(destination.join("a/b/1.0.0/package.yaml").is_file());
    }

    #[tokio::test]
    async fn a_pre_cancelled_sync_does_not_export_or_publish_content() {
        let root = tempdir().expect("test directory");
        let destination = root.path().join("snapshot/manifests");
        fs::create_dir_all(&destination).expect("destination");
        let (sender, receiver) = watch::channel(false);
        sender.send(true).expect("cancel");

        let error = synchronize_manifest_tree_unchecked(
            "local",
            "https://example.invalid/winget-pkgs.git",
            &root.path().join("data"),
            &destination,
            &GitNetworkConfig::default(),
            Duration::from_secs(1),
            receiver,
        )
        .await
        .expect_err("cancelled");

        assert!(matches!(error, super::ManifestRepositoryError::Cancelled));
        assert!(!destination.join("a/b/1.0.0/package.yaml").exists());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn termination_kills_descendant_processes() {
        let root = tempdir().expect("test directory");
        let pid_file = root.path().join("child.pid");
        let script = format!(
            "$p = Start-Process -FilePath 'ping' -ArgumentList '-n','120','127.0.0.1' \
             -PassThru -WindowStyle Hidden; Set-Content -LiteralPath '{}' -Value $p.Id; \
             Wait-Process -Id $p.Id",
            pid_file.display().to_string().replace('\'', "''")
        );
        let mut parent = tokio::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn powershell");
        let parent_id = parent.id().expect("parent process id");
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let grandchild = loop {
            if let Ok(contents) = fs::read_to_string(&pid_file)
                && let Ok(pid) = contents.trim().parse::<u32>()
            {
                break pid;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child process did not start"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        super::terminate_process_tree(parent_id).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), parent.wait()).await;
        assert!(!process_is_alive(grandchild).await);
    }

    #[cfg(windows)]
    async fn process_is_alive(process_id: u32) -> bool {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {process_id}"), "/FO", "CSV", "/NH"])
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{process_id}\""))
    }

    fn run(command: &mut Command) {
        let output = command.output().expect("run git");
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn committed_source_repository(root: &std::path::Path) -> std::path::PathBuf {
        let repository = root.join("source");
        fs::create_dir_all(repository.join("manifests/a/b/1.0.0")).expect("manifest directory");
        fs::write(repository.join("README.md"), "not exported").expect("readme");
        fs::write(
            repository.join("manifests/a/b/1.0.0/package.yaml"),
            "PackageIdentifier: A.B\n",
        )
        .expect("manifest");
        run(Command::new("git").arg("init").arg(&repository));
        run(Command::new("git").arg("-C").arg(&repository).args([
            "config",
            "user.name",
            "Stacktory Test",
        ]));
        run(Command::new("git").arg("-C").arg(&repository).args([
            "config",
            "user.email",
            "stacktory@example.invalid",
        ]));
        run(Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(["add", "."]));
        run(Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(["commit", "-m", "fixture"]));
        repository
    }
}
