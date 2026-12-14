# Player validation — 2026-10-15

Tested on macOS with an isolated offline profile and generated H.264/AAC video. The MKV fixture contains English and Spanish audio tracks and text subtitles, with English marked as the default for both.

## Automated checks

- `npm run test:player`: 7 passing cases covering the idle timeout, renewed activity, windowed playback, pause, loading/error state, hover, keyboard focus and dragging.
- `npm test`: 12 passing tests; the explicit public-network test remains skipped.
- `npm run check`: TypeScript and Rust checks pass.
- `npm run bundle`: release bundle builds and passes local ad-hoc signature verification.

## Playback checks

- Native VLC shows the default English audio and subtitle selections on initial playback.
- Switching both tracks to Spanish updates the selectors.
- Fullscreen video retains its aspect ratio and fills the available viewport, with controls layered above VLC.
- Controls disappear during idle playback and reappear after pointer activity; paused playback keeps controls visible.
- Fullscreen button, Escape, double-click and F toggle fullscreen. Returning to the library exits fullscreen.
- Built-in playback works with an MP4 playback copy and the same fullscreen layout.

Test fixtures and profiles are local, ignored files and are not included in the repository.

## Sleep prevention — 2026-10-16

- Updated from `639da33`; `npm run check`, 19 Rust tests and 16 player tests pass (public-network test skipped).
- Three Rust regression tests check actual macOS assertions: release/reopen, shutdown rejecting late playback, and owner termination without cleanup.
- The release app was tested with an isolated offline profile. `pmset -g assertions` confirmed sleep prevention during playback and its removal after returning to the library, quitting with Cmd-Q, closing the window, and forcibly terminating the app with SIGKILL.
- `caffeinate` now watches the app PID; normal player/app closure also explicitly terminates and reaps it.

## Unified timeline — 2026-10-16

- Downloaded byte ranges and elapsed playback share one rail. Download gaps remain visible behind the elapsed fill; seeking still uses time.
- Browser checks covered partial, complete, empty and unavailable download maps, unknown duration, click/drag seeking, and Home/End/arrow keys.
- The installed macOS release was checked with native VLC in windowed and fullscreen playback, including seeking and accessible time/download descriptions.
- TypeScript/Vite build, 16 player tests and the signed release bundle pass.

## Seeking past missing pieces — 2026-12-10

- With embedded VLC and a partially downloaded file, seek to a missing segment and then back to a playable segment while the first read is still pending. VLC should resume at the latest position, and the old torrent reader should close while its piece is still missing.
- Repeat while paused and with a different playback speed, audio track, or subtitle selected. A recovered input should keep those settings, including external subtitle files.

## VLC instance reuse — 2026-12-10

Run the AppKit regression with VLC 3 installed and a local video fixture:

```sh
TORRENTCAT_TEST_VLC_MEDIA=/path/to/test-video.mp4 \
cargo test --locked --manifest-path src-tauri/Cargo.toml --test window_resize
```

It plays the fixture twice, checks that closing playback tears down the active player while preserving the VLC instance, then verifies that application shutdown releases the instance and rejects a late open.

## Rapid VLC seeking while downloading — 2026-12-14

- `npm run test:player` checks that a burst of 101 changes sends only its final destination, stale status responses are ignored, and leaving playback cancels a queued seek.
- The AppKit test above now forces the missing-piece restart path five times per playback. Use a seekable video of at least a few seconds. The test keeps the main run loop active while waiting for each VLC operation and checks that playback advances after the last seek.
- An additional offline check used a generated H.264/AAC MP4 in a local torrent with bytes from 45% to 70% missing. Five seeks into the gap followed by seeks back to available video released the pending readers and resumed playback. Closing VLC during another pending read also completed.

## Video recovery after buffering — 2026-12-10

- Play a partially downloaded HEVC/AAC MKV with embedded VLC on macOS. Hold back pieces until playback stalls, then allow the pieces to arrive. If audio and video decoding advance while the picture stays frozen, VLC should seek once to the current position and resume displaying frames.
- Repeat with a video that buffers and resumes normally. Playback should continue without an automatic seek.

## Pausing while VLC waits for pieces — 2026-12-10

- Pause during initial loading or after seeking into a missing segment. The button should stay on Play while VLC waits, and playback should remain paused when the pieces arrive.
- Repeat and press Play before releasing the pieces. The video should resume when those pieces arrive.
