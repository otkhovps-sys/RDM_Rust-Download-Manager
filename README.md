# RDM - Rust Download Manager

A small, fast, free and open source download manager written in Rust, modelled
after the classic Internet Download Manager: multi-connection downloads,
pause/resume, categories, a download queue and a browser extension that picks
up downloads, videos and audio from web pages.

![RDM main window with a progress window](docs/screenshot.png)

- **Multi-connection downloads** - files are split into segments that download
  in parallel. When a connection finishes early it takes over half of the
  largest remaining segment (dynamic segmentation), so every connection stays
  busy until the end. Direct files use as many connections as you choose (1
  to 256).
- **Smart connections for videos** - on video sites yt-dlp only finds the
  video and audio streams; RDM downloads them itself and picks the number of
  connections on its own. It starts with 4, doubles them while the download
  gets clearly faster, steps back when more connections bring nothing, and
  halves them at once when the site answers "too many requests" (at most 32).
  ffmpeg then joins picture and sound without re-encoding. Pages where this
  does not work (split HLS/DASH streams, signed-in pages, MP3 conversion) are
  left to yt-dlp as before.
- **Pause / resume** - also after closing RDM or restarting the computer, for
  every server that supports range requests. Broken connections are retried
  automatically.
- **Video and audio grabbing** - the browser extension detects media on a page
  and shows a *Download this video* button over the player. Direct files, HLS
  (`.m3u8`, including AES-128 encrypted ones) and DASH (`.mpd`) streams are
  supported; streams whose picture and sound come separately are joined with
  yt-dlp and ffmpeg. When a player hides its stream, RDM can still try the
  page address itself. In feeds (TikTok, Reels, ...) the button offers the
  one video you are pointing at - found through the link to its own page -
  instead of every clip the feed has preloaded; those sit under *More*.
- **YouTube and other video sites** - on video pages the button sends the
  page to RDM, which lists the available qualities (up to 4K, or audio only
  as MP3) and downloads through [yt-dlp](https://github.com/yt-dlp/yt-dlp).
  yt-dlp and ffmpeg are not bundled: the Windows installer downloads the
  official builds during setup (skipped when they are already there), and RDM
  offers the same the first time they are needed. Checksums are verified, and
  the yt-dlp copy RDM installed keeps itself up to date, because video sites
  change often. Pages that need you to be signed in (private or
  age-restricted videos) are retried with the browser's cookies for that
  site; pages that work without them never get the cookies.
- **System tray** - closing the window keeps RDM and its downloads running in
  the tray; the tray menu shows, adds, stops and resumes downloads, and
  *Exit* really quits.
- **Torrents** - magnet links, `.torrent` files and `.torrent` URLs, with a
  checklist to pick which files of the torrent to download. Magnet links
  clicked in the browser open in RDM. Torrents stop when complete (no
  seeding afterwards).
- **Browser integration** - downloads of the file types you choose are taken
  over from Chrome, Edge, Brave and Firefox automatically, with cookies and
  referer so logged-in downloads work. There is also a *Download with RDM*
  context menu.
- **IDM-like interface** - toolbar, category tree (Compressed, Documents,
  Music, Programs, Video), sortable list, *Download File Info*, progress window
  with per-connection details and *Download complete* dialog. Light and dark
  themes with matching icons, and an optional background picture
  (*Options → General*).
- **Updates itself** - once a day RDM looks for a new release on GitHub
  (*Help → Check for updates* asks right away; *Options → General* turns the
  daily check off). On Windows *Update now* downloads the installer, checks
  it against the release's `SHA256SUMS`, closes RDM, installs silently and
  starts the new version; downloads keep their progress. On macOS and Linux
  RDM opens the release page.
- **Queue and speed limiter** - choose how many downloads run at once,
  connections per file and a global speed limit.
- **Light** - a single native binary of a few MB, no runtime, no bundled
  browser engine. Idle CPU use is zero.

> RDM does not download DRM protected streams (for example Netflix or Widevine
> content). Only download what you have the right to, and respect the terms
> of the sites you use.

## Download

Everything is on the
[Releases page](https://github.com/otkhovps-sys/RDM_Rust-Download-Manager/releases):

- **Windows installer** (`rdm-<version>-setup.exe`) - installs for the current
  user without administrator rights, adds Start menu and optional desktop
  shortcuts, downloads yt-dlp and ffmpeg, and can start RDM with Windows and
  open `.torrent` files and magnet links with it. Uninstall from
  *Settings → Apps* as usual.
- **Portable archives** for Windows, Linux and macOS - unpack and run `rdm`
  (`rdm.exe` on Windows).

Both contain the browser extension in the `extension` folder.

On Windows, if SmartScreen says *"Windows protected your PC"*, click
*More info* → *Run anyway* (the program is not code-signed). If RDM cannot
start it shows a message and writes `crash.log` to its data folder
(`%APPDATA%\rdm\data`).

**Portable mode:** put an empty file called `portable` next to the executable
and RDM keeps its settings and download list in a `data` folder beside it.

## Browser extension

RDM and the extension find each other by themselves (a local port between
9614 and 9623 on `127.0.0.1`), so there is nothing to configure. On its first
start RDM shows *Connect your browser* (later: *Tasks → Connect browser*), which
opens the browser's extensions page for you and turns green once the extension
is linked:

- **Chrome / Edge / Brave / Opera**: turn on *Developer mode*, click
  *Load unpacked* and select the `extension` folder that came with RDM.
- **Firefox**: download `rdm-extension-firefox-*.zip` from the release page,
  open `about:debugging#/runtime/this-firefox`, click *Load Temporary Add-on*
  and select that zip file.

Browsers install extensions without these steps only from their own web
stores; RDM's extension is not published there yet.

If RDM is not running, the browser simply keeps downloading as usual.

## Usage

| Action | How |
| --- | --- |
| Add a download | *Add URL* (Ctrl+N), the URL is taken from the clipboard |
| Download from YouTube etc. | *Download this video* button on the page, or paste the page address into *Add URL*; then pick the quality |
| Keep RDM in the background | close the window - it stays in the system tray (*Options → General* turns this off) |
| Open a torrent | *Tasks → Open torrent file* (Ctrl+O), or paste a magnet link into *Add URL* |
| Download from the command line | `rdm https://example.com/file.zip`, `rdm "magnet:?..."` or `rdm file.torrent` (passed to the running RDM) |
| Pause / resume | toolbar, right-click menu, or the progress window |
| Open a finished file | double-click it |
| Show connections | double-click an unfinished download |
| Delete | Delete key, optionally removing the files from disk |

Downloads are saved to `Downloads/<Category>` by default; this can be changed
in *Options*.

## Building from source

Requires a recent stable Rust (1.85+).

```bash
cargo build --release
```

The binary is `target/release/rdm`. This optimized build is slow and uses
every CPU core for several minutes (whole-program LTO, plus C code from the
TLS library); that is normal and only happens while compiling. For a much
quicker build use:

```bash
cargo build --profile fast-release
```

and run `target/fast-release/rdm`. On Linux nothing besides the usual X11 or
Wayland libraries is needed at run time.

```bash
cargo test
```

## Project layout

```
crates/rdm-core     download engine, no GUI code
  src/engine.rs     queue, scheduling, persistence, public API
  src/http.rs       multi-connection segmented HTTP downloader
  src/tuner.rs      picks the number of connections for video streams
  src/hls.rs        HLS (.m3u8) downloader with AES-128 support
  src/torrent.rs    BitTorrent downloads (librqbit)
  src/ytdlp.rs      video pages (YouTube, ...) through yt-dlp
  src/streams.rs    downloads the streams yt-dlp finds with RDM's own engine
  src/tools.rs      finds / installs the helper programs yt-dlp and ffmpeg
  src/update.rs     checks GitHub for a newer RDM and fetches its installer
  src/probe.rs      asks the server for name, size and resume support
  src/limiter.rs    global speed limiter
crates/rdm-gui      the desktop app (egui), binary name `rdm`
  src/app.rs        main window: menu, toolbar, categories, status bar
  src/table.rs      download list
  src/dialogs/      add URL, file info, progress, options, ...
  src/tray.rs       system tray icon and menu
  src/background.rs optional background picture
  src/server.rs     local endpoint for the browser extension
extension/          browser extension (Manifest V3, Chrome + Firefox)
  background.js     entry point; the modules live in src/
  content.js        "Download this video" button, magnet links
  popup/            toolbar popup
installer/rdm.iss   Windows installer (Inno Setup)
```

## Tiếng Việt

RDM là trình quản lý tải xuống miễn phí, mã nguồn mở, viết bằng Rust, giao
diện và cách dùng giống IDM: tải đa luồng (tệp trực tiếp tới 256 kết nối,
video tự chọn số kết nối phù hợp), tạm dừng /
tiếp tục, phân loại tệp, hàng đợi, giới hạn tốc độ, tải torrent (magnet, tệp
`.torrent`, chọn từng tệp), tải video YouTube và nhiều trang khác (chọn chất
lượng, qua yt-dlp), chạy ngầm dưới khay hệ thống và tiện ích trình duyệt tự
nhận diện video / âm thanh (kể cả luồng HLS `.m3u8`) để tải bằng một nút bấm.
Trên Windows hãy tải bộ cài `rdm-<phiên bản>-setup.exe` ở trang *Releases*;
cài tiện ích từ thư mục `extension` như hướng dẫn ở trên.

## License

[MIT](LICENSE). The projects RDM builds on are listed in
[CREDITS.md](CREDITS.md) (also under *Help → Credits* in the app).
