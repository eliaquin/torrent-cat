import React, { useEffect, useState, useRef, useCallback } from "react";
import { createRoot } from "react-dom/client";
import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open, save } from "@tauri-apps/plugin-dialog";
import { readText, writeText } from "@tauri-apps/plugin-clipboard-manager";
import { addressKind } from "./address";
import { AppTabs } from "./app-tabs";
import { Settings, Create } from "./settings";
import { Button, Icon, Dialog } from "./ui";
import {
  Snapshot,
  Torrent,
  Playing,
  bytes,
  status,
  playable,
  isVideo,
  posterFileIndex,
} from "./types";
import { VlcRecommendation } from "./vlc-recommendation";
import { Player } from "./player";
import { FullName } from "./full-name";
import "./style.css";
import { playSound } from "./sound";
import { createPlaybackSelection } from "./playback-selection";
const pickTorrent = () =>
  open({
    multiple: true,
    filters: [{ name: "Torrent", extensions: ["torrent"] }],
  });
type YouTubeTransfer =
  | { state: "downloading"; progress?: number }
  | { state: "finished"; name: string };

function App() {
  const [data, setData] = useState<Snapshot | null>(null),
    [page, setPage] = useState("home"),
    [playing, setPlaying] = useState<Playing | null>(null);
  const [query, setQuery] = useState(""),
    [filter, setFilter] = useState("all"),
    [expanded, setExpanded] = useState<number | null>(null),
    [more, setMore] = useState<number | null>(null);
  const [selection, setSelection] = useState<Set<number> | null>(null);
  const [addDialogOpen, setAddDialogOpen] = useState(false),
    [address, setAddress] = useState(""),
    [notice, setNotice] = useState(""),
    [busy, setBusy] = useState(""),
    [remove, setRemove] = useState<Torrent[] | null>(null),
    [deleteData, setDeleteData] = useState(false);
  const [posters, setPosters] = useState<Record<string, string>>({});
  const [selectPlaybackFile] = useState(() => createPlaybackSelection());
  const [completion, setCompletion] = useState<{ name: string } | null>(null);
  const [youtubeTransfer, setYoutubeTransfer] = useState<YouTubeTransfer | null>(null);
  const youtubeRunning = useRef(false);
  useEffect(() => {
    if (page !== "home") setSelection(null);
  }, [page]);
  useEffect(() => {
    if (!completion) return;
    const timer = window.setTimeout(() => setCompletion(null), 2500);
    return () => window.clearTimeout(timer);
  }, [completion]);
  const postersRequested = useRef(new Set<string>());
  const current = useRef({ data, page, playing });
  current.current = { data, page, playing };
  const refresh = useCallback(async () => {
    setData(await invoke<Snapshot>("snapshot"));
  }, []);
  const chime = (name: Parameters<typeof playSound>[0]) =>
    playSound(
      name,
      current.current.data?.profile.prefs.soundNotifications ?? false,
    );
  const report = useCallback((error: unknown) => {
    setNotice(String(error));
    chime("error");
  }, []);
  const work = async (label: string, task: () => Promise<unknown>) => {
    setBusy(label);
    try {
      await task();
      await refresh();
    } catch (e) {
      report(e);
    } finally {
      setBusy("");
    }
  };
  const add = async (a: string) => {
    if (!a.trim()) return;
    if (current.current.data?.youtubeDownload && addressKind(a) !== "torrent") {
      setAddress(a.trim());
      setAddDialogOpen(true);
      return;
    }
    setAddDialogOpen(false);
    setAddress("");
    await work("Adding torrent…", async () => {
      await invoke("add_torrent", { address: a });
      chime("add");
    });
  };
  const downloadYouTube = async (address: string) => {
    if (youtubeRunning.current || !current.current.data?.youtubeDownload) return;
    youtubeRunning.current = true;
    setAddDialogOpen(false);
    setAddress("");
    setYoutubeTransfer({ state: "downloading" });
    const progress = new Channel<number>();
    progress.onmessage = (value) =>
      setYoutubeTransfer((transfer) =>
        transfer?.state === "downloading" ? { state: "downloading", progress: value } : transfer,
      );
    try {
      const name = await invoke<string | null>("download_youtube", { address, progress });
      setYoutubeTransfer(name ? { state: "finished", name } : null);
    } catch (e) {
      setYoutubeTransfer(null);
      report(e);
    } finally {
      youtubeRunning.current = false;
    }
  };
  const files = async () => {
    const paths = await pickTorrent();
    if (paths)
      for (const p of Array.isArray(paths) ? paths : [paths]) await add(p);
  };
  const back = async () => {
    // Unmount first to cancel pending player setup before stopping the stream.
    setPlaying(null);
    setPage("home");
    await getCurrentWindow().setFullscreen(false).catch(report);
    await invoke("native_close").catch(() => {});
    await invoke("stop_stream").catch(report);
    postersRequested.current.clear();
    setPosters({});
  };
  const play = (t: Torrent, index?: number) => {
    const i = selectPlaybackFile(t, index);
    if (i < 0) {
      report("No supported media file found in this torrent.");
      return;
    }
    setPlaying({
      id: t.id,
      index: i,
      hash: t.info_hash,
      name: t.files![i].name,
    });
    chime("play");
    setPage("player");
    setMore(null);
  };
  useEffect(() => {
    let alive = true;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      try {
        const d = await invoke<Snapshot>("snapshot");
        if (alive) setData(d);
      } catch (e) {
        if (alive) report(e);
      }
      if (alive) timer = setTimeout(poll, 1000);
    }
    poll();
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [report]);
  const actions = useRef({ add, files, back, work });
  actions.current = { add, files, back, work };
  useEffect(() => {
    const cleanups: Promise<() => void>[] = [];
    cleanups.push(
      listen<string>("download-complete", ({ payload }) => {
        setCompletion({ name: payload });
        if (!current.current.playing) chime("done");
      }),
    );
    cleanups.push(
      listen<string>("menu", async ({ payload }) => {
        if (payload === "add") setAddDialogOpen(true);
        if (payload === "open") await actions.current.files();
        if (payload === "create") {
          await actions.current.back();
          setPage("create");
        }
        if (payload === "preferences") {
          await actions.current.back();
          setPage("preferences");
        }
        if (payload === "library") await actions.current.back();
        if (payload === "pause-all" || payload === "resume-all")
          await actions.current.work("Updating transfers…", async () => {
            for (const t of current.current.data?.torrents || [])
              await invoke("torrent_action", {
                id: t.id,
                action: payload === "pause-all" ? "pause" : "resume",
              });
          });
      }),
    );
    cleanups.push(
      listen<string>("open-input", ({ payload }) => {
        void actions.current.add(payload);
      }),
    );
    cleanups.push(
      listen<string>("notice", ({ payload }) => setNotice(payload)),
    );
    cleanups.push(
      getCurrentWindow().onDragDropEvent(({ payload }) => {
        if (payload.type === "drop") {
          for (const path of payload.paths.filter((p) =>
            p.toLowerCase().endsWith(".torrent"),
          ))
            void actions.current.add(path);
        }
      }),
    );
    void Promise.all(cleanups)
      .then(() => invoke<string[]>("take_inputs"))
      .then((inputs) => inputs.forEach((a) => void actions.current.add(a)))
      .catch(report);
    return () => {
      cleanups.forEach((p) => void p.then((fn) => fn()).catch(report));
    };
  }, []);
  useEffect(() => {
    const fn = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement;
      const escapeSelection = e.key === "Escape" && target.closest(".torrent-select-cover");
      if (["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName) && !escapeSelection) return;
      if (e.key === "Escape") {
        // The player owns Escape: fullscreen first, then back to the library.
        if (current.current.page === "player") return;
        setAddDialogOpen(false);
        setMore(null);
        setSelection(null);
        if (current.current.page !== "home") void actions.current.back();
      }
      if ((e.metaKey || e.ctrlKey) && e.key === "v") {
        e.preventDefault();
        void readText()
          .then((a) => actions.current.add(a))
          .catch(report);
      }
    };
    document.addEventListener("keydown", fn);
    return () => document.removeEventListener("keydown", fn);
  }, [report]);
  useEffect(() => {
    if (!data || page === "player" || !data.tools.ffmpeg) return;
    for (const t of data.torrents) {
      const index = posterFileIndex(t);
      if (index < 0 || postersRequested.current.has(t.info_hash)) continue;
      postersRequested.current.add(t.info_hash);
      void invoke<string>("media_poster", { id: t.id, index })
        .then((url) => setPosters((p) => ({ ...p, [t.info_hash]: url })))
        .catch(() => {});
    }
  }, [data, page]);
  const repairTorrent = async (t: Torrent) => {
    try {
      const path = await open({
        multiple: false,
        filters: [{ name: "Original torrent file", extensions: ["torrent"] }],
      });
      if (typeof path === "string")
        await work("Repairing torrent…", () => invoke("repair_metadata", { id: t.id, path }));
    } catch (error) { report(error); }
  };
  const exportTorrent = async (t: Torrent) => {
    const path = await save({
      defaultPath: `${t.name}.torrent`,
      filters: [{ name: "Torrent", extensions: ["torrent"] }],
    });
    if (path)
      await work("Saving torrent…", () =>
        invoke("export_torrent", { id: t.id, path }),
      );
  };
  const search = query.trim().toLocaleLowerCase();
  const visible =
    data?.torrents.filter(
      (t) =>
        (filter === "all" ||
          status(t) === filter ||
          (filter === "downloading" && status(t) === "checking")) &&
        (!search || (t.name || t.info_hash).toLocaleLowerCase().includes(search)),
    ) || [];
  const selectedTorrents = visible.filter((t) => selection?.has(t.id));
  const kind = data?.youtubeDownload ? addressKind(address) : "torrent";
  const invalidVideo = kind === "invalid-video";
  const videoBusy = kind === "video" && youtubeTransfer?.state === "downloading";
  const allVisibleSelected = visible.length > 0 && selectedTorrents.length === visible.length;
  const canDeleteData = remove?.every((t) => !t.stats?.metadata_missing) ?? false;
  const clearSelection = () => setSelection((current) => current && new Set());
  const requestRemoval = (torrents: Torrent[]) => {
    if (!torrents.length || busy) return;
    setMore(null);
    setDeleteData(false);
    setRemove(torrents);
  };
  const confirmRemoval = (torrents: Torrent[], deleteFiles: boolean) => {
    setRemove(null);
    const label = torrents.length === 1 ? "Removing torrent…" : `Removing ${torrents.length} torrents…`;
    return work(label, async () => {
      const removed = new Set<number>();
      const failures: string[] = [];
      for (const t of torrents) {
        try {
          await invoke("torrent_action", { id: t.id, action: deleteFiles ? "delete" : "remove" });
          removed.add(t.id);
        } catch (e) {
          failures.push(torrents.length === 1 ? String(e) : `${t.name}: ${String(e)}`);
        }
      }
      setSelection((current) => {
        if (!current || !removed.size) return current;
        const remaining = new Set([...current].filter((id) => !removed.has(id)));
        return remaining.size ? remaining : null;
      });
      if (failures.length) {
        report(torrents.length === 1
          ? failures[0]
          : `Could not remove ${failures.length} of ${torrents.length} torrents. ${failures[0]}`);
      }
    });
  };
  return (
    <div className={`app view-${page} is-darwin is-focused`}>
      <header className="header" data-tauri-drag-region>
        {page !== "home" && page !== "preferences" && (
          <nav className="app-navigation" aria-label="Main navigation">
            <button onClick={() => void back()}>
              <Icon name="arrow_back" />
              Back to library
            </button>
          </nav>
        )}
        <div className="title" data-tauri-drag-region>
          {page === "player"
            ? <FullName name={playing?.name || ""} dragRegion />
            : page === "create"
              ? "Create torrent"
              : "TorrentCat"}
        </div>
      </header>
      {(page === "home" || page === "preferences") && <AppTabs page={page} onChange={setPage} />}
      {notice && (
        <div className="notice" role="alert">
          <span>{notice}</span>
          <button aria-label="Dismiss message" onClick={() => setNotice("")}>
            ×
          </button>
        </div>
      )}
      {page !== "player" && youtubeTransfer &&
        (youtubeTransfer.state === "downloading" || data?.youtubeDownload) && (
        <section className="youtube-transfer" aria-label="YouTube download">
          {youtubeTransfer.state === "downloading" ? (
            <>
              <span role="status">Downloading from YouTube…</span>
              <progress aria-label="YouTube download progress" max={100} value={youtubeTransfer.progress} />
              <Button onClick={() => void invoke("cancel_youtube_download").catch(report)}>
                Cancel
              </Button>
            </>
          ) : (
            <>
              <span role="status"><FullName name={youtubeTransfer.name} /></span>
              {data?.tools.vlc && (
                <Button icon="play_arrow" onClick={() => void invoke("show_youtube_download", { reveal: false }).catch(report)}>
                  Open in VLC
                </Button>
              )}
              <Button onClick={() => void invoke("show_youtube_download", { reveal: true }).catch(report)}>
                Show in Finder
              </Button>
              <Button icon="close" aria-label="Dismiss YouTube download" onClick={() => setYoutubeTransfer(null)} />
            </>
          )}
        </section>
      )}
      {busy && (
        <div className="activity" role="status">
          <span className="spinner" />
          {busy}
        </div>
      )}
      {completion && (
        <div className="completion-toast" role="status">
          <Icon name="check_circle" />
          <div><strong>Download complete</strong><span>{completion.name}</span></div>
          <button aria-label="Dismiss download notification" onClick={() => setCompletion(null)}>
            <Icon name="close" />
          </button>
        </div>
      )}
      <main className="content" id="workspace-panel"
        role={page === "home" || page === "preferences" ? "tabpanel" : undefined}
        aria-labelledby={page === "home" || page === "preferences" ? `workspace-tab-${page}` : undefined}>
        {!data ? (
          <div className="shelf-empty">
            <span className="spinner" />
            <h2>Opening your library…</h2>
          </div>
        ) : page === "home" ? (
          <section
            className="torrent-list media-shelf"
            aria-label="Torrent library"
          >
            <aside className="library-sidebar">
              <div className="library-sidebar-label">Library</div>
              <nav className="shelf-filters" aria-label="Filter torrents">
                {([
                  ["all", "video_library", "All torrents"],
                  ["downloading", "file_download", "Downloading"],
                  ["seeding", "file_upload", "Seeding"],
                  ["paused", "pause_circle_outline", "Paused"],
                ] as const).map(([id, icon, label]) => (
                  <button key={id} aria-pressed={filter === id}
                    onClick={() => {
                      if (id !== filter) clearSelection();
                      setFilter(id);
                      setMore(null);
                    }}>
                    <Icon name={icon} />
                    <span>{label}</span>
                    <span className="library-filter-count">{data.torrents.filter(t =>
                      id === "all" || status(t) === id || (id === "downloading" && status(t) === "checking")
                    ).length}</span>
                  </button>
                ))}
              </nav>
              <div className="library-sidebar-footer">
                <button onClick={() => setPage("create")}><Icon name="note_add" />Create torrent…</button>
              </div>
            </aside>
            <div className="library-workspace">
              <div className="shelf-toolbar">
                <Button icon="add" onClick={() => setAddDialogOpen(true)}>Add torrent…</Button>
                <div className="shelf-actions">
                  <Button
                    icon="checklist"
                    aria-label="Select torrents"
                    aria-pressed={selection !== null}
                    disabled={!visible.length && !selection}
                    onClick={() => {
                      setMore(null);
                      setExpanded(null);
                      setSelection(selection ? null : new Set());
                    }}
                  >
                    Select
                  </Button>
                  <label className="shelf-search">
                    <Icon name="search" />
                    <input
                      aria-label="Search library"
                      placeholder="Search library"
                      value={query}
                      onChange={(e) => {
                        setQuery(e.target.value);
                        clearSelection();
                      }}
                    />
                  </label>
                </div>
              </div>
              {selection && (
                <div className="shelf-selection" role="group" aria-label="Selected torrents">
                  <span role="status">{selectedTorrents.length} selected</span>
                  <Button
                    disabled={!visible.length}
                    onClick={() => setSelection(new Set(allVisibleSelected ? [] : visible.map((t) => t.id)))}
                  >
                    {allVisibleSelected ? "Deselect all shown" : "Select all shown"}
                  </Button>
                  <Button
                    className="shelf-remove-selected"
                    disabled={!selectedTorrents.length || !!busy}
                    onClick={() => requestRemoval(selectedTorrents)}
                  >
                    Remove selected…
                  </Button>
                </div>
              )}
              <div className="library-scroll">
                {!data.tools.vlc && <VlcRecommendation report={report} />}
                {!data.downloadPathExists && (
                  <div className="shelf-warning">
                    <strong>Download folder unavailable</strong>
                    <p>Connect your drive or choose a new download location.</p>
                    <Button onClick={() => setPage("preferences")}>
                      Choose download folder
                    </Button>
                  </div>
                )}
                <div className="shelf-grid">
                  {visible.map((t) => {
                    const st = status(t),
                      progress = t.stats?.total_bytes
                        ? Math.min(
                            100,
                            (t.stats.progress_bytes / t.stats.total_bytes) * 100,
                          )
                        : 0,
                      selected = expanded === t.id,
                      checked = selection?.has(t.id) ?? false,
                      transferLabel = `${st === "paused" ? "Resume" : "Pause"} ${t.stats?.finished ? "seeding" : "downloading"}`;
                    const cover = posters[t.info_hash] ? (
                      <img src={posters[t.info_hash]} alt="" />
                    ) : (
                      <Icon name={t.files?.some((f) => isVideo(f.name)) ? "movie" : "folder"} />
                    );
                    return (
                      <article
                        key={t.info_hash}
                        className={"torrent " + (selected || checked ? "selected" : "")}
                      >
                        {selection ? (
                          <label className="torrent-cover torrent-select-cover">
                            {cover}
                            <input
                              type="checkbox"
                              aria-label={`Select ${t.name || "torrent"}`}
                              checked={checked}
                              onChange={(e) => {
                                const checked = e.target.checked;
                                setSelection((current) => {
                                  if (!current) return current;
                                  const next = new Set(current);
                                  if (checked) next.add(t.id);
                                  else next.delete(t.id);
                                  return next;
                                });
                              }}
                            />
                          </label>
                        ) : (
                          <button
                            className="torrent-cover"
                            aria-label={"Show files for " + t.name}
                            aria-expanded={selected}
                            onClick={() => setExpanded(selected ? null : t.id)}
                          >
                            {cover}
                          </button>
                        )}
                        <div className="torrent-body">
                          <h2 className="name">
                            <FullName name={t.name || "Getting torrent metadata…"} />
                          </h2>
                          <div
                            className={
                              "torrent-status " +
                              (t.stats?.error ? "has-error" : "")
                            }
                          >
                            <strong>{st[0].toUpperCase() + st.slice(1)}</strong>
                            <span>{progress.toFixed(1)}%</span>
                            <span>{bytes(t.stats?.total_bytes || 0)}</span>
                          </div>
                          <progress
                            className="ui-progress"
                            aria-label="Download progress"
                            value={progress}
                            max={100}
                          />
                          <div className="torrent-transfer">
                            {t.stats?.error || (
                              <>
                                <span>
                                  ↓{" "}
                                  {bytes(
                                    (t.stats?.live?.download_speed?.mbps || 0) *
                                      1024 *
                                      1024,
                                  )}
                                  /s
                                </span>{" "}
                                ·{" "}
                                <span>
                                  ↑{" "}
                                  {bytes(
                                    (t.stats?.live?.upload_speed?.mbps || 0) *
                                      1024 *
                                      1024,
                                  )}
                                  /s
                                </span>
                                <br />
                                {bytes(t.stats?.progress_bytes || 0)} downloaded
                              </>
                            )}
                          </div>
                          <div className="torrent-controls">
                            <Button
                              icon="play_arrow"
                              disabled={!t.files?.some((f) => playable(f.name))}
                              onClick={() => play(t)}
                            >
                              Stream
                            </Button>
                            {t.stats?.metadata_missing ? (
                              <Button icon="build" onClick={() => void repairTorrent(t)}>
                                Repair torrent…
                              </Button>
                            ) : (
                              <Button
                                icon={st === "paused"
                                  ? t.stats?.finished ? "file_upload" : "file_download"
                                  : "pause"}
                                title={transferLabel}
                                aria-label={transferLabel}
                                onClick={() =>
                                  void work("Updating transfer…", () =>
                                    invoke("torrent_action", {
                                      id: t.id,
                                      action: st === "paused" ? "resume" : "pause",
                                    }),
                                  )
                                }
                              />
                            )}
                            <Button
                              icon="list"
                              title="Show files"
                              aria-expanded={selected}
                              onClick={() => setExpanded(selected ? null : t.id)}
                            />
                            <div className="more-wrap">
                              <Button
                                icon="more_horiz"
                                title="More actions"
                                onClick={() => setMore(more === t.id ? null : t.id)}
                              />
                              {more === t.id && (
                                <div className="action-menu">
                                  <button
                                    onClick={() => {
                                      setMore(null);
                                      void invoke("reveal_torrent", {
                                        id: t.id,
                                      }).catch(report);
                                    }}
                                  >
                                    Show in Finder
                                  </button>
                                  <button
                                    onClick={() => {
                                      setMore(null);
                                      void writeText(
                                        `magnet:?xt=urn:btih:${t.info_hash}&dn=${encodeURIComponent(t.name)}`,
                                      ).catch(report);
                                    }}
                                  >
                                    Copy magnet link
                                  </button>
                                  <button
                                    onClick={() => {
                                      setMore(null);
                                      void exportTorrent(t);
                                    }}
                                  >
                                    Save torrent file…
                                  </button>
                                  <button
                                    disabled={st !== "paused"}
                                    title={
                                      st === "paused"
                                        ? "Verify every piece on disk; keep paused"
                                        : "Pause the transfer before verifying files"
                                    }
                                    onClick={() => {
                                      setMore(null);
                                      void invoke("torrent_action", {
                                        id: t.id,
                                        action: "recheck",
                                      }).catch(report);
                                    }}
                                  >
                                    Verify files
                                  </button>
                                  <button
                                    className="danger"
                                    onClick={() => requestRemoval([t])}
                                  >
                                    Remove…
                                  </button>
                                </div>
                              )}
                            </div>
                          </div>
                        </div>
                        {selected && (
                          <div className="torrent-details">
                            <table>
                              <tbody>
                                {t.files?.map((f, i) => (
                                  <tr key={i}>
                                    <td className="col-icon">
                                      <Icon
                                        name={
                                          playable(f.name)
                                            ? "play_arrow"
                                            : "insert_drive_file"
                                        }
                                      />
                                    </td>
                                    <td className="col-name">
                                      <button
                                        className="file-open"
                                        disabled={!playable(f.name)}
                                        onClick={() => play(t, i)}
                                      >
                                        <FullName name={f.name} />
                                      </button>
                                    </td>
                                    <td className="col-progress">
                                      {Math.min(
                                        100,
                                        Math.round(
                                          ((t.stats?.file_progress[i] || 0) /
                                            Math.max(1, f.length)) *
                                            100,
                                        ),
                                      )}
                                      %
                                    </td>
                                    <td className="col-size">{bytes(f.length)}</td>
                                    <td className="col-select">
                                      <input
                                        type="checkbox"
                                        aria-label={"Download " + f.name}
                                        checked={f.included}
                                        onChange={() =>
                                          void work("Updating selection…", () =>
                                            invoke("select_files", {
                                              id: t.id,
                                              files: t.files!.flatMap((file, j) =>
                                                (
                                                  j === i
                                                    ? !file.included
                                                    : file.included
                                                )
                                                  ? [j]
                                                  : [],
                                              ),
                                            }),
                                          )
                                        }
                                      />
                                    </td>
                                  </tr>
                                ))}
                              </tbody>
                            </table>
                          </div>
                        )}
                      </article>
                    );
                  })}
                </div>
                {!visible.length && (
                  <div className="shelf-empty">
                    <Icon
                      name={data.torrents.length ? "search" : "video_library"}
                    />
                    <h2>
                      {data.torrents.length
                        ? "No matching torrents"
                        : "No torrents"}
                    </h2>
                    <p>
                      {data.torrents.length
                        ? "Try another search or status filter."
                        : "Add a torrent file or magnet link to start streaming."}
                    </p>
                    {data.torrents.length ? (
                      <Button
                        onClick={() => {
                          clearSelection();
                          setFilter("all");
                          setQuery("");
                        }}
                      >
                        Clear filters
                      </Button>
                    ) : (
                      <Button icon="add" onClick={() => setAddDialogOpen(true)}>
                        Add torrent…
                      </Button>
                    )}
                  </div>
                )}
              </div>
              <footer className="shelf-footer">
                <span>{visible.length === data.torrents.length
                  ? `${data.torrents.length} ${data.torrents.length === 1 ? "torrent" : "torrents"}`
                  : `${visible.length} of ${data.torrents.length} torrents`}</span>
                <span className="library-drop-hint">Drop torrent files here or paste a magnet link</span>
              </footer>
            </div>
          </section>
        ) : page === "preferences" ? (
          <Settings
            data={data}
            refresh={refresh}
            report={report}
          />
        ) : page === "create" ? (
          <Create
            prefs={data.profile.prefs}
            done={() => setPage("home")}
            work={work}
          />
        ) : playing ? (
          <Player
            onBack={() => void back()}
            playing={playing}
            data={data}
            report={report}
            onNext={(delta) => {
              const t = data.torrents.find((t) => t.id === playing.id);
              if (!t) return;
              const indices =
                t.files?.flatMap((f, i) => (playable(f.name) ? [i] : [])) || [];
              const i = indices[indices.indexOf(playing.index) + delta];
              if (i !== undefined) play(t, i);
            }}
          />
        ) : null}
      </main>
      {addDialogOpen && (
        <Dialog title={data?.youtubeDownload ? "Open address" : "Open torrent address"} close={() => setAddDialogOpen(false)}>
          <p>{data?.youtubeDownload
            ? "Paste a magnet link, torrent URL, info hash or YouTube video link."
            : "Paste a magnet link, torrent URL or info hash."}</p>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              if (invalidVideo || videoBusy) return;
              if (kind === "video") void downloadYouTube(address);
              else void add(address);
            }}
          >
            <input
              className="text-input"
              aria-label={data?.youtubeDownload ? "Link or info hash" : "Torrent address"}
              aria-invalid={invalidVideo}
              aria-describedby={invalidVideo || videoBusy ? "address-hint" : undefined}
              placeholder="magnet:?xt=urn:btih:…"
              autoFocus
              value={address}
              onChange={(e) => setAddress(e.target.value)}
            />
            {(invalidVideo || videoBusy) && (
              <p id="address-hint" role="status">
                {invalidVideo
                  ? "Enter an HTTPS link to a single YouTube video or Short."
                  : "Wait for the current video download to finish or cancel it in the library."}
              </p>
            )}
            <div className="dialog-actions">
              <Button
                type="button"
                icon="folder_open"
                onClick={() => void files()}
              >
                Choose torrent files
              </Button>
              <Button
                type="submit"
                className="shelf-primary"
                disabled={!address.trim() || invalidVideo || videoBusy}
              >
                {kind !== "torrent" ? "Download video" : "Add torrent"}
              </Button>
            </div>
          </form>
        </Dialog>
      )}
      {remove && (
        <Dialog
          title={remove.length === 1 ? "Remove torrent" : `Remove ${remove.length} torrents`}
          close={() => setRemove(null)}
        >
          {remove.length === 1 ? (
            <p>Remove <strong>{remove[0].name}</strong> from your library?</p>
          ) : (
            <>
              <p>Remove these torrents from your library?</p>
              <ul className="remove-torrent-list">
                {remove.map((t) => <li key={t.id}>{t.name}</li>)}
              </ul>
            </>
          )}
          <label className="check-row">
            <input
              type="checkbox"
              checked={deleteData}
              disabled={!canDeleteData}
              onChange={(e) => setDeleteData(e.target.checked)}
            />
            Also permanently delete downloaded data
          </label>
          {!canDeleteData && remove.length > 1 && (
            <p className="muted">Deleting downloaded data requires metadata for every selected torrent.</p>
          )}
          <div className="dialog-actions">
            <Button onClick={() => setRemove(null)}>Cancel</Button>
            <Button
              className={deleteData ? "danger" : "shelf-primary"}
              disabled={!!busy}
              onClick={() => void confirmRemoval(remove, deleteData && canDeleteData)}
            >
              {deleteData ? "Delete data and remove" : "Remove from library"}
            </Button>
          </div>
        </Dialog>
      )}
    </div>
  );
}
createRoot(document.getElementById("root")!).render(<App />);
