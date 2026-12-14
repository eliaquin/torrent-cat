//! Transfer priority is separate from piece selection: an incomplete playing
//! torrent can temporarily suspend other downloads while keeping seeders active.
use crate::core::Core;
use anyhow::{Context, Result};
use librqbit::{
    TorrentStatsState,
    api::{ApiTorrentListOpts, TorrentIdOrHash},
};

impl Core {
    pub async fn start_playback(&self, id: usize, index: usize) -> Result<()> {
        let _transition = self.playback_transition.lock().await;
        let details = self.api.api_torrent_details(TorrentIdOrHash::Id(id))?;
        details
            .files
            .as_ref()
            .and_then(|files| files.get(index))
            .context("Unknown media file")?;
        self.restore_playback_locked().await?;
        let playing = self.api.mgr_handle(TorrentIdOrHash::Id(id))?;
        playing.wait_until_initialized().await?;
        if matches!(playing.stats().state, TorrentStatsState::Paused) {
            self.api.session().unpause(&playing).await?;
        }
        if playing.stats().finished || !self.profile.lock().await.prefs.highest_playback_priority {
            return Ok(());
        }
        let list = self
            .api
            .api_torrent_list_ext(ApiTorrentListOpts { with_stats: true });
        let targets: Vec<_> = list
            .torrents
            .into_iter()
            .filter_map(|torrent| {
                let other = torrent.id.filter(|other| *other != id)?;
                let stats = torrent.stats?;
                (matches!(stats.state, TorrentStatsState::Live) && !stats.finished)
                    .then_some((other, torrent.info_hash))
            })
            .collect();

        // Persist the whole batch before the first pause. On restart, live
        // entries are harmless and only paused transfers need resuming.
        self.save_playback_journal(targets.iter().map(|(_, hash)| hash.clone()).collect())
            .await?;
        for (other, _) in targets {
            if let Err(error) = self
                .api
                .api_torrent_action_pause(TorrentIdOrHash::Id(other))
                .await
            {
                let _ = self.restore_playback_locked().await;
                return Err(error.into());
            }
        }
        Ok(())
    }

    pub async fn restore_playback_transfers(&self) -> Result<()> {
        let _transition = self.playback_transition.lock().await;
        self.restore_playback_locked().await
    }

    // Callers hold playback_transition. Merge into the latest profile so
    // concurrent preference and position updates are preserved.
    async fn save_playback_journal(&self, hashes: Vec<String>) -> Result<()> {
        let mut profile = self.profile.lock().await;
        if profile.suspended_for_playback != hashes {
            let mut next = profile.clone();
            next.suspended_for_playback = hashes;
            self.save(&next).await?;
            *profile = next;
        }
        Ok(())
    }

    async fn restore_playback_locked(&self) -> Result<()> {
        let hashes = self.profile.lock().await.suspended_for_playback.clone();
        if hashes.is_empty() {
            return Ok(());
        }
        let ids: std::collections::HashMap<_, _> = self
            .api
            .api_torrent_list()
            .torrents
            .into_iter()
            .filter_map(|t| Some((t.info_hash, t.id?)))
            .collect();
        let mut retry = Vec::new();
        let mut first_error = None;
        for hash in hashes {
            let Some(&id) = ids.get(&hash) else { continue };
            if let Err(error) = self.restore_transfer(id).await {
                retry.push(hash);
                first_error.get_or_insert(error);
            }
        }
        self.save_playback_journal(retry).await?;
        first_error.map_or(Ok(()), Err)
    }

    async fn restore_transfer(&self, id: usize) -> Result<()> {
        let handle = self.api.mgr_handle(TorrentIdOrHash::Id(id))?;
        // A missing-metadata entry needs explicit repair and stays paused
        // after repair. It must not prevent playback of unrelated files.
        if handle.metadata.load().is_none() {
            return Ok(());
        }
        handle.wait_until_initialized().await?;
        if matches!(handle.stats().state, TorrentStatsState::Paused) {
            self.api.session().unpause(&handle).await?;
        }
        Ok(())
    }
}
