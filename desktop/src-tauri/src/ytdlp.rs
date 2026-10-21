//! Managed `yt-dlp` binary: acquisition, playlist metadata and audio download.
//!
//! Same shape as the ffmpeg handling in `track_cache::transcode`: prefer an
//! already-installed binary, then a system one on `PATH`, then download the
//! standalone release into a writable app dir. The YouTube playlist import uses
//! `fetch_playlist` (fast, `--flat-playlist`) and the track cache uses
//! `download_audio` to materialise a playable m4a.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

/// Cap on imported playlist size — mirrors the Yandex Music importer's limit.
const MAX_PLAYLIST_ENTRIES: usize = 500;
/// Slots reserved for the Releases tab when a channel has many uploads.
const MIN_RELEASE_ENTRIES: usize = 200;
/// Release albums read per channel import (the tab lists newest first).
const MAX_RELEASE_ALBUMS: usize = 60;
/// Release albums fetched in parallel.
const RELEASE_FETCH_CONCURRENCY: usize = 4;
/// Best-effort album expansion: keep whatever finished within this budget.
const RELEASE_FETCH_BUDGET_SECS: u64 = 90;
const FETCH_TIMEOUT_SECS: u64 = 180;
const DOWNLOAD_TIMEOUT_SECS: u64 = 900;

fn bin_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

fn download_url() -> &'static str {
    if cfg!(windows) {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
    } else if cfg!(target_os = "macos") {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos"
    } else {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux"
    }
}

/// Playlist entry as handed to the frontend.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct YtEntry {
    pub id: String,
    pub title: String,
    pub uploader: Option<String>,
    pub duration_secs: Option<f64>,
    pub thumbnail: Option<String>,
}

/// Playlist (or single video) metadata as handed to the frontend.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct YtPlaylist {
    pub id: Option<String>,
    pub title: String,
    pub uploader: Option<String>,
    pub entries: Vec<YtEntry>,
}

fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW — don't flash a console on Windows.
        cmd.creation_flags(0x0800_0000);
    }
}

/// Whether `program --version` runs successfully — detects a system install and
/// exec-tests a fresh download before trusting it.
async fn runs(program: &Path) -> bool {
    let mut cmd = Command::new(program);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_no_window(&mut cmd);
    matches!(cmd.status().await, Ok(status) if status.success())
}

/// Resolve a usable yt-dlp, in order: an already-downloaded binary in
/// `install_dir`, a system `yt-dlp` on PATH, then a fresh download. `None` when
/// none can be obtained (the YouTube import then reports an error).
pub async fn acquire(install_dir: &Path) -> Option<PathBuf> {
    let bundled = install_dir.join(bin_name());
    if bundled.is_file() && runs(&bundled).await {
        return Some(bundled);
    }
    let system = PathBuf::from("yt-dlp");
    if runs(&system).await {
        return Some(system);
    }
    download(install_dir).await
}

/// Force-refresh the managed binary from the latest GitHub release. Returns the
/// binary path on success.
pub async fn update(install_dir: &Path) -> Option<PathBuf> {
    let bin = install_dir.join(bin_name());
    tokio::fs::remove_file(&bin).await.ok();
    download(install_dir).await
}

async fn download(install_dir: &Path) -> Option<PathBuf> {
    if tokio::fs::create_dir_all(install_dir).await.is_err() {
        return None;
    }
    let client = wreq::Client::builder()
        .redirect(wreq::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(300))
        .build()
        .ok()?;
    let resp = client.get(download_url()).send().await.ok()?;
    if !resp.status().is_success() {
        eprintln!("[yt-dlp] download failed: HTTP {}", resp.status());
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let tmp = install_dir.join(format!("{}.part", bin_name()));
    tokio::fs::write(&tmp, &bytes).await.ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).ok();
    }
    let bin = install_dir.join(bin_name());
    if tokio::fs::rename(&tmp, &bin).await.is_err() {
        tokio::fs::remove_file(&tmp).await.ok();
        return None;
    }
    if runs(&bin).await {
        println!("[yt-dlp] ready: {}", bin.display());
        Some(bin)
    } else {
        eprintln!("[yt-dlp] downloaded binary does not run — discarding");
        tokio::fs::remove_file(&bin).await.ok();
        None
    }
}

/// Whether a URL targets YouTube (the only host the preflight applies to).
fn is_youtube_target(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("youtube.com") || lower.contains("youtu.be") || lower.starts_with("ytsearch")
}

/// Route for yt-dlp traffic: direct, or through the local bypass proxy when
/// the system DNS is hijacked (fake IPs) but direct routing still works.
#[derive(Clone, Copy)]
enum YtRoute {
    Direct,
    Proxy(SocketAddr),
}

fn apply_route(cmd: &mut Command, route: &YtRoute) {
    if let YtRoute::Proxy(addr) = route {
        // `socks5h` = the proxy resolves hostnames: yt-dlp must never touch
        // the poisoned local resolver.
        cmd.arg("--proxy").arg(format!("socks5h://{addr}"));
    }
}

/// Quick reachability probe before spawning yt-dlp. Catches the common failure
/// mode where a VPN/proxy client leaves a fake-IP DNS entry behind (198.18/15)
/// while its tunnel is down — yt-dlp would otherwise spend 1–2 minutes retrying
/// every player client before failing. A hijack no longer fails: with split
/// tunneling the route itself is fine, so yt-dlp is sent through the loopback
/// bypass proxy (DoH resolution + direct connections) instead.
async fn preflight_youtube() -> Result<YtRoute, String> {
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(("www.youtube.com", 443))
        .await
        .map_err(|e| format!("DNS lookup for www.youtube.com failed: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("DNS lookup for www.youtube.com returned no addresses".into());
    }

    if addrs
        .iter()
        .any(|addr| crate::network::socks::is_fake_ip(&addr.ip()))
    {
        return hijacked_route().await;
    }

    let target = addrs
        .iter()
        .find(|addr| addr.is_ipv4())
        .copied()
        .unwrap_or(addrs[0]);
    match tokio::time::timeout(Duration::from_secs(6), tokio::net::TcpStream::connect(target)).await
    {
        Ok(Ok(_)) => Ok(YtRoute::Direct),
        Ok(Err(e)) => Err(format!(
            "cannot reach www.youtube.com:443 ({e}) — check your VPN / proxy / DNS"
        )),
        Err(_) => {
            Err("cannot reach www.youtube.com:443 (timed out) — check your VPN / proxy / DNS".into())
        }
    }
}

/// System DNS answers with VPN fake IPs, but split tunneling still routes us
/// directly: resolve the real addresses out-of-band (DoH), verify one is
/// reachable, and send yt-dlp through the loopback bypass proxy.
async fn hijacked_route() -> Result<YtRoute, String> {
    let real = crate::network::socks::resolve_clean("www.youtube.com")
        .await
        .map_err(|e| {
            format!(
                "YouTube DNS is hijacked and fallback resolution failed ({e}) — \
                 check your VPN / proxy / DNS"
            )
        })?;
    let target = real
        .iter()
        .find(|ip| ip.is_ipv4())
        .copied()
        .unwrap_or(real[0]);
    match tokio::time::timeout(
        Duration::from_secs(6),
        tokio::net::TcpStream::connect((target, 443)),
    )
    .await
    {
        Ok(Ok(_)) => {}
        _ => {
            return Err(format!(
                "{target}:443 is unreachable — check your connection"
            ));
        }
    }
    let proxy = crate::network::socks::ensure_local_proxy().await?;
    eprintln!("[yt-dlp] DNS hijack detected, routing through bypass proxy {proxy}");
    Ok(YtRoute::Proxy(proxy))
}

/// A channel link resolved to its base URL plus the tabs the import reads.
struct YtChannel {
    /// `https://www.youtube.com/@handle` or `…/channel/UC…` — no tab suffix.
    base: String,
    import_uploads: bool,
    import_releases: bool,
}

/// Recognise channel links. Bare channel URLs (and the default `/featured`
/// tab and the `/videos` tab) import uploads plus releases; a `/releases` link
/// imports releases only. Any other explicit tab stays a plain fetch.
fn youtube_channel(url: &str) -> Option<YtChannel> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/')?;
    let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(host.as_str());
    if !matches!(
        host,
        "youtube.com" | "m.youtube.com" | "music.youtube.com"
    ) {
        return None;
    }
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_matches('/');
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let base_len = match segments.as_slice() {
        [first, ..] if first.starts_with('@') => 1,
        [kind, ..] if matches!(*kind, "channel" | "c" | "user") => 2,
        _ => return None,
    };
    if segments.len() < base_len {
        return None;
    }
    let (import_uploads, import_releases) = match segments.get(base_len).copied().unwrap_or("") {
        "" | "featured" | "videos" => (true, true),
        "releases" => (false, true),
        _ => return None,
    };
    Some(YtChannel {
        base: format!("https://www.youtube.com/{}", segments[..base_len].join("/")),
        import_uploads,
        import_releases,
    })
}

/// Fetch playlist (or single-video) metadata without downloading media.
///
/// Channel links are expanded: the uploads tab plus the Releases tab (each
/// release is an album playlist of its own, fetched in parallel).
pub async fn fetch_playlist(bin: &Path, url: &str) -> Result<YtPlaylist, String> {
    let route = if is_youtube_target(url) {
        preflight_youtube().await?
    } else {
        YtRoute::Direct
    };
    if let Some(channel) = youtube_channel(url) {
        return fetch_channel(bin, &channel, &route).await;
    }
    let value = run_flat_json(bin, url, &route, MAX_PLAYLIST_ENTRIES).await?;
    playlist_from_value(&value)
        .filter(|playlist| !playlist.entries.is_empty())
        .ok_or_else(|| "the playlist has no playable entries".into())
}

/// Channel import: newest uploads, then the Releases tab, then older uploads
/// if room is left. Part of the entry budget is reserved for releases so a
/// channel with hundreds of videos can't starve its discography.
async fn fetch_channel(
    bin: &Path,
    channel: &YtChannel,
    route: &YtRoute,
) -> Result<YtPlaylist, String> {
    let uploads_url = format!("{}/videos", channel.base);
    let releases_url = format!("{}/releases", channel.base);
    let (uploads_res, releases_res) = tokio::join!(
        fetch_tab(
            bin,
            &uploads_url,
            route,
            channel.import_uploads,
            MAX_PLAYLIST_ENTRIES
        ),
        fetch_tab(
            bin,
            &releases_url,
            route,
            channel.import_releases,
            MAX_RELEASE_ALBUMS
        ),
    );
    let uploads = uploads_res.as_ref().ok().and_then(|value| value.as_ref());
    let releases = releases_res.as_ref().ok().and_then(|value| value.as_ref());
    if uploads.is_none() && releases.is_none() {
        return Err(uploads_res
            .err()
            .or_else(|| releases_res.err())
            .unwrap_or_else(|| "the channel has no playable entries".into()));
    }

    let meta = uploads.or(releases);
    let title = meta
        .and_then(|value| value.get("channel").or_else(|| value.get("uploader")))
        .and_then(|value| value.as_str())
        .unwrap_or("YouTube")
        .to_string();
    let id = meta
        .and_then(|value| value.get("channel_id").or_else(|| value.get("id")))
        .and_then(|value| value.as_str())
        .map(str::to_string);

    let uploads_entries = uploads.map(playlist_entries).unwrap_or_default();
    let albums = releases.map(release_album_urls).unwrap_or_default();
    let budget = MAX_PLAYLIST_ENTRIES
        .saturating_sub(channel_upload_slots(uploads_entries.len(), !albums.is_empty()));
    let release_tracks = if albums.is_empty() {
        Vec::new()
    } else {
        expand_releases(bin, route, &albums, budget).await
    };
    let entries = merge_channel_entries(uploads_entries, release_tracks);

    if entries.is_empty() {
        return Err("the channel has no playable entries".into());
    }
    Ok(YtPlaylist {
        id,
        title: title.clone(),
        uploader: Some(title),
        entries,
    })
}

/// How many uploads stay in front of the release tracks. When releases are
/// present part of the budget is reserved for them, so a channel with hundreds
/// of videos can't starve its discography.
fn channel_upload_slots(uploads: usize, has_releases: bool) -> usize {
    let reserved = if has_releases {
        MIN_RELEASE_ENTRIES
    } else {
        0
    };
    uploads.min(MAX_PLAYLIST_ENTRIES.saturating_sub(reserved))
}

/// Newest uploads first, then release tracks, then older uploads if slots are
/// left. Video ids are deduplicated across all three groups.
fn merge_channel_entries(mut uploads: Vec<YtEntry>, releases: Vec<YtEntry>) -> Vec<YtEntry> {
    let keep = channel_upload_slots(uploads.len(), !releases.is_empty());
    let mut entries = Vec::with_capacity(MAX_PLAYLIST_ENTRIES);
    let mut seen = HashSet::new();
    for entry in uploads.drain(..keep) {
        push_unique(&mut entries, &mut seen, entry);
    }
    for entry in releases {
        push_unique(&mut entries, &mut seen, entry);
    }
    for entry in uploads {
        push_unique(&mut entries, &mut seen, entry);
    }
    entries
}

/// Fetch one channel tab, or `None` when the tab is not part of the import.
async fn fetch_tab(
    bin: &Path,
    url: &str,
    route: &YtRoute,
    enabled: bool,
    limit: usize,
) -> Result<Option<serde_json::Value>, String> {
    if !enabled {
        return Ok(None);
    }
    run_flat_json(bin, url, route, limit).await.map(Some)
}

/// Run yt-dlp in flat-playlist mode and return the raw JSON document.
async fn run_flat_json(
    bin: &Path,
    url: &str,
    route: &YtRoute,
    limit: usize,
) -> Result<serde_json::Value, String> {
    let mut cmd = Command::new(bin);
    cmd.args([
        "--ignore-config",
        "--no-warnings",
        "--flat-playlist",
        "--dump-single-json",
        "--skip-download",
        "--socket-timeout",
        "15",
        "--retries",
        "1",
        // Web clients can hit YouTube's bot check ("Sign in to confirm you're
        // not a bot"); the list makes yt-dlp fall through to the android /
        // tv_embedded clients, which still serve clean streams.
        "--extractor-args",
        "youtube:player_client=default,android,tv_embedded",
        "--playlist-end",
    ])
    .arg(limit.max(1).to_string())
    .arg(url)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    apply_route(&mut cmd, route);
    apply_no_window(&mut cmd);

    let output = tokio::time::timeout(Duration::from_secs(FETCH_TIMEOUT_SECS), cmd.output())
        .await
        .map_err(|_| "yt-dlp timed out while reading the playlist".to_string())?
        .map_err(|e| format!("yt-dlp failed to start: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "yt-dlp failed ({}): {}{}",
            output.status,
            stderr_tail(&stderr),
            connection_hint(&stderr)
        ));
    }

    serde_json::from_slice(&output.stdout).map_err(|e| format!("yt-dlp JSON: {e}"))
}

/// Map a yt-dlp playlist JSON document (or a single video) to `YtPlaylist`.
fn playlist_from_value(value: &serde_json::Value) -> Option<YtPlaylist> {
    if value
        .get("entries")
        .filter(|entries| !entries.is_null())
        .is_some()
    {
        Some(YtPlaylist {
            id: value.get("id").and_then(|id| id.as_str()).map(str::to_string),
            title: value
                .get("title")
                .and_then(|title| title.as_str())
                .unwrap_or("YouTube")
                .to_string(),
            uploader: value
                .get("uploader")
                .or_else(|| value.get("channel"))
                .and_then(|uploader| uploader.as_str())
                .map(str::to_string),
            entries: playlist_entries(value),
        })
    } else {
        let entry = parse_entry(value)?;
        Some(YtPlaylist {
            id: Some(entry.id.clone()),
            title: entry.title.clone(),
            uploader: entry.uploader.clone(),
            entries: vec![entry],
        })
    }
}

fn playlist_entries(value: &serde_json::Value) -> Vec<YtEntry> {
    value
        .get("entries")
        .and_then(|entries| entries.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter_map(parse_entry)
                .take(MAX_PLAYLIST_ENTRIES)
                .collect()
        })
        .unwrap_or_default()
}

/// The Releases tab lists albums as nested playlists; each is fetched on its
/// own to get the tracks.
fn release_album_urls(value: &serde_json::Value) -> Vec<String> {
    let mut seen = HashSet::new();
    value
        .get("entries")
        .and_then(|entries| entries.as_array())
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    entry
                        .get("url")
                        .and_then(|url| url.as_str())
                        .filter(|url| url.contains("list="))
                        .map(str::to_string)
                        .or_else(|| {
                            entry
                                .get("id")
                                .and_then(|id| id.as_str())
                                .map(|id| format!("https://www.youtube.com/playlist?list={id}"))
                        })
                })
                .filter(|url| seen.insert(url.clone()))
                .take(MAX_RELEASE_ALBUMS)
                .collect()
        })
        .unwrap_or_default()
}

/// Expand release albums into tracks, a few albums at a time. Best effort:
/// whatever finishes within the time budget is kept, so one slow album cannot
/// block the whole channel import.
async fn expand_releases(
    bin: &Path,
    route: &YtRoute,
    albums: &[String],
    budget: usize,
) -> Vec<YtEntry> {
    if budget == 0 || albums.is_empty() {
        return Vec::new();
    }
    let mut pending = stream::iter(albums.iter().cloned().enumerate())
        .map(|(index, url)| {
            let bin = bin.to_path_buf();
            let route = *route;
            async move {
                let entries = run_flat_json(&bin, &url, &route, MAX_PLAYLIST_ENTRIES)
                    .await
                    .map(|value| playlist_entries(&value))
                    .unwrap_or_default();
                (index, entries)
            }
        })
        .buffer_unordered(RELEASE_FETCH_CONCURRENCY);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(RELEASE_FETCH_BUDGET_SECS);
    let mut per_album: Vec<Vec<YtEntry>> = vec![Vec::new(); albums.len()];
    while let Ok(Some((index, entries))) = tokio::time::timeout_at(deadline, pending.next()).await {
        per_album[index] = entries;
    }

    let mut seen = HashSet::new();
    let mut tracks = Vec::new();
    for album in per_album {
        for entry in album {
            if !seen.insert(entry.id.clone()) {
                continue;
            }
            tracks.push(entry);
            if tracks.len() >= budget {
                return tracks;
            }
        }
    }
    tracks
}

fn push_unique(entries: &mut Vec<YtEntry>, seen: &mut HashSet<String>, entry: YtEntry) {
    if entries.len() < MAX_PLAYLIST_ENTRIES && seen.insert(entry.id.clone()) {
        entries.push(entry);
    }
}

/// Search YouTube through yt-dlp (`ytsearchN:`) and return the raw candidates.
pub async fn search_tracks(bin: &Path, query: &str, limit: usize) -> Result<Vec<YtEntry>, String> {
    let target = format!("ytsearch{limit}:{query}");
    let playlist = fetch_playlist(bin, &target).await?;
    Ok(playlist.entries)
}

fn parse_entry(value: &serde_json::Value) -> Option<YtEntry> {
    let id = value.get("id").and_then(|i| i.as_str())?.to_string();
    let title = value
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or(&id)
        .to_string();
    let uploader = value
        .get("uploader")
        .or_else(|| value.get("channel"))
        .and_then(|u| u.as_str())
        .map(str::to_string);
    let duration_secs = value.get("duration").and_then(|d| d.as_f64());
    let thumbnail = value
        .get("thumbnails")
        .and_then(|t| t.as_array())
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(|u| u.as_str())
        .map(str::to_string)
        .or_else(|| Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")));
    Some(YtEntry {
        id,
        title,
        uploader,
        duration_secs,
        thumbnail,
    })
}

/// Download a single video's audio into `dest` (an extension-less cache path).
/// Prefers YouTube's m4a/AAC stream so no re-encode happens; anything else is
/// converted to m4a by ffmpeg via yt-dlp's extract-audio postprocessor.
/// `on_progress` receives 0.0..1.0 while the download runs.
pub async fn download_audio<F: Fn(f64)>(
    bin: &Path,
    ffmpeg: Option<&Path>,
    url: &str,
    dest: &Path,
    on_progress: F,
) -> Result<(), String> {
    let route = if is_youtube_target(url) {
        preflight_youtube().await?
    } else {
        YtRoute::Direct
    };
    let dir = dest.parent().ok_or("download destination has no parent")?;
    let stem = dest
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("download destination has no file name")?;
    cleanup_partials(dir, stem).await;

    let template = dir.join(format!("{stem}.ytdl.%(ext)s"));
    let mut cmd = Command::new(bin);
    cmd.args([
        "--ignore-config",
        "--no-warnings",
        "--newline",
        "--no-playlist",
        "--force-overwrites",
        "--socket-timeout",
        "15",
        "--retries",
        "1",
        "-f",
        "bestaudio[ext=m4a]/bestaudio/best",
        "-x",
        "--audio-format",
        "m4a",
        "--audio-quality",
        "0",
        "--extractor-args",
        "youtube:player_client=default,android,tv_embedded",
        "-o",
    ])
    .arg(&template);
    if let Some(ffmpeg) = ffmpeg {
        cmd.arg("--ffmpeg-location").arg(ffmpeg);
    }
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_route(&mut cmd, &route);
    apply_no_window(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("yt-dlp failed to start: {e}"))?;

    // Drain stderr in the background so a full pipe can never deadlock the child.
    let stderr_task = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf).await;
            buf
        })
    });

    let mut lines = BufReader::new(child.stdout.take().ok_or("yt-dlp has no stdout")?).lines();
    let deadline = tokio::time::sleep(Duration::from_secs(DOWNLOAD_TIMEOUT_SECS));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                cleanup_partials(dir, stem).await;
                return Err("yt-dlp download timed out".into());
            }
            line = lines.next_line() => match line {
                Ok(Some(line)) => {
                    if let Some(progress) = parse_progress(&line) {
                        on_progress(progress);
                    }
                }
                _ => break,
            },
        }
    }

    let status = child.wait().await.map_err(|e| format!("yt-dlp wait: {e}"))?;
    let stderr = match stderr_task {
        Some(task) => task.await.unwrap_or_default(),
        None => String::new(),
    };

    if !status.success() {
        cleanup_partials(dir, stem).await;
        return Err(format!(
            "yt-dlp failed ({}): {}{}",
            status,
            stderr_tail(&stderr),
            connection_hint(&stderr)
        ));
    }

    let produced = find_output(dir, stem)
        .await
        .ok_or("yt-dlp produced no audio file")?;
    tokio::fs::rename(&produced, dest)
        .await
        .map_err(|e| format!("commit download: {e}"))?;
    Ok(())
}

/// Last few non-empty stderr lines, for error messages.
fn stderr_tail(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Friendly hint appended when the failure looks like a blocked/dead route
/// (VPN fake-IP leftovers, proxy down, DNS hijack) rather than a bad URL.
fn connection_hint(stderr: &str) -> &'static str {
    let lower = stderr.to_lowercase();
    if lower.contains("timed out")
        || lower.contains("unable to download webpage")
        || lower.contains("unable to download api page")
        || lower.contains("connection refused")
    {
        " (YouTube is unreachable — check your VPN / proxy / DNS)"
    } else {
        ""
    }
}

/// Parse yt-dlp's `[download]  12.3% of ...` progress lines.
fn parse_progress(line: &str) -> Option<f64> {
    let rest = line.strip_prefix("[download]")?.trim_start();
    let pct: f64 = rest.split('%').next()?.trim().parse().ok()?;
    Some((pct / 100.0).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::{
        is_youtube_target, merge_channel_entries, parse_progress, youtube_channel, YtEntry,
    };

    fn stub_entry(id: &str) -> YtEntry {
        YtEntry {
            id: id.to_string(),
            title: id.to_string(),
            uploader: None,
            duration_secs: Some(1.0),
            thumbnail: None,
        }
    }

    #[test]
    fn parses_download_progress_lines() {
        let p = parse_progress("[download]  12.3% of    3.29MiB at 1.2MiB/s ETA 00:02")
            .expect("progress");
        assert!((p - 0.123).abs() < 1e-9, "got {p}");
        assert_eq!(parse_progress("[download] 100.0% of 3.29MiB"), Some(1.0));
        assert_eq!(parse_progress("[youtube] dQw4w9WgXcQ: Downloading webpage"), None);
        assert_eq!(parse_progress("[download] Destination: C:\\x.m4a"), None);
    }

    #[test]
    fn detects_youtube_targets() {
        assert!(is_youtube_target("https://www.youtube.com/watch?v=x"));
        assert!(is_youtube_target("https://youtu.be/x"));
        assert!(is_youtube_target("https://music.youtube.com/playlist?list=x"));
        assert!(!is_youtube_target("https://soundcloud.com/x"));
    }

    #[test]
    fn recognises_channel_links() {
        let channel = |url: &str| {
            youtube_channel(url).map(|c| (c.base, c.import_uploads, c.import_releases))
        };
        assert_eq!(
            channel("https://www.youtube.com/@artist"),
            Some(("https://www.youtube.com/@artist".to_string(), true, true))
        );
        assert_eq!(
            channel("https://youtube.com/@artist/videos?si=abc"),
            Some(("https://www.youtube.com/@artist".to_string(), true, true))
        );
        assert_eq!(
            channel("https://m.youtube.com/channel/UC123/releases"),
            Some((
                "https://www.youtube.com/channel/UC123".to_string(),
                false,
                true
            ))
        );
        assert_eq!(
            channel("https://www.youtube.com/user/someone/featured/"),
            Some((
                "https://www.youtube.com/user/someone".to_string(),
                true,
                true
            ))
        );
        assert_eq!(channel("https://www.youtube.com/@artist/shorts"), None);
        assert_eq!(channel("https://www.youtube.com/watch?v=x"), None);
        assert_eq!(channel("https://www.youtube.com/playlist?list=x"), None);
        assert_eq!(channel("https://soundcloud.com/artist"), None);
        assert_eq!(channel("ytsearch5:test"), None);
    }

    #[test]
    fn reserves_release_slots_when_uploads_fill_the_cap() {
        let uploads = (0..450).map(|i| stub_entry(&format!("u{i}"))).collect();
        let releases = (0..200).map(|i| stub_entry(&format!("r{i}"))).collect();
        let merged = merge_channel_entries(uploads, releases);
        assert_eq!(merged.len(), 500);
        assert_eq!(merged[0].id, "u0");
        assert_eq!(merged[299].id, "u299");
        assert_eq!(merged[300].id, "r0");
        assert_eq!(merged[499].id, "r199");
    }

    #[test]
    fn fills_leftover_slots_with_older_uploads() {
        let uploads = (0..450).map(|i| stub_entry(&format!("u{i}"))).collect();
        let releases = (0..120).map(|i| stub_entry(&format!("r{i}"))).collect();
        let merged = merge_channel_entries(uploads, releases);
        assert_eq!(merged.len(), 500);
        assert_eq!(merged[300].id, "r0");
        assert_eq!(merged[419].id, "r119");
        assert_eq!(merged[420].id, "u300");
        assert_eq!(merged[499].id, "u379");
    }

    #[test]
    fn keeps_uploads_only_and_dedupes() {
        let uploads = (0..600).map(|i| stub_entry(&format!("u{i}"))).collect();
        let merged = merge_channel_entries(uploads, Vec::new());
        assert_eq!(merged.len(), 500);
        assert_eq!(merged[499].id, "u499");

        let merged = merge_channel_entries(vec![stub_entry("a")], vec![stub_entry("a")]);
        let ids: Vec<&str> = merged.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["a"]);
    }

    /// Live E2E: on a machine with hijacked DNS this exercises preflight →
    /// DoH → bypass proxy → yt-dlp end to end. Needs YTDLP_BIN=<yt-dlp path>.
    /// Run with `cargo test --lib ytdlp::tests::live_bypass_e2e -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "live network"]
    async fn live_bypass_e2e() {
        let bin = std::path::PathBuf::from(std::env::var("YTDLP_BIN").expect("set YTDLP_BIN"));
        let pl = super::fetch_playlist(&bin, "https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .await
            .expect("fetch through bypass");
        assert_eq!(pl.entries.len(), 1);
        println!("fetched: {} [{}]", pl.entries[0].title, pl.entries[0].id);
    }

    /// Live channel import: uploads + Releases tab expansion. Needs
    /// YTDLP_BIN=<yt-dlp path>.
    /// Run with `cargo test --lib ytdlp::tests::live_channel_e2e -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "live network"]
    async fn live_channel_e2e() {
        let bin = std::path::PathBuf::from(std::env::var("YTDLP_BIN").expect("set YTDLP_BIN"));
        let pl = super::fetch_playlist(&bin, "https://www.youtube.com/@ArianaGrande/releases")
            .await
            .expect("fetch channel releases");
        println!(
            "channel: {} ({}) — {} entries",
            pl.title,
            pl.id.as_deref().unwrap_or("no id"),
            pl.entries.len()
        );
        assert_eq!(pl.title, "Ariana Grande");
        assert!(pl.entries.len() > 20, "got {} entries", pl.entries.len());
    }
}

/// Remove stale `*.ytdl.*` leftovers for `stem` (previous crashed attempts).
async fn cleanup_partials(dir: &Path, stem: &str) {
    let prefix = format!("{stem}.ytdl.");
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) {
            tokio::fs::remove_file(entry.path()).await.ok();
        }
    }
}

/// Find the file yt-dlp produced for `stem` (prefers the final `.m4a`).
async fn find_output(dir: &Path, stem: &str) -> Option<PathBuf> {
    let prefix = format!("{stem}.ytdl.");
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    let mut fallback: Option<PathBuf> = None;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name = name.to_string_lossy().to_string();
        if !name.starts_with(&prefix) || name.ends_with(".part") {
            continue;
        }
        let path = entry.path();
        if name.ends_with(".m4a") {
            return Some(path);
        }
        fallback = Some(path);
    }
    fallback
}
