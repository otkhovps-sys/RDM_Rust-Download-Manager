//! Multi-connection HTTP downloader with dynamic segment splitting.
//!
//! The file is cut into byte ranges ("segments"). Every connection claims an
//! unfinished segment; when none is left it steals the second half of the
//! biggest segment still in progress, so all connections stay busy until the
//! very end - the same trick that makes IDM fast.

use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{COOKIE, RANGE, REFERER, USER_AGENT};
use reqwest::{Client, RequestBuilder, StatusCode};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::download::SharedDownload;
use crate::limiter::Limiter;
pub(crate) use crate::tuner::Connections;
use crate::tuner::Tuner;
use crate::{Download, Error, RequestInfo, Result, Segment};

/// Smallest segment we create; splitting needs twice this much left.
const MIN_PIECE: u64 = 1024 * 1024;
/// Bytes buffered per connection before they are written to disk.
const WRITE_BUFFER: usize = 256 * 1024;

/// Everything a running download needs, cheap to clone.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub client: Client,
    pub limiter: Arc<Limiter>,
    pub user_agent: String,
    pub connections: usize,
    pub max_retries: u32,
    pub torrents: Arc<crate::torrent::TorrentClient>,
    pub tools: Arc<crate::tools::Tools>,
}

impl Ctx {
    pub fn get(&self, url: &str, req: &RequestInfo) -> RequestBuilder {
        let ua = req.user_agent.as_deref().unwrap_or(&self.user_agent);
        let mut builder = self.client.get(url).header(USER_AGENT, ua);
        if let Some(referer) = &req.referer {
            builder = builder.header(REFERER, referer);
        }
        if let Some(cookies) = req.cookies.as_deref().filter(|c| !c.is_empty()) {
            builder = builder.header(COOKIE, cookies);
        }
        builder
    }

    /// Runs `op` until it succeeds, retrying transient errors with back-off.
    pub async fn retry<T, F, Fut>(&self, cancel: &mut watch::Receiver<bool>, mut op: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut attempt = 0;
        loop {
            match op().await {
                Err(e) if e.is_transient() && attempt < self.max_retries => {
                    attempt += 1;
                    let delay = Duration::from_secs(u64::from(attempt.min(5)) * 2);
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = cancelled(cancel) => return Err(Error::Cancelled),
                    }
                }
                result => return result,
            }
        }
    }
}

/// Resolves once the download has been asked to stop.
pub(crate) async fn cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Extra wishes for one download on top of [`Ctx`].
#[derive(Clone, Debug)]
pub(crate) struct Options {
    pub connections: Connections,
    /// Largest byte range asked for in one request; some video hosts slow
    /// down or cut longer ones.
    pub chunk: Option<u64>,
    /// Extra request headers.
    pub headers: Vec<(String, String)>,
}

impl Options {
    /// A direct file: as many connections as the user chose.
    pub fn fixed(connections: usize) -> Self {
        Self {
            connections: Connections::Fixed(connections),
            chunk: None,
            headers: Vec::new(),
        }
    }
}

pub(crate) async fn run(ctx: Ctx, dl: SharedDownload, cancel: watch::Receiver<bool>) -> Result<()> {
    let options = Options::fixed(ctx.connections);
    run_with(ctx, dl, cancel, options).await
}

/// Everything the connections of one download share.
struct Transfer {
    ctx: Ctx,
    dl: SharedDownload,
    path: PathBuf,
    chunk: Option<u64>,
    headers: Vec<(String, String)>,
    tuner: Tuner,
}

pub(crate) async fn run_with(
    ctx: Ctx,
    dl: SharedDownload,
    cancel: watch::Receiver<bool>,
    options: Options,
) -> Result<()> {
    let tuner = Tuner::new(options.connections);
    let (path, size, fresh, resumable) = {
        let mut d = dl.lock().unwrap();
        // The partial file was deleted while paused: start over.
        if d.downloaded > 0 && !d.part_path().exists() {
            d.reset_progress();
        }
        prepare(&mut d, tuner.target());
        (d.part_path(), d.size, d.downloaded == 0, d.resumable)
    };

    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(fresh)
        .open(&path)
        .await?;
    if let Some(size) = size {
        file.set_len(size).await?;
    }
    drop(file);

    let transfer = Arc::new(Transfer {
        ctx,
        dl: dl.clone(),
        path,
        chunk: options.chunk,
        headers: options.headers,
        tuner,
    });
    let mut set = JoinSet::new();
    let spawn = |set: &mut JoinSet<Result<()>>| {
        transfer.tuner.join();
        set.spawn(worker(transfer.clone(), cancel.clone()));
    };
    let workers = if resumable {
        transfer.tuner.target()
    } else {
        1
    };
    for _ in 0..workers {
        spawn(&mut set);
    }

    let tune = transfer.tuner.is_auto() && resumable;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut error = None;
    loop {
        tokio::select! {
            joined = set.join_next() => match joined {
                None => break,
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(e))) => error = Some(e),
                Some(Err(e)) => error = Some(Error::other(e.to_string())),
            },
            _ = tick.tick(), if tune => {
                let downloaded = dl.lock().unwrap().downloaded;
                let limit = transfer.ctx.limiter.rate();
                let wanted = transfer.tuner.adjust(Instant::now(), downloaded, limit);
                while transfer.tuner.alive() < wanted && has_work(&dl.lock().unwrap()) {
                    spawn(&mut set);
                }
            }
        }
    }

    if *cancel.borrow() {
        return Err(Error::Cancelled);
    }
    let finished = dl.lock().unwrap().segments.iter().all(Segment::is_finished);
    match (finished, error) {
        (true, _) => Ok(()),
        (false, Some(e)) => Err(e),
        (false, None) => Err(Error::Incomplete),
    }
}

/// A new connection would find something to do.
fn has_work(d: &Download) -> bool {
    d.segments
        .iter()
        .any(|s| !s.is_finished() && (!s.active || s.remaining() >= 2 * MIN_PIECE))
}

/// Total size of a file that can be fetched in ranges; `None` when the
/// server does not say or does not support ranges.
pub(crate) async fn remote_size(
    ctx: &Ctx,
    url: &str,
    req: &RequestInfo,
    headers: &[(String, String)],
) -> Result<Option<u64>> {
    let mut request = ctx.get(url, req).header(RANGE, "bytes=0-0");
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().await?;
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Ok(None);
    }
    // "Content-Range: bytes 0-0/1000" -> 1000
    Ok(response
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit('/').next())
        .and_then(|total| total.trim().parse().ok()))
}

/// Restores progress after a restart or plans fresh segments.
fn prepare(d: &mut Download, connections: usize) {
    if !d.resumable {
        d.reset_progress();
    }
    if d.segments.is_empty() {
        d.segments = plan(d.size, d.resumable, connections);
    }
    for s in &mut d.segments {
        s.active = false;
    }
    d.downloaded = d.segments.iter().map(|s| s.done).sum();
}

fn plan(size: Option<u64>, resumable: bool, connections: usize) -> Vec<Segment> {
    match size {
        Some(size) if resumable && size > 0 => {
            let n = (size / MIN_PIECE).clamp(1, connections as u64);
            let step = size / n;
            (0..n)
                .map(|i| Segment::new(i * step, if i == n - 1 { size } else { (i + 1) * step }))
                .collect()
        }
        Some(size) => vec![Segment::new(0, size)],
        None => vec![Segment::new(0, u64::MAX)],
    }
}

/// Picks the next segment for a connection, splitting a busy one if needed.
fn claim(d: &mut Download) -> Option<usize> {
    if let Some(i) = d
        .segments
        .iter()
        .position(|s| !s.active && !s.is_finished())
    {
        d.segments[i].active = true;
        return Some(i);
    }
    if !d.resumable {
        return None;
    }
    let (i, remaining) = d
        .segments
        .iter()
        .enumerate()
        .filter(|(_, s)| s.active)
        .map(|(i, s)| (i, s.remaining()))
        .max_by_key(|&(_, remaining)| remaining)?;
    if remaining < 2 * MIN_PIECE {
        return None;
    }
    let busy = &mut d.segments[i];
    let mid = busy.pos() + remaining / 2;
    let mut stolen = Segment::new(mid, busy.end);
    stolen.active = true;
    busy.end = mid;
    d.segments.push(stolen);
    Some(d.segments.len() - 1)
}

/// How one request ended.
enum Fetched {
    /// The segment is complete (or nothing was left of it).
    Done,
    /// The request reached its size limit; the segment goes on.
    More,
    /// There are more connections than wanted and this one stops.
    Retire,
}

/// One connection: keeps claiming segments until nothing is left.
async fn worker(t: Arc<Transfer>, cancel: watch::Receiver<bool>) -> Result<()> {
    let seat = Seat {
        tuner: &t.tuner,
        gone: AtomicBool::new(false),
    };
    work(&t, &seat, cancel).await
}

/// Counts a connection as running until it ends or retires.
struct Seat<'a> {
    tuner: &'a Tuner,
    gone: AtomicBool,
}

impl Seat<'_> {
    fn retire(&self) -> bool {
        let chosen = !self.gone.load(Ordering::Relaxed) && self.tuner.retire();
        if chosen {
            self.gone.store(true, Ordering::Relaxed);
        }
        chosen
    }
}

impl Drop for Seat<'_> {
    fn drop(&mut self) {
        if !*self.gone.get_mut() {
            self.tuner.leave();
        }
    }
}

async fn work(t: &Transfer, seat: &Seat<'_>, cancel: watch::Receiver<bool>) -> Result<()> {
    let mut retry_cancel = cancel.clone();
    loop {
        if seat.retire() {
            return Ok(());
        }
        let Some(i) = claim(&mut t.dl.lock().unwrap()) else {
            return Ok(());
        };
        let result = loop {
            let fetched = t
                .ctx
                .retry(&mut retry_cancel, || fetch(t, seat, i, cancel.clone()))
                .await;
            if !matches!(fetched, Ok(Fetched::More)) {
                break fetched;
            }
        };
        t.dl.lock().unwrap().segments[i].active = false;
        // On error the segment stays unfinished, so other connections retry it.
        if let Fetched::Retire = result? {
            return Ok(());
        }
    }
}

/// Streams (a part of) one segment into the file.
async fn fetch(
    t: &Transfer,
    seat: &Seat<'_>,
    i: usize,
    mut cancel: watch::Receiver<bool>,
) -> Result<Fetched> {
    let (url, req, pos, end, resumable) = {
        let mut d = t.dl.lock().unwrap();
        if !d.resumable && d.segments[i].done > 0 {
            // Without range support a broken transfer restarts from zero.
            d.segments[i].done = 0;
            d.downloaded = 0;
        }
        let s = d.segments[i];
        (
            d.url.clone(),
            d.request.clone(),
            s.pos(),
            s.end,
            d.resumable,
        )
    };
    if pos >= end {
        return Ok(Fetched::Done);
    }
    // Where this request stops; the segment may go on after it.
    let limit = match t.chunk {
        Some(chunk) if resumable => pos.saturating_add(chunk).min(end),
        _ => end,
    };

    let mut request = t.ctx.get(&url, &req);
    for (name, value) in &t.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if resumable {
        let range = match limit {
            u64::MAX => format!("bytes={pos}-"),
            limit => format!("bytes={pos}-{}", limit - 1),
        };
        request = request.header(RANGE, range);
    }
    let response = tokio::select! {
        r = request.send() => r?,
        () = cancelled(&mut cancel) => return Err(Error::Cancelled),
    };
    let status = response.status();
    if !status.is_success() {
        // Too many connections for this server: use fewer.
        if matches!(status.as_u16(), 403 | 429 | 503) {
            t.tuner.throttled();
        }
        return Err(Error::Status(status.as_u16()));
    }
    if resumable && status != StatusCode::PARTIAL_CONTENT {
        return Err(Error::other("the server no longer supports resuming"));
    }

    let mut file = OpenOptions::new().write(true).open(&t.path).await?;
    file.seek(SeekFrom::Start(pos)).await?;
    let mut writer = SegmentWriter {
        file,
        dl: &t.dl,
        i,
        pos,
        limit,
        buf: Vec::with_capacity(WRITE_BUFFER),
    };

    t.dl.lock().unwrap().connections += 1;
    let mut stream = response.bytes_stream();
    let result = loop {
        let chunk = tokio::select! {
            chunk = stream.next() => chunk,
            () = cancelled(&mut cancel) => break Err(Error::Cancelled),
        };
        match chunk {
            Some(Ok(bytes)) => {
                t.ctx.limiter.acquire(bytes.len()).await;
                match writer.push(&bytes).await {
                    Ok(false) if seat.retire() => break Ok(Fetched::Retire),
                    Ok(false) => {}
                    Ok(true) => break Ok(writer.reached()),
                    Err(e) => break Err(e),
                }
            }
            Some(Err(e)) => break Err(e.into()),
            None => break writer.end_of_stream().await,
        }
    };
    t.dl.lock().unwrap().connections -= 1;
    // Always keep what was received, even when stopping or failing.
    let flushed = writer.finish().await;
    result.and_then(|fetched| flushed.map(|()| fetched))
}

/// Buffers incoming bytes and records progress once they are written.
struct SegmentWriter<'a> {
    file: tokio::fs::File,
    dl: &'a SharedDownload,
    i: usize,
    /// File offset where `buf` starts.
    pos: u64,
    /// Where the current request stops.
    limit: u64,
    buf: Vec<u8>,
}

impl SegmentWriter<'_> {
    /// Where this request has to stop. The segment's end may move closer
    /// while we download because another connection stole part of it.
    fn end(&self) -> u64 {
        self.dl.lock().unwrap().segments[self.i].end.min(self.limit)
    }

    /// The request got all it asked for: the whole segment or a part of it.
    fn reached(&self) -> Fetched {
        if self.dl.lock().unwrap().segments[self.i].is_finished() {
            Fetched::Done
        } else {
            Fetched::More
        }
    }

    /// Returns `true` once the request has all it asked for.
    async fn push(&mut self, bytes: &[u8]) -> Result<bool> {
        let end = self.end();
        let room = end.saturating_sub(self.pos + self.buf.len() as u64);
        let take = (bytes.len() as u64).min(room) as usize;
        self.buf.extend_from_slice(&bytes[..take]);
        let reached = self.pos + self.buf.len() as u64 >= end;
        if reached || self.buf.len() >= WRITE_BUFFER {
            self.write_buffer().await?;
        }
        Ok(reached)
    }

    async fn write_buffer(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        self.file.write_all(&self.buf).await?;
        let n = self.buf.len() as u64;
        self.buf.clear();
        self.pos += n;
        let mut d = self.dl.lock().unwrap();
        d.segments[self.i].done += n;
        d.downloaded += n;
        Ok(())
    }

    /// The server closed the stream: fine for unknown sizes, an error otherwise.
    async fn end_of_stream(&mut self) -> Result<Fetched> {
        self.write_buffer().await?;
        if self.pos >= self.end() {
            return Ok(self.reached());
        }
        let mut d = self.dl.lock().unwrap();
        let segment = &mut d.segments[self.i];
        if segment.end == u64::MAX {
            segment.end = segment.pos();
            d.size = Some(d.downloaded);
            return Ok(Fetched::Done);
        }
        Err(Error::Incomplete)
    }

    async fn finish(mut self) -> Result<()> {
        self.write_buffer().await?;
        self.file.flush().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_segments() {
        let segs = plan(Some(10 * MIN_PIECE), true, 4);
        assert_eq!(segs.len(), 4);
        assert_eq!(segs[0].start, 0);
        assert_eq!(segs[3].end, 10 * MIN_PIECE);
        assert!(segs.windows(2).all(|w| w[0].end == w[1].start));
        assert_eq!(plan(Some(100), true, 8).len(), 1);
        assert_eq!(plan(None, false, 8)[0].end, u64::MAX);
    }
}
