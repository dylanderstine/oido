mod chatgpt;
mod processing;

use std::{env, path::PathBuf, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Json as DbJson};
use tokio::{fs, io::AsyncWriteExt, sync::Notify};
use tower::ServiceExt;
use tower_http::services::ServeDir;
use uuid::Uuid;

type AppResult<T> = Result<T, AppError>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;
const MAX_UPLOAD: usize = 512 * 1024 * 1024;

#[derive(Clone)]
struct App {
    db: PgPool,
    client: reqwest::Client,
    data: PathBuf,
    origin: String,
    serve_origin: Option<String>,
    deepgram_key: Option<String>,
    wake: Arc<Notify>,
    chatgpt: Arc<chatgpt::Connection>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Clip {
    start_ms: u64,
    end_ms: u64,
    spanish: String,
    english: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
struct MediaSummary {
    id: Uuid,
    title: String,
    status: String,
    kind: Option<String>,
    duration_ms: Option<i64>,
    clip_count: i32,
    error: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Media {
    id: Uuid,
    title: String,
    status: String,
    kind: Option<String>,
    duration_ms: Option<i64>,
    clips: DbJson<Vec<Clip>>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct TranscriptSelection {
    start: usize,
    end: usize,
}

struct AppError(StatusCode, String);

impl AppError {
    fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        eprintln!("Oído: {error}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong. Check the Oído server logs.".into(),
        )
    }
}

impl From<sqlx::Error> for AppError {
    fn from(error: sqlx::Error) -> Self {
        Self::internal(error)
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let port = env::var("OIDO_PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse::<u16>()?;
    let public_port = env::var("OIDO_PUBLIC_PORT")
        .ok()
        .map(|value| value.parse::<u16>())
        .transpose()?
        .unwrap_or(port);
    let bind = env::var("OIDO_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let origin = if public_port == 80 {
        "http://127.0.0.1".to_owned()
    } else {
        format!("http://127.0.0.1:{public_port}")
    };
    let serve_origin = env::var("OIDO_SERVE_ORIGIN")
        .ok()
        .filter(|value| !value.is_empty())
        .map(|value| parse_serve_origin(&value))
        .transpose()?;
    let data = PathBuf::from(env::var_os("OIDO_DATA_DIR").unwrap_or_else(|| "data".into()));
    fs::create_dir_all(data.join("media")).await?;

    let db = PgPoolOptions::new()
        .max_connections(5)
        .connect(&env::var("DATABASE_URL")?)
        .await?;
    // An advisory lock keeps two app processes from competing for the same library.
    let mut lock = db.acquire().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(730105438941)")
        .fetch_one(&mut *lock)
        .await?;
    if !locked {
        return Err("Another Oído process is already using this database.".into());
    }

    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&db)
        .await?;
    sqlx::query(
        "UPDATE media SET status = CASE status WHEN 'transcribing' THEN 'queued' ELSE 'translation_queued' END
         WHERE status IN ('transcribing', 'translating')",
    ).execute(&db).await?;

    let app = App {
        db,
        client: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("Oido/", env!("CARGO_PKG_VERSION")))
            .build()?,
        chatgpt: Arc::new(chatgpt::Connection::open(&data).await?),
        serve_origin,
        deepgram_key: env::var("DEEPGRAM_API_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        data,
        origin,
        wake: Arc::new(Notify::new()),
    };
    let web = PathBuf::from(env::var_os("OIDO_WEB_DIR").unwrap_or_else(|| "web/dist".into()));
    let routes = Router::new()
        .route("/api/media", get(library))
        .route(
            "/api/media",
            post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD + 32 * 1024)),
        )
        .route("/api/media/{id}", get(media))
        .route(
            "/api/media/{id}/clips/{index}/translate-selection",
            post(translate_selection),
        )
        .route("/api/media/{id}/file", get(serve_media))
        .route("/api/media/{id}/retry", post(retry))
        .route("/api/settings", get(settings))
        .route("/api/chatgpt/connect", post(chatgpt::connect))
        .route("/api/chatgpt/disconnect", post(chatgpt::disconnect))
        .route("/auth/callback", get(chatgpt::callback))
        .fallback_service(ServeDir::new(web))
        .layer(middleware::from_fn_with_state(app.clone(), local_requests))
        .with_state(app.clone());

    let listener = tokio::net::TcpListener::bind((bind.as_str(), port)).await?;
    println!("Oído is running at {}", app.origin);
    let worker = tokio::spawn(processing::run(app));
    let result = axum::serve(listener, routes)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    worker.abort();
    worker.await.ok();
    drop(lock);
    result?;
    Ok(())
}

fn parse_serve_origin(value: &str) -> Result<String, BoxError> {
    let url = reqwest::Url::parse(value)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("OIDO_SERVE_ORIGIN must be an HTTPS origin with no path, such as https://device.example.ts.net:8443".into());
    }
    Ok(url.origin().ascii_serialization())
}

async fn local_requests(State(app): State<App>, request: Request, next: Next) -> Response {
    let authority = app.origin.trim_start_matches("http://");
    let localhost = authority.replacen("127.0.0.1", "localhost", 1);
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let local_origin = format!("http://{localhost}");
    let origin = request.headers().get(header::ORIGIN);
    let local = matches!(host, Some(host) if host == authority || host == localhost);
    let serve_origin = app
        .serve_origin
        .as_deref()
        .filter(|origin| origin.strip_prefix("https://") == host);
    let allowed = if local {
        origin.is_none_or(|origin| origin == app.origin.as_str() || origin == local_origin.as_str())
    } else {
        serve_origin.is_some_and(|serve_origin| origin.is_none_or(|origin| origin == serve_origin))
    };
    if (!local && serve_origin.is_none())
        || (request.method() == axum::http::Method::POST && !allowed)
    {
        return AppError(
            StatusCode::FORBIDDEN,
            "Open Oído from its local address.".into(),
        )
        .into_response();
    }
    if !local && request.uri().path() == "/api/chatgpt/connect" {
        return AppError::bad("Open Oído on the host device to connect ChatGPT.").into_response();
    }
    next.run(request).await
}

async fn library(State(app): State<App>) -> AppResult<Json<Vec<MediaSummary>>> {
    let items = sqlx::query_as(
        "SELECT id, title, status, kind, duration_ms, jsonb_array_length(clips) AS clip_count, error
         FROM media ORDER BY created_at DESC, id",
    ).fetch_all(&app.db).await?;
    Ok(Json(items))
}

async fn media(State(app): State<App>, Path(id): Path<Uuid>) -> AppResult<Json<Media>> {
    Ok(Json(get_media(&app.db, id).await?))
}

async fn translate_selection(
    State(app): State<App>,
    Path((id, index)): Path<(Uuid, usize)>,
    Json(TranscriptSelection { start, end }): Json<TranscriptSelection>,
) -> AppResult<Json<serde_json::Value>> {
    let media = get_media(&app.db, id).await?;
    let clip = media.clips.0.get(index).ok_or_else(|| {
        AppError(
            StatusCode::NOT_FOUND,
            "This clip could not be found.".into(),
        )
    })?;
    let spanish = &clip.spanish;
    let selected = spanish
        .get(start..end)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| AppError::bad("Highlight some text in the transcript first."))?;
    if !app.chatgpt.connected().await {
        return Err(AppError::bad("Connect ChatGPT to translate the selection."));
    }
    let english =
        processing::translate_selection(&app, &spanish[..start], selected, &spanish[end..])
            .await
            .map_err(|error| AppError(StatusCode::BAD_GATEWAY, error.to_string()))?;
    Ok(Json(serde_json::json!({ "english": english })))
}

async fn get_media(db: &PgPool, id: Uuid) -> AppResult<Media> {
    sqlx::query_as(
        "SELECT id, title, status, kind, duration_ms, clips, error FROM media WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| {
        AppError(
            StatusCode::NOT_FOUND,
            "This upload could not be found.".into(),
        )
    })
}

async fn upload(State(app): State<App>, mut multipart: Multipart) -> AppResult<impl IntoResponse> {
    if app.deepgram_key.is_none() {
        return Err(AppError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Set DEEPGRAM_API_KEY and restart Oído to upload media.".into(),
        ));
    }
    let id = Uuid::new_v4();
    let directory = app.data.join("media").join(id.to_string());
    fs::create_dir(&directory)
        .await
        .map_err(AppError::internal)?;
    let result = save_upload(&app.db, id, &directory, &mut multipart).await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&directory).await;
    }
    result?;
    app.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(serde_json::json!({ "id": id }))))
}

async fn save_upload(
    db: &PgPool,
    id: Uuid,
    directory: &std::path::Path,
    multipart: &mut Multipart,
) -> AppResult<()> {
    let mut field = multipart
        .next_field()
        .await
        .map_err(|error| AppError(error.status(), error.body_text()))?
        .filter(|field| field.name() == Some("file"))
        .ok_or_else(|| AppError::bad("Choose an audio or video file."))?;
    let filename = field
        .file_name()
        .ok_or_else(|| AppError::bad("The file needs a name."))?;
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let title: String = name
        .rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(200)
        .collect();
    if title.is_empty() {
        return Err(AppError::bad("The file needs a name."));
    }

    let mut file = fs::File::create(directory.join("source"))
        .await
        .map_err(AppError::internal)?;
    let mut size = 0;
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|error| AppError(error.status(), error.body_text()))?
    {
        size += chunk.len();
        if size > MAX_UPLOAD {
            return Err(AppError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Choose a file under 512 MiB.".into(),
            ));
        }
        file.write_all(&chunk).await.map_err(AppError::internal)?;
    }
    if size == 0 {
        return Err(AppError::bad("This file is empty."));
    }
    file.sync_all().await.map_err(AppError::internal)?;
    sqlx::query("INSERT INTO media (id, title) VALUES ($1, $2)")
        .bind(id)
        .bind(title)
        .execute(db)
        .await?;
    Ok(())
}

async fn serve_media(
    State(app): State<App>,
    Path(id): Path<Uuid>,
    request: Request<Body>,
) -> AppResult<Response> {
    let item = get_media(&app.db, id).await?;
    let filename = match item.kind.as_deref() {
        Some("video") => "playback.mp4",
        Some("audio") => "playback.mp3",
        _ => {
            return Err(AppError(
                StatusCode::NOT_FOUND,
                "Playback is still being prepared.".into(),
            ));
        }
    };
    let service = tower_http::services::ServeFile::new(
        app.data.join("media").join(id.to_string()).join(filename),
    );
    let response = service
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {});
    Ok(response.into_response())
}

async fn retry(State(app): State<App>, Path(id): Path<Uuid>) -> AppResult<StatusCode> {
    let item = get_media(&app.db, id).await?;
    let next = match item.status.as_str() {
        "failed" if app.deepgram_key.is_some() => "queued",
        "failed" => {
            return Err(AppError::bad(
                "Set DEEPGRAM_API_KEY and restart Oído first.",
            ));
        }
        "needs_translation" | "translation_failed" if app.chatgpt.connected().await => {
            "translation_queued"
        }
        "needs_translation" | "translation_failed" => {
            return Err(AppError::bad("Connect ChatGPT to translate this item."));
        }
        _ => return Ok(StatusCode::NO_CONTENT),
    };
    sqlx::query("UPDATE media SET status = $1, error = NULL WHERE id = $2 AND status = $3")
        .bind(next)
        .bind(id)
        .bind(item.status)
        .execute(&app.db)
        .await?;
    app.wake.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn settings(State(app): State<App>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "deepgram_configured": app.deepgram_key.is_some(),
        "chatgpt_account": app.chatgpt.account().await,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn serve_accepts_only_configured_host_and_origin() {
        let data = env::temp_dir().join(format!("oido-test-{}", Uuid::new_v4()));
        fs::create_dir(&data).await.unwrap();
        let chatgpt = Arc::new(chatgpt::Connection::open(&data).await.unwrap());
        fs::remove_dir_all(&data).await.unwrap();

        let remote_host = "device.example.ts.net:8443";
        let remote_origin = "https://device.example.ts.net:8443";
        let local_origin = "http://127.0.0.1:8080";
        let app = App {
            db: PgPoolOptions::new()
                .connect_lazy("postgres://localhost/oido")
                .unwrap(),
            client: reqwest::Client::new(),
            data,
            origin: local_origin.into(),
            serve_origin: Some(parse_serve_origin(remote_origin).unwrap()),
            deepgram_key: None,
            wake: Arc::new(Notify::new()),
            chatgpt,
        };
        let routes = Router::new()
            .fallback(|| async { StatusCode::NO_CONTENT })
            .layer(middleware::from_fn_with_state(app, local_requests));

        for (host, origin, path, expected) in [
            (
                remote_host,
                remote_origin,
                "/api/media",
                StatusCode::NO_CONTENT,
            ),
            (
                remote_host,
                local_origin,
                "/api/media",
                StatusCode::FORBIDDEN,
            ),
            (
                "other.example.ts.net:8443",
                remote_origin,
                "/api/media",
                StatusCode::FORBIDDEN,
            ),
            (
                "127.0.0.1:8080",
                local_origin,
                "/api/chatgpt/connect",
                StatusCode::NO_CONTENT,
            ),
            (
                remote_host,
                remote_origin,
                "/api/chatgpt/connect",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header(header::HOST, host)
                .header(header::ORIGIN, origin)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                routes.clone().oneshot(request).await.unwrap().status(),
                expected
            );
        }
    }
}
