export const CONTROL_IDLE_MS = 2000;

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
