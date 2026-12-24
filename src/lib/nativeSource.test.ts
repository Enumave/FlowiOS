import { describe, expect, it } from "vitest";
import type { AudioTrack, StreamInfo, StreamVariant } from "../types/video";
import { pickNativeSource } from "./nativeSource";

const AAC = 'audio/mp4; codecs="mp4a.40.2"';
const OPUS = 'audio/webm; codecs="opus"';

const track = (id: string, languageCode: string, bitrate: number, extra: Partial<AudioTrack> = {}): AudioTrack => ({
  id,
  label: id,
  languageCode,
  localUrl: `url-${id}`,
  mimeType: AAC,
  bitrate,
  isDefault: false,
  available: true,
  ...extra,
});

const h264 = {
  id: "v1080",
  qualityLabel: "1080p",
  localUrl: "url-video",
  mimeType: 'video/mp4; codecs="avc1.640028"',
  height: 1080,
  isPlayable: true,
  hasAudio: false,
  isVideoOnly: true,
} as unknown as StreamVariant;

const info = (audioTracks: AudioTrack[], variants = [h264]) => ({ variants, audioTracks }) as unknown as StreamInfo;

describe("pickNativeSource", () => {
  const original = track("en", "en", 128, { isDefault: true });
  const dub = track("es", "es", 256);

  it("plays the original sound, not a dub with a higher bitrate", () => {
    expect(pickNativeSource(info([dub, original]), "original")?.audioUrl).toBe("url-en");
  });

  it("plays the language set in the settings", () => {
    expect(pickNativeSource(info([original, dub]), "es")?.audioUrl).toBe("url-es");
  });

  it("falls back to the original when the video has no such language", () => {
    expect(pickNativeSource(info([dub, original]), "ja")?.audioUrl).toBe("url-en");
  });

  it("follows the track picked in the player's menu", () => {
    expect(pickNativeSource(info([original, dub]), "original", "url-es")?.audioUrl).toBe("url-es");
  });

  it("ignores a menu address that belongs to another video", () => {
    expect(pickNativeSource(info([original, dub]), "original", "url-of-the-last-video")?.audioUrl).toBe("url-en");
  });

  it("takes the AAC copy of the same language when the wanted track is Opus", () => {
    const opus = track("en-opus", "en", 160, { isDefault: true, mimeType: OPUS });
    expect(pickNativeSource(info([opus, dub, track("en-aac", "en", 128)]), "original")?.audioUrl).toBe("url-en-aac");
  });

  it("leaves the video to the page rather than play another language", () => {
    const opus = track("en-opus", "en", 160, { isDefault: true, mimeType: OPUS });
    expect(pickNativeSource(info([opus, dub]), "original")).toBeNull();
  });
});
