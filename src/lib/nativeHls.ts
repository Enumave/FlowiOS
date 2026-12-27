import type { AudioTrack, StreamVariant } from "../types/video";

/**
 * HLS playlists for the native player, made from YouTube's separate video and audio files.
 *
 * Handing AVPlayer the two files to join made it read both from end to end before it could start (14 s on
 * the iPad). Each file is a fragmented MP4 that carries an index (`sidx`) near its start, listing where every
 * fragment is and how long it lasts. A playlist written from that index lets AVPlayer load only what it is
 * about to play. The same thing is done for AAC on macOS in src-tauri/src/streaming/hls.rs.
 */
export type NativePlaylists = { master: string; video: string; audio: string };

export type Fragment = { offset: number; size: number; seconds: number };
export type FileIndex = { initEnd: number; fragments: Fragment[] };

/** How much to read when the stream does not say where its index ends. */
const DEFAULT_HEAD_BYTES = 256 * 1024;
const FETCH_TIMEOUT_MS = 5000;

/** Where the init segment ends and each fragment's place, length and duration, or null if not indexed. */
export function parseIndex(head: Uint8Array): FileIndex | null {
  const view = new DataView(head.buffer, head.byteOffset, head.byteLength);
  const u64 = (at: number) => view.getUint32(at) * 2 ** 32 + view.getUint32(at + 4);
  let start = 0;
  let initEnd: number | null = null;
  while (start + 8 <= head.byteLength) {
    let length = view.getUint32(start);
    let body = start + 8;
    if (length === 1) {
      if (start + 16 > head.byteLength) return null;
      length = u64(start + 8);
      body += 8;
    }
    if (length < body - start) return null;
    const end = start + length;
    const kind = String.fromCharCode(...head.subarray(start + 4, start + 8));
    if (kind === "moov") initEnd = end;
    if (kind === "sidx") {
      if (initEnd === null || end > head.byteLength) return null;
      const version = view.getUint8(body);
      // version and flags, then the reference id.
      let at = body + 8;
      const timescale = view.getUint32(at);
      at += 4;
      const firstOffset = version === 0 ? view.getUint32(at + 4) : u64(at + 8);
      at += version === 0 ? 8 : 16;
      const count = view.getUint16(at + 2);
      at += 4;
      if (timescale === 0 || at + count * 12 > end) return null;
      const fragments: Fragment[] = [];
      let offset = end + firstOffset;
      for (let index = 0; index < count; index += 1, at += 12) {
        const reference = view.getUint32(at);
        // The top bit marks a pointer to another index (a two-level one), which is not a fragment.
        if (reference >= 0x80000000) return null;
        fragments.push({ offset, size: reference, seconds: view.getUint32(at + 4) / timescale });
        offset += reference;
      }
      return fragments.length ? { initEnd, fragments } : null;
    }
    start = end;
  }
  return null;
}

/** A playlist over one file, addressing its fragments by byte range. */
export function mediaPlaylist(url: string, index: FileIndex): string {
  const longest = Math.ceil(Math.max(...index.fragments.map((fragment) => fragment.seconds)));
  const lines = [
    "#EXTM3U",
    "#EXT-X-VERSION:7",
    `#EXT-X-TARGETDURATION:${longest}`,
    "#EXT-X-PLAYLIST-TYPE:VOD",
    "#EXT-X-INDEPENDENT-SEGMENTS",
    `#EXT-X-MAP:URI="${url}",BYTERANGE="${index.initEnd}@0"`,
  ];
  for (const fragment of index.fragments) {
    lines.push(`#EXTINF:${fragment.seconds.toFixed(3)},`, `#EXT-X-BYTERANGE:${fragment.size}@${fragment.offset}`, url);
  }
  lines.push("#EXT-X-ENDLIST", "");
  return lines.join("\n");
}

function codecOf(mimeType: string | null | undefined, fallback: string): string {
  return /codecs="([^",]+)/.exec(mimeType ?? "")?.[1] ?? fallback;
}

/** The list of the two: one video stream with its sound. `video.m3u8` and `audio.m3u8` sit beside it. */
export function masterPlaylist(video: StreamVariant, audio: AudioTrack): string {
  const bandwidth = Math.round((video.bitrate ?? 5_000_000) + (audio.bitrate ?? 128_000));
  const attributes = [
    `BANDWIDTH=${bandwidth}`,
    `CODECS="${codecOf(video.mimeType, "avc1.64002a")},${codecOf(audio.mimeType, "mp4a.40.2")}"`,
  ];
  if (video.width && video.height) attributes.push(`RESOLUTION=${video.width}x${video.height}`);
  if (video.fps) attributes.push(`FRAME-RATE=${video.fps.toFixed(3)}`);
  attributes.push('AUDIO="audio"');
  return [
    "#EXTM3U",
    "#EXT-X-VERSION:7",
    "#EXT-X-INDEPENDENT-SEGMENTS",
    '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",NAME="audio",DEFAULT=YES,AUTOSELECT=YES,URI="audio.m3u8"',
    `#EXT-X-STREAM-INF:${attributes.join(",")}`,
    "video.m3u8",
    "",
  ].join("\n");
}

/** Reads just the start of a file, up to the end of its index. */
async function readIndex(url: string, indexEnd: number | null | undefined): Promise<FileIndex | null> {
  const last = indexEnd ? indexEnd : DEFAULT_HEAD_BYTES - 1;
  const abort = new AbortController();
  const timer = setTimeout(() => abort.abort(), FETCH_TIMEOUT_MS);
  try {
    const response = await fetch(url, { headers: { Range: `bytes=0-${last}` }, signal: abort.signal });
    // Anything but a partial answer would be the whole file: do not download that.
    if (response.status !== 206) {
      abort.abort();
      return null;
    }
    return parseIndex(new Uint8Array(await response.arrayBuffer()));
  } finally {
    clearTimeout(timer);
  }
}

/** The playlists for this video and audio, or null if either file has no index to make them from. */
export async function buildPlaylists(video: StreamVariant, audio: AudioTrack): Promise<NativePlaylists | null> {
  const [videoIndex, audioIndex] = await Promise.all([
    readIndex(video.localUrl, video.indexRangeEnd),
    readIndex(audio.localUrl, audio.indexRangeEnd),
  ]);
  if (!videoIndex || !audioIndex) return null;
  return {
    master: masterPlaylist(video, audio),
    video: mediaPlaylist(video.localUrl, videoIndex),
    audio: mediaPlaylist(audio.localUrl, audioIndex),
  };
}
