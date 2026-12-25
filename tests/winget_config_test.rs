use stacktory::{Config, ConfigError};

const BASE: &str = r#"
[server]
address = "127.0.0.1"
port = 18761
public_url = "http://127.0.0.1:18761"

[storage]
data_dir = "./var/stacktory"

[rustup]
refresh_interval_secs = 3600
channels = ["stable"]

[[rustup.sources]]
name = "official"
type = "proxy"
base_url = "https://static.rust-lang.org"
"#;

const WINGET: &str = r#"
[winget]

[[winget.sources]]
name = "internal"
type = "proxy"
base_url = "https://winget.example/api"
installer_hosts = ["github.com", "objects.githubusercontent.com", "127.0.0.1:18080"]

[[winget.sources]]
name = "group"
type = "group"
members = ["internal"]
"#;

const WINGET_INDEX: &str = r#"
[winget]
refresh_interval_secs = 120

[[winget.sources]]
name = "local"
type = "index"
base_url = "https://cdn.winget.microsoft.com/cache"
"#;

#[test]
fn parses_winget_sources_with_a_proxy_installer_allowlist() {
    let config = Config::from_toml(&(BASE.to_owned() + WINGET)).expect("Winget configuration");
    let winget = config.winget.expect("Winget config");

    assert_eq!(
        winget
            .installer_hosts
            .get("internal")
            .expect("installer hosts")
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "127.0.0.1:18080",
            "github.com",
            "objects.githubusercontent.com"
        ]
    );
    assert!(!winget.installer_hosts.contains_key("group"));
    assert_eq!(winget.refresh_interval_secs, 86_400);
    assert_eq!(
        winget
            .sources
            .proxy_members("group")
            .expect("group members")
            .iter()
            .map(|source| source.name.as_str())
            .collect::<Vec<_>>(),
        ["internal"]
    );
}

#[test]
fn winget_proxy_requires_an_installer_allowlist() {
    let configuration = (BASE.to_owned() + WINGET).replace(
        "installer_hosts = [\"github.com\", \"objects.githubusercontent.com\", \"127.0.0.1:18080\"]",
        "",
    );
    let error = Config::from_toml(&configuration).expect_err("missing allowlist");
    assert!(
        matches!(error, ConfigError::WingetInstallerHostsMissing(ref name) if name == "internal")
    );
}

#[test]
fn winget_group_rejects_installer_hosts() {
    let configuration = (BASE.to_owned() + WINGET).replace(
        "type = \"group\"\nmembers = [\"internal\"]",
        "type = \"group\"\ninstaller_hosts = [\"github.com\"]\nmembers = [\"internal\"]",
    );
    let error = Config::from_toml(&configuration).expect_err("group allowlist");
    assert!(
        matches!(error, ConfigError::WingetGroupWithInstallerHosts(ref name) if name == "group")
    );
}

#[test]
fn winget_installer_host_accepts_only_host_or_host_port() {
    for entry in [
        "https://github.com",
        "github.com/path",
        "*.github.com",
        "github.com?x=1",
        "github.com:0",
    ] {
        let configuration = (BASE.to_owned() + WINGET)
            .replace("installer_hosts = [\"github.com\", \"objects.githubusercontent.com\", \"127.0.0.1:18080\"]", &format!("installer_hosts = [\"{entry}\"]"));
        let error = Config::from_toml(&configuration).expect_err("invalid installer host");
        assert!(
            matches!(error, ConfigError::InvalidWingetInstallerHost(ref name, _) if name == "internal"),
            "{entry}"
        );
    }
}

#[test]
fn winget_source_rejects_unknown_fields() {
    let configuration = (BASE.to_owned() + WINGET).replace(
        "base_url = \"https://winget.example/api\"",
        "base_url = \"https://winget.example/api\"\ninstaller_origin = [\"github.com\"]",
    );
    assert!(Config::from_toml(&configuration).is_err());
}

#[test]
fn parses_a_winget_index_source_and_refresh_interval() {
    let config =
        Config::from_toml(&(BASE.to_owned() + WINGET_INDEX)).expect("Winget index configuration");
    let winget = config.winget.expect("Winget config");

    assert!(winget.sources.get("local").is_some());
    assert_eq!(winget.refresh_interval_secs, 120);
}

#[test]
fn winget_index_rejects_methods_and_fields_owned_by_other_source_types() {
    let with_installer_hosts = (BASE.to_owned() + WINGET_INDEX).replace(
        "base_url =",
        "installer_hosts = [\"github.com\"]\nbase_url =",
    );
    let with_members = (BASE.to_owned() + WINGET_INDEX)
        .replace("base_url =", "members = [\"internal\"]\nbase_url =");
    let with_http = (BASE.to_owned() + WINGET_INDEX).replace(
        "https://cdn.winget.microsoft.com/cache",
        "http://winget.example/cache",
    );

    for configuration in [with_installer_hosts, with_members, with_http] {
        assert!(Config::from_toml(&configuration).is_err());
    }
}

#[test]
fn winget_index_cannot_be_a_group_member() {
    let configuration = BASE.to_owned()
        + WINGET_INDEX
        + r#"
[[winget.sources]]
name = "group"
type = "group"
members = ["local"]
"#;

    assert!(Config::from_toml(&configuration).is_err());
}

#[test]
fn winget_refresh_interval_must_be_positive() {
    let configuration = (BASE.to_owned() + WINGET_INDEX)
        .replace("refresh_interval_secs = 120", "refresh_interval_secs = 0");

    assert!(Config::from_toml(&configuration).is_err());
}
