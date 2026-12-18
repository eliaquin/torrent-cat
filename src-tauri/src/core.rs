use anyhow::{Context, Result, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, Api, ListenerOptions, Session, SessionOptions,
    SessionPersistenceConfig,
    api::{ApiTorrentListOpts, TorrentIdOrHash},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Preferences {
    pub download_path: String,
    pub video_engine: String,
    pub external_player_path: String,
    pub sound_notifications: bool,
    pub completion_notifications: bool,
    pub highest_playback_priority: bool,
    pub watch_folder: String,
    pub auto_add_torrents: bool,
    pub subtitle_language: String,
    pub subtitle_max_minutes: u32,
    pub subtitle_profile: crate::translation::Profile,
    pub transcription_model: String,
    pub translation_model: String,
    pub global_trackers: Vec<String>,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            download_path: home().join("Downloads").to_string_lossy().into(),
            video_engine: "vlc".into(),
            external_player_path: "/Applications/VLC.app".into(),
            sound_notifications: true,
            completion_notifications: false,
            highest_playback_priority: true,
            watch_folder: String::new(),
            auto_add_torrents: false,
            subtitle_language: "Spanish (Latin America)".into(),
            subtitle_max_minutes: 30,
            subtitle_profile: Default::default(),
            transcription_model: "gpt-transcribe".into(),
            translation_model: crate::translation::ASTRA_MODEL.into(),
            global_trackers: vec![],
        }
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Profile {
    pub version: u32,
    pub prefs: Preferences,
    pub positions: HashMap<String, f64>,
    pub suspended_for_playback: Vec<String>,
    pub torrent_order: Vec<String>,
}
pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub struct Core {
    pub api: Api,
    pub profile: Mutex<Profile>,
    pub directory: PathBuf,
    pub media: crate::media::Media,
    pub jobs: tokio::sync::Semaphore,
    pub preview_jobs: tokio::sync::Semaphore,
    pub(crate) playback_transition: Mutex<()>,
}
impl Core {
    pub async fn new(directory: PathBuf, offline: bool) -> Result<Arc<Self>> {
        tokio::fs::create_dir_all(&directory).await?;
        let profile: Profile = match tokio::fs::read(directory.join("profile.json")).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .context("Profile is damaged; restore profile.json.bak before starting")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Profile {
                version: 1,
                ..Default::default()
            },
            Err(e) => return Err(e.into()),
        };
        let cache_root = directory.clone();
        let downloads = PathBuf::from(&profile.prefs.download_path);
        tokio::task::spawn_blocking(move || crate::cache::clean(&cache_root, &downloads)).await?;
        let mut opts = SessionOptions {
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(directory.join("engine")),
            }),
            fastresume: false,
            listen: Some(ListenerOptions {
                listen_addr: if offline {
                    "127.0.0.1:0".parse()?
                } else {
                    "[::]:0".parse()?
                },
                enable_upnp_port_forwarding: !offline,
                ..Default::default()
            }),
            client_name_and_version: Some(concat!("TorrentCat/", env!("CARGO_PKG_VERSION")).into()),
            ..Default::default()
        };
        if offline {
            opts.dht = None;
            opts.disable_trackers = true;
            opts.disable_local_service_discovery = true;
        }
        // Keep DHT persistence in this application's profile as well.
        if let Some(dht) = opts.dht.as_mut() {
            dht.persistence = None;
        }
        let session =
            Session::new_with_opts(PathBuf::from(&profile.prefs.download_path), opts).await?;
        let api = Api::new(session, None);
        let media = crate::media::Media::start(api.clone()).await?;
        let core = Arc::new(Self {
            api,
            profile: Mutex::new(profile),
            directory,
            media,
            jobs: tokio::sync::Semaphore::new(2),
            preview_jobs: tokio::sync::Semaphore::new(1),
            playback_transition: Mutex::new(()),
        });
        core.initialize_torrent_order().await?;
        if let Err(error) = core.restore_playback_transfers().await {
            eprintln!("Unable to restore transfers after playback: {error}");
        }
        Ok(core)
    }
    pub async fn save(&self, profile: &Profile) -> Result<()> {
        atomic_json(&self.directory.join("profile.json"), profile).await
    }
    pub async fn save_position(&self, key: String, position: f64) -> Result<()> {
        anyhow::ensure!(position.is_finite() && position >= 0.0, "Invalid position");
        let mut profile = self.profile.lock().await;
        if profile.positions.get(&key) == Some(&position) {
            return Ok(());
        }
        let mut next = profile.clone();
        next.positions.insert(key, position);
        self.save(&next).await?;
        *profile = next;
        Ok(())
    }
    async fn initialize_torrent_order(&self) -> Result<()> {
        let mut torrents = self.api.api_torrent_list().torrents;
        // Older profiles have no insertion history. Seed a stable order from
        // persisted engine IDs, then keep future ordering by info hash.
        torrents.sort_by_key(|t| std::cmp::Reverse(t.id));
        let mut profile = self.profile.lock().await;
        let mut next = profile.clone();
        let mut unranked: HashSet<_> = torrents.iter().map(|t| t.info_hash.as_str()).collect();
        // Removing each known hash once also discards stale and duplicate entries.
        next.torrent_order
            .retain(|hash| unranked.remove(hash.as_str()));
        let missing: Vec<_> = torrents
            .iter()
            .filter(|t| unranked.contains(t.info_hash.as_str()))
            .map(|t| t.info_hash.clone())
            .collect();
        next.torrent_order.splice(0..0, missing);
        if next.torrent_order != profile.torrent_order {
            self.save(&next).await?;
            *profile = next;
        }
        Ok(())
    }
    async fn record_added(&self, hash: &str) -> Result<()> {
        let mut profile = self.profile.lock().await;
        if !profile.torrent_order.iter().any(|h| h == hash) {
            let mut next = profile.clone();
            next.torrent_order.insert(0, hash.into());
            self.save(&next).await?;
            *profile = next;
        }
        Ok(())
    }
    pub async fn snapshot(&self) -> Result<Value> {
        let mut list = self
            .api
            .api_torrent_list_ext(ApiTorrentListOpts { with_stats: true });
        for torrent in &mut list.torrents {
            if let Some(id) = torrent.id
                && let Ok(details) = self.api.api_torrent_details(TorrentIdOrHash::Id(id))
            {
                torrent.files = details.files;
            }
        }
        let profile = self.profile.lock().await.clone();
        let ranks: HashMap<_, _> = profile
            .torrent_order
            .iter()
            .enumerate()
            .map(|(rank, hash)| (hash.as_str(), rank))
            .collect();
        list.torrents.sort_by(|a, b| {
            ranks
                .get(a.info_hash.as_str())
                .unwrap_or(&usize::MAX)
                .cmp(ranks.get(b.info_hash.as_str()).unwrap_or(&usize::MAX))
                .then_with(|| b.id.cmp(&a.id))
                .then_with(|| a.info_hash.cmp(&b.info_hash))
        });
        Ok(json!({
            "torrents": list.torrents,
            "profile": profile,
            "tools": crate::jobs::tools(),
            "youtubeDownload": crate::youtube::enabled(&self.directory),
            "downloadPathExists": Path::new(&profile.prefs.download_path).is_dir(),
            "version": env!("CARGO_PKG_VERSION"),
        }))
    }
    pub async fn add(
        &self,
        address: String,
        output: Option<String>,
        paused: bool,
        reuse: bool,
    ) -> Result<Value> {
        let prefs = self.profile.lock().await.prefs.clone();
        let address = normalize_address(&address)?;
        let source = if Path::new(&address).is_absolute() {
            AddTorrent::TorrentFileBytes(read_torrent_metadata(Path::new(&address)).await?.into())
        } else {
            AddTorrent::Url(address.into())
        };
        let target = output.unwrap_or(prefs.download_path);
        if !Path::new(&target).is_dir() {
            bail!("Download folder is unavailable. Choose an existing folder in Preferences.");
        }
        let preview = tokio::time::timeout(
            std::time::Duration::from_secs(90),
            self.api.session().add_torrent(
                source,
                Some(AddTorrentOptions {
                    list_only: true,
                    trackers: Some(prefs.global_trackers.clone()),
                    ..Default::default()
                }),
            ),
        )
        .await
        .context(
            "No torrent metadata received within 90 seconds. Check the link and available peers.",
        )??;
        let preview = match preview {
            librqbit::AddTorrentResponse::ListOnly(p) => p,
            librqbit::AddTorrentResponse::AlreadyManaged(id, _)
            | librqbit::AddTorrentResponse::Added(id, _) => {
                self.record_added(
                    &self
                        .api
                        .api_torrent_details(TorrentIdOrHash::Id(id))?
                        .info_hash,
                )
                .await?;
                return Ok(
                    json!({"id":id,"details":self.api.api_torrent_details(TorrentIdOrHash::Id(id))?}),
                );
            }
        };
        let mut target = PathBuf::from(target);
        if preview.info.info().files.is_some() {
            let name = preview
                .info
                .name()
                .context("Multi-file torrent has no name")?;
            let name_path = Path::new(name.as_ref());
            if name_path.components().count() != 1
                || !matches!(
                    name_path.components().next(),
                    Some(std::path::Component::Normal(_))
                )
            {
                bail!("Invalid torrent folder name");
            }
            target.push(name_path);
        }
        let response = self
            .api
            .api_add_torrent(
                AddTorrent::TorrentFileBytes(preview.torrent_bytes),
                Some(AddTorrentOptions {
                    output_folder: Some(target.to_string_lossy().into()),
                    paused,
                    overwrite: reuse,
                    trackers: Some(prefs.global_trackers),
                    initial_peers: Some(preview.seen_peers),
                    ..Default::default()
                }),
            )
            .await?;
        self.record_added(&response.details.info_hash).await?;
        Ok(serde_json::to_value(response)?)
    }
    pub async fn repair_metadata(&self, id: usize, path: PathBuf) -> Result<()> {
        let _transition = self.playback_transition.lock().await;
        let bytes = read_torrent_metadata(&path).await?;
        self.api.session().repair_metadata(id, bytes.into()).await
    }

    pub async fn action(&self, id: usize, action: &str) -> Result<()> {
        let _transition = self.playback_transition.lock().await;
        let key = TorrentIdOrHash::Id(id);
        let hash = self.api.api_torrent_details(key)?.info_hash;
        // A user's explicit transfer action overrides automatic restoration.
        let mut profile = self.profile.lock().await;
        if profile.suspended_for_playback.iter().any(|h| h == &hash) {
            let mut next = profile.clone();
            next.suspended_for_playback.retain(|h| h != &hash);
            self.save(&next).await?;
            *profile = next;
        }
        drop(profile);
        if matches!(action, "remove" | "delete" | "pause" | "recheck") {
            self.media.revoke_torrent(id).await;
        }
        match action {
            "pause" => {
                self.api.api_torrent_action_pause(key).await?;
            }
            "recheck" => {
                let handle = self.api.session().get(key).context("Unknown torrent")?;
                self.api.session().recheck(&handle).await?;
            }
            "resume" => {
                if !matches!(
                    self.api.api_stats_v1(key)?.state,
                    librqbit::TorrentStatsState::Live
                ) {
                    self.api.api_torrent_action_start(key).await?;
                }
            }
            "remove" => {
                self.api.api_torrent_action_forget(key).await?;
            }
            "delete" => {
                self.api.api_torrent_action_delete(key).await?;
            }
            _ => bail!("Unknown torrent action"),
        }
        if matches!(action, "remove" | "delete") {
            let mut profile = self.profile.lock().await;
            let mut next = profile.clone();
            next.torrent_order.retain(|h| h != &hash);
            self.save(&next).await?;
            *profile = next;
        }
        Ok(())
    }
    pub fn file_path(&self, id: usize, index: usize, complete: bool) -> Result<PathBuf> {
        let details = self.api.api_torrent_details(TorrentIdOrHash::Id(id))?;
        let files = details.files.context("Torrent metadata not ready")?;
        let file = files.get(index).context("Unknown file")?;
        if complete {
            let stats = self.api.api_stats_v1(TorrentIdOrHash::Id(id))?;
            if stats.file_progress.get(index).copied().unwrap_or(0) < file.length {
                bail!("This operation is available when the file finishes downloading.");
            }
        }
        let root = PathBuf::from(details.output_folder).canonicalize()?;
        let path = root.join(&file.name).canonicalize()?;
        if !path.starts_with(&root) {
            bail!("File is outside the torrent folder");
        }
        Ok(path)
    }
    pub async fn create(
        &self,
        path: String,
        destination: String,
        private: bool,
        comment: String,
        trackers: Vec<String>,
    ) -> Result<Value> {
        let source = PathBuf::from(path).canonicalize()?;
        let output = if source.is_dir() {
            source.clone()
        } else {
            source.parent().context("Missing parent folder")?.to_owned()
        };
        let task_source = source.clone();
        let _permit = self.jobs.acquire().await?;
        let bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            use lava_torrent::{bencode::BencodeElem, torrent::v1::TorrentBuilder};
            let mut builder = TorrentBuilder::new(task_source, 1_048_576)
                .set_privacy(private)
                .set_num_threads(2);
            if !trackers.is_empty() {
                builder = builder.set_announce_list(vec![trackers]);
            }
            let mut torrent = builder.build()?;
            if !comment.is_empty() {
                torrent
                    .extra_fields
                    .get_or_insert_with(Default::default)
                    .insert("comment".into(), BencodeElem::String(comment));
            }
            let mut bytes = Vec::new();
            torrent.write_into(&mut bytes)?;
            Ok(bytes)
        })
        .await??;
        let mut file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(destination)
            .await
            .context("Choose a new .torrent filename (existing files are not overwritten)")?;
        use tokio::io::AsyncWriteExt;
        file.write_all(&bytes).await?;
        file.sync_all().await?;
        let response = self
            .api
            .api_add_torrent(
                AddTorrent::TorrentFileBytes(bytes.into()),
                Some(AddTorrentOptions {
                    output_folder: Some(output.to_string_lossy().into()),
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await?;
        self.record_added(&response.details.info_hash).await?;
        Ok(serde_json::to_value(response)?)
    }
}

async fn read_torrent_metadata(path: &Path) -> Result<Vec<u8>> {
    read_regular_file(path, 32 * 1024 * 1024, "Torrent metadata").await
}

pub(crate) async fn read_regular_file(path: &Path, limit: u64, label: &str) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "macos")]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).await?;
    let meta = file.metadata().await?;
    anyhow::ensure!(meta.is_file(), "{label} must be a regular file");
    anyhow::ensure!(meta.len() <= limit, "{label} is too large");
    // A file may grow after the metadata check. Bound the read on the same handle.
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).await?;
    anyhow::ensure!(bytes.len() as u64 <= limit, "{label} is too large");
    Ok(bytes)
}

async fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> Result<()> {
        use std::io::Write;
        use tempfile::NamedTempFile;
        let dir = path.parent().context("Missing profile directory")?;
        let mut next = NamedTempFile::new_in(dir)?;
        next.write_all(&bytes)?;
        next.as_file().sync_all()?;

        // Publish each complete file by rename. A failed copy must leave the
        // previous backup intact, and all unpublished files are removed on drop.
        match std::fs::File::open(&path) {
            Ok(mut previous) => {
                let mut backup = NamedTempFile::new_in(dir)?;
                std::io::copy(&mut previous, &mut backup)?;
                backup.as_file().sync_all()?;
                backup.persist(path.with_extension("json.bak"))?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        next.persist(path)?;
        Ok(())
    })
    .await?
}
pub fn normalize_address(value: &str) -> Result<String> {
    let mut s = value.trim().to_owned();
    if s.starts_with("https://instant.io/#")
        || s.starts_with("http://instant.io/#")
        || s.starts_with("instant.io/#")
    {
        s = s.split_once('#').unwrap().1.to_owned();
    }
    if s.starts_with("stream-magnet:") {
        s = s.replacen("stream-magnet:", "magnet:", 1);
    }
    if (s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit()))
        || (s.len() == 32
            && s.chars()
                .all(|c| c.is_ascii_alphabetic() || ('2'..='7').contains(&c)))
    {
        s = format!("magnet:?xt=urn:btih:{s}");
    }
    if Path::new(&s).is_absolute() && s.to_lowercase().ends_with(".torrent") {
        return Ok(s);
    }
    let url = url::Url::parse(&s).context("Enter a magnet link, torrent URL or .torrent file")?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Ok(s),
        "magnet"
            if url
                .query_pairs()
                .any(|(k, v)| k == "xt" && v.starts_with("urn:btih:")) =>
        {
            Ok(s)
        }
        _ => bail!("Enter a valid magnet link, torrent URL or info hash"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inputs() {
        let hash = "0123456789012345678901234567890123456789";
        assert!(normalize_address(hash).unwrap().starts_with("magnet:"));
        assert_eq!(
            normalize_address(&format!("https://instant.io/#{hash}")).unwrap(),
            format!("magnet:?xt=urn:btih:{hash}")
        );
        for s in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "magnet:?dn=x",
        ] {
            assert!(normalize_address(s).is_err());
        }
    }
    #[tokio::test]
    async fn bounded_file_reads_reject_directories_and_oversized_files() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("test.srt");
        std::fs::write(&path, b"1234").unwrap();
        assert_eq!(
            read_regular_file(&path, 4, "Subtitle").await.unwrap(),
            b"1234"
        );
        assert!(read_regular_file(&path, 3, "Subtitle").await.is_err());
        assert!(read_regular_file(d.path(), 4, "Subtitle").await.is_err());
    }

    #[tokio::test]
    async fn failed_position_save_preserves_profile_and_leaves_no_temporary_files() {
        let d = tempfile::tempdir().unwrap();
        let core = Core::new(d.path().into(), true).await.unwrap();
        core.save_position("movie:0".into(), 10.0).await.unwrap();
        let path = d.path().join("profile.json");
        let before = std::fs::read(&path).unwrap();
        // Force the backup rename to fail even when tests run as root.
        std::fs::create_dir(path.with_extension("json.bak")).unwrap();
        let count = || std::fs::read_dir(d.path()).unwrap().count();
        let expected = count();
        core.save_position("movie:0".into(), 10.0).await.unwrap();
        assert!(core.save_position("movie:0".into(), 20.0).await.is_err());
        assert_eq!(core.profile.lock().await.positions["movie:0"], 10.0);
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert_eq!(count(), expected);
        core.media.shutdown().await;
        core.api.session().stop().await;
    }

    #[tokio::test]
    async fn atomic_profile_backup() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("profile.json");
        atomic_json(&p, &json!({"v":1})).await.unwrap();
        atomic_json(&p, &json!({"v":2})).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(
                &tokio::fs::read(p.with_extension("json.bak")).await.unwrap()
            )
            .unwrap()["v"],
            1
        );
    }
}
