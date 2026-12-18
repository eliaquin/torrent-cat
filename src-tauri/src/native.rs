//! Serialize VLC operations off the UI thread. Only Cocoa view operations
//! run on the main thread, which must stay available to VLC's video output.
use anyhow::{Context, Result, bail};
use dispatch2::{DispatchQueue, DispatchRetained, run_on_main};
use libloading::Library;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};
pub const VLC_ROOT: &str = "/Applications/VLC.app/Contents/MacOS";

static VLC: Mutex<Vlc> = Mutex::new(Vlc::Uninitialized);
static PLAYER: Mutex<Option<Player>> = Mutex::new(None);
static WINDOW_FIT: Mutex<Option<WindowConstraints>> = Mutex::new(None);

// VLC 3 stop() joins the input thread, whose video output can synchronously
// dispatch to AppKit. Never wait on this queue or lock PLAYER on the main thread.
pub fn enqueue<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::sync::oneshot::Receiver<T> {
    static QUEUE: LazyLock<DispatchRetained<DispatchQueue>> =
        LazyLock::new(|| DispatchQueue::new("com.eliaquin.torrentcat.vlc", None));
    let (tx, rx) = tokio::sync::oneshot::channel();
    QUEUE.exec_async(move || {
        let _ = tx.send(objc2::rc::autoreleasepool(|_| work()));
    });
    rx
}

#[derive(Clone, Copy)]
struct WindowConstraints {
    minimum: NSSize,
    aspect: NSSize,
    increments: NSSize,
}

fn fitted_size(current: NSSize, minimum: NSSize, maximum: NSSize, ratio: f64) -> NSSize {
    let max_width = maximum.width.min(maximum.height * ratio);
    let min_width = minimum.width.max(minimum.height * ratio).min(max_width);
    let width = current.width.max(min_width).min(max_width);
    NSSize::new(width, width / ratio)
}

pub fn fit_window(host: usize, width: f64, height: f64) -> Result<Value> {
    if !width.is_finite() || !height.is_finite() || width < 0.0 || height < 0.0 {
        bail!("Invalid video dimensions");
    }
    unsafe {
        let host = host as *mut AnyObject;
        let window: *mut AnyObject = msg_send![host, window];
        let mut saved = WINDOW_FIT.lock().unwrap();
        if width == 0.0 || height == 0.0 {
            if let Some(previous) = saved.take() {
                // A zero getter means "unconstrained", but setting that value
                // enables an invalid 0:0 constraint. AppKit later computes NaN
                // geometry during title-bar zoom and aborts. Resize increments
                // and aspect ratios are mutually exclusive: restore increments
                // to clear the video ratio, then restore a real ratio if present.
                let _: () = msg_send![window, setContentResizeIncrements: previous.increments];
                if previous.aspect.width > 0.0 && previous.aspect.height > 0.0 {
                    let _: () = msg_send![window, setContentAspectRatio: previous.aspect];
                }
                let _: () = msg_send![window, setContentMinSize: previous.minimum];
            }
            return Ok(json!({}));
        }
        let screen: *mut AnyObject = msg_send![window, screen];
        if screen.is_null() { return Ok(json!({})); }
        let visible: NSRect = msg_send![screen, visibleFrame];
        let bounds: NSRect = msg_send![host, bounds];
        let mut frame: NSRect = msg_send![window, frame];
        let minimum: NSSize = msg_send![window, contentMinSize];
        let aspect: NSSize = msg_send![window, contentAspectRatio];
        let increments: NSSize = msg_send![window, contentResizeIncrements];
        let minimum = saved.get_or_insert(WindowConstraints { minimum, aspect, increments }).minimum;
        let ratio = width / height;
        if !ratio.is_finite() || ratio <= 0.0 { bail!("Invalid video aspect ratio"); }
        let _: () = msg_send![window, setContentAspectRatio: NSSize::new(ratio, 1.0)];
        // Fullscreen is controlled by macOS; fit again after returning windowed.
        let style: usize = msg_send![window, styleMask];
        if style & (1 << 14) != 0 { return Ok(json!({})); }
        let chrome = NSSize::new(frame.size.width - bounds.size.width, frame.size.height - bounds.size.height);
        let maximum = NSSize::new((visible.size.width - chrome.width).max(1.0), (visible.size.height - chrome.height).max(1.0));
        let size = fitted_size(bounds.size, minimum, maximum, ratio);
        let player_min = fitted_size(NSSize::new(0.0, 0.0), minimum, maximum, ratio);
        let _: () = msg_send![window, setContentMinSize: player_min];
        let top = frame.origin.y + frame.size.height;
        frame.size = NSSize::new(size.width + chrome.width, size.height + chrome.height);
        frame.origin.x = frame.origin.x.max(visible.origin.x).min(visible.origin.x + visible.size.width - frame.size.width);
        frame.origin.y = (top - frame.size.height).max(visible.origin.y).min(visible.origin.y + visible.size.height - frame.size.height);
        let _: () = msg_send![window, setFrame: frame, display: true];
    }
    Ok(json!({}))
}
enum Vlc {
    Uninitialized,
    Ready(Arc<VlcInstance>),
    ShuttingDown,
}

struct VlcInstance {
    lib: Library,
    _core: Library,
    instance: usize,
}

struct Player {
    vlc: Arc<VlcInstance>,
    player: usize,
    view: usize,
    location: CString,
    waiting_for_piece: Box<dyn Fn() -> bool + Send>,
    paused: bool,
    rate: f32,
    subtitle_files: Vec<CString>,
    subtitle_labels: SubtitleLabels,
    restart: Option<Restart>,
    video_recovery: VideoRecovery,
}

const RECOVERY_WINDOW: Duration = Duration::from_secs(8);
const VIDEO_STALL: Duration = Duration::from_millis(850);

#[derive(Default)]
struct VideoRecovery {
    armed_until: Option<Instant>,
    baseline: Option<(Instant, PlaybackProgress)>,
    last_audio: Option<i32>,
    cooldown_until: Option<Instant>,
}

#[derive(Clone, Copy)]
struct PlaybackProgress {
    time: i64,
    decoded_video: i32,
    displayed_pictures: i32,
    played_audio: i32,
}

impl VideoRecovery {
    fn clear(&mut self) {
        self.armed_until = None;
        self.baseline = None;
        self.last_audio = None;
    }

    fn should_sample(&mut self, now: Instant, waiting: bool, playing: bool) -> bool {
        if self.cooldown_until.is_some_and(|until| now < until) {
            return false;
        }
        if waiting {
            self.armed_until = Some(now + RECOVERY_WINDOW);
        }
        let armed = self.armed_until.is_some_and(|until| now < until);
        if waiting || !playing || !armed {
            self.baseline = None;
            return false;
        }
        true
    }

    fn observe(&mut self, now: Instant, progress: PlaybackProgress) -> bool {
        let audio_advancing = self.last_audio.replace(progress.played_audio)
            .is_some_and(|previous| progress.played_audio > previous);
        let Some((since, baseline)) = self.baseline else {
            self.baseline = Some((now, progress));
            return false;
        };
        if progress.displayed_pictures != baseline.displayed_pictures
            || progress.time < baseline.time
            || progress.decoded_video < baseline.decoded_video
            || progress.played_audio < baseline.played_audio
        {
            self.baseline = Some((now, progress));
            return false;
        }
        // Rebuffering can leave VLC decoding video and playing audio without
        // presenting new pictures. Check both so a normal wait or a still
        // frame does not cause a seek.
        if baseline.displayed_pictures > 0
            && progress.time > baseline.time
            && progress.decoded_video > baseline.decoded_video
            && audio_advancing
            && now.duration_since(since) >= VIDEO_STALL
        {
            self.clear();
            self.cooldown_until = Some(now + RECOVERY_WINDOW);
            return true;
        }
        false
    }
}

// ABI of libvlc_media_stats_t in LibVLC 3.
#[repr(C)]
#[derive(Default)]
struct VlcMediaStats {
    _read_bytes: i32,
    _input_bitrate: f32,
    _demux_read_bytes: i32,
    _demux_bitrate: f32,
    _demux_corrupted: i32,
    _demux_discontinuity: i32,
    decoded_video: i32,
    _decoded_audio: i32,
    displayed_pictures: i32,
    _lost_pictures: i32,
    played_audio: i32,
    _lost_audio: i32,
    _sent_packets: i32,
    _sent_bytes: i32,
    _send_bitrate: f32,
}

struct Restart {
    position: i64,
    duration: i64,
    tracks: Option<SelectedTracks>,
}

#[derive(Clone, Copy)]
struct SelectedTracks {
    audio: i32,
    subtitle: i32,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
macro_rules! call {($s:expr,$name:literal,$ty:ty $(,$arg:expr)*)=>{{let f:libloading::Symbol<$ty>=$s.vlc.lib.get(concat!($name,"\0").as_bytes())?;f($($arg),*)}};}
unsafe fn frame(host: *mut AnyObject, r: Rect) -> NSRect {
    unsafe {
        let bounds: NSRect = msg_send![host, bounds];
        let flipped: bool = msg_send![host, isFlipped];
        NSRect::new(
            NSPoint::new(
                r.x,
                if flipped {
                    r.y
                } else {
                    bounds.size.height - r.y - r.height
                },
            ),
            NSSize::new(r.width.max(1.0), r.height.max(1.0)),
        )
    }
}
impl VlcInstance {
    fn get() -> Result<Arc<Self>> {
        let mut vlc = VLC.lock().unwrap();
        match &*vlc {
            Vlc::Ready(instance) => Ok(Arc::clone(instance)),
            Vlc::ShuttingDown => bail!("Native playback is shutting down"),
            Vlc::Uninitialized => {
                let instance = Arc::new(Self::load()?);
                *vlc = Vlc::Ready(Arc::clone(&instance));
                Ok(instance)
            }
        }
    }

    fn load() -> Result<Self> {
        unsafe {
            let root = VLC_ROOT;
            let core: Library = libloading::os::unix::Library::open(
                Some(format!("{root}/lib/libvlccore.dylib")),
                libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_GLOBAL,
            )?
            .into();
            let lib = Library::new(format!("{root}/lib/libvlc.dylib"))
                .context("Install VLC 3 matching this Mac's architecture")?;
            let version: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> =
                lib.get(b"libvlc_get_version\0")?;
            if !CStr::from_ptr(version())
                .to_string_lossy()
                .starts_with("3.")
            {
                bail!("Native playback requires VLC 3");
            }
            let options = [
                "--no-video-title-show",
                "--no-osd",
                "--no-snapshot-preview",
                "--no-video-on-top",
                "--vout=macosx",
                "--aout=auhal",
            ]
            .map(|s| CString::new(s).unwrap());
            let ptrs: Vec<_> = options.iter().map(|s| s.as_ptr()).collect();
            let new: libloading::Symbol<
                unsafe extern "C" fn(i32, *const *const c_char) -> *mut c_void,
            > = lib.get(b"libvlc_new\0")?;
            let instance = new(ptrs.len() as i32, ptrs.as_ptr());
            if instance.is_null() {
                let error: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> =
                    lib.get(b"libvlc_errmsg\0")?;
                let error = error();
                let detail = if error.is_null() {
                    "No codec plugins were found".into()
                } else {
                    CStr::from_ptr(error).to_string_lossy()
                };
                bail!("VLC initialization failed: {detail}");
            }
            Ok(Self { lib, _core: core, instance: instance as usize })
        }
    }
}

impl Drop for VlcInstance {
    fn drop(&mut self) {
        unsafe {
            if let Ok(release) = self.lib.get::<unsafe extern "C" fn(*mut c_void)>(b"libvlc_release\0") {
                release(self.instance as _);
            }
        }
    }
}

pub fn open(
    host: impl FnOnce() -> Result<usize> + Send,
    url: String,
    r: Rect,
    position: f64,
    waiting_for_piece: impl Fn() -> bool + Send + 'static,
) -> Result<Value> {
    if !position.is_finite()
        || position < 0.0
        || ![r.x, r.y, r.width, r.height].iter().all(|v| v.is_finite())
    {
        bail!("Invalid playback position or video dimensions");
    }
    let loc = CString::new(url)?;
    let vlc = VlcInstance::get()?;
    close()?;
    unsafe {
        let mut state = Player {
            vlc,
            player: 0,
            view: 0,
            location: loc,
            waiting_for_piece: Box::new(waiting_for_piece),
            paused: false,
            rate: 1.0,
            subtitle_files: Vec::new(),
            subtitle_labels: SubtitleLabels::default(),
            restart: None,
            video_recovery: VideoRecovery::default(),
        };
        let player = call!(
            state,
            "libvlc_media_player_new",
            unsafe extern "C" fn(*mut c_void) -> *mut c_void,
            state.vlc.instance as _
        );
        if player.is_null() {
            bail!("VLC could not create a player");
        }
        state.player = player as usize;
        state.view = run_on_main(move |_| -> Result<usize> {
            // Resolve the host here in case the window closed while queued.
            let host = host()? as *mut AnyObject;
            let view: *mut AnyObject = msg_send![class!(NSView), alloc];
            let view: *mut AnyObject = msg_send![view,initWithFrame:frame(host,r)];
            // Keep the transparent WKWebView above the video for DOM controls.
            let _: () = msg_send![view, setWantsLayer: true];
            let layer: *mut AnyObject = msg_send![view, layer];
            let black: *mut AnyObject = msg_send![class!(NSColor), blackColor];
            let color: *const c_void = msg_send![black, CGColor];
            let _: () = msg_send![layer, setBackgroundColor: color];
            let _: () = msg_send![host, addSubview: view, positioned: -1isize, relativeTo: std::ptr::null::<AnyObject>()];
            Ok(view as usize)
        })?;
        call!(
            state,
            "libvlc_media_player_set_nsobject",
            unsafe extern "C" fn(*mut c_void, *mut c_void),
            player,
            state.view as _
        );
        call!(
            state,
            "libvlc_video_set_mouse_input",
            unsafe extern "C" fn(*mut c_void, u32),
            player,
            0
        );
        call!(
            state,
            "libvlc_video_set_key_input",
            unsafe extern "C" fn(*mut c_void, u32),
            player,
            0
        );
        state.play_input(position, None)?;
        *PLAYER.lock().unwrap() = Some(state);
    }
    Ok(json!({"started":true}))
}

impl Player {
    fn play_input(&self, position: f64, restart_tracks: Option<SelectedTracks>) -> Result<()> {
        let player = self.player as *mut c_void;
        unsafe {
            let add_option: libloading::Symbol<unsafe extern "C" fn(*mut c_void, *const c_char)> =
                self.vlc.lib.get(b"libvlc_media_add_option\0")?;
            let add_slave: libloading::Symbol<unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char) -> i32> =
                self.vlc.lib.get(b"libvlc_media_slaves_add\0")?;
            let set_media: libloading::Symbol<unsafe extern "C" fn(*mut c_void, *mut c_void)> =
                self.vlc.lib.get(b"libvlc_media_player_set_media\0")?;
            let release: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> =
                self.vlc.lib.get(b"libvlc_media_release\0")?;
            let stop: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> =
                self.vlc.lib.get(b"libvlc_media_player_stop\0")?;
            let media = call!(self, "libvlc_media_new_location",
                unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
                self.vlc.instance as _, self.location.as_ptr());
            if media.is_null() {
                bail!("VLC could not open this stream");
            }
            if position > 0.0 {
                let option = CString::new(format!(":start-time={position}")).unwrap();
                add_option(media, option.as_ptr());
            }
            if let Some(tracks) = restart_tracks {
                for (key, value) in [("audio-track-id", tracks.audio), ("sub-track-id", tracks.subtitle)] {
                    if value >= 0 {
                        let option = CString::new(format!(":{key}={value}")).unwrap();
                        add_option(media, option.as_ptr());
                    }
                }
                let rate = CString::new(format!(":rate={}", self.rate)).unwrap();
                add_option(media, rate.as_ptr());
                if self.paused {
                    add_option(media, c":start-paused".as_ptr());
                }
                for url in &self.subtitle_files {
                    if add_slave(media, 0, 4, url.as_ptr()) != 0 {
                        release(media);
                        bail!("VLC could not restore subtitles");
                    }
                }
                stop(player);
            }
            set_media(player, media);
            release(media);
            let result = call!(self, "libvlc_media_player_play", unsafe extern "C" fn(*mut c_void) -> i32, player);
            if result != 0 {
                bail!("VLC could not start playback");
            }
        }
        Ok(())
    }

    fn track(&self, subtitle: bool) -> Result<i32> {
        let p = self.player as *mut c_void;
        unsafe {
            Ok(if subtitle {
                call!(self, "libvlc_video_get_spu", unsafe extern "C" fn(*mut c_void) -> i32, p)
            } else {
                call!(self, "libvlc_audio_get_track", unsafe extern "C" fn(*mut c_void) -> i32, p)
            })
        }
    }

    fn select_track(&self, subtitle: bool, id: i32) -> Result<i32> {
        let p = self.player as *mut c_void;
        unsafe {
            Ok(if subtitle {
                call!(self, "libvlc_video_set_spu", unsafe extern "C" fn(*mut c_void, i32) -> i32, p, id)
            } else {
                call!(self, "libvlc_audio_set_track", unsafe extern "C" fn(*mut c_void, i32) -> i32, p, id)
            })
        }
    }

    fn seek(&mut self, position: f64) -> Result<()> {
        self.video_recovery.clear();
        let p = self.player as *mut c_void;
        let time = (position * 1000.0) as i64;
        if (self.waiting_for_piece)() || self.restart.is_some() {
            // VLC's demuxer can stay blocked in the previous HTTP read even
            // after set_time updates its clock. Stopping the input also drops
            // that reader and its piece priority.
            let tracks = match self.restart.as_ref().and_then(|old| old.tracks) {
                Some(tracks) => tracks,
                None => SelectedTracks {
                    audio: self.track(false)?,
                    subtitle: self.track(true)?,
                },
            };
            let duration = match &self.restart {
                Some(old) => old.duration,
                None => unsafe {
                    call!(self, "libvlc_media_player_get_length", unsafe extern "C" fn(*mut c_void) -> i64, p)
                },
            };
            self.play_input(position, Some(tracks))?;
            self.restart = Some(Restart { position: time, duration, tracks: Some(tracks) });
        } else {
            self.set_time(time)?;
        }
        Ok(())
    }

    fn set_time(&self, time: i64) -> Result<()> {
        unsafe {
            call!(self, "libvlc_media_player_set_time",
                unsafe extern "C" fn(*mut c_void, i64), self.player as _, time);
        }
        Ok(())
    }

    fn playback_progress(&self, time: i64) -> Result<Option<PlaybackProgress>> {
        unsafe {
            let get_stats: libloading::Symbol<
                unsafe extern "C" fn(*mut c_void, *mut VlcMediaStats) -> bool,
            > = self.vlc.lib.get(b"libvlc_media_get_stats\0")?;
            let release: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> =
                self.vlc.lib.get(b"libvlc_media_release\0")?;
            let media = call!(self, "libvlc_media_player_get_media",
                unsafe extern "C" fn(*mut c_void) -> *mut c_void, self.player as _);
            if media.is_null() {
                return Ok(None);
            }
            let mut stats = VlcMediaStats::default();
            let available = get_stats(media, &mut stats);
            release(media);
            Ok(available.then_some(PlaybackProgress {
                time,
                decoded_video: stats.decoded_video,
                displayed_pictures: stats.displayed_pictures,
                played_audio: stats.played_audio,
            }))
        }
    }

    fn recover_video(&mut self, state: i32, time: i64, length: i64) -> Result<()> {
        if self.paused || self.restart.is_some() || !matches!(state, 1..=3) {
            self.video_recovery.clear();
            return Ok(());
        }
        let now = Instant::now();
        let waiting = (self.waiting_for_piece)();
        if !self.video_recovery.should_sample(now, waiting, state == 3 && time >= 0 && time < length) {
            return Ok(());
        }
        let Some(progress) = self.playback_progress(time)? else {
            self.video_recovery.baseline = None;
            return Ok(());
        };
        if self.video_recovery.observe(now, progress) {
            let seekable = unsafe {
                call!(self, "libvlc_media_player_is_seekable",
                    unsafe extern "C" fn(*mut c_void) -> i32, self.player as _)
            };
            if seekable != 0 && !(self.waiting_for_piece)() {
                self.set_time(time)?;
            }
        }
        Ok(())
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        // Keep the Cocoa surface alive until VLC has finished with it.
        unsafe {
            for (symbol, ptr) in [
                (b"libvlc_media_player_stop\0".as_slice(), self.player),
                (b"libvlc_media_player_release\0".as_slice(), self.player),
            ] {
                if ptr != 0
                    && let Ok(f) = self.vlc.lib.get::<unsafe extern "C" fn(*mut c_void)>(symbol)
                {
                    f(ptr as _);
                }
            }
            if self.view != 0 {
                let view = self.view;
                run_on_main(move |_| {
                    let view = view as *mut AnyObject;
                    let _: () = msg_send![view, removeFromSuperview];
                    let _: () = msg_send![view, release];
                });
            }
        }
    }
}
pub fn close() -> Result<Value> {
    let player = PLAYER.lock().unwrap().take();
    drop(player);
    Ok(json!({}))
}

pub fn shutdown() {
    let vlc = std::mem::replace(&mut *VLC.lock().unwrap(), Vlc::ShuttingDown);
    let _ = close();
    drop(vlc);
}

#[cfg(test)]
#[allow(dead_code, reason = "used by the main-thread window integration test")]
pub fn vlc_instance_for_test() -> Option<usize> {
    match &*VLC.lock().unwrap() {
        Vlc::Ready(vlc) => Some(vlc.instance),
        _ => None,
    }
}
pub fn resize(r: Rect) -> Result<Value> {
    let view = PLAYER.lock().unwrap().as_ref().map(|s| s.view);
    if let Some(view) = view {
        run_on_main(move |_| unsafe {
            let v = view as *mut AnyObject;
            let host: *mut AnyObject = msg_send![v, superview];
            if !host.is_null() {
                let _: () = msg_send![v,setFrame:frame(host,r)];
            }
        });
    }
    Ok(json!({}))
}
pub fn action(action: &str, value: f64) -> Result<Value> {
    let mut guard = PLAYER.lock().unwrap();
    let s = guard.as_mut().context("Native player is not open")?;
    let p = s.player as *mut c_void;
    unsafe {
        match action {
            "replay" => {
                s.video_recovery.clear();
                s.paused = false;
                // The old media retains :start-time, and VLC can ignore a seek
                // before the new input is ready. Rebuild it without that option.
                let tracks = SelectedTracks {
                    audio: s.track(false)?,
                    subtitle: s.track(true)?,
                };
                s.restart = None;
                s.play_input(0.0, Some(tracks))?;
            }
            "pause" => {
                s.video_recovery.clear();
                s.paused = value != 0.0;
                call!(
                    s,
                    "libvlc_media_player_set_pause",
                    unsafe extern "C" fn(*mut c_void, i32),
                    p,
                    value as i32
                );
            }
            "seek" => s.seek(value)?,
            "volume" => {
                call!(
                    s,
                    "libvlc_audio_set_volume",
                    unsafe extern "C" fn(*mut c_void, i32) -> i32,
                    p,
                    (value.clamp(0.0, 1.0) * 100.0) as i32
                );
            }
            "rate" => {
                if call!(
                    s,
                    "libvlc_media_player_set_rate",
                    unsafe extern "C" fn(*mut c_void, f32) -> i32,
                    p,
                    value as f32
                ) == 0 {
                    s.rate = value as f32;
                }
            }
            "audio" | "subtitle" => {
                let subtitle = action == "subtitle";
                let id = value as i32;
                s.select_track(subtitle, id)?;
                if let Some(tracks) = s.restart.as_mut().and_then(|restart| restart.tracks.as_mut()) {
                    if subtitle {
                        tracks.subtitle = id;
                    } else {
                        tracks.audio = id;
                    }
                }
            }
            "status" => {}
            _ => bail!("Unknown player action"),
        };
        let mut time = call!(
            s,
            "libvlc_media_player_get_time",
            unsafe extern "C" fn(*mut c_void) -> i64,
            p
        );
        let mut length = call!(
            s,
            "libvlc_media_player_get_length",
            unsafe extern "C" fn(*mut c_void) -> i64,
            p
        );
        let mut state = call!(
            s,
            "libvlc_media_player_get_state",
            unsafe extern "C" fn(*mut c_void) -> i32,
            p
        );
        if let Some(mut restart) = s.restart.take() {
            if matches!(state, 3 | 4) && time >= 0 && length > 0 {
                if let Some(tracks) = restart.tracks.take() {
                    for (subtitle, id) in [(false, tracks.audio), (true, tracks.subtitle)] {
                        if s.track(subtitle)? != id {
                            s.select_track(subtitle, id)?;
                        }
                    }
                }
                // With start-paused VLC can decode the new frame while its
                // clock remains at zero until playback resumes.
                if time == 0 && restart.position > 0 {
                    time = restart.position;
                    s.restart = Some(restart);
                }
            } else if !matches!(state, 5..=7) {
                time = restart.position;
                length = length.max(restart.duration);
                if s.paused { state = 4; }
                s.restart = Some(restart);
            }
        }
        if action == "status" {
            s.recover_video(state, time, length)?;
        }
        let audio_track = s.track(false)?;
        let subtitle_track = s.track(true)?;
        let mut subtitles = tracks(s, true)?;
        s.subtitle_labels.apply(&mut subtitles);
        let (mut width, mut height) = (0u32, 0u32);
        let _ = call!(s, "libvlc_video_get_size",
            unsafe extern "C" fn(*mut c_void, u32, *mut u32, *mut u32) -> i32,
            p, 0, &mut width, &mut height);
        Ok(
            json!({"time":(time.max(0) as f64)/1000.0,"duration":(length.max(0) as f64)/1000.0,"state":state,"paused":playback_paused(s.paused,state),"width":width,"height":height,"audio":tracks(s,false)?,"subtitles":subtitles,"audioTrack":audio_track,"subtitleTrack":subtitle_track}),
        )
    }
}

// VLC processes set_pause on its input thread, which may be waiting for
// torrent data. Report the user's intent before VLC acknowledges it.
fn playback_paused(requested_pause: bool, state: i32) -> bool {
    requested_pause || matches!(state, 5 | 6)
}

#[repr(C)]
struct Track {
    id: i32,
    name: *mut c_char,
    next: *mut Track,
}
#[derive(Serialize)]
struct TrackInfo {
    id: i32,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    translation: Option<String>,
}

struct Translation {
    label: String,
    url: String,
}

#[derive(Default)]
struct SubtitleLabels {
    pending: Option<(Vec<i32>, Translation)>,
    by_id: std::collections::HashMap<i32, Translation>,
}

impl SubtitleLabels {
    // VLC adds external tracks asynchronously. The displayed number and the
    // selected track can both differ from the new track's actual ID.
    fn apply(&mut self, tracks: &mut [TrackInfo]) {
        if let Some((previous, _)) = &self.pending
            && let Some(new) = tracks.iter().find(|t| t.id >= 0 && !previous.contains(&t.id))
            && let Some((_, label)) = self.pending.take()
        {
            self.by_id.insert(new.id, label);
        }
        for track in tracks {
            if let Some(translation) = self.by_id.get(&track.id) {
                track.translation = Some(translation.url.clone());
                let label = &translation.label;
                if track.name.is_empty() {
                    track.name.clone_from(label);
                } else {
                    track.name.push_str(&format!(" - [{label}]"));
                }
            }
        }
    }
}

unsafe fn tracks(s: &Player, subtitles: bool) -> Result<Vec<TrackInfo>> {
    unsafe {
        let first = if subtitles {
            call!(
                s,
                "libvlc_video_get_spu_description",
                unsafe extern "C" fn(*mut c_void) -> *mut Track,
                s.player as _
            )
        } else {
            call!(
                s,
                "libvlc_audio_get_track_description",
                unsafe extern "C" fn(*mut c_void) -> *mut Track,
                s.player as _
            )
        };
        let mut cur = first;
        let mut result = Vec::new();
        while !cur.is_null() && result.len() < 100 {
            let t = &*cur;
            let name = if t.name.is_null() {
                String::new()
            } else {
                CStr::from_ptr(t.name).to_string_lossy().into_owned()
            };
            result.push(TrackInfo { id: t.id, name, translation: None });
            cur = t.next;
        }
        if !first.is_null() {
            call!(
                s,
                "libvlc_track_description_list_release",
                unsafe extern "C" fn(*mut Track),
                first
            );
        }
        Ok(result)
    }
}

pub fn subtitle(url: String, label: Option<String>) -> Result<Value> {
    let mut guard = PLAYER.lock().unwrap();
    let s = guard.as_mut().context("Native player is not open")?;
    let url = CString::new(url)?;
    unsafe {
        let mut before = tracks(s, true)?;
        s.subtitle_labels.apply(&mut before);
        let result = call!(
            s,
            "libvlc_media_player_add_slave",
            unsafe extern "C" fn(*mut c_void, u32, *const c_char, bool) -> i32,
            s.player as _,
            0,
            url.as_ptr(),
            true
        );
        if result != 0 {
            bail!("VLC could not load subtitles");
        }
        s.subtitle_labels.pending = label.map(|label| {
            let translation = Translation { label, url: url.to_string_lossy().into_owned() };
            (before.into_iter().map(|track| track.id).collect(), translation)
        });
    }
    if !s.subtitle_files.contains(&url) {
        s.subtitle_files.push(url);
    }
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translated_track_keeps_its_label_across_vlc_status_updates() {
        let track = |id, name: &str| TrackInfo { id, name: name.into(), translation: None };
        let mut labels = SubtitleLabels {
            pending: Some((vec![-1, 12], Translation { label: "Español".into(), url: "test.vtt".into() })),
            ..Default::default()
        };
        labels.apply(&mut [track(12, "Track 8 - [Thai]")]);
        for _ in 0..2 {
            let mut list = [track(-1, "Off"), track(2, "Track 9"), track(12, "Track 8 - [Thai]")];
            labels.apply(&mut list);
            assert_eq!(list[0].name, "Off");
            assert_eq!(list[1].name, "Track 9 - [Español]");
            assert_eq!(list[1].translation.as_deref(), Some("test.vtt"));
            assert_eq!(list[2].name, "Track 8 - [Thai]");
        }
        let mut manual = [track(23, "Track 10")];
        labels.apply(&mut manual);
        assert_eq!(manual[0].name, "Track 10");
    }

    #[test]
    fn pause_intent_survives_vlc_waiting_for_torrent_pieces() {
        for state in [1, 2, 3] {
            assert!(playback_paused(true, state));
            assert!(!playback_paused(false, state));
        }
        assert!(!playback_paused(false, 4), "a queued resume may still report Paused");
        assert!(playback_paused(false, 5));
        assert!(playback_paused(false, 6));
    }

    #[test]
    fn video_recovery_seeks_once_after_a_buffered_video_stalls() {
        let now = Instant::now();
        let during_wait = now + Duration::from_secs(2);
        let resumed = during_wait + Duration::from_millis(500);
        let baseline = PlaybackProgress {
            time: 5_400,
            decoded_video: 280,
            displayed_pictures: 146,
            played_audio: 307,
        };
        let mut recovery = VideoRecovery::default();
        assert!(!recovery.should_sample(now, false, true));
        assert!(!recovery.should_sample(during_wait, true, true));
        assert!(recovery.should_sample(resumed, false, true));
        assert!(!recovery.observe(resumed, baseline));

        let stalled = PlaybackProgress {
            time: 6_400,
            decoded_video: 306,
            played_audio: 356,
            ..baseline
        };
        assert!(!recovery.observe(resumed + Duration::from_millis(500), PlaybackProgress {
            time: 5_900,
            decoded_video: 295,
            played_audio: 332,
            ..stalled
        }));
        let recovery_time = resumed + Duration::from_secs(1);
        assert!(recovery.observe(recovery_time, stalled));
        assert!(!recovery.should_sample(recovery_time, true, true));
        assert!(!recovery.should_sample(recovery_time + Duration::from_secs(1), false, true));
        assert!(!recovery.should_sample(recovery_time + RECOVERY_WINDOW, false, true));
    }

    #[test]
    fn video_recovery_ignores_normal_playback_and_pauses() {
        let now = Instant::now();
        let resumed = now + Duration::from_secs(1);
        let baseline = PlaybackProgress {
            time: 8_000,
            decoded_video: 370,
            displayed_pictures: 147,
            played_audio: 431,
        };
        let mut recovery = VideoRecovery::default();
        assert!(!recovery.should_sample(now, true, true));
        assert!(recovery.should_sample(resumed, false, true));
        assert!(!recovery.observe(resumed, baseline));

        let later = resumed + Duration::from_secs(1);
        let advancing = PlaybackProgress {
            time: 9_000,
            decoded_video: 423,
            displayed_pictures: 172,
            played_audio: 478,
        };
        assert!(!recovery.observe(later, advancing));
        assert!(!recovery.observe(later + Duration::from_secs(1), advancing));
        assert!(!recovery.observe(later + Duration::from_secs(2), PlaybackProgress {
            time: 11_000,
            played_audio: 572,
            ..advancing
        }));
        assert!(!recovery.should_sample(later + Duration::from_secs(3), false, false));
        assert!(recovery.should_sample(later + Duration::from_secs(4), false, true));
        assert!(!recovery.observe(later + Duration::from_secs(4), PlaybackProgress {
            time: 12_000,
            decoded_video: 474,
            played_audio: 595,
            ..advancing
        }));
    }

    #[test]
    fn widescreen_fits_existing_width_without_cropping() {
        let size = fitted_size(NSSize::new(1612.0, 1062.0), NSSize::new(660.0, 480.0), NSSize::new(3440.0, 1380.0), 16.0 / 9.0);
        assert_eq!(size.width, 1612.0);
        assert!((size.height - 906.75).abs() < 0.01);
    }

    #[test]
    fn portrait_video_fits_on_screen_even_when_library_minimum_is_too_wide() {
        let size = fitted_size(NSSize::new(1612.0, 1062.0), NSSize::new(660.0, 480.0), NSSize::new(1920.0, 1000.0), 9.0 / 16.0);
        assert_eq!(size, NSSize::new(562.5, 1000.0));
    }

    #[test]
    fn small_window_preserves_minimum_height_and_video_proportions() {
        let ratio = 16.0 / 9.0;
        let size = fitted_size(NSSize::new(660.0, 480.0), NSSize::new(660.0, 480.0), NSSize::new(1920.0, 1000.0), ratio);
        assert_eq!(size.height, 480.0);
        assert!((size.width / size.height - ratio).abs() < 0.0001);
    }
}
