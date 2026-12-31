//! The legacy result-tier fallback serves the most recently WRITTEN JSON object
//! on the GCS backend.
//!
//! The defect: the resolver listed 8 keys and took the last. GCS lists
//! lexicographically, so that was the greatest key among the first 8 of any
//! format: a late retry of a low-numbered frame lost to an older higher one, and
//! a winner past the eighth key was never seen.
//!
//! Runs against an in-process stub of the GCS JSON API, so CI needs neither an
//! emulator nor a database. The Postgres half is
//! `result_tier_newest_postgres.rs`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use noetl_server::error::AppResult;
use noetl_server::services::object_backend::{GcsBackend, ObjectBackend};
use noetl_server::services::result_store::{NoetlRef, ResultStoreService};
use noetl_server::snowflake::SnowflakeGenerator;
use serde_json::{json, Value};
use tokio::runtime::Runtime;

struct Object {
    key: String,
    time_created: Option<String>,
    /// `None`: listed, but gone by the time it is fetched.
    body: Option<String>,
}

#[derive(Default)]
struct Stub {
    /// Listed in insertion order, so a test controls the listing order.
    objects: Mutex<Vec<Object>>,
    /// Server-side page cap; 0 means only `maxResults` applies.
    page_size: usize,
    /// The listing at this offset answers 503.
    fail_at: Option<usize>,
    /// Every page claims there is another one.
    endless: bool,
    /// The prefix of every list request.
    listed: Mutex<Vec<String>>,
}

impl Stub {
    fn put(&self, key: &str, time_created: Option<&str>, body: Option<Value>) {
        let object = Object {
            key: key.to_string(),
            time_created: time_created.map(str::to_string),
            body: body.map(|b| b.to_string()),
        };
        let mut objects = self.objects.lock().unwrap();
        match objects.iter_mut().find(|o| o.key == key) {
            Some(existing) => *existing = object,
            None => objects.push(object),
        }
    }

    fn with(self, objects: &[(&str, Option<&str>)]) -> Self {
        for (key, time) in objects {
            self.put(key, *time, Some(json!(key)));
        }
        self
    }
}

async fn list(
    State(stub): State<Arc<Stub>>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    let prefix = &query["prefix"];
    stub.listed.lock().unwrap().push(prefix.clone());
    let offset: usize = query.get("pageToken").map_or(0, |t| t.parse().unwrap());
    if stub.fail_at == Some(offset) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut size: usize = query["maxResults"].parse().unwrap();
    if stub.page_size > 0 {
        size = size.min(stub.page_size);
    }
    let objects = stub.objects.lock().unwrap();
    let matching: Vec<&Object> = objects
        .iter()
        .filter(|o| o.key.starts_with(prefix.as_str()))
        .collect();
    let items: Vec<Value> = matching
        .iter()
        .skip(offset)
        .take(size)
        .map(|o| match &o.time_created {
            Some(t) => json!({ "name": o.key, "timeCreated": t }),
            None => json!({ "name": o.key }),
        })
        .collect();
    let mut page = json!({ "items": items });
    if stub.endless || offset + size < matching.len() {
        page["nextPageToken"] = json!((offset + size).to_string());
    }
    Ok(Json(page))
}

async fn fetch(
    State(stub): State<Arc<Stub>>,
    Path(key): Path<String>,
) -> Result<String, StatusCode> {
    let objects = stub.objects.lock().unwrap();
    objects
        .iter()
        .find(|o| o.key == key)
        .and_then(|o| o.body.clone())
        .ok_or(StatusCode::NOT_FOUND)
}

/// One runtime for every test: the service's backend, and so its HTTP
/// connection pool, is process-wide and must not outlive its runtime.
fn rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| Runtime::new().unwrap())
}

fn serve(stub: Stub) -> (String, Arc<Stub>) {
    let stub = Arc::new(stub);
    let app = Router::new()
        .route("/storage/v1/b/bucket/o", get(list))
        .route("/storage/v1/b/bucket/o/{key}", get(fetch))
        .with_state(stub.clone());
    let listener = rt()
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    rt().spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), stub)
}

/// A pool that errors if anything connects: the GCS path must not need one.
fn unreachable_pool() -> sqlx::PgPool {
    let _guard = rt().enter();
    sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://invalid:invalid@127.0.0.1:1/none")
        .unwrap()
}

fn newest_of(stub: Stub) -> AppResult<Option<(String, usize)>> {
    let (endpoint, _stub) = serve(stub);
    newest_at(&endpoint)
}

fn newest_at(endpoint: &str) -> AppResult<Option<(String, usize)>> {
    let backend = ObjectBackend::Gcs(GcsBackend::open_unauthenticated(endpoint, "bucket").unwrap());
    let pool = unreachable_pool();
    rt().block_on(backend.newest_json_key(&pool, "p/"))
}

fn won(key: &str, candidates: usize) -> Option<(String, usize)> {
    Some((key.to_string(), candidates))
}

// --- the lookup ---

#[test]
fn the_newest_json_is_found_on_a_later_page_among_feather_objects() {
    let mut keys: Vec<(String, Option<&str>)> = (0..12)
        .map(|i| {
            // Every Feather object is newer than every JSON one.
            let key = format!("p/0/{i:02}/1.feather");
            (key, Some("2026-09-16T23:00:00Z"))
        })
        .collect();
    keys.push(("p/1/0/1.json".into(), Some("2026-09-16T10:00:00Z")));
    keys.push(("p/1/1/1.json".into(), Some("2026-09-16T12:00:00Z")));
    keys.push(("p/1/2/1.json".into(), Some("2026-09-16T11:00:00Z")));
    let keys: Vec<(&str, Option<&str>)> = keys.iter().map(|(k, t)| (k.as_str(), *t)).collect();

    let (endpoint, stub) = serve(
        Stub {
            page_size: 4,
            ..Stub::default()
        }
        .with(&keys),
    );
    assert_eq!(newest_at(&endpoint).unwrap(), won("p/1/1/1.json", 2));
    assert_eq!(stub.listed.lock().unwrap().len(), 4, "every page is read");
}

#[test]
fn the_newest_json_is_found_past_a_full_size_page() {
    let keys: Vec<String> = (0..1005).map(|i| format!("p/{i:04}/0/1.json")).collect();
    let keys: Vec<(&str, Option<&str>)> = keys
        .iter()
        .map(|k| match k.as_str() {
            "p/1002/0/1.json" => (k.as_str(), Some("2026-09-16T12:00:00Z")),
            _ => (k.as_str(), Some("2026-09-16T10:00:00Z")),
        })
        .collect();
    let got = newest_of(Stub::default().with(&keys)).unwrap();
    assert_eq!(got, won("p/1002/0/1.json", 2));
}

#[test]
fn an_overwrite_makes_an_old_key_the_newest() {
    let (endpoint, stub) = serve(Stub::default().with(&[
        ("p/0/0/1.json", Some("2026-09-16T10:00:00Z")),
        ("p/1/0/1.json", Some("2026-09-16T11:00:00Z")),
        ("p/2/0/1.json", Some("2026-09-16T10:30:00Z")),
    ]));
    assert_eq!(newest_at(&endpoint).unwrap(), won("p/1/0/1.json", 2));

    // A new generation carries a new `timeCreated`.
    stub.put("p/0/0/1.json", Some("2026-09-16T12:00:00Z"), None);
    assert_eq!(newest_at(&endpoint).unwrap(), won("p/0/0/1.json", 2));
}

#[test]
fn equal_timestamps_go_to_the_greatest_key_in_byte_order() {
    let time = Some("2026-09-16T10:00:00Z");
    // `/` sorts below `0`, so `10/0` beats `1/0`. The Postgres test pins the
    // same pair.
    let mut keys = [
        ("p/1/0/1.json", time),
        ("p/10/0/1.json", time),
        ("p/0/0/1.json", time),
    ];
    for _ in 0..2 {
        let got = newest_of(Stub::default().with(&keys)).unwrap();
        assert_eq!(got, won("p/10/0/1.json", 2));
        keys.reverse();
    }
}

#[test]
fn timestamps_are_compared_as_instants_not_strings() {
    // As strings, `…:00Z` > `…:00.5Z`, because `Z` > `.`.
    let got = newest_of(Stub::default().with(&[
        ("p/0/0/1.json", Some("2026-09-16T10:00:00.5Z")),
        ("p/1/0/1.json", Some("2026-09-16T10:00:00Z")),
    ]));
    assert_eq!(got.unwrap(), won("p/0/0/1.json", 2));

    // As strings, 11:00+02:00 > 10:00Z, but it is an hour earlier.
    let got = newest_of(Stub::default().with(&[
        ("p/0/0/1.json", Some("2026-09-16T10:00:00Z")),
        ("p/1/0/1.json", Some("2026-09-16T11:00:00+02:00")),
    ]));
    assert_eq!(got.unwrap(), won("p/0/0/1.json", 2));
}

#[test]
fn a_missing_timestamp_ranks_oldest_and_a_malformed_one_is_an_error() {
    let lone = newest_of(Stub::default().with(&[("p/0/0/1.json", None)]));
    assert_eq!(lone.unwrap(), won("p/0/0/1.json", 1));

    let dated = newest_of(Stub::default().with(&[
        ("p/0/0/1.json", Some("2026-09-16T10:00:00Z")),
        ("p/1/0/1.json", None),
    ]));
    assert_eq!(dated.unwrap(), won("p/0/0/1.json", 2));

    let malformed = newest_of(Stub::default().with(&[("p/0/0/1.json", Some("yesterday"))]));
    assert!(malformed.is_err());
}

#[test]
fn no_json_object_is_a_miss() {
    assert_eq!(newest_of(Stub::default()).unwrap(), None);
    let feather = Stub::default().with(&[("p/0/0/1.feather", Some("2026-09-16T10:00:00Z"))]);
    assert_eq!(newest_of(feather).unwrap(), None);
}

#[test]
fn an_incomplete_scan_is_an_error_not_a_partial_winner() {
    let keys = [
        ("p/0/0/1.json", Some("2026-09-16T10:00:00Z")),
        ("p/1/0/1.json", Some("2026-09-16T11:00:00Z")),
    ];
    let failed_page = Stub {
        page_size: 1,
        fail_at: Some(1),
        ..Stub::default()
    };
    assert!(newest_of(failed_page.with(&keys)).is_err());

    let never_exhausted = Stub {
        endless: true,
        ..Stub::default()
    };
    assert!(newest_of(never_exhausted.with(&keys)).is_err());
}

// --- the resolver ---

/// The service reads its backend from env once per process, so these tests share
/// one stub and differ by execution id.
fn service_stub() -> &'static Arc<Stub> {
    static STUB: OnceLock<Arc<Stub>> = OnceLock::new();
    STUB.get_or_init(|| {
        let (endpoint, stub) = serve(Stub::default());
        for key in [
            "NOETL_RESULT_CELL_ENV",
            "NOETL_RESULT_CELL_REGION",
            "NOETL_RESULT_CELL",
            "NOETL_RESULT_SHARD_COUNT",
            "NOETL_OBJECT_STORE_GCS_TOKEN",
        ] {
            std::env::remove_var(key);
        }
        std::env::set_var("NOETL_OBJECT_STORE_BACKEND", "gcs");
        std::env::set_var("NOETL_OBJECT_STORE_GCS_BUCKET", "bucket");
        std::env::set_var("NOETL_OBJECT_STORE_GCS_ENDPOINT", endpoint);
        std::env::set_var("NOETL_OBJECT_STORE_GCS_AUTH", "none");
        stub
    })
}

fn resolve(execution_id: i64, name: &str) -> Option<(Value, usize)> {
    let snowflake = Arc::new(SnowflakeGenerator::new(1).unwrap());
    let service = ResultStoreService::new(unreachable_pool(), snowflake);
    let noetl_ref = NoetlRef {
        execution_id,
        name: name.to_string(),
        result_id: 1,
    };
    rt().block_on(service.resolve_legacy_from_tier(&noetl_ref))
        .unwrap()
}

/// The step prefix for `date`. `shard` is the one pinned for this execution by
/// `the_step_prefix_matches_real_kind_object_keys`.
fn step_prefix(shard: &str, date: &str, execution_id: i64, step: &str) -> String {
    format!(
        "noetl/env=dev/region=local/cell=local-0/shard={shard}/tenant=default/project=default/\
         date={date}/execution={execution_id}/results/{step}/"
    )
}

#[test]
fn a_late_retry_of_a_low_frame_is_served() {
    let stub = service_stub();
    let eid = 358488951972958208;
    let prefix = step_prefix("s0184", "2026-09-16", eid, "emit");
    // 12 keys in GCS (lexicographic) order; frame 1 was retried last.
    for frame in 0..6 {
        let json_time = match frame {
            1 => "2026-09-16T12:00:00Z".to_string(),
            _ => format!("2026-09-16T10:0{frame}:00Z"),
        };
        stub.put(
            &format!("{prefix}{frame}/0/1.feather"),
            Some("2026-09-16T23:00:00Z"),
            Some(json!("feather")),
        );
        stub.put(
            &format!("{prefix}{frame}/0/1.json"),
            Some(&json_time),
            Some(json!({ "frame": frame })),
        );
    }
    assert_eq!(resolve(eid, "emit"), Some((json!({ "frame": 1 }), 2)));
}

#[test]
fn date_partitions_are_tried_in_order_and_the_first_read_wins() {
    let stub = service_stub();
    let eid = 358494482770956288;
    let on = |date: &str| step_prefix("s0066", date, eid, "emit");
    let (derived, previous, next) = (on("2026-09-16"), on("2026-09-15"), on("2026-09-17"));
    let listed = || -> Vec<String> {
        let all = stub.listed.lock().unwrap();
        let needle = format!("execution={eid}/");
        all.iter()
            .filter(|p| p.contains(&needle))
            .cloned()
            .collect()
    };

    // Each later partition holds a newer object, which must not matter.
    let put = |prefix: &str, time: &str, body: Option<Value>| {
        stub.put(&format!("{prefix}0/0/1.json"), Some(time), body);
    };
    put(&next, "2026-09-17T12:00:00Z", Some(json!("next")));
    assert_eq!(resolve(eid, "emit"), Some((json!("next"), 1)));
    assert_eq!(listed(), [derived.clone(), previous.clone(), next.clone()]);

    put(&previous, "2026-09-16T12:00:00Z", Some(json!("previous")));
    assert_eq!(resolve(eid, "emit"), Some((json!("previous"), 1)));

    // Listed but deleted before the fetch: not a successful read.
    put(&derived, "2026-09-16T10:00:00Z", None);
    assert_eq!(resolve(eid, "emit"), Some((json!("previous"), 1)));

    put(&derived, "2026-09-16T10:00:00Z", Some(json!("derived")));
    let before = listed().len();
    assert_eq!(resolve(eid, "emit"), Some((json!("derived"), 1)));
    assert_eq!(listed()[before..], [derived], "a hit stops the walk");
}
