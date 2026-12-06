//! What is playing, for the control center's media card.
//!
//! Windows' media session manager (the same source its own media flyout
//! reads) is async WinRT, so it lives on a thread of its own: the thread
//! reads the current session about once a second while the control
//! center is open, runs transport commands, and hands snapshots back
//! over a channel. The UI thread only ever reads the latest snapshot.

use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};

#[derive(Clone, Default, PartialEq, Debug)]
pub(crate) struct MediaInfo {
    pub title: String,
    pub artist: String,
    /// A readable name for the app playing it.
    pub app: String,
    /// The app's user model id, used to bring it forward.
    pub aumid: String,
    pub playing: bool,
    pub can_prev: bool,
    pub can_next: bool,
    /// Album art as premultiplied BGRA, width, height.
    pub art: Option<(Vec<u8>, u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum MediaCommand {
    Prev,
    PlayPause,
    Next,
}

enum Message {
    Active(bool),
    Command(MediaCommand),
}

struct Worker {
    tx: Sender<Message>,
    rx: Receiver<Option<MediaInfo>>,
}

thread_local! {
    /// Started on first use, so tests that only set snapshots never spawn it.
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
    static SNAPSHOT: RefCell<Option<MediaInfo>> = const { RefCell::new(None) };
}

/// How often the session is re-read while the control center is open.
const POLL: Duration = Duration::from_secs(1);

fn with_worker(f: impl FnOnce(&Worker)) {
    WORKER.with(|w| {
        let mut w = w.borrow_mut();
        let worker = w.get_or_insert_with(spawn);
        f(worker);
    });
}

fn spawn() -> Worker {
    let (tx, requests) = mpsc::channel::<Message>();
    let (results, rx) = mpsc::channel();
    std::thread::spawn(move || {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        // SAFETY: initialise only this worker thread, balanced below.
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let mut manager: Option<GlobalSystemMediaTransportControlsSessionManager> = None;
        let mut active = false;
        let mut last: Option<MediaInfo> = None;
        // Album art is decoded once per track, not once per poll.
        let mut art_key = String::new();
        let mut art_cache: Option<(Vec<u8>, u32, u32)> = None;
        loop {
            let message = if active {
                match requests.recv_timeout(POLL) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match requests.recv() {
                    Ok(m) => Some(m),
                    Err(_) => break,
                }
            };
            if manager.is_none() {
                manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                    .and_then(|op| op.get())
                    .map_err(|e| tracing::debug!(error = %e, "no media session manager"))
                    .ok();
            }
            let session = manager.as_ref().and_then(|m| m.GetCurrentSession().ok());
            match message {
                Some(Message::Active(on)) => active = on,
                Some(Message::Command(command)) => {
                    if let Some(s) = &session {
                        run(s, command);
                    }
                }
                None => {}
            }
            if !active {
                continue;
            }
            let mut info = session.as_ref().and_then(read);
            if let (Some(info), Some(s)) = (info.as_mut(), session.as_ref()) {
                let key = format!("{}\u{1}{}\u{1}{}", info.title, info.artist, info.aumid);
                if key != art_key {
                    art_cache = album_art(s);
                    art_key = key;
                }
                info.art = art_cache.clone();
            }
            if info != last {
                last = info.clone();
                if results.send(info).is_err() {
                    break;
                }
            }
        }
        if initialized {
            // SAFETY: balances this thread's successful CoInitializeEx.
            unsafe { CoUninitialize() };
        }
    });
    Worker { tx, rx }
}

fn run(session: &GlobalSystemMediaTransportControlsSession, command: MediaCommand) {
    let op = match command {
        MediaCommand::Prev => session.TrySkipPreviousAsync(),
        MediaCommand::PlayPause => session.TryTogglePlayPauseAsync(),
        MediaCommand::Next => session.TrySkipNextAsync(),
    };
    if let Err(error) = op.and_then(|op| op.get()) {
        tracing::debug!(%error, ?command, "media command failed");
    }
}

/// Everything the card shows, or `None` if the session vanished mid-read.
fn read(session: &GlobalSystemMediaTransportControlsSession) -> Option<MediaInfo> {
    let props = session.TryGetMediaPropertiesAsync().and_then(|op| op.get()).ok()?;
    let playback = session.GetPlaybackInfo().ok()?;
    let controls = playback.Controls().ok();
    let aumid = session.SourceAppUserModelId().map(|s| s.to_string()).unwrap_or_default();
    Some(MediaInfo {
        title: props.Title().map(|s| s.to_string()).unwrap_or_default(),
        artist: props.Artist().map(|s| s.to_string()).unwrap_or_default(),
        app: display_name(&aumid).unwrap_or_else(|| app_name(&aumid)),
        playing: playback.PlaybackStatus().ok() == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing),
        can_prev: controls.as_ref().and_then(|c| c.IsPreviousEnabled().ok()).unwrap_or(false),
        can_next: controls.as_ref().and_then(|c| c.IsNextEnabled().ok()).unwrap_or(false),
        aumid,
        art: None,
    })
}

/// Edge length the art is decoded at: twice the card's 44 px, so it stays
/// sharp at 200% scaling.
const ART_SIZE: u32 = 96;

/// The track's cover as premultiplied BGRA, `ART_SIZE` square: scaled so
/// its short side fits, then cropped to the centre, so a 16:9 video
/// thumbnail is not squashed.
fn album_art(session: &GlobalSystemMediaTransportControlsSession) -> Option<(Vec<u8>, u32, u32)> {
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapBounds, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat, BitmapTransform,
        ColorManagementMode, ExifOrientationMode,
    };
    let props = session.TryGetMediaPropertiesAsync().and_then(|op| op.get()).ok()?;
    let stream = props.Thumbnail().ok()?.OpenReadAsync().and_then(|op| op.get()).ok()?;
    let decoder = BitmapDecoder::CreateAsync(&stream).and_then(|op| op.get()).ok()?;
    let (w, h) = (decoder.PixelWidth().ok()?, decoder.PixelHeight().ok()?);
    if w == 0 || h == 0 {
        return None;
    }
    let scale = ART_SIZE as f64 / w.min(h) as f64;
    let (sw, sh) = (((w as f64 * scale).round() as u32).max(ART_SIZE), ((h as f64 * scale).round() as u32).max(ART_SIZE));
    let transform = BitmapTransform::new().ok()?;
    transform.SetScaledWidth(sw).ok()?;
    transform.SetScaledHeight(sh).ok()?;
    transform.SetInterpolationMode(BitmapInterpolationMode::Fant).ok()?;
    transform
        .SetBounds(BitmapBounds { X: (sw - ART_SIZE) / 2, Y: (sh - ART_SIZE) / 2, Width: ART_SIZE, Height: ART_SIZE })
        .ok()?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .and_then(|op| op.get())
        .and_then(|provider| provider.DetachPixelData())
        .map_err(|e| tracing::debug!(error = %e, "album art did not decode"))
        .ok()?;
    let pixels = pixels.to_vec();
    (pixels.len() == (ART_SIZE * ART_SIZE * 4) as usize).then_some((pixels, ART_SIZE, ART_SIZE))
}

/// The name the Start menu shows for the app with this user model id
/// ("Firefox" for Firefox's opaque "308046B0AF4A39CB"), read off the
/// same `shell:AppsFolder` item the dock takes app icons from.
fn display_name(aumid: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{IShellItem, SHCreateItemFromParsingName, SIGDN_NORMALDISPLAY};
    if aumid.is_empty() {
        return None;
    }
    let path = windows::core::HSTRING::from(format!("shell:AppsFolder\\{aumid}"));
    // SAFETY: COM is initialised on this (worker) thread; the returned
    // string is copied out and freed before returning.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&path, None).ok()?;
        let raw = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let name = raw.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(raw.0 as *const _));
        name.filter(|n| !n.is_empty() && n != aumid)
    }
}

/// A fallback app name from a user model id: the part after `!` for a
/// packaged app ("SpotifyAB.SpotifyMusic_x!Spotify" → "Spotify"), the
/// executable without `.exe` for a desktop one ("chrome.exe" → "chrome").
fn app_name(aumid: &str) -> String {
    let name = aumid.rsplit('!').next().unwrap_or(aumid);
    let name = name.rsplit(['\\', '/']).next().unwrap_or(name);
    match name.len().checked_sub(4) {
        Some(cut) if name[cut..].eq_ignore_ascii_case(".exe") => name[..cut].to_string(),
        _ => name.to_string(),
    }
}

/// The latest snapshot, or `None` when nothing is playing.
pub(crate) fn snapshot() -> Option<MediaInfo> {
    SNAPSHOT.with(|s| s.borrow().clone())
}

#[cfg(test)]
pub(crate) fn set_test_snapshot(info: Option<MediaInfo>) {
    SNAPSHOT.with(|s| *s.borrow_mut() = info);
}

/// Takes in whatever the worker has sent; `true` when the snapshot changed.
pub(crate) fn poll() -> bool {
    let latest = WORKER.with(|w| {
        let w = w.borrow();
        let worker = w.as_ref()?;
        let mut latest = None;
        while let Ok(info) = worker.rx.try_recv() {
            latest = Some(info);
        }
        latest
    });
    let Some(info) = latest else { return false };
    SNAPSHOT.with(|s| {
        let mut s = s.borrow_mut();
        let changed = *s != info;
        *s = info;
        changed
    })
}

pub(crate) fn request(command: MediaCommand) {
    with_worker(|w| {
        let _ = w.tx.send(Message::Command(command));
    });
}

/// Starts or stops polling. Only polls while the control center is open.
pub(crate) fn set_active(active: bool) {
    with_worker(|w| {
        let _ = w.tx.send(Message::Active(active));
    });
}

#[cfg(test)]
mod tests {
    use super::app_name;

    #[test]
    #[ignore = "Reads the real Windows media session; changes nothing"]
    fn the_worker_reads_the_real_session_without_failing() {
        super::set_active(true);
        let mut got = None;
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if super::poll() {
                got = super::snapshot();
            }
        }
        eprintln!("current media: {got:?}");
        super::set_active(false);
    }

    #[test]
    fn app_names_read_like_the_app() {
        assert_eq!(app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "Spotify");
        assert_eq!(app_name("chrome.exe"), "chrome");
        assert_eq!(app_name("C:\\Apps\\vlc.EXE"), "vlc");
        assert_eq!(app_name("Chrome"), "Chrome");
        assert_eq!(app_name(""), "");
    }
}
