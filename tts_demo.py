#!/usr/bin/env python3
"""
Text-to-speech demo with Kokoro-82M (kokoro-onnx, runs locally on CPU).

Setup (once):
  pip install kokoro-onnx soundfile
  mkdir -p models && cd models
  B=https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0
  curl -LO $B/kokoro-v1.0.onnx -O $B/voices-v1.0.bin

Usage:
  python tts_demo.py "Could you tell me where the train station is?"
  python tts_demo.py "Hello" --voice bf_emma --speed 0.9     # British, slower
  python tts_demo.py --list-voices
  python tts_demo.py --compare "Hello there"                  # one file per English voice
"""
from __future__ import annotations

import argparse
import subprocess
import sys
import time
from pathlib import Path

import soundfile as sf
from kokoro_onnx import Kokoro

MODEL = Path("models/kokoro-v1.0.onnx")
VOICES = Path("models/voices-v1.0.bin")
DEFAULT_TEXT = "Could you tell me where the train station is?"


def english_voices(kokoro: Kokoro) -> list[str]:
    # af_/am_ = American female/male, bf_/bm_ = British female/male
    return [v for v in kokoro.get_voices() if v[:2] in ("af", "am", "bf", "bm")]


def synth(kokoro: Kokoro, text: str, voice: str, speed: float, out: Path) -> None:
    lang = "en-gb" if voice.startswith("b") else "en-us"
    t0 = time.perf_counter()
    samples, rate = kokoro.create(text, voice=voice, speed=speed, lang=lang)
    took = time.perf_counter() - t0
    sf.write(out, samples, rate)
    audio_s = len(samples) / rate
    print(f"{out}  voice={voice}  {audio_s:.1f}s audio in {took:.2f}s (RTF {took / audio_s:.2f})")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("text", nargs="?", default=DEFAULT_TEXT)
    ap.add_argument("--voice", default="af_heart")
    ap.add_argument("--speed", type=float, default=1.0)
    ap.add_argument("--out", type=Path, default=Path("tts_out/speech.wav"))
    ap.add_argument("--no-play", action="store_true", help="do not play with afplay (macOS)")
    ap.add_argument("--list-voices", action="store_true")
    ap.add_argument("--compare", action="store_true", help="synthesize the text with every English voice")
    args = ap.parse_args()

    if not MODEL.exists() or not VOICES.exists():
        sys.exit(f"Model files missing ({MODEL}, {VOICES}). See setup in the file header.")
    kokoro = Kokoro(str(MODEL), str(VOICES))

    if args.list_voices:
        print("\n".join(english_voices(kokoro)))
        return

    args.out.parent.mkdir(parents=True, exist_ok=True)
    if args.compare:
        for v in english_voices(kokoro):
            synth(kokoro, args.text, v, args.speed, args.out.parent / f"{v}.wav")
        return

    synth(kokoro, args.text, args.voice, args.speed, args.out)
    if not args.no_play and sys.platform == "darwin":
        subprocess.run(["afplay", str(args.out)], check=False)


if __name__ == "__main__":
    main()
