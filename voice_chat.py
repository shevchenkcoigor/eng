#!/usr/bin/env python3
"""
Voice chat prototype: microphone -> Parakeet (STT) -> Claude Code -> Kokoro (TTS).

Everything except the Claude call runs locally. Claude is reached through the
`claude` CLI in headless mode (`claude -p`), so it uses your Claude Code login and
needs no API key.

You can interrupt: while Claude is thinking or speaking the microphone stays open;
as soon as you start talking the reply is cut off and Claude answers what you said
now (it is told which part of its reply you heard before interrupting).
Use headphones: with speakers the assistant's own voice can interrupt itself.

Usage:
  python voice_chat.py                  # hands-free: speak, pause, it answers
  python voice_chat.py --silence 2      # wait longer before deciding you are done
  python voice_chat.py --barge-level 0.05   # speakers: harder to interrupt, no self-interrupts
  python voice_chat.py --no-barge       # no interrupting, wait for the reply to end
  python voice_chat.py --manual         # Enter = start recording, Enter = stop
  python voice_chat.py --text           # type instead of speaking (for testing)
  python voice_chat.py --no-speak       # print Claude's reply, do not read it aloud
  python voice_chat.py --model sonnet --voice bf_emma --speed 0.95

Say or type "quit" (or press Ctrl-C) to leave.
"""
from __future__ import annotations

import argparse
import collections
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

import numpy as np
import soundfile as sf

SAMPLE_RATE = 16_000
PARAKEET = "mlx-community/parakeet-tdt-0.6b-v2"
KOKORO_MODEL = Path("models/kokoro-v1.0.onnx")
KOKORO_VOICES = Path("models/voices-v1.0.bin")
WORKDIR = Path("chat_workdir")  # claude runs here, so project files are not loaded as context
MAX_HISTORY = 20                # messages sent to Claude each turn
CLEAR_LINE = "\r\x1b[K"

SYSTEM_PROMPT = """\
You are a friendly English conversation partner for a learner of English. Your reply is \
read aloud by a speech synthesizer, so:
- Answer in 1 to 3 short, natural spoken sentences. No markdown, lists, emoji or symbols.
- Keep the conversation going: usually end with one short question.
- The learner's words come from speech recognition and keep their grammar mistakes on \
purpose. If the learner made a clear grammar mistake, first answer naturally, then add \
one short correction in the form: You could say, "<corrected sentence>". Correct at most \
one mistake per turn, the most important one. Say nothing about mistakes if there are none.
- Treat odd or missing words as possible recognition errors, not as the learner's mistakes.
- You get the conversation so far. A Tutor line ending in [interrupted by the learner] was \
cut off while you were speaking: the learner heard only that much. Respond to what the \
learner said last; do not finish your cut-off thought unless they ask for it.
- Several Learner lines in a row mean you were interrupted before you could answer; \
answer them together.
- Output only the Tutor's next reply, with no "Tutor:" label.
"""


# -------------------------------------------------------------------- STT ---

class Endpointer:
    """Decides from per-block loudness (RMS) when speech starts and when it has ended.

    Learns the room's noise level from the first `calib_s` seconds, then treats anything
    `factor` times louder as speech. Speech ends after `silence_s` of quiet. `min_level`
    can be raised from outside (while the assistant is talking) to ignore its own echo."""

    def __init__(self, block_s: float, silence_s: float = 1.2, calib_s: float = 0.5,
                 min_speech_s: float = 0.3, factor: float = 3.0, floor_min: float = 0.006) -> None:
        self.silence_blocks = max(1, round(silence_s / block_s))
        self.calib_blocks = max(1, round(calib_s / block_s))
        self.min_speech_blocks = max(1, round(min_speech_s / block_s))
        self.factor, self.floor_min = factor, floor_min
        self.min_level = 0.0
        self.noise: list[float] = []
        self.threshold: float | None = None
        self.recent: collections.deque[bool] = collections.deque(maxlen=self.min_speech_blocks * 2)
        self.quiet_run = 0
        self.started = False

    @property
    def effective(self) -> float:
        return max(self.threshold or 0.0, self.min_level)

    def feed(self, rms: float) -> str:
        """Returns 'calibrating', 'waiting', 'speech' or 'done'."""
        if self.threshold is None:
            self.noise.append(rms)
            if len(self.noise) >= self.calib_blocks:
                self.threshold = max(self.floor_min, float(np.median(self.noise)) * self.factor)
            return "calibrating"
        loud = rms > self.effective
        if not self.started:
            # speech starts when enough loud blocks fall in a short window; they need not be
            # consecutive, because normal speech dips below the threshold between syllables
            self.recent.append(loud)
            if sum(self.recent) >= self.min_speech_blocks:
                self.started, self.quiet_run = True, 0
                return "speech"
            return "waiting"
        self.quiet_run = 0 if loud else self.quiet_run + 1
        return "done" if self.quiet_run >= self.silence_blocks else "speech"


class Listener:
    def __init__(self) -> None:
        from parakeet_mlx import from_pretrained
        t0 = time.perf_counter()
        self.model = from_pretrained(PARAKEET)
        print(f"  STT loaded in {time.perf_counter() - t0:.1f}s")

    def record(self) -> np.ndarray:
        import sounddevice as sd
        chunks: list[np.ndarray] = []
        stream = sd.InputStream(samplerate=SAMPLE_RATE, channels=1, dtype="float32",
                                callback=lambda indata, *_: chunks.append(indata.copy()))
        input("  [Enter] to start recording... ")
        with stream:
            input("  recording - [Enter] to stop... ")
        return np.concatenate(chunks)[:, 0] if chunks else np.zeros(0, np.float32)

    def record_auto(self, silence_s: float, turn: "Turn | None" = None,
                    barge_level: float = 0.012, max_s: float = 60) -> np.ndarray:
        """Records hands-free: starts when you speak, stops after `silence_s` of quiet.

        While `turn` (the assistant's reply) is busy the bar for "speech" is raised to
        `barge_level`; if you cross it, the reply is cancelled and recording goes on."""
        import sounddevice as sd
        block_s = 0.03
        blocks: queue.Queue[np.ndarray] = queue.Queue()
        pre: collections.deque[np.ndarray] = collections.deque(maxlen=15)  # 0.45 s before speech
        frames: list[np.ndarray] = []
        ep = Endpointer(block_s, silence_s)
        n = 0
        print("  calibrating (0.5 s of quiet), then speak and pause when you are done")
        with sd.InputStream(samplerate=SAMPLE_RATE, channels=1, dtype="float32",
                            blocksize=int(SAMPLE_RATE * block_s),
                            callback=lambda indata, *_: blocks.put(indata[:, 0].copy())):
            while True:
                try:
                    block = blocks.get(timeout=1)
                except queue.Empty:
                    continue
                busy = turn is not None and turn.busy()
                ep.min_level = barge_level if busy else 0.0
                was_started = ep.started
                rms = float(np.sqrt(np.mean(block ** 2)))
                state = ep.feed(rms)
                n += 1
                if n % 4 == 0:  # live meter: if it stays at 0.000 the terminal has no mic access
                    bar = "█" * min(30, int(rms * 400))
                    thr = f"{ep.effective:.3f}" if ep.threshold else "..."
                    print(f"\r  level {rms:.3f} (speech above {thr}) {bar:<30}", end="", flush=True)
                if state == "calibrating":
                    continue
                if not was_started and ep.started:
                    if busy:
                        turn.cancel()
                        print(f"{CLEAR_LINE}  interrupted, listening to you...")
                    else:
                        print(f"{CLEAR_LINE}  heard you, recording...")
                    frames = list(pre)
                if ep.started:
                    frames.append(block)
                else:
                    pre.append(block)
                if state == "done" or len(frames) * block_s > max_s:
                    print()
                    break
        return np.concatenate(frames) if frames else np.zeros(0, np.float32)

    def transcribe(self, audio: np.ndarray) -> str:
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "utterance.wav"
            sf.write(path, audio, SAMPLE_RATE)
            return self.model.transcribe(path).text.strip()


# -------------------------------------------------------------------- TTS ---

def clean_for_speech(text: str) -> str:
    text = re.sub(r"[*_`#>]+", "", text)
    return re.sub(r"\s+", " ", text).strip()


def split_sentences(text: str) -> list[str]:
    parts = re.split(r"(?<=[.!?])\s+", text)
    return [p for p in parts if p.strip()]


class Speaker:
    """Synthesizes sentence by sentence; plays one while the next is being made.
    Stops within ~20 ms when `cancel` is set."""

    PLAY_CMD = ["afplay"]

    def __init__(self, voice: str, speed: float) -> None:
        from kokoro_onnx import Kokoro
        t0 = time.perf_counter()
        self.kokoro = Kokoro(str(KOKORO_MODEL), str(KOKORO_VOICES))
        self.voice, self.speed = voice, speed
        self.lang = "en-gb" if voice.startswith("b") else "en-us"
        print(f"  TTS loaded in {time.perf_counter() - t0:.1f}s")

    def say(self, text: str, cancel: threading.Event, spoken: list[str]) -> None:
        """Plays `text`; appends each sentence to `spoken` once it was played in full."""
        q: queue.Queue[tuple[str, Path] | None] = queue.Queue(maxsize=2)
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)

        def put(item) -> None:
            while not cancel.is_set():
                try:
                    q.put(item, timeout=0.1)
                    return
                except queue.Full:
                    pass

        def producer() -> None:
            try:
                for i, sentence in enumerate(split_sentences(clean_for_speech(text))):
                    if cancel.is_set():
                        return
                    samples, rate = self.kokoro.create(sentence, voice=self.voice,
                                                       speed=self.speed, lang=self.lang)
                    path = Path(tmp.name) / f"{i}.wav"
                    sf.write(path, samples, rate)
                    put((sentence, path))
            except Exception as e:  # noqa: BLE001 - never let the worker die silently
                print(f"{CLEAR_LINE}  TTS error: {e}", file=sys.stderr)
            finally:
                put(None)

        worker = threading.Thread(target=producer, daemon=True)
        worker.start()
        try:
            while not cancel.is_set():
                try:
                    item = q.get(timeout=0.1)
                except queue.Empty:
                    continue
                if item is None:
                    break
                sentence, path = item
                proc = subprocess.Popen([*self.PLAY_CMD, str(path)])
                while proc.poll() is None:
                    if cancel.is_set():
                        proc.kill()
                        proc.wait()
                        break
                    time.sleep(0.02)
                else:
                    spoken.append(sentence)
        finally:
            worker.join(timeout=5)
            tmp.cleanup()


# ----------------------------------------------------------------- Claude ---

class Claude:
    def __init__(self, model: str) -> None:
        self.model = model
        WORKDIR.mkdir(exist_ok=True)

    @staticmethod
    def format_prompt(history: list[tuple[str, str]]) -> str:
        lines = [f"{role}: {text}" for role, text in history]
        return ("Conversation so far (Tutor lines are what you already said aloud):\n"
                + "\n".join(lines) + "\n\nWrite the Tutor's next reply.")

    def ask(self, history: list[tuple[str, str]], cancel: threading.Event) -> str | None:
        """Returns the reply, or None if `cancel` was set first (the process is killed)."""
        cmd = ["claude", "-p", "--model", self.model, "--tools", "", "--disable-slash-commands",
               "--no-session-persistence", "--system-prompt", SYSTEM_PROMPT]
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True, cwd=WORKDIR)
        deadline = time.monotonic() + 180
        prompt: str | None = self.format_prompt(history)
        while True:
            if cancel.is_set() or time.monotonic() > deadline:
                proc.kill()
                proc.communicate()
                if cancel.is_set():
                    return None
                raise RuntimeError("claude timed out")
            try:
                out, err = proc.communicate(prompt, timeout=0.1)
                break
            except subprocess.TimeoutExpired:
                prompt = None  # already handed over; keep waiting for the output
        if proc.returncode != 0:
            raise RuntimeError(f"claude exited with {proc.returncode}: {err.strip()[:300]}")
        return out.strip()


class Turn:
    """One assistant reply (ask Claude, then speak it) running in a background thread,
    so the main thread can keep listening and cancel it when the user speaks."""

    GRACE_S = 0.5  # after the voice stops, ignore its room echo a little longer

    def __init__(self, claude: Claude, speaker: Speaker | None,
                 history: list[tuple[str, str]]) -> None:
        self.claude, self.speaker = claude, speaker
        self.cancel_ev = threading.Event()
        self.done = threading.Event()
        self.reply: str | None = None
        self.spoken: list[str] = []
        self.ended_at = 0.0
        self.thread = threading.Thread(target=self._run, args=(list(history),), daemon=True)
        self.thread.start()

    def _run(self, history: list[tuple[str, str]]) -> None:
        try:
            t0 = time.perf_counter()
            reply = self.claude.ask(history, self.cancel_ev)
            if reply is None:
                return
            self.reply = reply
            print(f"{CLEAR_LINE}Claude: {reply}   [LLM {time.perf_counter() - t0:.1f}s]\n", flush=True)
            if self.speaker and reply:
                self.speaker.say(reply, self.cancel_ev, self.spoken)
            else:
                self.spoken = split_sentences(clean_for_speech(reply))
        except Exception as e:  # noqa: BLE001 - keep the chat alive on a failed turn
            print(f"{CLEAR_LINE}  error: {e}", file=sys.stderr)
        finally:
            self.ended_at = time.monotonic()
            self.done.set()

    def busy(self) -> bool:
        """True while the reply is being made or spoken (plus a short echo grace)."""
        if self.cancel_ev.is_set():
            return False
        if not self.done.is_set():
            return True
        return time.monotonic() - self.ended_at < self.GRACE_S

    def cancel(self) -> None:
        self.cancel_ev.set()

    def finish(self) -> str | None:
        """Wait for the thread to stop; return the Tutor line for the history, if any."""
        self.thread.join(timeout=10)
        if not (self.reply and self.spoken):
            return None
        text = " ".join(self.spoken)
        return text if len(self.spoken) == len(split_sentences(clean_for_speech(self.reply))) \
            else text + " [interrupted by the learner]"


# ------------------------------------------------------------------- main ---

def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--text", action="store_true", help="type instead of using the microphone")
    ap.add_argument("--no-speak", action="store_true", help="do not read replies aloud")
    ap.add_argument("--manual", action="store_true",
                    help="press Enter to start and stop recording instead of automatic detection")
    ap.add_argument("--silence", type=float, default=1.2,
                    help="seconds of quiet that end your turn (default 1.2; raise it if you pause a lot)")
    ap.add_argument("--barge-level", type=float, default=0.012,
                    help="loudness needed to interrupt a reply (default 0.012, for headphones; "
                         "on speakers raise it, e.g. 0.05, if the voice interrupts itself)")
    ap.add_argument("--no-barge", action="store_true", help="do not allow interrupting")
    ap.add_argument("--model", default="haiku", help="claude model alias or id (default: haiku, fastest)")
    ap.add_argument("--voice", default="af_heart")
    ap.add_argument("--speed", type=float, default=1.0)
    args = ap.parse_args()
    barge_level = float("inf") if args.no_barge else args.barge_level

    print("Loading models...")
    listener = None if args.text else Listener()
    speaker = None if args.no_speak else Speaker(args.voice, args.speed)
    claude = Claude(args.model)
    print("Ready. Say or type 'quit' to leave.\n")

    history: list[tuple[str, str]] = []
    turn: Turn | None = None
    try:
        while True:
            try:
                if args.text:
                    heard = input("You: ").strip()
                else:
                    if args.manual:
                        if turn:
                            turn.done.wait()
                        audio = listener.record()
                    else:
                        if turn is None:
                            time.sleep(0.4)
                        audio = listener.record_auto(args.silence, turn, barge_level)
                    if len(audio) < SAMPLE_RATE * 0.3:
                        if args.manual:
                            print("  (too short, try again)")
                        continue
                    sf.write(WORKDIR / "last_utterance.wav", audio, SAMPLE_RATE)  # for debugging
                    t0 = time.perf_counter()
                    heard = listener.transcribe(audio)
                    print(f"You: {heard}   [STT {time.perf_counter() - t0:.2f}s, "
                          f"audio {len(audio) / SAMPLE_RATE:.1f}s, peak {np.abs(audio).max():.2f}]")
                    if not heard:
                        print("  (nothing recognized: speak closer or a bit louder, English only)")

                # the previous reply is over (finished, or cut off by this utterance)
                if turn is not None:
                    said = turn.finish()
                    if said:
                        history.append(("Tutor", said))
                    turn = None
                if not heard:
                    continue
                if heard.lower().strip(" .!?") in {"quit", "exit", "stop"}:
                    break

                history.append(("Learner", heard))
                turn = Turn(claude, speaker, history[-MAX_HISTORY:])
                if args.text:
                    turn.done.wait()
            except (KeyboardInterrupt, EOFError):
                break
            except Exception as e:  # keep the chat alive on a failed turn
                print(f"  error: {e}", file=sys.stderr)
    finally:
        if turn is not None:
            turn.cancel()


if __name__ == "__main__":
    main()
