#!/usr/bin/env python3
"""
Speech-to-text benchmark for an English-learning app.

Compares local Whisper models (faster-whisper) and Groq's cloud Whisper on YOUR
recordings, and reports per model:
  - WER            word error rate vs. what you actually said (lower = better)
  - Mistakes kept  share of deliberate grammar mistakes left in the transcript
                   (higher = better; a model that "fixes" them is bad for feedback)
  - Insertions     extra words the model invented (hallucination signal)
  - RTF            processing time / audio length (0.1 = 10 s audio in 1 s)
  - Load           model load time (local only)

Usage:
  pip install faster-whisper jiwer requests
  export GROQ_API_KEY=...        # optional, free key from console.groq.com
  python stt_bench.py            # uses ./clips and ./references.csv

  python stt_bench.py --models base.en small.en --no-groq
  python stt_bench.py --models --parakeet --no-groq   # only Parakeet (pip install parakeet-mlx)
  python stt_bench.py --prompt "Transcribe exactly as spoken, keep grammar mistakes."
"""
from __future__ import annotations

import argparse
import csv
import os
import re
import statistics
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path

import jiwer

SAMPLE_RATE = 16_000
DEFAULT_MODELS = ["tiny.en", "base.en", "small.en", "large-v3-turbo"]
GROQ_URL = "https://api.groq.com/openai/v1/audio/transcriptions"
GROQ_MODEL = "whisper-large-v3-turbo"
PARAKEET_MODELS = ["mlx-community/parakeet-tdt-0.6b-v2", "mlx-community/parakeet-tdt-0.6b-v3"]


# ---------------------------------------------------------------- scoring ---

_NUM_WORDS = {
    "0": "zero", "1": "one", "2": "two", "3": "three", "4": "four", "5": "five",
    "6": "six", "7": "seven", "8": "eight", "9": "nine", "10": "ten",
}


def normalize(text: str) -> str:
    """Lowercase, drop punctuation, spell small numbers, collapse spaces."""
    text = text.lower().replace("’", "'")
    text = re.sub(r"[^a-z0-9' ]+", " ", text)
    text = re.sub(r"(?<![a-z])'|'(?![a-z])", " ", text)  # stray quotes
    words = [_NUM_WORDS.get(w, w) for w in text.split()]
    return " ".join(words)


def mistakes_kept(hyp: str, mistakes: list[str]) -> tuple[int, int]:
    """How many deliberate mistake phrases survive verbatim in the transcript."""
    padded = f" {normalize(hyp)} "
    kept = sum(1 for m in mistakes if f" {normalize(m)} " in padded)
    return kept, len(mistakes)


@dataclass
class Clip:
    path: Path
    reference: str
    mistakes: list[str]
    audio: object = None       # numpy array, 16 kHz mono
    duration: float = 0.0


@dataclass
class Result:
    model: str
    rows: list[dict] = field(default_factory=list)
    load_s: float | None = None


def decode_audio(path: Path):
    """16 kHz mono float32. Uses faster-whisper's PyAV decoder, falls back to ffmpeg
    (some PyAV releases are incompatible with faster-whisper's decoder)."""
    try:
        from faster_whisper.audio import decode_audio as fw_decode
        return fw_decode(str(path), sampling_rate=SAMPLE_RATE)
    except Exception:
        import subprocess
        import numpy as np
        raw = subprocess.run(
            ["ffmpeg", "-nostdin", "-loglevel", "error", "-i", str(path),
             "-f", "f32le", "-ac", "1", "-ar", str(SAMPLE_RATE), "-"],
            check=True, capture_output=True).stdout
        return np.frombuffer(raw, dtype=np.float32).copy()


def load_clips(clips_dir: Path, refs_csv: Path) -> list[Clip]:
    clips: list[Clip] = []
    with refs_csv.open(newline="", encoding="utf-8") as f:
        for row in csv.DictReader(f):
            path = clips_dir / row["file"].strip()
            if not path.exists():
                print(f"  skip (missing audio): {path}", file=sys.stderr)
                continue
            mistakes = [m.strip() for m in (row.get("mistakes") or "").split("|") if m.strip()]
            clip = Clip(path, row["text"].strip(), mistakes)
            clip.audio = decode_audio(path)
            clip.duration = len(clip.audio) / SAMPLE_RATE
            clips.append(clip)
    if not clips:
        sys.exit(f"No clips found. Put audio in {clips_dir}/ and list it in {refs_csv}.")
    return clips


def score(model: str, clip: Clip, hyp: str, seconds: float) -> dict:
    ref_n, hyp_n = normalize(clip.reference), normalize(hyp)
    out = jiwer.process_words(ref_n, hyp_n or "<empty>")
    kept, total = mistakes_kept(hyp, clip.mistakes)
    return {
        "model": model,
        "file": clip.path.name,
        "reference": clip.reference,
        "hypothesis": hyp.strip(),
        "wer": out.wer,
        "insertions": out.insertions,
        "ref_words": len(ref_n.split()),
        "mistakes_kept": kept,
        "mistakes_total": total,
        "audio_s": clip.duration,
        "proc_s": seconds,
    }


# ---------------------------------------------------------------- engines ---

def run_local(name: str, clips: list[Clip], device: str, beam: int, prompt: str | None) -> Result:
    from faster_whisper import WhisperModel

    compute = "float16" if device == "cuda" else "int8"
    print(f"\n▶ {name}  (local, {device}, {compute})")
    t0 = time.perf_counter()
    model = WhisperModel(name, device=device, compute_type=compute)
    res = Result(name, load_s=time.perf_counter() - t0)

    opts = dict(language="en", beam_size=beam, temperature=0.0,
                condition_on_previous_text=False, vad_filter=False,
                initial_prompt=prompt)

    # warm-up so the first clip's timing isn't inflated
    list(model.transcribe(clips[0].audio, **opts)[0])

    for clip in clips:
        t0 = time.perf_counter()
        segments, _ = model.transcribe(clip.audio, **opts)
        hyp = " ".join(s.text.strip() for s in segments)  # generator: consume to time it
        res.rows.append(score(name, clip, hyp, time.perf_counter() - t0))
        print(f"  {clip.path.name}: {hyp.strip()}")
    return res


def run_parakeet(hf_id: str, clips: list[Clip]) -> Result:
    """NVIDIA Parakeet TDT via parakeet-mlx (Apple Silicon only). It takes a file path,
    so its time includes decoding the audio file (a few ms for short clips)."""
    from parakeet_mlx import from_pretrained

    name = "parakeet:" + hf_id.rsplit("/", 1)[-1]
    print(f"\n▶ {name}  (local, mlx)")
    t0 = time.perf_counter()
    model = from_pretrained(hf_id)
    res = Result(name, load_s=time.perf_counter() - t0)

    model.transcribe(clips[0].path)  # warm-up (kernel compilation)

    for clip in clips:
        t0 = time.perf_counter()
        hyp = model.transcribe(clip.path).text
        res.rows.append(score(name, clip, hyp, time.perf_counter() - t0))
        print(f"  {clip.path.name}: {hyp.strip()}")
    return res


def run_groq(clips: list[Clip], prompt: str | None) -> Result | None:
    key = os.environ.get("GROQ_API_KEY")
    if not key:
        print("\n(no GROQ_API_KEY set: skipping cloud baseline)")
        return None
    import requests

    name = f"groq:{GROQ_MODEL}"
    print(f"\n▶ {name}  (cloud)")
    res = Result(name)
    for clip in clips:
        data = {"model": GROQ_MODEL, "language": "en", "temperature": "0",
                "response_format": "json"}
        if prompt:
            data["prompt"] = prompt
        t0 = time.perf_counter()
        for attempt in range(3):
            with clip.path.open("rb") as f:
                r = requests.post(GROQ_URL, headers={"Authorization": f"Bearer {key}"},
                                  data=data, files={"file": (clip.path.name, f)}, timeout=60)
            if r.status_code != 429:
                break
            time.sleep(float(r.headers.get("retry-after", 5)))
        if not r.ok:
            print(f"  {clip.path.name}: ERROR {r.status_code} {r.text[:200]}")
            continue
        hyp = r.json().get("text", "")
        res.rows.append(score(name, clip, hyp, time.perf_counter() - t0))
        print(f"  {clip.path.name}: {hyp.strip()}")
    return res


# ---------------------------------------------------------------- report ----

def summarize(results: list[Result]) -> list[dict]:
    table = []
    for r in results:
        if not r.rows:
            continue
        words = sum(x["ref_words"] for x in r.rows)
        # corpus WER: weight each clip by its length
        wer = sum(x["wer"] * x["ref_words"] for x in r.rows) / max(words, 1)
        kept = sum(x["mistakes_kept"] for x in r.rows)
        total = sum(x["mistakes_total"] for x in r.rows)
        rtf = sum(x["proc_s"] for x in r.rows) / sum(x["audio_s"] for x in r.rows)
        table.append({
            "model": r.model,
            "WER %": f"{wer * 100:.1f}",
            "mistakes kept": f"{kept}/{total}" + (f" ({kept / total * 100:.0f}%)" if total else ""),
            "insertions": str(sum(x["insertions"] for x in r.rows)),
            "RTF": f"{rtf:.3f}",
            "median s/clip": f"{statistics.median(x['proc_s'] for x in r.rows):.2f}",
            "load s": f"{r.load_s:.1f}" if r.load_s is not None else "-",
        })
    return table


def print_table(table: list[dict]) -> None:
    if not table:
        return
    cols = list(table[0])
    widths = {c: max(len(c), *(len(row[c]) for row in table)) for c in cols}
    line = "  ".join(c.ljust(widths[c]) for c in cols)
    print("\n" + line + "\n" + "-" * len(line))
    for row in table:
        print("  ".join(row[c].ljust(widths[c]) for c in cols))
    print("\nWER: lower is better · mistakes kept: higher is better · "
          "RTF < 1 means faster than real time (cloud RTF includes network)")


def load_dotenv(path: Path = Path(".env")) -> None:
    """Minimal .env reader (KEY=VALUE lines). Real environment variables win."""
    if not path.is_file():
        return
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, value = line.partition("=")
        key = key.removeprefix("export ").strip()
        os.environ.setdefault(key, value.strip().strip("'\""))


def main() -> None:
    load_dotenv()
    ap =argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--clips", type=Path, default=Path("clips"))
    ap.add_argument("--refs", type=Path, default=Path("references.csv"))
    ap.add_argument("--models", nargs="*", default=DEFAULT_MODELS)
    ap.add_argument("--device", default="auto", choices=["auto", "cpu", "cuda"])
    ap.add_argument("--beam", type=int, default=5)
    ap.add_argument("--prompt", default=None, help="initial prompt passed to every model")
    ap.add_argument("--no-groq", action="store_true")
    ap.add_argument("--parakeet", nargs="*", metavar="HF_ID", default=None,
                    help="also run NVIDIA Parakeet via parakeet-mlx (Apple Silicon); "
                         "no value = " + ", ".join(PARAKEET_MODELS))
    ap.add_argument("--out", type=Path, default=Path("results.csv"))
    args = ap.parse_args()

    device = args.device
    if device == "auto":
        try:
            import ctranslate2
            device = "cuda" if ctranslate2.get_cuda_device_count() > 0 else "cpu"
        except Exception:
            device = "cpu"

    clips = load_clips(args.clips, args.refs)
    total_audio = sum(c.duration for c in clips)
    print(f"{len(clips)} clips, {total_audio:.0f} s of audio, "
          f"{sum(len(c.mistakes) for c in clips)} deliberate mistakes")

    results = [run_local(m, clips, device, args.beam, args.prompt) for m in args.models]
    if args.parakeet is not None:
        results += [run_parakeet(m, clips) for m in (args.parakeet or PARAKEET_MODELS)]
    if not args.no_groq and (g := run_groq(clips, args.prompt)):
        results.append(g)

    rows = [row for r in results for row in r.rows]
    with args.out.open("w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0]))
        w.writeheader()
        w.writerows(rows)

    print_table(summarize(results))
    print(f"\nPer-clip details: {args.out}")


if __name__ == "__main__":
    main()
