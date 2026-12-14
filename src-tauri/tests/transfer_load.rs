//! Opt-in local benchmark. Both peers run in this test process, without the UI.
use anyhow::{Context, Result, ensure};
use librqbit::{AddTorrent, AddTorrentOptions, ListenerOptions, Session, SessionOptions};
use std::{
    fs,
    io::Write,
    num::NonZeroU32,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

const MIB: u64 = 1024 * 1024;
const FILES: usize = 4;
const SIZE: u64 = 32 * MIB;

fn usage() -> Result<(f64, libc::c_long)> {
    let mut usage = std::mem::MaybeUninit::uninit();
    // getrusage initializes the result on success. macOS reports max RSS in bytes.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        usage.assume_init()
    };
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    Ok((
        seconds(usage.ru_utime) + seconds(usage.ru_stime),
        usage.ru_maxrss,
    ))
}

async fn local_peer(root: &Path) -> Result<std::sync::Arc<Session>> {
    fs::create_dir(root)?;
    Session::new_with_opts(
        root.into(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: "127.0.0.1:0".parse()?,
                enable_upnp_port_forwarding: false,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in loopback transfer benchmark"]
async fn concurrent_downloads() -> Result<()> {
    let root = tempfile::tempdir()?;
    let sources = root.path().join("sources");
    let downloads = root.path().join("downloads");
    let seed = local_peer(&sources).await?;
    let client = local_peer(&downloads).await?;
    let mut torrents = Vec::new();
    for index in 0..FILES {
        let name = format!("payload-{index}.bin");
        let path = sources.join(&name);
        let mut file = fs::File::create(&path)?;
        for piece in 0..SIZE / MIB {
            file.write_all(&vec![(piece + index as u64) as u8; MIB as usize])?;
        }
        file.sync_all()?;
        drop(file);
        let mut bytes = Vec::new();
        lava_torrent::torrent::v1::TorrentBuilder::new(&path, 262144)
            .set_num_threads(2)
            .build()?
            .write_into(&mut bytes)?;
        let handle = seed
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes.clone().into()),
                Some(AddTorrentOptions {
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .context("Missing seed")?;
        tokio::time::timeout(Duration::from_secs(20), handle.wait_until_completed()).await??;
        torrents.push((name, bytes));
    }
    // Keep transfers overlapping even on very fast loopback devices.
    seed.ratelimits
        .set_upload_bps(NonZeroU32::new((16 * MIB) as u32));
    let mut handles = Vec::new();
    let (before, _) = usage()?;
    let start = Instant::now();
    for (name, bytes) in torrents {
        let handle = client
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes.into()),
                Some(AddTorrentOptions {
                    initial_peers: Some(vec![seed.listen_addr().context("Missing listener")?]),
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .context("Missing download")?;
        handles.push((name, handle));
    }
    let mut concurrent = 0;
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let stats: Vec<_> = handles.iter().map(|(_, h)| h.stats()).collect();
            concurrent = concurrent.max(
                stats
                    .iter()
                    .filter(|s| s.progress_bytes > 0 && !s.finished)
                    .count(),
            );
            if stats.iter().all(|s| s.finished) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let elapsed = start.elapsed().as_secs_f64();
    let (after, rss) = usage()?;
    let mut disk = 0;
    for (name, handle) in handles {
        ensure!(
            handle.stats().progress_bytes == SIZE,
            "Incorrect verified length"
        );
        let meta = fs::metadata(downloads.join(name))?;
        ensure!(meta.len() == SIZE, "Incorrect file length");
        disk += meta.blocks() * 512;
    }
    client.stop().await;
    seed.stop().await;
    println!(
        "concurrent={concurrent} verified_MiB={} elapsed_s={elapsed:.3} CPU_pct={:.1} max_RSS_MiB={:.1} allocated_download_MiB={:.1}",
        SIZE * FILES as u64 / MIB,
        100.0 * (after - before) / elapsed,
        rss as f64 / MIB as f64,
        disk as f64 / MIB as f64
    );
    ensure!(
        concurrent == FILES,
        "Did not observe all downloads concurrently"
    );
    Ok(())
}
