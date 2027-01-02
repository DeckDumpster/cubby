#![allow(dead_code)]
//! The parent API over HTTP, end to end: what a parent allows or blocks decides what a paired
//! child device may play.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use cubby_db::Registry;
use cubby_server::Config;
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use tower::ServiceExt;

mod support;
use support::Provider;

const PARENT: &str = "mum@example.com";

struct Env {
    router: axum::Router,
    dir: PathBuf,
    family_id: String,
    provider: Provider,
    parent_cookie: std::sync::Mutex<Option<String>>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn temp_dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "cubby-id-{}-{:?}-{}",
        std::process::id(),
        std::thread::current().id(),
        now()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("index.html"), "<html>shell</html>").unwrap();
    d
}

async fn env_with(access: bool, otlp: &str) -> Env {
    env_full(access, otlp, None).await
}

async fn env_full(access: bool, otlp: &str, ingest: Option<cubby_server::Ingest>) -> Env {
    env_hooks(access, otlp, ingest, None).await
}

async fn env_hooks(
    access: bool,
    otlp: &str,
    ingest: Option<cubby_server::Ingest>,
    resolver: Option<cubby_server::ChannelResolver>,
) -> Env {
    let dir = temp_dir();
    let provider = Provider::start().await;
    let cfg = Config::from_lookup(|k| match k {
        "CUBBY_WEB_DIR" => Some(dir.display().to_string()),
        "CUBBY_DATA_DIR" => Some(dir.join("data").display().to_string()),
        "CUBBY_OTLP_ENDPOINT" => Some(otlp.into()),
        k if access => provider.env(k),
        _ => None,
    })
    .unwrap();
    let data = dir.join("data");
    let mut registry = Registry::open(&data).unwrap();
    let family_id = registry.create_family(PARENT).unwrap().id;
    drop(registry);
    let router = cubby_server::app_with_hooks(&cfg, ingest, resolver).unwrap();
    Env {
        router,
        dir,
        family_id,
        provider,
        parent_cookie: Default::default(),
    }
}

async fn env() -> Env {
    env_with(true, "").await
}

impl Env {
    fn family(&self) -> Connection {
        Registry::open(&self.dir.join("data"))
            .unwrap()
            .open_family(&self.family_id)
            .unwrap()
    }

    /// Signs `email` in through the fake provider and returns the session cookie.
    async fn cookie(&self, email: &str) -> String {
        support::session_cookie(&self.router, &self.provider, email).await
    }

    async fn parent_session(&self) -> String {
        let cached = self.parent_cookie.lock().unwrap().clone();
        match cached {
            Some(c) => c,
            None => {
                let c = self.cookie(PARENT).await;
                *self.parent_cookie.lock().unwrap() = Some(c.clone());
                c
            }
        }
    }

    async fn call(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn parent_post(&self, path: &str, jwt: Option<&str>) -> (StatusCode, Value) {
        let mut r = Request::post(path).header("origin", support::BASE_URL);
        if let Some(j) = jwt {
            r = r.header("cookie", j);
        }
        self.call(r.body(Body::empty()).unwrap()).await
    }

    async fn pair(&self, code: &str, ip: &str) -> (StatusCode, Value) {
        let r = Request::post("/api/child/pair")
            .header("content-type", "application/json")
            .header("cf-connecting-ip", ip)
            .body(Body::from(
                json!({"code": code, "label": "iPad"}).to_string(),
            ))
            .unwrap();
        self.call(r).await
    }

    async fn me(&self, token: Option<&str>) -> (StatusCode, Value) {
        let mut r = Request::get("/api/child/me");
        if let Some(t) = token {
            r = r.header("authorization", format!("Bearer {t}"));
        }
        self.call(r.body(Body::empty()).unwrap()).await
    }
}

impl Env {
    async fn parent(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = Request::builder()
            .method(method)
            .uri(path)
            .header("origin", support::BASE_URL)
            .header("cookie", self.parent_session().await);
        let b = match body {
            Some(b) => {
                r = r.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        self.call(r.body(b).unwrap()).await
    }

    async fn child_play(&self, token: &str, vid: &str) -> Value {
        let r = Request::post("/api/child/play")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(json!({"youtube_id": vid}).to_string()))
            .unwrap();
        self.call(r).await.1
    }

    /// Makes a child and pairs a device for it; returns (child id, device token).
    async fn child_with_device(&self) -> (String, String) {
        let (s, c) = self
            .parent(
                "POST",
                "/api/parent/children",
                Some(json!({"name": "Ada", "tz": "UTC"})),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{c}");
        let id = c["id"].as_str().unwrap().to_string();
        let (_, code) = self
            .parent("POST", &format!("/api/parent/children/{id}/pairing"), None)
            .await;
        let (s, paired) = self.pair(code["code"].as_str().unwrap(), "9.9.9.9").await;
        assert_eq!(s, StatusCode::OK, "{paired}");
        (id, paired["token"].as_str().unwrap().to_string())
    }

    fn videos(&self) {
        self.family()
            .execute_batch(
                "INSERT INTO videos(youtube_id,title,channel_id,channel_title,duration_s,fetched_at) VALUES
                 ('v1','one','ch1','Chan',600,1),('v2','two','ch1','Chan',600,2),
                 ('w1','other','ch2','Other',600,3);",
            )
            .unwrap();
    }
}

fn granted(v: &Value) -> bool {
    v.get("grant_id").is_some()
}

#[tokio::test]
async fn allow_a_channel_block_one_video_and_the_channel_stays_allowed() {
    let e = env().await;
    e.videos();
    let (child, tok) = e.child_with_device().await;
    assert!(
        !granted(&e.child_play(&tok, "v1").await),
        "nothing is allowed yet"
    );

    let (s, p) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "https://www.youtube.com/channel/ch1"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert!(granted(&e.child_play(&tok, "v1").await));
    assert!(granted(&e.child_play(&tok, "v2").await));
    assert!(!granted(&e.child_play(&tok, "w1").await));

    let (s, _) = e
        .parent("POST", "/api/parent/videos/v1/block", Some(json!({})))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(e.child_play(&tok, "v1").await["refused"], "not-allowed");
    assert!(
        granted(&e.child_play(&tok, "v2").await),
        "the channel stays allowed"
    );
    let (_, pols) = e.parent("GET", "/api/parent/policies", None).await;
    assert_eq!(pols.as_array().unwrap().len(), 1);

    let (s, _) = e
        .parent("POST", "/api/parent/videos/v1/unblock", Some(json!({})))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(granted(&e.child_play(&tok, "v1").await));
    let _ = child;
}

#[tokio::test]
async fn the_library_lists_groups_then_a_groups_videos_and_searches_them() {
    let e = env().await;
    e.videos();
    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "youtube.com/channel/ch1"})),
    )
    .await;
    let (s, lib) = e.parent("GET", "/api/parent/library", None).await;
    assert_eq!(s, StatusCode::OK, "{lib}");
    assert_eq!(lib["groups"].as_array().unwrap().len(), 1);
    assert_eq!(lib["groups"][0]["key"], "ch1");
    assert_eq!(lib["groups"][0]["count"], 2);
    let (_, vids) = e
        .parent(
            "GET",
            "/api/parent/library/videos?group=ch1&sort=plays",
            None,
        )
        .await;
    assert_eq!(vids["total"], 2);
    assert_eq!(vids["videos"][0]["plays"], 0);
    let (s, by_title) = e
        .parent(
            "GET",
            "/api/parent/library/videos?group=ch1&sort=title",
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(by_title["total"], 2);
    let (s, _) = e
        .parent("GET", "/api/parent/library/videos?group=ch1&sort=zz", None)
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, none) = e
        .parent("GET", "/api/parent/library?q=nomatchatall", None)
        .await;
    assert!(none["groups"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn the_library_videos_carry_their_duration_or_null() {
    let e = env().await;
    e.videos();
    e.family()
        .execute("UPDATE videos SET duration_s=423 WHERE youtube_id='v1'", [])
        .unwrap();
    e.family()
        .execute(
            "UPDATE videos SET duration_s=NULL WHERE youtube_id='v2'",
            [],
        )
        .unwrap();
    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "youtube.com/channel/ch1"})),
    )
    .await;
    let (_, vids) = e
        .parent(
            "GET",
            "/api/parent/library/videos?group=ch1&sort=title",
            None,
        )
        .await;
    assert_eq!(vids["videos"][0]["duration_s"], 423);
    assert!(vids["videos"][1]["duration_s"].is_null());
}

#[tokio::test]
async fn approving_a_more_from_channel_request_adds_a_policy_and_opens_the_channel() {
    let e = env().await;
    e.videos();
    let (child, tok) = e.child_with_device().await;
    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "https://youtu.be/v1", "child_id": child})),
    )
    .await;
    assert!(!granted(&e.child_play(&tok, "v2").await));
    e.family()
        .execute(
            "INSERT INTO requests(id,child_id,kind,youtube_id,created_at) VALUES ('r1',?1,'more-from-channel','v1',1)",
            [&child],
        )
        .unwrap();

    let (_, inbox) = e.parent("GET", "/api/parent/requests", None).await;
    assert_eq!(inbox.as_array().unwrap().len(), 1);
    assert_eq!(inbox[0]["channel_title"], "Chan");

    let (s, b) = e
        .parent(
            "POST",
            "/api/parent/requests/r1/resolve",
            Some(json!({"action": "allow-channel"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert!(granted(&e.child_play(&tok, "v2").await));
    let (_, pols) = e.parent("GET", "/api/parent/policies", None).await;
    assert_eq!(pols.as_array().unwrap().len(), 2);
    let (_, inbox) = e.parent("GET", "/api/parent/requests", None).await;
    assert!(inbox.as_array().unwrap().is_empty());
    let (s, _) = e
        .parent(
            "POST",
            "/api/parent/requests/r1/resolve",
            Some(json!({"action": "dismiss"})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "a resolved request is gone");
}

#[tokio::test]
async fn the_review_list_shows_what_policies_added_and_approving_clears_it() {
    let e = env().await;
    e.videos();
    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "youtube.com/channel/ch1"})),
    )
    .await;
    let (_, all) = e.parent("GET", "/api/parent/review", None).await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert_eq!(all[0]["policy_youtube_id"], "ch1");
    let (_, none) = e
        .parent("GET", "/api/parent/review?channel=ch2", None)
        .await;
    assert!(none.as_array().unwrap().is_empty());
    e.parent("POST", "/api/parent/videos/v1/approve", Some(json!({})))
        .await;
    let (_, left) = e.parent("GET", "/api/parent/review", None).await;
    assert_eq!(left.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_url_that_is_not_youtube_is_refused_and_a_preview_names_the_policy() {
    let e = env().await;
    let (s, _) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "https://example.com/x"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, p) = e
        .parent(
            "POST",
            "/api/parent/policies/preview",
            Some(json!({"url": "https://www.youtube.com/@Bluey"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (p["kind"].as_str(), p["youtube_id"].as_str()),
        (Some("channel"), Some("@Bluey"))
    );
}

#[tokio::test]
async fn removing_a_policy_stops_play() {
    let e = env().await;
    e.videos();
    let (_, tok) = e.child_with_device().await;
    let (_, p) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "youtube.com/channel/ch1"})),
        )
        .await;
    let id = p["id"].as_str().unwrap();
    assert!(granted(&e.child_play(&tok, "v1").await));
    let (s, _) = e
        .parent("DELETE", &format!("/api/parent/policies/{id}"), None)
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(!granted(&e.child_play(&tok, "v1").await));
    let (s, _) = e
        .parent("DELETE", &format!("/api/parent/policies/{id}"), None)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn children_budgets_devices_and_history_are_reachable() {
    let e = env().await;
    e.videos();
    let (child, tok) = e.child_with_device().await;
    let (s, b) = e
        .parent(
            "PUT",
            &format!("/api/parent/children/{child}/budget"),
            Some(json!({"video_equivalents": 2.0, "minutes_cap": 45,
                "cutoff_mid_play": false, "daily_windows": [["00:00", "23:59"]]})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    let (s, _) = e
        .parent(
            "PUT",
            &format!("/api/parent/children/{child}/budget"),
            Some(json!({"daily_windows": [["25:00", "19:00"]]})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "bad windows are refused");
    let (s, _) = e
        .parent(
            "PUT",
            &format!("/api/parent/children/{child}"),
            Some(json!({"name": "Ada", "avatar": "x", "tz": "Not/AZone"})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "bad tz is refused");

    let (_, kids) = e.parent("GET", "/api/parent/children", None).await;
    assert_eq!(kids[0]["budget"]["minutes_cap"], 45);
    assert_eq!(kids[0]["budget"]["daily_windows"][0][0], "00:00");
    assert_eq!(kids[0]["devices"].as_array().unwrap().len(), 1);

    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "youtube.com/channel/ch1"})),
    )
    .await;
    assert!(granted(&e.child_play(&tok, "v1").await));
    let (_, h) = e
        .parent(
            "GET",
            &format!("/api/parent/children/{child}/history"),
            None,
        )
        .await;
    assert_eq!(h[0]["title"], "one");

    let dev = kids[0]["devices"][0]["id"].as_str().unwrap();
    e.parent("POST", &format!("/api/parent/devices/{dev}/revoke"), None)
        .await;
    let (_, kids) = e.parent("GET", "/api/parent/children", None).await;
    assert!(kids[0]["devices"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn the_parent_api_needs_a_parent() {
    let e = env().await;
    let r = Request::get("/api/parent/policies")
        .body(Body::empty())
        .unwrap();
    assert_eq!(e.call(r).await.0, StatusCode::UNAUTHORIZED);
}

/// The worker's own allow-time fetch over recorded Data API answers; while `down` is set, every
/// call to the API fails.
fn fixture_ingest_unless(down: Arc<AtomicBool>) -> cubby_server::Ingest {
    Arc::new(move |conn: &Connection, policy: &str| {
        let t = if down.load(Ordering::SeqCst) {
            cubby_yt::FixtureTransport::default()
        } else {
            recorded()
        };
        cubby_worker::fetch_policy(conn, &t, now(), None, policy);
    })
}

fn fixture_ingest() -> cubby_server::Ingest {
    fixture_ingest_unless(Arc::default())
}

/// Channel `UCchan` (v1 to v5, v4 private), playlist `PLmix` (v5 and `pick`) and video `pick`.
fn recorded() -> cubby_yt::FixtureTransport {
    let mut t = cubby_yt::FixtureTransport::from_dir(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../cubby-yt/tests/fixtures"),
    )
    .unwrap();
    t.add(
        "playlistItems",
        &[
            ("part", "contentDetails"),
            ("playlistId", "PLmix"),
            ("maxResults", "50"),
        ],
        json!({"items": [{"contentDetails": {"videoId": "v5"}},
            {"contentDetails": {"videoId": "pick"}}]}),
    );
    let video = |id: &str| {
        json!({"id": id, "snippet": {"title": id, "channelId": "UCchan", "channelTitle": "Chan"},
            "contentDetails": {"duration": "PT4M"}, "status": {"privacyStatus": "public"}})
    };
    t.add(
        "videos",
        &[("part", "snippet,contentDetails,status"), ("id", "v5,pick")],
        json!({"items": [video("v5"), video("pick")]}),
    );
    // The playlist when `pick` was fetched moments ago.
    t.add(
        "videos",
        &[("part", "snippet,contentDetails,status"), ("id", "v5")],
        json!({"items": [video("v5")]}),
    );
    // The channel's uploads when v5 was fetched moments ago; v4 is not returned, as if private.
    t.add(
        "videos",
        &[
            ("part", "snippet,contentDetails,status"),
            ("id", "v1,v2,v3,v4"),
        ],
        json!({"items": [video("v1"), video("v2"), video("v3")]}),
    );
    t
}

const VIDEO_URL: &str = "https://youtu.be/pickpickpic";
const CHANNEL_URL: &str = "https://www.youtube.com/channel/UCchan";
const PLAYLIST_URL: &str = "https://www.youtube.com/playlist?list=PLmix";

/// What the child's home and search read from: the `playable` set for `child`.
fn playable(e: &Env, child: &str) -> Vec<String> {
    let mut ids: Vec<String> = cubby_db::browse::playable_videos(&e.family(), child)
        .unwrap()
        .into_iter()
        .map(|v| v.youtube_id)
        .collect();
    ids.sort();
    ids
}

impl Env {
    async fn allow(&self, url: &str) -> Value {
        let (s, p) = self
            .parent("POST", "/api/parent/policies", Some(json!({"url": url})))
            .await;
        assert_eq!(s, StatusCode::OK, "{p}");
        p
    }

    async fn remove(&self, policy: &Value) {
        let id = policy["id"].as_str().unwrap();
        let (s, b) = self
            .parent("DELETE", &format!("/api/parent/policies/{id}"), None)
            .await;
        assert_eq!(s, StatusCode::OK, "{b}");
    }

    async fn pending(&self) -> Value {
        let (_, pols) = self.parent("GET", "/api/parent/policies", None).await;
        pols[0]["pending"].clone()
    }
}

#[tokio::test]
async fn what_a_parent_allows_removes_or_blocks_reaches_the_child_without_a_worker_run() {
    let e = env_full(true, "", Some(fixture_ingest())).await;
    let (child, _) = e.child_with_device().await;
    assert!(playable(&e, &child).is_empty());

    let video = e.allow("https://youtu.be/pick").await;
    assert_eq!(video["pending"], false);
    assert_eq!(playable(&e, &child), ["pick"]);
    let playlist = e.allow(PLAYLIST_URL).await;
    assert_eq!(playlist["pending"], false);
    assert_eq!(playable(&e, &child), ["pick", "v5"]);
    // v5 is already known by now; the rest of its channel still arrives.
    let channel = e.allow(CHANNEL_URL).await;
    assert_eq!(channel["pending"], false);
    assert_eq!(playable(&e, &child), ["pick", "v1", "v2", "v3", "v5"]);

    e.remove(&channel).await;
    assert_eq!(
        playable(&e, &child),
        ["pick", "v5"],
        "the playlist keeps v5"
    );
    e.remove(&video).await;
    assert_eq!(playable(&e, &child), ["pick", "v5"], "and pick");
    e.parent("POST", "/api/parent/videos/pick/block", Some(json!({})))
        .await;
    assert_eq!(playable(&e, &child), ["v5"]);
    e.remove(&playlist).await;
    assert!(playable(&e, &child).is_empty());
}

#[tokio::test]
async fn allowing_the_channel_of_a_childs_request_fetches_it_at_once() {
    let down = Arc::new(AtomicBool::new(false));
    let e = env_full(true, "", Some(fixture_ingest_unless(down.clone()))).await;
    let (child, _) = e.child_with_device().await;
    e.family()
        .execute_batch(&format!(
            "INSERT INTO videos(youtube_id,title,channel_id,fetched_at)
                VALUES('v1','One','UCchan',0);
             INSERT INTO requests(id,child_id,kind,youtube_id,created_at)
                VALUES('r1','{child}','more-from-channel','v1',0),
                      ('r2','{child}','more-from-channel','v1',0)"
        ))
        .unwrap();
    let allow = || Some(json!({"action": "allow-channel"}));

    down.store(true, Ordering::SeqCst);
    let (s, b) = e
        .parent("POST", "/api/parent/requests/r1/resolve", allow())
        .await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(b["pending"], true, "told, though one video is known");
    assert_eq!(e.pending().await, true);

    down.store(false, Ordering::SeqCst);
    let (_, b) = e
        .parent("POST", "/api/parent/requests/r2/resolve", allow())
        .await;
    assert_eq!(b["pending"], false);
    assert_eq!(e.pending().await, false);
    assert_eq!(playable(&e, &child), ["v1", "v2", "v3", "v5"]);
}

#[tokio::test]
async fn a_failed_fetch_is_told_and_marked_until_a_later_one_succeeds() {
    for url in ["https://youtu.be/pick", CHANNEL_URL, PLAYLIST_URL] {
        let down = Arc::new(AtomicBool::new(true));
        let e = env_full(true, "", Some(fixture_ingest_unless(down.clone()))).await;
        assert_eq!(e.allow(url).await["pending"], true, "{url}");
        assert_eq!(e.pending().await, true, "{url}");

        // The API is back but the day's quota is spent.
        down.store(false, Ordering::SeqCst);
        e.family()
            .execute(
                "INSERT OR REPLACE INTO yt_quota VALUES(?1, 'videos', ?2)",
                rusqlite::params![(now() / 86_400).to_string(), cubby_yt::DAILY_QUOTA_LIMIT],
            )
            .unwrap();
        assert_eq!(e.allow(url).await["pending"], true, "{url}");

        cubby_worker::run_pass(&e.family(), recorded(), now() + 86_400, None);
        assert_eq!(e.pending().await, false, "{url}");
    }
}

#[tokio::test]
async fn without_ingest_an_allowed_video_is_pending_until_the_worker_runs() {
    let e = env().await;
    let (s, _) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "https://youtu.be/yebNIHKAC4A"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, pols) = e.parent("GET", "/api/parent/policies", None).await;
    assert_eq!(pols[0]["pending"], true);
}

#[tokio::test]
async fn the_parents_endpoint_lists_every_parent_of_the_family() {
    let e = env().await;
    Registry::open(&e.dir.join("data"))
        .unwrap()
        .add_parent(&e.family_id, "kim@gmail.com")
        .unwrap();
    let (s, body) = e.parent("GET", "/api/parent/parents", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body, json!(["kim@gmail.com", PARENT]));
}

/// A resolver backed by a fake Data API that knows one channel, by handle and by username.
fn fixture_resolver() -> cubby_server::ChannelResolver {
    std::sync::Arc::new(
        |conn: &Connection, l: &cubby_core::policy_url::ChannelLookup| {
            let mut t = cubby_yt::FixtureTransport::default();
            let found = json!({"items": [{"id": "UCxgpotnLEd1OeAo5t8f2XLQ",
            "snippet": {"title": "Skye's Pup Squad"}}]});
            t.add(
                "channels",
                &[("part", "snippet"), ("forHandle", "@SkyesPupSquad")],
                found.clone(),
            );
            t.add(
                "channels",
                &[("part", "snippet"), ("forUsername", "skyeold")],
                found,
            );
            t.add(
                "channels",
                &[("part", "snippet"), ("forHandle", "@nobodyhere")],
                json!({"pageInfo": {"totalResults": 0}}),
            );
            cubby_worker::lookup_channel(conn, &t, now(), l).map_err(|e| e.to_string())
        },
    )
}

#[tokio::test]
async fn a_channel_added_by_handle_is_stored_under_its_uc_id() {
    let e = env_hooks(true, "", None, Some(fixture_resolver())).await;
    for url in [
        "https://www.youtube.com/@SkyesPupSquad",
        "https://www.youtube.com/c/SkyesPupSquad",
        "https://www.youtube.com/user/skyeold",
    ] {
        let (s, p) = e
            .parent("POST", "/api/parent/policies", Some(json!({"url": url})))
            .await;
        assert_eq!(s, StatusCode::OK, "{url}: {p}");
        assert_eq!(p["youtube_id"], "UCxgpotnLEd1OeAo5t8f2XLQ", "{url}");
        assert_eq!(p["title"], "Skye's Pup Squad", "{url}");
    }
    let (_, pols) = e.parent("GET", "/api/parent/policies", None).await;
    assert_eq!(pols.as_array().unwrap().len(), 1, "one channel, one policy");
    assert_eq!(pols[0]["youtube_id"], "UCxgpotnLEd1OeAo5t8f2XLQ");
    assert_eq!(pols[0]["title"], "@SkyesPupSquad");
}

#[tokio::test]
async fn the_preview_shows_the_channel_title() {
    let e = env_hooks(true, "", None, Some(fixture_resolver())).await;
    let (s, p) = e
        .parent(
            "POST",
            "/api/parent/policies/preview",
            Some(json!({"url": "https://www.youtube.com/@SkyesPupSquad"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert_eq!(p["title"], "Skye's Pup Squad");
    assert_eq!(p["youtube_id"], "UCxgpotnLEd1OeAo5t8f2XLQ");
}

#[tokio::test]
async fn an_unknown_handle_is_a_400_with_a_message_and_stores_nothing() {
    let e = env_hooks(true, "", None, Some(fixture_resolver())).await;
    for path in ["/api/parent/policies", "/api/parent/policies/preview"] {
        let (s, p) = e
            .parent(
                "POST",
                path,
                Some(json!({"url": "https://www.youtube.com/@nobodyhere"})),
            )
            .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{path}: {p}");
        assert_eq!(p["error"], "no YouTube channel was found for @nobodyhere");
    }
    let (_, pols) = e.parent("GET", "/api/parent/policies", None).await;
    assert_eq!(pols.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn progress_reports_used_and_left_against_the_budget_and_who_is_watching() {
    let e = env().await;
    e.videos();
    let (child, _tok) = e.child_with_device().await;
    let (s, _) = e
        .parent(
            "PUT",
            &format!("/api/parent/children/{child}/budget"),
            Some(json!({"video_equivalents": 3.0, "minutes_cap": 60})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let t = now();
    let tz: String = e
        .family()
        .query_row("SELECT tz FROM children LIMIT 1", [], |r| r.get(0))
        .unwrap();
    let today = cubby_core::budget::day_start(&tz, t);
    let dev: String = e
        .family()
        .query_row("SELECT id FROM devices LIMIT 1", [], |r| r.get(0))
        .unwrap();
    e.family()
        .execute(
            "INSERT INTO play_grants(id,child_id,device_id,youtube_id,granted_at,last_beat_at,watched_s,charge,ended_at,end_reason) VALUES
             ('g1',?1,?2,'v1',?3,?3,300,0.5,?3,'ended'),
             ('g2',?1,?2,'v2',?4,?4,600,1.0,?4,'ended')",
            rusqlite::params![child, dev, today + 1, today + 2],
        )
        .unwrap();

    let (s, p) = e.parent("GET", "/api/parent/progress", None).await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let k = &p[0];
    assert_eq!(k["child_id"], child.as_str());
    assert_eq!(k["videos"]["limit"], 3.0);
    assert_eq!(k["videos"]["used"], 1.5);
    assert_eq!(k["videos"]["left"], 1.5);
    assert_eq!(k["minutes"]["limit"], 60.0);
    assert_eq!(k["minutes"]["used"], 15.0);
    assert_eq!(k["minutes"]["left"], 45.0);
    assert_eq!(
        k["resets_at"],
        cubby_core::budget::next_midnight(&tz, t),
        "the reset is the next local midnight, not a rolling 24 h"
    );
    assert_eq!(k["window"]["restricted"], false);
    assert!(k["watching"].is_null());

    e.family()
        .execute(
            "INSERT INTO play_grants(id,child_id,device_id,youtube_id,granted_at,last_beat_at,watched_s,charge)
             VALUES ('g3',?1,?2,'v1',?3,?4,120,0.2)",
            rusqlite::params![child, dev, t - 130, t - 5],
        )
        .unwrap();
    let (_, p) = e.parent("GET", "/api/parent/progress", None).await;
    assert_eq!(p[0]["watching"]["title"], "one");
    assert_eq!(p[0]["watching"]["minutes"], 2.0);
}

#[tokio::test]
async fn progress_says_no_limit_for_unlimited_budgets() {
    let e = env().await;
    let (_child, _tok) = e.child_with_device().await;
    let (_, p) = e.parent("GET", "/api/parent/progress", None).await;
    assert!(p[0]["videos"]["limit"].is_null());
    assert!(p[0]["videos"]["left"].is_null());
    assert!(p[0]["minutes"]["limit"].is_null());
    assert!(p[0]["resets_at"].is_null());
}

fn tile_ids(v: &Value) -> Vec<String> {
    let mut out = vec![];
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                if let Some(id) = m.get("youtube_id").or(m.get("id")).and_then(Value::as_str) {
                    out.push(id.to_string());
                }
                m.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out.sort();
    out.dedup();
    out
}

#[tokio::test]
async fn channel_rules_allow_only_the_episode_count_live_and_judge_new_uploads() {
    let e = env().await;
    e.family()
        .execute_batch(
            "INSERT INTO videos(youtube_id,title,channel_id,channel_title,duration_s,fetched_at) VALUES
             ('short','Clip train','chr','Rails',45,1),('ep','Episode train','chr','Rails',1500,2),
             ('comp','Train compilation','chr','Rails',5400,3);",
        )
        .unwrap();
    let (_, tok) = e.child_with_device().await;
    let (s, p) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "https://www.youtube.com/channel/chr"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{p}");
    let pid = p["id"].as_str().unwrap().to_string();
    let rules = json!({"exclude_shorts": true, "max_minutes": 30});

    // The live count before saving, with the excluded list; nothing changes for the child yet.
    let (s, n) = e
        .parent(
            "POST",
            &format!("/api/parent/policies/{pid}/rules/preview"),
            Some(rules.clone()),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{n}");
    assert_eq!(
        (n["allowed"].clone(), n["excluded"].clone()),
        (json!(1), json!(2))
    );
    assert_eq!(tile_ids(&n["excluded_videos"]), ["comp", "short"]);
    assert!(granted(&e.child_play(&tok, "short").await));

    let (s, saved) = e
        .parent(
            "PUT",
            &format!("/api/parent/policies/{pid}/rules"),
            Some(rules),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{saved}");
    assert_eq!(saved["counts"]["excluded"], 2);
    let (_, pols) = e.parent("GET", "/api/parent/policies", None).await;
    assert_eq!(pols[0]["rules"]["max_minutes"], 30.0);
    assert_eq!(pols[0]["excluded_count"], 2);

    // The child no longer sees or plays the excluded videos, in the grid or in search.
    let get = |path: &'static str| {
        let r = Request::get(path)
            .header("authorization", format!("Bearer {tok}"))
            .body(Body::empty())
            .unwrap();
        e.call(r)
    };
    assert_eq!(tile_ids(&get("/api/child/home").await.1), ["ep"]);
    assert_eq!(tile_ids(&get("/api/child/search?q=train").await.1), ["ep"]);
    assert_eq!(e.child_play(&tok, "comp").await["refused"], "not-allowed");
    assert!(granted(&e.child_play(&tok, "ep").await));

    // A later upload is judged when it arrives: the matching one shows, the other stays hidden.
    e.family()
        .execute_batch(&format!(
            "INSERT INTO videos(youtube_id,title,channel_id,channel_title,duration_s,fetched_at) VALUES
             ('new-ok','Train 5','chr','Rails',1200,9),('new-long','Train movie','chr','Rails',7200,9);
             INSERT INTO allowed_videos(youtube_id,child_id,policy_id,state,changed_at) VALUES
             ('new-ok',NULL,'{pid}','auto-allowed',9),('new-long',NULL,'{pid}','auto-allowed',9);"
        ))
        .unwrap();
    assert_eq!(tile_ids(&get("/api/child/home").await.1), ["ep", "new-ok"]);

    // Allowing one excluded video outright overrides the rules.
    let (s, _) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "https://www.youtube.com/watch?v=comp"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(granted(&e.child_play(&tok, "comp").await));

    let (s, _) = e
        .parent("PUT", "/api/parent/policies/nope/rules", Some(json!({})))
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = e
        .parent(
            "PUT",
            &format!("/api/parent/policies/{pid}/rules"),
            Some(json!({"max_minutes": -1})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_extra_grant_raises_the_limits_and_is_listed_with_who_gave_it() {
    let e = env().await;
    let (child, _tok) = e.child_with_device().await;
    e.parent(
        "PUT",
        &format!("/api/parent/children/{child}/budget"),
        Some(json!({"video_equivalents": 3.0, "minutes_cap": 60})),
    )
    .await;
    let path = format!("/api/parent/children/{child}/extra");
    let (s, _) = e.parent("POST", &path, Some(json!({"minutes": 15}))).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = e
        .parent("POST", &path, Some(json!({"videos": 1, "note": "chores"})))
        .await;
    assert_eq!(s, StatusCode::OK);

    let (_, p) = e.parent("GET", "/api/parent/progress", None).await;
    let k = &p[0];
    assert_eq!(k["videos"]["limit"], 4.0);
    assert_eq!(k["minutes"]["limit"], 75.0);
    assert_eq!(k["grants"].as_array().unwrap().len(), 2);
    assert_eq!(k["grants"][0]["note"], "chores");
    assert_eq!(k["grants"][0]["by"], PARENT);
    assert!(k["grants"][0]["expires_at"].as_i64().unwrap() > now());
}

#[tokio::test]
async fn an_empty_or_absurd_extra_grant_is_refused() {
    let e = env().await;
    let (child, _tok) = e.child_with_device().await;
    let path = format!("/api/parent/children/{child}/extra");
    for body in [json!({}), json!({"minutes": -5}), json!({"videos": 5000})] {
        let (s, _) = e.parent("POST", &path, Some(body)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
    }
    let (s, _) = e
        .parent(
            "POST",
            "/api/parent/children/nobody/extra",
            Some(json!({"videos": 1})),
        )
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_child_request_reaches_the_parent_inbox_once() {
    let e = env().await;
    e.videos();
    let (child, tok) = e.child_with_device().await;
    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "https://youtu.be/v1", "child_id": child})),
    )
    .await;
    let post = |tok: String, body: Value| {
        let e = &e;
        async move {
            let r = Request::post("/api/child/request")
                .header("authorization", format!("Bearer {tok}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            e.call(r).await
        }
    };
    let (s, a) = post(tok.clone(), json!({"kind": "like", "youtube_id": "v1"})).await;
    assert_eq!(s, StatusCode::OK, "{a}");
    let (s, b) = post(tok.clone(), json!({"kind": "like", "youtube_id": "v1"})).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    assert_eq!(a["id"], b["id"], "a duplicate open request is the same row");
    let (_, inbox) = e.parent("GET", "/api/parent/requests", None).await;
    assert_eq!(inbox.as_array().unwrap().len(), 1, "{inbox}");
    assert_eq!(inbox[0]["kind"], "like");
    assert_eq!(inbox[0]["youtube_id"], "v1");
    assert_eq!(inbox[0]["child_name"], "Ada");

    let (s, _) = post(tok.clone(), json!({"kind": "like", "youtube_id": "w1"})).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a video the child may not watch");
    let (s, _) = post(tok.clone(), json!({"kind": "nope", "youtube_id": "v1"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = post("bad".into(), json!({"kind": "like", "youtube_id": "v1"})).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (_, inbox) = e.parent("GET", "/api/parent/requests", None).await;
    assert_eq!(inbox.as_array().unwrap().len(), 1);
}

impl Env {
    async fn child_get(&self, token: &str, path: &str) -> (StatusCode, Value) {
        let r = Request::get(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        self.call(r).await
    }
}

#[tokio::test]
async fn once_the_grace_is_over_the_child_api_refuses_browsing_until_a_grant() {
    let e = env().await;
    e.videos();
    let (child, tok) = e.child_with_device().await;
    e.parent(
        "POST",
        "/api/parent/policies",
        Some(json!({"url": "https://www.youtube.com/channel/ch1"})),
    )
    .await;
    let (s, _) = e
        .parent(
            "PUT",
            &format!("/api/parent/children/{child}/budget"),
            Some(json!({"video_equivalents": 0.0})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);

    // Budget spent: browsing works for the grace, with the countdown, and play is refused.
    let (s, home) = e.child_get(&tok, "/api/child/home").await;
    assert_eq!(s, StatusCode::OK, "{home}");
    assert_eq!(home["limit"]["state"], "grace");
    assert!(home["limit"]["grace_left_s"].as_i64().unwrap() > 100);
    assert_eq!(e.child_play(&tok, "v1").await["refused"], "out-of-videos");
    assert_eq!(
        e.child_get(&tok, "/api/child/search?q=one").await.0,
        StatusCode::OK
    );

    // The grace is a family setting.
    let (s, _) = e
        .parent(
            "PUT",
            "/api/parent/settings",
            Some(json!({"grace_minutes": 5})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (_, st) = e.parent("GET", "/api/parent/settings", None).await;
    assert_eq!(st["grace_minutes"], 5.0);
    let (_, home) = e.child_get(&tok, "/api/child/home").await;
    assert!(home["limit"]["grace_left_s"].as_i64().unwrap() > 200);
    let (s, _) = e
        .parent(
            "PUT",
            "/api/parent/settings",
            Some(json!({"grace_minutes": 99})),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // Ten minutes on, the grace is over: every browse call is refused, on any device.
    e.family()
        .execute("UPDATE limit_reached SET reached_at = reached_at - 600", [])
        .unwrap();
    for p in [
        "/api/child/home",
        "/api/child/search?q=one",
        "/api/child/next?after=v1",
        "/api/child/recent",
    ] {
        let (s, v) = e.child_get(&tok, p).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{p}");
        assert_eq!(v["error"], "locked");
        assert_eq!(v["limit"]["state"], "locked");
    }

    // A parent grant lifts it at once.
    let (s, _) = e
        .parent(
            "POST",
            &format!("/api/parent/children/{child}/extra"),
            Some(json!({"videos": 1})),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, home) = e.child_get(&tok, "/api/child/home").await;
    assert_eq!(s, StatusCode::OK, "{home}");
    assert_eq!(home["limit"]["state"], "open");
}

#[tokio::test]
async fn removing_a_grant_appends_a_reversal_and_lowers_the_limits() {
    let e = env().await;
    let (child, _tok) = e.child_with_device().await;
    e.parent(
        "PUT",
        &format!("/api/parent/children/{child}/budget"),
        Some(json!({"video_equivalents": 3.0, "minutes_cap": 60})),
    )
    .await;
    let path = format!("/api/parent/children/{child}/extra");
    e.parent("POST", &path, Some(json!({"minutes": 15}))).await;
    let (_, g) = e.parent("POST", &path, Some(json!({"videos": 1}))).await;
    let gid = g["id"].as_str().unwrap().to_string();

    let (s, _) = e.parent("DELETE", &format!("{path}/{gid}"), None).await;
    assert_eq!(s, StatusCode::OK);
    // Removing twice is a no-op.
    let (s, _) = e.parent("DELETE", &format!("{path}/{gid}"), None).await;
    assert_eq!(s, StatusCode::OK);

    let (_, p) = e.parent("GET", "/api/parent/progress", None).await;
    let k = &p[0];
    assert_eq!(k["videos"]["limit"], 3.0);
    assert_eq!(k["minutes"]["limit"], 75.0);
    let grants = k["grants"].as_array().unwrap();
    assert_eq!(grants.len(), 2);
    let removed: Vec<_> = grants.iter().filter(|g| g["removed_at"].is_i64()).collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0]["id"], gid);
    assert_eq!(removed[0]["removed_by"], PARENT);
    assert_eq!(removed[0]["videos"], 1.0);
}

#[tokio::test]
async fn a_grant_that_is_not_this_childs_cannot_be_removed() {
    let e = env().await;
    let (child, _tok) = e.child_with_device().await;
    let path = format!("/api/parent/children/{child}/extra");
    let (s, _) = e.parent("DELETE", &format!("{path}/nonesuch"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _) = e
        .parent("DELETE", "/api/parent/children/nobody/extra/nonesuch", None)
        .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

/// Every route the sources register for a method that can change something, except the ones the
/// session cookie does not let in (`/api/child/*`) and sign-out. Read from the code, so a new route
/// is tested without being named here.
fn changing_routes() -> Vec<(&'static str, String)> {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = vec![];
    for file in std::fs::read_dir(src).unwrap() {
        let code = std::fs::read_to_string(file.unwrap().path()).unwrap();
        for unread in [".nest(", ".route_service(", "MethodFilter"] {
            assert!(!code.contains(unread), "teach this scan about {unread}");
        }
        for call in code.split(".route(").skip(1) {
            let mut depth = 1;
            let end = call.find(|c| {
                depth += i32::from(c == '(') - i32::from(c == ')');
                depth == 0
            });
            let call = &call[..end.unwrap()];
            let path = call.split('"').nth(1).expect("a literal route path");
            if path.starts_with("/api/child/") || path == "/auth/logout" {
                continue;
            }
            for (router, method) in [
                ("post", "POST"),
                ("put", "PUT"),
                ("patch", "PATCH"),
                ("delete", "DELETE"),
                ("any", "POST"),
            ] {
                let registered = call
                    .match_indices(&format!("{router}("))
                    .any(|(i, _)| !call[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_'));
                if registered {
                    out.push((method, path.to_string()));
                }
            }
        }
    }
    out
}

/// `path` with every `{...}` segment replaced by `id`.
fn with_id(path: &str, id: &str) -> String {
    path.split('/')
        .map(|s| if s.starts_with('{') { id } else { s })
        .collect::<Vec<_>>()
        .join("/")
}

/// Every row of the family's database.
fn everything(e: &Env) -> Vec<String> {
    let c = e.family();
    let tables: Vec<String> = c
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut out = vec![];
    for t in tables {
        let mut q = c.prepare(&format!("SELECT * FROM \"{t}\"")).unwrap();
        let n = q.column_count();
        let mut rows = q.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let cells: Vec<rusqlite::types::Value> = (0..n).map(|i| r.get(i).unwrap()).collect();
            out.push(format!("{t} {cells:?}"));
        }
    }
    out
}

impl Env {
    async fn send(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> StatusCode {
        let mut r = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        self.call(r.body(Body::from("{}")).unwrap()).await.0
    }
}

#[tokio::test]
async fn a_change_the_cookie_would_let_in_from_another_site_is_refused_on_every_route() {
    let e = env().await;
    e.videos();
    let (child, _) = e.child_with_device().await;
    let (_, policy) = e
        .parent(
            "POST",
            "/api/parent/policies",
            Some(json!({"url": "youtube.com/channel/ch1"})),
        )
        .await;
    let (_, kids) = e.parent("GET", "/api/parent/children", None).await;
    let device = kids[0]["devices"][0]["id"].as_str().unwrap();
    let ids = [&child, device, policy["id"].as_str().unwrap(), "v1"];

    let cookie = e.parent_session().await;
    let hostile: [&[(&str, &str)]; 8] = [
        &[("origin", "https://notes.example")],
        &[("origin", "https://evil.test")],
        &[("origin", "http://cubby.example")],
        &[("origin", "null")],
        &[],
        &[("sec-fetch-site", "same-site")],
        &[
            ("origin", "https://notes.example"),
            ("sec-fetch-site", "same-origin"),
        ],
        &[
            ("origin", "https://notes.example"),
            ("authorization", "Bearer made-up"),
        ],
    ];
    let routes = changing_routes();
    assert!(
        routes.contains(&("POST", "/api/parent/videos/{id}/approve".to_string())),
        "the scan found {routes:?}"
    );
    let before = everything(&e);
    for (method, route) in &routes {
        for id in ids {
            let path = with_id(route, id);
            for from in hostile {
                let mut headers = vec![("cookie", cookie.as_str())];
                headers.extend_from_slice(from);
                assert_eq!(
                    e.send(method, &path, &headers).await,
                    StatusCode::FORBIDDEN,
                    "{method} {path} {from:?}"
                );
            }
        }
    }
    assert_eq!(
        everything(&e),
        before,
        "a refused request changed something"
    );

    for (method, route) in &routes {
        let path = with_id(route, "ghost");
        for from in [
            ("origin", support::BASE_URL),
            ("sec-fetch-site", "same-origin"),
        ] {
            let s = e
                .send(method, &path, &[("cookie", cookie.as_str()), from])
                .await;
            assert!(
                s != StatusCode::FORBIDDEN && s != StatusCode::UNAUTHORIZED,
                "{method} {path} {from:?}: {s}"
            );
        }
    }
}

#[tokio::test]
async fn devices_sign_out_and_dead_sessions_are_not_held_to_the_origin() {
    let e = env().await;
    let cookie = e.parent_session().await;
    let (_, c) = e
        .parent(
            "POST",
            "/api/parent/children",
            Some(json!({"name": "Ada", "tz": "UTC"})),
        )
        .await;
    let id = c["id"].as_str().unwrap();
    let (_, code) = e
        .parent("POST", &format!("/api/parent/children/{id}/pairing"), None)
        .await;
    let r = Request::post("/api/child/pair")
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body(Body::from(json!({"code": code["code"]}).to_string()))
        .unwrap();
    let (s, paired) = e.call(r).await;
    assert_eq!(s, StatusCode::OK, "{paired}");
    let bearer = format!("Bearer {}", paired["token"].as_str().unwrap());
    let r = Request::post("/api/child/play")
        .header("cookie", &cookie)
        .header("authorization", bearer)
        .header("content-type", "application/json")
        .body(Body::from(json!({"youtube_id": "v1"}).to_string()))
        .unwrap();
    let (s, played) = e.call(r).await;
    assert_eq!(s, StatusCode::OK, "{played}");

    let foreign = ("origin", "https://evil.test");
    let add = "/api/parent/children";
    assert_eq!(
        e.send("POST", add, &[("cookie", "cubby_session=stale"), foreign])
            .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        e.send("POST", "/auth/logout", &[("cookie", &cookie), foreign])
            .await,
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        e.send("POST", add, &[("cookie", &cookie), foreign]).await,
        StatusCode::UNAUTHORIZED,
        "signed out"
    );
}
