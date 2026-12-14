//! Reclaim generated media only at startup, before any playback grants or jobs.
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;

fn lifetime(dir: &str, name: &str) -> Option<Duration> {
    let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let uuid = |s: &str| {
        uuid::Uuid::parse_str(s).is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == s)
    };
    match dir {
        "posters" if hash(name.strip_suffix(".jpg")?) => Some(30 * DAY),
        "subtitles" if uuid(name.strip_suffix(".vtt")?) => Some(DAY),
        "media-cache" => {
            if let Some(stem) = name.strip_suffix(".partial.mp4") {
                let (key, id) = stem.split_once('-')?;
                (hash(key) && uuid(id)).then_some(DAY)
            } else {
                hash(name.strip_suffix(".mp4")?).then_some(30 * DAY)
            }
        }
        _ => None,
    }
}

pub fn clean(profile: &Path, downloads: &Path) {
    prune(profile, downloads, SystemTime::now(), MAX_BYTES);
}

fn prune(profile: &Path, downloads: &Path, now: SystemTime, budget: u64) {
    let mut entries = Vec::new();
    let mut bytes = 0u64;
    let downloads = downloads
        .canonicalize()
        .unwrap_or_else(|_| downloads.to_owned());
    for name in ["posters", "media-cache", "subtitles"] {
        let dir = profile.join(name);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir())
            || dir.canonicalize().is_ok_and(|path| path == downloads)
        {
            continue;
        }
        let Ok(files) = fs::read_dir(dir) else {
            continue;
        };
        for file in files.flatten() {
            let Some(ttl) = lifetime(name, &file.file_name().to_string_lossy()) else {
                continue;
            };
            // DirEntry::metadata does not follow symbolic links on macOS.
            let Ok(meta) = file.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).is_ok_and(|age| age >= ttl) {
                remove(&file.path());
            } else {
                bytes = bytes.saturating_add(meta.len());
                entries.push((modified, file.path(), meta.len()));
            }
        }
    }
    if bytes > budget {
        entries.sort_unstable();
        for (_, path, size) in entries {
            if bytes <= budget {
                break;
            }
            if remove(&path) {
                bytes -= size;
            }
        }
    }
}

fn remove(path: &Path) -> bool {
    if let Err(e) = fs::remove_file(path) {
        eprintln!("Could not remove a generated cache file: {e}");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn prunes_only_known_outputs_and_never_follows_links() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path();
        let cache = profile.join("media-cache");
        let subtitles = profile.join("subtitles");
        let downloads = profile.join("downloads");
        for dir in [&cache, &subtitles, &downloads] {
            fs::create_dir(dir).unwrap();
        }
        let key = "a".repeat(64);
        let id = uuid::Uuid::new_v4();
        let partial = cache.join(format!("{key}-{id}.partial.mp4"));
        let video = cache.join(format!("{key}.mp4"));
        let caption = subtitles.join(format!("{id}.vtt"));
        let original = cache.join("family.mp4");
        let external = downloads.join(format!("{key}.jpg"));
        let link = cache.join(format!("{}.mp4", "b".repeat(64)));
        for file in [&partial, &video, &caption, &original, &external] {
            fs::write(file, b"x").unwrap();
        }
        symlink(&downloads, profile.join("posters")).unwrap();
        symlink(&external, &link).unwrap();
        let now = SystemTime::now();
        prune(profile, &downloads, now + 2 * DAY, MAX_BYTES);
        assert!(video.exists() && !partial.exists() && !caption.exists());
        prune(profile, &downloads, now + 31 * DAY, MAX_BYTES);
        assert!(!video.exists() && original.exists() && link.is_symlink() && external.exists());
    }

    #[test]
    fn budget_removes_oldest_first_and_skips_download_directory() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("posters");
        fs::create_dir(&dir).unwrap();
        let old = dir.join(format!("{}.jpg", "a".repeat(64)));
        let new = dir.join(format!("{}.jpg", "b".repeat(64)));
        fs::write(&old, b"old").unwrap();
        fs::write(&new, b"new").unwrap();
        let now = SystemTime::now();
        fs::File::open(&old)
            .unwrap()
            .set_modified(now - DAY)
            .unwrap();
        prune(root.path(), &dir, now, 0);
        assert!(old.exists() && new.exists());
        prune(root.path(), root.path(), now, 3);
        assert!(!old.exists() && new.exists());
    }
}
