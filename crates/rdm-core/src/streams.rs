//! Web page videos, downloaded by RDM itself.
//!
//! yt-dlp finds the addresses of the video and audio streams of a page; RDM
//! then downloads them with its own multi-connection downloader and lets
//! ffmpeg join them. yt-dlp alone uses one connection per stream, which is
//! slow on many sites. RDM picks the number of connections by itself: it
//! adds more while the download gets faster and backs off when the site
//! pushes back. Pages this does not work for are left to yt-dlp.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::watch;

use crate::download::SharedDownload;
use crate::http::{Connections, Ctx, Options};
use crate::tools::hidden;
use crate::util::{sanitize_file_name, unique_file_name};
use crate::ytdlp::{dump_json, format_args, last_error, stem};
use crate::{Download, Error, Kind, PageStreams, RequestInfo, Result, Segment, StreamPart};

/// Most connections RDM opens to a video site on its own.
const MAX_CONNECTIONS: usize = 32;
/// How often the progress of a stream is copied to the download.
const MIRROR_EVERY: Duration = Duration::from_millis(250);

/// What yt-dlp says about the chosen quality.
#[derive(Deserialize)]
struct Selected {
    /// Video and audio streams that are joined afterwards.
    requested_formats: Option<Vec<Stream>>,
    /// A single stream (with video and audio, or audio only).
    #[serde(flatten)]
    single: Stream,
}

#[derive(Clone, Default, Deserialize)]
struct Stream {
    format_id: Option<String>,
    url: Option<String>,
    protocol: Option<String>,
    ext: Option<String>,
    filesize: Option<f64>,
    #[serde(default)]
    http_headers: HashMap<String, String>,
    downloader_options: Option<DownloaderOptions>,
}

#[derive(Clone, Default, Deserialize)]
struct DownloaderOptions {
    /// The site serves the stream in pieces of at most this size.
    http_chunk_size: Option<f64>,
}

impl Selected {
    /// The streams to download, if all are plain files RDM can fetch.
    fn streams(self) -> Option<Vec<Stream>> {
        let streams = match self.requested_formats {
            Some(streams) if !streams.is_empty() => streams,
            _ => vec![self.single],
        };
        let plain = streams
            .iter()
            .all(|s| s.url.is_some() && matches!(s.protocol.as_deref(), Some("http" | "https")));
        (plain && streams.len() <= 2).then_some(streams)
    }
}

impl Stream {
    fn id(&self) -> String {
        sanitize_file_name(self.format_id.as_deref().unwrap_or("0"))
    }

    fn ext(&self) -> &str {
        self.ext.as_deref().unwrap_or("mp4")
    }

    fn chunk(&self) -> Option<u64> {
        let size = self.downloader_options.as_ref()?.http_chunk_size?;
        (size >= 1.0).then_some(size as u64)
    }

    /// The headers yt-dlp would send, split into what [`RequestInfo`] holds
    /// and the rest.
    fn request(&self) -> (RequestInfo, Vec<(String, String)>) {
        let mut req = RequestInfo::default();
        let mut extra = Vec::new();
        for (name, value) in &self.http_headers {
            match name.to_ascii_lowercase().as_str() {
                "user-agent" => req.user_agent = Some(value.clone()),
                "referer" => req.referer = Some(value.clone()),
                "cookie" => req.cookies = Some(value.clone()),
                _ => extra.push((name.clone(), value.clone())),
            }
        }
        (req, extra)
    }
}

/// Downloads the page video with RDM's own downloader. `Ok(false)` means
/// this page is not suited for it and yt-dlp should do the work.
pub(crate) async fn download(
    ctx: &Ctx,
    dl: &SharedDownload,
    cancel: &watch::Receiver<bool>,
    ytdlp: &Path,
    ffmpeg: Option<&Path>,
) -> Result<bool> {
    let (url, option, request, ytdlp_only) = {
        let d = dl.lock().unwrap();
        let Some(option) = d.page.clone() else {
            return Ok(false);
        };
        let ytdlp_only = d.streams.as_ref().is_some_and(|s| s.ytdlp_only);
        (d.url.clone(), option, d.request.clone(), ytdlp_only)
    };
    // Signed-in pages need the browser's cookies, and MP3 needs converting:
    // both are yt-dlp's business.
    let convert = option.audio_only && ffmpeg.is_some();
    if ytdlp_only || request.cookie_file.is_some() || convert {
        return Ok(false);
    }

    let resolve = || async {
        let args = format_args(&option, ffmpeg.is_some());
        let selected: Selected = dump_json(ytdlp, &url, &request, None, &args).await.ok()?;
        selected
            .streams()
            .filter(|s| s.len() == 1 || ffmpeg.is_some())
    };
    let Some(mut streams) = resolve().await else {
        return Ok(false);
    };
    let mut sizes = Vec::with_capacity(streams.len());
    for stream in &streams {
        let size = match stream.filesize {
            Some(size) if size >= 1.0 => Some(size as u64),
            _ => {
                let (req, headers) = stream.request();
                let url = stream.url.as_deref().unwrap_or_default();
                crate::http::remote_size(ctx, url, &req, &headers).await?
            }
        };
        let Some(size) = size else {
            return Ok(false); // no size, no ranges: one connection is all there is
        };
        sizes.push(size);
    }
    let parts = plan_parts(dl, &streams, &sizes).await;

    let mut refreshed = false;
    let mut i = 0;
    while i < parts {
        let result = fetch_part(ctx, dl, cancel, i, &streams[i]).await;
        match result {
            // The addresses expire after a few hours: ask yt-dlp for new ones once.
            Err(Error::Status(403 | 404 | 410)) if !refreshed => {
                refreshed = true;
                match resolve().await {
                    Some(fresh)
                        if fresh
                            .iter()
                            .map(Stream::id)
                            .eq(streams.iter().map(Stream::id)) =>
                    {
                        streams = fresh;
                    }
                    _ => return Err(Error::other("the video addresses changed")),
                }
            }
            Err(e) => return Err(e),
            Ok(()) => i += 1,
        }
    }

    finish(dl, &streams, &option.ext, ffmpeg).await?;
    Ok(true)
}

/// Keeps the progress of an earlier try when the streams are the same.
/// Returns the number of parts.
async fn plan_parts(dl: &SharedDownload, streams: &[Stream], sizes: &[u64]) -> usize {
    let parts: Vec<StreamPart> = streams
        .iter()
        .zip(sizes)
        .map(|(s, &size)| StreamPart {
            format_id: s.id(),
            ext: s.ext().to_owned(),
            size,
            downloaded: 0,
            segments: Vec::new(),
        })
        .collect();
    let same = |old: &[StreamPart]| {
        old.len() == parts.len()
            && old
                .iter()
                .zip(&parts)
                .all(|(a, b)| a.format_id == b.format_id && a.size == b.size)
    };
    let stale = {
        let mut d = dl.lock().unwrap();
        match &d.streams {
            Some(old) if same(&old.parts) => None,
            old => {
                let stale = old.clone();
                d.streams = Some(PageStreams {
                    parts: parts.clone(),
                    ytdlp_only: false,
                });
                d.downloaded = 0;
                d.segments.clear();
                d.size = Some(sizes.iter().sum());
                stale.map(|s| (d.clone(), s))
            }
        }
    };
    if let Some((d, old)) = stale {
        for i in 0..old.parts.len() {
            let _ = tokio::fs::remove_file(part_download(&d, &old.parts, i).part_path()).await;
        }
    }
    parts.len()
}

/// A plain download standing for stream `i`; its file is
/// `<name>.f<format>.<ext>.rdm-part` next to the video.
fn part_download(d: &Download, parts: &[StreamPart], i: usize) -> Download {
    let part = &parts[i];
    let mut sub = d.clone();
    sub.kind = Kind::Http;
    sub.file_name = format!("{}.f{}.{}", stem(&d.file_name), part.format_id, part.ext);
    sub.size = Some(part.size);
    sub.resumable = true;
    sub.downloaded = part.downloaded;
    sub.segments = part.segments.clone();
    sub.streams = None;
    sub.hls = None;
    sub.connections = 0;
    sub
}

/// Downloads stream `i` while its progress shows up in the page download.
async fn fetch_part(
    ctx: &Ctx,
    dl: &SharedDownload,
    cancel: &watch::Receiver<bool>,
    i: usize,
    stream: &Stream,
) -> Result<()> {
    let sub = {
        let d = dl.lock().unwrap();
        let parts = &d.streams.as_ref().expect("planned").parts;
        let part = &parts[i];
        let complete =
            part.downloaded >= part.size && part.segments.iter().all(Segment::is_finished);
        if complete && part_download(&d, parts, i).part_path().exists() {
            return Ok(());
        }
        let (req, _) = stream.request();
        let mut sub = part_download(&d, parts, i);
        sub.url = stream.url.clone().unwrap_or_default();
        sub.request = req;
        sub
    };
    let (_, headers) = stream.request();
    let options = Options {
        connections: Connections::Auto {
            max: MAX_CONNECTIONS,
        },
        chunk: stream.chunk(),
        headers,
    };
    let sub = Arc::new(Mutex::new(sub));
    let task = crate::http::run_with(ctx.clone(), sub.clone(), cancel.clone(), options);
    tokio::pin!(task);
    let mut tick = tokio::time::interval(MIRROR_EVERY);
    let result = loop {
        tokio::select! {
            result = &mut task => break result,
            _ = tick.tick() => mirror(dl, &sub, i),
        }
    };
    mirror(dl, &sub, i);
    result
}

/// Copies the progress of stream `i` into the page download. Its segments
/// are shown one stream after the other, as if they were one file.
fn mirror(dl: &SharedDownload, sub: &SharedDownload, i: usize) {
    let s = sub.lock().unwrap();
    let mut d = dl.lock().unwrap();
    d.connections = s.connections;
    let Some(streams) = d.streams.as_mut() else {
        return;
    };
    streams.parts[i].downloaded = s.downloaded;
    streams.parts[i].segments = s.segments.clone();
    let mut offset = 0;
    let mut segments = Vec::new();
    for part in &streams.parts {
        segments.extend(part.segments.iter().map(|seg| Segment {
            start: seg.start + offset,
            end: seg.end.saturating_add(offset),
            ..*seg
        }));
        offset += part.size;
    }
    d.downloaded = streams.parts.iter().map(|p| p.downloaded).sum();
    d.size = Some(offset);
    d.segments = segments;
}

/// Joins the streams (or renames the only one) into the finished video.
async fn finish(
    dl: &SharedDownload,
    streams: &[Stream],
    merged_ext: &str,
    ffmpeg: Option<&Path>,
) -> Result<()> {
    let (dir, stem, files) = {
        let d = dl.lock().unwrap();
        let parts = &d.streams.as_ref().expect("planned").parts;
        let files: Vec<PathBuf> = (0..parts.len())
            .map(|i| part_download(&d, parts, i).part_path())
            .collect();
        (d.save_dir.clone(), stem(&d.file_name).to_owned(), files)
    };
    let ext = match streams {
        [only] => only.ext().to_owned(),
        _ => merged_ext.to_owned(),
    };
    let name = unique_file_name(&dir, &format!("{stem}.{ext}"), |_| false);
    let target = dir.join(&name);

    if let [only] = files.as_slice() {
        tokio::fs::rename(only, &target).await?;
    } else {
        let ffmpeg = ffmpeg.ok_or(Error::MissingTool(crate::Tool::Ffmpeg))?;
        let joined = dir.join(format!("{name}.rdm-merge"));
        let result = merge(ffmpeg, &files, &joined).await;
        if let Err(e) = result {
            let _ = tokio::fs::remove_file(&joined).await;
            return Err(e);
        }
        tokio::fs::rename(&joined, &target).await?;
        for file in &files {
            let _ = tokio::fs::remove_file(file).await;
        }
    }

    let size = tokio::fs::metadata(&target).await?.len();
    let mut d = dl.lock().unwrap();
    d.file_name = name;
    d.size = Some(size);
    d.downloaded = size;
    d.segments.clear();
    d.streams = None;
    Ok(())
}

/// Puts the video and the audio stream into one MP4 without re-encoding.
async fn merge(ffmpeg: &Path, files: &[PathBuf], target: &Path) -> Result<()> {
    let mut command = hidden(Command::new(ffmpeg));
    command.args(["-y", "-loglevel", "error"]);
    for file in files {
        command.arg("-i").arg(file);
    }
    let output = command
        .args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"])
        .args(["-movflags", "+faststart", "-f", "mp4"])
        .arg(target)
        .stdin(Stdio::null())
        .output()
        .await?;
    if output.status.success() {
        Ok(())
    } else {
        let errors = String::from_utf8_lossy(&output.stderr);
        let last = errors.lines().rev().find(|l| !l.trim().is_empty());
        Err(Error::other(format!(
            "could not join video and audio: {}",
            last.map_or_else(|| last_error(&errors), str::to_owned)
        )))
    }
}

/// RDM's own downloader failed for this page: remove its files and let
/// yt-dlp download everything from now on.
pub(crate) async fn give_up(dl: &SharedDownload) {
    let (d, parts) = {
        let mut d = dl.lock().unwrap();
        let parts = d.streams.take().map(|s| s.parts).unwrap_or_default();
        d.streams = Some(PageStreams {
            parts: Vec::new(),
            ytdlp_only: true,
        });
        d.downloaded = 0;
        d.segments.clear();
        d.connections = 0;
        (d.clone(), parts)
    };
    for i in 0..parts.len() {
        let _ = tokio::fs::remove_file(part_download(&d, &parts, i).part_path()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_plain_streams() {
        let json = r#"{"ext":"mp4","requested_formats":[
            {"format_id":"137","url":"https://v.example/v","protocol":"https","ext":"mp4",
             "filesize":1000,"http_headers":{"User-Agent":"UA","Accept":"*/*"},
             "downloader_options":{"http_chunk_size":10485760}},
            {"format_id":"140","url":"https://v.example/a","protocol":"https","ext":"m4a"}]}"#;
        let selected: Selected = serde_json::from_str(json).unwrap();
        let streams = selected.streams().unwrap();
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].chunk(), Some(10_485_760));
        let (req, extra) = streams[0].request();
        assert_eq!(req.user_agent.as_deref(), Some("UA"));
        assert_eq!(extra, [("Accept".to_owned(), "*/*".to_owned())]);
        assert_eq!(streams[1].chunk(), None);

        // One stream with video and audio.
        let json =
            r#"{"format_id":"18","url":"https://v.example/x","protocol":"https","ext":"mp4"}"#;
        let selected: Selected = serde_json::from_str(json).unwrap();
        assert_eq!(selected.streams().unwrap()[0].id(), "18");

        // Fragmented streams stay with yt-dlp.
        let json =
            r#"{"format_id":"hls-720","url":"https://v.example/x.m3u8","protocol":"m3u8_native"}"#;
        let selected: Selected = serde_json::from_str(json).unwrap();
        assert!(selected.streams().is_none());
        let selected: Selected = serde_json::from_str("{}").unwrap();
        assert!(selected.streams().is_none());
    }
}
