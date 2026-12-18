use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

// A separate key space per torrent file. Version both the algorithm and its inputs.
pub struct Checkpoint(PathBuf);
impl Checkpoint {
    pub fn new(directory: &Path, stage: &str, inputs: impl Serialize) -> Result<Self> {
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&inputs)?);
        Ok(Self(directory.join("work").join(format!(
            "{stage}-v1-{}.json",
            hex::encode(hash.finalize())
        ))))
    }
    // Only import a legacy file if its original full identity matches. Atomic
    // replacement of the new file leaves the old checkpoint intact.
    pub async fn import(&self, old: &Self) -> Result<()> {
        match tokio::fs::hard_link(&old.0, &self.0).await {
            Ok(()) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
    pub async fn load<T: DeserializeOwned + Default>(&self) -> Result<T> {
        match tokio::fs::read(&self.0).await {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Damaged subtitle progress file"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub async fn save(&self, value: &impl Serialize) -> Result<()> {
        let folder = self.0.parent().context("Missing progress folder")?;
        tokio::fs::create_dir_all(folder).await?;
        let temp = tempfile::NamedTempFile::new_in(folder)?;
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::from_std(temp.reopen()?);
        file.write_all(&serde_json::to_vec(value)?).await?;
        file.flush().await?;
        file.sync_all().await?;
        temp.persist(&self.0)?;
        Ok(())
    }
    pub async fn remove(&self) {
        let _ = tokio::fs::remove_file(&self.0).await;
    }
}
