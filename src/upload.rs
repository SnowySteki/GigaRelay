use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use reqwest::{
    StatusCode, Url,
    blocking::{
        Client, Response,
        multipart::{Form, Part},
    },
    redirect::Policy,
};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc2822};
use uuid::Uuid;

use crate::archive::{Phase, Progress, check_zip_size};

const MIB: u64 = 1024 * 1024;
const MAX_HOME: u64 = 4 * MIB;
const MAX_REPLY: u64 = 64 * 1024;
const MAX_URL: usize = 2048;
const MAX_ATTEMPTS: usize = 3;
const RETRY_DELAY: Duration = Duration::from_secs(1);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(3600);

// Retry-After can be a number of seconds or a date in GMT.
fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = OffsetDateTime::parse(value, &Rfc2822).ok()?;
    (date - OffsetDateTime::now_utc()).try_into().ok()
}

fn sleep_retry(delay: Duration, progress: &Progress, failed: Option<&AtomicBool>) -> Result<()> {
    let mut remaining = delay;
    while !remaining.is_zero() {
        progress.check()?;
        ensure!(
            failed.is_none_or(|flag| !flag.load(Ordering::Relaxed)),
            "Upload stopped"
        );
        let step = remaining.min(Duration::from_millis(50));
        thread::sleep(step);
        remaining -= step;
    }
    progress.check()?;
    ensure!(
        failed.is_none_or(|flag| !flag.load(Ordering::Relaxed)),
        "Upload stopped"
    );
    Ok(())
}

fn read_body(response: Response, limit: u64) -> Result<Vec<u8>> {
    let response = response.error_for_status()?;
    ensure!(
        response.content_length().is_none_or(|n| n <= limit),
        "GigaFile response is too large."
    );
    // Check the actual stream too. A server can omit the length header.
    let mut body = Vec::new();
    response.take(limit + 1).read_to_end(&mut body)?;
    ensure!(
        body.len() as u64 <= limit,
        "GigaFile response is too large."
    );
    Ok(body)
}

fn chunk_size(size: u64) -> u64 {
    match size.div_ceil(MIB) {
        0..=64 => 8 * MIB,
        65..=256 => 16 * MIB,
        257..=1024 => 32 * MIB,
        _ => 50 * MIB,
    }
}

fn gigafile(url: &Url) -> bool {
    url.as_str().len() <= MAX_URL
        && url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|host| {
            matches!(host, "gigafile.jp" | "gigafile.nu")
                || host.ends_with(".gigafile.jp")
                || host.ends_with(".gigafile.nu")
        })
}

fn endpoint(html: &str) -> Result<String> {
    let re = Regex::new(
        r#"(?m)\bvar\s+server\s*=\s*["']([a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\.gigafile\.(?:jp|nu))["']"#,
    )?;
    let captures = re
        .captures(html)
        .context("GigaFile did not provide an upload server.")?;
    Ok(format!("https://{}/upload_chunk.php", &captures[1]))
}

fn page(link: &str) -> Result<Url> {
    ensure!(link.len() <= MAX_URL, "GigaFile download link is too long.");
    let re = Regex::new(
        r"^https://[a-zA-Z0-9](?:[a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?\.gigafile\.(?:jp|nu)/[a-zA-Z0-9_-]+$",
    )?;
    ensure!(re.is_match(link), "Unexpected GigaFile download link.");
    Ok(Url::parse(link)?)
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .cookie_store(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(None)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(Policy::custom(|attempt| {
            if attempt.previous().len() < 8 && gigafile(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("Unexpected redirect from GigaFile")
            }
        }))
        .build()?)
}

fn discover(client: &Client) -> Result<String> {
    let response = client
        .get("https://gigafile.jp/")
        .timeout(Duration::from_secs(30))
        .send()?;
    let body = read_body(response, MAX_HOME)?;
    endpoint(&String::from_utf8_lossy(&body))
}

// Hold the original file open from inspection through verification. Only
// folder names, never the decompressed contents, are needed for the message.
pub fn existing_zip(
    path: &Path,
    progress: Arc<Progress>,
    send_zip: impl FnOnce(&Path, Arc<Progress>) -> Result<String>,
) -> Result<(String, String)> {
    let (_file, roots) = crate::archive::open_existing(path, &progress)?;
    progress.check()?;
    progress.set(Phase::Connecting);
    let link = send_zip(path, progress).context("Upload failed")?;
    let text = crate::archive::clipboard_text(&link, &roots);
    Ok((link, text))
}

pub fn send(path: &Path, progress: Arc<Progress>) -> Result<String> {
    progress.check()?;
    // Keep a read-only lock on newly created ZIPs too so other apps cannot
    // overwrite or delete the archive while chunks are still uploading.
    let locked = crate::archive::lock_read_only(path)?;
    let size = locked.metadata()?.len();
    check_zip_size(size)?;
    let client = client()?;
    let endpoint = discover(&client)?;
    let link = post_chunks(&client, &endpoint, path, size, chunk_size(size), &progress)?;
    progress.check()?;
    progress.set(Phase::Verifying);
    verify(&client, page(&link)?, size, &progress).context("Could not verify the uploaded ZIP")?;
    progress.check()?;
    Ok(link)
}

fn verify(client: &Client, page: Url, size: u64, progress: &Progress) -> Result<()> {
    verify_with_retry(client, page, size, progress, RETRY_DELAY)
}

fn verify_with_retry(
    client: &Client,
    page: Url,
    size: u64,
    progress: &Progress,
    retry_delay: Duration,
) -> Result<()> {
    for attempt in 1..=MAX_ATTEMPTS {
        progress.check()?;
        match verify_once(client, &page, size) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < MAX_ATTEMPTS => {
                sleep_retry(retry_delay * attempt as u32, progress, None)?;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!()
}

fn verify_once(client: &Client, page: &Url, size: u64) -> Result<()> {
    // The landing page sets a cookie used by the download endpoint. Inspect
    // the response headers without downloading the archive again.
    let id = page.path().trim_start_matches('/');
    client
        .get(page.clone())
        .timeout(Duration::from_secs(30))
        .send()?
        .error_for_status()?;
    let download = page.join("/download.php")?;
    let response = client
        .get(download)
        .query(&[("file", id)])
        .timeout(Duration::from_secs(30))
        .send()?
        .error_for_status()?;
    ensure!(
        response.content_length() == Some(size) && size > 0,
        "GigaFile reported a different file size. Try uploading again."
    );
    Ok(())
}

#[derive(Deserialize)]
struct Reply {
    status: Status,
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Status {
    Code(i64),
    Flag(bool),
}

struct Sequence {
    progress: Arc<Progress>,
    failed: AtomicBool,
    turn: AtomicU64,
}

enum AttemptError {
    Retryable(anyhow::Error, Duration),
    Fatal(anyhow::Error),
}

// Stream independent file ranges. Keep the end of each multipart request
// pending until the previous chunk is acknowledged, as in the Python client.
struct Chunk {
    file: File,
    remaining: u64,
    index: u64,
    sent: Arc<AtomicU64>,
    sequence: Arc<Sequence>,
}

impl Read for Chunk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let seq = &self.sequence;
        loop {
            if seq.failed.load(Ordering::Relaxed) || seq.progress.cancelled.load(Ordering::Relaxed)
            {
                return Err(io::Error::other("Upload stopped"));
            }
            if self.remaining > 1 || seq.turn.load(Ordering::Acquire) == self.index {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let limit = buf
            .len()
            .min(self.remaining.saturating_sub(1).max(1) as usize);
        let n = self.file.read(&mut buf[..limit])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "ZIP changed during upload",
            ));
        }
        self.remaining -= n as u64;
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        seq.progress.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn post_chunks(
    client: &Client,
    endpoint: &str,
    path: &Path,
    size: u64,
    chunk: u64,
    progress: &Arc<Progress>,
) -> Result<String> {
    post_chunks_with_retry(client, endpoint, path, size, chunk, progress, RETRY_DELAY)
}

fn post_chunks_with_retry(
    client: &Client,
    endpoint: &str,
    path: &Path,
    size: u64,
    chunk: u64,
    progress: &Arc<Progress>,
    retry_delay: Duration,
) -> Result<String> {
    check_zip_size(size)?;
    let count = size.div_ceil(chunk);
    let token = Uuid::new_v4().simple().to_string();
    let name = path
        .file_name()
        .context("Missing ZIP name")?
        .to_string_lossy();
    progress.set(Phase::Uploading(size));
    let sequence = Arc::new(Sequence {
        progress: progress.clone(),
        failed: AtomicBool::new(false),
        turn: AtomicU64::new(0),
    });
    let send_attempt =
        |index: u64, sent: Arc<AtomicU64>| -> std::result::Result<Option<String>, AttemptError> {
            progress.check().map_err(AttemptError::Fatal)?;
            let mut file = File::open(path).map_err(|e| AttemptError::Fatal(e.into()))?;
            let current_size = file
                .metadata()
                .map_err(|e| AttemptError::Fatal(e.into()))?
                .len();
            if current_size != size {
                return Err(AttemptError::Fatal(anyhow::anyhow!(
                    "ZIP changed during upload."
                )));
            }
            let offset = index * chunk;
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| AttemptError::Fatal(e.into()))?;
            let remaining = chunk.min(size - offset);
            let data = Chunk {
                file,
                remaining,
                index,
                sent,
                sequence: sequence.clone(),
            };
            let part = Part::reader_with_length(data, remaining)
                .file_name("blob")
                .mime_str("application/octet-stream")
                .map_err(|e| AttemptError::Fatal(e.into()))?;
            let form = Form::new()
                .text("id", token.clone())
                .text("name", name.to_string())
                .text("chunk", index.to_string())
                .text("chunks", count.to_string())
                .text("lifetime", "100")
                .part("file", part);
            let response = client
                .post(endpoint)
                .multipart(form)
                .timeout(CHUNK_TIMEOUT)
                .send()
                .map_err(|e| {
                    if progress.cancelled.load(Ordering::Relaxed)
                        || sequence.failed.load(Ordering::Relaxed)
                    {
                        AttemptError::Fatal(e.into())
                    } else {
                        AttemptError::Retryable(e.into(), Duration::ZERO)
                    }
                })?;
            let status = response.status();
            if !status.is_success() {
                // An unfollowed redirect is not a reqwest error. Return it normally
                // so the worker can tell waiting chunks to stop.
                let error = anyhow::anyhow!(
                    "GigaFile returned HTTP {status} for chunk {} of {count}.",
                    index + 1
                );
                if !status.is_server_error()
                    && !matches!(
                        status,
                        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                    )
                {
                    return Err(AttemptError::Fatal(error));
                }
                let wait = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(retry_after)
                    .unwrap_or_default();
                // Don't wait indefinitely or retry earlier than requested.
                if wait > CHUNK_TIMEOUT {
                    return Err(AttemptError::Fatal(error.context(
                        "GigaFile requested a wait of over an hour. Try again later.",
                    )));
                }
                return Err(AttemptError::Retryable(error, wait));
            }
            let body = read_body(response, MAX_REPLY).map_err(|e| {
                if progress.cancelled.load(Ordering::Relaxed)
                    || sequence.failed.load(Ordering::Relaxed)
                    || e.to_string().contains("too large")
                {
                    AttemptError::Fatal(e)
                } else {
                    AttemptError::Retryable(e, Duration::ZERO)
                }
            })?;
            let reply: Reply = serde_json::from_slice(&body)
                .context("Invalid upload response from GigaFile")
                .map_err(|e| AttemptError::Retryable(e, Duration::ZERO))?;
            if !matches!(reply.status, Status::Code(0) | Status::Flag(false)) {
                return Err(AttemptError::Fatal(anyhow::anyhow!(
                    "GigaFile rejected chunk {} of {count}.",
                    index + 1
                )));
            }
            sequence.turn.fetch_add(1, Ordering::Release);
            Ok(reply.url.filter(|s| !s.is_empty()))
        };
    let send_one = |index: u64| -> Result<Option<String>> {
        for attempt in 1..=MAX_ATTEMPTS {
            let sent = Arc::new(AtomicU64::new(0));
            match send_attempt(index, sent.clone()) {
                Ok(url) => return Ok(url),
                Err(AttemptError::Retryable(_, wait)) if attempt < MAX_ATTEMPTS => {
                    // Undo only this failed attempt so the progress bar stays accurate.
                    progress
                        .bytes
                        .fetch_sub(sent.load(Ordering::Relaxed), Ordering::Relaxed);
                    sleep_retry(
                        wait.max(retry_delay * attempt as u32),
                        progress,
                        Some(&sequence.failed),
                    )?;
                }
                Err(AttemptError::Retryable(e, _) | AttemptError::Fatal(e)) => {
                    progress
                        .bytes
                        .fetch_sub(sent.load(Ordering::Relaxed), Ordering::Relaxed);
                    return Err(e);
                }
            }
        }
        unreachable!()
    };

    // Establish the upload session and cookies before starting the worker pool.
    let link = Mutex::new(send_one(0)?);
    let next = AtomicU64::new(1);
    let error = Mutex::new(None);
    thread::scope(|scope| {
        for _ in 0..8.min(count - 1) {
            scope.spawn(|| {
                while !sequence.failed.load(Ordering::Relaxed) {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    match send_one(index) {
                        Ok(Some(url)) => *link.lock().unwrap() = Some(url),
                        Ok(None) => {}
                        Err(e) => {
                            if !sequence.failed.swap(true, Ordering::Relaxed) {
                                *error.lock().unwrap() = Some(e);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    link.into_inner()
        .unwrap()
        .context("GigaFile did not return a download link.")
}
