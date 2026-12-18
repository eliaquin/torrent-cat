import test from "node:test";
import { estimateSubtitles, subtitleProfiles } from "../src/subtitle-profiles.ts";
import assert from "node:assert/strict";
import { shouldHideControls, CONTROL_IDLE_MS, resolvePlaybackEngine, createNativeSeekHandler, createPlaybackBookmarks, createVideoClickHandler, handlePlayerEscape, preferredTranslation, resumePosition, subtitleDurationError, translationOptions } from "../src/player-controls.ts";

test("finishing a video clears its resume point even before the next library snapshot", () => {
  const bookmarks = createPlaybackBookmarks();
  const snapshot = { "show:0": 1416, "show:1": 315 };
  assert.equal(bookmarks.read("show:0", snapshot), 1416);
  // VLC may stop its clock early or no longer report the duration at EOF.
  assert.deepEqual(bookmarks.save("show:0", 1418, 0, true), { key: "show:0", position: 0 });
  assert.equal(bookmarks.read("show:0", snapshot), 0);
  assert.equal(bookmarks.read("show:1", snapshot), 315);
  bookmarks.save("show:0", 19, 1420, false);
  assert.equal(bookmarks.read("show:0", snapshot), 19);
});

test("leaving on the final frame before the end event and opening old bookmarks both start at zero", () => {
  const bookmarks = createPlaybackBookmarks();
  assert.equal(bookmarks.save("clip:0", 59.6, 60, false).position, 0);
  assert.equal(resumePosition(59.6, 60), 0);
  assert.equal(resumePosition(60, 60), 0);
  assert.equal(resumePosition(60.1, 60), 0);
  assert.equal(resumePosition(58.9, 60), 58.9);
  assert.equal(resumePosition(25, 0), 25);
});

test("subtitle duration uses the configured minutes and 0 removes the limit", () => {
  assert.equal(subtitleDurationError(1800, 30), "");
  assert.match(subtitleDurationError(1800.01, 30), /30-minute.*Preferences/);
  assert.match(subtitleDurationError(601, 10), /10-minute/);
  assert.equal(subtitleDurationError(5400, 90), "");
  assert.equal(subtitleDurationError(14400, 0), "");
  for (const seconds of [NaN, Infinity, 0, -1]) assert.match(subtitleDurationError(seconds, 0), /duration/);
});

test("reopening selects the saved name across fresh media URLs and honors switching away", () => {
  const spanish = { name: "Spanish (Latin America) · Audio 1 · abc12345", label: "Español", url: "new-url" };
  const french = { name: "French · Audio 1 · 12345678", label: "French", url: "another-url" };
  const tracks = [french, spanish];
  assert.equal(preferredTranslation(tracks, null, "Spanish (Latin America)"), spanish);
  assert.equal(preferredTranslation(tracks, french.name, "Spanish (Latin America)"), french);
  assert.equal(preferredTranslation(tracks, "", "Spanish (Latin America)"), undefined);
  assert.equal(preferredTranslation([spanish], null, "Spanish"), spanish);
  assert.equal(preferredTranslation([], spanish.name, "Spanish"), undefined);
});

test("saved tracks stay available in the menu without duplicating loaded VLC tracks", () => {
  const tracks = ["one", "two"].map((url) => ({ name: url, label: "Español", url }));
  const options = translationOptions(tracks);
  assert.deepEqual(options.map((t) => t.id), [-3, -4]);
  assert.deepEqual(translationOptions(tracks, [{ translation: "one" }]), [options[1]]);
  assert.equal(translationOptions(tracks, [{ translation: "old-session" }]).length, 2);
});

test("rapid VLC scrubbing sends only the last position and invalidates older polls", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const calls = [];
  const handler = createNativeSeekHandler(async (position) => { calls.push(position); });
  const before = handler.statusToken;
  assert.notEqual(before, undefined);
  for (let i = 100; i >= 0; i--) {
    handler.seek(i);
    t.mock.timers.tick(10);
  }
  assert.deepEqual(calls, []);
  assert.equal(handler.statusToken, undefined);
  t.mock.timers.tick(120);
  await Promise.resolve();
  assert.deepEqual(calls, [0]);
  assert.notEqual(handler.statusToken, undefined);
  assert.notEqual(handler.statusToken, before);
});

test("a slow VLC restart only queues the newest seek and waits for dragging to stop", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const calls = [];
  const handler = createNativeSeekHandler((position) => {
    const { promise, resolve } = Promise.withResolvers();
    calls.push({ position, resolve });
    return promise;
  });
  for (const position of [40, 10, 90]) {
    handler.seek(position);
    t.mock.timers.tick(120);
  }
  assert.equal(handler.statusToken, undefined);
  assert.equal(calls.length, 1);
  calls[0].resolve();
  await Promise.resolve();
  assert.deepEqual(calls.map((c) => c.position), [40, 90]);
  handler.seek(20);
  calls[1].resolve();
  await Promise.resolve();
  assert.equal(calls.length, 2);
  t.mock.timers.tick(120);
  assert.equal(calls[2].position, 20);
  calls[2].resolve();
  await Promise.resolve();
  assert.notEqual(handler.statusToken, undefined);
});

test("leaving playback discards a queued seek even if VLC is still restarting", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const { promise, resolve } = Promise.withResolvers();
  const apply = t.mock.fn(() => promise);
  const handler = createNativeSeekHandler(apply);
  handler.seek(1);
  t.mock.timers.tick(120);
  handler.seek(2);
  t.mock.timers.tick(120);
  handler.cancel();
  resolve();
  await Promise.resolve();
  t.mock.timers.tick(500);
  assert.equal(apply.mock.callCount(), 1);
});

test("Escape exits fullscreen first, then leaves windowed playback", async () => {
  let fullscreen = true;
  const calls = [];
  const actions = {
    isFullscreen: async () => fullscreen,
    exitFullscreen: async () => { calls.push("exit-fullscreen"); fullscreen = false; },
    back: () => calls.push("back"),
  };
  await handlePlayerEscape({ ...actions, fullscreen });
  assert.deepEqual(calls, ["exit-fullscreen"]);
  await handlePlayerEscape({ ...actions, fullscreen });
  assert.deepEqual(calls, ["exit-fullscreen", "back"]);
});

for (const [rendered, native] of [[false, true], [true, false]]) {
  test(`Escape stays in the video during a fullscreen transition (${rendered}/${native})`, async () => {
    const calls = [];
    await handlePlayerEscape({
      fullscreen: rendered,
      isFullscreen: async () => native,
      exitFullscreen: async () => { calls.push("exit-fullscreen"); },
      back: () => calls.push("back"),
    });
    assert.deepEqual(calls, ["exit-fullscreen"]);
  });
}

test("a failed fullscreen query does not leave playback", async () => {
  const calls = [];
  await assert.rejects(handlePlayerEscape({
    fullscreen: false,
    isFullscreen: async () => { throw new Error("Window unavailable"); },
    exitFullscreen: async () => { calls.push("exit-fullscreen"); },
    back: () => calls.push("back"),
  }), /Window unavailable/);
  assert.deepEqual(calls, []);
});

test("single video clicks toggle playback", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  let paused = false;
  const handler = createVideoClickHandler(() => { paused = !paused; });
  handler.click(1);
  t.mock.timers.tick(300);
  assert.equal(paused, true);
  handler.click(1);
  t.mock.timers.tick(300);
  assert.equal(paused, false);
});

test("double-clicking for fullscreen does not toggle playback", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const toggle = t.mock.fn();
  const handler = createVideoClickHandler(toggle);
  handler.click(1);
  t.mock.timers.tick(100);
  handler.click(2);
  handler.cancel();
  t.mock.timers.tick(500);
  assert.equal(toggle.mock.callCount(), 0);
});

test("leaving the video cancels pending playback clicks", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const toggle = t.mock.fn();
  const handler = createVideoClickHandler(toggle);
  handler.click(1);
  handler.cancel();
  t.mock.timers.tick(500);
  assert.equal(toggle.mock.callCount(), 0);
});

const playing = {
  fullscreen: true, paused: false, blocked: false, hovered: false,
  focused: false, dragging: false, lastActivity: 1000, now: 1000,
};

test("fullscreen playback hides controls after two seconds of inactivity", () => {
  assert.equal(shouldHideControls({ ...playing, now: 1000 + CONTROL_IDLE_MS - 1 }), false);
  assert.equal(shouldHideControls({ ...playing, now: 1000 + CONTROL_IDLE_MS }), true);
  assert.equal(shouldHideControls({ ...playing, now: 9000, lastActivity: 8999 }), false);
});

test("windowed playback hides controls after two seconds and reveals them on activity", () => {
  const windowed = { ...playing, fullscreen: false };
  assert.equal(shouldHideControls({ ...windowed, now: 1000 + CONTROL_IDLE_MS - 1 }), false);
  assert.equal(shouldHideControls({ ...windowed, now: 1000 + CONTROL_IDLE_MS }), true);
  assert.equal(shouldHideControls({ ...windowed, now: 9000, lastActivity: 8999 }), false);
});

for (const reason of ["paused", "blocked", "hovered", "focused", "dragging"]) {
  for (const fullscreen of [true, false]) {
    test(`${fullscreen ? "fullscreen" : "windowed"} controls stay accessible while ${reason}`, () => {
      assert.equal(shouldHideControls({ ...playing, fullscreen, now: 9000, [reason]: true }), false);
    });
  }
}

test("VLC preference falls back when unavailable and resumes when installed", () => {
  assert.equal(resolvePlaybackEngine("vlc", false), "builtin");
  assert.equal(resolvePlaybackEngine("vlc", true), "vlc");
});

test("explicit built-in and external player choices are preserved", () => {
  for (const available of [true, false]) {
    assert.equal(resolvePlaybackEngine("builtin", available), "builtin");
    assert.equal(resolvePlaybackEngine("external", available), "external");
  }
});

test("subtitle estimates account for review and reused speech", () => {
  const model = "gpt-6.3-astra";
  assert.deepEqual(Object.keys(subtitleProfiles), ["economy", "balanced", "quality"]);
  const amounts = Object.keys(subtitleProfiles).map((profile) => estimateSubtitles(7200, profile, model));
  assert.ok(amounts[0] > 0 && amounts[0] < amounts[1] && amounts[1] < amounts[2]);
  const audio = estimateSubtitles(7200, "balanced", model, "gpt-transcribe");
  assert.ok(Math.abs(audio - amounts[1] - 0.54) < 0.0001);
  assert.equal(estimateSubtitles(NaN, "balanced", model), null);
  assert.equal(estimateSubtitles(7200, "balanced", "unknown"), null);
  assert.equal(estimateSubtitles(7200, "balanced", model, "unknown"), null);
});
