import { Channel, invoke } from "@tauri-apps/api/core";
import "./style.css";
import { placePopup, wordsInRange } from "./popup";
import { beginSave, CLOSED, close, endSave, isSaving, open as openPopup, request, requestTranslation, settleTranslation, type PopupState, popupKey, settle } from "./popup-state";
import { formatDuration } from "./duration";
import { sentenceAround, WORD } from "./sentence";
import { closeYoutube, initYoutube } from "./youtube";

interface Item { id: string; front: string; back: string; context: string }
interface Queue { card: Item | null; intervals: string[]; due: number; total: number }

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
const voice = $<HTMLSelectElement>("voice");
const speed = $<HTMLSelectElement>("speed");
const ratings = [...document.querySelectorAll<HTMLButtonElement>("#ratings button")];
let current: Item | null = null;
let audio: HTMLAudioElement | null = null;
let busy = false;

/** An example can be read aloud only if it has no Russian explanation in it. */
const speakable = (text: string) => text !== "" && !/[а-яё]/i.test(text);

const fail = (error: unknown) => { $("error").textContent = String(error); };

async function say(phrase: string, onError: (error: unknown) => void = fail): Promise<void> {
  try {
    const wav = await invoke<ArrayBuffer>("speak", { phrase, voice: voice.value, speed: Number(speed.value) });
    audio?.pause();
    const url = URL.createObjectURL(new Blob([wav], { type: "audio/wav" }));
    audio = new Audio(url);
    audio.onended = () => URL.revokeObjectURL(url);
    await audio.play();
    $("error").textContent = "";
  } catch (error) {
    onError(error);
  }
}

async function next(): Promise<void> {
  const q = await invoke<Queue>("queue");
  current = q.card;
  $("count").textContent = `К повторению: ${q.due} из ${q.total}`;
  $("front").textContent = current?.front ?? "На сейчас всё 🎉";
  $("back").textContent = current?.back ?? "";
  $("context").textContent = current?.context ?? "";
  $("say-example").hidden = !speakable(current?.context ?? "");
  $("answer").hidden = true;
  $("ratings").hidden = true;
  $("show").hidden = current === null;
  ratings.forEach((b, i) => { b.querySelector("small")!.textContent = q.intervals[i] ?? ""; });
}

function show(): void {
  if (!current || !$("answer").hidden) return;
  $("answer").hidden = false;
  $("ratings").hidden = false;
  $("show").hidden = true;
  void say(current.back);
}

async function rate(rating: number): Promise<void> {
  if (!current || $("answer").hidden || busy) return;
  busy = true;
  try {
    audio?.pause();
    await invoke("rate", { id: current.id, rating });
    await next();
  } catch (error) {
    fail(error);
  } finally {
    busy = false;
  }
}

async function list(): Promise<void> {
  const items = await invoke<Item[]>("items");
  $("items").replaceChildren(...items.map((item) => {
    const row = document.createElement("li");
    const label = document.createElement("span");
    label.textContent = `${item.back} — ${item.front}`;
    const play = document.createElement("button");
    play.textContent = "🔊";
    play.onclick = () => void say(item.back);
    const remove = document.createElement("button");
    remove.textContent = "✕";
    // Two clicks instead of a dialog: the first one only arms the button.
    remove.onclick = () => {
      if (remove.textContent === "✕") {
        remove.textContent = "удалить?";
        setTimeout(() => { remove.textContent = "✕"; }, 3000);
        return;
      }
      invoke("delete", { id: item.id }).then(list).catch(fail);
    };
    row.append(label, play, remove);
    return row;
  }));
}

type TalkEvent =
  | { kind: "line"; role: "learner" | "tutor"; text: string; done: boolean; audio: string | null }
  | { kind: "end"; error: string | null };

let talking = false;
const open = new Map<string, HTMLElement>();

/** Blob URLs of the fetched recordings by file name, so a second play does not fetch again. */
const clipUrls = new Map<string, string>();
let clipGeneration = 0;
const fetching = new Set<HTMLButtonElement>();
let clip: { name: string; player: HTMLAudioElement; button: HTMLButtonElement } | null = null;

function stopClip(): void {
  if (!clip) return;
  clip.player.pause();
  clip.button.textContent = "▶";
  clip = null;
}

/** Stops playback and frees every fetched recording. */
function clearClips(): void {
  clipGeneration++;
  stopClip();
  clipUrls.forEach((url) => URL.revokeObjectURL(url));
  clipUrls.clear();
}

async function toggleClip(name: string, button: HTMLButtonElement): Promise<void> {
  if (fetching.has(button)) return;
  if (clip?.button === button) {
    stopClip();
    return;
  }
  stopClip();
  const generation = clipGeneration;
  fetching.add(button);
  try {
    let url = clipUrls.get(name);
    if (!url) {
      const wav = await invoke<ArrayBuffer>("recording", { name });
      const fresh = URL.createObjectURL(new Blob([wav], { type: "audio/wav" }));
      if (generation !== clipGeneration) {
        // The chat was cleared or the tab left while the file was loading.
        URL.revokeObjectURL(fresh);
        return;
      }
      url = fresh;
      clipUrls.set(name, url);
    }
    stopClip();
    const player = new Audio(url);
    player.onended = () => { if (clip?.player === player) stopClip(); };
    clip = { name, player, button };
    button.textContent = "⏸";
    await player.play();
    $("error").textContent = "";
  } catch (error) {
    // pause() rejects a pending play() with AbortError: that is a stop, not a failure.
    if (error instanceof DOMException && error.name === "AbortError") return;
    stopClip();
    fail(error);
  } finally {
    fetching.delete(button);
  }
}

let talkTimer: number | undefined;
let talkSince = 0;

function showTalkTime(): void {
  $("talk-timer").textContent = formatDuration((performance.now() - talkSince) / 1000);
}

function stopTalkTimer(): void {
  window.clearInterval(talkTimer);
  talkTimer = undefined;
}

function startTalkTimer(): void {
  stopTalkTimer();
  talkSince = performance.now();
  showTalkTime();
  $("talk-timer").hidden = false;
  talkTimer = window.setInterval(showTalkTime, 1000);
}

function setTalking(value: boolean): void {
  talking = value;
  // The final time stays visible after the talk; the next talk restarts it.
  if (value) {
    startTalkTimer();
  } else {
    // One last refresh, so the text shows the exact final time and not the last tick.
    if (talkTimer !== undefined) showTalkTime();
    stopTalkTimer();
  }
  $("talk-toggle").textContent = value ? "⏹ Остановить" : "🎙 Начать разговор";
  $<HTMLButtonElement>("suggest").disabled = value;
  $("interview").hidden = value;
}

function onTalk(event: TalkEvent): void {
  if (event.kind === "end") {
    setTalking(false);
    open.clear();
    $("talk-status").textContent = "Разговор окончен";
    if (event.error) {
      // Intended: the error text stays visible and is not overwritten by the analysis status;
      // the learner can still press "Разобрать разговор" to read it.
      fail(event.error);
      return;
    }
    // The backend starts the analysis by itself; show its status without a button press.
    // Skipped when the learner has left the talk tab, so nothing polls or writes in the background.
    if (!$("talk").hidden) loadSuggestions().catch(fail);
    return;
  }
  let line = open.get(event.role);
  if (!line) {
    line = document.createElement("p");
    line.className = event.role;
    line.append(document.createElement("span"));
    open.set(event.role, line);
    $("chat").append(line);
  }
  const label = line.querySelector("span");
  if (label) label.textContent = `${event.role === "learner" ? "Ты" : "ИИ"}: ${event.text}`;
  if (event.done) {
    open.delete(event.role);
    const name = event.audio;
    if (name) {
      const button = document.createElement("button");
      button.className = "clip";
      button.textContent = "▶";
      button.title = "Прослушать";
      button.onclick = () => void toggleClip(name, button);
      line.append(button);
    }
  }
  $("chat").scrollTop = $("chat").scrollHeight;
}

const level = $<HTMLSelectElement>("level");
const correction = $<HTMLSelectElement>("correction");
const about = $<HTMLTextAreaElement>("about");
const useCards = $<HTMLInputElement>("use-cards");
const record = $<HTMLInputElement>("record");

for (const field of [level, correction, about]) {
  field.value = localStorage.getItem(field.id) ?? field.value;
  field.oninput = () => localStorage.setItem(field.id, field.value);
}
useCards.checked = localStorage.getItem(useCards.id) !== "false";
useCards.onchange = () => localStorage.setItem(useCards.id, String(useCards.checked));
record.checked = localStorage.getItem(record.id) !== "false";
record.onchange = () => localStorage.setItem(record.id, String(record.checked));

async function toggleTalk(interview: boolean): Promise<void> {
  // True from the start request until it returns; a failure then means the talk never began.
  let starting = false;
  try {
    if (talking) {
      await invoke("stop_talk");
      return;
    }
    const events = new Channel<TalkEvent>();
    events.onmessage = onTalk;
    clearClips();
    $("chat").replaceChildren();
    stopPolling();
    $("suggestions").replaceChildren();
    $("accept").hidden = true;
    $("reanalyse").hidden = true;
    $("error").textContent = "";
    setTalking(true);
    $("talk-status").textContent = "Идёт разговор. ИИ поздоровается первым.";
    const profile = { level: level.value, about: about.value, correction: correction.value, cards: useCards.checked, record: record.checked, interview };
    starting = true;
    await invoke("start_talk", { profile, events });
  } catch (error) {
    setTalking(false);
    if (starting) $("talk-timer").hidden = true;
    fail(error);
  }
}

$("talk-toggle").onclick = () => { $("talk-toggle").blur(); void toggleTalk(false); };
$("interview").onclick = () => { $("interview").blur(); void toggleTalk(true); };

interface Suggestion { front: string; back: string; context: string; seen_in_talks: number }
interface SuggestResult {
  status: "none" | "pending" | "done" | "failed";
  cards: Suggestion[];
  error: string | null;
}

const POLL_MS = 2000;
// 90 x 2 s = 180 s; the backend worst case is 4 x 20 s + 2 + 4 + 8 s = 94 s, so the UI waits longer than it.
const MAX_POLLS = 90;
let suggestions: Suggestion[] = [];
let pollTimer: number | undefined;
// Bumped by every stop and every new load, so a response from an older request is ignored.
let pollToken = 0;
// Start of the current pending view (ms) and the one-second timer that redraws the elapsed time.
let pendingSince: number | undefined;
let tickTimer: number | undefined;

function stopPolling(): void {
  pollToken++;
  window.clearTimeout(pollTimer);
  pollTimer = undefined;
  window.clearInterval(tickTimer);
  tickTimer = undefined;
  pendingSince = undefined;
}

function pendingLabel(): string {
  const seconds = Math.floor((Date.now() - (pendingSince ?? Date.now())) / 1000);
  return `Анализ разговора идёт… ${seconds} с`;
}

function renderSuggestions(result: SuggestResult): void {
  suggestions = result.status === "done" ? result.cards : [];
  $("suggestions").replaceChildren(...suggestions.map((s) => {
    const row = document.createElement("li");
    const label = document.createElement("label");
    const check = document.createElement("input");
    check.type = "checkbox";
    check.checked = true;
    const info = document.createElement("span");
    info.textContent = `${s.back} — ${s.front} (${s.context})`;
    label.append(check, " ", info);
    if (s.seen_in_talks >= 2) {
      const why = document.createElement("small");
      why.className = "seen";
      why.textContent = `в ${s.seen_in_talks} разговорах`;
      label.append(" ", why);
    }
    row.append(label);
    return row;
  }));
  $("accept").hidden = suggestions.length === 0;
  $("reanalyse").hidden = result.status !== "done" && result.status !== "failed";
  $("error").textContent = "";
  switch (result.status) {
    case "pending":
      $("talk-status").textContent = pendingLabel();
      break;
    case "done":
      $("talk-status").textContent = suggestions.length ? "Сними галочки с лишних:" : "Новых карточек не нашлось";
      break;
    case "failed":
      $("talk-status").textContent = "";
      $("error").textContent = result.error ?? "Не удалось проанализировать разговор";
      break;
    case "none":
      $("talk-status").textContent = "Пока нечего показывать: нужен достаточно длинный разговор";
      break;
    default:
      break;
  }
}

/** Reads the stored analysis; while it is pending, asks again every POLL_MS, up to MAX_POLLS times. */
async function loadSuggestions(polls = 0, since?: number): Promise<void> {
  stopPolling();
  const token = pollToken;
  pendingSince = since;
  try {
    const result = await invoke<SuggestResult>("suggest");
    if (token !== pollToken) return;
    if (result.status === "pending") pendingSince ??= Date.now();
    renderSuggestions(result);
    if (result.status !== "pending") return;
    const started = pendingSince;
    tickTimer = window.setInterval(() => {
      if (token !== pollToken) return;
      $("talk-status").textContent = pendingLabel();
    }, 1000);
    if (polls >= MAX_POLLS) {
      stopPolling();
      $("talk-status").textContent = "Анализ идёт слишком долго, попробуй позже";
      $("reanalyse").hidden = false;
      return;
    }
    pollTimer = window.setTimeout(() => {
      if (token !== pollToken) return;
      void loadSuggestions(polls + 1, started).catch(fail);
    }, POLL_MS);
  } catch (error) {
    if (token !== pollToken) return;
    $("talk-status").textContent = "";
    fail(error);
  }
}

$<HTMLButtonElement>("suggest").onclick = () => {
  $("accept").hidden = true;
  $("reanalyse").hidden = true;
  $("suggestions").replaceChildren();
  void loadSuggestions();
};

$<HTMLButtonElement>("reanalyse").onclick = async () => {
  const button = $<HTMLButtonElement>("reanalyse");
  button.disabled = true;
  stopPolling();
  try {
    await invoke("reanalyse");
    await loadSuggestions();
  } catch (error) {
    fail(error);
  } finally {
    button.disabled = false;
  }
};

$("accept").onclick = async () => {
  const checks = [...document.querySelectorAll<HTMLInputElement>("#suggestions input")];
  // ";" and line breaks separate fields and cards in the import format.
  const clean = (text: string) => text.replace(/[;\n\r]+/g, ", ").replace(/^#/, "");
  const lines = suggestions
    .filter((_, i) => checks[i]?.checked)
    .map((s) => [s.front, s.back, s.context].map(clean).join(";"))
    .join("\n");
  try {
    const r = await invoke<{ added: number; updated: number }>("import", { lines });
    $("talk-status").textContent = `Добавлено: ${r.added}, обновлено: ${r.updated}`;
    $("suggestions").replaceChildren();
    $("accept").hidden = true;
  } catch (error) {
    fail(error);
  }
};

let currentTab: string | undefined = document.querySelector<HTMLButtonElement>("nav button.active")?.dataset.tab;
for (const tab of document.querySelectorAll<HTMLButtonElement>("nav button")) {
  tab.onclick = () => {
    tab.blur();
    const leftYoutube = currentTab === "youtube" && tab.dataset.tab !== "youtube";
    currentTab = tab.dataset.tab;
    stopPolling();
    document.querySelectorAll("nav button").forEach((b) => b.classList.toggle("active", b === tab));
    document.querySelectorAll<HTMLElement>("main section").forEach((s) => { s.hidden = s.id !== tab.dataset.tab; });
    if (tab.dataset.tab !== "talk") clearClips();
    if (leftYoutube) closeYoutube();
    if (tab.dataset.tab === "review") next().catch(fail);
    if (tab.dataset.tab === "read") showTexts().catch(fail);
    if (tab.dataset.tab === "list") list().catch(fail);
  };
}

initYoutube();

interface TextSummary { id: number; title: string; createdAt: number }
interface TextFull { id: number; title: string; body: string }

interface WordCard { front: string; back: string; context: string }
interface Translation { word: string; sentence: string }
interface Imported { added: number; updated: number }

const popup = $("card-popup");
let popupAnchor: (() => DOMRect) | null = null;
let popupCard: WordCard | null = null;
let popupSaved = "";
let popupWord = "";
let popupSentence = "";
let popupLogic: PopupState = CLOSED;

/** Puts the popup next to its anchor, inside the window; flips above the word near the bottom edge. */
function placeCard(): void {
  if (popup.hidden || !popupAnchor) return;
  const pos = placePopup(
    popupAnchor(),
    { width: popup.offsetWidth, height: popup.offsetHeight },
    { width: window.innerWidth, height: window.innerHeight },
  );
  popup.style.left = `${pos.left}px`;
  popup.style.top = `${pos.top}px`;
}

function setPopupError(text: string): void {
  $("popup-error").textContent = text;
  placeCard();
}

/** Changes the text of a button but keeps its "$" marker. */
function setLabel(button: HTMLElement, text: string): void {
  const label = button.querySelector(".label");
  if (label) label.textContent = text;
  button.setAttribute("aria-label", `${text}. Платный запрос к Gemini`);
}

function renderCard(): void {
  $("popup-status").textContent = [
    popupLogic.translation === "loading" ? "Перевожу…" : "",
    popupLogic.phase === "loading" ? "Загружаю карточку…" : "",
    popupLogic.saved ? popupSaved : "",
  ].filter(Boolean).join(" · ");
  const translate = $<HTMLButtonElement>("popup-translate");
  translate.hidden = popupLogic.translation !== "idle" && popupLogic.translation !== "error";
  setLabel(translate, popupLogic.translation === "error" ? "Повторить перевод" : "Перевести");
  const create = $<HTMLButtonElement>("popup-create");
  create.hidden = popupLogic.phase !== "idle" && popupLogic.phase !== "error";
  setLabel(create, popupLogic.phase === "error" ? "Повторить создание" : "Создать карточку");
  $("popup-card").hidden = popupCard === null;
  if (popupCard) {
    $("popup-front").textContent = popupCard.front;
    $("popup-back").textContent = popupCard.back;
  }
  const save = $<HTMLButtonElement>("popup-save");
  save.disabled = isSaving(popupLogic) || popupLogic.saved;
  save.textContent = popupLogic.saved ? "Сохранено" : "Сохранить";
  placeCard();
}

async function loadCard(word: string, sentence: string, token: number): Promise<void> {
  let card: WordCard | null = null;
  let failure = "";
  try {
    card = await invoke<WordCard>("explain_word", { word, sentence, level: level.value });
  } catch (error) {
    failure = String(error);
  }
  const settled = settle(popupLogic, token, card !== null);
  if (!settled.applied) return;
  popupLogic = settled.state;
  popupCard = card;
  $("popup-card-error").textContent = failure;
  renderCard();
}

let highlighted: HTMLElement[] = [];

/** Marks exactly the words of [start, end) as the active ones, so the popup's word stays visible. */
function highlight(start: number, end: number): void {
  for (const el of highlighted) el.classList.remove("active");
  highlighted = wordsInRange(readerWords, start, end).map((i) => readerWords[i].el);
  for (const el of highlighted) el.classList.add("active");
}

/** Opens the popup for a tapped word or a selected phrase and shows it; the card is made only on the button. */
function openCard(word: string, sentence: string, anchor: () => DOMRect, start: number, end: number): void {
  highlight(start, end);
  popupAnchor = anchor;
  const opened = openPopup(popupLogic, popupKey(word, sentence));
  popupLogic = opened.state;
  if (!opened.reset) {
    placeCard();
    return;
  }
  popupCard = null;
  popupWord = word;
  popupSentence = sentence;
  for (const id of ["popup-error", "popup-card-error", "popup-translate-error"]) $(id).textContent = "";
  $("popup-word").textContent = word;
  $("popup-word-ru").textContent = "";
  $("popup-sentence-ru").textContent = "";
  $("popup-sentence").textContent = sentence;
  $("popup-say-word").hidden = !speakable(word);
  $("popup-say-sentence").hidden = !speakable(sentence);
  popup.hidden = false;
  renderCard();
}

/** The "translate" button: asks the backend for the Russian translation of the word and the sentence. */
async function translateText(): Promise<void> {
  const requested = requestTranslation(popupLogic);
  if (!requested.start) return;
  popupLogic = requested.state;
  const epoch = popupLogic.epoch;
  $("popup-translate-error").textContent = "";
  renderCard();
  let result: Translation | null = null;
  let failure = "";
  try {
    result = await invoke<Translation>("translate", { word: popupWord, sentence: popupSentence });
  } catch (error) {
    failure = String(error);
  }
  const settled = settleTranslation(popupLogic, epoch, result !== null);
  if (!settled.applied) return;
  popupLogic = settled.state;
  $("popup-word-ru").textContent = result?.word ?? "";
  $("popup-sentence-ru").textContent = result?.sentence ?? "";
  $("popup-translate-error").textContent = failure;
  renderCard();
}

/** The "create card" button: asks the backend for the card of the word in the popup. */
function createCard(): void {
  const requested = request(popupLogic);
  if (!requested.start) return;
  popupLogic = requested.state;
  $("popup-card-error").textContent = "";
  renderCard();
  void loadCard(popupWord, popupSentence, popupLogic.token);
}

function closeCard(): void {
  highlight(0, 0);
  popupLogic = close(popupLogic);
  popupAnchor = null;
  popup.hidden = true;
}

async function saveCard(): Promise<void> {
  const card = popupCard;
  const begun = beginSave(popupLogic);
  if (!card || !begun.start) return;
  popupLogic = begun.state;
  const token = popupLogic.token;
  renderCard();
  let failure = "";
  let result: Imported | null = null;
  try {
    result = await invoke<Imported>("save_word_card", { card });
  } catch (error) {
    failure = String(error);
  }
  const ended = endSave(popupLogic, token, result !== null);
  if (!ended.applied) return;
  popupLogic = ended.state;
  popupSaved = result && result.added > 0 ? "Карточка добавлена" : "Карточка обновлена";
  $("popup-card-error").textContent = failure;
  renderCard();
}

function sayInPopup(phrase: string): void {
  $("popup-error").textContent = "";
  void say(phrase, (error) => setPopupError(String(error)));
}
$("popup-say-word").onclick = () => sayInPopup($("popup-word").textContent ?? "");
$("popup-say-sentence").onclick = () => sayInPopup($("popup-sentence").textContent ?? "");
$("popup-create").onclick = createCard;
$("popup-translate").onclick = () => void translateText();
$("popup-save").onclick = () => void saveCard();
$("popup-close").onclick = closeCard;
// Capture phase: a click outside closes the popup first, then the reader may reopen it for the tapped word.
document.addEventListener("click", (event) => {
  // Clicks in the reader are decided by its own handler, so a repeat tap on the same word keeps the popup.
  const target = event.target;
  if (!popup.hidden && target instanceof Node && !popup.contains(target) && !$("reader-body").contains(target)) closeCard();
}, true);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !popup.hidden) closeCard();
});
window.addEventListener("resize", placeCard);
window.addEventListener("scroll", placeCard, true);

let confirmTimer: number | undefined;

async function showTexts(): Promise<void> {
  window.clearTimeout(confirmTimer);
  closeCard();
  $("reader").hidden = true;
  $("texts-view").hidden = false;
  const texts = await invoke<TextSummary[]>("texts");
  $("texts").replaceChildren(...texts.map((t) => {
    const row = document.createElement("li");
    const title = document.createElement("span");
    title.className = "title";
    title.textContent = t.title;
    title.onclick = () => void openText(t.id).catch(fail);
    const remove = document.createElement("button");
    remove.textContent = "✕";
    // Same two-click confirmation as in the card list.
    remove.onclick = () => {
      if (remove.textContent === "✕") {
        remove.textContent = "удалить?";
        window.clearTimeout(confirmTimer);
        confirmTimer = window.setTimeout(() => { remove.textContent = "✕"; }, 3000);
        return;
      }
      invoke("delete_text", { id: t.id }).then(showTexts).catch(fail);
    };
    row.append(title, remove);
    return row;
  }));
}

interface ReaderWord { el: HTMLElement; start: number; end: number }
let readerWords: ReaderWord[] = [];

/** Renders the body so that its text content is unchanged and every word is a span with its offsets. */
function renderBody(body: string): void {
  readerWords = [];
  const nodes: (string | HTMLSpanElement)[] = [];
  let last = 0;
  for (const m of body.matchAll(WORD)) {
    if (m.index > last) nodes.push(body.slice(last, m.index));
    const span = document.createElement("span");
    span.className = "word";
    span.dataset.start = String(m.index);
    span.dataset.end = String(m.index + m[0].length);
    span.textContent = m[0];
    nodes.push(span);
    readerWords.push({ el: span, start: m.index, end: m.index + m[0].length });
    last = m.index + m[0].length;
  }
  if (last < body.length) nodes.push(body.slice(last));
  $("reader-body").replaceChildren(...nodes);
}

let readerText = "";

async function openText(id: number): Promise<void> {
  const full = await invoke<TextFull>("text", { id });
  readerText = full.body;
  closeCard();
  $("reader-title").textContent = full.title;
  renderBody(full.body);
  $("texts-view").hidden = true;
  $("reader").hidden = false;
}

$("reader-body").onclick = (event) => {
  const selection = window.getSelection();
  if (selection && !selection.isCollapsed && selection.rangeCount > 0) {
    const range = selection.getRangeAt(0);
    // Real overlap only: a word that merely touches the range boundary (triple click) is left out.
    const hit = readerWords.filter(({ el }) => {
      const wordRange = document.createRange();
      wordRange.selectNodeContents(el);
      return wordRange.compareBoundaryPoints(Range.START_TO_END, range) > 0
        && wordRange.compareBoundaryPoints(Range.END_TO_START, range) < 0;
    });
    if (hit.length > 0) {
      const start = hit[0].start;
      const end = hit[hit.length - 1].end;
      const anchor = range.cloneRange();
      openCard(readerText.slice(start, end).replace(/\s+/g, " "), sentenceAround(readerText, start, end), () => anchor.getBoundingClientRect(), start, end);
      return;
    }
  }
  const target = event.target;
  if (target instanceof HTMLElement && target.classList.contains("word")) {
    const start = Number(target.dataset.start);
    openCard(target.textContent ?? "", sentenceAround(readerText, start, Number(target.dataset.end)), () => target.getBoundingClientRect(), start, Number(target.dataset.end));
  } else {
    closeCard();
  }
};

$("reader-back").onclick = () => void showTexts().catch(fail);

$("text-save").onclick = async () => {
  const title = $<HTMLInputElement>("text-title");
  const body = $<HTMLTextAreaElement>("text-body");
  if (body.value.trim() === "") return;
  try {
    await invoke("add_text", { title: title.value.trim(), body: body.value });
    title.value = "";
    body.value = "";
    await showTexts();
  } catch (error) {
    fail(error);
  }
};

$("show").onclick = show;
$("say").onclick = () => { if (current) void say(current.back); };
$("say-example").onclick = () => { if (current) void say(current.context); };
ratings.forEach((b) => { b.onclick = () => void rate(Number(b.dataset.rating)); });

$("save").onclick = async () => {
  const box = $<HTMLTextAreaElement>("lines");
  try {
    const r = await invoke<{ added: number; updated: number }>("import", { lines: box.value });
    $("saved").textContent = `Добавлено: ${r.added}, обновлено: ${r.updated}`;
    if (r.added + r.updated > 0) box.value = "";
  } catch (error) {
    fail(error);
  }
};

for (const select of [voice, speed]) {
  select.value = localStorage.getItem(select.id) ?? select.value;
  select.onchange = () => { localStorage.setItem(select.id, select.value); select.blur(); };
}

document.addEventListener("keydown", (e) => {
  if ($("review").hidden || e.metaKey || e.ctrlKey || e.repeat) return;
  if (e.code === "Space") { e.preventDefault(); show(); }
  else if (["1", "2", "3", "4"].includes(e.key)) void rate(Number(e.key));
  else if (e.code === "KeyR" && current && !$("answer").hidden) void say(current.back);
  else if (e.code === "KeyE" && current && !$("answer").hidden && speakable(current.context)) void say(current.context);
});

next().catch(fail);
