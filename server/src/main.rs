use std::{
    collections::HashSet,
    io,
    path::{Path as FsPath, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, HttpBody, to_bytes},
    extract::{MatchedPath, Path, Request, State, rejection::PathRejection},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, patch},
};
use futures_util::StreamExt;
use subtle::ConstantTimeEq;
use tokio::{
    fs,
    io::AsyncWriteExt,
    sync::{Notify, Semaphore},
};
use tower::ServiceExt;
use tower_http::{
    services::ServeFile,
    set_header::SetResponseHeaderLayer,
    trace::{DefaultOnResponse, TraceLayer},
};
use tracing::Level;

/// Clients send 8 MiB chunks.
const MAX_CHUNK: u64 = 10 * 1024 * 1024;
/// Chunks held in memory at once, over all uploads. The app has at most 3 waiting, so only a
/// crowd meets this, and it starts over when it does.
const MAX_AHEAD: usize = 32;
/// Longer than the app waits for a reply.
const HOLD_FOR: Duration = Duration::from_secs(60);
const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_EVERY: Duration = Duration::from_secs(60 * 60);

const UPLOAD_OFFSET: HeaderName = HeaderName::from_static("upload-offset");
const UPLOAD_LENGTH: HeaderName = HeaderName::from_static("upload-length");
const UPLOAD_COMPLETE: HeaderName = HeaderName::from_static("upload-complete");
/// On a ping reply: this server takes chunks ahead of their turn. On a chunk: hold it until
/// the bytes before it are here.
const UPLOAD_AHEAD: HeaderName = HeaderName::from_static("upload-ahead");

const ROBOTS_TAG: &str = "noindex, nofollow, noarchive, nosnippet, noimageindex";
const CSP: &str =
    "default-src 'none'; img-src 'self'; media-src 'self'; style-src 'unsafe-inline'; sandbox";

const ROBOTS_TXT: &str = "\
User-agent: Discordbot
User-agent: Twitterbot
User-agent: TelegramBot
User-agent: Slackbot-LinkExpanding
User-agent: facebookexternalhit
User-agent: WhatsApp
Allow: /i/
Disallow: /

User-agent: *
Disallow: /
";

/// docker-compose passes an unset optional setting as "".
fn env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn port() -> Result<u16, String> {
    match env("PORT") {
        None => Ok(3000),
        Some(p) => p
            .parse()
            .map_err(|_| format!("PORT is not a port number: {p}")),
    }
}

fn is_json_safe_url(s: &str) -> bool {
    (s.starts_with("https://") || s.starts_with("http://"))
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}

struct App {
    token: Vec<u8>,
    public_url: String,
    root_redirect: Option<HeaderValue>,
    files: PathBuf,
    /// Same volume as `files`, so the final rename is atomic.
    tmp: PathBuf,
    uploading: Arc<Uploading>,
    ahead: Arc<Semaphore>,
}

impl App {
    fn from_env() -> Result<Self, String> {
        let token = env("PUSH_TOKEN").ok_or("PUSH_TOKEN is not set")?;
        if token.len() < 32 {
            return Err(
                "PUSH_TOKEN is too short: use at least 32 characters (openssl rand -hex 32)".into(),
            );
        }
        let public_url = env("PUSH_PUBLIC_URL")
            .ok_or("PUSH_PUBLIC_URL is not set, for example https://share.example.com")?
            .trim_end_matches('/')
            .to_owned();
        if !is_json_safe_url(&public_url) {
            return Err(format!(
                "PUSH_PUBLIC_URL is not an http(s) URL: {public_url}"
            ));
        }
        let root_redirect = match env("PUSH_ROOT_REDIRECT") {
            None => None,
            Some(url) if is_json_safe_url(&url) => {
                Some(HeaderValue::try_from(url).map_err(|e| e.to_string())?)
            }
            Some(url) => return Err(format!("PUSH_ROOT_REDIRECT is not an http(s) URL: {url}")),
        };
        let data_dir = PathBuf::from(env("PUSH_DATA_DIR").unwrap_or_else(|| "/data".into()));
        let files = data_dir.join("files");
        let tmp = data_dir.join("tmp");
        for dir in [&files, &tmp] {
            let probe = dir.join(".write-test");
            std::fs::create_dir_all(dir)
                .and_then(|()| std::fs::write(&probe, b""))
                .and_then(|()| std::fs::remove_file(&probe))
                .map_err(|e| {
                    format!(
                        "cannot write to {}: {e}. The data volume must be writable by uid 65532.",
                        dir.display()
                    )
                })?;
        }
        Ok(Self {
            token: token.into_bytes(),
            public_url,
            root_redirect,
            files,
            tmp,
            uploading: Arc::default(),
            ahead: Arc::new(Semaphore::new(MAX_AHEAD)),
        })
    }

    fn part(&self, name: &str) -> PathBuf {
        self.tmp.join(format!("{name}.part"))
    }

    fn lock(&self, name: &str) -> Option<UploadLock> {
        let fresh = self.uploading.names.lock().unwrap().insert(name.to_owned());
        fresh.then(|| UploadLock {
            uploading: self.uploading.clone(),
            name: name.to_owned(),
        })
    }

    /// Waits until `part` has every byte before `offset`, then locks it. `None` if that takes
    /// too long.
    async fn turn(
        &self,
        name: &str,
        part: &fs::File,
        offset: u64,
    ) -> io::Result<Option<UploadLock>> {
        let turn = async {
            loop {
                let unlocked = self.uploading.unlocked.notified();
                if part.metadata().await?.len() >= offset
                    && let Some(lock) = self.lock(name)
                {
                    return Ok(Some(lock));
                }
                unlocked.await;
            }
        };
        tokio::time::timeout(HOLD_FOR, turn)
            .await
            .unwrap_or(Ok(None))
    }

    fn remove_stale_parts(&self) -> io::Result<usize> {
        let mut removed = 0;
        for entry in std::fs::read_dir(&self.tmp)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str().and_then(|f| f.strip_suffix(".part")) else {
                continue;
            };
            let Some(_lock) = self.lock(name) else {
                continue;
            };
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m.elapsed().is_ok_and(|age| age > STALE_AFTER));
            if stale && std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[derive(Default)]
struct Uploading {
    names: Mutex<HashSet<String>>,
    unlocked: Notify,
}

struct UploadLock {
    uploading: Arc<Uploading>,
    name: String,
}

impl Drop for UploadLock {
    fn drop(&mut self) {
        self.uploading.names.lock().unwrap().remove(&self.name);
        self.uploading.unlocked.notify_waiters();
    }
}

fn name_ext(name: &str) -> Option<&str> {
    let (id, ext) = name.split_once('.')?;
    let id_ok = (6..=32).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric());
    let ext_ok = (1..=10).contains(&ext.len())
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    (id_ok && ext_ok).then_some(ext)
}

/// Browsers run uploaded HTML, SVG, JS and PDF on the site's origin, so anything not listed
/// downloads as an attachment.
fn inline_type(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "txt" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

fn router(app: Arc<App>) -> Router {
    let api = Router::new()
        .route(
            "/api/ping",
            get(|| async { (StatusCode::NO_CONTENT, [(UPLOAD_AHEAD, "1")]) }),
        )
        .route(
            "/api/files/{name}",
            patch(upload).head(upload_status).delete(delete),
        )
        .method_not_allowed_fallback(|| async { not_found() })
        // route_layer runs before the handler extracts anything, so nothing about the request
        // (not even its size) is read without the token.
        .route_layer(middleware::from_fn_with_state(app.clone(), require_token));

    let always = |name: &'static str, value: &'static str| {
        SetResponseHeaderLayer::overriding(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        )
    };

    Router::new()
        .route("/", get(root))
        .route("/robots.txt", get(|| async { ROBOTS_TXT }))
        .route("/i/{name}", get(serve_file))
        .method_not_allowed_fallback(|| async { not_found() })
        .merge(api)
        .fallback(|| async { not_found() })
        .with_state(app)
        // One line per request: method, route, status, latency. The route (`/i/{name}`), not
        // the path, so links stay out of the logs and so does any junk a client puts in a URL.
        // Headers are never logged.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|req: &Request| {
                    let route = req
                        .extensions()
                        .get::<MatchedPath>()
                        .map_or("-", MatchedPath::as_str);
                    tracing::info_span!("request", method = %req.method(), route)
                })
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        // Added after the trace layer, so the Docker healthcheck doesn't log a line every 10 s.
        .route(
            "/healthz",
            get(|| async { "ok" }).fallback(|| async { not_found() }),
        )
        .layer(always("x-robots-tag", ROBOTS_TAG))
        .layer(always("referrer-policy", "no-referrer"))
        .layer(always("x-content-type-options", "nosniff"))
        .layer(always("content-security-policy", CSP))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(middleware::from_fn(close_after_body))
}

/// Only uploads read the request body. Anything else answered while a large body is still
/// arriving (a 401, a 404, a GET) makes hyper reset the connection, and a reverse proxy that
/// pooled it would then fail the owner's next request on it. Saying "close" stops the reuse.
async fn close_after_body(req: Request, next: Next) -> Response {
    let has_body = !req.body().is_end_stream();
    let mut res = next.run(req).await;
    if has_body {
        res.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    res
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not found").into_response()
}

fn bad_request() -> Response {
    (StatusCode::BAD_REQUEST, "Bad request").into_response()
}

fn too_large() -> Response {
    (StatusCode::PAYLOAD_TOO_LARGE, "Chunk too large").into_response()
}

fn json(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn conflict(error: &str) -> Response {
    json(StatusCode::CONFLICT, format!(r#"{{"error":"{error}"}}"#))
}

fn offset_conflict(on_disk: u64) -> Response {
    let mut res = conflict("offset");
    res.headers_mut().insert(UPLOAD_OFFSET, on_disk.into());
    res
}

struct ServerError(io::Error);

impl From<io::Error> for ServerError {
    fn from(e: io::Error) -> Self {
        Self(e)
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        tracing::error!(error = %self.0, "storage error");
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    }
}

type Result<T = Response, E = ServerError> = std::result::Result<T, E>;

async fn file_len(path: &FsPath) -> io::Result<Option<u64>> {
    match fs::metadata(path).await {
        Ok(meta) => Ok(Some(meta.len())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

async fn root(State(app): State<Arc<App>>) -> Response {
    match &app.root_redirect {
        Some(url) => (StatusCode::FOUND, [(header::LOCATION, url.clone())]).into_response(),
        None => not_found(),
    }
}

/// GET/HEAD /i/{name}. ServeFile handles Range, HEAD, ETag and conditional requests.
async fn serve_file(
    State(app): State<Arc<App>>,
    name: Result<Path<String>, PathRejection>,
    req: Request,
) -> Response {
    let Ok(Path(name)) = name else {
        return not_found();
    };
    let Some(ext) = name_ext(&name) else {
        return not_found();
    };
    let inline = inline_type(ext);
    let mime: mime::Mime = inline
        .unwrap_or("application/octet-stream")
        .parse()
        .expect("valid mime");
    let Ok(res) = ServeFile::new_with_mime(app.files.join(&name), &mime)
        .oneshot(req)
        .await;
    let mut res = res.map(Body::new);

    let status = res.status();
    if status == StatusCode::NOT_FOUND {
        return not_found();
    }
    if status.is_success() || status == StatusCode::NOT_MODIFIED {
        let headers = res.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=86400"),
        );
        // The CSP sandbox gives the page an opaque origin, and Chrome's player page loads the
        // video with crossorigin="anonymous", so without this a linked video never plays.
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        if inline.is_none() {
            headers.insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment"),
            );
        }
    }
    res
}

async fn require_token(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let valid = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| bool::from(t.as_bytes().ct_eq(&app.token)));
    if valid {
        return next.run(req).await;
    }
    let ip = req
        .headers()
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");
    tracing::warn!(ip, "rejected request without a valid token");
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "Unauthorized",
    )
        .into_response()
}

/// HEAD /api/files/{name}: how much of an upload the server has, so the client can resume.
async fn upload_status(State(app): State<Arc<App>>, Path(name): Path<String>) -> Result {
    if name_ext(&name).is_none() {
        return Ok(bad_request());
    }
    if let Some(len) = file_len(&app.files.join(&name)).await? {
        let headers = [
            (UPLOAD_OFFSET, HeaderValue::from(len)),
            (UPLOAD_COMPLETE, HeaderValue::from(1)),
        ];
        return Ok((StatusCode::OK, headers).into_response());
    }
    Ok(match file_len(&app.part(&name)).await? {
        Some(len) => (StatusCode::OK, [(UPLOAD_OFFSET, HeaderValue::from(len))]).into_response(),
        None => not_found(),
    })
}

/// DELETE /api/files/{name}: removes the file and any partial upload of it.
async fn delete(State(app): State<Arc<App>>, Path(name): Path<String>) -> Result {
    if name_ext(&name).is_none() {
        return Ok(bad_request());
    }
    let mut found = false;
    for path in [app.part(&name), app.files.join(&name)] {
        match fs::remove_file(&path).await {
            Ok(()) => found = true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(if found {
        StatusCode::NO_CONTENT.into_response()
    } else {
        not_found()
    })
}

/// PATCH /api/files/{name}: appends bytes `[offset, offset + len)` of a `total`-byte upload.
/// With `Upload-Ahead`, a chunk may arrive before the ones it follows.
async fn upload(
    State(app): State<Arc<App>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    mut body: Body,
) -> Result {
    let number = |h: &HeaderName| headers.get(h)?.to_str().ok()?.parse::<u64>().ok();
    // hyper rejects a malformed Content-Length; bodies without one are capped while streaming.
    if number(&header::CONTENT_LENGTH).is_some_and(|len| len > MAX_CHUNK) {
        return Ok(too_large());
    }

    let (Some(offset), Some(total)) = (number(&UPLOAD_OFFSET), number(&UPLOAD_LENGTH)) else {
        return Ok(bad_request());
    };
    if name_ext(&name).is_none() || total == 0 || offset > total {
        return Ok(bad_request());
    }

    let ahead = headers.contains_key(&UPLOAD_AHEAD);
    let lock = if ahead { None } else { app.lock(&name) };
    if file_len(&app.files.join(&name)).await?.is_some() {
        return Ok(conflict("exists"));
    }
    if lock.is_none() && !ahead {
        return Ok(conflict("busy"));
    }

    let opened = fs::OpenOptions::new()
        .append(true)
        .create(offset == 0 || ahead)
        .open(app.part(&name))
        .await;
    let file = match opened {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound && offset > 0 => {
            return Ok(offset_conflict(0));
        }
        Err(e) => return Err(e.into()),
    };

    let _held;
    let lock = match lock {
        Some(lock) => lock,
        None => {
            let Ok(permit) = app.ahead.clone().try_acquire_owned() else {
                return Ok(conflict("busy"));
            };
            _held = permit;
            // Read before waiting: a proxy can carry several chunks on one connection, where an
            // unread one blocks the chunk it waits for.
            let Ok(bytes) = to_bytes(body, MAX_CHUNK as usize).await else {
                return Ok(bad_request());
            };
            body = Body::from(bytes);
            let Some(lock) = app.turn(&name, &file, offset).await? else {
                return Ok(conflict("busy"));
            };
            lock
        }
    };
    let on_disk = file.metadata().await?.len();
    if on_disk != offset {
        return Ok(offset_conflict(on_disk));
    }

    // If the client hangs up, hyper may drop this handler.
    tokio::spawn(async move {
        let _lock = lock;
        append_chunk(&app, &name, file, offset, total, body).await
    })
    .await
    .map_err(|e| ServerError(io::Error::other(e)))?
}

async fn append_chunk(
    app: &App,
    name: &str,
    mut file: fs::File,
    offset: u64,
    total: u64,
    body: Body,
) -> Result {
    let mut stream = body.into_data_stream();
    let mut received = 0;
    let mut failure = None;
    while let Some(bytes) = stream.next().await {
        let Ok(bytes) = bytes else {
            failure = Some(bad_request());
            break;
        };
        received += bytes.len() as u64;
        let rejected = if received > MAX_CHUNK {
            Some(too_large())
        } else if offset + received > total {
            Some(bad_request())
        } else {
            None
        };
        if let Some(res) = rejected {
            file.flush().await?;
            file.set_len(offset).await?;
            return Ok(res);
        }
        if let Err(e) = file.write_all(&bytes).await {
            failure = Some(ServerError(e).into_response());
            break;
        }
    }
    // tokio finishes writes in the background.
    file.flush().await?;
    if let Some(res) = failure {
        return Ok(res);
    }

    let len = file.metadata().await?.len();
    if len < total {
        let mut res = json(StatusCode::ACCEPTED, format!(r#"{{"offset":{len}}}"#));
        res.headers_mut().insert(UPLOAD_OFFSET, len.into());
        return Ok(res);
    }
    drop(file);
    match fs::rename(app.part(name), app.files.join(name)).await {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(not_found()),
        result => result?,
    }
    let url = format!("{}/i/{name}", app.public_url);
    Ok(json(
        StatusCode::CREATED,
        format!(r#"{{"url":"{url}","name":"{name}","size":{total}}}"#),
    ))
}

async fn shutdown_signal() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("install SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    tracing::info!("shutting down");
}

/// `push-server healthcheck`: exits 0 if the server on `$PORT` answers `/healthz`.
/// Used by the Docker HEALTHCHECK, since the distroless image has no curl.
fn healthcheck() -> ExitCode {
    use std::io::{Read, Write};
    let Ok(port) = port() else {
        return ExitCode::FAILURE;
    };
    let healthy = (|| -> io::Result<bool> {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut status = [0; 12];
        stream.read_exact(&mut status)?;
        Ok(&status == b"HTTP/1.1 200")
    })()
    .unwrap_or(false);
    if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[tokio::main]
async fn run() -> Result<(), String> {
    let port = port()?;
    let app = Arc::new(App::from_env()?);

    let cleanup = app.clone();
    std::thread::spawn(move || {
        loop {
            match cleanup.remove_stale_parts() {
                Ok(0) => {}
                Ok(n) => tracing::info!(removed = n, "removed abandoned uploads"),
                Err(e) => tracing::warn!(error = %e, "cleanup failed"),
            }
            std::thread::sleep(CLEANUP_EVERY);
        }
    });

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|e| format!("cannot listen on port {port}: {e}"))?;
    tracing::info!(port, files = %app.files.display(), "listening");
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck();
    }
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_target(false)
        .init();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "abcdef.txt";
    const TOKEN: &str = "test-token";

    fn app(test: &str) -> Arc<App> {
        let dir = std::env::temp_dir().join(format!("push-server-{test}-{}", std::process::id()));
        let (files, tmp) = (dir.join("files"), dir.join("tmp"));
        for dir in [&files, &tmp] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Arc::new(App {
            token: TOKEN.into(),
            public_url: "https://share.example.com".into(),
            root_redirect: None,
            files,
            tmp,
            uploading: Arc::default(),
            ahead: Arc::new(Semaphore::new(MAX_AHEAD)),
        })
    }

    async fn send(app: &Arc<App>, offset: u64, ahead: bool, body: &'static str) -> StatusCode {
        let mut req = Request::patch(format!("/api/files/{NAME}"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(UPLOAD_OFFSET, offset)
            .header(UPLOAD_LENGTH, 6);
        if ahead {
            req = req.header(UPLOAD_AHEAD, 1);
        }
        let req = req.body(Body::from(body)).unwrap();
        router(app.clone()).oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn chunks_sent_ahead_land_in_order() {
        let app = app("ahead");
        let replies = tokio::join!(
            send(&app, 4, true, "ef"),
            send(&app, 2, true, "cd"),
            send(&app, 0, false, "ab"),
        );
        assert_eq!(
            replies,
            (
                StatusCode::CREATED,
                StatusCode::ACCEPTED,
                StatusCode::ACCEPTED
            )
        );
        assert_eq!(std::fs::read(app.files.join(NAME)).unwrap(), b"abcdef");
    }

    #[tokio::test]
    async fn an_early_chunk_without_the_header_is_refused() {
        let app = app("plain");
        assert_eq!(send(&app, 0, false, "ab").await, StatusCode::ACCEPTED);
        assert_eq!(send(&app, 4, false, "ef").await, StatusCode::CONFLICT);
        assert_eq!(std::fs::read(app.part(NAME)).unwrap(), b"ab");
    }
}
