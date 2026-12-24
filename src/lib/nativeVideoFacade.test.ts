import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

import { usePlayerStore } from "../store/usePlayerStore";
import { attachFacade, detachFacade, isNativePlayerFloating, type NativeState } from "./nativeVideoFacade";

const PLAYING: NativeState = {
  time: 5,
  duration: 100,
  rate: 1,
  playing: true,
  waiting: false,
  ready: true,
  failed: false,
  error: "",
  ended: false,
  width: 1920,
  height: 1080,
  bufferedEnd: 20,
  pipPossible: true,
  floating: false,
  notes: [],
};

let state: NativeState;
let video: HTMLVideoElement;
const onNote = vi.fn();

beforeEach(() => {
  vi.useFakeTimers();
  state = PLAYING;
  invoke.mockReset();
  invoke.mockImplementation((command: string) => Promise.resolve(command === "native_player_state" ? state : undefined));
  onNote.mockReset();
  document.body.innerHTML = '<div id="flow-player-root"><video></video></div>';
  video = document.querySelector("video")!;
  HTMLMediaElement.prototype.pause = vi.fn();
  usePlayerStore.setState({ isPlaying: true });
  attachFacade(video, {
    time: 5,
    autoplay: true,
    rate: 1,
    volume: 1,
    muted: false,
    onFailed: vi.fn(),
    onGone: vi.fn(),
    onNote,
  });
});

afterEach(() => {
  detachFacade();
  vi.useRealTimers();
});

describe("nativeVideoFacade", () => {
  it("takes a pause from the floating window as the viewer's, not as an interruption to play on from", async () => {
    await vi.advanceTimersByTimeAsync(1500);
    const paused = vi.fn();
    video.addEventListener("pause", paused);
    state = { ...PLAYING, playing: false, rate: 0 };
    await vi.advanceTimersByTimeAsync(300);
    // The page's own player plays again on a `pause` event it did not ask for, so the wish has to change first.
    expect(usePlayerStore.getState().isPlaying).toBe(false);
    expect(paused).not.toHaveBeenCalled();
    // What the page's player then does.
    video.pause();
    expect(video.paused).toBe(true);
    expect(paused).toHaveBeenCalledTimes(1);
  });

  it("tells the page when the video starts and stops floating", async () => {
    const changed = vi.fn();
    video.addEventListener("webkitpresentationmodechanged", changed);
    state = { ...PLAYING, floating: true };
    await vi.advanceTimersByTimeAsync(300);
    expect(isNativePlayerFloating()).toBe(true);
    expect(changed).toHaveBeenCalledTimes(1);
    detachFacade();
    expect(isNativePlayerFloating()).toBe(false);
    expect(changed).toHaveBeenCalledTimes(2);
  });

  it("passes on what the native side noted", async () => {
    state = { ...PLAYING, notes: ["PiP did start"] };
    await vi.advanceTimersByTimeAsync(300);
    expect(onNote).toHaveBeenCalledWith("PiP did start");
  });
});
