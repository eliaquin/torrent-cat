mod api;
mod checkpoint;
mod cues;
mod pipeline;
mod speech;
mod voice;
pub use pipeline::Profile;

use crate::{AppState, core::Core, jobs, media::Source};
use anyhow::{Context, Result, ensure};
use security_framework::passwords;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
use tauri::{State, ipc::Channel};
use tokio::sync::oneshot;
use uuid::Uuid;

pub(crate) const ASTRA_MODEL: &str = "gpt-6.3-astra";
const SERVICE: &str = "com.eliaquin.torrentcat.next.openai";
const ACCOUNT: &str = "OpenAI API key";
const NOT_FOUND: i32 = -25300; // errSecItemNotFound

fn key() -> Result<Option<String>> {
    match passwords::get_generic_password(SERVICE, ACCOUNT) {
        Ok(bytes) => Ok(Some(
            String::from_utf8(bytes).context("Invalid Keychain entry")?,
        )),
        Err(e) if e.code() == NOT_FOUND => Ok(None),
        Err(_) => anyhow::bail!("Could not read the OpenAI key from Keychain"),
    }
}

// Only the presence of a key can be read through IPC.
#[tauri::command]
pub async fn openai_key(value: Option<String>, remove: bool) -> crate::Cmd<bool> {
    tokio::task::spawn_blocking(move || -> Result<bool> {
        if remove {
            if let Err(e) = passwords::delete_generic_password(SERVICE, ACCOUNT) {
                ensure!(e.code() == NOT_FOUND, "Could not remove the OpenAI key");
            }
            return Ok(false);
        }
        if let Some(value) = value {
            let value = value.trim();
            ensure!(
                value.starts_with("sk-") && value.bytes().all(|b| b.is_ascii_graphic()),
                "Enter an OpenAI API key starting with sk-"
            );
            passwords::set_generic_password(SERVICE, ACCOUNT, value.as_bytes())
                .context("Could not save the OpenAI key in Keychain")?;
            return Ok(true);
        }
        Ok(key()?.is_some())
    })
    .await
    .map_err(crate::err)?
    .map_err(crate::err)
}

#[derive(Default)]
pub struct Task(Mutex<Option<(Uuid, oneshot::Sender<()>)>>);

#[tauri::command]
pub fn cancel_translation(s: State<'_, AppState>, token: Uuid) {
    s.translation.cancel(token);
}

impl Task {
    fn begin(&self, token: Uuid) -> crate::Cmd<oneshot::Receiver<()>> {
        let (tx, rx) = oneshot::channel();
        let mut current = self.0.lock().unwrap();
        if current.is_some() {
            return Err("Another translation is running".into());
        }
        *current = Some((token, tx));
        Ok(rx)
    }
    fn cancel(&self, token: Uuid) {
        let mut current = self.0.lock().unwrap();
        if current.as_ref().is_some_and(|(id, _)| *id == token) {
            current.take(); // dropping the sender wakes the cancelled task
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Input {
    Audio { stream: usize },
    Embedded { stream: usize },
    File { path: String },
}

#[derive(Deserialize)]
pub struct Request {
    id: usize,
    index: usize,
    language: String,
    #[serde(default)]
    profile: Option<Profile>,
    expected: Option<Progress>,
    source: Input,
    token: Uuid,
}

#[derive(Serialize)]
pub struct Track {
    name: String,
    label: String,
    url: String,
    #[serde(flatten)]
    report: pipeline::Report,
}

// Both newly generated and previously saved filenames begin with the target language.
fn language_label(name: &str) -> &str {
    let language = name.split(" · ").next().unwrap_or(name).trim();
    let base = language.split([' ', '(', '-', '_']).next().unwrap_or("");
    match base.to_lowercase().as_str() {
        "spanish" | "español" | "espanol" | "castellano" | "es" | "spa" => "Español",
        _ => language,
    }
}

async fn track(core: &Core, path: PathBuf, name: String) -> Track {
    Track {
        report: pipeline::Report::default(),
        label: language_label(&name).to_owned(),
        name,
        url: core
            .media
            .grant(Source::Local(path, "text/vtt; charset=utf-8".into()))
            .await,
    }
}

fn directory(core: &Core, id: usize, index: usize) -> Result<PathBuf> {
    // File timestamps can change when a torrent is reopened or rechecked.
    let hash = core
        .api
        .api_torrent_details(librqbit::api::TorrentIdOrHash::Id(id))?
        .info_hash;
    Ok(core
        .directory
        .join("translations")
        .join(format!("{hash}-{index}")))
}

async fn subtitle_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut list = match tokio::fs::read_dir(dir).await {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut files = Vec::new();
    while let Some(entry) = list.next_entry().await? {
        let path = entry.path();
        if entry.file_type().await?.is_file() && path.extension().is_some_and(|v| v == "vtt") {
            files.push(path);
        }
    }
    Ok(files)
}

async fn import_legacy(root: &Path, path: &Path, dir: &Path) -> Result<()> {
    let legacy = root.join(jobs::cache_key(path, "v1").await?);
    for source in subtitle_files(&legacy).await? {
        let target = dir.join(source.file_name().context("Missing subtitle filename")?);
        if target.exists() {
            continue;
        }
        tokio::fs::create_dir_all(dir).await?;
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        tokio::fs::copy(source, temp.path()).await?;
        if let Err(e) = temp.persist_noclobber(target)
            && e.error.kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(e.error.into());
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn saved_translations(
    s: State<'_, AppState>,
    id: usize,
    index: usize,
) -> crate::Cmd<Vec<Track>> {
    list_translations(&s.core, id, index)
        .await
        .map_err(crate::err)
}

async fn list_translations(core: &Core, id: usize, index: usize) -> Result<Vec<Track>> {
    let path = core.file_path(id, index, true)?;
    let dir = directory(core, id, index)?;
    import_legacy(&core.directory.join("translations"), &path, &dir).await?;
    let mut saved = vec![];
    for path in subtitle_files(&dir).await? {
        if let Some(name) = path.file_stem().and_then(|v| v.to_str()).map(str::to_owned) {
            saved.push(track(core, path, name).await);
        }
    }
    saved.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(saved)
}

#[derive(Serialize, Deserialize)]
pub struct Progress {
    transcript: String,
    analyzed: bool,
    alternate: Option<Profile>,
}

#[tauri::command]
pub async fn transcript_status(
    s: State<'_, AppState>,
    id: usize,
    index: usize,
    stream: usize,
    language: String,
    profile: Profile,
) -> crate::Cmd<Progress> {
    let dir = directory(&s.core, id, index).map_err(crate::err)?;
    let path = s.core.file_path(id, index, true).map_err(crate::err)?;
    let prefs = s.core.profile.lock().await.prefs.clone();
    let saved = speech::checkpoint(&dir, &path, stream, &prefs.transcription_model)
        .await
        .map_err(crate::err)?
        .load::<speech::Transcript>()
        .await
        .map_err(crate::err)?;
    let mut progress = Progress {
        transcript: saved.status().into(),
        analyzed: false,
        alternate: None,
    };
    if let Some(cues) = saved.completed_cues() {
        let cache = |p| {
            pipeline::checkpoint(&dir, cues, language.trim(), &prefs.translation_model, p)
                .map_err(crate::err)
        };
        progress.analyzed = pipeline::analyzed(&cache(profile)?, cues.len())
            .await
            .map_err(crate::err)?;
        // Older versions didn't remember a per-video profile. Offer the saved
        // guide without changing the user's selected processing profile.
        if !progress.analyzed {
            for other in [Profile::Quality, Profile::Balanced, Profile::Economy] {
                if other != profile
                    && matches!(
                        pipeline::analyzed(&cache(other)?, cues.len()).await,
                        Ok(true)
                    )
                {
                    progress.alternate = Some(other);
                    break;
                }
            }
        }
    }
    Ok(progress)
}

#[tauri::command]
pub async fn translate_subtitles(
    s: State<'_, AppState>,
    request: Request,
    progress: Channel<String>,
) -> crate::Cmd<Track> {
    let token = request.token;
    let rx = s.translation.begin(token)?;
    let result = tokio::select! {
        biased;
        _ = rx => Err("Translation cancelled".into()),
        result = generate(&s.core, request, progress) => result.map_err(crate::err),
    };
    cancel_translation(s, token);
    result
}

fn check_media(probe: &Value, source: &Input, max_minutes: u32) -> Result<f64> {
    let duration = probe["format"]["duration"]
        .as_str()
        .and_then(|v| v.parse::<f64>().ok())
        .context("Could not determine video duration")?;
    ensure!(
        duration.is_finite() && duration > 0.,
        "Could not determine video duration"
    );
    ensure!(
        max_minutes == 0 || duration <= f64::from(max_minutes) * 60.,
        "This video exceeds the {max_minutes}-minute limit. Change it in Preferences → Subtitles."
    );
    let streams = probe["streams"]
        .as_array()
        .context("Missing media tracks")?;
    ensure!(
        streams
            .iter()
            .any(|v| v["codec_type"] == "video" && v["disposition"]["attached_pic"] != 1),
        "Choose a video"
    );
    let (index, kind) = match source {
        Input::File { .. } => return Ok(duration),
        Input::Audio { stream } => (*stream, "audio"),
        Input::Embedded { stream } => (*stream, "subtitle"),
    };
    ensure!(
        streams
            .iter()
            .any(|v| v["index"] == index && v["codec_type"] == kind),
        "This track is unavailable"
    );
    Ok(duration)
}

async fn generate(core: &Core, req: Request, progress: Channel<String>) -> Result<Track> {
    ensure!(
        std::env::var_os("TORRENTCAT_OFFLINE").is_none(),
        "OpenAI is unavailable in offline mode"
    );
    let lang = req.language.trim();
    ensure!(
        !lang.is_empty()
            && !lang.starts_with("sk-")
            && lang.len() <= 96
            && lang
                .chars()
                .all(|c| c.is_alphanumeric() || " -_().,'’".contains(c)),
        "Enter a target language"
    );
    let dir = directory(core, req.id, req.index)?;
    let path = core.file_path(req.id, req.index, true)?;
    let probe = jobs::probe(core, req.id, req.index).await?;
    let prefs = core.profile.lock().await.prefs.clone();
    let duration = check_media(&probe, &req.source, prefs.subtitle_max_minutes)?;
    let secret = tokio::task::spawn_blocking(key)
        .await??
        .context("Add an API key in Preferences → Subtitles")?;
    let client = api::OpenAi::new(&secret, progress)?;
    let description = match &req.source {
        Input::Audio { stream } => format!("Audio {stream}"),
        Input::Embedded { stream } => format!("Subtitles {stream}"),
        Input::File { .. } => "File".into(),
    };
    let cues = match req.source {
        Input::File { path } => cues::parse(&jobs::subtitle_text(path).await?)?,
        Input::Embedded { stream } => {
            let _permit = core.jobs.acquire().await?;
            let bytes = extract(&path, stream, None).await.context(
                "Could not read text subtitles. For bitmap subtitles, select audio instead.",
            )?;
            cues::parse(std::str::from_utf8(&bytes)?)?
        }
        Input::Audio { stream } => {
            let model = &prefs.transcription_model;
            let cache = speech::checkpoint(&dir, &path, stream, model).await?;
            let tag = probe["streams"]
                .as_array()
                .and_then(|streams| streams.iter().find(|item| item["index"] == stream))
                .and_then(|track| track["tags"]["language"].as_str())
                .unwrap_or("");
            speech::Audio {
                path: &path,
                stream,
                model,
                duration,
                tag,
            }
            .run(
                core,
                &client,
                &cache,
                req.expected.as_ref().map(|p| p.transcript.as_str()),
            )
            .await?
        }
    };
    let profile = req.profile.unwrap_or(prefs.subtitle_profile);
    let cache = pipeline::checkpoint(&dir, &cues, lang, &prefs.translation_model, profile)?;
    let (text, report) = pipeline::Translator {
        model: &prefs.translation_model,
        language: lang,
        profile,
        client: &client,
        cues: &cues,
        cache: &cache,
    }
    .run(req.expected.is_some_and(|p| p.analyzed))
    .await?;
    ensure!(
        dir == directory(core, req.id, req.index)?
            && path == core.file_path(req.id, req.index, true)?,
        "Video changed during translation"
    );
    tokio::fs::create_dir_all(&dir).await?;
    let name = format!(
        "{lang} · {description} · {} · {}",
        profile.label(),
        &req.token.simple().to_string()[..8]
    );
    let target = dir.join(format!("{name}.vtt"));
    let temp = tempfile::NamedTempFile::new_in(&dir)?;
    tokio::fs::write(temp.path(), text).await?;
    tokio::fs::File::from_std(temp.reopen()?).sync_all().await?;
    temp.persist_noclobber(&target)?;
    cache.remove().await;
    let mut result = track(core, target, name).await;
    result.report = report;
    Ok(result)
}

async fn extract(
    path: &Path,
    stream: usize,
    audio_window: Option<(usize, usize)>,
) -> Result<Vec<u8>> {
    let mut args = jobs::args(&[
        "-nostdin",
        "-v",
        "error",
        "-protocol_whitelist",
        "file,pipe",
    ]);
    if let Some((start, _)) = audio_window
        && start > 0
    {
        args.extend(jobs::args(&["-ss", &start.to_string()]));
    }
    args.extend(jobs::args(&[
        "-i",
        &path.to_string_lossy(),
        "-map",
        &format!("0:{stream}"),
    ]));
    if let Some((_, length)) = audio_window {
        args.extend(jobs::args(&[
            "-t",
            &length.to_string(),
            "-af",
            "aresample=async=1:first_pts=0",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "s16le",
            "pipe:1",
        ]));
    } else {
        args.extend(jobs::args(&["-c:s", "webvtt", "-f", "webvtt", "pipe:1"]));
    }
    jobs::run("ffmpeg", args, 180).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn translation_survives_restart_and_changed_video_timestamp() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("profile");
        let video = temp.path().join("episode.mkv");
        std::fs::write(&video, vec![7u8; 4096])?;
        let core = Core::new(profile.clone(), true).await?;
        let added = core
            .create(
                video.display().to_string(),
                temp.path().join("episode.torrent").display().to_string(),
                false,
                String::new(),
                vec![],
            )
            .await?;
        let id = added["id"].as_u64().unwrap() as usize;
        let wait_for_file = |core: std::sync::Arc<Core>| async move {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while core.file_path(id, 0, true).is_err() {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
        };
        wait_for_file(core.clone()).await;
        let video = core.file_path(id, 0, true)?;
        let old_key = jobs::cache_key(&video, "v1").await?;
        let legacy = profile.join("translations").join(&old_key);
        std::fs::create_dir_all(&legacy)?;
        let content = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHola\n";
        std::fs::write(
            legacy.join("Spanish (Latin America) · Audio 1 · abc12345.vtt"),
            content,
        )?;
        let first = list_translations(&core, id, 0).await?;
        assert_eq!(first.len(), 1);
        assert_ne!(directory(&core, id, 0)?, directory(&core, id, 1)?);
        core.action(id, "pause").await?;
        core.media.shutdown().await;
        core.api.session().stop().await;
        drop(core);

        std::fs::File::options()
            .write(true)
            .open(&video)?
            .set_modified(std::time::SystemTime::UNIX_EPOCH)?;
        assert_ne!(jobs::cache_key(&video, "v1").await?, old_key);
        let restored = Core::new(profile, true).await?;
        wait_for_file(restored.clone()).await;
        let saved = list_translations(&restored, id, 0).await?;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].label, "Español");
        assert_ne!(first[0].url, saved[0].url);
        assert_eq!(reqwest::get(&saved[0].url).await?.text().await?, content);
        restored.media.shutdown().await;
        restored.api.session().stop().await;
        Ok(())
    }

    #[test]
    fn player_labels_use_the_saved_target_language() {
        for lang in ["Spanish (Latin America)", "Español latino", "es-DO", "spa"] {
            assert_eq!(
                language_label(&format!("{lang} · Audio 1 · abc12345")),
                "Español"
            );
        }
        assert_eq!(language_label("French · Subtitles 3 · abc12345"), "French");
    }

    #[test]
    fn rejects_unknown_long_and_wrong_tracks() {
        let audio = Input::Audio { stream: 1 };
        let mut probe = json!({"format":{"duration":"1800.0"},"streams":[{"index":0,"codec_type":"video"},{"index":1,"codec_type":"audio"}]});
        check_media(&probe, &audio, 30).unwrap();
        assert!(check_media(&probe, &audio, 29).is_err());
        assert!(check_media(&probe, &Input::Embedded { stream: 1 }, 0).is_err());
        probe["format"]["duration"] = json!("1800.01");
        assert!(check_media(&probe, &audio, 30).is_err());
        assert_eq!(check_media(&probe, &audio, 31).unwrap(), 1800.01);
        probe["format"]["duration"] = json!("10800");
        assert!(check_media(&probe, &audio, 0).is_ok());
        let external = Input::File {
            path: String::new(),
        };
        assert!(check_media(&probe, &external, 120).is_err());
        assert!(check_media(&probe, &external, 180).is_ok());
        for duration in ["NaN", "inf", "", "0", "-1"] {
            probe["format"]["duration"] = json!(duration);
            assert!(check_media(&probe, &audio, 0).is_err());
        }
    }

    #[tokio::test]
    async fn cancel_only_its_own_job() {
        let task = Task::default();
        let token = Uuid::new_v4();
        let mut first = task.begin(token).unwrap();
        task.cancel(Uuid::new_v4());
        assert!(matches!(
            first.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(task.begin(Uuid::new_v4()).is_err());
        task.cancel(token);
        assert!(first.await.is_err());
        assert!(task.begin(Uuid::new_v4()).is_ok());
    }

    #[test]
    fn old_profiles_have_defaults_and_no_key() {
        let prefs: crate::Preferences =
            serde_json::from_value(json!({"videoEngine":"builtin","openaiKey":"never-store"}))
                .unwrap();
        assert_eq!(prefs.subtitle_max_minutes, 30);
        assert_eq!(prefs.subtitle_profile, Profile::Balanced);
        for name in ["economy", "balanced", "quality"] {
            let parsed: crate::Preferences =
                serde_json::from_value(json!({"subtitleProfile":name})).unwrap();
            assert_eq!(
                serde_json::to_value(parsed).unwrap()["subtitleProfile"],
                name
            );
        }
        assert!(
            serde_json::from_value::<crate::Preferences>(json!({"subtitleProfile":"bad"})).is_err()
        );
        for minutes in [0, 15, 120] {
            let custom: crate::Preferences =
                serde_json::from_value(json!({"subtitleMaxMinutes":minutes})).unwrap();
            assert_eq!(
                serde_json::to_value(custom).unwrap()["subtitleMaxMinutes"],
                minutes
            );
        }
        for invalid in [json!(-1), json!(1.5), json!(null)] {
            assert!(
                serde_json::from_value::<crate::Preferences>(json!({"subtitleMaxMinutes":invalid}))
                    .is_err()
            );
        }
        assert_eq!(prefs.transcription_model, "gpt-transcribe");
        assert_eq!(prefs.translation_model, "gpt-6.3-astra");
        assert_eq!(prefs.video_engine, "builtin");
        assert!(
            !serde_json::to_string(&prefs)
                .unwrap()
                .contains("never-store")
        );
    }

    #[tokio::test]
    async fn extract_mkv_tracks_and_external_srt() -> Result<()> {
        if jobs::tool("ffmpeg").is_none() {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let sub = tmp.path().join("sub.srt");
        let file = tmp.path().join("test.mkv");
        tokio::fs::write(
            &sub,
            "1\r\n00:00:00,100 --> 00:00:00,900\r\n駅で会いましょう。\r\n\r\n2\r\n00:30:00,100 --> 00:30:00,900\r\nLater\r\n",
        )
        .await?;
        let external =
            cues::parse(&jobs::subtitle_text(sub.to_string_lossy().into_owned()).await?)?;
        jobs::run(
            "ffmpeg",
            jobs::args(&[
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=s=64x64:d=1",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-i",
                sub.to_str().unwrap(),
                "-itsoffset",
                "1800",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-map",
                "3:a",
                "-c:v",
                "mpeg4",
                "-c:a",
                "pcm_s16le",
                "-c:s",
                "ass",
                file.to_str().unwrap(),
            ]),
            20,
        )
        .await?;
        let text = extract(&file, 2, None).await?;
        let embedded = cues::parse(std::str::from_utf8(&text)?)?;
        assert_eq!(embedded[0].text, external[0].text);
        assert_eq!((embedded[0].start, embedded[0].end), (100, 900));
        assert_eq!(embedded[1].text, "Later");
        assert_eq!((embedded[1].start, embedded[1].end), (1800100, 1800900));
        let later = extract(&file, 3, Some((1800, 1))).await?;
        assert!((31900..=32100).contains(&later.len()));
        assert!(later.iter().any(|&sample| sample != 0));
        let pcm = extract(&file, 1, Some((0, 1))).await?;
        assert!((31900..=32100).contains(&pcm.len()));
        Ok(())
    }
}
