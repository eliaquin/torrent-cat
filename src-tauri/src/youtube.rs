use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    ffi::CString,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
    sync::watch,
};
use url::Url;

const FLAG: &str = "youtube-download.json";

#[derive(Deserialize)]
struct LocalConfig {
    executable: PathBuf,
    node: PathBuf,
}

pub fn enabled(profile: &Path) -> bool {
    profile.join(FLAG).is_file()
}

fn require_enabled(profile: &Path) -> Result<()> {
    ensure!(
        enabled(profile),
        "YouTube downloads are disabled on this Mac."
    );
    Ok(())
}

fn video_url(address: &str) -> Result<String> {
    let url = Url::parse(address.trim()).context("Enter a YouTube video link.")?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none(),
        "Enter a YouTube HTTPS video link."
    );
    let id = match (url.host_str(), url.path()) {
        (Some("youtu.be"), path) => path.strip_prefix('/').map(str::to_owned),
        (Some("youtube.com" | "www.youtube.com" | "m.youtube.com"), "/watch") => url
            .query_pairs()
            .find(|(name, _)| name == "v")
            .map(|(_, id)| id.into_owned()),
        (Some("youtube.com" | "www.youtube.com" | "m.youtube.com"), path) => {
            path.strip_prefix("/shorts/").map(str::to_owned)
        }
        _ => None,
    }
    .filter(|id| {
        id.len() == 11
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
    .context("Choose a single YouTube video.")?;
    Ok(format!("https://www.youtube.com/watch?v={id}"))
}

#[derive(Default)]
struct State {
    active: Option<watch::Sender<bool>>,
    closed: bool,
}

#[derive(Default)]
pub struct Downloads {
    state: Mutex<State>,
    last_file: Mutex<Option<PathBuf>>,
}

pub struct ActiveDownload<'a> {
    owner: &'a Downloads,
    cancel: watch::Receiver<bool>,
}

impl Drop for ActiveDownload<'_> {
    fn drop(&mut self) {
        self.owner.state.lock().unwrap().active.take();
    }
}

struct ProcessGroup(Option<u32>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            // The group leader is still owned by the child until wait completes.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
    }
}

impl Downloads {
    // Register before waiting for the profile lock or doing filesystem work.
    pub fn begin(&self) -> Result<ActiveDownload<'_>> {
        let mut state = self.state.lock().unwrap();
        ensure!(!state.closed, "Application is shutting down.");
        ensure!(
            state.active.is_none(),
            "A YouTube download is already running."
        );
        let (sender, cancel) = watch::channel(false);
        state.active = Some(sender);
        Ok(ActiveDownload {
            owner: self,
            cancel,
        })
    }

    pub fn cancel(&self) {
        if let Some(cancel) = &self.state.lock().unwrap().active {
            cancel.send_replace(true);
        }
    }

    pub async fn shutdown(&self) -> Result<()> {
        let active = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.active.clone()
        };
        if let Some(cancel) = active {
            cancel.send_replace(true);
            // The receiver outlives the child process and staging directory.
            tokio::time::timeout(Duration::from_secs(5), cancel.closed())
                .await
                .context("Timed out waiting for YouTube download cleanup.")?;
        }
        Ok(())
    }

    pub async fn show(&self, profile: &Path, reveal: bool) -> Result<()> {
        require_enabled(profile)?;
        let file = self
            .last_file
            .lock()
            .unwrap()
            .clone()
            .context("No completed YouTube download.")?;
        ensure!(
            file.is_file(),
            "The downloaded video has been moved or deleted."
        );
        let mut command = Command::new("/usr/bin/open");
        if reveal {
            command.arg("-R");
        } else {
            command.args(["-a", "/Applications/VLC.app"]);
        }
        ensure!(
            command.arg(file).status().await?.success(),
            "Could not open the downloaded video."
        );
        Ok(())
    }
}

impl ActiveDownload<'_> {
    pub async fn download(
        mut self,
        profile: &Path,
        folder: &Path,
        address: &str,
        ffmpeg: Option<PathBuf>,
        progress: impl Fn(u8),
    ) -> Result<Option<String>> {
        if *self.cancel.borrow() {
            return Ok(None);
        }
        require_enabled(profile)?;
        let url = video_url(address)?;
        let bytes =
            crate::core::read_regular_file(&profile.join(FLAG), 64 * 1024, "YouTube configuration")
                .await?;
        let config: LocalConfig = serde_json::from_slice(&bytes)
            .context("The local YouTube download configuration is invalid.")?;
        ensure!(
            config.executable.is_absolute() && config.executable.is_file(),
            "The configured yt-dlp executable is unavailable."
        );
        ensure!(
            config.node.is_absolute() && config.node.is_file(),
            "The configured Node.js executable is unavailable."
        );
        let ffmpeg = ffmpeg.context("FFmpeg is required for YouTube downloads.")?;
        let folder = tokio::fs::canonicalize(folder)
            .await
            .context("The download folder is unavailable.")?;
        ensure!(folder.is_dir(), "Select a download folder in Preferences.");
        let staging = tempfile::Builder::new()
            .prefix(".torrentcat-youtube-")
            .tempdir_in(&folder)?;

        let mut command = Command::new(config.executable);
        command
            .args([
                "--ignore-config",
                "--no-plugin-dirs",
                "--no-playlist",
                "--no-cache-dir",
                "--no-simulate",
                "--progress",
                "--newline",
                "--restrict-filenames",
                "--merge-output-format",
                "mp4/mkv",
                "--output",
                "%(title).120B [%(id)s].%(ext)s",
                "--progress-template",
                "download:PROGRESS:%(progress._percent_str)s",
                "--print",
                "after_move:FILE:%(filepath)j",
                "--js-runtimes",
            ])
            .arg(format!("node:{}", config.node.display()))
            .arg("--ffmpeg-location")
            .arg(ffmpeg)
            .arg("--")
            .arg(url)
            .current_dir(staging.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Keep FFmpeg in the same process group so cancellation stops both tools.
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
        if *self.cancel.borrow() {
            return Ok(None);
        }
        let mut child = command.spawn().context("Could not start yt-dlp.")?;
        let mut process_group = ProcessGroup(child.id());
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let read_errors = async {
            let mut message = Vec::new();
            (&mut stderr).take(4096).read_to_end(&mut message).await?;
            tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await?;
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&message).trim().to_owned())
        };
        let read_progress = async {
            let mut lines = BufReader::new(stdout).lines();
            let mut file = None;
            while let Some(line) = lines.next_line().await? {
                if let Some(percent) = progress_percent(&line) {
                    progress(percent);
                } else if let Some(path) = line.strip_prefix("FILE:") {
                    file = serde_json::from_str::<PathBuf>(path).ok();
                }
            }
            Ok::<_, std::io::Error>(file)
        };
        let output = tokio::select! {
            biased;
            _ = self.cancel.changed() => None,
            result = tokio::time::timeout(Duration::from_secs(3600), async {
                // A descendant can inherit either pipe. Keep both drains inside
                // the cancellation window and reap the group leader last.
                let (file, errors) = tokio::try_join!(read_progress, read_errors)?;
                Ok::<_, std::io::Error>((child.wait().await?, file, errors))
            }) => Some(result),
        };
        let (status, file, errors) = match output {
            Some(Ok(Ok(result))) => {
                process_group.0 = None;
                result
            }
            failed => {
                drop(process_group);
                let _ = child.wait().await;
                match failed {
                    None => return Ok(None),
                    Some(Err(_)) => bail!("YouTube download timed out."),
                    Some(Ok(Err(error))) => return Err(error.into()),
                    Some(Ok(Ok(_))) => unreachable!(),
                }
            }
        };
        ensure!(status.success(), "YouTube download failed. {errors}");

        let file = staging
            .path()
            .join(file.context("The downloader did not report a video file.")?);
        let file = tokio::fs::canonicalize(file).await?;
        ensure!(
            file.parent() == Some(staging.path())
                && file.is_file()
                && matches!(
                    file.extension().and_then(|ext| ext.to_str()),
                    Some("mp4" | "mkv" | "webm")
                ),
            "The downloader did not produce a supported video file."
        );
        if *self.cancel.borrow() {
            return Ok(None);
        }
        let saved = publish_file(&file, &folder)?;
        let name = saved.file_name().unwrap().to_string_lossy().into_owned();
        *self.owner.last_file.lock().unwrap() = Some(saved);
        Ok(Some(name))
    }
}

fn progress_percent(line: &str) -> Option<u8> {
    let percent = line
        .strip_prefix("PROGRESS:")?
        .trim()
        .strip_suffix('%')?
        .parse::<f32>()
        .ok()?;
    percent.is_finite().then(|| percent.clamp(0.0, 99.0) as u8)
}

fn publish_file(source: &Path, folder: &Path) -> Result<PathBuf> {
    let stem = source.file_stem().unwrap().to_string_lossy();
    let ext = source.extension().unwrap().to_string_lossy();
    let from = CString::new(source.as_os_str().as_bytes())?;
    for n in 1..=100 {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let destination = folder.join(name);
        let to = CString::new(destination.as_os_str().as_bytes())?;
        // The finished video and its destination are on the same volume.
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } == 0 {
            return Ok(destination);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::AlreadyExists {
            return Err(error).context("Could not save the finished video.");
        }
    }
    bail!("Too many videos already use this filename.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a local YouTube configuration and a public test video"]
    async fn download_video_smoke() -> Result<()> {
        let profile = PathBuf::from(std::env::var("TORRENTCAT_TEST_VIDEO_PROFILE")?);
        let address = std::env::var("TORRENTCAT_TEST_VIDEO_URL")?;
        let folder = tempfile::tempdir()?;
        let downloads = Downloads::default();
        let name = tokio::time::timeout(
            Duration::from_secs(120),
            downloads.begin()?.download(
                &profile,
                folder.path(),
                &address,
                crate::jobs::tool("ffmpeg"),
                |_| {},
            ),
        )
        .await??
        .context("Cancelled")?;
        let video = folder.path().join(name);
        let probe = Command::new(crate::jobs::tool("ffprobe").context("Install ffprobe")?)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height:format=duration",
                "-of",
                "json",
            ])
            .arg(&video)
            .output()
            .await?;
        ensure!(probe.status.success(), "Could not probe video");
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        ensure!(
            info["streams"][0]["width"].as_u64().unwrap_or(0) > 0,
            "No video stream"
        );
        ensure!(
            info["format"]["duration"]
                .as_str()
                .context("Missing duration")?
                .parse::<f64>()?
                > 0.0,
            "Empty video"
        );
        println!("Downloaded {} bytes, {info}", video.metadata()?.len());
        assert_eq!(folder.path().read_dir()?.count(), 1);
        Ok(())
    }

    #[test]
    fn only_accepts_single_youtube_video_links() {
        let expected = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
        for address in [
            "https://youtu.be/jNQXAC9IVRw?si=ignored",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=ignored",
            "https://m.youtube.com/shorts/jNQXAC9IVRw",
        ] {
            assert_eq!(video_url(address).unwrap(), expected);
        }
        for address in [
            "https://youtube.com.example.org/watch?v=jNQXAC9IVRw",
            "https://youtube.com/playlist?list=playlist",
            "https://youtu.be/../../anything",
            "https://user@youtu.be/jNQXAC9IVRw",
        ] {
            assert!(video_url(address).is_err());
        }
    }

    #[tokio::test]
    async fn download_requires_a_flag_in_its_own_profile() {
        let enabled_profile = tempfile::tempdir().unwrap();
        let disabled_profile = tempfile::tempdir().unwrap();
        std::fs::write(enabled_profile.path().join(FLAG), "{}").unwrap();
        assert!(enabled(enabled_profile.path()));
        assert!(!enabled(disabled_profile.path()));
        let error = Downloads::default()
            .begin()
            .unwrap()
            .download(
                disabled_profile.path(),
                disabled_profile.path(),
                "invalid",
                None,
                |_| {},
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("disabled"));
    }

    #[tokio::test]
    async fn cancellation_before_setup_prevents_launch_and_releases_the_slot() {
        let downloads = Downloads::default();
        let active = downloads.begin().unwrap();
        assert!(downloads.begin().is_err());
        downloads.cancel();
        let unused = Path::new("unused");
        assert_eq!(
            active
                .download(unused, unused, "invalid", None, |_| {})
                .await
                .unwrap(),
            None
        );
        assert!(downloads.begin().is_ok());
    }

    #[test]
    fn finishing_a_download_does_not_overwrite_an_existing_file() {
        let folder = tempfile::tempdir().unwrap();
        let staged = folder.path().join("staged");
        std::fs::create_dir(&staged).unwrap();
        let original = folder.path().join("video.mp4");
        std::fs::write(&original, b"existing").unwrap();
        let new = staged.join("video.mp4");
        std::fs::write(&new, b"downloaded").unwrap();
        let saved = publish_file(&new, folder.path()).unwrap();
        assert_eq!(saved.file_name().unwrap(), "video (2).mp4");
        assert_eq!(std::fs::read(saved).unwrap(), b"downloaded");
        assert_eq!(std::fs::read(original).unwrap(), b"existing");
    }

    #[tokio::test]
    async fn publishes_a_completed_download_and_cleans_up_a_cancelled_one() {
        use std::os::unix::fs::PermissionsExt;
        let ffmpeg = || Some(PathBuf::from("/bin/sh"));
        let profile = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let executable = profile.path().join("yt-dlp");
        let downloads = Downloads::default();
        std::fs::write(
            profile.path().join(FLAG),
            serde_json::json!({"executable": &executable, "node": "/bin/sh"}).to_string(),
        )
        .unwrap();
        let install_fixture = |script: &str| {
            std::fs::write(&executable, script).unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        install_fixture(
            "#!/bin/sh\nprintf 'PROGRESS: 42.5%%\n'\nprintf video > clip.mp4\nprintf 'FILE:\"clip.mp4\"\n'\n",
        );
        let url = "https://youtu.be/jNQXAC9IVRw";
        let observed = std::cell::Cell::new(None);
        let finished = downloads
            .begin()
            .unwrap()
            .download(profile.path(), folder.path(), url, ffmpeg(), |percent| {
                observed.set(Some(percent));
            })
            .await
            .unwrap();
        assert_eq!(observed.get(), Some(42));
        assert_eq!(finished.as_deref(), Some("clip.mp4"));
        assert_eq!(
            std::fs::read(folder.path().join("clip.mp4")).unwrap(),
            b"video"
        );

        install_fixture(
            "#!/bin/sh\nprintf partial > clip.mp4.part\nprintf 'PROGRESS: 10%%\n'\nsleep 60\n",
        );
        let cancelled = downloads
            .begin()
            .unwrap()
            .download(profile.path(), folder.path(), url, ffmpeg(), |_| {
                downloads.cancel()
            })
            .await
            .unwrap();
        assert_eq!(cancelled, None);
        // The leader exits, leaving only a descendant holding stderr open.
        install_fixture("#!/bin/sh\nsleep 30 >/dev/null &\nprintf 'PROGRESS: 50%%\n'\n");
        let (ready, mut started) = watch::channel(false);
        let job = downloads.begin().unwrap().download(
            profile.path(),
            folder.path(),
            url,
            ffmpeg(),
            |_| {
                ready.send_replace(true);
            },
        );
        let shutdown = async {
            started.changed().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            downloads.shutdown().await.unwrap();
            assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(job, shutdown)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), None);
        assert!(downloads.begin().is_err());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }
}
