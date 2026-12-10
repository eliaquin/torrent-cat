//! The libVLC instance and Cocoa surface are owned together. All calls are serialized
//! on the main thread; the libraries stay loaded until the player has been released.
use anyhow::{Context, Result, bail};
use libloading::Library;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    sync::Mutex,
};
static PLAYER: Mutex<Option<Player>> = Mutex::new(None);
static WINDOW_FIT: Mutex<Option<WindowConstraints>> = Mutex::new(None);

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
struct Player {
    _core: Library,
    lib: Library,
    instance: usize,
    player: usize,
    view: usize,
    location: CString,
    waiting_for_piece: Box<dyn Fn() -> bool + Send>,
    paused: bool,
    rate: f32,
    subtitle_files: Vec<CString>,
    restart: Option<Restart>,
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
macro_rules! call {($s:expr,$name:literal,$ty:ty $(,$arg:expr)*)=>{{let f:libloading::Symbol<$ty>=$s.lib.get(concat!($name,"\0").as_bytes())?;f($($arg),*)}};}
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
pub fn open(
    host: usize,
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
    close()?;
    unsafe {
        let root = "/Applications/VLC.app/Contents/MacOS";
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
        let mut state = Player {
            _core: core,
            lib,
            instance: instance as usize,
            player: 0,
            view: 0,
            location: loc,
            waiting_for_piece: Box::new(waiting_for_piece),
            paused: false,
            rate: 1.0,
            subtitle_files: Vec::new(),
            restart: None,
        };
        let player = call!(
            state,
            "libvlc_media_player_new",
            unsafe extern "C" fn(*mut c_void) -> *mut c_void,
            instance
        );
        if player.is_null() {
            bail!("VLC could not create a player");
        }
        state.player = player as usize;
        let host = host as *mut AnyObject;
        let view: *mut AnyObject = msg_send![class!(NSView), alloc];
        let view: *mut AnyObject = msg_send![view,initWithFrame:frame(host,r)];
        // Keep the transparent WKWebView above the video. Its DOM owns input and
        // overlays, including fullscreen controls over VLC and its letterboxing.
        let _: () = msg_send![view, setWantsLayer: true];
        let layer: *mut AnyObject = msg_send![view, layer];
        let black: *mut AnyObject = msg_send![class!(NSColor), blackColor];
        let color: *const c_void = msg_send![black, CGColor];
        let _: () = msg_send![layer, setBackgroundColor: color];
        let _: () = msg_send![host, addSubview: view, positioned: -1isize, relativeTo: std::ptr::null::<AnyObject>()];
        state.view = view as usize;
        call!(
            state,
            "libvlc_media_player_set_nsobject",
            unsafe extern "C" fn(*mut c_void, *mut c_void),
            player,
            view.cast()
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
                self.lib.get(b"libvlc_media_add_option\0")?;
            let add_slave: libloading::Symbol<unsafe extern "C" fn(*mut c_void, u32, u32, *const c_char) -> i32> =
                self.lib.get(b"libvlc_media_slaves_add\0")?;
            let set_media: libloading::Symbol<unsafe extern "C" fn(*mut c_void, *mut c_void)> =
                self.lib.get(b"libvlc_media_player_set_media\0")?;
            let release: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> =
                self.lib.get(b"libvlc_media_release\0")?;
            let stop: libloading::Symbol<unsafe extern "C" fn(*mut c_void)> =
                self.lib.get(b"libvlc_media_player_stop\0")?;
            let media = call!(self, "libvlc_media_new_location",
                unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void,
                self.instance as _, self.location.as_ptr());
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
            unsafe { call!(self, "libvlc_media_player_set_time", unsafe extern "C" fn(*mut c_void, i64), p, time) };
        }
        Ok(())
    }
}
impl Drop for Player {
    fn drop(&mut self) {
        // Player is created and dropped only on the main thread. Cleanup must
        // continue even if a symbol is unexpectedly unavailable.
        unsafe {
            for (symbol, ptr) in [
                (b"libvlc_media_player_stop\0".as_slice(), self.player),
                (b"libvlc_media_player_release\0".as_slice(), self.player),
                (b"libvlc_release\0".as_slice(), self.instance),
            ] {
                if ptr != 0 {
                    if let Ok(f) = self.lib.get::<unsafe extern "C" fn(*mut c_void)>(symbol) {
                        f(ptr as _);
                    }
                }
            }
            if self.view != 0 {
                let view = self.view as *mut AnyObject;
                let _: () = msg_send![view, removeFromSuperview];
                let _: () = msg_send![view, release];
            }
        }
    }
}
pub fn close() -> Result<Value> {
    drop(PLAYER.lock().unwrap().take());
    Ok(json!({}))
}
pub fn resize(host: usize, r: Rect) -> Result<Value> {
    let guard = PLAYER.lock().unwrap();
    if let Some(s) = guard.as_ref() {
        unsafe {
            let v = s.view as *mut AnyObject;
            let _: () = msg_send![v,setFrame:frame(host as _,r)];
        }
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
                s.paused = false;
                call!(
                    s,
                    "libvlc_media_player_play",
                    unsafe extern "C" fn(*mut c_void) -> i32,
                    p
                );
                call!(
                    s,
                    "libvlc_media_player_set_time",
                    unsafe extern "C" fn(*mut c_void, i64),
                    p,
                    0
                );
            }
            "pause" => {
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
        let audio_track = s.track(false)?;
        let subtitle_track = s.track(true)?;
        let (mut width, mut height) = (0u32, 0u32);
        let _ = call!(s, "libvlc_video_get_size",
            unsafe extern "C" fn(*mut c_void, u32, *mut u32, *mut u32) -> i32,
            p, 0, &mut width, &mut height);
        Ok(
            json!({"time":(time.max(0) as f64)/1000.0,"duration":(length.max(0) as f64)/1000.0,"state":state,"width":width,"height":height,"audio":tracks(s,false)?,"subtitles":tracks(s,true)?,"audioTrack":audio_track,"subtitleTrack":subtitle_track}),
        )
    }
}
#[repr(C)]
struct Track {
    id: i32,
    name: *mut c_char,
    next: *mut Track,
}
unsafe fn tracks(s: &Player, subtitles: bool) -> Result<Value> {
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
            result.push(json!({"id":t.id,"name":if t.name.is_null(){String::new()}else{CStr::from_ptr(t.name).to_string_lossy().into_owned()}}));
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
        Ok(json!(result))
    }
}

pub fn subtitle(url: String) -> Result<Value> {
    let mut guard = PLAYER.lock().unwrap();
    let s = guard.as_mut().context("Native player is not open")?;
    let url = CString::new(url)?;
    unsafe {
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
