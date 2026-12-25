use std::{
    io,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::http::HeaderMap;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::ecosystems::winget::{
    WingetAuditDetails, WingetError,
    cache::{self, InstallerBinding},
};

use super::{
    catalog::{
        Catalog, CatalogError, ManifestLocationQuery, MatchType, SearchField, SearchFilter,
        SearchRequest, SearchTerm,
    },
    rest::{parse_manifest_query, render_index_manifest},
    snapshot::{SnapshotError, SnapshotLease},
};

const SEARCH_PAGE_SIZE: usize = 100;

impl crate::ecosystems::winget::WingetService {
    pub(crate) fn is_index_source(&self, entry_name: &str) -> bool {
        self.index_sources.contains_key(entry_name)
    }

    pub(crate) fn index_information(&self, entry_name: &str) -> Result<Vec<u8>, WingetError> {
        let _lease = self.index_snapshot(entry_name)?;
        let body = serde_json::to_vec(&serde_json::json!({
            "Data": {
                "SourceIdentifier": format!("stacktory-winget:{entry_name}"),
                "ServerSupportedVersions": ["1.0.0"],
            }
        }))?;
        self.record_object(
            "winget_information_read",
            WingetAuditDetails {
                object_key: "information",
                entry_name,
                selected_proxy: entry_name,
                object_type: "information",
                cache_status: "hit",
                failure_category: None,
            },
        )?;
        Ok(body)
    }

    pub(crate) async fn index_search(
        &self,
        entry_name: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Vec<u8>, WingetError> {
        let lease = self.index_snapshot(entry_name)?;
        let parsed = parse_search_request(body)?;
        let request_hash = request_hash(body);
        let cursor = decode_continuation_token(headers, &lease, &request_hash, parsed.total_limit)?;
        let mut request = parsed.request;
        let page_size = cursor
            .remaining
            .map(|remaining| remaining.min(SEARCH_PAGE_SIZE))
            .unwrap_or(SEARCH_PAGE_SIZE);
        request.maximum_results = page_size.max(1);
        let offset = cursor.offset;
        let catalog_path = lease.catalog_path();
        let page = tokio::task::spawn_blocking(move || {
            let catalog = Catalog::open(catalog_path).map_err(search_catalog_error)?;
            catalog
                .search(&request, offset)
                .map_err(search_catalog_error)
        })
        .await
        .map_err(|error| WingetError::Storage(io::Error::other(error.to_string())))??;
        let remaining = cursor
            .remaining
            .map(|remaining| remaining.saturating_sub(page.packages.len()));
        let data = page
            .packages
            .into_iter()
            .map(|package| {
                let mut value = serde_json::to_value(package).expect("search package serializes");
                if let Some(object) = value.as_object_mut() {
                    for version in object
                        .get_mut("Versions")
                        .and_then(Value::as_array_mut)
                        .into_iter()
                        .flatten()
                    {
                        let Some(version) = version.as_object_mut() else {
                            continue;
                        };
                        if version.get("Channel").and_then(Value::as_str) == Some("") {
                            version.remove("Channel");
                        }
                        for field in ["PackageFamilyNames", "ProductCodes"] {
                            if version
                                .get(field)
                                .and_then(Value::as_array)
                                .is_some_and(Vec::is_empty)
                            {
                                version.remove(field);
                            }
                        }
                    }
                }
                value
            })
            .collect::<Vec<_>>();
        let mut response = Map::new();
        response.insert("Data".to_owned(), Value::Array(data));
        if let Some(next_offset) = page
            .next_offset
            .filter(|_| remaining.is_none_or(|remaining| remaining > 0))
        {
            response.insert(
                "ContinuationToken".to_owned(),
                Value::String(encode_continuation_token(
                    &lease,
                    &request_hash,
                    next_offset,
                    remaining,
                )?),
            );
        }
        self.record_object(
            "winget_search_query",
            WingetAuditDetails {
                object_key: "manifestSearch",
                entry_name,
                selected_proxy: entry_name,
                object_type: "search",
                cache_status: "hit",
                failure_category: None,
            },
        )?;
        Ok(serde_json::to_vec(&Value::Object(response))?)
    }

    pub(crate) async fn index_manifest(
        &self,
        entry_name: &str,
        package_id: &str,
        query: Option<&str>,
        base_url: &Url,
    ) -> Result<Vec<u8>, WingetError> {
        let lease = self.index_snapshot(entry_name)?;
        let parsed_query = parse_manifest_query(query)?;
        let package_id = package_id.to_owned();
        let query = query.map(str::to_owned);
        let entry_name = entry_name.to_owned();
        let base_url = base_url.clone();
        let closure_package_id = package_id.clone();
        let closure_entry_name = entry_name.clone();
        let manifest = tokio::task::spawn_blocking(move || {
            let catalog = Catalog::open(lease.catalog_path()).map_err(manifest_catalog_error)?;
            let locations = catalog
                .manifest_locations(&ManifestLocationQuery {
                    package_identifier: closure_package_id.clone(),
                    version: parsed_query.version,
                    channel: parsed_query.channel,
                })
                .map_err(manifest_catalog_error)?;
            render_index_manifest(
                &lease.manifests_path(),
                &closure_package_id,
                &locations,
                query.as_deref(),
                &closure_entry_name,
                &base_url,
            )
        })
        .await
        .map_err(|error| WingetError::Storage(io::Error::other(error.to_string())))??;
        let fingerprint = self
            .index_sources
            .get(&entry_name)
            .expect("checked index source");
        for installer in &manifest.installers {
            let binding = InstallerBinding {
                package_id: installer.package_id.clone(),
                version: installer.version.clone(),
                installer_token: installer.installer_token.clone(),
                installer_sha256: installer.installer_sha256.clone(),
                installer_type: installer.installer_type.clone(),
                architecture: installer.architecture.clone(),
                scope: installer.scope.clone(),
                installer_locale: installer.installer_locale.clone(),
                installer_index: installer.installer_index,
                request_query: installer.request_query.clone(),
                selected_proxy: entry_name.to_owned(),
                source_fingerprint: fingerprint.clone(),
                upstream_url: installer.upstream_url.clone(),
                content_type: None,
                validated_at_unix_secs: unix_now(),
            };
            cache::write_binding(&self.data_dir, &entry_name, &binding)?;
        }
        self.record_object(
            "winget_manifest_read",
            WingetAuditDetails {
                object_key: &format!("packageManifests/{package_id}"),
                entry_name: &entry_name,
                selected_proxy: &entry_name,
                object_type: "manifest",
                cache_status: "hit",
                failure_category: None,
            },
        )?;
        Ok(manifest.body)
    }

    pub(super) fn index_snapshot(&self, entry_name: &str) -> Result<SnapshotLease, WingetError> {
        let fingerprint = self
            .index_sources
            .get(entry_name)
            .ok_or_else(|| WingetError::IndexUnavailable("source is not an index".to_owned()))?;
        match self.snapshot_store.open_current(entry_name, fingerprint) {
            Ok(Some(lease)) => Ok(lease),
            Ok(None) => Err(WingetError::IndexUnavailable(
                "no published snapshot exists".to_owned(),
            )),
            Err(SnapshotError::Io(error)) => Err(WingetError::Storage(error)),
            Err(error @ SnapshotError::SourceMismatch)
            | Err(error @ SnapshotError::InvalidMetadata(_))
            | Err(error @ SnapshotError::Incomplete(_))
            | Err(error @ SnapshotError::Decode(_))
            | Err(error @ SnapshotError::InvalidSource(_)) => {
                Err(WingetError::IndexUnavailable(error.to_string()))
            }
            Err(error @ SnapshotError::Encode(_)) => {
                Err(WingetError::IndexUnavailable(error.to_string()))
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
struct ContinuationCursor {
    revision: String,
    request_hash: String,
    offset: usize,
    remaining: Option<usize>,
}

struct ParsedSearchRequest {
    request: SearchRequest,
    total_limit: Option<usize>,
}

fn request_hash(body: &[u8]) -> String {
    format!("{:x}", Sha256::digest(body))
}

fn encode_continuation_token(
    lease: &SnapshotLease,
    request_hash: &str,
    offset: usize,
    remaining: Option<usize>,
) -> Result<String, WingetError> {
    let cursor = ContinuationCursor {
        revision: lease.descriptor().revision.clone(),
        request_hash: request_hash.to_owned(),
        offset,
        remaining,
    };
    let bytes = serde_json::to_vec(&cursor)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn decode_continuation_token(
    headers: &HeaderMap,
    lease: &SnapshotLease,
    expected_hash: &str,
    total_limit: Option<usize>,
) -> Result<ContinuationCursor, WingetError> {
    let Some(value) = headers.get("ContinuationToken") else {
        return Ok(ContinuationCursor {
            revision: lease.descriptor().revision.clone(),
            request_hash: expected_hash.to_owned(),
            offset: 0,
            remaining: total_limit,
        });
    };
    let value = value.to_str().map_err(|_| {
        WingetError::InvalidRequest("ContinuationToken is not valid text".to_owned())
    })?;
    let bytes = URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| WingetError::InvalidRequest("ContinuationToken is invalid".to_owned()))?;
    let cursor: ContinuationCursor = serde_json::from_slice(&bytes)
        .map_err(|_| WingetError::InvalidRequest("ContinuationToken is invalid".to_owned()))?;
    if cursor.revision != lease.descriptor().revision || cursor.request_hash != expected_hash {
        return Err(WingetError::InvalidRequest(
            "ContinuationToken does not belong to this snapshot or query".to_owned(),
        ));
    }
    Ok(cursor)
}

fn parse_search_request(body: &[u8]) -> Result<ParsedSearchRequest, WingetError> {
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        WingetError::InvalidRequest(format!("manifestSearch is not JSON: {error}"))
    })?;
    let object = value.as_object().ok_or_else(|| {
        WingetError::InvalidRequest("manifestSearch body is not an object".to_owned())
    })?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "Query" | "Filters" | "Inclusions" | "MaximumResults" | "FetchAllManifests"
        ) {
            return Err(WingetError::InvalidRequest(format!(
                "manifestSearch field `{key}` is not supported"
            )));
        }
    }
    let query = object
        .get("Query")
        .filter(|value| !value.is_null())
        .map(parse_search_term)
        .transpose()?;
    let filters = parse_filter_array(object.get("Filters"), "Filters")?;
    let inclusions = parse_filter_array(object.get("Inclusions"), "Inclusions")?;
    let requested_maximum = match object.get("MaximumResults") {
        None | Some(Value::Null) => None,
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| {
                WingetError::InvalidRequest("MaximumResults must be a positive integer".to_owned())
            })
            .map(Some)?,
    };
    if requested_maximum.is_some_and(|maximum| !(1..=1000).contains(&maximum)) {
        return Err(WingetError::InvalidRequest(
            "MaximumResults must be between 1 and 1000".to_owned(),
        ));
    }
    let fetch_all_manifests = match object.get("FetchAllManifests") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(WingetError::InvalidRequest(
                "FetchAllManifests must be a boolean".to_owned(),
            ));
        }
    };
    let total_limit = match (fetch_all_manifests, requested_maximum) {
        (true, None) => None,
        (_, maximum) => Some(maximum.unwrap_or(10)),
    };
    Ok(ParsedSearchRequest {
        request: SearchRequest {
            query,
            filters,
            inclusions,
            maximum_results: total_limit
                .unwrap_or(SEARCH_PAGE_SIZE)
                .min(SEARCH_PAGE_SIZE),
            fetch_all_manifests,
        },
        total_limit,
    })
}

fn parse_filter_array(value: Option<&Value>, name: &str) -> Result<Vec<SearchFilter>, WingetError> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let filters = value
        .as_array()
        .ok_or_else(|| WingetError::InvalidRequest(format!("{name} must be an array")))?;
    filters
        .iter()
        .map(|filter| {
            let object = filter.as_object().ok_or_else(|| {
                WingetError::InvalidRequest(format!("{name} entry must be an object"))
            })?;
            let field = object
                .get("PackageMatchField")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WingetError::InvalidRequest(format!("{name}.PackageMatchField is missing"))
                })
                .and_then(parse_search_field)?;
            let request = parse_search_term(object.get("RequestMatch").ok_or_else(|| {
                WingetError::InvalidRequest(format!("{name}.RequestMatch is missing"))
            })?)?;
            Ok(SearchFilter { field, request })
        })
        .collect()
}

fn parse_search_term(value: &Value) -> Result<SearchTerm, WingetError> {
    let object = value
        .as_object()
        .ok_or_else(|| WingetError::InvalidRequest("RequestMatch must be an object".to_owned()))?;
    let keyword = object
        .get("KeyWord")
        .and_then(Value::as_str)
        .ok_or_else(|| WingetError::InvalidRequest("KeyWord is missing".to_owned()))?;
    if keyword.len() > 16 * 1024 || keyword.chars().any(char::is_control) {
        return Err(WingetError::InvalidRequest(
            "KeyWord is too long or contains control characters".to_owned(),
        ));
    }
    let match_type = object
        .get("MatchType")
        .and_then(Value::as_str)
        .ok_or_else(|| WingetError::InvalidRequest("MatchType is missing".to_owned()))?;
    Ok(SearchTerm {
        keyword: keyword.to_owned(),
        match_type: parse_match_type(match_type)?,
    })
}

fn parse_match_type(value: &str) -> Result<MatchType, WingetError> {
    match value.to_ascii_lowercase().as_str() {
        "exact" => Ok(MatchType::Exact),
        "caseinsensitive" => Ok(MatchType::CaseInsensitive),
        "startswith" => Ok(MatchType::StartsWith),
        "substring" => Ok(MatchType::Substring),
        "wildcard" => Ok(MatchType::Wildcard),
        "fuzzy" => Ok(MatchType::Fuzzy),
        "fuzzysubstring" => Ok(MatchType::FuzzySubstring),
        _ => Err(WingetError::InvalidRequest(format!(
            "MatchType `{value}` is not supported"
        ))),
    }
}

fn parse_search_field(value: &str) -> Result<SearchField, WingetError> {
    match value.to_ascii_lowercase().as_str() {
        "packageidentifier" => Ok(SearchField::PackageIdentifier),
        "packagename" => Ok(SearchField::PackageName),
        "moniker" => Ok(SearchField::Moniker),
        "tag" => Ok(SearchField::Tag),
        "command" => Ok(SearchField::Command),
        "packagefamilyname" => Ok(SearchField::PackageFamilyName),
        "productcode" => Ok(SearchField::ProductCode),
        "upgradecode" => Ok(SearchField::UpgradeCode),
        "version" => Ok(SearchField::Version),
        "channel" => Ok(SearchField::Channel),
        "normalizedname" => Ok(SearchField::NormalizedName),
        "normalizedpublisher" => Ok(SearchField::NormalizedPublisher),
        "normalizedpackagenameandpublisher" => Ok(SearchField::NormalizedPackageNameAndPublisher),
        _ => Err(WingetError::InvalidRequest(format!(
            "PackageMatchField `{value}` is not supported"
        ))),
    }
}

fn search_catalog_error(error: CatalogError) -> WingetError {
    match error {
        CatalogError::InvalidQuery(message) => WingetError::InvalidRequest(message),
        CatalogError::Storage(message) => {
            WingetError::Storage(io::Error::other(message.to_string()))
        }
        CatalogError::UnsupportedSchema(message) | CatalogError::InvalidData(message) => {
            WingetError::InvalidSearch(message)
        }
    }
}

fn manifest_catalog_error(error: CatalogError) -> WingetError {
    match error {
        CatalogError::InvalidQuery(message) => WingetError::InvalidRequest(message),
        CatalogError::Storage(message) => {
            WingetError::Storage(io::Error::other(message.to_string()))
        }
        CatalogError::UnsupportedSchema(message) | CatalogError::InvalidData(message) => {
            WingetError::InvalidManifest(message)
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
    use std::{collections::BTreeMap, fs, path::Path};

    use axum::http::{HeaderMap, HeaderValue, Method};
    use rusqlite::Connection;
    use tempfile::tempdir;
    use url::Url;

    use super::super::{
        catalog::create_test_catalog,
        snapshot::{PublishInput, SnapshotStore},
    };
    use crate::ecosystems::winget::{WingetError, WingetService};
    use crate::{
        SourceConfig, SourceGraph, SourceType, upstream::SourcePool,
        upstream::registry::AdapterRequest,
    };

    const FINGERPRINT: &str = "local|https://cdn.winget.microsoft.com/cache|true";

    #[test]
    fn information_requires_a_current_snapshot_and_reports_contract_1_0() {
        let directory = tempdir().expect("data directory");
        let service = service(directory.path());
        assert!(matches!(
            service.index_information("local"),
            Err(WingetError::IndexUnavailable(_))
        ));

        publish_fixture(directory.path());
        let body = service.index_information("local").expect("information");
        let body: serde_json::Value = serde_json::from_slice(&body).expect("information JSON");
        assert_eq!(body["Data"]["SourceIdentifier"], "stacktory-winget:local");
        assert_eq!(body["Data"]["ServerSupportedVersions"][0], "1.0.0");
    }

    #[tokio::test]
    async fn search_pages_with_a_snapshot_bound_continuation_token() {
        let directory = tempdir().expect("data directory");
        publish_fixture_with_extra_packages(directory.path(), 201);
        let service = service(directory.path());
        let body = br#"{"FetchAllManifests":true}"#;

        let first = service
            .index_search("local", &HeaderMap::new(), body)
            .await
            .expect("first page");
        let first: serde_json::Value = serde_json::from_slice(&first).expect("first JSON");
        assert_eq!(first["Data"].as_array().expect("first data").len(), 100);
        let token = first["ContinuationToken"]
            .as_str()
            .expect("first token")
            .to_owned();
        let mut headers = HeaderMap::new();
        headers.insert(
            "ContinuationToken",
            HeaderValue::from_str(&token).expect("header"),
        );
        let second = service
            .index_search("local", &headers, body)
            .await
            .expect("second page");
        let second: serde_json::Value = serde_json::from_slice(&second).expect("second JSON");
        assert_eq!(second["Data"].as_array().expect("second data").len(), 100);
        assert!(second["ContinuationToken"].is_string());

        let third_headers =
            continuation_headers(second["ContinuationToken"].as_str().expect("second token"));
        let third = service
            .index_search("local", &third_headers, body)
            .await
            .expect("third page");
        let third: serde_json::Value = serde_json::from_slice(&third).expect("third JSON");
        assert_eq!(third["Data"].as_array().expect("third data").len(), 2);
        assert!(third.get("ContinuationToken").is_none());

        publish_fixture(directory.path());
        let error = service
            .index_search("local", &headers, body)
            .await
            .expect_err("token from an old snapshot");
        assert!(matches!(error, WingetError::InvalidRequest(_)));
    }

    #[tokio::test]
    async fn maximum_results_caps_the_total_across_continuation_pages() {
        let directory = tempdir().expect("data directory");
        publish_fixture_with_extra_packages(directory.path(), 201);
        let service = service(directory.path());
        let body =
            br#"{"Query":{"KeyWord":"","MatchType":"Substring"},"MaximumResults":150,"FetchAllManifests":true}"#;

        let first = service
            .index_search("local", &HeaderMap::new(), body)
            .await
            .expect("first page");
        let first: serde_json::Value = serde_json::from_slice(&first).expect("first JSON");
        assert_eq!(first["Data"].as_array().expect("first data").len(), 100);
        let token = first["ContinuationToken"]
            .as_str()
            .expect("remaining results");
        let second = service
            .index_search("local", &continuation_headers(token), body)
            .await
            .expect("second page");
        let second: serde_json::Value = serde_json::from_slice(&second).expect("second JSON");
        assert_eq!(second["Data"].as_array().expect("second data").len(), 50);
        assert!(second.get("ContinuationToken").is_none());
    }

    #[tokio::test]
    async fn manifest_query_filters_version_and_channel_and_uses_the_public_installer_policy() {
        let directory = tempdir().expect("data directory");
        publish_fixture(directory.path());
        let service = service(directory.path());
        let base_url = Url::parse("https://pkg.example.test").expect("base URL");

        let body = service
            .index_manifest(
                "local",
                "Vendor.Tool",
                Some("Version=10.0&Channel=beta&Market=US"),
                &base_url,
            )
            .await
            .expect("index manifest");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("manifest JSON");
        let versions = value["Data"]["Versions"].as_array().expect("versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["PackageVersion"], "10.0");
        assert_eq!(versions[0]["Channel"], "beta");
        assert_eq!(versions[0]["DefaultLocale"]["PackageName"], "Tool");
        let installer_url = versions[0]["Installers"][0]["InstallerUrl"]
            .as_str()
            .expect("installer URL");
        assert!(
            installer_url.starts_with("https://pkg.example.test/mirror/winget/local/installers/")
        );
        assert!(!installer_url.contains("downloads.example.com"));

        let error = service
            .index_manifest(
                "local",
                "Vendor.Tool",
                Some("Version=9.0&Channel=beta"),
                &base_url,
            )
            .await
            .expect_err("version is not in the beta channel");
        assert!(matches!(error, WingetError::VersionNotFound { .. }));
    }

    #[tokio::test]
    async fn router_dispatches_index_sources_without_a_proxy_source() {
        let directory = tempdir().expect("data directory");
        publish_fixture(directory.path());
        let service = service(directory.path());
        let source = SourceConfig {
            name: "local".to_owned(),
            source_type: SourceType::Index,
            base_url: Some(
                Url::parse("https://cdn.winget.microsoft.com/cache").expect("source URL"),
            ),
            require_https: true,
            members: Vec::new(),
        };
        let pool = SourcePool::new(
            "winget",
            SourceGraph::new(vec![source]).expect("index source graph"),
        )
        .expect("source pool");
        let response = service
            .handle_request(
                "local",
                AdapterRequest {
                    base_url: Url::parse("https://pkg.example.test").expect("base URL"),
                    method: Method::GET,
                    path: "information".to_owned(),
                    raw_path: "information".to_owned(),
                    query: None,
                    headers: HeaderMap::new(),
                    body: Vec::new(),
                },
                &pool,
            )
            .await;

        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    fn service(data_dir: &Path) -> WingetService {
        WingetService::new_with_index(
            Url::parse("https://pkg.example.test").expect("base URL"),
            data_dir,
            BTreeMap::new(),
            BTreeMap::from([("local".to_owned(), FINGERPRINT.to_owned())]),
            SnapshotStore::new(data_dir),
        )
    }

    fn publish_fixture(data_dir: &Path) -> String {
        let store = SnapshotStore::new(data_dir);
        let staging = store.begin_staging("local").expect("staging");
        create_test_catalog(&staging.catalog_path());
        for version in ["9.0", "10.0"] {
            let directory = staging
                .manifests_path()
                .join(format!("V/Vendor/Tool/{version}"));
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
        staging
            .publish(PublishInput {
                source_fingerprint: FINGERPRINT.to_owned(),
                created_at_unix_secs: 100,
                index_schema_version: "1.7".to_owned(),
                manifest_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            })
            .expect("snapshot")
            .revision
    }

    fn publish_fixture_with_extra_packages(data_dir: &Path, count: usize) {
        let store = SnapshotStore::new(data_dir);
        let staging = store.begin_staging("local").expect("staging");
        create_test_catalog(&staging.catalog_path());
        let connection = Connection::open(staging.catalog_path()).expect("catalog");
        for index in 0..count {
            let row = 1_000_i64 + index as i64;
            connection
                .execute(
                    "INSERT INTO ids(rowid, id) VALUES (?1, ?2)",
                    rusqlite::params![row, format!("Page.Package.{index:03}")],
                )
                .expect("id");
            connection
                .execute(
                    "INSERT INTO names(rowid, name) VALUES (?1, ?2)",
                    rusqlite::params![row, format!("Page Package {index}")],
                )
                .expect("name");
            connection
                .execute(
                    "INSERT INTO manifest(rowid, id, name, moniker, version, channel, pathpart, hash) \
                     VALUES (?1, ?2, ?2, 1, 1, 1, 6, zeroblob(32))",
                    rusqlite::params![row, row],
                )
                .expect("manifest");
        }
        drop(connection);
        for version in ["9.0", "10.0"] {
            let directory = staging
                .manifests_path()
                .join(format!("V/Vendor/Tool/{version}"));
            fs::create_dir_all(&directory).expect("manifest directory");
            fs::write(
                directory.join("Vendor.Tool.yaml"),
                format!(
                    "PackageIdentifier: Vendor.Tool\nPackageVersion: {version}\nDefaultLocale: en-US\nManifestType: version\nManifestVersion: 1.10.0\n"
                ),
            )
            .expect("version");
            fs::write(
                directory.join("Vendor.Tool.installer.yaml"),
                format!(
                    "PackageIdentifier: Vendor.Tool\nPackageVersion: {version}\nInstallerType: exe\nInstallers:\n- Architecture: x64\n  InstallerUrl: https://downloads.example.com/tool.exe\n  InstallerSha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nManifestType: installer\nManifestVersion: 1.10.0\n"
                ),
            )
            .expect("installer");
            fs::write(
                directory.join("Vendor.Tool.locale.en-US.yaml"),
                format!(
                    "PackageIdentifier: Vendor.Tool\nPackageVersion: {version}\nPackageLocale: en-US\nPublisher: Vendor\nPackageName: Tool\nShortDescription: Tool application\nManifestType: defaultLocale\nManifestVersion: 1.10.0\n"
                ),
            )
            .expect("locale");
        }
        staging
            .publish(PublishInput {
                source_fingerprint: FINGERPRINT.to_owned(),
                created_at_unix_secs: 100,
                index_schema_version: "1.7".to_owned(),
                manifest_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
            })
            .expect("snapshot");
    }

    fn continuation_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "ContinuationToken",
            HeaderValue::from_str(token).expect("continuation header"),
        );
        headers
    }
}
