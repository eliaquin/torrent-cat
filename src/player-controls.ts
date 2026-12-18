export const CONTROL_IDLE_MS = 2000;

// VLC's last clock sample can precede EOF by several hundred milliseconds.
export function resumePosition(time: number, duration: number, ended = false) {
  if (ended || (duration > 0 && time >= duration - 1)) return 0;
  return time;
}

export function createPlaybackBookmarks() {
  // The library snapshot can still contain the previous time on a quick reopen.
  const recent = new Map<string, number>();
  return {
    read(key: string, positions: Record<string, number>) {
      return recent.get(key) ?? positions[key] ?? 0;
    },
    save(key: string, time: number, duration: number, ended: boolean) {
      const position = resumePosition(time, duration, ended);
      recent.set(key, position);
      return { key, position };
    },
  };
}

export function subtitleDurationError(seconds: number, maxMinutes: number) {
  if (!Number.isFinite(seconds) || seconds <= 0) return "Could not determine video duration.";
  if (maxMinutes > 0 && seconds > maxMinutes * 60) {
    return `This video exceeds the ${maxMinutes}-minute limit. Change it in Preferences → Subtitles.`;
  }
  return "";
}

export type TranslationTrack = {
  url: string;
  name: string;
  label: string;
  warnings?: number;
  originals?: string[];
  unreviewed?: string[];
};

export function preferredTranslation(tracks: TranslationTrack[], remembered: string | null, language: string) {
  // An empty string means the viewer explicitly switched away from translations.
  if (remembered === "") return undefined;
  return tracks.find((track) => track.name === remembered)
    ?? tracks.find((track) => track.name.startsWith(language + " · "))
    ?? (tracks.length === 1 ? tracks[0] : undefined);
}

export function translationOptions(tracks: TranslationTrack[], native: { translation?: string }[] = []) {
  // -1 is Off and -2 is reserved for a manually opened file.
  return tracks.flatMap((track, i) => native.some((t) => t.translation === track.url) ? [] : [{
    id: -3 - i, name: track.label, detail: track.name, url: track.url,
  }]);
}

export function createNativeSeekHandler(apply: (position: number) => Promise<void>) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let target: number | undefined;
  let busy = false;
  let revision = 0;

  // An unavailable torrent piece can turn a seek into a full VLC restart.
  // Keep only the latest destination while the previous restart finishes.
  const flush = async () => {
    if (busy || timer !== undefined || target === undefined) return;
    const position = target;
    target = undefined;
    busy = true;
    try {
      await apply(position);
    } finally {
      busy = false;
      if (target !== undefined) void flush();
    }
  };
  return {
    seek(position: number) {
      revision++;
      target = position;
      clearTimeout(timer);
      timer = setTimeout(() => {
        timer = undefined;
        void flush();
      }, 120);
    },
    // A status request started before a drag can finish after the seek.
    get statusToken() {
      return busy || target !== undefined ? undefined : revision;
    },
    cancel() {
      clearTimeout(timer);
      timer = undefined;
      target = undefined;
      revision++;
    },
  };
}

export async function handlePlayerEscape(actions: {
  fullscreen: boolean;
  isFullscreen: () => Promise<boolean>;
  exitFullscreen: () => Promise<void>;
  back: () => void;
}) {
  // The rendered state covers macOS starting an exit before its query returns;
  // the native query covers entry before the fullscreen poll updates the UI.
  if (actions.fullscreen || await actions.isFullscreen()) {
    await actions.exitFullscreen();
  } else {
    actions.back();
  }
}

export function createVideoClickHandler(toggle: () => void) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const cancel = () => {
    clearTimeout(timer);
    timer = undefined;
  };
  return {
    cancel,
    click(detail: number) {
      cancel();
      // Let the second click claim the gesture for fullscreen.
      if (detail > 1) return;
      timer = setTimeout(() => {
        timer = undefined;
        toggle();
      }, 300);
    },
  };
}

export function resolvePlaybackEngine(
  preferred: "builtin" | "vlc" | "external",
  vlcAvailable: boolean,
): "builtin" | "vlc" | "external" {
  return preferred === "vlc" && !vlcAvailable ? "builtin" : preferred;
}

export function shouldHideControls(state: {
  paused: boolean;
  blocked: boolean;
  hovered: boolean;
  focused: boolean;
  dragging: boolean;
  lastActivity: number;
  now: number;
}) {
  return !state.paused && !state.blocked &&
    !state.hovered && !state.focused && !state.dragging &&
    state.now - state.lastActivity >= CONTROL_IDLE_MS;
}
