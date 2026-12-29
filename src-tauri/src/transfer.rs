//! The resumable chunked upload loop.

use std::io::SeekFrom;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::model::{ErrorKind, UploadError};
use crate::net::{Api, Head, OnSent, Reply};

/// Bytes per PATCH request.
const CHUNK: u64 = 8 * 1024 * 1024;
/// Bytes per body piece; progress is reported as each piece is handed to the connection.
const PIECE: usize = 256 * 1024;
/// Chunks on their way at once. One alone never fills a fast link to a far server: each waits
/// for its reply, and a proxy in front may let only 1 MB per round trip through.
const LANES: usize = 4;
/// How long the link is measured before a second chunk starts. Counted from the server's first
/// answer: until then, chunks mostly fill this computer's send buffer.
const MEASURE: Duration = Duration::from_millis(500);
/// The same after a failure. A chunk sent ahead is lost if the link drops, so a link that keeps
/// dropping sends one at a time.
const MEASURE_AGAIN: Duration = Duration::from_secs(10);
/// Another chunk starts only if the link would finish it and the ones before it within this many
/// seconds, so a slow link sends one at a time.
const BACKLOG_SECS: f64 = 4.0;
/// One entry per allowed retry.
const BACKOFF: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];

pub enum Sent {
    /// The server's URL from the 201 response.
    Url(String),
    /// The file was already complete on the server (an earlier 201 was lost).
    Exists,
}

pub fn auth_error() -> UploadError {
    UploadError::new(ErrorKind::Auth, "The token wasn’t accepted.")
}

pub fn network_error() -> UploadError {
    UploadError::new(ErrorKind::Network, "Can’t reach the server.")
}

fn server_error(message: impl Into<String>) -> UploadError {
    UploadError::new(ErrorKind::Server, message)
}

fn unexpected() -> UploadError {
    server_error("The server sent an unexpected reply.")
}

enum Resume {
    At(u64),
    Done,
    Unknown,
}

/// Asks the server how much of `name` it has.
async fn resume_point(api: &Api, name: &str, total: u64) -> Result<Resume, UploadError> {
    match api.head(name).await {
        Ok(Head::Partial(offset)) if offset <= total => Ok(Resume::At(offset)),
        Ok(Head::Missing) => Ok(Resume::At(0)),
        Ok(Head::Complete(len)) if len == total => Ok(Resume::Done),
        Ok(Head::Status(401)) => Err(auth_error()),
        Ok(Head::Status(s)) if s >= 500 => Ok(Resume::Unknown),
        Ok(_) => Err(unexpected()),
        Err(_) => Ok(Resume::Unknown),
    }
}

async fn read_pieces(file: &mut File, offset: u64, len: u64) -> std::io::Result<Vec<Vec<u8>>> {
    file.seek(SeekFrom::Start(offset)).await?;
    let mut pieces = Vec::new();
    let mut left = len;
    while left > 0 {
        let mut piece = vec![0; left.min(PIECE as u64) as usize];
        file.read_exact(&mut piece).await?;
        left -= piece.len() as u64;
        pieces.push(piece);
    }
    Ok(pieces)
}

/// Sends the file from `offset` on, chunk by chunk, several at once if the server allows it.
/// Moves `offset` past every chunk the server has, and returns the first reply that isn't one
/// more chunk accepted.
async fn send_chunks(
    api: &Api,
    file: &mut File,
    name: &str,
    offset: &mut u64,
    total: u64,
    measure: Duration,
    progress: &OnSent,
) -> Result<reqwest::Result<Reply>, UploadError> {
    let start = *offset;
    let handed = Arc::new(AtomicU64::new(0));
    let on_sent: OnSent = {
        let (progress, handed) = (progress.clone(), handed.clone());
        Arc::new(move |n| progress(start + handed.fetch_add(n, Ordering::Relaxed) + n))
    };
    let mut asked = pin!(api.takes_ahead());
    let mut asking = total - start > CHUNK;
    let mut answered: Option<(Instant, u64)> = None;
    let mut next = start;
    let mut in_flight = FuturesUnordered::new();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    loop {
        let room = answered.is_some_and(|(at, before)| {
            let (handed, elapsed) = (handed.load(Ordering::Relaxed), at.elapsed());
            let per_sec = (handed - before) as f64 / elapsed.as_secs_f64();
            let left = (next - start - handed + CHUNK) as f64;
            elapsed >= measure && left < per_sec * BACKLOG_SECS
        });
        let another = room && next < total && in_flight.len() < LANES;
        if in_flight.is_empty() || another {
            let (at, len) = (next, CHUNK.min(total - next));
            let body = read_pieces(file, at, len)
                .await
                .map_err(|_| UploadError::new(ErrorKind::Missing, "The file changed while uploading."))?;
            let ahead = !in_flight.is_empty();
            let patch = api.patch(name, at, total, ahead, body, on_sent.clone());
            next += len;
            in_flight.push(async move { (at + len, patch.await) });
        }
        tokio::select! {
            Some((end, reply)) = in_flight.next() => match reply {
                Ok(Reply::Accepted(at)) if at == end && end < total => *offset = end.max(*offset),
                reply => return Ok(reply),
            },
            yes = &mut asked, if asking => {
                asking = false;
                answered = yes.then(|| (Instant::now(), handed.load(Ordering::Relaxed)));
            }
            _ = tick.tick() => {}
        }
    }
}

/// Uploads `file` (`total` bytes) as `name`. With `resume`, first asks the
/// server where to continue. Network errors, timeouts, 5xx and `busy` are retried with
/// backoff, re-syncing the offset with `HEAD` before each retry. The retry budget starts
/// over whenever the server's copy grows, so a slow link that keeps making progress never
/// runs out of retries.
pub async fn send(
    api: &Api,
    file: &mut File,
    name: &str,
    total: u64,
    resume: bool,
    progress: &OnSent,
) -> Result<Sent, UploadError> {
    let mut offset = 0;
    if resume {
        match resume_point(api, name, total).await? {
            Resume::At(at) => offset = at,
            Resume::Done => return Ok(Sent::Exists),
            Resume::Unknown => {}
        }
    }
    let mut retries = 0;
    let mut measure = MEASURE;
    loop {
        let start = offset;
        let failure = match send_chunks(api, file, name, &mut offset, total, measure, progress).await? {
            Ok(Reply::Created(url)) => return Ok(Sent::Url(url)),
            Ok(Reply::Accepted(at)) if at > offset && at <= total => {
                offset = at;
                retries = 0;
                continue;
            }
            Ok(Reply::Offset(at)) if at != offset && at <= total => {
                offset = at;
                continue;
            }
            Ok(Reply::Accepted(_) | Reply::Offset(_)) => return Err(unexpected()),
            // Our own earlier attempt finished but its reply was lost, or (astronomically
            // unlikely) the random name is taken: only the first counts as success. If the
            // server can't say which right now, ask again after the usual backoff.
            Ok(Reply::Exists) => match resume_point(api, name, total).await? {
                Resume::Done => return Ok(Sent::Exists),
                Resume::At(_) => return Err(server_error("A file with this name already exists.")),
                Resume::Unknown => network_error(),
            },
            Ok(Reply::Status(401)) => return Err(auth_error()),
            Ok(Reply::Status(413)) => return Err(server_error("The file is too large for the server.")),
            Ok(Reply::Busy) => server_error("The server is busy. Try again in a moment."),
            Ok(Reply::Status(s)) if s >= 500 => server_error("The server ran into a problem."),
            Ok(Reply::Status(s)) => return Err(server_error(format!("The server refused the upload ({s})."))),
            Err(_) => network_error(),
        };
        if offset > start {
            retries = 0;
        }
        let Some(delay) = BACKOFF.get(retries) else { return Err(failure) };
        retries += 1;
        measure = MEASURE_AGAIN;
        tokio::time::sleep(*delay).await;
        match resume_point(api, name, total).await? {
            Resume::At(at) => {
                if at > start {
                    retries = 0;
                }
                offset = at;
            }
            Resume::Done => return Ok(Sent::Exists),
            Resume::Unknown => {}
        }
    }
}
