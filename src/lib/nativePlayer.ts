import { invoke } from "@tauri-apps/api/core";
import { platform } from "@tauri-apps/plugin-os";
import { useUiStore } from "../store/useUiStore";
import { usePlayerStore } from "../store/usePlayerStore";
import { getSettingValue } from "../store/useAppSettingsStore";
import { buildPlaylists, type NativePlaylists } from "./nativeHls";
import { dbg, playerVideo } from "./nativePip";
import { pickNativeSource, type NativeSource } from "./nativeSource";
import { attachFacade, detachFacade, isFacadePending, isNativePlayerReady, markNativeOpened, pendingStartTime, snapshotSettings, wantsPlayback } from "./nativeVideoFacade";
import { SETTINGS } from "./settings/schema";
import { resolveStreamInfo } from "./streamResolution";
import type { StreamInfo, StreamVariant } from "../types/video";

/**
 * The native player (src-tauri/src/ios_player.rs). When a video opens, its picture is drawn by a native
 * AVPlayer BEHIND the web view, which is made see-through where the player is, so that a swipe up out of the
 * app floats the video by itself, as a web `<video>` cannot. The page's own controls, gestures and subtitles
 * stay on top and drive it through a stand-in for the `<video>` element (nativeVideoFacade.ts).
 *
 * It starts by itself for every video it can play: an H.264 MP4 (AVPlayer cannot read VP9 or AV1 from
 * YouTube's WebM), on its own if it carries sound, otherwise joined to the AAC audio file. For any other
 * video, or if the native player does not start or fails, the page's own player carries on as before, and
 * the web Picture in Picture path in nativePip.ts applies.
 *
 * The in-app mini player floats over other pages, which would hide a picture behind the web view, so there the
 * native picture goes in front of it instead, with openings where the mini player's buttons are.
 *
 * A small switch, bottom right while a video is open, turns it off and on (kept across launches).
 */
const ON_IOS = (() => {
  try {
    return platform() === "ios";
  } catch {
    return false;
  }
})();

const SWITCH_ID = "flow-native-player-switch";
const STYLE_ID = "flow-native-player-hole";
const HOLE_ATTR = "data-flow-native-hole";
const COVER_ATTR = "data-flow-native-cover";
const SETTING_KEY = "flow.nativePlayer";
/** Frames the player may be missing from the page before the native one is closed (about 0.7 s). */
const MISSING_FRAMES = 40;
/** How long the native player has to load the video before the page's own player takes over again. */
const START_TIMEOUT_MS = 9000;
/** An element this much of the player's box, painting a solid background or an image, hides the picture. */
const COVER_AREA = 0.85;
const COVER_SCAN_FRAMES = 30;
/** How often to look whether something in the page (a dialog, a menu) lies over the mini player. */
const OVERLAY_SCAN_FRAMES = 6;
/** How long the native side has to build its player from the two files before giving up. */
const OPEN_TIMEOUT_MS = 30000;

type Box = { x: number; y: number; width: number; height: number };
type Frame = Box & {
  radius: number;
  /** In front of the web view rather than behind it. */
  onTop: boolean;
  /** Round openings in a picture that is in front, from its top left. */
  cutouts: Box[];
};
type CloseReason = "reopen" | "audio-changed" | "user" | "video-changed" | "failed" | "gone";

let active = false;
let busy = false;
let switchButton: HTMLButtonElement | null = null;
let openedVideoId: string | null = null;
/** Whether the open video was given to the native player as playlists. */
let openedWithPlaylists = false;
let openedAt = 0;
let openedQuality = "";
let openedInfo: StreamInfo | null = null;
let openedAudioUrl: string | null = null;
let miniCovered = false;
let lastFrameKey = "";
let missingFrames = 0;
let frameCount = 0;
let lastCoverReport = "";
/** When the native player reopens (other audio), whether it should carry on playing. */
let reopenPlaying: boolean | null = null;
/** Set once playlists have failed here: from then on the two files are joined, the slow way that works. */
let avoidPlaylists = false;
/** Videos the native player has already been tried on this launch: a failure is not retried in a loop. */
const attempted = new Set<string>();

function enabled(): boolean {
  try {
    return localStorage.getItem(SETTING_KEY) !== "off";
  } catch {
    return true;
  }
}

function setEnabled(on: boolean) {
  try {
    localStorage.setItem(SETTING_KEY, on ? "on" : "off");
  } catch {
    // Not kept this time.
  }
}

function playerRoot(): HTMLElement | null {
  return document.getElementById("flow-player-root");
}

function playerContent(): HTMLElement | null {
  return playerRoot()?.querySelector<HTMLElement>("[data-player-content]") ?? null;
}

function currentVideoId(): string | null {
  return usePlayerStore.getState().currentVideo?.id ?? null;
}

/** The address of the sound the page's player has picked, when it plays sound from a file of its own. */
function menuAudioUrl(): string | null {
  return playerRoot()?.querySelector("audio")?.getAttribute("src") ?? null;
}

function pickSource(info: StreamInfo): NativeSource | null {
  return pickNativeSource(info, getSettingValue(SETTINGS.PREFERRED_AUDIO_LANGUAGE) || "original", menuAudioUrl());
}

/** Whether the player is the small floating one inside the app, over other pages. */
function isMini(): boolean {
  const { videoPlayerMode, isVideoFullscreen } = usePlayerStore.getState();
  return videoPlayerMode === "pip" && !isVideoFullscreen;
}

function describeVariants(variants: StreamVariant[]): string {
  return variants
    .slice(0, 6)
    .map((variant) => `${variant.qualityLabel} ${variant.mimeType ?? "?"} audio=${variant.hasAudio}`)
    .join(" | ");
}

function isClear(color: string): boolean {
  return color === "transparent" || /^rgba\(\s*\d+,\s*\d+,\s*\d+,\s*0\s*\)$/.test(color);
}

/** The opacity of a CSS colour, 0 to 1. */
function alphaOf(color: string): number {
  if (isClear(color)) return 0;
  const match = /rgba\(\s*\d+,\s*\d+,\s*\d+,\s*([\d.]+)\s*\)/.exec(color);
  return match ? Number(match[1]) : 1;
}

/** The page's own background as red, green, blue from 0 to 1, for what shows around the hole. */
function pageBackdrop(): [number, number, number] {
  for (const element of [document.body, document.documentElement]) {
    const color = getComputedStyle(element).backgroundColor;
    const match = /rgba?\(\s*(\d+),\s*(\d+),\s*(\d+)/.exec(color);
    if (match && alphaOf(color) > 0.5) return [Number(match[1]) / 255, Number(match[2]) / 255, Number(match[3]) / 255];
  }
  return [0, 0, 0];
}

/** Where the player is on the page. The content box is the one that clips the picture. */
function currentFrame(): Frame | null {
  const content = playerContent();
  if (!content) return null;
  const rect = content.getBoundingClientRect();
  if (rect.width < 1 || rect.height < 1) return null;
  const box = { x: rect.left, y: rect.top, width: rect.width, height: rect.height };
  if (!isMini() || miniCovered) return { ...box, radius: cornerRadius(content), onTop: false, cutouts: [] };
  const outer = content.closest("[data-flow-player-frame]");
  const cutouts = [...content.querySelectorAll("[data-mini-controls] button")].map((button) => {
    const at = button.getBoundingClientRect();
    return { x: at.left - rect.left, y: at.top - rect.top, width: at.width, height: at.height };
  });
  return { ...box, radius: Math.max(cornerRadius(content), outer ? cornerRadius(outer) : 0), onTop: true, cutouts };
}

function cornerRadius(element: Element): number {
  return Number.parseFloat(getComputedStyle(element).borderTopLeftRadius) || 0;
}

/** Whether something else in the page lies over the middle of the player. */
function isCoveredByPage(): boolean {
  const content = playerContent();
  const frame = content?.closest("[data-flow-player-frame]");
  if (!content || !frame) return false;
  const rect = content.getBoundingClientRect();
  const top = document.elementFromPoint(rect.left + rect.width / 2, rect.top + rect.height / 2);
  return top !== null && !frame.contains(top);
}

function describe(element: Element): string {
  const classes = typeof element.className === "string" ? element.className.trim().split(/\s+/).slice(0, 2).join(".") : "";
  return `${element.tagName.toLowerCase()}${classes ? `.${classes}` : ""}`;
}

/**
 * Makes a hole in the page where the player is, so that the native picture behind the web view shows
 * through: the player's own box, every element around it that paints a background, and anything inside the
 * box that covers it with a solid colour or an image (a poster, a frame-hold canvas, a loading backdrop).
 * Gradients stay: they are the darkening behind the controls. Run again now and then, because React can
 * swap these elements.
 */
/** What an element's own (inline) background looked like before the hole, to put back. */
const heldBackgrounds = new Map<HTMLElement, { color: [string, string]; image: [string, string] }>();

/**
 * Takes an element's background away with inline `!important`, which beats every rule in the page's own
 * stylesheets (a selector with more weight than ours cannot undo it). Set again on every pass, because
 * React can rewrite an element's style.
 */
function clearBackground(element: HTMLElement) {
  element.setAttribute(HOLE_ATTR, "");
  const style = element.style;
  if (!heldBackgrounds.has(element)) {
    heldBackgrounds.set(element, {
      color: [style.getPropertyValue("background-color"), style.getPropertyPriority("background-color")],
      image: [style.getPropertyValue("background-image"), style.getPropertyPriority("background-image")],
    });
  }
  style.setProperty("background-color", "transparent", "important");
  style.setProperty("background-image", "none", "important");
}

function releaseBackgrounds() {
  for (const [element, before] of heldBackgrounds) {
    const put = (name: string, [value, priority]: [string, string]) =>
      value ? element.style.setProperty(name, value, priority) : element.style.removeProperty(name);
    put("background-color", before.color);
    put("background-image", before.image);
  }
  heldBackgrounds.clear();
}

/** The box that holds the whole player. It floats over the page, it is not inside the part it covers. */
function playerFrame(): HTMLElement | null {
  const root = playerRoot();
  return root?.closest<HTMLElement>("[data-flow-player-frame]") ?? root;
}

/**
 * Clears what lies UNDER the player. The player floats over the page, so clearing its own backgrounds and its
 * parents' is not enough: the watch page keeps a black placeholder box in the same spot, and that box was what
 * showed through the hole instead of the video.
 */
function clearBehind(frameElement: HTMLElement) {
  const box = frameElement.getBoundingClientRect();
  if (box.width < 1 || box.height < 1) return;
  const spots = [0.02, 0.25, 0.5, 0.75, 0.98];
  for (const across of spots) {
    for (const down of spots) {
      // Listed from the top: whatever comes after the player's own elements is behind it.
      let belowPlayer = false;
      for (const element of document.elementsFromPoint(box.left + box.width * across, box.top + box.height * down)) {
        if (frameElement.contains(element)) {
          belowPlayer = true;
          continue;
        }
        if (!belowPlayer) continue;
        if (element.matches("img, canvas, video, svg, picture, iframe")) {
          element.setAttribute(COVER_ATTR, "");
        } else if (element instanceof HTMLElement) {
          const style = getComputedStyle(element);
          if (style.backgroundImage !== "none" || alphaOf(style.backgroundColor) > 0) clearBackground(element);
        }
      }
    }
  }
}

/** Page parts hidden while the player fills the screen, with what their own `visibility` was. */
const heldHidden = new Map<HTMLElement, [string, string]>();

/** Menus, dialogs, toasts and the log sit above the player and must stay. */
function isAbovePlayer(element: HTMLElement): boolean {
  if (element.id === SWITCH_ID) return true;
  if (Number.parseInt(getComputedStyle(element).zIndex, 10) >= 300) return true;
  const overlay = '[role="dialog"], [role="menu"], [role="listbox"], [role="alert"], [role="status"]';
  return element.matches(overlay) || element.querySelector(overlay) !== null;
}

/**
 * Fullscreen: the whole page is under the player, text and all, and a see-through player would show it
 * instead of the video. Hide every part of the page that is not the player or above it.
 */
function hidePageBehind(frameElement: HTMLElement) {
  for (let node: HTMLElement = frameElement; node.parentElement && node !== document.body; node = node.parentElement) {
    for (const sibling of node.parentElement.children) {
      if (sibling === node || !(sibling instanceof HTMLElement) || heldHidden.has(sibling) || isAbovePlayer(sibling)) continue;
      heldHidden.set(sibling, [sibling.style.getPropertyValue("visibility"), sibling.style.getPropertyPriority("visibility")]);
      sibling.style.setProperty("visibility", "hidden", "important");
    }
  }
}

function showPageBehind() {
  for (const [element, [value, priority]] of heldHidden) {
    if (value) element.style.setProperty("visibility", value, priority);
    else element.style.removeProperty("visibility");
  }
  heldHidden.clear();
}

function applyHole(scanInside: boolean) {
  if (!document.getElementById(STYLE_ID)) {
    const style = document.createElement("style");
    style.id = STYLE_ID;
    style.textContent =
      `[${HOLE_ATTR}]{background:transparent !important;background-image:none !important}` +
      `[${COVER_ATTR}]{opacity:0 !important}` +
      "#flow-player-root video{opacity:0 !important}";
    document.head.appendChild(style);
  }
  const root = playerRoot();
  const content = playerContent();
  if (isMini()) {
    // Nothing to see through to: behind the mini player is another page, and its own box stays black.
    for (const element of document.querySelectorAll(`[${HOLE_ATTR}]`)) element.removeAttribute(HOLE_ATTR);
    releaseBackgrounds();
    showPageBehind();
    return;
  }
  if (content) clearBackground(content);
  for (let element: HTMLElement | null = root; element; element = element.parentElement) {
    const style = getComputedStyle(element);
    if (style.backgroundImage !== "none" || alphaOf(style.backgroundColor) > 0) clearBackground(element);
  }
  const frameElement = playerFrame();
  if (frameElement) {
    if (usePlayerStore.getState().isVideoFullscreen) hidePageBehind(frameElement);
    else showPageBehind();
    clearBehind(frameElement);
  }
  if (!scanInside || !content) return;
  const box = content.getBoundingClientRect();
  const boxArea = box.width * box.height;
  const found: string[] = [];
  for (const element of content.querySelectorAll<HTMLElement>("*")) {
    if (element instanceof HTMLVideoElement || element.id === SWITCH_ID) continue;
    const rect = element.getBoundingClientRect();
    if (rect.width * rect.height < boxArea * COVER_AREA) continue;
    if (element instanceof HTMLImageElement || element instanceof HTMLCanvasElement) {
      element.setAttribute(COVER_ATTR, "");
      found.push(`hide ${describe(element)}`);
      continue;
    }
    const style = getComputedStyle(element);
    if (alphaOf(style.backgroundColor) >= COVER_AREA || style.backgroundImage.includes("url(")) {
      clearBackground(element);
      found.push(`clear ${describe(element)}`);
    }
  }
  const report = found.join(", ");
  if (report !== lastCoverReport) {
    lastCoverReport = report;
    dbg(`native hole: ${report || "nothing inside the player covers it"}`);
  }
}

/** Writes to the log what paints over the middle of the player, and what the native view looks like. */
function probeHole() {
  const frame = currentFrame();
  if (!frame) return;
  const stack = document
    .elementsFromPoint(frame.x + frame.width / 2, frame.y + frame.height / 2)
    .filter((element) => element.id !== SWITCH_ID)
    .map((element) => {
      const style = getComputedStyle(element);
      const bg = alphaOf(style.backgroundColor) > 0 ? ` bg=${style.backgroundColor}` : "";
      const image = style.backgroundImage !== "none" ? " image" : "";
      const opacity = Number(style.opacity) < 1 ? ` opacity=${style.opacity}` : "";
      return `${describe(element)}${bg}${image}${opacity}`;
    })
    .slice(0, 8);
  dbg(`native hole probe: over the player's middle, top first: ${stack.join(" > ")}`);
  void invoke<string>("native_player_probe")
    .then((line) => dbg(`native view: ${line}`))
    .catch(() => {});
}

function removeHole() {
  releaseBackgrounds();
  showPageBehind();
  document.getElementById(STYLE_ID)?.remove();
  for (const element of document.querySelectorAll(`[${HOLE_ATTR}], [${COVER_ATTR}]`)) {
    element.removeAttribute(HOLE_ATTR);
    element.removeAttribute(COVER_ATTR);
  }
  lastCoverReport = "";
}

/** Keeps the native picture where the page's player is, and closes it when the page's player goes. */
function track() {
  if (!active) return;
  frameCount += 1;
  if (currentVideoId() !== openedVideoId) {
    void closeNative("video-changed");
    return;
  }
  if (!isNativePlayerReady() && performance.now() - openedAt > START_TIMEOUT_MS) {
    if (openedWithPlaylists && openedVideoId && retryWithoutPlaylists(openedVideoId, "not loaded in time")) return;
    dbg("native: did not load in time, back to the web player");
    toast("Native player did not start; using the normal player.");
    void closeNative("failed");
    return;
  }
  if (openedInfo && frameCount % COVER_SCAN_FRAMES === 0) {
    const wanted = pickSource(openedInfo);
    if (wanted && wanted.audioUrl !== openedAudioUrl) {
      attempted.delete(openedVideoId ?? "");
      void closeNative("audio-changed");
      return;
    }
  }
  if (frameCount % OVERLAY_SCAN_FRAMES === 0) miniCovered = isMini() && isCoveredByPage();
  const frame = currentFrame();
  if (!frame) {
    missingFrames += 1;
    if (missingFrames > MISSING_FRAMES) {
      void closeNative("gone");
      return;
    }
  } else {
    missingFrames = 0;
    const key = JSON.stringify(frame, (_, value) => (typeof value === "number" ? value.toFixed(1) : value));
    if (key !== lastFrameKey) {
      lastFrameKey = key;
      void invoke("native_player_set_frame", { frame }).catch(() => {});
    }
    if (frameCount % COVER_SCAN_FRAMES === 0) applyHole(true);
    else if (frameCount % 10 === 0) applyHole(false);
  }
  window.requestAnimationFrame(track);
}

function toast(message: string) {
  useUiStore.getState().showToast({ variant: "error", message, durationMs: 6000 });
}

/**
 * The native player could not play what it was given. If that was playlists, open the video again the other
 * way, without the web player playing in between. Returns false when there is nothing else to try.
 */
function retryWithoutPlaylists(videoId: string, why: string): boolean {
  if (avoidPlaylists) return false;
  avoidPlaylists = true;
  dbg(`native: playlists did not play (${why}), joining the files instead`);
  attempted.delete(videoId);
  void closeNative("reopen");
  return true;
}

/** Hands the page's video back to the web player (it was only standing in), where it had got to. */
function giveBack(reason: "video-changed" | "no-source" | "failed") {
  const last = detachFacade();
  const video = playerVideo();
  // A different video has its own state, and the next one is picked up straight away.
  if (!video || reason === "video-changed") return;
  if (Number.isFinite(last.time) && last.time > 0.3) video.currentTime = last.time;
  if (last.playing) void video.play().catch(() => {});
}

/**
 * Makes the native player the player for the video that has just opened. The page's video stands in for it
 * from this very moment, showing "loading", so the web player never plays and there is nothing to hand over
 * later. The native player opens (a second or two: it reads the video and audio files first) and starts at
 * the resume position, playing if the page wanted it to.
 */
async function openNative(videoId: string): Promise<boolean> {
  const video = playerVideo();
  const firstFrame = currentFrame();
  if (!video || !firstFrame) {
    dbg("native: the player is not on the page yet");
    attempted.delete(videoId);
    return false;
  }
  const pressedAt = performance.now();
  const settings = snapshotSettings(video);
  const wantsToPlay = reopenPlaying ?? settings.autoplay;
  reopenPlaying = null;
  const startedAt = Number.isFinite(video.currentTime) ? video.currentTime : 0;
  attachFacade(
    video,
    {
      time: startedAt,
      ...settings,
      autoplay: wantsToPlay,
      onFailed: (message) => {
        if (openedWithPlaylists && retryWithoutPlaylists(videoId, message)) return;
        dbg(`native: failed: ${message}`);
        toast(`Native player failed (${message}); using the normal player.`);
        void closeNative("failed");
      },
      onGone: () => void closeNative("gone"),
      onNote: (note) => dbg(`native pip: ${note}`),
    },
    { pending: true },
  );

  let info: StreamInfo;
  let source: NativeSource | null;
  let resolvedAt = pressedAt;
  let indexedAt = pressedAt;
  try {
    info = await resolveStreamInfo(videoId);
    resolvedAt = performance.now();
    if (currentVideoId() !== videoId) {
      giveBack("video-changed");
      return false;
    }
    source = pickSource(info);
    if (!source) {
      dbg(
        `native: no H.264 MP4 with AAC audio in the wanted language, web player stays. Streams: ${describeVariants(info.variants ?? [])}` +
          ` | audio: ${(info.audioTracks ?? []).map((track) => `${track.languageCode ?? "?"} ${track.mimeType ?? "?"}`).join(", ") || "none"}`,
      );
      giveBack("no-source");
      return false;
    }
    let playlists: NativePlaylists | null = null;
    const variant = (info.variants ?? []).find((entry) => entry.localUrl === source?.url);
    const track = (info.audioTracks ?? []).find((entry) => entry.localUrl === source?.audioUrl);
    if (!avoidPlaylists && variant && track) {
      try {
        playlists = await buildPlaylists(variant, track);
        if (!playlists) dbg("native: a file has no index, joining the files instead");
      } catch (error) {
        dbg(`native: could not read the file index (${String(error)}), joining the files instead`);
      }
    }
    indexedAt = performance.now();
    openedWithPlaylists = playlists !== null;
    const start = pendingStartTime();
    const frame = currentFrame() ?? firstFrame;
    const backdrop = pageBackdrop();
    // Joining the video to its audio reads both files' headers first; do not wait for ever.
    let timer = 0;
    try {
      await Promise.race([
        invoke("native_player_open", {
          url: source.url,
          audioUrl: source.audioUrl,
          playlists,
          start,
          frame,
          backdrop,
          settings: { ...settings, autoplay: wantsPlayback() },
        }),
        new Promise<never>((_, reject) => {
          timer = window.setTimeout(() => reject(new Error("the native player took too long to load the video")), OPEN_TIMEOUT_MS);
        }),
      ]);
    } catch (error) {
      // Makes a late finish of the open stand down.
      void invoke("native_player_close").catch(() => {});
      throw error;
    } finally {
      window.clearTimeout(timer);
    }
    if (currentVideoId() !== videoId || !isFacadePending()) {
      await invoke("native_player_close").catch(() => {});
      giveBack("video-changed");
      return false;
    }
  } catch (error) {
    toast(`Native player could not start (${String(error)}); using the normal player.`);
    giveBack("failed");
    throw error;
  }

  const openedAtMs = performance.now();
  markNativeOpened();
  // The lock screen and Control Center: WebKit publishes these for its own player, not for the native one.
  const playingVideo = usePlayerStore.getState().currentVideo;
  void invoke("native_player_now_playing", {
    title: playingVideo?.title ?? "",
    artist: playingVideo?.channelName ?? "",
    artworkUrl: playingVideo?.thumbnailUrl ?? null,
  }).catch((error) => dbg(`native: lock screen controls not set: ${String(error)}`));
  // How long each step took, from the video opening to the first picture moving.
  video.addEventListener(
    "playing",
    () =>
      dbg(
        `native: timing resolve=${Math.round(resolvedAt - pressedAt)}ms index=${Math.round(indexedAt - resolvedAt)}ms ` +
          `open=${Math.round(openedAtMs - indexedAt)}ms ` +
          `first-play=${Math.round(performance.now() - openedAtMs)}ms total=${Math.round(performance.now() - pressedAt)}ms`,
      ),
    { once: true },
  );
  window.setTimeout(probeHole, 2000);
  window.setTimeout(probeHole, 6000);
  active = true;
  openedVideoId = videoId;
  openedAt = performance.now();
  openedQuality = source.label;
  openedInfo = info;
  openedAudioUrl = source.audioUrl;
  miniCovered = false;
  lastFrameKey = "";
  missingFrames = 0;
  frameCount = 0;
  applyHole(true);
  dbg(`native: open (${openedWithPlaylists ? "playlists" : "joined files"}) ${source.label} playing=${wantsPlayback()} start=${startedAt.toFixed(1)}s`);
  window.requestAnimationFrame(track);
  return true;
}

async function closeNative(reason: CloseReason) {
  if (!active) return;
  active = false;
  removeHole();
  openedVideoId = null;
  openedInfo = null;
  const last = detachFacade();
  const closedAt = await invoke<number>("native_player_close").catch(() => 0);
  dbg(`native: closed (${reason}) at ${(closedAt || last.time).toFixed(1)}s`);
  const video = playerVideo();
  // A different video has its own element state; leave it alone.
  if (!video || reason === "video-changed") return;
  const seconds = closedAt > 0 ? closedAt : last.time;
  if (Number.isFinite(seconds) && seconds > 0) video.currentTime = seconds;
  if (reason === "audio-changed" || reason === "reopen") {
    // The native player opens again at once with the other audio: do not let the web player play in between.
    reopenPlaying = last.playing;
    return;
  }
  // Carry on in the page's own player if it was playing.
  if (last.playing) void video.play().catch(() => {});
}

/**
 * Starts the native player for the video that has just opened, as early as the page has its player on screen:
 * before anything has played.
 */
async function maybeStart() {
  if (active || busy || !enabled() || document.visibilityState !== "visible") return;
  const videoId = currentVideoId();
  if (!videoId || attempted.has(videoId)) return;
  if (!playerVideo() || !currentFrame()) return;
  busy = true;
  attempted.add(videoId);
  try {
    await openNative(videoId);
  } catch (error) {
    dbg(`native: could not start: ${String(error)}`);
    if (active) void closeNative("failed");
  } finally {
    busy = false;
  }
}

function labelFor(): string {
  if (!enabled()) return "Native player: off";
  return `Native player ✓ ${openedQuality}`;
}

function ensureSwitch(): HTMLButtonElement {
  if (switchButton?.isConnected) return switchButton;
  const created = document.createElement("button");
  created.id = SWITCH_ID;
  created.type = "button";
  Object.assign(created.style, {
    position: "fixed",
    right: "8px",
    bottom: "calc(env(safe-area-inset-bottom, 0px) + 84px)",
    zIndex: "2147483000",
    maxWidth: "70vw",
    padding: "6px 10px",
    borderRadius: "14px",
    border: "1px solid rgba(255,255,255,0.3)",
    background: "rgba(0,0,0,0.72)",
    color: "#fff",
    font: "11px/1.3 -apple-system, system-ui, sans-serif",
    display: "none",
  } satisfies Partial<CSSStyleDeclaration>);
  created.addEventListener("click", () => {
    const turnOn = !enabled();
    setEnabled(turnOn);
    const videoId = currentVideoId();
    if (turnOn && videoId) attempted.delete(videoId);
    if (!turnOn && active) void closeNative("user");
    created.textContent = labelFor();
  });
  document.body.appendChild(created);
  switchButton = created;
  return created;
}

function refresh() {
  if (!document.body) return;
  const shown = ensureSwitch();
  // Only worth the screen space when it says something: it is on (tap to turn off) or it was turned off (tap
  // to turn on). When it is on but not used for this video, there is nothing to show.
  const worthShowing = active || !enabled();
  shown.style.display = worthShowing && playerVideo() !== null && document.visibilityState === "visible" ? "block" : "none";
  shown.textContent = labelFor();
  void maybeStart();
}

if (ON_IOS) {
  window.setInterval(refresh, 800);
  // A video opening must be picked up before it plays: look as soon as the player changes, and often.
  usePlayerStore.subscribe(() => void maybeStart());
  window.setInterval(() => void maybeStart(), 100);
  // The moment the page's video starts to load or play, take it over: do not wait for the next look.
  for (const type of ["loadstart", "play", "playing"]) {
    document.addEventListener(
      type,
      (event) => {
        if (event.target instanceof HTMLVideoElement && event.target.closest("#flow-player-root")) void maybeStart();
      },
      true,
    );
  }
}
