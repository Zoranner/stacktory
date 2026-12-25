use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};
use url::Url;

use super::catalog::ManifestLocation;
use crate::ecosystems::winget::{
    WingetError,
    manifest::{InstallerUrlPolicy, RewrittenManifest, rewrite_manifest_with_policy},
    path::{is_safe_package_id, is_safe_version},
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ManifestQuery {
    pub(crate) version: Option<String>,
    pub(crate) channel: Option<String>,
    pub(crate) market: Option<String>,
}

pub(crate) fn parse_manifest_query(query: Option<&str>) -> Result<ManifestQuery, WingetError> {
    let Some(query) = query else {
        return Ok(ManifestQuery::default());
    };
    let mut parsed = ManifestQuery::default();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if value.is_empty() {
            return Err(WingetError::InvalidRequest(format!(
                "query parameter `{key}` is empty"
            )));
        }
        let target = if key.eq_ignore_ascii_case("Version") {
            &mut parsed.version
        } else if key.eq_ignore_ascii_case("Channel") {
            &mut parsed.channel
        } else if key.eq_ignore_ascii_case("Market") {
            &mut parsed.market
        } else {
            return Err(WingetError::InvalidRequest(format!(
                "query parameter `{key}` is not supported"
            )));
        };
        if target.replace(value.into_owned()).is_some() {
            return Err(WingetError::InvalidRequest(format!(
                "query parameter `{key}` is repeated"
            )));
        }
    }
    if parsed
        .version
        .as_deref()
        .is_some_and(|version| !is_safe_version(version))
    {
        return Err(WingetError::InvalidRequest(
            "Version is not a safe package version".to_owned(),
        ));
    }
    Ok(parsed)
}

pub(crate) fn render_index_manifest(
    manifests_root: &Path,
    package_id: &str,
    locations: &[ManifestLocation],
    request_query: Option<&str>,
    entry_name: &str,
    base_url: &Url,
) -> Result<RewrittenManifest, WingetError> {
    let parsed_query = parse_manifest_query(request_query)?;
    if locations.is_empty() {
        return Err(match parsed_query.version {
            Some(version) => WingetError::VersionNotFound {
                package_id: package_id.to_owned(),
                version,
            },
            None => WingetError::PackageNotFound(package_id.to_owned()),
        });
    }
    let mut versions = Vec::with_capacity(locations.len());
    for location in locations {
        versions.push(build_version(
            manifests_root,
            location,
            parsed_query.market.as_deref(),
        )?);
    }
    let document = serde_json::json!({
        "Data": {
            "PackageIdentifier": package_id,
            "Versions": versions,
        }
    });
    let serialized = serde_json::to_vec(&document)?;
    rewrite_manifest_with_policy(
        &serialized,
        entry_name,
        package_id,
        request_query,
        InstallerUrlPolicy::PublicHttps,
        base_url,
    )
}

fn build_version(
    manifests_root: &Path,
    location: &ManifestLocation,
    market: Option<&str>,
) -> Result<Value, WingetError> {
    if !is_safe_package_id(&location.package_identifier)
        || !is_safe_version(&location.version)
        || location
            .relative_directory
            .split('/')
            .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        return Err(WingetError::InvalidManifest(
            "catalog manifest location is not safe".to_owned(),
        ));
    }
    let directory = manifests_root.join(&location.relative_directory);
    let package_id = location.package_identifier.as_str();
    let version_path = directory.join(format!("{package_id}.yaml"));
    let installer_path = directory.join(format!("{package_id}.installer.yaml"));
    let mut version = read_yaml_object(&version_path)?;
    validate_manifest_identity(&version, package_id, &location.version, &["version"])?;
    let mut installer = read_yaml_object(&installer_path)?;
    validate_manifest_identity(&installer, package_id, &location.version, &["installer"])?;

    let default_locale_value = version.remove("DefaultLocale");
    let mut default_locales = Vec::new();
    let mut other_locales = Vec::new();
    for path in locale_manifest_paths(&directory, package_id)? {
        let mut locale = read_yaml_object(&path)?;
        validate_manifest_identity(&locale, package_id, &location.version, &[])?;
        let manifest_type = locale
            .remove("ManifestType")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        strip_manifest_identity(&mut locale);
        if manifest_type.eq_ignore_ascii_case("defaultLocale") {
            default_locales.push(locale);
        } else if manifest_type.eq_ignore_ascii_case("locale") {
            other_locales.push(locale);
        } else {
            return Err(WingetError::InvalidManifest(format!(
                "locale manifest `{}` has an unsupported ManifestType",
                path.display()
            )));
        }
    }

    let default_locale = match default_locale_value {
        Some(Value::Object(locale)) => {
            let mut locale = locale;
            strip_manifest_identity(&mut locale);
            locale
        }
        Some(Value::String(locale)) => {
            let position = default_locales
                .iter()
                .position(|candidate| {
                    candidate
                        .get("PackageLocale")
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case(&locale))
                })
                .ok_or_else(|| {
                    WingetError::InvalidManifest(format!(
                        "default locale `{locale}` manifest is missing"
                    ))
                })?;
            default_locales.remove(position)
        }
        None | Some(Value::Null) => {
            if default_locales.is_empty() {
                return Err(WingetError::InvalidManifest(
                    "DefaultLocale is missing".to_owned(),
                ));
            }
            let position = market
                .and_then(|market| {
                    default_locales.iter().position(|candidate| {
                        candidate
                            .get("PackageLocale")
                            .and_then(Value::as_str)
                            .is_some_and(|locale| locale_matches_market(locale, market))
                    })
                })
                .unwrap_or(0);
            default_locales.remove(position)
        }
        Some(_) => {
            return Err(WingetError::InvalidManifest(
                "DefaultLocale is neither a locale name nor an object".to_owned(),
            ));
        }
    };
    validate_default_locale(&default_locale)?;
    default_locales.extend(other_locales);
    for locale in &mut default_locales {
        validate_locale(locale)?;
    }

    strip_manifest_identity(&mut version);
    strip_manifest_identity(&mut installer);
    let installers = installer
        .remove("Installers")
        .and_then(|value| value.as_array().cloned())
        .filter(|installers| !installers.is_empty())
        .ok_or_else(|| {
            WingetError::InvalidManifest(format!(
                "Installers is missing for version `{}`",
                location.version
            ))
        })?;

    const VERSION_ONLY_FIELDS: &[&str] =
        &["Channel", "ReleaseDate", "ReleaseNotes", "ReleaseNotesUrl"];
    let installer_defaults = installer.clone();
    let mut merged_installers = Vec::with_capacity(installers.len());
    for installer in installers {
        let mut installer = installer
            .as_object()
            .cloned()
            .ok_or_else(|| WingetError::InvalidManifest("installer is not an object".to_owned()))?;
        for (key, value) in &installer_defaults {
            if !VERSION_ONLY_FIELDS.contains(&key.as_str()) && !installer.contains_key(key) {
                installer.insert(key.clone(), value.clone());
            }
        }
        validate_installer(&installer)?;
        merged_installers.push(Value::Object(installer));
    }

    let channel = if location.channel.trim().is_empty() {
        installer
            .get("Channel")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    } else {
        location.channel.clone()
    };
    for (key, value) in installer_defaults {
        version.entry(key).or_insert(value);
    }
    version.insert(
        "PackageVersion".to_owned(),
        Value::String(location.version.clone()),
    );
    if !channel.trim().is_empty() {
        version.insert("Channel".to_owned(), Value::String(channel));
    } else {
        version.remove("Channel");
    }
    version.insert("DefaultLocale".to_owned(), Value::Object(default_locale));
    if !default_locales.is_empty() {
        version.insert(
            "Locales".to_owned(),
            Value::Array(default_locales.into_iter().map(Value::Object).collect()),
        );
    }
    version.insert("Installers".to_owned(), Value::Array(merged_installers));
    Ok(Value::Object(version))
}

fn locale_manifest_paths(directory: &Path, package_id: &str) -> Result<Vec<PathBuf>, WingetError> {
    let prefix = format!("{package_id}.locale.");
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".yaml") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn read_yaml_object(path: &Path) -> Result<Map<String, Value>, WingetError> {
    let source = fs::read_to_string(path)
        .map_err(|error| WingetError::InvalidManifest(format!("{}: {error}", path.display())))?;
    let value: serde_yaml_ng::Value = serde_yaml_ng::from_str(&source)
        .map_err(|error| WingetError::InvalidManifest(format!("{}: {error}", path.display())))?;
    let value = serde_json::to_value(value)
        .map_err(|error| WingetError::InvalidManifest(format!("{}: {error}", path.display())))?;
    let mut object = value.as_object().cloned().ok_or_else(|| {
        WingetError::InvalidManifest(format!("{} is not a YAML object", path.display()))
    })?;
    coerce_known_string_fields(&mut object);
    Ok(object)
}

fn coerce_known_string_fields(object: &mut Map<String, Value>) {
    const STRING_FIELDS: &[&str] = &[
        "Architecture",
        "Channel",
        "InstallerLocale",
        "InstallerSha256",
        "InstallerType",
        "InstallerUrl",
        "ManifestType",
        "ManifestVersion",
        "PackageFamilyName",
        "PackageIdentifier",
        "PackageLocale",
        "PackageVersion",
        "ProductCode",
        "Scope",
        "UpgradeCode",
    ];
    for field in STRING_FIELDS {
        let Some(value) = object.get_mut(*field) else {
            continue;
        };
        match value {
            Value::Number(number) => *value = Value::String(number.to_string()),
            Value::Bool(boolean) => *value = Value::String(boolean.to_string()),
            _ => {}
        }
    }
    if let Some(Value::Object(locale)) = object.get_mut("DefaultLocale") {
        coerce_known_string_fields(locale);
    }
    if let Some(Value::Array(installers)) = object.get_mut("Installers") {
        for installer in installers {
            if let Value::Object(installer) = installer {
                coerce_known_string_fields(installer);
            }
        }
    }
}

fn validate_manifest_identity(
    manifest: &Map<String, Value>,
    package_id: &str,
    version: &str,
    manifest_types: &[&str],
) -> Result<(), WingetError> {
    let actual_id = manifest
        .get("PackageIdentifier")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| WingetError::InvalidManifest("PackageIdentifier is missing".to_owned()))?;
    if !actual_id.eq_ignore_ascii_case(package_id) {
        return Err(WingetError::InvalidManifest(
            "PackageIdentifier does not match the selected manifest directory".to_owned(),
        ));
    }
    let actual_version = manifest
        .get("PackageVersion")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| WingetError::InvalidManifest("PackageVersion is missing".to_owned()))?;
    if !actual_version.eq_ignore_ascii_case(version) {
        return Err(WingetError::InvalidManifest(
            "PackageVersion does not match the selected manifest directory".to_owned(),
        ));
    }
    let actual_type = manifest
        .get("ManifestType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !manifest_types.is_empty()
        && !manifest_types
            .iter()
            .any(|expected| actual_type.eq_ignore_ascii_case(expected))
    {
        return Err(WingetError::InvalidManifest(format!(
            "ManifestType `{actual_type}` does not match the manifest filename"
        )));
    }
    Ok(())
}

fn strip_manifest_identity(manifest: &mut Map<String, Value>) {
    for key in [
        "PackageIdentifier",
        "PackageVersion",
        "ManifestType",
        "ManifestVersion",
    ] {
        manifest.remove(key);
    }
}

fn validate_default_locale(locale: &Map<String, Value>) -> Result<(), WingetError> {
    for field in [
        "PackageLocale",
        "PackageName",
        "Publisher",
        "ShortDescription",
    ] {
        if !locale
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(WingetError::InvalidManifest(format!(
                "DefaultLocale.{field} is missing"
            )));
        }
    }
    Ok(())
}

fn validate_locale(locale: &Map<String, Value>) -> Result<(), WingetError> {
    if !locale
        .get("PackageLocale")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Err(WingetError::InvalidManifest(
            "locale PackageLocale is missing".to_owned(),
        ));
    }
    Ok(())
}

fn validate_installer(installer: &Map<String, Value>) -> Result<(), WingetError> {
    for field in [
        "InstallerUrl",
        "InstallerSha256",
        "InstallerType",
        "Architecture",
    ] {
        if !installer
            .get(field)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(WingetError::InvalidManifest(format!(
                "installer {field} is missing"
            )));
        }
    }
    Ok(())
}

fn locale_matches_market(locale: &str, market: &str) -> bool {
    locale.eq_ignore_ascii_case(market)
        || locale
            .rsplit_once('-')
            .is_some_and(|(_, region)| region.eq_ignore_ascii_case(market))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;
    use url::Url;

    use super::{parse_manifest_query, render_index_manifest};
    use crate::ecosystems::winget::index::catalog::ManifestLocation;

    #[test]
    fn rejects_unknown_or_repeated_manifest_query_parameters() {
        assert!(parse_manifest_query(Some("Version=1&Locale=en")).is_err());
        assert!(parse_manifest_query(Some("Version=1&Version=2")).is_err());
        let parsed =
            parse_manifest_query(Some("Version=1.2.3&Channel=beta&Market=US")).expect("query");
        assert_eq!(parsed.version.as_deref(), Some("1.2.3"));
        assert_eq!(parsed.channel.as_deref(), Some("beta"));
        assert_eq!(parsed.market.as_deref(), Some("US"));
    }

    #[test]
    fn merges_real_manifest_shapes_and_sanitizes_installer_urls() {
        let directory = tempdir().expect("temporary directory");
        let package_dir = directory.path().join("manifests/a/Example");
        fs::create_dir_all(&package_dir).expect("package directory");
        fs::write(
            package_dir.join("Example.App.yaml"),
            "PackageIdentifier: Example.App\nPackageVersion: 1.2.3\nDefaultLocale: en-US\nManifestType: version\nManifestVersion: 1.10.0\n",
        )
        .expect("version manifest");
        fs::write(
            package_dir.join("Example.App.installer.yaml"),
            "PackageIdentifier: Example.App\nPackageVersion: 1.2.3\nInstallerType: wix\nScope: machine\nInstallers:\n- Architecture: x64\n  InstallerUrl: https://downloads.example.com/app.msi\n  InstallerSha256: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\nManifestType: installer\nManifestVersion: 1.10.0\n",
        )
        .expect("installer manifest");
        fs::write(
            package_dir.join("Example.App.locale.en-US.yaml"),
            "PackageIdentifier: Example.App\nPackageVersion: 1.2.3\nPackageLocale: en-US\nPublisher: Example\nPackageName: Example App\nShortDescription: Example application\nManifestType: defaultLocale\nManifestVersion: 1.10.0\n",
        )
        .expect("locale manifest");
        let location = ManifestLocation {
            package_identifier: "Example.App".to_owned(),
            version: "1.2.3".to_owned(),
            channel: String::new(),
            relative_directory: "a/Example".to_owned(),
        };
        let manifest = render_index_manifest(
            &directory.path().join("manifests"),
            "Example.App",
            &[location],
            Some("Version=1.2.3"),
            "local",
            &Url::parse("https://pkg.example.test").expect("base URL"),
        )
        .expect("rendered manifest");
        let value: serde_json::Value =
            serde_json::from_slice(&manifest.body).expect("manifest JSON");
        let version = &value["Data"]["Versions"][0];
        assert_eq!(version["DefaultLocale"]["PackageName"], "Example App");
        assert_eq!(version["Installers"][0]["InstallerType"], "wix");
        assert_eq!(version["Installers"][0]["Scope"], "machine");
        assert!(
            version["Installers"][0]["InstallerUrl"]
                .as_str()
                .expect("installer URL")
                .starts_with("https://pkg.example.test/mirror/winget/local/installers/")
        );
        assert_eq!(manifest.installers.len(), 1);
    }
}
