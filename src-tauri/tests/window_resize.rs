//! AppKit needs the process main thread, so this regression test has no libtest harness.
//! The window is never displayed. The optional VLC check uses local media.
#[path = "../src/native.rs"]
#[allow(dead_code, unused_imports)]
mod native;

use objc2::{class, msg_send, runtime::AnyObject};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use std::time::{Duration, Instant};

fn main() {
    // Match app startup before AppKit can create any worker threads.
    unsafe {
        std::env::set_var("VLC_PLUGIN_PATH", format!("{}/plugins", native::VLC_ROOT));
    }
    objc2::rc::autoreleasepool(|_| unsafe {
        let _app = objc2_app_kit::NSApplication::sharedApplication(objc2::MainThreadMarker::new().expect("AppKit main thread"));
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![window,
            initWithContentRect: NSRect::new(NSPoint::new(100.0, 100.0), NSSize::new(1120.0, 780.0)),
            styleMask: 15usize, backing: 2usize, defer: false];
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        let minimum = NSSize::new(660.0, 480.0);
        let _: () = msg_send![window, setContentMinSize: minimum];
        let host: *mut AnyObject = msg_send![window, contentView];
        let initial_aspect: NSSize = msg_send![window, contentAspectRatio];
        assert_eq!(initial_aspect, NSSize::new(0.0, 0.0));

        // Returning to the library, then title-bar zooming, used to abort AppKit
        // with frame={{0, nan}, {screen_width, nan}} after restoring a zero ratio.
        for (width, height) in [(1920.0, 1080.0), (720.0, 1280.0), (1920.0, 1080.0)] {
            native::fit_window(host as usize, width, height).unwrap();
            native::fit_window(host as usize, 0.0, 0.0).unwrap();
            native::fit_window(host as usize, 0.0, 0.0).unwrap(); // repeated cleanup
            let restored_minimum: NSSize = msg_send![window, contentMinSize];
            assert_eq!(restored_minimum, minimum);
            for _ in 0..2 {
                let _: () = msg_send![window, performZoom: std::ptr::null::<AnyObject>()];
                let frame: NSRect = msg_send![window, frame];
                assert!(frame.origin.x.is_finite() && frame.origin.y.is_finite());
                assert!(frame.size.width.is_finite() && frame.size.width > 0.0);
                assert!(frame.size.height.is_finite() && frame.size.height > 0.0);
            }
        }

        // Preserve a genuine pre-existing constraint, including resize increments.
        let increments = NSSize::new(4.0, 3.0);
        let _: () = msg_send![window, setContentResizeIncrements: increments];
        native::fit_window(host as usize, 1920.0, 1080.0).unwrap();
        native::fit_window(host as usize, 0.0, 0.0).unwrap();
        let restored: NSSize = msg_send![window, contentResizeIncrements];
        assert_eq!(restored, increments);
        let aspect = NSSize::new(4.0, 3.0);
        let _: () = msg_send![window, setContentAspectRatio: aspect];
        native::fit_window(host as usize, 1920.0, 1080.0).unwrap();
        native::fit_window(host as usize, 0.0, 0.0).unwrap();
        let restored: NSSize = msg_send![window, contentAspectRatio];
        assert_eq!(restored, aspect);
        // VLC's macOS output can wait synchronously for the main queue during stop.
        on_player(|| {
            assert!(objc2::MainThreadMarker::new().is_none());
            dispatch2::run_on_main(|_| assert!(objc2::MainThreadMarker::new().is_some()));
        });
        if let Some(fixture) = std::env::var_os("TORRENTCAT_TEST_VLC_MEDIA") {
            check_vlc_reuse(host as usize, fixture.into());
        }
        let _: () = msg_send![window, close];
        let _: () = msg_send![window, release];
    });
    println!("Window resize regression passed: playback → restore → zoom, repeated cleanup, and prior constraints");
}

fn pump_main() {
    objc2::rc::autoreleasepool(|_| unsafe {
        let run_loop: *mut AnyObject = msg_send![class!(NSRunLoop), currentRunLoop];
        let until: *mut AnyObject = msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 0.01f64];
        let _: () = msg_send![run_loop, runUntilDate: until];
    });
}

fn on_player<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let mut result = native::enqueue(work);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match result.try_recv() {
            Ok(value) => return value,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "VLC operation blocked");
                pump_main();
            }
            Err(error) => panic!("VLC queue closed: {error}"),
        }
    }
}

fn wait_for_playback(after: f64) -> f64 {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = on_player(|| native::action("status", 0.0)).unwrap();
        if status["width"].as_u64().unwrap_or(0) > 0
            && status["time"].as_f64().unwrap_or(0.0) > after
            && status["state"] == 3
        {
            return status["duration"].as_f64().unwrap();
        }
        assert!(Instant::now() < deadline, "VLC did not play the fixture: {status}");
        pump_main();
    }
}

fn check_vlc_reuse(host: usize, fixture: std::path::PathBuf) {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    let fixture = fixture.canonicalize().expect("existing VLC test media");
    let url = url::Url::from_file_path(fixture).expect("local VLC test URL");
    let rect = native::Rect { x: 0.0, y: 0.0, width: 640.0, height: 360.0 };
    assert!(on_player(native::vlc_instance_for_test).is_none());

    let mut first_instance = None;
    for _ in 0..2 {
        let location = url.to_string();
        let waiting = Arc::new(AtomicBool::new(false));
        let piece_wait = waiting.clone();
        on_player(move || native::open(move || Ok(host), location, rect, 0.0,
            move || piece_wait.load(Ordering::Relaxed))).unwrap();
        let instance = on_player(native::vlc_instance_for_test).expect("VLC instance after opening");
        assert_eq!(instance, *first_instance.get_or_insert(instance));
        let duration = wait_for_playback(0.1);

        // Exercise the blocking stop/restart path even with a fully local fixture.
        waiting.store(true, Ordering::Relaxed);
        for fraction in [0.7, 0.1, 0.8, 0.2, 0.5] {
            on_player(move || native::action("seek", duration * fraction)).unwrap();
        }
        waiting.store(false, Ordering::Relaxed);
        on_player(move || native::resize(rect)).unwrap();
        wait_for_playback(duration * 0.5 + 0.1);
        on_player(native::close).unwrap();
        assert!(on_player(|| native::action("status", 0.0)).is_err());
        assert_eq!(on_player(native::vlc_instance_for_test), Some(instance));
    }
    on_player(native::shutdown);
    on_player(native::shutdown);
    assert!(on_player(native::vlc_instance_for_test).is_none());
    let error = on_player(move || native::open(move || Ok(host), url.to_string(), rect, 0.0, || false)).unwrap_err();
    assert_eq!(error.to_string(), "Native playback is shutting down");
    println!("VLC regression passed: repeated seeks, close, reopen and shutdown");
}
