use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use thiserror::Error;
use zip::ZipArchive;

use super::catalog::{self, CatalogError, CatalogSchema};

const INDEX_MEMBER: &str = "Public/index.db";
const MAX_ARCHIVE_ENTRIES: usize = 4_096;
const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Error)]
pub(crate) enum ArchiveError {
    #[error("Winget source archive contains an unsafe entry `{0}`")]
    UnsafeEntry(String),
    #[error("Winget source archive exceeds the {0} limit")]
    LimitExceeded(&'static str),
    #[error("Winget source archive does not contain Public/index.db")]
    MissingIndex,
    #[error("Winget source archive contains more than one Public/index.db")]
    DuplicateIndex,
    #[error("Winget source archive storage failed: {0}")]
    Io(#[from] io::Error),
    #[error("Winget source archive is invalid: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
}

pub(crate) fn extract_source_package(
    source_package: &Path,
    index_destination: &Path,
) -> Result<CatalogSchema, ArchiveError> {
    let file = fs::File::open(source_package)?;
    let mut archive = ZipArchive::new(file)?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(ArchiveError::LimitExceeded("archive entry count"));
    }

    let mut total_uncompressed = 0u64;
    let mut index_position = None;
    for position in 0..archive.len() {
        let entry = archive.by_index(position)?;
        validate_entry(&entry)?;
        let entry_name = entry.name()?;
        total_uncompressed = total_uncompressed
            .checked_add(entry.size())
            .ok_or(ArchiveError::LimitExceeded("uncompressed byte count"))?;
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err(ArchiveError::LimitExceeded("total uncompressed size"));
        }
        if entry_name == INDEX_MEMBER {
            if entry.is_dir() {
                return Err(ArchiveError::UnsafeEntry(INDEX_MEMBER.to_owned()));
            }
            if index_position.replace(position).is_some() {
                return Err(ArchiveError::DuplicateIndex);
            }
        }
    }
    let index_position = index_position.ok_or(ArchiveError::MissingIndex)?;
    let entry = archive.by_index(index_position)?;
    if entry.size() > MAX_INDEX_BYTES {
        return Err(ArchiveError::LimitExceeded("catalog index size"));
    }

    let parent = index_destination
        .parent()
        .ok_or_else(|| ArchiveError::UnsafeEntry("catalog destination has no parent".to_owned()))?;
    fs::create_dir_all(parent)?;
    let temporary = temporary_path(index_destination);
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let copy_result = (|| -> Result<u64, ArchiveError> {
        let copied = io::copy(
            &mut entry.take(MAX_INDEX_BYTES.saturating_add(1)),
            &mut output,
        )?;
        if copied > MAX_INDEX_BYTES {
            return Err(ArchiveError::LimitExceeded("catalog index size"));
        }
        output.sync_all()?;
        Ok(copied)
    })();
    drop(output);
    if let Err(error) = copy_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, index_destination) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }

    match catalog::validate_database(index_destination) {
        Ok(schema) => Ok(schema),
        Err(error) => {
            let _ = fs::remove_file(index_destination);
            Err(error.into())
        }
    }
}

fn validate_entry(entry: &zip::read::ZipFile<'_, fs::File>) -> Result<(), ArchiveError> {
    let name = entry.name()?;
    let name = name.as_ref();
    if name.is_empty()
        || name.contains('\\')
        || name.chars().any(char::is_control)
        || !has_enclosed_relative_name(name)
    {
        return Err(ArchiveError::UnsafeEntry(name.to_owned()));
    }
    if entry.encrypted() {
        return Err(ArchiveError::UnsafeEntry(name.to_owned()));
    }
    if entry.is_symlink() {
        return Err(ArchiveError::UnsafeEntry(name.to_owned()));
    }
    if let Some(mode) = entry.unix_mode() {
        let file_type = mode & 0o170_000;
        if file_type != 0 && file_type != 0o040_000 && file_type != 0o100_000 {
            return Err(ArchiveError::UnsafeEntry(name.to_owned()));
        }
    }
    if !entry.is_dir() && !entry.is_file() {
        return Err(ArchiveError::UnsafeEntry(name.to_owned()));
    }
    Ok(())
}

fn has_enclosed_relative_name(name: &str) -> bool {
    let path = Path::new(name);
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn temporary_path(destination: &Path) -> PathBuf {
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("index.db");
    destination.with_file_name(format!(".{file_name}.part"))
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File},
        io::Write,
        path::Path,
    };

    use rusqlite::Connection;
    use tempfile::tempdir;
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    use super::{ArchiveError, extract_source_package};

    fn create_catalog(path: &Path) {
        let connection = Connection::open(path).expect("catalog database");
        connection
            .execute_batch(
                "
                CREATE TABLE metadata(name TEXT PRIMARY KEY, value TEXT);
                CREATE TABLE manifest(rowid INTEGER PRIMARY KEY, id INTEGER, name INTEGER,
                  moniker INTEGER, version INTEGER, channel INTEGER, pathpart INTEGER, hash BLOB);
                CREATE TABLE pathparts(rowid INTEGER PRIMARY KEY, parent INTEGER, pathpart TEXT);
                CREATE TABLE ids(rowid INTEGER PRIMARY KEY, id TEXT);
                CREATE TABLE names(rowid INTEGER PRIMARY KEY, name TEXT);
                CREATE TABLE monikers(rowid INTEGER PRIMARY KEY, moniker TEXT);
                CREATE TABLE versions(rowid INTEGER PRIMARY KEY, version TEXT);
                CREATE TABLE channels(rowid INTEGER PRIMARY KEY, channel TEXT);
                CREATE TABLE norm_names(rowid INTEGER PRIMARY KEY, norm_name TEXT);
                CREATE TABLE norm_names_map(manifest INTEGER, norm_name INTEGER);
                CREATE TABLE norm_publishers(rowid INTEGER PRIMARY KEY, norm_publisher TEXT);
                CREATE TABLE norm_publishers_map(manifest INTEGER, norm_publisher INTEGER);
                CREATE TABLE tags(rowid INTEGER PRIMARY KEY, tag TEXT);
                CREATE TABLE tags_map(manifest INTEGER, tag INTEGER);
                CREATE TABLE commands(rowid INTEGER PRIMARY KEY, command TEXT);
                CREATE TABLE commands_map(manifest INTEGER, command INTEGER);
                CREATE TABLE productcodes(rowid INTEGER PRIMARY KEY, productcode TEXT);
                CREATE TABLE productcodes_map(manifest INTEGER, productcode INTEGER);
                CREATE TABLE upgradecodes(rowid INTEGER PRIMARY KEY, upgradecode TEXT);
                CREATE TABLE upgradecodes_map(manifest INTEGER, upgradecode INTEGER);
                CREATE TABLE pfns(rowid INTEGER PRIMARY KEY, pfn TEXT);
                CREATE TABLE pfns_map(manifest INTEGER, pfn INTEGER);
                INSERT INTO metadata(name, value) VALUES
                  ('majorVersion', '1'), ('minorVersion', '7'),
                  ('databaseIdentifier', '{TEST}');
                ",
            )
            .expect("schema");
    }

    fn package(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).expect("archive file");
        let mut writer = ZipWriter::new(file);
        for (name, contents) in entries {
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file(*name, options).expect("zip entry");
            writer.write_all(contents).expect("entry contents");
        }
        writer.finish().expect("archive");
    }

    #[test]
    fn extracts_only_the_catalog_and_returns_its_schema() {
        let directory = tempdir().expect("temporary directory");
        let database = directory.path().join("fixture.db");
        create_catalog(&database);
        let database_bytes = fs::read(&database).expect("fixture bytes");
        let source = directory.path().join("source.msix");
        package(
            &source,
            &[
                ("AppxManifest.xml", b"manifest"),
                ("Public/index.db", &database_bytes),
            ],
        );
        let destination = directory.path().join("snapshot/catalog/index.db");

        let schema = extract_source_package(&source, &destination).expect("extract");
        assert_eq!(schema.version(), "1.7");
        assert_eq!(fs::read(&destination).expect("index"), database_bytes);
    }

    #[test]
    fn rejects_unsafe_archive_paths_before_creating_the_index() {
        let directory = tempdir().expect("temporary directory");
        let source = directory.path().join("source.msix");
        package(
            &source,
            &[
                ("../outside", b"bad"),
                ("Public/index.db", b"not a database"),
            ],
        );
        let destination = directory.path().join("snapshot/catalog/index.db");

        assert!(matches!(
            extract_source_package(&source, &destination),
            Err(ArchiveError::UnsafeEntry(_))
        ));
        assert!(!destination.exists());
    }

    #[test]
    fn rejects_a_missing_catalog_entry() {
        let directory = tempdir().expect("temporary directory");
        let source = directory.path().join("source.msix");
        package(&source, &[("AppxManifest.xml", b"manifest")]);
        let destination = directory.path().join("snapshot/catalog/index.db");
        assert!(matches!(
            extract_source_package(&source, &destination),
            Err(ArchiveError::MissingIndex)
        ));
    }

    #[test]
    #[ignore = "requires STACKTORY_WINGET_SOURCE_MSIX pointing to an official source.msix"]
    fn validates_a_downloaded_official_source_package() {
        let source = std::env::var("STACKTORY_WINGET_SOURCE_MSIX").expect("source package path");
        let directory = tempdir().expect("temporary directory");
        let catalog_path = directory.path().join("index.db");
        let schema = extract_source_package(Path::new(&source), &catalog_path)
            .expect("official source package");
        assert_eq!(schema.major_version, 1);
        assert!(schema.minor_version >= 7);
        let catalog =
            super::super::catalog::Catalog::open(&catalog_path).expect("official catalog");
        let page = catalog
            .search(
                &super::super::catalog::SearchRequest {
                    query: Some(super::super::catalog::SearchTerm {
                        keyword: "powershell".to_owned(),
                        match_type: super::super::catalog::MatchType::Substring,
                    }),
                    filters: Vec::new(),
                    inclusions: Vec::new(),
                    maximum_results: 10,
                    fetch_all_manifests: false,
                },
                0,
            )
            .expect("official catalog search");
        assert!(!page.packages.is_empty());

        let started = std::time::Instant::now();
        let locations = catalog
            .all_manifest_locations()
            .expect("official manifest locations");
        eprintln!(
            "resolved {} manifest locations in {:?}",
            locations.len(),
            started.elapsed()
        );
        assert!(locations.len() > 200_000);
        assert!(locations.iter().any(|location| {
            location.package_identifier == "360.360Chrome.X"
                && location.version == "21.0.1000.0"
                && location.relative_directory == "3/360/360Chrome/X/21.0.1000.0"
        }));

        let started = std::time::Instant::now();
        let page = catalog
            .search(
                &super::super::catalog::SearchRequest {
                    query: None,
                    filters: Vec::new(),
                    inclusions: Vec::new(),
                    maximum_results: 100,
                    fetch_all_manifests: true,
                },
                0,
            )
            .expect("official catalog enumeration");
        eprintln!(
            "enumerated {} packages in {:?}",
            page.packages.len(),
            started.elapsed()
        );
        assert_eq!(page.packages.len(), 100);
        assert!(page.next_offset.is_some());
    }
}
