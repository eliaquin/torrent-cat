# TorrentCat

A macOS app for downloading and streaming torrents, built with Tauri, Rust, React and TypeScript. Powered by librqbit.

## Features

- Open torrent files, magnet links with explicit trackers, and torrent URLs.
- Set TorrentCat as the default app for `.torrent` files and magnet links in Preferences → General.
- Download, seed, pause, resume and select individual files.
- Play media while it downloads, with seeking, subtitles and saved playback positions. Reopening a torrent returns to its last selected media file, including after an app restart. Videos resume where you left off unless you reached the end or left during the final second, in which case they start from the beginning.
- Hover over the timeline for cached frame previews in both built-in and embedded VLC playback (requires FFmpeg). Previews read only verified downloaded data; unavailable frames show the timestamp, and clicking still seeks and prioritizes that section.
- Use embedded VLC 3 by default, with built-in playback when VLC is unavailable. Choose a different player in Preferences.
- Create torrents from a file or folder, including private torrents.
- Configure watch folders, streaming priority, launch at login and completion notifications.

## Build and run

Requires macOS 13+, Apple command line developer tools, stable Rust and Node.js 22.12+.

```sh
git clone https://github.com/eliaquin/torrent-cat.git
cd torrent-cat
npm ci
npm start
```

Build the macOS application:

```sh
npm run bundle
```

Copy `src-tauri/target/release/bundle/macos/TorrentCat.app` to Applications. The build is ad-hoc signed, not notarized.

Currently tested on Apple Silicon. No prebuilt releases are available. Linux and Windows are not supported yet.

### Optional media tools

- **VLC 3:** install at `/Applications/VLC.app`, matching your Mac's architecture, for broader codec support.
- **FFmpeg and FFprobe:** enable thumbnails, media metadata, audio conversion and embedded text-subtitle extraction. Executables are detected in `/opt/homebrew/bin`, `/usr/local/bin` and `/usr/bin`.

### Optional subtitle translation

In **Preferences → Subtitles**, save an OpenAI API key, choose a target language and enter model IDs. The key is stored in macOS Keychain, shared by TorrentCat profiles on this Mac. Remove it from the same panel. The defaults are `gpt-transcribe` for [recorded speech](https://developers.openai.com/api/docs/guides/speech-to-text) and [`gpt-6.3-astra`](https://developers.openai.com/api/docs/models/gpt-6.3-astra) for translation. TorrentCat sets Astra's reasoning effort to `low`, its lowest supported level. Other translation models use their own defaults and must support [Structured Outputs](https://developers.openai.com/api/docs/guides/structured-outputs) through the Responses API.

**Maximum video length (minutes)** defaults to 30. Enter a whole number in **Preferences → Subtitles** to change the limit, or use **0** for no duration limit. This applies to new translations from audio, embedded subtitles and external files. Longer videos can take more time and incur higher API charges.

Choose the default processing profile in **Preferences → Subtitles**. Existing and new installations start on **Balanced**. Open a fully downloaded video in the built-in or embedded VLC player and select **Subtitles → Translate subtitles…** to override the profile for just this translation. FFmpeg and FFprobe are required.

| Profile | Context | Translation review |
| --- | --- | --- |
| Economy | Compact film guide and four nearby lines per side | Local timing and readability checks |
| Balanced | Film guide and up to 16 nearby lines per side | Second pass on flagged lines, including glossary mismatches, inconsistent repeated dialogue and reading speed issues |
| High quality | Film guide and up to 32 nearby lines per side | Second pass on every line |

- The player prefers a full embedded text track. Choose a text track or an external SRT or WebVTT file to skip audio recognition and preserve cue timings. Styling and positioning may change. For bitmap or burned-in subtitles, choose audio.
- TorrentCat uses Earshot locally to find speech in 16 kHz audio. It extracts up to 30 minutes at a time with a one-second lookback, groups speech around pauses and sends overlapping clips to OpenAI. For `gpt-transcribe`, the app sends recent dialogue, recurring terms and recognized track language hints when available. Timing follows detected voice intervals and quiet points within long turns. Text placement within continuous speech is approximate. Music, multiple speakers and short utterances can still cause errors. The legacy models `whisper-1` and `gpt-4o-transcribe-diarize` use native segment times until [their scheduled retirement](https://developers.openai.com/api/docs/deprecations).
- OpenAI builds a shared guide for names, relationships, forms of address, terminology and style. Long transcripts update the guide in sections. Translation batches use dialogue gaps to approximate scene boundaries. The player reports possible reading speed, duration or overlap problems remaining after review.
- Before starting, review the source and estimated cost. Estimates use [standard text pricing](https://developers.openai.com/api/docs/pricing), [GPT-Transcribe](https://developers.openai.com/api/docs/models/gpt-transcribe) or [Whisper](https://developers.openai.com/api/docs/models/whisper-1) pricing for recognized models. They assume 14 lines per minute, typical token counts, full duration for uncached audio and 20% of lines reviewed on Balanced. They exclude retries and do not discount partial progress. The estimate is not a spending cap. Only submit content you can share with OpenAI. Offline mode disables new translations.
- After an error or app restart, open **Translate subtitles…** again. The dialog remembers the last unfinished audio selection. Use the same track, models, profile and language and select **Resume**. TorrentCat saves each completed speech clip, guide section and batch of translated or reviewed lines. Changing the target language or processing profile reuses the transcript for the same torrent file, audio track and speech model. Temporary failures retry up to three times. A request interrupted before its result was saved may incur charges again.
- If individual lines are missing or invalid, TorrentCat saves the valid lines and retries just the affected ones up to twice. If a line still fails, the subtitle keeps its original text or, during review, the first translation. The completion dialog lists the affected line numbers and times. The saved WebVTT also includes them in non-displaying `NOTE` blocks.
- Transcript text and unfinished work remain in the video's `translations/<hash>-<index>/work/` directory in the app profile. No raw audio or API key is saved there. With TorrentCat closed, remove that work directory to discard its checkpoints and cached transcripts. Completed WebVTT files are stored separately.

Completed WebVTT files are kept under `translations/` in the app profile, separate from the temporary subtitle cache. TorrentCat associates them with the torrent info hash and file index so they survive a restart or recheck. Saved translations appear directly in **Subtitles** without another API call. The player restores your last translation for that episode. Selecting Off or a different type of track disables automatic translation selection for that episode.

### Optional video downloads

The address dialog can download individual YouTube videos when enabled locally. Use only videos you have permission to download. Install FFmpeg, Node.js and yt-dlp separately. Place a `youtube-download.json` file in your app profile with absolute paths to those trusted executables, for example on Apple Silicon:

```json
{"executable":"/opt/homebrew/bin/yt-dlp","node":"/opt/homebrew/bin/node"}
```

This setting is specific to the profile. Remove the file to disable new video downloads. The app accepts HTTPS watch, Shorts and youtu.be links. It saves completed videos in the selected downloads folder and avoids overwriting existing files.

## App data

Preferences, playback positions, torrent state and media caches are stored in:

```text
~/Library/Application Support/com.eliaquin.torrentcat.next/
```

Downloads use the folder selected in Preferences. At startup TorrentCat removes generated subtitles and unfinished conversions older than 24 hours, and posters and converted media older than 30 days. If the remaining cache exceeds 5 GiB it removes the oldest generated files first. The cleanup skips symbolic links, unrecognized filenames and the configured download directory.

The last selected media file for each torrent is stored separately in the app webview's local storage. If that storage is unavailable, the selection is remembered for the current app session.

## Limitations

- Private torrents require the tracker-issued `.torrent` file. They use one tracker, without automatic failover, DHT, peer exchange or local discovery.
- WebRTC/browser-only peers are unsupported. Web seeds and NAT-PMP need further validation.
- Built-in playback depends on WKWebView codec support. Audio conversion preserves the video codec; unsupported video formats require VLC or another player.
- Thumbnails and metadata require a completed file. Bitmap subtitles cannot be converted to text.
- Torrent creation accepts one file or one folder at a time.
- Automatic updates and global media-key controls are not implemented.

## Development

```sh
npm run verify  # Production frontend build, frontend tests, strict Clippy and Rust tests
npm run check   # TypeScript and Rust checks
npm test        # Rust unit and integration tests
npm run test:player # Player control visibility tests
npm run test:library # Library previews and last played file selection tests
npm run build  # Frontend production build
```

The default tests use temporary files and loopback peers. To include the optional embedded VLC reopen test, set `TORRENTCAT_TEST_VLC_MEDIA` to the path of a local video before running `npm run verify`. Media conversion tests require FFmpeg. See [validation notes](docs/LOCAL-VALIDATION.md) for recorded results.

Set `TORRENTCAT_PROFILE` to a separate profile directory for development. `TORRENTCAT_OFFLINE=1` disables peer discovery and trackers and restricts peer connections to loopback.

### Additional checks

GitHub Actions runs the checks, dependency audits and macOS bundle build on pushes and pull requests. The public network checks and load test are opt-in. Use temporary output and only public material you are allowed to download.

```sh
cargo audit --file src-tauri/Cargo.lock
cargo test --locked --release --manifest-path src-tauri/Cargo.toml --test transfer_load -- --ignored --nocapture
```

The load test runs a seeder and downloader in a single process, verifies four concurrent 32 MiB transfers on loopback, and reports process CPU (100% is one core), peak resident memory and disk space allocated to downloads. The sender is rate-limited to 16 MiB/s with an initial burst.

For a live test, set `TORRENTCAT_SMOKE_TORRENT_URL` to an official public torrent URL for `public_swarm_download_smoke`. For `download_video_smoke`, set `TORRENTCAT_TEST_VIDEO_PROFILE` to the directory containing the local configuration and `TORRENTCAT_TEST_VIDEO_URL` to a short public video. The video test also requires FFprobe. Run either test by name:

```sh
cargo test --locked --manifest-path src-tauri/Cargo.toml --bin torrent-cat public_swarm_download_smoke -- --ignored --nocapture
cargo test --locked --manifest-path src-tauri/Cargo.toml --bin torrent-cat download_video_smoke -- --ignored --nocapture
```

## License and contributions

[MIT](LICENSE). [Third-party notices](THIRD-PARTY-NOTICES.md).

External contributions are not accepted; pull requests are disabled. Issues are available for bug reports. See [CONTRIBUTING.md](CONTRIBUTING.md).

Thanks to WebTorrent Desktop for inspiring this project.
