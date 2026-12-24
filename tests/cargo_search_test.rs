use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::Body,
    extract::OriginalUri,
    http::{Request, StatusCode},
    response::IntoResponse,
    routing::get,
};
use stacktory::{
    SourceConfig, SourceGraph, SourcePool, SourceType, ecosystems::cargo::CargoAdapter,
    http::router_with_registry, upstream::registry::AdapterRegistry,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tower::ServiceExt;
use url::Url;

const SEARCH_BODY: &str = r#"{"crates":[{"name":"serde","max_version":"1.0.0","description":"serde"}],"meta":{"total":1}}"#;
const SEARCH_BODY_SECOND: &str = r#"{"crates":[{"name":"tokio","max_version":"1.0.0","description":"tokio"}],"meta":{"total":1}}"#;

struct Upstream {
    url: Url,
    search_hits: Arc<AtomicUsize>,
}

#[tokio::test]
async fn cargo_config_exposes_stacktory_search_api_base() {
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![proxy("primary", "https://index.crates.io")],
        data_dir.path(),
    );

    let response = router
        .oneshot(get_request("/mirror/cargo/primary/config.json"))
        .await
        .expect("config response");

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("config body");
    let config: serde_json::Value = serde_json::from_slice(&body).expect("config JSON");
    assert_eq!(config["api"], "http://127.0.0.1:18761/mirror/cargo/primary");
    assert_eq!(
        config["dl"],
        "http://127.0.0.1:18761/mirror/cargo/primary/crates/{crate}/{version}.crate"
    );
    assert!(!String::from_utf8_lossy(&body).contains("crates.io"));
}

#[tokio::test]
async fn cargo_search_forwards_query_to_discovered_api() {
    let upstream = start_upstream(
        true,
        Some("q=serde&per_page=10"),
        StatusCode::OK,
        SEARCH_BODY,
    )
    .await;
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![proxy("primary", upstream.url.as_str())],
        data_dir.path(),
    );

    let response = router
        .oneshot(get_request(
            "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=10",
        ))
        .await
        .expect("search response");

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("search body");
    let search: serde_json::Value = serde_json::from_slice(&body).expect("search JSON");
    assert_eq!(search["crates"][0]["name"], "serde");
    assert_eq!(search["meta"]["total"], 1);
    assert_eq!(upstream.search_hits.load(Ordering::SeqCst), 1);

    let audit =
        std::fs::read_to_string(data_dir.path().join("audit/events.jsonl")).expect("audit log");
    assert!(audit.contains(r#""event":"cargo_search_read""#));
    assert!(audit.contains(r#""selected_proxy":"primary""#));
    assert!(audit.contains(r#""object_type":"search""#));
    assert!(audit.contains(r#""cache_status":"miss""#));
}

#[tokio::test]
async fn cargo_search_group_falls_back_when_first_member_has_no_api() {
    let first = start_upstream(false, None, StatusCode::OK, SEARCH_BODY).await;
    let second = start_upstream(
        true,
        Some("q=serde&per_page=10"),
        StatusCode::OK,
        SEARCH_BODY_SECOND,
    )
    .await;
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![
            proxy("first", first.url.as_str()),
            proxy("second", second.url.as_str()),
            group("group", &["first", "second"]),
        ],
        data_dir.path(),
    );

    let response = router
        .oneshot(get_request(
            "/mirror/cargo/group/api/v1/crates?q=serde&per_page=10",
        ))
        .await
        .expect("search response");

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("search body");
    let search: serde_json::Value = serde_json::from_slice(&body).expect("search JSON");
    assert_eq!(search["crates"][0]["name"], "tokio");

    let audit =
        std::fs::read_to_string(data_dir.path().join("audit/events.jsonl")).expect("audit log");
    assert!(audit.contains(r#""selected_proxy":"second""#));
}

#[tokio::test]
async fn cargo_search_group_falls_back_when_first_member_search_fails() {
    let first = start_upstream(true, None, StatusCode::INTERNAL_SERVER_ERROR, SEARCH_BODY).await;
    let second = start_upstream(
        true,
        Some("q=serde&per_page=10"),
        StatusCode::OK,
        SEARCH_BODY_SECOND,
    )
    .await;
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![
            proxy("first", first.url.as_str()),
            proxy("second", second.url.as_str()),
            group("group", &["first", "second"]),
        ],
        data_dir.path(),
    );

    let response = router
        .oneshot(get_request(
            "/mirror/cargo/group/api/v1/crates?q=serde&per_page=10",
        ))
        .await
        .expect("search response");

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("search body");
    let search: serde_json::Value = serde_json::from_slice(&body).expect("search JSON");
    assert_eq!(search["crates"][0]["name"], "tokio");
}

#[tokio::test]
async fn cargo_search_rejects_invalid_query_parameters() {
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![proxy("primary", "http://127.0.0.1:9")],
        data_dir.path(),
    );
    let long_query = format!(
        "/mirror/cargo/primary/api/v1/crates?q={}",
        "a".repeat(16 * 1024)
    );

    for path in [
        "/mirror/cargo/primary/api/v1/crates?q=serde&page=2",
        "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=0",
        "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=101",
        "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=abc",
        "/mirror/cargo/primary/api/v1/crates?q=bad%ZZ",
        long_query.as_str(),
    ] {
        let response = router
            .clone()
            .oneshot(get_request(path))
            .await
            .expect("invalid query response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "query: {path}");
    }
}

#[tokio::test]
async fn cargo_search_maps_missing_api_and_invalid_responses_to_bad_gateway() {
    let no_api = start_upstream(false, None, StatusCode::OK, SEARCH_BODY).await;
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(vec![proxy("primary", no_api.url.as_str())], data_dir.path());
    let response = router
        .oneshot(get_request(
            "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=10",
        ))
        .await
        .expect("missing api response");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    for invalid_body in [
        "not json",
        r#"{"crates":[],"meta":{}}"#,
        r#"{"crates":{},"meta":{"total":1}}"#,
        r#"{"crates":[],"meta":{"total":-1}}"#,
        r#"{"crates":[],"meta":{"total":1.5}}"#,
        r#"{"crates":[],"meta":{"total":4294967296}}"#,
    ] {
        let upstream = start_upstream(true, None, StatusCode::OK, invalid_body).await;
        let data_dir = tempdir().expect("data directory");
        let router = cargo_router(
            vec![proxy("primary", upstream.url.as_str())],
            data_dir.path(),
        );
        let response = router
            .oneshot(get_request(
                "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=10",
            ))
            .await
            .expect("invalid search response");
        assert_eq!(
            response.status(),
            StatusCode::BAD_GATEWAY,
            "body: {invalid_body}"
        );
    }
}

#[tokio::test]
async fn cargo_search_group_falls_back_when_first_member_has_invalid_total() {
    let first = start_upstream(
        true,
        None,
        StatusCode::OK,
        r#"{"crates":[],"meta":{"total":1.5}}"#,
    )
    .await;
    let second = start_upstream(
        true,
        Some("q=serde&per_page=10"),
        StatusCode::OK,
        SEARCH_BODY_SECOND,
    )
    .await;
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![
            proxy("first", first.url.as_str()),
            proxy("second", second.url.as_str()),
            group("group", &["first", "second"]),
        ],
        data_dir.path(),
    );

    let response = router
        .oneshot(get_request(
            "/mirror/cargo/group/api/v1/crates?q=serde&per_page=10",
        ))
        .await
        .expect("search response");

    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("search body");
    let search: serde_json::Value = serde_json::from_slice(&body).expect("search JSON");
    assert_eq!(search["crates"][0]["name"], "tokio");
}

#[tokio::test]
async fn cargo_search_does_not_cache_results() {
    let upstream = start_upstream(
        true,
        Some("q=serde&per_page=10"),
        StatusCode::OK,
        SEARCH_BODY,
    )
    .await;
    let data_dir = tempdir().expect("data directory");
    let router = cargo_router(
        vec![proxy("primary", upstream.url.as_str())],
        data_dir.path(),
    );

    for _ in 0..2 {
        let response = router
            .clone()
            .oneshot(get_request(
                "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=10",
            ))
            .await
            .expect("search response");
        assert_eq!(response.status(), StatusCode::OK);
    }

    assert_eq!(upstream.search_hits.load(Ordering::SeqCst), 2);
    assert!(!data_dir.path().join("stores/cargo").exists());
}

#[tokio::test]
async fn cargo_search_audit_failure_returns_internal_server_error() {
    let upstream = start_upstream(
        true,
        Some("q=serde&per_page=10"),
        StatusCode::OK,
        SEARCH_BODY,
    )
    .await;
    let data_dir = tempdir().expect("data directory");
    std::fs::write(data_dir.path().join("audit"), b"not a directory").expect("blocking audit path");
    let router = cargo_router(
        vec![proxy("primary", upstream.url.as_str())],
        data_dir.path(),
    );

    let response = router
        .oneshot(get_request(
            "/mirror/cargo/primary/api/v1/crates?q=serde&per_page=10",
        ))
        .await
        .expect("audit failure response");

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

fn get_request(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).expect("request")
}

fn proxy(name: &str, base_url: &str) -> SourceConfig {
    SourceConfig {
        name: name.to_owned(),
        source_type: SourceType::Proxy,
        base_url: Some(Url::parse(base_url).expect("base URL")),
        require_https: false,
        members: vec![],
    }
}

fn group(name: &str, members: &[&str]) -> SourceConfig {
    SourceConfig {
        name: name.to_owned(),
        source_type: SourceType::Group,
        base_url: None,
        require_https: false,
        members: members.iter().map(|member| (*member).to_owned()).collect(),
    }
}

fn cargo_router(sources: Vec<SourceConfig>, data_dir: &Path) -> Router {
    let registry = AdapterRegistry::new()
        .with_adapter(
            "cargo",
            Arc::new(
                SourcePool::new("cargo", SourceGraph::new(sources).expect("source graph"))
                    .expect("source pool"),
            ),
            Arc::new(CargoAdapter::new(
                Url::parse("http://127.0.0.1:18761").expect("root URL"),
                data_dir,
            )),
        )
        .expect("registry");
    router_with_registry(registry)
}

async fn start_upstream(
    include_api: bool,
    expected_query: Option<&'static str>,
    search_status: StatusCode,
    search_body: &'static str,
) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let base = format!("http://{address}");
    let config = if include_api {
        format!(r#"{{"dl":"{base}/download/{{crate}}/{{version}}","api":"{base}"}}"#)
    } else {
        format!(r#"{{"dl":"{base}/download/{{crate}}/{{version}}"}}"#)
    };
    let search_hits = Arc::new(AtomicUsize::new(0));
    let hits_for_search = search_hits.clone();
    let router = Router::new()
        .route(
            "/config.json",
            get(move || {
                let config = config.clone();
                async move { config }
            }),
        )
        .route(
            "/api/v1/crates",
            get(move |OriginalUri(uri): OriginalUri| {
                let hits = hits_for_search.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if let Some(expected) = expected_query
                        && uri.query() != Some(expected)
                    {
                        return (StatusCode::BAD_REQUEST, "unexpected query").into_response();
                    }
                    (search_status, search_body).into_response()
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("server");
    });
    Upstream {
        url: Url::parse(&base).expect("upstream URL"),
        search_hits,
    }
}
