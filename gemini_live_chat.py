#!/usr/bin/env python3
"""
Speech-to-speech voice chat with the Gemini Live API.

One cloud model hears your audio and answers with audio, so there is no separate
STT / LLM / TTS chain. Gemini detects the end of your turn itself and you can
interrupt it by simply talking. Use headphones (the speaker's voice would
otherwise be heard by the microphone).

Needs GEMINI_API_KEY (environment or ./.env).

Usage:
  python gemini_live_chat.py                  # talk, Ctrl-C to quit
  python gemini_live_chat.py --voice Puck     # pick a prebuilt voice
  python gemini_live_chat.py --no-greet       # wait for you to speak first
  python gemini_live_chat.py --feed clips/clip02.m4a --no-play   # test with a recording

Transcripts of both sides go to chat_workdir/gemini_transcript.jsonl.
"""
from __future__ import annotations

import argparse
import asyncio
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path

import numpy as np
import sounddevice as sd
from google import genai
from google.genai import types

SEND_RATE = 16_000   # microphone -> Gemini
RECV_RATE = 24_000   # Gemini -> speakers
BLOCK = 1024         # samples per microphone block (64 ms)
LOG = Path("chat_workdir/gemini_transcript.jsonl")

INSTRUCTION = """\
You are a friendly English conversation partner for a learner of English. You are heard \
through speakers, so:
- Answer in 1 to 3 short, natural spoken sentences. Keep the conversation going, usually \
ending with one short question.
- Listen closely to exactly what the learner says. If they make a clear grammar mistake, \
first answer naturally, then add one short correction: You could say, "<corrected sentence>". \
Correct at most one mistake per turn, the most important one. Say nothing about mistakes \
if there are none.
- If the learner interrupts you, drop what you were saying and respond to the new message.
"""


def load_dotenv(path: Path = Path(".env")) -> None:
    if not path.is_file():
        return
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            key, _, value = line.partition("=")
            os.environ.setdefault(key.removeprefix("export ").strip(), value.strip().strip("'\""))


class Playback:
    """Speaker output fed from a buffer, so playback can be dropped instantly on interruption."""

    def __init__(self) -> None:
        self.buf = bytearray()
        self.lock = threading.Lock()
        self.stream = sd.RawOutputStream(samplerate=RECV_RATE, channels=1, dtype="int16",
                                         callback=self._callback)

    def _callback(self, outdata, frames, time_info, status) -> None:
        need = frames * 2
        with self.lock:
            chunk = bytes(self.buf[:need])
            del self.buf[:need]
        outdata[:len(chunk)] = chunk
        if len(chunk) < need:
            outdata[len(chunk):] = b"\x00" * (need - len(chunk))

    def add(self, data: bytes) -> None:
        with self.lock:
            self.buf.extend(data)

    def clear(self) -> None:
        with self.lock:
            self.buf.clear()


class State:
    def __init__(self) -> None:
        self.last_loud = 0.0          # when the microphone last heard speech
        self.awaiting_audio = True    # next audio chunk is the first of a reply
        self.user_text = ""
        self.model_text = ""
        self.turn_done = asyncio.Event()


def log(role: str, text: str, **extra) -> None:
    LOG.parent.mkdir(exist_ok=True)
    with LOG.open("a", encoding="utf-8") as f:
        f.write(json.dumps({"ts": time.time(), "role": role, "text": text, **extra},
                           ensure_ascii=False) + "\n")


def decode_file(path: str) -> bytes:
    """Any audio file -> 16 kHz mono int16 PCM bytes (via ffmpeg)."""
    return subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-i", path, "-f", "s16le",
                           "-ac", "1", "-ar", str(SEND_RATE), "-"],
                          check=True, capture_output=True).stdout


def blob(data: bytes) -> types.Blob:
    return types.Blob(data=data, mime_type=f"audio/pcm;rate={SEND_RATE}")


async def send_mic(session, st: State) -> None:
    loop = asyncio.get_running_loop()
    q: asyncio.Queue[bytes] = asyncio.Queue(maxsize=100)

    def push(data: bytes) -> None:
        if not q.full():
            q.put_nowait(data)

    def callback(indata, frames, time_info, status) -> None:
        data = bytes(indata)
        if np.sqrt(np.mean((np.frombuffer(data, np.int16) / 32768.0) ** 2)) > 0.01:
            st.last_loud = time.monotonic()
        loop.call_soon_threadsafe(push, data)

    with sd.RawInputStream(samplerate=SEND_RATE, channels=1, dtype="int16",
                           blocksize=BLOCK, callback=callback):
        while True:
            await session.send_realtime_input(audio=blob(await q.get()))


async def feed_file(session, st: State, path: str) -> None:
    """Test mode: stream a recording in real time (+ trailing silence), then wait for the reply."""
    pcm = decode_file(path) + bytes(2 * SEND_RATE * 2)     # 2 s of silence ends the turn
    step = BLOCK * 2
    for i in range(0, len(pcm), step):
        chunk = pcm[i:i + step]
        if np.abs(np.frombuffer(chunk, np.int16)).max() > 300:
            st.last_loud = time.monotonic()
        await session.send_realtime_input(audio=blob(chunk))
        await asyncio.sleep(BLOCK / SEND_RATE)
    await st.turn_done.wait()


def flush_turn(st: State, interrupted: bool) -> None:
    if st.user_text.strip():
        print(f"You:    {st.user_text.strip()}")
        log("learner", st.user_text.strip())
    if st.model_text.strip():
        tag = "  [interrupted]" if interrupted else ""
        print(f"Gemini: {st.model_text.strip()}{tag}\n")
        log("tutor", st.model_text.strip(), interrupted=interrupted)
    st.user_text = st.model_text = ""
    st.awaiting_audio = True


async def receive(session, st: State, play: Playback | None, stop_after_turn: bool) -> None:
    while True:
        async for r in session.receive():
            sc = r.server_content
            if not sc:
                continue
            if sc.interrupted:
                if play:
                    play.clear()
                flush_turn(st, interrupted=True)
            if sc.input_transcription and sc.input_transcription.text:
                st.user_text += sc.input_transcription.text
            if sc.output_transcription and sc.output_transcription.text:
                st.model_text += sc.output_transcription.text
            if sc.model_turn:
                for part in sc.model_turn.parts:
                    if part.inline_data and isinstance(part.inline_data.data, bytes):
                        if st.awaiting_audio:
                            st.awaiting_audio = False
                            if st.last_loud and time.monotonic() - st.last_loud < 20:
                                print(f"  [first audio {time.monotonic() - st.last_loud:.2f}s "
                                      f"after you stopped speaking]")
                        if play:
                            play.add(part.inline_data.data)
            if sc.turn_complete:
                flush_turn(st, interrupted=False)
                st.turn_done.set()
                if stop_after_turn:
                    return


async def run(args: argparse.Namespace) -> None:
    client = genai.Client(http_options={"api_version": "v1beta"})
    config: dict = {
        "response_modalities": ["AUDIO"],
        "system_instruction": INSTRUCTION,
        "input_audio_transcription": {},
        "output_audio_transcription": {},
    }
    if args.voice:
        config["speech_config"] = {"voice_config": {"prebuilt_voice_config": {"voice_name": args.voice}}}

    st = State()
    play = None if args.no_play else Playback()
    async with client.aio.live.connect(model=args.model, config=config) as session:
        if play:
            play.stream.start()
        try:
            if args.feed:
                print(f"Feeding {args.feed} to {args.model} ...")
                sender = feed_file(session, st, args.feed)
            else:
                print(f"Connected to {args.model}. Speak (headphones!). Ctrl-C to quit.\n")
                if not args.no_greet:
                    await session.send_realtime_input(
                        text="Greet me briefly and ask one easy question to start a conversation.")
                sender = send_mic(session, st)
            tasks = [asyncio.create_task(sender),
                     asyncio.create_task(receive(session, st, play, bool(args.feed)))]
            done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for t in pending:
                t.cancel()
            for t in done:
                t.result()
            if args.feed and play:
                await asyncio.sleep(len(play.buf) / 2 / RECV_RATE + 0.3)  # let the reply finish
        finally:
            if play:
                play.stream.stop()


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--model", default="gemini-4-live")
    ap.add_argument("--voice", default=None, help="prebuilt voice name, e.g. Puck, Kore, Aoede, Charon")
    ap.add_argument("--no-greet", action="store_true", help="do not start with a greeting")
    ap.add_argument("--feed", metavar="FILE", help="test mode: send this recording instead of the microphone")
    ap.add_argument("--no-play", action="store_true", help="do not play the reply (test mode)")
    args = ap.parse_args()
    load_dotenv()
    if not (os.environ.get("GEMINI_API_KEY") or os.environ.get("GOOGLE_API_KEY")):
        sys.exit("Set GEMINI_API_KEY (environment or .env).")
    try:
        asyncio.run(run(args))
    except KeyboardInterrupt:
        print("\nBye.")


if __name__ == "__main__":
    main()
