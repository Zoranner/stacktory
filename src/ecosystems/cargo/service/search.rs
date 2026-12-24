use serde_json::Value;
use url::Url;

use super::super::index::parse_registry_config;
use super::{CargoAuditDetails, CargoError, CargoService};
use crate::upstream::{
    FetchOperation, GroupRun, SourcePool, SourcePoolError, source_error_is_group_fallback,
    source_error_is_not_found,
};

impl CargoService {
    pub(super) async fn search(
        &self,
        entry_name: &str,
        query: Option<&str>,
        pool: &SourcePool,
    ) -> Result<Vec<u8>, CargoError> {
        let query = validate_search_query(query)?;
        let mut run = GroupRun::new(pool, entry_name, None)?;
        let is_group = run.is_group();

        while let Some(member) = run.next_member() {
            let config = match pool
                .fetch(&member.name, "config.json", FetchOperation::Metadata)
                .await
            {
                Ok(response) => match parse_registry_config(&response.body) {
                    Ok(config) => config,
                    Err(error) => {
                        run.record_failure(&member.name, &error.to_string(), false);
                        continue;
                    }
                },
                Err(error) if is_group && source_error_is_group_fallback(&error) => {
                    run.record_failure(
                        &member.name,
                        &error.to_string(),
                        source_error_is_not_found(&error),
                    );
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let Some(api) = config.api.as_deref() else {
                run.record_failure(&member.name, "search API is missing", false);
                continue;
            };
            let Some(url) = search_url(api, query.as_deref()) else {
                run.record_failure(&member.name, "search API URL is invalid", false);
                continue;
            };
            let response = match pool
                .fetch_discovered_url_with_query_following_safe_redirects(
                    &member.name,
                    url,
                    FetchOperation::Metadata,
                )
                .await
            {
                Ok(response) => response,
                Err(error)
                    if is_group
                        && (source_error_is_group_fallback(&error)
                            || matches!(error, SourcePoolError::InvalidConfiguredUrl(_))) =>
                {
                    run.record_failure(
                        &member.name,
                        &error.to_string(),
                        source_error_is_not_found(&error),
                    );
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !is_valid_search_response(&response.body) {
                run.record_failure(&member.name, "search response is invalid", false);
                continue;
            }
            self.record_cargo(
                "cargo_search_read",
                entry_name,
                "api/v1/crates",
                CargoAuditDetails {
                    selected_proxy: Some(&member.name),
                    object_type: "search",
                    cache_status: "miss",
                    failure_category: None,
                },
            )?;
            return Ok(response.body);
        }

        self.record_cargo(
            "cargo_search_fetch_failed",
            entry_name,
            "api/v1/crates",
            CargoAuditDetails {
                selected_proxy: None,
                object_type: "search",
                cache_status: "failed",
                failure_category: Some(if run.has_failures() && run.all_not_found() {
                    "not_found"
                } else {
                    "source_failed"
                }),
            },
        )?;
        Err(run.all_sources_failed("api/v1/crates").into())
    }
}

fn validate_search_query(query: Option<&str>) -> Result<Option<String>, CargoError> {
    let Some(query) = query else {
        return Ok(None);
    };
    if query.len() > 16 * 1024 || query.contains('#') || query.chars().any(char::is_control) {
        return Err(CargoError::InvalidSearchQuery(query.to_owned()));
    }
    validate_query_encoding(query)?;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "q" => {}
            "per_page" => {
                let parsed = value
                    .parse::<u32>()
                    .map_err(|_| CargoError::InvalidSearchQuery(value.to_string()))?;
                if parsed == 0 || parsed > 100 {
                    return Err(CargoError::InvalidSearchQuery(value.into_owned()));
                }
            }
            _ => return Err(CargoError::InvalidSearchQuery(key.into_owned())),
        }
    }
    Ok(Some(query.to_owned()))
}

fn validate_query_encoding(query: &str) -> Result<(), CargoError> {
    let bytes = query.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return Err(CargoError::InvalidSearchQuery(query.to_owned()));
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    Ok(())
}

fn search_url(api: &str, query: Option<&str>) -> Option<Url> {
    let base = api.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}/api/v1/crates")).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    if let Some(query) = query {
        url.set_query(Some(query));
    }
    Some(url)
}

fn is_valid_search_response(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let Some(crates) = value.get("crates").and_then(Value::as_array) else {
        return false;
    };
    let crates_valid = crates.iter().all(|entry| {
        let Some(entry) = entry.as_object() else {
            return false;
        };
        entry.get("name").is_some_and(Value::is_string)
            && entry.get("max_version").is_some_and(Value::is_string)
            && entry
                .get("description")
                .is_none_or(|value| value.is_null() || value.is_string())
    });
    crates_valid
        && value
            .get("meta")
            .and_then(|meta| meta.get("total"))
            .and_then(Value::as_u64)
            .is_some_and(|total| total <= u64::from(u32::MAX))
}
