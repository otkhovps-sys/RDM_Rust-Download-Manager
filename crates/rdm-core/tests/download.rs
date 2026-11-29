//! End-to-end tests against a tiny local HTTP server.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use rdm_core::{Engine, NewDownload, RequestInfo, Settings, Status};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves `data` at any path. Honors `Range` when `ranges` is true.
fn serve(data: Arc<Vec<u8>>, ranges: bool, connections: Arc<AtomicUsize>) -> u16 {
    serve_routes(move |_| Some(data.clone()), ranges, connections)
}

/// Serves whatever `route` returns for a path (404 for `None`). Responses are
/// sent slowly in small pieces so pausing can be tested.
fn serve_routes(
    route: impl Fn(&str) -> Option<Arc<Vec<u8>>> + Send + Sync + 'static,
    ranges: bool,
    connections: Arc<AtomicUsize>,
) -> u16 {
    let route = Arc::new(route);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        rt.block_on(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (route, connections) = (route.clone(), connections.clone());
                tokio::spawn(async move {
                    connections.fetch_add(1, Ordering::SeqCst);
                    let mut buf = vec![0; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
                    let Some(data) = route(&path) else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    };
                    let range = request
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .filter(|_| ranges)
                        .map(|r| {
                            let (a, b) = r.trim().split_once('-').unwrap();
                            let end = if b.is_empty() { data.len() - 1 } else { b.parse().unwrap() };
                            (a.parse::<usize>().unwrap(), end)
                        });
                    let (status, start, end) = match range {
                        Some((a, b)) => ("206 Partial Content", a, b),
                        None => ("200 OK", 0, data.len() - 1),
                    };
                    let mut head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"test.bin\"\r\nConnection: close\r\n",
                        end - start + 1
                    );
                    if range.is_some() {
                        head += &format!("Content-Range: bytes {start}-{end}/{}\r\n", data.len());
                    }
                    head += "\r\n";
                    if sock.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    // At most 8 MB/s per connection, so that even on a fast
                    // machine a download is still running when a test pauses it.
                    for chunk in data[start..=end].chunks(16 * 1024) {
                        if sock.write_all(chunk).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                });
            }
        });
    });
    port
}

fn test_data(len: usize) -> Arc<Vec<u8>> {
    let mut x: u32 = 12345;
    Arc::new(
        (0..len)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x >> 16) as u8
            })
            .collect(),
    )
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rdm-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn engine(name: &str) -> (Engine, PathBuf) {
    static DATA_DIR: Once = Once::new();
    // SAFETY: set once, before any engine (and its threads) exists.
    DATA_DIR.call_once(|| unsafe { std::env::set_var("RDM_DATA_DIR", temp_dir("data")) });
    let dir = temp_dir(name);
    let engine = Engine::new().unwrap();
    engine.set_settings(Settings {
        connections: 8,
        download_dir: dir.clone(),
        ..Settings::default()
    });
    (engine, dir)
}

fn wait_for(engine: &Engine, id: u64, done: impl Fn(&Status) -> bool) -> rdm_core::Download {
    let start = Instant::now();
    loop {
        let d = engine.get(id).unwrap();
        if done(&d.status) {
            return d;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timeout, status {:?}",
            d.status
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn add(engine: &Engine, port: u16, dir: &std::path::Path) -> u64 {
    let url = format!("http://127.0.0.1:{port}/files/test.bin");
    let probe = probe_now(engine, &url, RequestInfo::default()).unwrap();
    assert_eq!(probe.file_name, "test.bin");
    let mut new = NewDownload::from_probe(&probe, RequestInfo::default(), &engine.settings());
    new.save_dir = dir.to_path_buf();
    engine.add(new)
}

#[test]
fn segmented_download_with_pause_and_resume() {
    let data = test_data(24 * 1024 * 1024 + 123);
    let connections = Arc::new(AtomicUsize::new(0));
    let port = serve(data.clone(), true, connections.clone());
    let (engine, dir) = engine("segmented");

    let id = add(&engine, port, &dir);
    let d = engine.get(id).unwrap();
    assert!(d.resumable);
    assert_eq!(d.size, Some(data.len() as u64));

    // Pause in the middle, then resume.
    wait_for(&engine, id, |_| {
        engine.get(id).unwrap().downloaded > 4 * 1024 * 1024
    });
    engine.pause(id);
    std::thread::sleep(Duration::from_millis(300));
    let paused = engine.get(id).unwrap();
    assert_eq!(paused.status, Status::Paused);
    assert!(paused.downloaded < data.len() as u64);
    engine.resume(id);

    let d = wait_for(&engine, id, |s| {
        matches!(s, Status::Completed | Status::Failed(_))
    });
    assert_eq!(d.status, Status::Completed);
    assert!(
        d.segments.len() >= 8,
        "expected parallel segments, got {}",
        d.segments.len()
    );
    assert!(connections.load(Ordering::SeqCst) > 8);
    assert_eq!(std::fs::read(d.path()).unwrap(), *data);
    assert!(!d.part_path().exists());
    engine.shutdown();
}

#[test]
fn single_connection_without_range_support() {
    let data = test_data(3 * 1024 * 1024);
    let port = serve(data.clone(), false, Arc::new(AtomicUsize::new(0)));
    let (engine, dir) = engine("single");

    let id = add(&engine, port, &dir);
    assert!(!engine.get(id).unwrap().resumable);
    let d = wait_for(&engine, id, |s| {
        matches!(s, Status::Completed | Status::Failed(_))
    });
    assert_eq!(d.status, Status::Completed);
    assert_eq!(std::fs::read(d.path()).unwrap(), *data);
    engine.shutdown();
}

#[test]
fn hls_stream_with_aes128() {
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    type Enc = cbc::Encryptor<aes::Aes128>;

    let key = *b"0123456789abcdef";
    let parts: Vec<Vec<u8>> = (0..6)
        .map(|i| test_data(200_000 + i * 1000).to_vec())
        .collect();
    let playlist = {
        let mut p = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n"
            .to_owned();
        for i in 0..parts.len() {
            p += &format!("#EXTINF:4,\nseg{i}.ts\n");
        }
        p + "#EXT-X-ENDLIST\n"
    };
    let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nlow/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900\nhd/index.m3u8\n";
    let encrypted: Vec<Arc<Vec<u8>>> = parts
        .iter()
        .enumerate()
        .map(|(i, part)| {
            let iv = (3 + i as u128).to_be_bytes(); // IV = media sequence number
            Arc::new(Enc::new(&key.into(), &iv.into()).encrypt_padded_vec_mut::<Pkcs7>(part))
        })
        .collect();

    let port = serve_routes(
        move |path| match path {
            "/video/master.m3u8" => Some(Arc::new(master.as_bytes().to_vec())),
            "/video/hd/index.m3u8" => Some(Arc::new(playlist.clone().into_bytes())),
            "/video/hd/key.bin" => Some(Arc::new(key.to_vec())),
            _ => path
                .strip_prefix("/video/hd/seg")
                .and_then(|rest| rest.strip_suffix(".ts"))
                .and_then(|n| encrypted.get(n.parse::<usize>().ok()?).cloned()),
        },
        false,
        Arc::new(AtomicUsize::new(0)),
    );
    let (engine, dir) = engine("hls");
    let url = format!("http://127.0.0.1:{port}/video/master.m3u8");
    let probe = probe_now(&engine, &url, RequestInfo::default()).unwrap();
    assert_eq!(probe.kind, rdm_core::Kind::Hls);
    assert_eq!(probe.hls_segments, Some(6));
    assert_eq!(probe.file_name, "master.ts");

    let mut new = NewDownload::from_probe(&probe, RequestInfo::default(), &engine.settings());
    new.save_dir = dir.clone();
    let id = engine.add(new);
    let d = wait_for(&engine, id, |s| {
        matches!(s, Status::Completed | Status::Failed(_))
    });
    assert_eq!(d.status, Status::Completed);
    assert_eq!(std::fs::read(d.path()).unwrap(), parts.concat());
    engine.shutdown();
}

#[test]
fn torrent_from_local_seeder() {
    use librqbit::{CreateTorrentOptions, ListenerOptions, Session, SessionOptions};

    // librqbit needs IPv6 sockets (always there on desktops and CI runners,
    // but some containers disable IPv6 completely).
    if std::net::UdpSocket::bind("[::]:0").is_err() {
        eprintln!("skipping: IPv6 sockets are not available here");
        return;
    }

    // Content to share: a folder with two files.
    let dir = temp_dir("torrent");
    let source = dir.join("seed").join("My Album");
    std::fs::create_dir_all(&source).unwrap();
    let song = test_data(3 * 1024 * 1024 + 7);
    let cover = test_data(200_000);
    std::fs::write(source.join("song.flac"), &*song).unwrap();
    std::fs::write(source.join("cover.jpg"), &*cover).unwrap();

    // A seeder on localhost plus a minimal HTTP tracker pointing at it.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let seeder_port = Arc::new(AtomicUsize::new(0));
    let tracker_port = {
        let seeder_port = seeder_port.clone();
        serve_routes(
            move |path| {
                path.starts_with("/announce").then(|| {
                    let port = seeder_port.load(Ordering::SeqCst) as u16;
                    let mut body = b"d8:intervali5e5:peers6:".to_vec();
                    body.extend_from_slice(&[127, 0, 0, 1]);
                    body.extend_from_slice(&port.to_be_bytes());
                    body.push(b'e');
                    Arc::new(body)
                })
            },
            false,
            Arc::new(AtomicUsize::new(0)),
        )
    };
    let torrent_bytes = rt.block_on(async {
        let opts = SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            ipv4_only: true,
            listen: Some(ListenerOptions {
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                ipv4_only: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let seeder = Session::new_with_opts(dir.join("seed"), opts)
            .await
            .unwrap();
        seeder_port.store(
            seeder.listen_addr().unwrap().port() as usize,
            Ordering::SeqCst,
        );
        let tracker = format!("http://127.0.0.1:{tracker_port}/announce");
        let (created, _handle) = seeder
            .create_and_serve_torrent(
                &source,
                CreateTorrentOptions {
                    name: None,
                    trackers: vec![tracker],
                    piece_length: Some(65536),
                },
            )
            .await
            .unwrap();
        // Keep the seeder alive for the rest of the test.
        std::mem::forget(seeder);
        created.as_bytes().unwrap()
    });
    let torrent_file = dir.join("album.torrent");
    std::fs::write(&torrent_file, &torrent_bytes).unwrap();

    let (engine, _) = engine("torrent-client");
    let probe = probe_now(
        &engine,
        torrent_file.to_str().unwrap(),
        RequestInfo::default(),
    )
    .unwrap();
    assert_eq!(probe.kind, rdm_core::Kind::Torrent);
    assert_eq!(probe.file_name, "My Album");
    let meta = probe.torrent.clone().unwrap();
    assert!(meta.multi_file);
    assert_eq!(meta.files.len(), 2);

    let mut new = NewDownload::from_probe(&probe, RequestInfo::default(), &engine.settings());
    assert_eq!(
        new.category,
        rdm_core::Category::Music,
        "category of the biggest file"
    );
    new.save_dir = dir.join("downloads");
    let id = engine.add(new);
    let d = wait_for(&engine, id, |s| {
        matches!(s, Status::Completed | Status::Failed(_))
    });
    assert_eq!(d.status, Status::Completed);
    let folder = dir.join("downloads").join("My Album");
    assert_eq!(std::fs::read(folder.join("song.flac")).unwrap(), *song);
    assert_eq!(std::fs::read(folder.join("cover.jpg")).unwrap(), *cover);
    assert_eq!(d.size, Some((song.len() + cover.len()) as u64));
    engine.shutdown();
    std::mem::forget(rt);
}

/// A stand-in for yt-dlp that speaks the same command line and progress
/// format, installed (with an empty `ffmpeg`) into RDM's tools folder.
#[cfg(unix)]
const FAKE_YT_DLP: &str = r#"#!/bin/sh
out=""; json=0; prev=""; cookies=0; url=""; select=0
for a in "$@"; do
  [ "$prev" = "-o" ] && out="$a"
  [ "$a" = "-f" ] && select=1
  [ "$a" = "--dump-single-json" ] && json=1
  [ "$a" = "--cookies" ] && cookies=1
  [ "$a" = "-U" ] && exit 0
  prev="$a"; url="$a"
done
case "$url" in *private*)
  if [ $cookies = 0 ]; then echo "ERROR: Sign in to confirm your age" >&2; exit 1; fi;;
esac
case "$url" in */native/*)
  if [ $json = 1 ] && [ $select = 1 ]; then
    base="http://127.0.0.1:${url##*/}"
    echo '{"ext":"mp4","requested_formats":[
      {"format_id":"137","protocol":"http","ext":"mp4","url":"'$base'/v","filesize":6291456,
       "http_headers":{"User-Agent":"yt-dlp-UA","Accept":"*/*"},
       "downloader_options":{"http_chunk_size":1048576}},
      {"format_id":"140","protocol":"http","ext":"m4a","url":"'$base'/a"}]}'
    exit 0
  fi;;
esac
if [ $json = 1 ]; then
  echo '{"title":"My: Video?","formats":[
    {"height":null,"vcodec":"none","acodec":"opus","ext":"webm","filesize":1000},
    {"height":720,"vcodec":"avc1","acodec":"none","ext":"mp4","filesize":5000},
    {"height":360,"vcodec":"avc1","acodec":"mp4a","ext":"mp4","filesize":2000}]}'
  exit 0
fi
file=$(printf '%s' "$out" | sed 's/%(ext)s/mp4/')
echo "RDM|2500|5000|NA"; sleep 0.2
echo "RDM|5000|5000|NA"
echo "RDM|400|NA|1000.0"; sleep 0.2
echo "RDM|1000|NA|1000.0"
printf 'video-data' > "$file"
echo "RDMFILE|$file"
"#;

/// Joins its inputs one after the other into the last argument.
#[cfg(unix)]
const FAKE_FFMPEG: &str = r#"#!/bin/sh
out=""; prev=""; tmp="$(mktemp)"
for a in "$@"; do
  [ "$prev" = "-i" ] && cat "$a" >> "$tmp"
  prev="$a"; out="$a"
done
[ -n "$out" ] && mv "$tmp" "$out"
exit 0
"#;

#[cfg(unix)]
fn install_fake_tools() {
    use std::os::unix::fs::PermissionsExt;
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let tools = rdm_core::data_dir().join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        for (name, content) in [("yt-dlp", FAKE_YT_DLP), ("ffmpeg", FAKE_FFMPEG)] {
            let path = tools.join(name);
            std::fs::write(&path, content).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    });
}

fn probe_now(
    engine: &Engine,
    url: &str,
    request: RequestInfo,
) -> rdm_core::Result<rdm_core::ProbeResult> {
    let mut handle = engine.probe(url, request);
    let start = Instant::now();
    loop {
        if let Some(result) = handle.try_take() {
            return result;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "probe timeout");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs the whole web-page-video flow through the yt-dlp stand-in.
#[cfg(unix)]
#[test]
fn page_video_through_yt_dlp() {
    let (engine, dir) = engine("page");
    install_fake_tools();
    assert!(engine.tool_path(rdm_core::Tool::YtDlp).is_some());

    let request = RequestInfo {
        page: true,
        ..Default::default()
    };
    let probe = probe_now(&engine, "https://video.example/watch?v=1", request.clone()).unwrap();
    assert_eq!(probe.kind, rdm_core::Kind::Page);
    assert_eq!(probe.file_name, "My_ Video_.mp4");
    let labels: Vec<_> = probe.page.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["720p", "360p", "Audio only (MP3)"]);
    assert_eq!(probe.size, Some(6000));

    let mut new = NewDownload::from_probe(&probe, request, &engine.settings());
    assert_eq!(new.category, rdm_core::Category::Video);
    new.save_dir = dir.clone();
    let id = engine.add(new);
    let d = wait_for(&engine, id, |s| {
        matches!(s, Status::Completed | Status::Failed(_))
    });
    assert_eq!(d.status, Status::Completed);
    assert_eq!(d.file_name, "My_ Video_.mp4");
    assert_eq!(std::fs::read(d.path()).unwrap(), b"video-data");
    assert_eq!(d.size, Some(10));
    engine.shutdown();
}

/// yt-dlp only finds the streams; RDM downloads them with several
/// connections (in pieces where the site wants that) and ffmpeg joins them.
#[cfg(unix)]
#[test]
fn page_video_streams_downloaded_by_rdm() {
    let video = test_data(6 * 1024 * 1024);
    let audio = test_data(2 * 1024 * 1024 + 7);
    let connections = Arc::new(AtomicUsize::new(0));
    let (v, a) = (video.clone(), audio.clone());
    let port = serve_routes(
        move |path| match path {
            "/v" => Some(v.clone()),
            "/a" => Some(a.clone()),
            _ => None,
        },
        true,
        connections.clone(),
    );
    let (engine, dir) = engine("native");
    install_fake_tools();
    let request = RequestInfo {
        page: true,
        ..Default::default()
    };
    let url = format!("https://video.example/native/{port}");
    let probe = probe_now(&engine, &url, request.clone()).unwrap();
    let mut new = NewDownload::from_probe(&probe, request, &engine.settings());
    new.save_dir = dir.clone();
    let id = engine.add(new);
    let d = wait_for(&engine, id, |s| {
        matches!(s, Status::Completed | Status::Failed(_))
    });
    assert_eq!(d.status, Status::Completed);
    assert_eq!(d.file_name, "My_ Video_.mp4");
    let mut joined = video.to_vec();
    joined.extend_from_slice(&audio);
    let got = std::fs::read(d.path()).unwrap();
    assert!(
        got == joined,
        "wrong content: {} bytes, starts {:?}",
        got.len(),
        &got[..got.len().min(12)]
    );
    assert_eq!(d.size, Some(joined.len() as u64));
    // Several connections, and the 6 MB video in 1 MB requests.
    assert!(connections.load(Ordering::SeqCst) >= 8);
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".rdm-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    engine.shutdown();
}

/// Streams RDM's own downloader cannot join (DASH, HLS with a separate audio
/// track) are handed to yt-dlp.
#[cfg(unix)]
#[test]
fn split_streams_go_to_yt_dlp() {
    let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",URI=\"audio.m3u8\"\n\
                  #EXT-X-STREAM-INF:BANDWIDTH=900,AUDIO=\"a\"\nvideo.m3u8\n";
    let port = serve_routes(
        move |path| match path {
            "/live/master.m3u8" => Some(Arc::new(master.as_bytes().to_vec())),
            "/live/manifest.mpd" => Some(Arc::new(b"<MPD></MPD>".to_vec())),
            _ => None,
        },
        false,
        Arc::new(AtomicUsize::new(0)),
    );
    let (engine, _) = engine("split");
    install_fake_tools();
    for file in ["master.m3u8", "manifest.mpd"] {
        let url = format!("http://127.0.0.1:{port}/live/{file}");
        let probe = probe_now(&engine, &url, RequestInfo::default()).unwrap();
        assert_eq!(probe.kind, rdm_core::Kind::Page, "{file}");
        assert!(!probe.page.is_empty());
    }
    engine.shutdown();
}

/// Signed-in content: the first try is anonymous, the browser's cookies are
/// used (and kept for the download) only when the site refuses without them.
#[cfg(unix)]
#[test]
fn page_that_needs_cookies() {
    let (engine, _) = engine("cookies");
    install_fake_tools();
    let request = RequestInfo {
        page: true,
        cookie_file: Some(
            "# Netscape HTTP Cookie File\n.video.example\tTRUE\t/\tTRUE\t0\tsid\tabc\n".into(),
        ),
        ..Default::default()
    };

    let public = probe_now(&engine, "https://video.example/watch?v=1", request.clone()).unwrap();
    assert!(!public.used_cookies);
    let new = NewDownload::from_probe(&public, request.clone(), &engine.settings());
    assert_eq!(
        new.request.cookie_file, None,
        "cookies are dropped when not needed"
    );

    let private = probe_now(&engine, "https://video.example/private/2", request.clone()).unwrap();
    assert!(private.used_cookies);
    let new = NewDownload::from_probe(&private, request.clone(), &engine.settings());
    assert!(new.request.cookie_file.is_some());

    // Without cookies to offer, the site's own message is reported.
    let anonymous = RequestInfo {
        page: true,
        ..Default::default()
    };
    let error = probe_now(&engine, "https://video.example/private/2", anonymous).unwrap_err();
    assert!(error.to_string().contains("Sign in"), "{error}");
    engine.shutdown();
}

/// Finds a newer release, downloads its installer and checks the checksum.
#[test]
fn update_from_release_page() {
    use sha2::{Digest, Sha256};
    let installer = test_data(300_000);
    let hash: String = Sha256::digest(installer.as_slice())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let port_cell = Arc::new(std::sync::OnceLock::<u16>::new());
    let (cell, setup) = (port_cell.clone(), installer.clone());
    let port = serve_routes(
        move |path| {
            let base = format!("http://127.0.0.1:{}", cell.get().unwrap());
            match path {
                "/latest" => Some(Arc::new(
                    format!(
                        r#"{{"tag_name":"v99.0.0","body":"New things","html_url":"{base}/page",
                        "assets":[{{"name":"rdm-99.0.0-setup.exe","browser_download_url":"{base}/setup"}},
                                  {{"name":"SHA256SUMS","browser_download_url":"{base}/sums"}}]}}"#
                    )
                    .into_bytes(),
                )),
                "/setup" => Some(setup.clone()),
                "/sums" => Some(Arc::new(
                    format!("{hash}  rdm-99.0.0-setup.exe\n").into_bytes(),
                )),
                _ => None,
            }
        },
        false,
        Arc::new(AtomicUsize::new(0)),
    );
    port_cell.set(port).unwrap();
    let (engine, _) = engine("update");
    // SAFETY: only this test reads the variable.
    unsafe { std::env::set_var("RDM_UPDATE_URL", format!("http://127.0.0.1:{port}/latest")) };

    let wait = |mut check: rdm_core::UpdateCheck| loop {
        if let Some(result) = check.try_take() {
            break result;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let update = wait(engine.check_update(true))
        .unwrap()
        .expect("newer release");
    assert_eq!(update.version, "99.0.0");
    assert_eq!(update.notes, "New things");
    // Automatic checks happen once a day.
    assert!(wait(engine.check_update(false)).unwrap().is_none());

    let handle = engine.download_update(&update);
    let result = loop {
        if let Some(result) = handle.result() {
            break result;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    result.unwrap();
    let file = rdm_core::data_dir()
        .join("updates")
        .join("rdm-99.0.0-setup.exe");
    assert_eq!(std::fs::read(file).unwrap(), *installer);
    engine.shutdown();
}
