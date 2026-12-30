import { selectPreferredAudioTrackId } from "./settings/playerRuntime";
import type { AudioTrack, StreamInfo, StreamVariant } from "../types/video";

/** What the native player opens: one file with sound, or a video file and an audio file to join. */
export type NativeSource = { url: string; audioUrl: string | null; label: string };

/** The tallest video that is not taller than this: what AVPlayer decodes in hardware on every device. */
const MAX_NATIVE_HEIGHT = 1080;

function isH264Mp4(variant: StreamVariant): boolean {
  return (
    variant.isPlayable && !!variant.localUrl && /mp4/i.test(variant.mimeType ?? "") && /avc1/i.test(variant.mimeType ?? "")
  );
}

function isAac(track: AudioTrack): boolean {
  return (
    track.available &&
    !!track.localUrl &&
    !/webm|opus/i.test(track.mimeType ?? "") &&
    (!track.mimeType || /mp4a|mp4/i.test(track.mimeType))
  );
}

/**
 * The sound to play, chosen as the page's player chooses it (Player.tsx): the track picked in its menu, else the
 * language in the settings, else the original. The page can play Opus and AVPlayer cannot, so an Opus choice
 * becomes the AAC copy in the same language, and null if there is none: another language is never a stand-in.
 */
function pickAudio(tracks: AudioTrack[], preferredLanguage: string, menuUrl: string | null): AudioTrack | null {
  const preferredId = selectPreferredAudioTrackId(tracks, preferredLanguage);
  const wanted =
    (menuUrl ? tracks.find((track) => track.localUrl === menuUrl) : undefined) ??
    tracks.find((track) => track.id === preferredId) ??
    tracks.find((track) => track.isDefault) ??
    tracks[0];
  if (!wanted) return null;
  if (isAac(wanted)) return wanted;
  const sameLanguage = tracks.filter((track) => isAac(track) && (track.languageCode ?? "") === (wanted.languageCode ?? ""));
  return sameLanguage.sort((a, b) => (b.bitrate ?? 0) - (a.bitrate ?? 0))[0] ?? null;
}

/**
 * What the native player can play: the tallest H.264 MP4 video-only stream with the wanted AAC audio, which the
 * native side joins (how YouTube serves most videos), or a muxed H.264 MP4 if there is one. A muxed file carries
 * the original sound only, so it is not used when the video has separate tracks to choose from.
 */
export function pickNativeSource(
  info: StreamInfo,
  preferredLanguage: string,
  menuUrl: string | null = null,
): NativeSource | null {
  const variants = info.variants ?? [];
  const tracks = info.audioTracks ?? [];
  const byHeight = (a: StreamVariant, b: StreamVariant) =>
    (b.height ?? 0) - (a.height ?? 0) || (b.fps ?? 0) - (a.fps ?? 0) || (b.bitrate ?? 0) - (a.bitrate ?? 0);

  const muxed = variants.filter((variant) => isH264Mp4(variant) && variant.hasAudio && !variant.isVideoOnly).sort(byHeight)[0];
  if (muxed && tracks.length < 2) return { url: muxed.localUrl, audioUrl: null, label: muxed.qualityLabel };

  const video = variants
    .filter((variant) => isH264Mp4(variant) && !variant.hasAudio && (variant.height ?? 0) <= MAX_NATIVE_HEIGHT)
    .sort(byHeight)[0];
  const audio = pickAudio(tracks, preferredLanguage, menuUrl);
  if (video && audio) return { url: video.localUrl, audioUrl: audio.localUrl, label: `${video.qualityLabel} + ${audio.label}` };
  return null;
}

// ---- which player ---------------------------------------------------------------------------------
//
// Settings, Playback chooses on iPhone and iPad (the row is added to PlayerTab by ios-ui.py):
// "native" is the AVPlayer, which floats by itself when the app is left; "webview" is the page's own
// `<video>`, without Picture in Picture. Kept on the device.

export type PlayerEngine = "native" | "webview";

const ENGINE_KEY = "flow.nativePlayer"; // "off" means webview
const engineListeners = new Set<() => void>();
let chosenEngine: PlayerEngine | null = null;

export function getPlayerEngine(): PlayerEngine {
  if (chosenEngine) return chosenEngine;
  try {
    chosenEngine = localStorage.getItem(ENGINE_KEY) === "off" ? "webview" : "native";
  } catch {
    chosenEngine = "native";
  }
  return chosenEngine;
}

export function setPlayerEngine(engine: PlayerEngine) {
  chosenEngine = engine;
  try {
    localStorage.setItem(ENGINE_KEY, engine === "webview" ? "off" : "on");
  } catch {
    // Holds until the app is closed.
  }
  for (const listener of engineListeners) listener();
}

export function onPlayerEngineChange(listener: () => void): () => void {
  engineListeners.add(listener);
  return () => {
    engineListeners.delete(listener);
  };
}
