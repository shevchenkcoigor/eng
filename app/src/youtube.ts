/** Proof of concept for issue #28: the YouTube IFrame API inside the webview, with the captions of its own page. */
import { addCaption, formatTime, groupLines, logToText, wordAt, type CaptionLine, type CaptionWord } from "./captionLog";
import { parseCaptionMessage } from "./youtube-captions";
import { videoId } from "./youtube-id";

/** The part of the IFrame API this screen uses. */
interface Player {
  pauseVideo(): void;
  seekTo(seconds: number, allowSeekAhead: boolean): void;
  getCurrentTime(): number;
  destroy(): void;
}
interface PlayerEvent { data: number }
interface YtApi {
  Player: new (element: string | HTMLElement, options: {
    videoId: string;
    playerVars: Record<string, number | string>;
    events: { onReady?: () => void; onStateChange?: (e: PlayerEvent) => void; onError?: (e: PlayerEvent) => void };
  }) => Player;
}
declare global {
  interface Window { YT?: YtApi; onYouTubeIframeAPIReady?: () => void }
}

const STATES: Record<number, string> = {
  [-1]: "не начато", 0: "закончено", 1: "играет", 2: "пауза", 3: "буферизация", 5: "видео готово",
};
const ERRORS: Record<number, string> = {
  2: "неверный id видео",
  5: "ошибка HTML5-плеера",
  100: "видео не найдено или закрыто",
  101: "автор запретил встраивание",
  150: "автор запретил встраивание",
  153: "нет referrer/origin у запроса плеера",
};

const el = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

let apiPromise: Promise<YtApi> | null = null;
let player: Player | null = null;
let loadToken = 0;
let started = false;
let ready = false;
let pageCue = "";
let log: CaptionWord[] = [];
/** The words the DOM shows now; a new stream that starts with them is drawn by appending only. */
let rendered: CaptionWord[] = [];
/** Video position in seconds from the last poll; null until the player is ready. */
let position: number | null = null;
/** Index of the word being read now, or -1. */
let activeIndex = -1;
/** One span per word of the stream and one row per display line, in order. */
let wordEls: HTMLSpanElement[] = [];
let lineEls: HTMLDivElement[] = [];
let pollTimer: number | null = null;
/** False once the user scrolled the list up by hand: the list then stops following the highlighted entry. */
let followLog = true;
/** True from our own programmatic scroll until the next frame: the scroll event it fires is not the user's. */
let ownScroll = false;
let onMessage: ((event: MessageEvent) => void) | null = null;

const API_URL = "https://www.youtube.com/iframe_api";
const API_TIMEOUT_MS = 10_000;
const POLL_MS = 250;

function loadApi(): Promise<YtApi> {
  apiPromise ??= new Promise<YtApi>((resolve, reject) => {
    if (window.YT?.Player) {
      resolve(window.YT);
      return;
    }
    const fail = (message: string) => {
      apiPromise = null;
      reject(new Error(message));
    };
    const timeout = window.setTimeout(
      () => fail("iframe_api загрузился, но не ответил за 10 с"), API_TIMEOUT_MS);
    const previous = window.onYouTubeIframeAPIReady;
    window.onYouTubeIframeAPIReady = () => {
      previous?.();
      window.clearTimeout(timeout);
      if (window.YT) resolve(window.YT);
    };
    let script = document.querySelector<HTMLScriptElement>(`script[src="${API_URL}"]`);
    if (script === null) {
      script = document.createElement("script");
      script.src = API_URL;
      document.head.append(script);
    }
    script.onerror = () => {
      window.clearTimeout(timeout);
      fail("не удалось загрузить iframe_api (нет сети или скрипт заблокирован)");
    };
  });
  return apiPromise;
}

/** Listens for the script injected into the player frame; stale loads are ignored by the token. */
function listenToFrame(token: number): void {
  onMessage = (event) => {
    if (token !== loadToken) return;
    const message = parseCaptionMessage(event);
    if (message === null) return;
    if (message.kind === "ready") return;
    pageCue = message.text;
    log = addCaption(log, { text: message.text, time: message.time });
    renderLog();
  };
  window.addEventListener("message", onMessage);
}

/** Moves the highlight to the word being read; scrolls to its line unless the user scrolled by hand. */
function highlight(): void {
  const index = position === null ? -1 : wordAt(log, position);
  if (index === activeIndex) return;
  const previous = wordEls[activeIndex];
  previous?.classList.remove("now");
  previous?.closest(".line")?.classList.remove("current");
  activeIndex = index;
  const word = wordEls[index];
  const line = word?.closest<HTMLElement>(".line") ?? null;
  word?.classList.add("now");
  line?.classList.add("current");
  if (followLog && line !== null) scrollListTo(line);
}

/**
 * Scrolls the list (only the list, not the page) just enough to show the item. The scroll event this causes
 * is ignored until the next frame, so only the user's own scrolling changes `followLog`.
 */
function scrollListTo(item: HTMLElement): void {
  const list = el("yt-log");
  const top = item.offsetTop - list.offsetTop;
  const bottom = top + item.offsetHeight;
  let target = list.scrollTop;
  if (top < list.scrollTop) target = top;
  else if (bottom > list.scrollTop + list.clientHeight) target = bottom - list.clientHeight;
  if (target === list.scrollTop) return;
  ownScroll = true;
  list.scrollTop = target;
  requestAnimationFrame(() => { ownScroll = false; });
}

/** Reads the player position; the highlight follows it, also after a rewind or a scrub. */
function poll(): void {
  if (!ready || player === null) return;
  position = player.getCurrentTime();
  highlight();
}

function createWord(word: CaptionWord, index: number): HTMLSpanElement {
  const span = document.createElement("span");
  span.className = "w";
  span.dataset.i = String(index);
  span.textContent = word.text;
  return span;
}

function createLine(line: CaptionLine): HTMLDivElement {
  const row = document.createElement("div");
  row.className = "line";
  row.dataset.start = String(line.start);
  const stamp = document.createElement("span");
  stamp.className = "time";
  stamp.textContent = formatTime(line.words[0]?.time ?? null);
  const text = document.createElement("div");
  text.className = "text";
  row.append(stamp, text);
  return row;
}

/**
 * Draws the words as display lines. When the stream only grew at its end the DOM is extended in place, so
 * nothing already shown moves; a change in the middle (a rewind inserted words) rebuilds the list and keeps
 * its scroll position.
 */
function renderLog(): void {
  const list = el("yt-log");
  const grown = rendered.length <= log.length && rendered.every((word, i) => word.time === log[i]?.time);
  const scroll = list.scrollTop;
  if (!grown) {
    list.replaceChildren();
    wordEls = [];
    lineEls = [];
    activeIndex = -1;
  }
  rendered.forEach((word, i) => {
    const text = log[i]?.text;
    if (grown && text !== undefined && text !== word.text && wordEls[i] !== undefined) {
      wordEls[i].textContent = text;
    }
  });
  for (const [n, line] of groupLines(log).entries()) {
    let row = lineEls[n];
    if (row === undefined) {
      row = createLine(line);
      lineEls.push(row);
      list.append(row);
    }
    const textEl = row.lastElementChild;
    if (textEl === null) continue;
    for (let i = textEl.childElementCount; i < line.words.length; i++) {
      const word = line.words[i];
      if (word === undefined) continue;
      if (i > 0) textEl.append(" ");
      const span = createWord(word, line.start + i);
      wordEls[line.start + i] = span;
      textEl.append(span);
    }
  }
  rendered = log;
  if (!grown) list.scrollTop = scroll;
  el("yt-log-count").textContent = log.length === 0 ? "" : `показано: ${log.length} слов`;
  highlight();
}

function seekTo(time: number | null): void {
  if (!ready || player === null || time === null) return;
  player.seekTo(time, true);
  position = time;
  highlight();
}

function copyLog(): void {
  if (log.length === 0) return;
  navigator.clipboard.writeText(logToText(log))
    .then(() => setNote("Текст скопирован."))
    .catch((error: unknown) => setNote(`Не удалось скопировать: ${String(error)}`));
}

function stopListening(): void {
  if (onMessage !== null) window.removeEventListener("message", onMessage);
  onMessage = null;
}

function pauseAndShow(): void {
  if (!ready || player === null) return;
  player.pauseVideo();
  el("yt-paused-cue").textContent = pageCue === "" ? "на паузе реплики нет" : `на паузе: ${pageCue}`;
}

function setNote(text: string): void {
  el("yt-note").textContent = text;
}

async function load(): Promise<void> {
  const id = videoId(el<HTMLInputElement>("yt-url").value);
  if (id === null) {
    setNote("Не похоже на ссылку YouTube.");
    return;
  }
  reset();
  const token = ++loadToken;
  el("yt-state").textContent = "состояние: загрузка API…";
  setNote("");
  listenToFrame(token);
  let yt: YtApi;
  try {
    yt = await loadApi();
  } catch (error) {
    setNote(`Встраивание не работает: ${String(error)}`);
    el("yt-state").textContent = "состояние: нет API";
    return;
  }
  if (token !== loadToken) return;
  const host = document.createElement("div");
  el("yt-player").replaceChildren(host);
  player = new yt.Player(host, {
    videoId: id,
    playerVars: { cc_load_policy: 1, cc_lang_pref: "en", playsinline: 1, rel: 0 },
    events: {
      onReady: () => {
        if (token !== loadToken) return;
        ready = true;
        pollTimer = window.setInterval(poll, POLL_MS);
        el("yt-state").textContent = "состояние: не начато";
        setNote("");
      },
      onStateChange: (e) => {
        if (token !== loadToken) return;
        el("yt-state").textContent = `состояние: ${STATES[e.data] ?? `код ${e.data}`}`;
      },
      onError: (e) => {
        if (token !== loadToken) return;
        const text = ERRORS[e.data] ?? "неизвестная ошибка";
        el("yt-state").textContent = `ошибка ${e.data}: ${text}`;
        setNote(e.data === 101 || e.data === 150 || e.data === 153
          ? `Встраивание не работает (код ${e.data}): ${text}.`
          : `Ошибка плеера ${e.data}: ${text}.`);
      },
    },
  });
}

function reset(): void {
  if (pollTimer !== null) window.clearInterval(pollTimer);
  pollTimer = null;
  position = null;
  activeIndex = -1;
  wordEls = [];
  lineEls = [];
  rendered = [];
  ready = false;
  pageCue = "";
  log = [];
  followLog = true;
  stopListening();
  player?.destroy();
  player = null;
  el("yt-player").replaceChildren();
  el("yt-state").textContent = "";
  el("yt-note").textContent = "";
  el("yt-log").replaceChildren();
  el("yt-log-count").textContent = "";
  el("yt-paused-cue").textContent = "";
}

/** Leaves the screen: invalidates pending loads, destroys the player and clears the texts. */
export function closeYoutube(): void {
  loadToken++;
  reset();
}

/** Wires the screen's controls once. */
export function initYoutube(): void {
  if (started) return;
  started = true;
  el("yt-load").onclick = () => { load().catch((error: unknown) => setNote(String(error))); };
  el("yt-pause").onclick = pauseAndShow;
  el("yt-copy").onclick = copyLog;
  const list = el("yt-log");
  list.onclick = (event) => {
    const target = event.target instanceof Element ? event.target : null;
    const word = target?.closest<HTMLElement>(".w");
    const row = target?.closest<HTMLElement>(".line");
    const index = Number(word?.dataset.i ?? row?.dataset.start);
    seekTo(log[index]?.time ?? null);
  };
  list.onscroll = () => {
    if (ownScroll) return;
    followLog = list.scrollHeight - list.scrollTop - list.clientHeight < 24;
  };
  el<HTMLInputElement>("yt-url").onkeydown = (e) => { if (e.key === "Enter") el("yt-load").click(); };
}
