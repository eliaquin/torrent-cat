import { useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import { Playing, Snapshot, bytes, clock } from "./types";
import { Button, Icon } from "./ui";
import { createNativeSeekHandler, createPlaybackBookmarks, createVideoClickHandler, handlePlayerEscape, preferredTranslation, resolvePlaybackEngine, resumePosition, subtitleDurationError, translationOptions, type TranslationTrack } from "./player-controls";
import { TranslationDialog } from "./subtitle-translation";
import { TrackMenu } from "./track-menu";
import { PlaybackTimeline } from "./playback-timeline";
import { FullName } from "./full-name";
import { usePlayerPresentation } from "./use-player-presentation";
const bookmarks = createPlaybackBookmarks();
type Track = { id: number; name: string; translation?: string };
type NativeStatus = {
  time: number;
  duration: number;
  state: number;
  paused: boolean;
  width: number;
  height: number;
  audio: Track[];
  subtitles: Track[];
  audioTrack: number;
  subtitleTrack: number;
};
type Probe = {
  streams?: {
    index: number;
    codec_type: string;
    codec_name: string;
    tags?: { language?: string; title?: string };
    disposition?: { default?: number; forced?: number };
    channels?: number;
  }[];
  format?: { duration?: string; tags?: Record<string, string> };
};
export function Player({
  playing,
  data,
  report,
  onNext,
  onBack,
}: {
  playing: Playing;
  data: Snapshot;
  report: (e: unknown) => void;
  onNext: (delta: number) => void;
  onBack: () => void;
}) {
  const [url, setUrl] = useState(""),
    [engine, setEngine] = useState(() => resolvePlaybackEngine(data.profile.prefs.videoEngine, data.tools.vlc)),
    [message, setMessage] = useState("Preparing stream…"),
    [failed, setFailed] = useState(false),
    [paused, setPaused] = useState(false),
    [time, setTime] = useState(0),
    [duration, setDuration] = useState(0),
    [videoSize, setVideoSize] = useState({ width: 0, height: 0 }),
    [volume, setVolume] = useState(1),
    [rate, setRate] = useState(1),
    [subtitle, setSubtitle] = useState(""),
    [probe, setProbe] = useState<Probe>({}),
    [native, setNative] = useState<NativeStatus | null>(null),
    [working, setWorking] = useState(false),
    [audioTrack, setAudioTrack] = useState<number | null>(null),
    [audioMenuOpen, setAudioMenuOpen] = useState(false),
    [subtitleMenuOpen, setSubtitleMenuOpen] = useState(false),
    [speedMenuOpen, setSpeedMenuOpen] = useState(false),
    [subtitleTrack, setSubtitleTrack] = useState(-1),
    [subtitleFile, setSubtitleFile] = useState<{ url: string; name: string } | null>(null),
    [saved, setSaved] = useState<TranslationTrack[]>([]),
    [translating, setTranslating] = useState(false),
    [subtitleWorking, setSubtitleWorking] = useState(false);
  const presentation = usePlayerPresentation(
    paused, translating || !!message || working || !url || engine === "external" || audioMenuOpen || subtitleMenuOpen || speedMenuOpen || subtitleWorking,
    engine === "vlc" && !!url && native !== null && !failed, report,
  );
  const video = useRef<HTMLVideoElement>(null),
    surface = useRef<HTMLDivElement>(null),
    generation = useRef(0),
    session = useRef(0),
    position = useRef(0),
    knownDuration = useRef(0),
    pendingResume = useRef(0),
    lastSaved = useRef(0),
    ended = useRef(false),
    nativeReady = useRef(false),
    nativeSeek = useRef<ReturnType<typeof createNativeSeekHandler> | null>(null),
    nativePlayback = useRef<{ paused: boolean; pending?: Promise<void> }>({ paused: false }),
    subtitleRequest = useRef(0),
    restoreTranslation = useRef(false),
    activeStream = useRef("");
  const playbackKey = `${playing.hash}:${playing.index}`;
  const translationKey = `torrentcat:translation:${playbackKey}`;
  const torrent = data.torrents.find((t) => t.id === playing.id);
  const download = torrent?.stats?.state === "live" && !torrent.stats.finished ? torrent.stats : null;
  const downloadPercent = download && download.total_bytes > 0
    ? Math.max(0, Math.min(100, Math.floor(download.progress_bytes / download.total_bytes * 100)))
    : 0;
  const file = torrent?.files?.[playing.index];
  const complete =
    !!file &&
    (torrent?.stats?.file_progress[playing.index] || 0) >= file.length;
  const rect = () => {
    const r = surface.current!.getBoundingClientRect();
    return { x: r.x, y: r.y, width: r.width, height: r.height };
  };
  const control = async (action: string, value: number) => {
    const requestSession = session.current;
    try {
      const status = await invoke<NativeStatus>("native_action", { action, value });
      if (requestSession === session.current) setNative(status);
    } catch (e) {
      report(e);
    }
  };
  const persist = () => {
    const bookmark = bookmarks.save(playbackKey, position.current, knownDuration.current, ended.current);
    lastSaved.current = position.current;
    void invoke("save_position", bookmark).catch(report);
  };
  const advance = useRef(onNext);
  advance.current = onNext;
  const finish = () => {
    if (ended.current) return;
    ended.current = true;
    persist();
    advance.current(1);
  };
  useEffect(() => {
    let active = true;
    const focus = () => {
      if (!active) return;
      void getCurrentWebview().setFocus().then(() => {
        if (active) surface.current?.focus({ preventScroll: true });
      }).catch(report);
    };
    // Tauri emits a native resize when the fullscreen animation finishes.
    // Restore the webview's first responder then, not during the transition.
    const unlisten = getCurrentWindow().onResized(focus);
    focus();
    return () => {
      active = false;
      void unlisten.then((stop) => stop()).catch(report);
    };
  }, [report]);
  useEffect(() => {
    const gen = ++generation.current;
    session.current++;
    ended.current = false;
    nativeReady.current = false;
    setUrl("");
    setProbe({});
    setAudioTrack(null);
    setWorking(false);
    setNative(null);
    setSubtitle("");
    setSubtitleTrack(-1);
    setSubtitleFile(null);
    setSaved([]);
    activeStream.current = "";
    restoreTranslation.current = true;
    setTranslating(false);
    setSubtitleWorking(false);
    subtitleRequest.current++;
    setMessage("Preparing stream…");
    setFailed(false);
    setPaused(false);
    setTime(0);
    setDuration(0);
    setVideoSize({ width: 0, height: 0 });
    knownDuration.current = 0;
    pendingResume.current = 0;
    lastSaved.current = 0;
    position.current = bookmarks.read(playbackKey, data.profile.positions);
    void (async () => {
      try {
        await invoke("native_close");
        if (gen !== generation.current) return;
        const next = await invoke<string>("stream_file", {
          id: playing.id,
          index: playing.index,
        });
        if (gen !== generation.current) return;
        activeStream.current = translationKey;
        setUrl(next);
        setMessage("");
      } catch (e) {
        if (gen === generation.current) {
          setMessage(String(e));
          setFailed(true);
        }
      }
    })();
    return () => {
      generation.current++;
      persist();
      void invoke("native_close").catch(() => {});
    };
  }, [playing.id, playing.index, playing.hash]);
  // stream_file revokes old media URLs. Only request fresh grants after it succeeds.
  useEffect(() => {
    if (!url || !complete || activeStream.current !== translationKey) return;
    const gen = generation.current;
    void invoke<TranslationTrack[]>("saved_translations", { id: playing.id, index: playing.index })
      .then((tracks) => {
        if (gen !== generation.current) return;
        setSaved((current) => [...current, ...tracks.filter((t) => !current.some((c) => c.name === t.name))]);
      })
      .catch((error) => { if (gen === generation.current) report(error); });
  }, [complete, url, translationKey]);
  useEffect(() => {
    setVideoSize({ width: 0, height: 0 });
    if (!url) return;
    const gen = ++session.current;
    nativeReady.current = false;
    nativeSeek.current = createNativeSeekHandler((t) => control("seek", t));
    nativePlayback.current = { paused: false };
    setNative(null);
    void (async () => {
      await invoke("native_close").catch(() => {});
      if (gen !== session.current) return;
      try {
        if (engine === "vlc") {
          position.current = resumePosition(position.current, knownDuration.current, ended.current);
          pendingResume.current = position.current;
          ended.current = false;
          await invoke("native_open", {
            url,
            rect: rect(),
            position: position.current,
          });
          if (gen === session.current) {
            nativeReady.current = true;
            setMessage("");
            setFailed(false);
            await control("volume", volume);
            await control("rate", rate);
          }
        } else if (engine === "external") {
          await invoke("external_player", { url });
          setMessage(
            "Playing in your external player. Keep this window open while streaming.",
          );
        }
      } catch (e) {
        if (gen === session.current) {
          setMessage(String(e));
          setFailed(true);
        }
      }
    })();
    const resize = () => {
      if (nativeReady.current && surface.current)
        void invoke("native_resize", { rect: rect() }).catch(report);
    };
    const obs = new ResizeObserver(resize);
    if (surface.current) obs.observe(surface.current);
    window.addEventListener("resize", resize);
    return () => {
      session.current++;
      nativeReady.current = false;
      nativeSeek.current?.cancel();
      nativeSeek.current = null;
      obs.disconnect();
      window.removeEventListener("resize", resize);
      void invoke("native_close").catch(() => {});
    };
  }, [url, engine]);
  useEffect(() => {
    if (!complete || !data.tools.ffprobe) return;
    const gen = generation.current;
    void invoke<Probe>("media_probe", { id: playing.id, index: playing.index })
      .then((v) => {
        if (gen !== generation.current) return;
        if (!knownDuration.current) knownDuration.current = Number(v.format?.duration) || 0;
        setProbe(v);
      })
      .catch(() => {});
  }, [complete, playing.id, playing.index]);
  useEffect(() => {
    let live = true;
    let timer: ReturnType<typeof setTimeout>;
    async function readStatus() {
      const seekToken = nativeSeek.current?.statusToken;
      if (engine !== "vlc" || !nativeReady.current || seekToken === undefined) return;
      const requestSession = session.current;
      const playback = nativePlayback.current;
      if (playback.pending) return;
      const s = await invoke<NativeStatus>("native_action", { action: "status", value: 0 });
      if (!live || requestSession !== session.current || playback !== nativePlayback.current ||
          seekToken !== nativeSeek.current?.statusToken) return;

      if (s.duration > 0) knownDuration.current = s.duration;
      // Older profiles can open directly at EOF before a duration is available.
      // Retry that initial resume once, without skipping to the next episode.
      const start = pendingResume.current;
      if (start > 0 && (s.state === 6 || resumePosition(start, knownDuration.current) === 0)) {
        pendingResume.current = 0;
        position.current = 0;
        persist();
        await control("replay", 0);
        return;
      }
      if (s.time > 0 || s.state === 4) pendingResume.current = 0;
      if (!pendingResume.current) position.current = s.time;
      setNative(s);
      setVideoSize((old) => old.width === s.width && old.height === s.height ? old : { width: s.width, height: s.height });
      setTime(s.time);
      setDuration(s.duration);
      playback.paused = s.paused;
      setPaused(s.paused);
      if (s.state === 7) {
        setMessage("VLC could not decode this media.");
        setFailed(true);
      }
      if (s.state === 6) finish();
    }
    async function poll() {
      try {
        await readStatus();
      } catch {}
      if (live) timer = setTimeout(poll, 500);
    }
    void poll();
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [engine, playing.id, playing.index, playing.hash]);
  useEffect(() => {
    void invoke("fit_video_window", videoSize).catch(report);
  }, [videoSize, presentation.fullscreen, report]);
  useEffect(() => () => {
    void invoke("fit_video_window", { width: 0, height: 0 }).catch(report);
  }, [report]);
  useEffect(() => {
    if (time - lastSaved.current > 5 || time < lastSaved.current - 2) {
      persist();
    }
  }, [time]);
  const toggle = () => {
    if (engine === "vlc") {
      if (!nativeReady.current) return;
      const previous = nativePlayback.current;
      const replay = !previous.pending && (native?.state === 6 || native?.state === 5);
      if (replay) {
        ended.current = false;
        pendingResume.current = 0;
        position.current = 0;
      }
      const next: typeof previous = { paused: !replay && !previous.paused };
      const requestSession = session.current;
      nativePlayback.current = next;
      setPaused(next.paused);
      const apply = async () => {
        if (requestSession === session.current) {
          await control(replay ? "replay" : "pause", next.paused ? 1 : 0);
        }
      };
      next.pending = previous.pending ? previous.pending.then(apply) : apply();
      void next.pending.finally(() => { next.pending = undefined; });
    } else if (video.current) {
      // A pending play() rejects with AbortError when a pause, reload or
      // unmount supersedes it; that is expected, not a playback failure.
      if (video.current.paused)
        void video.current.play().catch((e) => {
          if (!(e instanceof DOMException && e.name === "AbortError")) report(e);
        });
      else video.current.pause();
    }
  };
  const seek = (requested: number) => {
    const t = Math.max(0, Math.min(requested, duration || requested));
    pendingResume.current = 0;
    position.current = t;
    setTime(t);
    if (engine === "vlc") nativeSeek.current?.seek(t);
    else if (video.current) video.current.currentTime = t;
  };
  const escapePending = useRef(false);
  const keyHandler = useRef({ toggle, seek, time, onNext, onBack, presentation, report });
  keyHandler.current = { toggle, seek, time, onNext, onBack, presentation, report };
  const videoClick = useMemo(
    () => createVideoClickHandler(() => keyHandler.current.toggle()),
    [],
  );
  useEffect(() => () => videoClick.cancel(), [videoClick, playing.id, playing.index, engine, url]);
  useEffect(() => {
    const listener = (e: KeyboardEvent) => {
      if (document.querySelector(".player-page [role=dialog]")) return;
      const h = keyHandler.current;
      if (e.key === "Escape") {
        e.preventDefault();
        if (e.repeat || escapePending.current) return;
        escapePending.current = true;
        void handlePlayerEscape({
          fullscreen: h.presentation.fullscreen,
          isFullscreen: () => getCurrentWindow().isFullscreen(),
          exitFullscreen: () => h.presentation.changeFullscreen(false),
          back: h.onBack,
        }).catch(h.report).finally(() => { escapePending.current = false; });
        return;
      }
      if (
        ["INPUT", "SELECT", "TEXTAREA", "BUTTON"].includes(
          (e.target as HTMLElement).tagName,
        )
      )
        return;
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key.toLowerCase() === "f") {
        e.preventDefault();
        void h.presentation.changeFullscreen();
      }
      if (e.code === "Space") {
        e.preventDefault();
        h.toggle();
      }
      if (e.key === "ArrowRight") {
        e.preventDefault();
        h.seek(h.time + 10);
      }
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        h.seek(Math.max(0, h.time - 10));
      }
      if (e.key === "n") h.onNext(1);
      if (e.key === "p") h.onNext(-1);
    };
    document.addEventListener("keydown", listener);
    return () => document.removeEventListener("keydown", listener);
  }, []);
  const convert = async (audio?: number) => {
    setWorking(true);
    const gen = generation.current;
    try {
      const next = await invoke<string>("media_convert", {
        id: playing.id,
        index: playing.index,
        audio,
      });
      if (gen === generation.current) {
        setUrl(next);
        if (audio !== undefined) setAudioTrack(audio);
        setMessage("");
        setFailed(false);
      }
    } catch (e) {
      if (gen === generation.current) {
        setMessage(String(e));
        setFailed(true);
      }
    } finally {
      if (gen === generation.current) setWorking(false);
    }
  };
  const openTranslation = () => {
    if (!paused && (engine === "builtin" ? !video.current?.paused : nativeReady.current)) toggle();
    setTranslating(true);
  };
  const rememberTranslation = (name: string) => {
    restoreTranslation.current = false;
    try { localStorage.setItem(translationKey, name); } catch { /* Storage can be unavailable. */ }
  };
  const applyTranslation = async (track: TranslationTrack) => {
    restoreTranslation.current = false;
    const gen = generation.current;
    setSaved((current) => current.some((item) => item.name === track.name) ? current : [...current, track]);
    if (engine === "vlc") {
      const loaded = native?.subtitles.find((item) => item.translation === track.url);
      if (loaded) await control("subtitle", loaded.id);
      else await invoke("native_subtitle", { url: track.url, label: track.label });
    } else {
      subtitleRequest.current++;
      setSubtitle(track.url);
    }
    if (gen === generation.current) rememberTranslation(track.name);
  };
  useEffect(() => {
    if (!restoreTranslation.current || !url || !saved.length || activeStream.current !== translationKey) return;
    if (engine !== "builtin" && !(engine === "vlc" && nativeReady.current && (native?.state === 3 || native?.state === 4))) return;
    restoreTranslation.current = false;
    let remembered = null;
    try { remembered = localStorage.getItem(translationKey); } catch { /* Use the preferred language. */ }
    const track = preferredTranslation(saved, remembered, data.profile.prefs.subtitleLanguage);
    if (track) void applyTranslation(track).catch(report);
  }, [saved, url, engine, native?.state, translationKey]);
  const addSub = async () => {
    try {
      const path = await open({
        filters: [{ name: "Subtitles", extensions: ["srt", "vtt"] }],
      });
      if (typeof path === "string") {
        const gen = generation.current;
        const next = await invoke<string>("subtitle_file", { path });
        if (gen === generation.current) {
          rememberTranslation("");
          if (engine === "vlc") {
            await invoke("native_subtitle", { url: next });
          } else {
            subtitleRequest.current++;
            setSubtitleFile({ url: next, name: path.split("/").pop() || "Subtitle file" });
            setSubtitle(next);
            setSubtitleTrack(-2);
          }
        }
      }
    } catch (e) {
      report(e);
    }
  };
  const selectSubtitle = async (id: number) => {
    if (id <= -3) {
      await applyTranslation(saved[-3 - id]).catch(report);
      return;
    }
    if (engine === "vlc") {
      const translation = native?.subtitles.find((track) => track.id === id)?.translation;
      rememberTranslation(saved.find((track) => track.url === translation)?.name ?? "");
      await control("subtitle", id);
      return;
    }
    rememberTranslation("");
    const request = ++subtitleRequest.current;
    if (id < 0) {
      setSubtitle(id === -2 ? subtitleFile?.url || "" : "");
      setSubtitleTrack(id);
      return;
    }
    const gen = generation.current;
    setSubtitleWorking(true);
    try {
      const next = await invoke<string>("subtitle_embedded", {
        id: playing.id, index: playing.index, stream: id,
      });
      if (gen === generation.current && request === subtitleRequest.current) {
        setSubtitle(next);
        setSubtitleTrack(id);
      }
    } catch (error) {
      if (gen === generation.current && request === subtitleRequest.current) report(error);
    } finally {
      if (gen === generation.current && request === subtitleRequest.current) setSubtitleWorking(false);
    }
  };
  const audioStreams = probe.streams?.filter((stream) => stream.codec_type === "audio") || [];
  const translations = translationOptions(saved, engine === "vlc" ? native?.subtitles : undefined);
  const activeTranslation = translations.find((track) => track.url === subtitle);
  return (
    <section
      className={`player-page${presentation.hidden ? " controls-hidden" : ""}`}
      aria-label="Media player"
    >
      {translating && <TranslationDialog key={playing.hash + ":" + playing.index}
        playing={playing} streams={probe.streams || []} prefs={data.profile.prefs} seconds={Number(probe.format?.duration)}
        unavailable={!complete ? "Wait for this video to finish downloading."
          : !data.tools.ffmpeg || !data.tools.ffprobe ? "Install FFmpeg and FFprobe to translate subtitles."
          : !probe.streams ? "Video information is unavailable. Try again after the video loads."
          : !probe.streams.some((s) => s.codec_type === "video") ? "Choose a video."
          : subtitleDurationError(Number(probe.format?.duration), data.profile.prefs.subtitleMaxMinutes)}
        close={() => setTranslating(false)}
        saved={saved}
        apply={applyTranslation} />}
      <div className="player-toolbar" {...presentation.chromeEvents}>
        {presentation.fullscreen && (
          <Button icon="arrow_back" title="Back to library" onClick={onBack} />
        )}
        <span className="player-filename">
          <FullName name={playing.name} />
        </span>
      </div>
      <div
        className="video-surface" ref={surface} tabIndex={0}
        aria-label="Video; click or press Space to play or pause; double-click or press F to toggle fullscreen"
        onClick={(event) => {
          if (url && !failed && (engine === "builtin" || nativeReady.current))
            videoClick.click(event.detail);
        }}
        onDoubleClick={() => {
          videoClick.cancel();
          void presentation.changeFullscreen();
        }}
      >
        {engine === "builtin" && url ? (
          <video
            key={url}
            ref={video}
            src={url}
            autoPlay
            playsInline
            crossOrigin="anonymous"
            onLoadedMetadata={() => {
              if (video.current) {
                setVideoSize({ width: video.current.videoWidth, height: video.current.videoHeight });
                setDuration(video.current.duration);
                knownDuration.current = video.current.duration;
                position.current = resumePosition(position.current, knownDuration.current, ended.current);
                video.current.currentTime = position.current;
                video.current.volume = volume;
                video.current.playbackRate = rate;
                setMessage("");
              }
            }}
            onResize={() => {
              if (video.current) setVideoSize({ width: video.current.videoWidth, height: video.current.videoHeight });
            }}
            onTimeUpdate={() => {
              const t = video.current?.currentTime || 0;
              setTime(t);
              position.current = t;
            }}
            onPlay={() => { ended.current = false; setPaused(false); }}
            onPause={() => setPaused(true)}
            onDurationChange={() => {
              knownDuration.current = video.current?.duration || 0;
              setDuration(knownDuration.current);
            }}
            onWaiting={() => setMessage("Buffering…")}
            onPlaying={() => setMessage("")}
            onEnded={finish}
            onError={() => {
              setMessage(
                "This format cannot be played by the built-in player. Try Native VLC or prepare a compatible copy after the file finishes downloading.",
              );
              setFailed(true);
            }}
          >
            {subtitle && (
              <track
                key={subtitle}
                default
                kind="subtitles"
                src={subtitle}
                label={activeTranslation?.name ?? (subtitleFile?.url === subtitle ? subtitleFile.name : "Subtitles")}
              />
            )}
          </video>
        ) : engine === "external" ? (
          <div className="player-placeholder">
            <Icon name="open_in_new" />
            <p>External playback</p>
          </div>
        ) : !url ? (
          <div className="player-placeholder">
            <span className="spinner" />
          </div>
        ) : null}
      </div>
      <div className="player-bottom" {...presentation.chromeEvents}>
        {(message || working) && (
          <div
            className={"player-message " + (failed ? "has-error" : "")}
            role="status"
          >
            <span>{working ? "Preparing an MP4 playback copy…" : message}</span>
            {failed && engine !== "vlc" && data.tools.vlc && (
              <Button
                onClick={() => {
                  setEngine("vlc");
                  setFailed(false);
                }}
              >
                Use Native VLC
              </Button>
            )}
            {failed &&
              engine === "builtin" &&
              complete &&
              data.tools.ffmpeg && (
                <Button disabled={working} onClick={() => void convert()}>
                  Prepare compatible copy
                </Button>
              )}
          </div>
        )}
        <div className="seek-row">
          <span>{clock(time)}</span>
          <PlaybackTimeline
            key={`${playing.id}:${playing.index}`}
            id={playing.id}
            index={playing.index}
            time={time}
            duration={duration}
            onSeek={seek}
            previews={data.tools.ffmpeg && engine !== "external"}
          />
          <span>{clock(duration)}</span>
        </div>
        <div className="player-controls">
          <div className="transport">
            <Button
              icon="skip_previous"
              title="Previous file"
              onClick={() => onNext(-1)}
            />
            <Button
              icon="replay_10"
              title="Back 10 seconds"
              aria-label="Back 10 seconds"
              disabled={!Number.isFinite(duration) || duration <= 0 || engine === "external"}
              onClick={() => seek(position.current - 10)}
            />
            <Button
              icon={paused ? "play_arrow" : "pause"}
              title={paused ? "Play" : "Pause"}
              disabled={engine === "vlc" && !nativeReady.current}
              onClick={toggle}
            />
            <Button
              icon="forward_10"
              title="Forward 10 seconds"
              aria-label="Forward 10 seconds"
              disabled={!Number.isFinite(duration) || duration <= 0 || engine === "external"}
              onClick={() => seek(position.current + 10)}
            />
            <Button
              icon="skip_next"
              title="Next file"
              onClick={() => onNext(1)}
            />
          </div>
          <Icon name="volume_up" />
          <input
            className="volume"
            type="range"
            aria-label="Volume"
            min={0}
            max={1}
            step={0.01}
            value={volume}
            onChange={(e) => {
              const v = Number(e.target.value);
              setVolume(v);
              if (engine === "vlc") void control("volume", v);
              else if (video.current) video.current.volume = v;
            }}
          />
          <TrackMenu
            label="Playback speed"
            className="playback-speed-control"
            triggerLabel={`${rate}×`}
            tracks={[0.25, 0.5, 0.75, 1, 1.25, 1.5, 1.75, 2, 4, 8, 16].map((r) => ({
              id: r, name: `${r}×`,
            }))}
            selected={rate}
            onOpenChange={setSpeedMenuOpen}
            onSelect={(r) => {
              setRate(r);
              if (engine === "vlc") void control("rate", r);
              else if (video.current) video.current.playbackRate = r;
            }}
          />
          <div className="player-spacer" />
          {download && (
            <span className="player-download" title="Torrent download speed and progress">
              ↓ {bytes((download.live?.download_speed.mbps || 0) * 1024 * 1024)}/s · {downloadPercent}%
            </span>
          )}
          {engine === "vlc" && native?.audio.length ? (
            <TrackMenu
              label="Audio" icon="headset"
              key={`vlc:${playing.hash}:${playing.index}`}
              tracks={native.audio.map((track) => ({ ...track, name: track.id === -1 ? "Off" : track.name || `Track ${track.id}` }))}
              selected={native.audioTrack}
              onOpenChange={setAudioMenuOpen}
              onSelect={(id) => void control("audio", id)}
            />
          ) : null}
          {engine === "builtin" && complete && data.tools.ffmpeg && audioStreams.length > 0 ? (
            <TrackMenu
              label="Audio" icon="headset"
              key={`builtin:${playing.hash}:${playing.index}`}
              tracks={audioStreams.map((track, index) => ({
                id: track.index,
                name: track.tags?.title || audioLanguage(track.tags?.language) || `Track ${index + 1}`,
                detail: [track.tags?.title ? audioLanguage(track.tags?.language) : "",
                  track.codec_name.toUpperCase(), track.channels === 1 ? "Mono" : track.channels === 2 ? "Stereo" : track.channels ? `${track.channels} channels` : ""].filter(Boolean).join(" · "),
              }))}
              selected={audioTrack ?? audioStreams.find((track) => track.disposition?.default)?.index ?? audioStreams[0].index}
              disabled={working}
              onOpenChange={setAudioMenuOpen}
              onSelect={(id) => void convert(id)}
            />
          ) : null}
          {engine === "vlc" && (
            <TrackMenu
              key={`subtitles:vlc:${playing.hash}:${playing.index}`}
              label="Subtitles" icon="subtitles"
              tracks={[
                { id: -1, name: "Off" },
                ...(native?.subtitles || []).filter((track) => track.id !== -1).map((track) => ({
                  ...track, name: track.name || `Track ${track.id}`,
                })),
                ...translations,
              ]}
              selected={native?.subtitleTrack ?? -1}
              onOpenChange={setSubtitleMenuOpen}
              onSelect={(id) => void selectSubtitle(id)}
              onTranslate={openTranslation}
              onAddFile={() => void addSub()}
            />
          )}
          {engine === "builtin" && (
            <TrackMenu
              key={`subtitles:builtin:${playing.hash}:${playing.index}`}
              label="Subtitles" icon="subtitles"
              tracks={[
                { id: -1, name: "Off" },
                ...translations,
                ...(subtitleFile ? [{ id: -2, name: subtitleFile.name, detail: "Subtitle file" }] : []),
                ...(probe.streams || []).filter((stream) => stream.codec_type === "subtitle").map((track, index) => ({
                  id: track.index,
                  name: track.tags?.title || audioLanguage(track.tags?.language) || `Track ${index + 1}`,
                  detail: track.codec_name.toUpperCase(),
                })),
              ]}
              selected={activeTranslation?.id ?? subtitleTrack}
              disabled={subtitleWorking}
              onOpenChange={setSubtitleMenuOpen}
              onSelect={(id) => void selectSubtitle(id)}
              onTranslate={openTranslation}
              onAddFile={() => void addSub()}
            />
          )}
          <Button
            icon={presentation.fullscreen ? "fullscreen_exit" : "fullscreen"}
            title={presentation.fullscreen ? "Exit full screen" : "Full screen"}
            aria-pressed={presentation.fullscreen}
            onClick={() => void presentation.changeFullscreen()}
          />
        </div>
      </div>
    </section>
  );
}

function audioLanguage(code?: string) {
  if (!code || code === "und") return "";
  try { return new Intl.DisplayNames([navigator.language], { type: "language" }).of(code) || code; }
  catch { return code; }
}
