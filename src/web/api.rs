//! What the page can ask for.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream::{Stream, unfold};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::Dependencies;
use crate::chat::artwork;
use crate::library::{AlbumKey, Library};
use crate::types::{Lookup, MAX_QUEUE, Playback, PlayerState, Position, Station, Status, Track, TrackId, UserError};
use crate::ytdlp::{Playlist, clean_title, is_url};

/// Changes often come in groups
const COALESCE: Duration = Duration::from_millis(50);
const THUMBNAIL_TIMEOUT: Duration = Duration::from_secs(45);

pub struct Failure(StatusCode, String);

impl From<UserError> for Failure {
    fn from(error: UserError) -> Self {
        Failure(StatusCode::BAD_REQUEST, error.0)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type Result<T> = std::result::Result<T, Failure>;
type App = State<Dependencies>;

/// Runs something which blocks.
async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> std::result::Result<T, UserError> + Send + 'static,
) -> Result<T> {
    match tokio::task::spawn_blocking(action).await {
        Ok(result) => Ok(result?),
        Err(error) => {
            tracing::error!("web interface: {error}");
            Err(Failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong".into(),
            ))
        }
    }
}

// ---------------------------------------------------------------- state

fn seconds(duration: Option<Duration>) -> Option<f64> {
    duration.map(|duration| duration.as_secs_f64())
}

fn state_json(state: &PlayerState, library: u64) -> Value {
    let elapsed = match state.status {
        Status::Playing => state.elapsed + state.measured.elapsed(),
        _ => state.elapsed,
    };
    let queue = state.queue.iter().map(|item| {
        json!({
            "id": item.id.0,
            "title": item.track.human,
            "seconds": seconds(item.track.duration),
            "url": is_url(&item.track.path).then_some(&item.track.path),
        })
    });
    json!({
        "status": state.status,
        "elapsed": elapsed.as_secs_f64(),
        "queue": queue.collect::<Vec<_>>(),
        "station": state.station,
        "station_title": state.station_title,
        "shuffle": state.shuffle,
        "volume": (state.volume * 100.0).round(),
        "max_queue": MAX_QUEUE,
        "library": library,
    })
}

/// Sends the state now and whenever it or the library changes.
pub async fn events(State(app): App) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let mut state = app.player.state();
    state.mark_changed();
    let library = app.library.version();
    let events = unfold((state, library), async |(mut state, mut library)| {
        tokio::select! {
            result = state.changed() => result.ok()?,
            result = library.changed() => result.ok()?,
        }
        tokio::time::sleep(COALESCE).await;
        let current = state.borrow_and_update().clone();
        let version = *library.borrow_and_update();
        let event = Event::default().data(state_json(&current, version).to_string());
        Some((Ok(event), (state, library)))
    });
    Sse::new(events).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
pub struct ById<T> {
    id: T,
}

/// Artwork of the current track. The ID makes sure that it isn't that of the next one already.
pub async fn cover(State(app): App, Query(query): Query<ById<u64>>) -> Result<Response> {
    let missing = || Failure(StatusCode::NOT_FOUND, "There is no artwork".into());
    let state = app.player.state().borrow().clone();
    let current = state.queue.first().filter(|item| item.id == TrackId(query.id));
    let path = current.ok_or_else(missing)?.track.path.clone();
    let remote = if is_url(&path) {
        let image = timeout(THUMBNAIL_TIMEOUT, app.lookup.thumbnail(&path)).await;
        Some(image.map_err(|_| missing())?.map_err(|_| missing())?)
    } else {
        None
    };
    let jpeg = tokio::task::spawn_blocking(move || {
        let image = match remote {
            Some(image) => image,
            None => artwork::find_local(&PathBuf::from(path))?,
        };
        artwork::to_jpeg(&image)
    });
    let jpeg = jpeg.await.map_err(|_| missing())?.map_err(|_| missing())?;
    // IDs start again with the bot
    Ok(([(CONTENT_TYPE, "image/jpeg"), (CACHE_CONTROL, "no-store")], jpeg).into_response())
}

// ---------------------------------------------------------------- library

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    q: String,
    #[serde(default)]
    offset: usize,
    /// Only for albums
    artist: Option<String>,
}

#[derive(Deserialize)]
pub struct FolderQuery {
    path: Option<String>,
    #[serde(default)]
    offset: usize,
}

async fn library<T: Send + 'static>(
    app: Dependencies,
    query: impl FnOnce(&Library) -> std::result::Result<T, UserError> + Send + 'static,
) -> Result<T> {
    blocking(move || query(&app.library)).await
}

pub async fn folder(State(app): App, Query(query): Query<FolderQuery>) -> Result<Response> {
    let listing = library(app, move |library| library.folder(query.path.as_deref(), query.offset)).await?;
    Ok(Json(listing).into_response())
}

pub async fn albums(State(app): App, Query(query): Query<Search>) -> Result<Json<Value>> {
    let result = library(app, move |library| {
        library.albums(&query.q, query.artist.as_deref(), query.offset)
    });
    let (albums, more) = result.await?;
    Ok(Json(json!({ "albums": albums, "more": more })))
}

pub async fn album(State(app): App, Query(key): Query<AlbumKey>) -> Result<Json<Value>> {
    let tracks = library(app, move |library| library.album(&key)).await?;
    Ok(Json(json!({ "tracks": tracks, "more": false })))
}

pub async fn artists(State(app): App, Query(query): Query<Search>) -> Result<Json<Value>> {
    let (artists, more) = library(app, move |library| library.artists(&query.q, query.offset)).await?;
    Ok(Json(json!({ "artists": artists, "more": more })))
}

pub async fn tracks(State(app): App, Query(query): Query<Search>) -> Result<Json<Value>> {
    let (tracks, more) = library(app, move |library| library.find(&query.q, query.offset)).await?;
    Ok(Json(json!({ "tracks": tracks, "more": more })))
}

#[derive(Deserialize)]
pub struct LookupRequest {
    query: String,
}

/// Search results from YouTube, or the contents of a playlist.
pub async fn lookup(State(app): App, Json(request): Json<LookupRequest>) -> Result<Json<Playlist>> {
    Ok(Json(app.lookup.list(&request.query).await?))
}

// ---------------------------------------------------------------- player

const DONE: Json<()> = Json(());

pub async fn play(State(app): App) -> Json<()> {
    app.player.resume().await;
    DONE
}

pub async fn stop(State(app): App) -> Json<()> {
    app.player.stop().await;
    DONE
}

pub async fn skip(State(app): App) -> Json<()> {
    app.player.skip(1).await;
    DONE
}

#[derive(Deserialize)]
pub struct VolumeRequest {
    volume: u8,
}

pub async fn volume(State(app): App, Json(request): Json<VolumeRequest>) -> Json<()> {
    let volume = request.volume.clamp(1, 100);
    app.player.set_volume(0.01 * f32::from(volume)).await;
    DONE
}

#[derive(Deserialize)]
pub struct ShuffleRequest {
    enabled: bool,
}

pub async fn shuffle(State(app): App, Json(request): Json<ShuffleRequest>) -> Result<Json<()>> {
    if request.enabled {
        app.player.enable_radio().await?;
    } else {
        app.player.disable_radio().await;
    }
    Ok(DONE)
}

// ---------------------------------------------------------------- queue

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Item {
    /// ID of a local track
    Track(i64),
    Album(AlbumKey),
    /// Including everything below it
    Folder(String),
    /// Something returned by `lookup`
    Link {
        url: String,
        title: String,
        seconds: Option<f64>,
    },
}

#[derive(Deserialize)]
pub struct AddRequest {
    items: Vec<Item>,
    position: Position,
}

pub async fn add(State(app): App, Json(request): Json<AddRequest>) -> Result<Json<Value>> {
    let sources = app.clone();
    let tracks = blocking(move || resolve(&sources, request.items)).await?;
    if tracks.is_empty() {
        return Err(UserError::new("There's nothing to add").into());
    }
    let total = tracks.len();
    let added = app.player.add(tracks, request.position).await;
    if added == 0 {
        return Err(UserError::new("The queue is full").into());
    }
    // More than fit into the queue aren't even looked up
    let is_full = added < total || total > MAX_QUEUE;
    Ok(Json(json!({ "added": added, "full": is_full })))
}

fn resolve(app: &Dependencies, items: Vec<Item>) -> std::result::Result<Vec<Track>, UserError> {
    use crate::types::Catalog;
    let mut tracks = Vec::new();
    for item in items {
        match item {
            Item::Track(id) => tracks.extend(app.library.by_id(id)?),
            Item::Album(key) => tracks.extend(app.library.album_tracks(&key)?),
            Item::Folder(path) => tracks.extend(app.library.folder_tracks(&path)?),
            Item::Link { url, title, seconds } => {
                if !is_url(&url) || url.contains(char::is_whitespace) || !app.lookup.is_allowed(&url) {
                    return Err(UserError::new("URL doesn't meet whitelist"));
                }
                let title = clean_title(&title);
                let duration = seconds.and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
                tracks.push(Track {
                    human: if title.is_empty() { url.clone() } else { title },
                    path: url,
                    duration: duration.filter(|duration| !duration.is_zero()),
                });
            }
        }
        if tracks.len() > MAX_QUEUE {
            break;
        }
    }
    Ok(tracks)
}

#[derive(Deserialize)]
pub struct Selection {
    ids: Vec<u64>,
    /// Only for moving
    before: Option<u64>,
}

impl Selection {
    fn ids(&self) -> HashSet<TrackId> {
        self.ids.iter().copied().map(TrackId).collect()
    }
}

pub async fn remove(State(app): App, Json(selection): Json<Selection>) -> Json<()> {
    app.player.remove(selection.ids()).await;
    DONE
}

pub async fn move_before(State(app): App, Json(selection): Json<Selection>) -> Json<()> {
    app.player
        .move_before(selection.ids(), selection.before.map(TrackId))
        .await;
    DONE
}

pub async fn jump_to(State(app): App, Json(request): Json<ById<u64>>) -> Result<Json<()>> {
    if !app.player.jump_to(TrackId(request.id)).await {
        return Err(UserError::new("This track is no longer in the queue").into());
    }
    Ok(DONE)
}

pub async fn clear(State(app): App) -> Json<()> {
    app.player.clear().await;
    DONE
}

// ---------------------------------------------------------------- stations

pub async fn stations(State(app): App) -> Json<Value> {
    Json(json!({ "stations": app.stations.list() }))
}

pub async fn add_station(State(app): App, Json(station): Json<Station>) -> Result<Json<Station>> {
    if station.use_ytdlp && !app.lookup.is_allowed(station.url.trim()) {
        return Err(UserError::new("URL doesn't meet whitelist").into());
    }
    Ok(Json(blocking(move || app.stations.add(station)).await?))
}

pub async fn remove_station(State(app): App, Json(request): Json<ById<String>>) -> Result<Json<()>> {
    blocking(move || app.stations.remove(&request.id)).await?;
    Ok(DONE)
}

pub async fn play_station(State(app): App, Json(request): Json<ById<String>>) -> Result<Json<()>> {
    let station = app.stations.get(&request.id);
    let station = station.ok_or_else(|| UserError::new("There is no such station"))?;
    app.player.play_station(station).await?;
    Ok(DONE)
}
