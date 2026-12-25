use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde::Serialize;
use thiserror::Error;

const CURRENT_MAJOR_VERSION: u32 = 1;
const CURRENT_MINOR_VERSION: u32 = 7;

const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("metadata", &["name", "value"]),
    (
        "manifest",
        &[
            "rowid", "id", "name", "moniker", "version", "channel", "pathpart",
        ],
    ),
    ("pathparts", &["rowid", "parent", "pathpart"]),
    ("ids", &["rowid", "id"]),
    ("names", &["rowid", "name"]),
    ("monikers", &["rowid", "moniker"]),
    ("versions", &["rowid", "version"]),
    ("channels", &["rowid", "channel"]),
    ("norm_names", &["rowid", "norm_name"]),
    ("norm_names_map", &["manifest", "norm_name"]),
    ("norm_publishers", &["rowid", "norm_publisher"]),
    ("norm_publishers_map", &["manifest", "norm_publisher"]),
    ("tags", &["rowid", "tag"]),
    ("tags_map", &["manifest", "tag"]),
    ("commands", &["rowid", "command"]),
    ("commands_map", &["manifest", "command"]),
    ("productcodes", &["rowid", "productcode"]),
    ("productcodes_map", &["manifest", "productcode"]),
    ("upgradecodes", &["rowid", "upgradecode"]),
    ("upgradecodes_map", &["manifest", "upgradecode"]),
    ("pfns", &["rowid", "pfn"]),
    ("pfns_map", &["manifest", "pfn"]),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CatalogSchema {
    pub(crate) major_version: u32,
    pub(crate) minor_version: u32,
    pub(crate) database_identifier: String,
}

impl CatalogSchema {
    pub(crate) fn version(&self) -> String {
        format!("{}.{}", self.major_version, self.minor_version)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Catalog {
    path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MatchType {
    Exact,
    CaseInsensitive,
    StartsWith,
    Substring,
    Wildcard,
    Fuzzy,
    FuzzySubstring,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SearchField {
    PackageIdentifier,
    PackageName,
    Moniker,
    Tag,
    Command,
    PackageFamilyName,
    ProductCode,
    UpgradeCode,
    Version,
    Channel,
    NormalizedName,
    NormalizedPublisher,
    NormalizedPackageNameAndPublisher,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SearchTerm {
    pub(crate) keyword: String,
    pub(crate) match_type: MatchType,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SearchFilter {
    pub(crate) field: SearchField,
    pub(crate) request: SearchTerm,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SearchRequest {
    pub(crate) query: Option<SearchTerm>,
    pub(crate) filters: Vec<SearchFilter>,
    pub(crate) inclusions: Vec<SearchFilter>,
    pub(crate) maximum_results: usize,
    pub(crate) fetch_all_manifests: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct SearchPackage {
    pub(crate) package_identifier: String,
    pub(crate) package_name: String,
    pub(crate) publisher: String,
    pub(crate) versions: Vec<SearchVersion>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct SearchVersion {
    pub(crate) package_version: String,
    pub(crate) channel: String,
    pub(crate) package_family_names: Vec<String>,
    pub(crate) product_codes: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SearchPage {
    pub(crate) packages: Vec<SearchPackage>,
    pub(crate) next_offset: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManifestLocationQuery {
    pub(crate) package_identifier: String,
    pub(crate) version: Option<String>,
    pub(crate) channel: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ManifestLocation {
    pub(crate) package_identifier: String,
    pub(crate) version: String,
    pub(crate) channel: String,
    pub(crate) relative_directory: String,
}

#[derive(Debug, Error)]
pub(crate) enum CatalogError {
    #[error("Winget catalog storage failed: {0}")]
    Storage(#[from] rusqlite::Error),
    #[error("Winget catalog schema is unsupported: {0}")]
    UnsupportedSchema(String),
    #[error("Winget catalog query is invalid: {0}")]
    InvalidQuery(String),
    #[error("Winget catalog data is invalid: {0}")]
    InvalidData(String),
}

impl Catalog {
    pub(crate) fn open(path: impl Into<PathBuf>) -> Result<Self, CatalogError> {
        let path = path.into();
        validate_database(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn search(
        &self,
        request: &SearchRequest,
        offset: usize,
    ) -> Result<SearchPage, CatalogError> {
        validate_search_request(request)?;
        let connection = open_read_only(&self.path)?;
        let candidates = candidate_rowids(&connection, request)?;
        if candidates.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(SearchPage {
                packages: Vec::new(),
                next_offset: None,
            });
        }
        let (builders, next_offset) = match &candidates {
            Some(candidates) => {
                let rows = matching_manifest_rows(&connection, candidates)?;
                let mut packages: BTreeMap<String, SearchPackageBuilder> = BTreeMap::new();
                for row in rows {
                    let key = row.package_identifier.to_ascii_lowercase();
                    let package = packages.entry(key).or_insert_with(|| {
                        SearchPackageBuilder::new(
                            row.package_identifier.clone(),
                            row.package_name.clone(),
                            row.publisher.clone(),
                        )
                    });
                    package.add(row);
                }
                let total = packages.len();
                let end = offset.saturating_add(request.maximum_results).min(total);
                let page = packages
                    .into_values()
                    .skip(offset.min(total))
                    .take(end.saturating_sub(offset))
                    .collect::<Vec<_>>();
                (page, (end < total).then_some(end))
            }
            None => unfiltered_page(&connection, request.maximum_results, offset)?,
        };
        let manifest_rowids = builders
            .iter()
            .flat_map(|builder| {
                builder
                    .versions
                    .iter()
                    .map(|version| version.manifest_rowid)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let package_family_names =
            map_values_many(&connection, &manifest_rowids, MapField::PackageFamilyName)?;
        let product_codes = map_values_many(&connection, &manifest_rowids, MapField::ProductCode)?;
        let packages = builders
            .into_iter()
            .map(|builder| builder.finish(&package_family_names, &product_codes))
            .collect();
        Ok(SearchPage {
            packages,
            next_offset,
        })
    }

    pub(crate) fn manifest_locations(
        &self,
        query: &ManifestLocationQuery,
    ) -> Result<Vec<ManifestLocation>, CatalogError> {
        if query.package_identifier.trim().is_empty() {
            return Err(CatalogError::InvalidQuery(
                "PackageIdentifier is empty".to_owned(),
            ));
        }
        let connection = open_read_only(&self.path)?;
        let mut statement = connection.prepare(
            "SELECT manifest_row.pathpart, ids.id, versions.version, channels.channel \
             FROM manifest AS manifest_row \
             JOIN ids ON ids.rowid = manifest_row.id \
             JOIN versions ON versions.rowid = manifest_row.version \
             JOIN channels ON channels.rowid = manifest_row.channel \
             WHERE ids.id = ?1 COLLATE NOCASE \
               AND (?2 IS NULL OR versions.version = ?2 COLLATE NOCASE) \
               AND (?3 IS NULL OR channels.channel = ?3 COLLATE NOCASE)",
        )?;
        let rows = statement.query_map(
            rusqlite::params![query.package_identifier, query.version, query.channel],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )?;
        let mut locations = Vec::new();
        for row in rows {
            let (leaf, package_identifier, version, channel) = row?;
            let relative_directory = manifest_directory(&connection, leaf)?;
            locations.push(ManifestLocation {
                package_identifier,
                version,
                channel,
                relative_directory,
            });
        }
        locations.sort_by(|left, right| {
            compare_winget_versions(&right.version, &left.version)
                .then_with(|| left.channel.cmp(&right.channel))
        });
        Ok(locations)
    }

    pub(crate) fn all_manifest_locations(&self) -> Result<Vec<ManifestLocation>, CatalogError> {
        let connection = open_read_only(&self.path)?;
        let mut statement = connection.prepare(
            "SELECT manifest_row.pathpart, ids.id, versions.version, channels.channel \
             FROM manifest AS manifest_row \
             JOIN ids ON ids.rowid = manifest_row.id \
             JOIN versions ON versions.rowid = manifest_row.version \
             JOIN channels ON channels.rowid = manifest_row.channel",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut locations = Vec::new();
        for row in rows {
            let (leaf, package_identifier, version, channel) = row?;
            locations.push(ManifestLocation {
                relative_directory: manifest_directory(&connection, leaf)?,
                package_identifier,
                version,
                channel,
            });
        }
        Ok(locations)
    }
}

fn candidate_rowids(
    connection: &Connection,
    request: &SearchRequest,
) -> Result<Option<BTreeSet<i64>>, CatalogError> {
    let mut candidates = None;
    if let Some(query) = &request.query
        && !query.keyword.is_empty()
    {
        let mut matched = BTreeSet::new();
        for field in [
            SearchField::PackageIdentifier,
            SearchField::PackageName,
            SearchField::Moniker,
            SearchField::Tag,
            SearchField::Command,
            SearchField::NormalizedPackageNameAndPublisher,
        ] {
            matched.extend(field_rowids(connection, field, query)?);
        }
        candidates = Some(matched);
    }
    for filter in &request.filters {
        let matched = field_rowids(connection, filter.field, &filter.request)?;
        candidates = Some(match candidates {
            Some(mut current) => {
                current.retain(|rowid| matched.contains(rowid));
                current
            }
            None => matched,
        });
    }
    if !request.inclusions.is_empty() {
        let mut included = BTreeSet::new();
        for filter in &request.inclusions {
            included.extend(field_rowids(connection, filter.field, &filter.request)?);
        }
        candidates = Some(match candidates {
            Some(mut current) => {
                current.retain(|rowid| included.contains(rowid));
                current
            }
            None => included,
        });
    }
    Ok(candidates)
}

const MANIFEST_ROW_SELECT: &str = "SELECT manifest_row.rowid, ids.id, names.name, \
    COALESCE((SELECT norm_publishers.norm_publisher \
              FROM norm_publishers_map \
              JOIN norm_publishers \
                ON norm_publishers.rowid = norm_publishers_map.norm_publisher \
              WHERE norm_publishers_map.manifest = manifest_row.rowid \
              ORDER BY norm_publishers.norm_publisher LIMIT 1), ''), \
           versions.version, channels.channel \
    FROM manifest AS manifest_row \
    JOIN ids ON ids.rowid = manifest_row.id \
    JOIN names ON names.rowid = manifest_row.name \
    JOIN versions ON versions.rowid = manifest_row.version \
    JOIN channels ON channels.rowid = manifest_row.channel";

fn matching_manifest_rows(
    connection: &Connection,
    candidates: &BTreeSet<i64>,
) -> Result<Vec<SearchRow>, CatalogError> {
    let rowids = candidates.iter().copied().collect::<Vec<_>>();
    manifest_rows_by_ids(connection, "manifest_row.rowid", &rowids)
}

fn manifest_rows_by_ids(
    connection: &Connection,
    column: &str,
    ids: &[i64],
) -> Result<Vec<SearchRow>, CatalogError> {
    let mut rows = Vec::new();
    for chunk in ids.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("{MANIFEST_ROW_SELECT} WHERE {column} IN ({placeholders})");
        let mut statement = connection.prepare(&sql)?;
        let result = statement.query_map(rusqlite::params_from_iter(chunk.iter()), search_row)?;
        for row in result {
            rows.push(row?);
        }
    }
    Ok(rows)
}

fn unfiltered_page(
    connection: &Connection,
    maximum_results: usize,
    offset: usize,
) -> Result<(Vec<SearchPackageBuilder>, Option<usize>), CatalogError> {
    let limit = i64::try_from(maximum_results.saturating_add(1)).unwrap_or(i64::MAX);
    let offset_value = i64::try_from(offset).unwrap_or(i64::MAX);
    let mut statement = connection.prepare(
        "SELECT ids.rowid FROM ids \
         WHERE EXISTS (SELECT 1 FROM manifest AS manifest_row WHERE manifest_row.id = ids.rowid) \
         ORDER BY ids.id COLLATE NOCASE LIMIT ?1 OFFSET ?2",
    )?;
    let package_rowids = statement
        .query_map([limit, offset_value], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let has_more = package_rowids.len() > maximum_results;
    let page = &package_rowids[..package_rowids.len().min(maximum_results)];
    if page.is_empty() {
        return Ok((Vec::new(), None));
    }
    let rows = manifest_rows_by_ids(connection, "manifest_row.id", page)?;
    let mut packages: BTreeMap<String, SearchPackageBuilder> = BTreeMap::new();
    for row in rows {
        let key = row.package_identifier.to_ascii_lowercase();
        let package = packages.entry(key).or_insert_with(|| {
            SearchPackageBuilder::new(
                row.package_identifier.clone(),
                row.package_name.clone(),
                row.publisher.clone(),
            )
        });
        package.add(row);
    }
    let next_offset = has_more.then(|| offset.saturating_add(maximum_results));
    Ok((packages.into_values().collect(), next_offset))
}

fn search_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SearchRow> {
    Ok(SearchRow {
        manifest_rowid: row.get(0)?,
        package_identifier: row.get(1)?,
        package_name: row.get(2)?,
        publisher: row.get(3)?,
        version: row.get(4)?,
        channel: row.get(5)?,
    })
}

struct SearchRow {
    manifest_rowid: i64,
    package_identifier: String,
    package_name: String,
    publisher: String,
    version: String,
    channel: String,
}

struct SearchPackageBuilder {
    package_identifier: String,
    package_name: String,
    publisher: String,
    versions: Vec<SearchVersionRow>,
    seen: BTreeSet<(String, String)>,
}

struct SearchVersionRow {
    manifest_rowid: i64,
    version: String,
    channel: String,
}

impl SearchPackageBuilder {
    fn new(package_identifier: String, package_name: String, publisher: String) -> Self {
        Self {
            package_identifier,
            package_name,
            publisher,
            versions: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    fn add(&mut self, row: SearchRow) {
        let key = (
            row.version.to_ascii_lowercase(),
            row.channel.to_ascii_lowercase(),
        );
        if self.seen.insert(key) {
            self.versions.push(SearchVersionRow {
                manifest_rowid: row.manifest_rowid,
                version: row.version,
                channel: row.channel,
            });
        }
    }

    fn finish(
        mut self,
        package_family_names: &BTreeMap<i64, Vec<String>>,
        product_codes: &BTreeMap<i64, Vec<String>>,
    ) -> SearchPackage {
        self.versions.sort_by(|left, right| {
            compare_winget_versions(&right.version, &left.version)
                .then_with(|| left.channel.cmp(&right.channel))
        });
        let versions = self
            .versions
            .into_iter()
            .map(|version| SearchVersion {
                package_version: version.version,
                channel: version.channel,
                package_family_names: package_family_names
                    .get(&version.manifest_rowid)
                    .cloned()
                    .unwrap_or_default(),
                product_codes: product_codes
                    .get(&version.manifest_rowid)
                    .cloned()
                    .unwrap_or_default(),
            })
            .collect();
        SearchPackage {
            package_identifier: self.package_identifier,
            package_name: if self.package_name.trim().is_empty() {
                "Unknown".to_owned()
            } else {
                self.package_name
            },
            publisher: if self.publisher.trim().is_empty() {
                "Unknown".to_owned()
            } else {
                self.publisher
            },
            versions,
        }
    }
}

#[derive(Clone, Copy)]
enum MapField {
    PackageFamilyName,
    ProductCode,
}

fn map_values_many(
    connection: &Connection,
    manifest_rowids: &[i64],
    field: MapField,
) -> Result<BTreeMap<i64, Vec<String>>, CatalogError> {
    let (select, order) = match field {
        MapField::PackageFamilyName => (
            "SELECT mapping.manifest, value_rows.pfn \
             FROM pfns_map AS mapping \
             JOIN pfns AS value_rows ON value_rows.rowid = mapping.pfn",
            "value_rows.pfn",
        ),
        MapField::ProductCode => (
            "SELECT mapping.manifest, value_rows.productcode \
             FROM productcodes_map AS mapping \
             JOIN productcodes AS value_rows ON value_rows.rowid = mapping.productcode",
            "value_rows.productcode",
        ),
    };
    let mut values = BTreeMap::<i64, Vec<String>>::new();
    for chunk in manifest_rowids.chunks(500) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "{select} WHERE mapping.manifest IN ({placeholders}) \
             ORDER BY mapping.manifest, {order}"
        );
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (manifest, value) = row?;
            values.entry(manifest).or_default().push(value);
        }
    }
    Ok(values)
}

fn validate_search_request(request: &SearchRequest) -> Result<(), CatalogError> {
    if request.maximum_results == 0 || request.maximum_results > 1_000 {
        return Err(CatalogError::InvalidQuery(
            "MaximumResults must be between 1 and 1000".to_owned(),
        ));
    }
    Ok(())
}

fn field_rowids(
    connection: &Connection,
    field: SearchField,
    term: &SearchTerm,
) -> Result<BTreeSet<i64>, CatalogError> {
    let mut parameters = Vec::new();
    let sql = match field {
        SearchField::PackageIdentifier => lookup_rowids_sql("ids", "id", term, &mut parameters),
        SearchField::PackageName => lookup_rowids_sql("names", "name", term, &mut parameters),
        SearchField::Moniker => lookup_rowids_sql("monikers", "moniker", term, &mut parameters),
        SearchField::Version => lookup_rowids_sql("versions", "version", term, &mut parameters),
        SearchField::Channel => lookup_rowids_sql("channels", "channel", term, &mut parameters),
        SearchField::Tag => map_rowids_sql("tags_map", "tags", "tag", "tag", term, &mut parameters),
        SearchField::Command => map_rowids_sql(
            "commands_map",
            "commands",
            "command",
            "command",
            term,
            &mut parameters,
        ),
        SearchField::PackageFamilyName => {
            map_rowids_sql("pfns_map", "pfns", "pfn", "pfn", term, &mut parameters)
        }
        SearchField::ProductCode => map_rowids_sql(
            "productcodes_map",
            "productcodes",
            "productcode",
            "productcode",
            term,
            &mut parameters,
        ),
        SearchField::UpgradeCode => map_rowids_sql(
            "upgradecodes_map",
            "upgradecodes",
            "upgradecode",
            "upgradecode",
            term,
            &mut parameters,
        ),
        SearchField::NormalizedName => map_rowids_sql(
            "norm_names_map",
            "norm_names",
            "norm_name",
            "norm_name",
            term,
            &mut parameters,
        ),
        SearchField::NormalizedPublisher => map_rowids_sql(
            "norm_publishers_map",
            "norm_publishers",
            "norm_publisher",
            "norm_publisher",
            term,
            &mut parameters,
        ),
        SearchField::NormalizedPackageNameAndPublisher => {
            let expression =
                "normalized_names.norm_name || ' ' || normalized_publishers.norm_publisher";
            let predicate = value_predicate(expression, term, &mut parameters);
            format!(
                "SELECT DISTINCT names_map.manifest \
                 FROM norm_names_map AS names_map \
                 JOIN norm_names AS normalized_names \
                   ON normalized_names.rowid = names_map.norm_name \
                 JOIN norm_publishers_map AS publishers_map \
                   ON publishers_map.manifest = names_map.manifest \
                 JOIN norm_publishers AS normalized_publishers \
                   ON normalized_publishers.rowid = publishers_map.norm_publisher \
                 WHERE {predicate}"
            )
        }
    };
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
        row.get::<_, i64>(0)
    })?;
    rows.collect::<Result<BTreeSet<_>, _>>().map_err(Into::into)
}

fn lookup_rowids_sql(
    table: &str,
    value_column: &str,
    term: &SearchTerm,
    parameters: &mut Vec<SqlValue>,
) -> String {
    let predicate = value_predicate(&format!("lookup.{value_column}"), term, parameters);
    format!(
        "SELECT manifest.rowid FROM manifest \
         JOIN {table} AS lookup ON lookup.rowid = manifest.{value_column} \
         WHERE {predicate}"
    )
}

fn map_rowids_sql(
    map_table: &str,
    value_table: &str,
    map_column: &str,
    value_column: &str,
    term: &SearchTerm,
    parameters: &mut Vec<SqlValue>,
) -> String {
    let predicate = value_predicate(&format!("lookup.{value_column}"), term, parameters);
    format!(
        "SELECT DISTINCT mapping.manifest FROM {map_table} AS mapping \
         JOIN {value_table} AS lookup ON lookup.rowid = mapping.{map_column} \
         WHERE {predicate}"
    )
}

fn value_predicate(column: &str, term: &SearchTerm, parameters: &mut Vec<SqlValue>) -> String {
    match term.match_type {
        MatchType::Exact => {
            let placeholder = bind_text(parameters, term.keyword.clone());
            format!("{column} = {placeholder}")
        }
        MatchType::CaseInsensitive => {
            let placeholder = bind_text(parameters, term.keyword.clone());
            format!("{column} = {placeholder} COLLATE NOCASE")
        }
        MatchType::StartsWith => {
            let placeholder = bind_text(parameters, format!("{}%", escape_like(&term.keyword)));
            format!("{column} COLLATE NOCASE LIKE {placeholder} ESCAPE '\\'")
        }
        MatchType::Substring | MatchType::Fuzzy | MatchType::FuzzySubstring => {
            let placeholder = bind_text(parameters, format!("%{}%", escape_like(&term.keyword)));
            format!("{column} COLLATE NOCASE LIKE {placeholder} ESCAPE '\\'")
        }
        MatchType::Wildcard => {
            let placeholder = bind_text(parameters, wildcard_like(&term.keyword));
            format!("{column} COLLATE NOCASE LIKE {placeholder} ESCAPE '\\'")
        }
    }
}

fn bind_text(parameters: &mut Vec<SqlValue>, value: String) -> String {
    parameters.push(SqlValue::Text(value));
    format!("?{}", parameters.len())
}

fn escape_like(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn wildcard_like(value: &str) -> String {
    let mut pattern = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '*' => pattern.push('%'),
            '?' => pattern.push('_'),
            '\\' | '%' | '_' => {
                pattern.push('\\');
                pattern.push(character);
            }
            other => pattern.push(other),
        }
    }
    pattern
}

fn manifest_directory(connection: &Connection, leaf: i64) -> Result<String, CatalogError> {
    let mut statement = connection.prepare(
        "WITH RECURSIVE chain(rowid, parent, pathpart) AS ( \
           SELECT rowid, parent, pathpart FROM pathparts WHERE rowid = ?1 \
           UNION ALL \
           SELECT parent.rowid, parent.parent, parent.pathpart \
           FROM pathparts AS parent \
           JOIN chain ON chain.parent = parent.rowid \
           WHERE chain.parent IS NOT NULL AND chain.parent != 0 \
         ) SELECT pathpart FROM chain",
    )?;
    let mut parts = statement
        .query_map([leaf], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    parts.reverse();
    if parts.first().is_none_or(|part| part != "manifests")
        || parts.len() < 4
        || !parts.last().is_some_and(|part| is_path_token(part))
    {
        return Err(CatalogError::InvalidData(
            "manifest pathparts chain has an unexpected shape".to_owned(),
        ));
    }
    if parts.iter().any(|part| !is_path_component(part)) {
        return Err(CatalogError::InvalidData(
            "manifest pathparts contains an unsafe component".to_owned(),
        ));
    }
    let leaf = parts.pop().expect("checked chain");
    let _ = leaf;
    parts.remove(0);
    Ok(parts.join("/"))
}

fn is_path_token(value: &str) -> bool {
    value.len() == 4 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_path_component(value: &str) -> bool {
    !value.is_empty()
        && !matches!(value, "." | "..")
        && !value
            .chars()
            .any(|character| matches!(character, '/' | '\\') || character.is_control())
}

pub(crate) fn validate_database(path: &Path) -> Result<CatalogSchema, CatalogError> {
    let connection = open_read_only(path)?;
    validate_schema(&connection)
}

fn open_read_only(path: &Path) -> Result<Connection, CatalogError> {
    let connection = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.execute_batch("PRAGMA query_only = ON;")?;
    Ok(connection)
}

fn validate_schema(connection: &Connection) -> Result<CatalogSchema, CatalogError> {
    for (table, required_columns) in REQUIRED_COLUMNS {
        let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
        let columns = statement
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        if columns.is_empty() {
            return Err(CatalogError::UnsupportedSchema(format!(
                "table `{table}` is missing"
            )));
        }
        for column in *required_columns {
            if !columns.contains(*column) {
                return Err(CatalogError::UnsupportedSchema(format!(
                    "table `{table}` is missing column `{column}`"
                )));
            }
        }
    }
    let major = metadata_value(connection, "majorVersion")?
        .parse::<u32>()
        .map_err(|_| {
            CatalogError::UnsupportedSchema("majorVersion is not an integer".to_owned())
        })?;
    let minor = metadata_value(connection, "minorVersion")?
        .parse::<u32>()
        .map_err(|_| {
            CatalogError::UnsupportedSchema("minorVersion is not an integer".to_owned())
        })?;
    if major != CURRENT_MAJOR_VERSION || minor < CURRENT_MINOR_VERSION {
        return Err(CatalogError::UnsupportedSchema(format!(
            "version {major}.{minor} is not supported"
        )));
    }
    let database_identifier = metadata_value(connection, "databaseIdentifier")?;
    Ok(CatalogSchema {
        major_version: major,
        minor_version: minor,
        database_identifier,
    })
}

fn metadata_value(connection: &Connection, name: &str) -> Result<String, CatalogError> {
    connection
        .query_row(
            "SELECT value FROM metadata WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            CatalogError::UnsupportedSchema(format!("metadata value `{name}` is missing"))
        })
}

pub(crate) fn compare_winget_versions(left: &str, right: &str) -> Ordering {
    match (numeric_version(left), numeric_version(right)) {
        (Some(left), Some(right)) => compare_numeric_versions(&left, &right),
        _ => compare_natural_versions(left, right),
    }
}

fn numeric_version(value: &str) -> Option<Vec<&str>> {
    let parts = value.split('.').collect::<Vec<_>>();
    if parts.is_empty()
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    Some(parts)
}

fn compare_numeric_versions(left: &[&str], right: &[&str]) -> Ordering {
    for index in 0..left.len().max(right.len()) {
        let left = left
            .get(index)
            .copied()
            .unwrap_or("0")
            .trim_start_matches('0');
        let right = right
            .get(index)
            .copied()
            .unwrap_or("0")
            .trim_start_matches('0');
        let order = left.len().cmp(&right.len()).then_with(|| left.cmp(right));
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

fn compare_natural_versions(left: &str, right: &str) -> Ordering {
    let left = natural_tokens(left);
    let right = natural_tokens(right);
    for (left, right) in left.iter().zip(&right) {
        let order = match (left, right) {
            (NaturalToken::Number(left), NaturalToken::Number(right)) => left
                .trim_start_matches('0')
                .len()
                .cmp(&right.trim_start_matches('0').len())
                .then_with(|| {
                    left.trim_start_matches('0')
                        .cmp(right.trim_start_matches('0'))
                }),
            (NaturalToken::Text(left), NaturalToken::Text(right)) => {
                left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase())
            }
            (NaturalToken::Number(_), NaturalToken::Text(_)) => Ordering::Less,
            (NaturalToken::Text(_), NaturalToken::Number(_)) => Ordering::Greater,
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len()).then_with(|| left.cmp(&right))
}

#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum NaturalToken<'a> {
    Number(&'a str),
    Text(&'a str),
}

fn natural_tokens(value: &str) -> Vec<NaturalToken<'_>> {
    let bytes = value.as_bytes();
    let mut tokens = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let numeric = bytes[start].is_ascii_digit();
        let mut end = start + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() == numeric {
            end += 1;
        }
        let token = &value[start..end];
        tokens.push(if numeric {
            NaturalToken::Number(token)
        } else {
            NaturalToken::Text(token)
        });
        start = end;
    }
    tokens
}

#[cfg(test)]
pub(crate) fn create_test_catalog(path: &Path) {
    use rusqlite::Connection;

    let connection = Connection::open(path).expect("catalog database");
    connection
        .execute_batch(
            "
            CREATE TABLE metadata(name TEXT PRIMARY KEY, value TEXT);
            CREATE TABLE manifest(
              rowid INTEGER PRIMARY KEY, id INTEGER NOT NULL,
              name INTEGER NOT NULL, moniker INTEGER NOT NULL,
              version INTEGER NOT NULL, channel INTEGER NOT NULL,
              pathpart INTEGER NOT NULL, hash BLOB
            );
            CREATE TABLE pathparts(rowid INTEGER PRIMARY KEY, parent INTEGER, pathpart TEXT NOT NULL);
            CREATE TABLE ids(rowid INTEGER PRIMARY KEY, id TEXT);
            CREATE TABLE names(rowid INTEGER PRIMARY KEY, name TEXT);
            CREATE TABLE monikers(rowid INTEGER PRIMARY KEY, moniker TEXT);
            CREATE TABLE versions(rowid INTEGER PRIMARY KEY, version TEXT);
            CREATE TABLE channels(rowid INTEGER PRIMARY KEY, channel TEXT);
            CREATE TABLE norm_names(rowid INTEGER PRIMARY KEY, norm_name TEXT);
            CREATE TABLE norm_names_map(manifest INTEGER NOT NULL, norm_name INTEGER NOT NULL);
            CREATE TABLE norm_publishers(rowid INTEGER PRIMARY KEY, norm_publisher TEXT);
            CREATE TABLE norm_publishers_map(manifest INTEGER NOT NULL, norm_publisher INTEGER NOT NULL);
            CREATE TABLE tags(rowid INTEGER PRIMARY KEY, tag TEXT);
            CREATE TABLE tags_map(manifest INTEGER NOT NULL, tag INTEGER NOT NULL);
            CREATE TABLE commands(rowid INTEGER PRIMARY KEY, command TEXT);
            CREATE TABLE commands_map(manifest INTEGER NOT NULL, command INTEGER NOT NULL);
            CREATE TABLE productcodes(rowid INTEGER PRIMARY KEY, productcode TEXT);
            CREATE TABLE productcodes_map(manifest INTEGER NOT NULL, productcode INTEGER NOT NULL);
            CREATE TABLE upgradecodes(rowid INTEGER PRIMARY KEY, upgradecode TEXT);
            CREATE TABLE upgradecodes_map(manifest INTEGER NOT NULL, upgradecode INTEGER NOT NULL);
            CREATE TABLE pfns(rowid INTEGER PRIMARY KEY, pfn TEXT);
            CREATE TABLE pfns_map(manifest INTEGER NOT NULL, pfn INTEGER NOT NULL);
            ",
        )
        .expect("schema");
    for (name, value) in [
        ("majorVersion", "1"),
        ("minorVersion", "7"),
        ("databaseIdentifier", "{TEST}"),
    ] {
        connection
            .execute(
                "INSERT INTO metadata(name, value) VALUES (?1, ?2)",
                [name, value],
            )
            .expect("metadata");
    }
    connection
        .execute_batch(
            "
            INSERT INTO ids(rowid, id) VALUES (1, 'Vendor.Tool');
            INSERT INTO names(rowid, name) VALUES (1, 'Tool');
            INSERT INTO monikers(rowid, moniker) VALUES (1, 'tool');
            INSERT INTO versions(rowid, version) VALUES (1, '9.0'), (2, '10.0');
            INSERT INTO channels(rowid, channel) VALUES (1, ''), (2, 'beta');
            INSERT INTO norm_names(rowid, norm_name) VALUES (1, 'tool');
            INSERT INTO norm_publishers(rowid, norm_publisher) VALUES (1, 'vendor');
            INSERT INTO tags(rowid, tag) VALUES (1, 'utility');
            INSERT INTO commands(rowid, command) VALUES (1, 'tool');
            INSERT INTO productcodes(rowid, productcode) VALUES (1, '{PRODUCT}');
            INSERT INTO pfns(rowid, pfn) VALUES (1, 'Vendor.Tool_123');
            INSERT INTO pathparts(rowid, parent, pathpart) VALUES
              (1, NULL, 'manifests'),
              (2, 1, 'V'),
              (3, 2, 'Vendor'),
              (4, 3, 'Tool'),
              (5, 4, '9.0'),
              (6, 5, 'aaaa'),
              (7, 4, '10.0'),
              (8, 7, 'bbbb');
            INSERT INTO manifest(rowid, id, name, moniker, version, channel, pathpart, hash) VALUES
              (1, 1, 1, 1, 1, 1, 6, zeroblob(32)),
              (2, 1, 1, 1, 2, 2, 8, zeroblob(32));
            INSERT INTO norm_names_map(manifest, norm_name) VALUES (1, 1), (2, 1);
            INSERT INTO norm_publishers_map(manifest, norm_publisher) VALUES (1, 1), (2, 1);
            INSERT INTO tags_map(manifest, tag) VALUES (1, 1), (2, 1);
            INSERT INTO commands_map(manifest, command) VALUES (1, 1), (2, 1);
            INSERT INTO productcodes_map(manifest, productcode) VALUES (1, 1), (2, 1);
            INSERT INTO pfns_map(manifest, pfn) VALUES (1, 1), (2, 1);
            ",
        )
        .expect("fixture");
}

#[cfg(test)]
mod tests {
    use std::{cmp::Ordering, fs, path::Path};

    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::{
        Catalog, CatalogError, ManifestLocationQuery, MatchType, SearchField, SearchFilter,
        SearchRequest, SearchTerm, compare_winget_versions,
    };

    fn database(path: &Path) {
        super::create_test_catalog(path);
    }

    fn term(keyword: &str, match_type: MatchType) -> SearchTerm {
        SearchTerm {
            keyword: keyword.to_owned(),
            match_type,
        }
    }

    #[test]
    fn validates_schema_and_orders_numeric_versions_not_lexically() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        database(&path);
        let catalog = Catalog::open(&path).expect("catalog");
        let page = catalog
            .search(
                &SearchRequest {
                    query: Some(term("tool", MatchType::FuzzySubstring)),
                    filters: vec![],
                    inclusions: vec![],
                    maximum_results: 10,
                    fetch_all_manifests: false,
                },
                0,
            )
            .expect("search");

        assert_eq!(page.packages.len(), 1);
        assert_eq!(
            page.packages[0]
                .versions
                .iter()
                .map(|version| version.package_version.as_str())
                .collect::<Vec<_>>(),
            ["10.0", "9.0"]
        );
        assert_eq!(page.packages[0].publisher, "vendor");
        assert_eq!(compare_winget_versions("10.0", "9.0"), Ordering::Greater);
    }

    #[test]
    fn filters_by_tag_and_returns_a_deterministic_next_offset() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        database(&path);
        let catalog = Catalog::open(&path).expect("catalog");
        let page = catalog
            .search(
                &SearchRequest {
                    query: None,
                    filters: vec![SearchFilter {
                        field: SearchField::Tag,
                        request: term("utility", MatchType::Exact),
                    }],
                    inclusions: vec![],
                    maximum_results: 1,
                    fetch_all_manifests: false,
                },
                0,
            )
            .expect("search");
        assert_eq!(page.packages.len(), 1);
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn unfiltered_search_returns_map_values_and_handles_an_offset_past_the_end() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        database(&path);
        let catalog = Catalog::open(&path).expect("catalog");
        let request = SearchRequest {
            query: None,
            filters: vec![],
            inclusions: vec![],
            maximum_results: 10,
            fetch_all_manifests: true,
        };
        let page = catalog.search(&request, 0).expect("unfiltered page");

        assert_eq!(page.packages.len(), 1);
        assert_eq!(page.packages[0].package_identifier, "Vendor.Tool");
        assert_eq!(page.packages[0].versions.len(), 2);
        for version in &page.packages[0].versions {
            assert_eq!(version.package_family_names, ["Vendor.Tool_123"]);
            assert_eq!(version.product_codes, ["{PRODUCT}"]);
        }
        let beyond = catalog.search(&request, 5).expect("past the end");
        assert!(beyond.packages.is_empty());
        assert_eq!(beyond.next_offset, None);
    }

    #[test]
    fn resolves_manifest_directory_without_the_internal_leaf() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        database(&path);
        let catalog = Catalog::open(&path).expect("catalog");
        let locations = catalog
            .manifest_locations(&ManifestLocationQuery {
                package_identifier: "Vendor.Tool".to_owned(),
                version: Some("10.0".to_owned()),
                channel: Some("beta".to_owned()),
            })
            .expect("locations");

        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].relative_directory, "V/Vendor/Tool/10.0");
    }

    #[test]
    fn accepts_a_version_directory_whose_zeros_differ_from_the_version() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        database(&path);
        let connection = Connection::open(&path).expect("database");
        connection
            .execute(
                "UPDATE pathparts SET pathpart = '10.000' WHERE rowid = 7",
                [],
            )
            .expect("fixture update");
        drop(connection);
        let catalog = Catalog::open(&path).expect("catalog");
        let locations = catalog
            .manifest_locations(&ManifestLocationQuery {
                package_identifier: "Vendor.Tool".to_owned(),
                version: Some("10.0".to_owned()),
                channel: Some("beta".to_owned()),
            })
            .expect("locations");

        assert_eq!(locations.len(), 1);
        assert_eq!(locations[0].relative_directory, "V/Vendor/Tool/10.000");
    }

    #[test]
    fn rejects_an_unsupported_schema() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        let connection = Connection::open(&path).expect("database");
        connection
            .execute("CREATE TABLE metadata(name TEXT, value TEXT)", [])
            .expect("table");
        connection
            .execute(
                "INSERT INTO metadata(name, value) VALUES ('majorVersion', '1')",
                [],
            )
            .expect("metadata");
        drop(connection);

        assert!(matches!(
            Catalog::open(&path),
            Err(CatalogError::UnsupportedSchema(_))
        ));
    }

    #[test]
    fn test_database_never_modifies_rows_during_search() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("index.db");
        database(&path);
        let before = fs::read(&path).expect("database bytes");
        let catalog = Catalog::open(&path).expect("catalog");
        catalog
            .search(
                &SearchRequest {
                    query: None,
                    filters: vec![SearchFilter {
                        field: SearchField::PackageIdentifier,
                        request: term("Vendor.Tool", MatchType::CaseInsensitive),
                    }],
                    inclusions: vec![],
                    maximum_results: 10,
                    fetch_all_manifests: false,
                },
                0,
            )
            .expect("search");
        assert_eq!(fs::read(&path).expect("database bytes"), before);
    }
}
