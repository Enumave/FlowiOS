/**
 * TEMPORARY: an on-screen log for finding out why a swipe up does not start Picture in Picture on the
 * first try. Do not keep it. To remove it: delete this file and the `import "./pipDebug";` line in
 * nativePip.ts (the `dbg(...)` calls left there do nothing without it).
 *
 * It shows, in time order, the order of the app's lifecycle events (leaving, background, back), what was
 * asked of the video, and its presentation mode. It does not look at touches. The last lines stay on screen
 * when the app comes back.
 */
const MAX_LINES = 60;
const SHOWN_LINES = 22;

const lines: string[] = [];
/** The latest lines about the native player, kept at the top where they cannot scroll away. */
const pinned: string[] = [];
const MAX_PINNED = 10;
let box: HTMLPreElement | null = null;
let pill: HTMLButtonElement | null = null;
let hidden = false;
let scheduled = false;

function stamp(): string {
  return (performance.now() / 1000).toFixed(2).padStart(7, " ");
}

function render() {
  scheduled = false;
  if (!box) return;
  const top = pinned.map((line) => `> ${line}`);
  box.textContent = [...top, ...(top.length ? ["-"] : []), ...lines.slice(-SHOWN_LINES)].join("\n");
  box.style.display = hidden ? "none" : "block";
}

export function log(message: string) {
  lines.push(`${stamp()} ${message}`);
  if (lines.length > MAX_LINES) lines.shift();
  if (message.startsWith("native")) {
    pinned.push(`${stamp().trim()} ${message}`);
    if (pinned.length > MAX_PINNED) pinned.shift();
  }
  if (!scheduled) {
    scheduled = true;
    window.requestAnimationFrame(render);
  }
}

function build() {
  if (box || !document.body) return;
  box = document.createElement("pre");
  Object.assign(box.style, {
    position: "fixed",
    top: "calc(env(safe-area-inset-top, 0px) + 2px)",
    left: "2px",
    right: "2px",
    maxHeight: "44vh",
    overflow: "hidden",
    margin: "0",
    padding: "4px 6px",
    background: "rgba(0,0,0,0.78)",
    color: "#9f9",
    font: "9.5px/1.25 ui-monospace, Menlo, monospace",
    whiteSpace: "pre-wrap",
    wordBreak: "break-all",
    zIndex: "2147483600",
    pointerEvents: "none",
  } satisfies Partial<CSSStyleDeclaration>);
  document.body.appendChild(box);
  pill = document.createElement("button");
  pill.type = "button";
  pill.textContent = "LOG";
  Object.assign(pill.style, {
    position: "fixed",
    top: "calc(env(safe-area-inset-top, 0px) + 2px)",
    right: "2px",
    zIndex: "2147483601",
    font: "bold 10px sans-serif",
    padding: "2px 6px",
    color: "#000",
    background: "#9f9",
    border: "0",
    borderRadius: "6px",
    opacity: "0.9",
  } satisfies Partial<CSSStyleDeclaration>);
  pill.addEventListener("click", () => {
    hidden = !hidden;
    render();
  });
  document.body.appendChild(pill);
  render();
}

function mode(): string {
  const video = document.querySelector<HTMLVideoElement>("#flow-player-root video") as
    | (HTMLVideoElement & { webkitPresentationMode?: string })
    | null;
  return video ? String(video.webkitPresentationMode ?? "n/a") : "no-video";
}

if (typeof window !== "undefined") {
  (window as unknown as { __flowPipDebug?: (message: string) => void }).__flowPipDebug = log;
  window.addEventListener("DOMContentLoaded", build);
  if (document.readyState !== "loading") build();
  log(`start h=${window.innerHeight} vv=${Math.round(window.visualViewport?.height ?? 0)} dpr=${window.devicePixelRatio}`);

  document.addEventListener("visibilitychange", () => log(`visibility -> ${document.visibilityState} mode=${mode()}`));
  window.addEventListener("pagehide", () => log("pagehide"));
  window.addEventListener("pageshow", () => log("pageshow"));
  window.addEventListener("blur", () => log("window blur"));
  window.addEventListener("focus", () => log("window focus"));
  document.addEventListener("webkitpresentationmodechanged", () => log(`presentation mode -> ${mode()}`), true);
  window.setInterval(build, 2000);
}
