use stacktory::ecosystems::cargo::{
    CargoIndexError, parse_index_lines, parse_registry_config, render_download_url,
    render_download_url_for_source, rewrite_crate_download_url, rewrite_index_lines, sparse_prefix,
};
use url::Url;

#[test]
fn parses_json_lines_index_and_keeps_checksums() {
    let source = concat!(
        r#"{"name":"serde","vers":"1.0.0","deps":[],"cksum":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","features":{},"yanked":false}"#,
        "\n",
        r#"{"name":"serde","vers":"1.0.1","deps":[],"cksum":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","features":{},"yanked":false}"#,
        "\n"
    );

    let records = parse_index_lines(source).expect("index records");

    assert_eq!(records.len(), 2);
    assert_eq!(records[0].name, "serde");
    assert_eq!(
        records[1].checksum,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );
}

#[test]
fn rejects_index_record_without_sha256_checksum() {
    let error = parse_index_lines(
        r#"{"name":"serde","vers":"1.0.0","deps":[],"features":{},"yanked":false}"#,
    )
    .expect_err("checksum is required");

    assert!(matches!(error, CargoIndexError::MissingChecksum { .. }));
}

#[test]
fn preserves_case_in_a_valid_index_record_name() {
    let source = r#"{"name":"Serde","vers":"1.0.0","deps":[],"cksum":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","features":{},"yanked":false}"#;

    let records = parse_index_lines(source).expect("case-preserving record");

    assert_eq!(records[0].name, "Serde");
}

#[test]
fn rejects_non_semver_index_versions() {
    for version in ["abc", "1..0"] {
        let source = format!(
            r#"{{"name":"serde","vers":"{version}","deps":[],"cksum":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","features":{{}},"yanked":false}}"#
        );

        assert!(
            parse_index_lines(&source).is_err(),
            "version should be rejected: {version}"
        );
    }
}

#[test]
fn accepts_semver_prerelease_and_build_metadata() {
    let source = r#"{"name":"serde","vers":"1.0.0-alpha.1+build.5","deps":[],"cksum":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","features":{},"yanked":false}"#;

    let records = parse_index_lines(source).expect("semver record");

    assert_eq!(records[0].version, "1.0.0-alpha.1+build.5");
}

#[test]
fn expands_all_supported_download_markers() {
    let config = parse_registry_config(
        br#"{"dl":"https://download.example/{prefix}/{crate}/{version}/{lowerprefix}/{sha256-checksum}"}"#,
    )
    .expect("registry config");

    let url = render_download_url(
        &config.dl,
        "Serde",
        "1.0.0-alpha.1+build.5",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    )
    .expect("download URL");

    assert_eq!(
        url.as_str(),
        "https://download.example/Se/rd/Serde/1.0.0-alpha.1+build.5/se/rd/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
}

#[test]
fn parses_optional_registry_api_base() {
    let config = parse_registry_config(
        br#"{"dl":"https://download.example/{crate}/{version}","api":"https://crates.io"}"#,
    )
    .expect("registry config");
    assert_eq!(config.api.as_deref(), Some("https://crates.io"));

    let config = parse_registry_config(br#"{"dl":"https://download.example/{crate}/{version}"}"#)
        .expect("registry config");
    assert_eq!(config.api, None);
}

#[test]
fn sparse_prefixes_have_no_trailing_separator() {
    for (crate_name, expected) in [("a", "1"), ("ab", "2"), ("abc", "3/a"), ("serde", "se/rd")] {
        assert_eq!(sparse_prefix(crate_name).expect("prefix"), expected);
    }
}

#[test]
fn private_same_origin_download_url_is_allowed_but_private_other_path_is_rejected() {
    let base = Url::parse("http://localhost:8080/repository/cargo").expect("private base");
    let checksum = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    let same_origin = render_download_url_for_source(
        "http://localhost:8080/repository/cargo/download/{crate}/{version}",
        "serde",
        "1.0.0",
        checksum,
        &base,
        false,
    )
    .expect("same-origin private URL");
    assert_eq!(
        same_origin.as_str(),
        "http://localhost:8080/repository/cargo/download/serde/1.0.0"
    );

    assert!(
        render_download_url_for_source(
            "http://localhost:8080/other/{crate}/{version}",
            "serde",
            "1.0.0",
            checksum,
            &base,
            false,
        )
        .is_err()
    );
}

#[test]
fn public_cross_host_download_url_is_allowed() {
    let base = Url::parse("https://index.crates.io").expect("registry base");
    let url = render_download_url_for_source(
        "https://static.crates.io/crates/{crate}/{crate}-{version}.crate",
        "serde",
        "1.0.0",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        &base,
        true,
    )
    .expect("public cross-host URL");

    assert_eq!(
        url.as_str(),
        "https://static.crates.io/crates/serde/serde-1.0.0.crate"
    );
}

#[test]
fn rejects_registry_config_with_unsafe_download_url() {
    for dl in [
        "https://user:password@example/{crate}/{version}",
        "https://download.example/{crate}/{version}?token=secret",
        "https://download.example/../{crate}/{version}",
        "ftp://download.example/{crate}/{version}",
        "http://127.0.0.1/{crate}/{version}",
        "http://10.0.0.1/{crate}/{version}",
        "http://172.16.0.1/{crate}/{version}",
        "http://192.168.0.1/{crate}/{version}",
        "http://169.254.1.1/{crate}/{version}",
        "http://0.0.0.0/{crate}/{version}",
        "http://[::1]/{crate}/{version}",
        "http://[::]/{crate}/{version}",
        "https://localhost/{crate}/{version}",
        "https://registry.internal/{crate}/{version}",
    ] {
        let source = format!(r#"{{"dl":"{dl}"}}"#);
        assert!(
            parse_registry_config(source.as_bytes())
                .and_then(|config| {
                    render_download_url(
                        &config.dl,
                        "serde",
                        "1.0.0",
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    )
                })
                .is_err(),
            "unsafe dl should be rejected: {dl}"
        );
    }
}

#[test]
fn rewrites_crate_download_url_to_stacktory_entry() {
    let root = Url::parse("http://127.0.0.1:18761/base").expect("root URL");

    let rewritten =
        rewrite_crate_download_url(&root, "team", "serde", "1.0.0").expect("download URL");

    assert_eq!(
        rewritten.as_str(),
        "http://127.0.0.1:18761/base/mirror/cargo/team/crates/serde/1.0.0.crate"
    );
}

#[test]
fn rewrites_index_records_without_exposing_upstream_urls() {
    let source = concat!(
        r#"{"name":"serde","vers":"1.0.0","deps":[],"cksum":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","features":{},"yanked":false}"#,
        "\n"
    );
    let root = Url::parse("http://127.0.0.1:18761").expect("root URL");

    let rewritten = rewrite_index_lines(source, &root, "team").expect("rewritten index");

    assert_eq!(rewritten, source.as_bytes());
    assert!(
        !rewritten
            .windows(b"crates.io".len())
            .any(|window| window == b"crates.io")
    );
}
