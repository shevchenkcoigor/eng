/** Proof of concept for issue #28: the YouTube IFrame API inside the webview, with our own subtitles. */
import { invoke } from "@tauri-apps/api/core";
import { type Cue, cueAt } from "./cues";
import { parseCaptionMessage } from "./youtube-captions";
import { videoId } from "./youtube-id";

/** The part of the IFrame API this screen uses. */
interface Player {
  getCurrentTime(): number;
  seekTo(seconds: number, allowSeekAhead: boolean): void;
  pauseVideo(): void;
  destroy(): void;
}
interface PlayerEvent { data: number }
interface YtApi {
  Player: new (element: string | HTMLElement, options: {
    videoId: string;
    playerVars: Record<string, number>;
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
const POLL_MS = 100;
const FRAME_TIMEOUT_MS = 8_000;
const FRAME_LABEL = "страница плеера: ";

const el = <T extends HTMLElement>(id: string) => document.getElementById(id) as T;

let apiPromise: Promise<YtApi> | null = null;
let player: Player | null = null;
let timer: number | null = null;
let cues: Cue[] = [];
let shown = -1;
let playing = false;
let loadToken = 0;
let started = false;
let ready = false;
let frameAlive = false;
let frameTimer: number | null = null;
let pageCue = "";
let onMessage: ((event: MessageEvent) => void) | null = null;

const API_URL = "https://www.youtube.com/iframe_api";
const API_TIMEOUT_MS = 10_000;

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

function setFrame(text: string): void {
  el("yt-frame").textContent = FRAME_LABEL + text;
}

function stopFrameTimer(): void {
  if (frameTimer !== null) window.clearTimeout(frameTimer);
  frameTimer = null;
}

/** Listens for the script injected into the player frame; stale loads are ignored by the token. */
function listenToFrame(token: number): void {
  onMessage = (event) => {
    if (token !== loadToken) return;
    const message = parseCaptionMessage(event);
    if (message === null) return;
    if (message.kind === "ready") {
      frameAlive = true;
      stopFrameTimer();
      setFrame("скрипт во фрейме работает");
      return;
    }
    pageCue = message.text;
    el("yt-page-cue").textContent = message.text;
  };
  window.addEventListener("message", onMessage);
}

function stopListening(): void {
  if (onMessage !== null) window.removeEventListener("message", onMessage);
  onMessage = null;
  stopFrameTimer();
}

function pauseAndShow(): void {
  if (!ready || player === null) return;
  player.pauseVideo();
  el("yt-paused-cue").textContent = pageCue === "" ? "на паузе реплики нет" : `на паузе: ${pageCue}`;
}

function setNote(text: string): void {
  el("yt-note").textContent = text;
}

function renderTranscript(): void {
  const list = el("yt-transcript");
  list.replaceChildren(...cues.map((cue, i) => {
    const item = document.createElement("li");
    item.textContent = `${format(cue.start)}  ${cue.text}`;
    item.onclick = () => { if (ready) player?.seekTo(cue.start, true); };
    item.dataset.index = String(i);
    return item;
  }));
  shown = -1;
}

function format(seconds: number): string {
  const whole = Math.floor(seconds);
  return `${Math.floor(whole / 60)}:${String(whole % 60).padStart(2, "0")}`;
}

function showCue(index: number): void {
  if (index === shown) return;
  const list = el("yt-transcript");
  list.children[shown]?.classList.remove("current");
  shown = index;
  el("yt-cue").textContent = index >= 0 ? cues[index].text : "";
  const item = list.children[index];
  item?.classList.add("current");
  item?.scrollIntoView({ block: "nearest" });
}

function tick(): void {
  if (player && cues.length > 0) showCue(cueAt(cues, player.getCurrentTime()));
}

function syncTimer(): void {
  if (playing && timer === null) timer = window.setInterval(tick, POLL_MS);
  if (!playing && timer !== null) {
    window.clearInterval(timer);
    timer = null;
  }
}

async function load(): Promise<void> {
  const id = videoId(el<HTMLInputElement>("yt-url").value);
  if (id === null) {
    setNote("Не похоже на ссылку YouTube.");
    return;
  }
  const url = el<HTMLInputElement>("yt-url").value.trim();
  reset();
  const token = ++loadToken;
  el("yt-state").textContent = "состояние: загрузка API…";
  setNote("");
  setFrame("ожидание…");
  listenToFrame(token);
  loadSubtitles(url, token);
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
    playerVars: { cc_load_policy: 1, playsinline: 1, rel: 0 },
    events: {
      onReady: () => {
        if (token !== loadToken) return;
        ready = true;
        stopFrameTimer();
        frameTimer = window.setTimeout(() => {
          if (token === loadToken && !frameAlive) {
            setFrame("скрипт во фрейме не отвечает (внедрение не сработало)");
          }
        }, FRAME_TIMEOUT_MS);
        el("yt-state").textContent = "состояние: не начато";
        setNote("Плеер создан и готов: встраивание в Tauri работает, пока ошибок нет.");
      },
      onStateChange: (e) => {
        if (token !== loadToken) return;
        el("yt-state").textContent = `состояние: ${STATES[e.data] ?? `код ${e.data}`}`;
        playing = e.data === 1;
        syncTimer();
        tick();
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

function loadSubtitles(url: string, token: number): void {
  const status = el("yt-subs");
  status.textContent = "субтитры: загрузка…";
  invoke<Cue[]>("youtube_subtitles", { url }).then((result) => {
    if (token !== loadToken) return;
    cues = [...result].sort((a, b) => a.start - b.start);
    status.textContent = `субтитры: ${cues.length} реплик`;
    renderTranscript();
  }).catch((error: unknown) => {
    if (token === loadToken) status.textContent = `субтитры: ошибка: ${String(error)}`;
  });
}

function reset(): void {
  playing = false;
  ready = false;
  frameAlive = false;
  pageCue = "";
  stopListening();
  syncTimer();
  player?.destroy();
  player = null;
  cues = [];
  shown = -1;
  el("yt-player").replaceChildren();
  el("yt-transcript").replaceChildren();
  el("yt-cue").textContent = "";
  el("yt-subs").textContent = "";
  el("yt-state").textContent = "";
  el("yt-note").textContent = "";
  el("yt-frame").textContent = "";
  el("yt-page-cue").textContent = "";
  el("yt-paused-cue").textContent = "";
}

/** Leaves the screen: invalidates pending loads, stops polling, destroys the player and clears the texts. */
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
  el<HTMLInputElement>("yt-url").onkeydown = (e) => { if (e.key === "Enter") el("yt-load").click(); };
}
