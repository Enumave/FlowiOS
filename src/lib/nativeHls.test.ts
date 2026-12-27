import { afterEach, describe, expect, it, vi } from "vitest";
import { buildPlaylists, masterPlaylist, mediaPlaylist, parseIndex } from "./nativeHls";
import type { AudioTrack, StreamVariant } from "../types/video";

const word = (value: number) => [(value >>> 24) & 255, (value >>> 16) & 255, (value >>> 8) & 255, value & 255];
const box = (kind: string, body: number[]) => [...word(body.length + 8), ...[...kind].map((c) => c.charCodeAt(0)), ...body];

/** `ftyp`, an empty `moov` and a `sidx` of two fragments (the same file hls.rs tests with). */
function head(): Uint8Array {
  const sidx = [
    ...word(0),
    ...word(1),
    ...word(44_100),
    ...word(0),
    ...word(10),
    0,
    0,
    0,
    2,
    ...word(1000),
    ...word(441_000),
    ...word(0x90000000),
    ...word(500),
    ...word(220_500),
    ...word(0x90000000),
  ];
  return new Uint8Array([...box("ftyp", [100, 97, 115, 104, 0, 0, 0, 0]), ...box("moov", []), ...box("sidx", sidx)]);
}

const video = {
  localUrl: "http://127.0.0.1:1/v",
  mimeType: 'video/mp4; codecs="avc1.64002a"',
  width: 1920,
  height: 1080,
  fps: 60,
  bitrate: 4_000_000,
} as StreamVariant;
const audio = {
  localUrl: "http://127.0.0.1:1/a",
  mimeType: 'audio/mp4; codecs="mp4a.40.2"',
  bitrate: 128_000,
} as AudioTrack;

afterEach(() => vi.unstubAllGlobals());

describe("parseIndex", () => {
  it("finds the init segment and every fragment", () => {
    const bytes = head();
    const index = parseIndex(bytes);
    expect(index).toEqual({
      initEnd: 24,
      fragments: [
        { offset: bytes.length + 10, size: 1000, seconds: 10 },
        { offset: bytes.length + 1010, size: 500, seconds: 5 },
      ],
    });
  });

  it("gives up on a file without an index, or a cut-off one", () => {
    expect(parseIndex(head().slice(0, 24))).toBeNull();
    expect(parseIndex(head().slice(0, -4))).toBeNull();
  });
});

describe("playlists", () => {
  it("addresses the fragments by byte range", () => {
    const text = mediaPlaylist("u", parseIndex(head())!);
    expect(text).toContain("#EXT-X-TARGETDURATION:10\n");
    expect(text).toContain('#EXT-X-MAP:URI="u",BYTERANGE="24@0"');
    expect(text).toContain(`#EXTINF:10.000,\n#EXT-X-BYTERANGE:1000@${head().length + 10}\nu\n`);
    expect(text.endsWith("#EXT-X-ENDLIST\n")).toBe(true);
  });

  it("names both codecs and points at the two lists", () => {
    const text = masterPlaylist(video, audio);
    expect(text).toContain('CODECS="avc1.64002a,mp4a.40.2"');
    expect(text).toContain("RESOLUTION=1920x1080");
    expect(text).toContain('URI="audio.m3u8"');
    expect(text).toContain("\nvideo.m3u8\n");
  });

  it("reads only the start of each file", async () => {
    const fetcher = vi.fn(async () => new Response(head().buffer as ArrayBuffer, { status: 206 }));
    vi.stubGlobal("fetch", fetcher);
    const built = await buildPlaylists({ ...video, indexRangeEnd: 99 }, audio);
    expect(built?.video).toContain("http://127.0.0.1:1/v");
    expect(built?.audio).toContain("http://127.0.0.1:1/a");
    expect(fetcher).toHaveBeenCalledWith(video.localUrl, expect.objectContaining({ headers: { Range: "bytes=0-99" } }));
  });

  it("does not accept a server that sends the whole file", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response(head().buffer as ArrayBuffer, { status: 200 })));
    expect(await buildPlaylists(video, audio)).toBeNull();
  });
});
