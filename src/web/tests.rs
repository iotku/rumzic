use std::io::Write;
use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use super::*;
use crate::player;
use crate::types::{
    Announcer, NowPlaying, Playback, Station, StreamControl, StreamEnd, StreamFactory, Track, UserError,
};

/// Plays everything forever without making a sound
struct Silence;

struct Silent(#[allow(dead_code)] oneshot::Sender<StreamEnd>);

impl StreamFactory for Silence {
    fn start(
        &self,
        _track: &Track,
        _volume: f32,
        ended: oneshot::Sender<StreamEnd>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        Ok(Box::new(Silent(ended)))
    }
    fn start_station(
        &self,
        _station: &Station,
        _volume: f32,
        ended: oneshot::Sender<StreamEnd>,
        title: watch::Sender<Option<String>>,
    ) -> Result<Box<dyn StreamControl>, UserError> {
        title.send_replace(Some("Song".into()));
        Ok(Box::new(Silent(ended)))
    }
    fn preload(&self, _track: Option<&Track>) {}
}

#[async_trait::async_trait]
impl StreamControl for Silent {
    fn set_volume(&self, _volume: f32) {}
    fn played(&self) -> Duration {
        Duration::from_secs(1)
    }
    async fn stop(self: Box<Self>) {}
}

#[async_trait::async_trait]
impl Announcer for Silence {
    fn say(&self, _html: String) {}
    fn set_comment(&self, _html: String) {}
    async fn render(&self, _now_playing: &NowPlaying) -> String {
        String::new()
    }
    fn render_station(&self, _station: &Station, _title: Option<&str>) -> String {
        String::new()
    }
}

struct Page {
    client: Client,
    address: String,
    dependencies: Dependencies,
    _dir: tempfile::TempDir,
}

impl Page {
    async fn new(password: Option<&str>) -> Page {
        Page::with_host(password, None).await
    }

    async fn with_host(password: Option<&str>, host: Option<&str>) -> Page {
        let dir = tempfile::tempdir().unwrap();
        let db = rusqlite::Connection::open(dir.path().join("media.db")).unwrap();
        db.execute_batch(crate::library::schema::CREATE).unwrap();
        for name in ["a", "b", "c"] {
            let path = format!("/music/Album/{name}.mp3");
            db.execute("INSERT INTO music VALUES ('Artist', 'Album', ?, ?)", [name, &path])
                .unwrap();
        }
        let whitelist = dir.path().join("whitelist.txt");
        let mut file = std::fs::File::create(&whitelist).unwrap();
        writeln!(file, "https://www.youtube.com/").unwrap();

        let library = Library::open(dir.path().join("media.db"));
        let dependencies = Dependencies {
            player: Player::spawn(
                player::Dependencies {
                    streams: Arc::new(Silence),
                    catalog: Arc::new(library.clone()),
                    announcer: Arc::new(Silence),
                },
                0.5,
                Vec::new(),
            ),
            library,
            lookup: Arc::new(YtDlp::new(whitelist)),
            stations: Arc::new(Stations::open(dir.path()).unwrap()),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let router = router(dependencies.clone(), password.map(String::from), host.map(String::from));
        tokio::spawn(async move { axum::serve(listener, router).await });
        Page {
            client: Client::builder().no_proxy().build().unwrap(),
            address,
            dependencies,
            _dir: dir,
        }
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client.request(method, format!("http://{}{path}", self.address))
    }

    async fn get(&self, path: &str) -> Value {
        let response = self.request(Method::GET, path).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        parse(response).await
    }

    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let request = self
            .request(Method::POST, path)
            .header("Content-Type", "application/json");
        let response = request.body(body.to_string()).send().await.unwrap();
        (response.status(), parse(response).await)
    }

    async fn ok(&self, path: &str, body: Value) -> Value {
        let (status, result) = self.post(path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {result}");
        result
    }

    async fn queue(&self) -> String {
        let items = self.dependencies.player.remaining().await;
        let names: Vec<_> = items.iter().map(|item| item.track.human.as_str()).collect();
        names.join(", ").replace("Artist - ", "")
    }
}

async fn parse(response: reqwest::Response) -> Value {
    let text = response.text().await.unwrap();
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

#[tokio::test]
async fn queueing() {
    let page = Page::new(None).await;
    let tracks = page.get("/api/album?folder=/music/Album&album=Album").await;
    let ids: Vec<_> = tracks["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|track| &track["id"])
        .collect();
    let add = |position: &str, items: Value| page.post("/api/queue/add", json!({"position": position, "items": items}));

    let (_, result) = add("end", json!([{"track": ids[2]}, {"track": ids[0]}])).await;
    assert_eq!(result, json!({"added": 2, "full": false}));
    assert_eq!(page.queue().await, "c, a");
    add("next", json!([{"album": {"folder": "/music/Album", "album": "Album"}}])).await;
    assert_eq!(page.queue().await, "c, a, b, c, a");
    let link =
        json!([{"link": {"url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "title": " <b>\n", "seconds": 5}}]);
    add("now", link).await;
    assert_eq!(page.queue().await, "<b>, a, b, c, a");
    let duration = page.dependencies.player.remaining().await[0].track.duration;
    assert_eq!(duration, Some(Duration::from_secs(5)));

    for (items, error) in [
        (json!([]), "There's nothing to add"),
        (json!([{"track": 999}]), "There's nothing to add"),
        (json!([{"folder": "/etc"}]), "There's nothing to add"),
        (
            json!([{"link": {"url": "file:///etc/passwd", "title": "x"}}]),
            "URL doesn't meet whitelist",
        ),
        (
            json!([{"link": {"url": "/etc/passwd", "title": "x"}}]),
            "URL doesn't meet whitelist",
        ),
        (
            json!([{"link": {"url": "https://example.com/", "title": "x"}}]),
            "URL doesn't meet whitelist",
        ),
    ] {
        assert_eq!(
            add("end", items).await,
            (StatusCode::BAD_REQUEST, json!({"error": error}))
        );
    }

    let id = |index: usize| {
        let player = page.dependencies.player.clone();
        async move { player.remaining().await[index].id.0 }
    };
    page.ok("/api/queue/move", json!({"ids": [id(3).await], "before": id(1).await}))
        .await;
    assert_eq!(page.queue().await, "<b>, c, a, b, a");
    page.ok("/api/queue/remove", json!({"ids": [id(2).await, id(4).await]}))
        .await;
    assert_eq!(page.queue().await, "<b>, c, b");
    page.ok("/api/queue/play", json!({"id": id(2).await})).await;
    assert_eq!(page.queue().await, "b, c");
    assert_eq!(
        page.post("/api/queue/play", json!({"id": 999})).await.0,
        StatusCode::BAD_REQUEST
    );
    page.ok("/api/queue/clear", json!({})).await;
    assert_eq!(page.queue().await, "b");
}

#[tokio::test]
async fn state_is_pushed() {
    let page = Page::new(None).await;
    let mut events = page.request(Method::GET, "/api/events").send().await.unwrap();
    let mut next = async || loop {
        let chunk = tokio::time::timeout(Duration::from_secs(5), events.chunk())
            .await
            .unwrap();
        let text = String::from_utf8(chunk.unwrap().unwrap().to_vec()).unwrap();
        if let Some(data) = text.strip_prefix("data: ") {
            break serde_json::from_str::<Value>(data.trim()).unwrap();
        }
    };
    let state = next().await;
    assert_eq!((&state["status"], &state["queue"]), (&json!("stopped"), &json!([])));
    page.ok(
        "/api/queue/add",
        json!({"position": "end", "items": [{"folder": "/music"}]}),
    )
    .await;
    let state = next().await;
    assert_eq!(state["status"], "playing");
    assert_eq!(state["queue"][0]["title"], "Artist - a");
    assert!(!state.to_string().contains("/music"));

    let station = page
        .ok("/api/stations", json!({"name": "S", "url": "http://localhost/"}))
        .await;
    page.ok("/api/stations/play", json!({"id": station["id"]})).await;
    let state = next().await;
    assert_eq!(
        (&state["station"]["name"], &state["station_title"]),
        (&json!("S"), &json!("Song"))
    );
    page.ok("/api/volume", json!({"volume": 70})).await;
    let state = next().await;
    assert_eq!(state["volume"], 70.0);

    page.dependencies.library.reload().unwrap();
    let reloaded = next().await;
    assert_ne!(reloaded["library"], state["library"]);
    assert_eq!(reloaded["volume"], 70.0);
}

#[tokio::test]
async fn stations_are_managed() {
    let page = Page::new(None).await;
    let amount = async || page.get("/api/stations").await["stations"].as_array().unwrap().len();
    let before = amount().await;
    let new = json!({"name": "S", "url": "https://example.com/live", "use_ytdlp": true});
    assert_eq!(
        page.post("/api/stations", new).await.0,
        StatusCode::BAD_REQUEST,
        "isn't whitelisted"
    );
    let new = json!({"name": "S", "url": "https://www.youtube.com/watch?v=x", "use_ytdlp": true});
    page.ok("/api/stations", new).await;
    assert_eq!(amount().await, before + 1);
    page.ok("/api/stations/remove", json!({"id": "s"})).await;
    assert_eq!(amount().await, before);
    assert_eq!(
        page.post("/api/stations/play", json!({"id": "s"})).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn other_websites_are_refused() {
    let page = Page::new(None).await;
    let status = async |request: RequestBuilder| request.send().await.unwrap().status();
    let stop = || page.request(Method::POST, "/api/stop");
    let json = "application/json";
    let own = format!("http://{}", page.address);
    assert_eq!(status(stop()).await, StatusCode::FORBIDDEN);
    assert_eq!(
        status(stop().header("Content-Type", "text/plain")).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(status(stop().header("Content-Type", json)).await, StatusCode::OK);
    assert_eq!(
        status(stop().header("Content-Type", json).header("Origin", own)).await,
        StatusCode::OK
    );
    for origin in ["http://evil.example", "null", "http://127.0.0.1"] {
        let request = stop().header("Content-Type", json).header("Origin", origin);
        assert_eq!(status(request).await, StatusCode::FORBIDDEN, "{origin}");
    }
    for (host, expected) in [
        ("evil.example", StatusCode::FORBIDDEN),
        ("localhost.evil.example:8080", StatusCode::FORBIDDEN),
        ("localhost:8080", StatusCode::OK),
        ("192.168.0.2", StatusCode::OK),
        ("[::1]:8080", StatusCode::OK),
    ] {
        let request = page.request(Method::GET, "/api/stations").header("Host", host);
        assert_eq!(status(request).await, expected, "{host}");
    }
    let response = page.request(Method::GET, "/").send().await.unwrap();
    assert!(
        response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'none'")
    );
}

#[tokio::test]
async fn reverse_proxy() {
    let page = Page::with_host(None, Some("music.example")).await;
    for (host, expected) in [
        ("music.example", StatusCode::OK),
        ("Music.Example:443", StatusCode::OK),
        ("localhost", StatusCode::OK),
        ("other.example", StatusCode::FORBIDDEN),
        ("music.example.org", StatusCode::FORBIDDEN),
    ] {
        let request = page.request(Method::GET, "/api/stations").header("Host", host);
        assert_eq!(request.send().await.unwrap().status(), expected, "{host}");
    }
    for (origin, expected) in [
        ("https://music.example", StatusCode::OK),
        ("https://other.example", StatusCode::FORBIDDEN),
    ] {
        let request = page
            .request(Method::POST, "/api/stop")
            .header("Host", "music.example")
            .header("Origin", origin)
            .header("Content-Type", "application/json");
        assert_eq!(request.body("{}").send().await.unwrap().status(), expected, "{origin}");
    }
}

#[tokio::test]
async fn password() {
    let page = Page::new(Some("pässword")).await;
    for path in ["/", "/app.js", "/api/events", "/api/stations"] {
        let response = page.request(Method::GET, path).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert!(response.headers().contains_key("www-authenticate"));
    }
    for (password, expected) in [
        ("", StatusCode::UNAUTHORIZED),
        ("password", StatusCode::UNAUTHORIZED),
        ("pässword", StatusCode::OK),
    ] {
        let request = page
            .request(Method::GET, "/api/stations")
            .header("Host", "music.example");
        let response = request.basic_auth("anyone", Some(password)).send().await.unwrap();
        assert_eq!(response.status(), expected, "{password}");
    }
}
