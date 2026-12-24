//! The OpenAPI document the receiver serves at `/api/openapi.json`.
//!
//! None of these need PostgreSQL: the routes that read it are only checked in
//! the document, or called to see how they answer without it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use save_audio_stream::config::{ShowConfig, SyncConfig};
use save_audio_stream::serve::{ReceiverAppState, receiver_router};
use serde_json::Value;

/// Serve the receiver's router on a free port and return its base URL.
async fn start_receiver() -> String {
    start_receiver_with_postgres("127.0.0.1:1", &[]).await
}

/// The same, for a receiver of `shows` whose PostgreSQL is at `postgres`.
async fn start_receiver_with_postgres(postgres: &str, shows: &[&str]) -> String {
    let mut config: SyncConfig = toml::from_str(
        r#"
        config_type = "receiver"
        remote_url = "http://127.0.0.1:1"
        shows = []

        [database]
        url = "postgres://nobody@127.0.0.1:1"
        credential_profile = "unused"
        "#,
    )
    .unwrap();
    config.database.url = format!("postgres://nobody@{postgres}");
    config.shows = Some(
        shows
            .iter()
            .map(|name| ShowConfig {
                name: (*name).to_string(),
                retention_hours: None,
            })
            .collect(),
    );
    let app = receiver_router(Arc::new(ReceiverAppState {
        config,
        password: String::new(),
        sync_in_progress: AtomicBool::new(true),
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn fetch_document(base: &str) -> Value {
    let response = reqwest::get(format!("{base}/api/openapi.json"))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    response.json().await.unwrap()
}

/// Every operation in the document, as (method, path, operation).
fn operations(document: &Value) -> Vec<(&str, &str, &Value)> {
    document["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, item)| {
            item.as_object()
                .unwrap()
                .iter()
                .map(move |(method, operation)| (method.as_str(), path.as_str(), operation))
        })
        .collect()
}

#[tokio::test]
async fn the_document_lists_every_receiver_endpoint() {
    let document = fetch_document(&start_receiver().await).await;

    assert!(
        document["openapi"].as_str().unwrap().starts_with("3.1"),
        "{}",
        document["openapi"]
    );
    assert_eq!(document["info"]["version"], env!("CARGO_PKG_VERSION"));

    let listed: BTreeSet<(&str, &str)> = operations(&document)
        .into_iter()
        .map(|(method, path, _)| (method, path))
        .collect();
    let expected = BTreeSet::from([
        ("get", "/api/mode"),
        ("get", "/api/shows"),
        ("get", "/api/show/{show_name}/format"),
        ("get", "/api/show/{show_name}/sessions"),
        ("get", "/api/show/{show_name}/metadata"),
        ("get", "/api/show/{show_name}/segments/range"),
        (
            "get",
            "/api/show/{show_name}/session/{section_id}/estimate_segment",
        ),
        ("get", "/api/show/{show_name}/opus-playlist.m3u8"),
        ("get", "/api/show/{show_name}/opus-segment/{filename}"),
        ("get", "/api/show/{show_name}/playlist.m3u8"),
        ("get", "/api/show/{show_name}/aac-segment/{filename}"),
        ("post", "/api/sync"),
        ("get", "/api/sync/status"),
    ]);
    assert_eq!(listed, expected);
}

/// What client generators need: unique operation IDs, a declared parameter for
/// each one in the path, and references that lead somewhere.
#[tokio::test]
async fn the_document_is_consistent() {
    let document = fetch_document(&start_receiver().await).await;

    let mut ids = BTreeSet::new();
    for (method, path, operation) in operations(&document) {
        let id = operation["operationId"].as_str().unwrap();
        assert!(ids.insert(id), "{id} is used twice");

        let declared: BTreeSet<&str> = operation["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|parameter| parameter["in"] == "path")
            .map(|parameter| parameter["name"].as_str().unwrap())
            .collect();
        let in_path: BTreeSet<&str> = path
            .split('/')
            .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
            .collect();
        assert_eq!(declared, in_path, "{method} {path}");
    }

    fn check_references(value: &Value, document: &Value) {
        match value {
            Value::Object(fields) => {
                if let Some(reference) = fields.get("$ref").and_then(Value::as_str) {
                    let pointer = reference.strip_prefix('#').unwrap();
                    assert!(document.pointer(pointer).is_some(), "{reference}");
                }
                fields
                    .values()
                    .for_each(|field| check_references(field, document));
            }
            Value::Array(items) => items
                .iter()
                .for_each(|item| check_references(item, document)),
            _ => {}
        }
    }
    check_references(&document, &document);
}

#[tokio::test]
async fn query_parameters_are_documented_as_the_handlers_read_them() {
    let document = fetch_document(&start_receiver().await).await;
    let query = |path: &str| -> BTreeSet<(String, bool)> {
        document["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|parameter| parameter["in"] == "query")
            .map(|parameter| {
                (
                    parameter["name"].as_str().unwrap().to_owned(),
                    parameter["required"].as_bool().unwrap_or(false),
                )
            })
            .collect()
    };
    let named = |parameters: &[(&str, bool)]| -> BTreeSet<(String, bool)> {
        parameters
            .iter()
            .map(|(name, required)| ((*name).to_owned(), *required))
            .collect()
    };

    assert_eq!(
        query("/api/show/{show_name}/sessions"),
        named(&[("start_ts", false), ("end_ts", false), ("sort_desc", false)])
    );
    assert_eq!(
        query("/api/show/{show_name}/session/{section_id}/estimate_segment"),
        named(&[("timestamp_ms", true)])
    );
    assert_eq!(
        query("/api/show/{show_name}/opus-segment/{filename}"),
        named(&[("start_sample", false)])
    );
    for playlist in ["opus-playlist.m3u8", "playlist.m3u8"] {
        assert_eq!(
            query(&format!("/api/show/{{show_name}}/{playlist}")),
            named(&[("start_id", false), ("end_id", false)])
        );
    }
}

/// Audio is bytes, not the JSON array of numbers a `Vec<u8>` is by default.
#[tokio::test]
async fn audio_segments_are_documented_as_binary() {
    let document = fetch_document(&start_receiver().await).await;
    for (path, media_type) in [
        ("/api/show/{show_name}/opus-segment/{filename}", "audio/mp4"),
        ("/api/show/{show_name}/aac-segment/{filename}", "audio/aac"),
    ] {
        for status in ["200", "206"] {
            let content = &document["paths"][path]["get"]["responses"][status]["content"];
            let reference = content[media_type]["schema"]["$ref"].as_str().unwrap();
            let schema = document.pointer(&reference[1..]).unwrap();
            assert_eq!(schema["type"], "string", "{path} {status}");
            assert_eq!(schema["format"], "binary", "{path} {status}");
        }
    }
}

/// The router built from the documented handlers still answers on their paths.
#[tokio::test]
async fn documented_routes_are_served() {
    let base = start_receiver().await;
    let get = async |path: &str| -> Value {
        let response = reqwest::get(format!("{base}{path}")).await.unwrap();
        assert_eq!(response.status(), 200, "{path}");
        response.json().await.unwrap()
    };

    assert_eq!(
        get("/api/mode").await,
        serde_json::json!({"mode": "receiver"})
    );
    assert_eq!(get("/api/shows").await, serde_json::json!({"shows": []}));
    assert_eq!(
        get("/api/sync/status").await,
        serde_json::json!({"in_progress": true})
    );

    // The state above says a sync is running, so this starts none.
    let response = reqwest::Client::new()
        .post(format!("{base}/api/sync"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        response.json::<Value>().await.unwrap()["already_in_progress"],
        true
    );

    let init = reqwest::get(format!("{base}/api/show/any/opus-segment/init.mp4"))
        .await
        .unwrap();
    assert_eq!(init.status(), 200);
    assert_eq!(init.headers()["content-type"], "audio/mp4");
}

/// A database server that cannot be used is not a missing show: every endpoint
/// that reads one says 503, and the document says it may.
#[tokio::test]
async fn an_unusable_database_is_not_a_missing_show() {
    // Hangs up on every connection, which is answered at once. A closed port is
    // retried first: see the next test.
    let postgres = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = postgres.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            drop(postgres.accept().await);
        }
    });
    let base = start_receiver_with_postgres(&address, &[]).await;
    let document = fetch_document(&base).await;

    let mut checked = 0;
    for (_, path, operation) in operations(&document) {
        if !path.contains("{show_name}") {
            continue;
        }
        let filename = if path.contains("opus") {
            "1.m4s"
        } else {
            "1.aac"
        };
        let url = path
            .replace("{show_name}", "any")
            .replace("{section_id}", "1")
            .replace("{filename}", filename);
        let response = reqwest::get(format!("{base}{url}?timestamp_ms=1&start_sample=0"))
            .await
            .unwrap();
        assert_eq!(response.status(), 503, "{path}");

        let documented = operation["responses"]["503"]["content"]
            .as_object()
            .unwrap_or_else(|| panic!("{path} does not document its 503"));
        let sent = response.headers()["content-type"].to_str().unwrap();
        assert!(
            documented.keys().any(|kind| sent.starts_with(kind)),
            "{path} sent {sent}"
        );
        checked += 1;
    }
    assert_eq!(checked, 9);
}

/// A PostgreSQL that is down refuses connections. That is retried for a while,
/// but not for longer than a client would wait.
#[tokio::test]
async fn a_database_that_is_down_is_reported_soon() {
    // A port that was free a moment ago, with nothing listening on it
    let address = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let base = start_receiver_with_postgres(&address.to_string(), &["c", "a", "d", "b"]).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();

    let (show, shows) = tokio::join!(
        client.get(format!("{base}/api/show/any/format")).send(),
        client.get(format!("{base}/api/shows")).send(),
    );
    assert_eq!(show.expect("an answer within 10 seconds").status(), 503);

    // The list waits for its shows together, not one after another
    let shows = shows.expect("the list within 10 seconds");
    assert_eq!(shows.status(), 200);
    assert_eq!(
        shows.json::<Value>().await.unwrap(),
        serde_json::json!({"shows": [
            {"name": "a", "audio_format": null},
            {"name": "b", "audio_format": null},
            {"name": "c", "audio_format": null},
            {"name": "d", "audio_format": null},
        ]})
    );
}

/// Listings that overlap share one allowance of PostgreSQL connections, so many
/// of them cannot use up the server's.
#[tokio::test]
async fn overlapping_show_lists_share_their_connections() {
    let postgres = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = postgres.local_addr().unwrap().to_string();
    let names: Vec<String> = (0..15).map(|i| format!("show{i}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let base = start_receiver_with_postgres(&address, &names).await;
    let url = format!("{base}/api/shows");
    let lists = tokio::spawn(async move { tokio::join!(reqwest::get(&url), reqwest::get(&url)) });

    // Hold every connection without a word, for well within the 5 seconds after
    // which a check gives up and lets another in
    let mut open = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            open.push(postgres.accept().await.unwrap());
        }
    })
    .await;
    // One list alone would open 15
    assert!(
        (16..=20).contains(&open.len()),
        "{} connections",
        open.len()
    );

    // Hang up on these and on the rest: both lists are answered
    drop(open);
    tokio::spawn(async move {
        loop {
            drop(postgres.accept().await);
        }
    });
    let (first, second) = lists.await.unwrap();
    for list in [first, second] {
        let list = list.unwrap();
        assert_eq!(list.status(), 200);
        let list: Value = list.json().await.unwrap();
        assert_eq!(list["shows"].as_array().unwrap().len(), names.len());
    }
}
