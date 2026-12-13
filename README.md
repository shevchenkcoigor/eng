# STT benchmark for learner speech

Compares local Whisper (tiny.en, base.en, small.en, large-v3-turbo) and Groq's free
cloud Whisper large-v3-turbo on your own recordings.

## 1. Install

```bash
python3 -m venv .venv && source .venv/bin/activate
pip install faster-whisper jiwer requests
```

ffmpeg must be installed (`sudo apt install ffmpeg` / `brew install ffmpeg`).

## 2. Record

- Read each sentence in `references.csv` **exactly as written, mistakes included**.
- Save as `clips/clip01.wav` … `clips/clip25.wav` (m4a/mp3 from a phone also work;
  just fix the file names in the CSV).
- Speak naturally, not slowly. Record a few in a noisy room too.
- Optional: ask friends or family with other accents to record a copy in another folder
  and run with `--clips their_folder`.

`mistakes` column = the wrong phrase that must survive in the transcript, `|` separates
several. Leave empty for correct sentences. Add your own lines freely.

## 3. Run

```bash
export GROQ_API_KEY=gsk_...   # optional, free at console.groq.com, no card needed
python stt_bench.py
```

The first run downloads the models (~2.5 GB in total, mostly turbo).

Useful variants:

```bash
python stt_bench.py --models base.en small.en          # fewer models
python stt_bench.py --no-groq                          # local only
python stt_bench.py --prompt "Transcribe exactly as spoken, keep grammar mistakes."
python stt_bench.py --beam 1                           # greedy, faster
```

## 4. Read the table

| column | meaning |
|---|---|
| WER % | words wrong vs. what you said: **lower is better** |
| mistakes kept | your deliberate mistakes left untouched: **higher is better** |
| insertions | invented words (hallucinations) |
| RTF | seconds of work per second of audio (0.1 = 10× faster than real time) |
| load s | model load time |

`results.csv` has every transcript, so you can see exactly what each model heard.

**Decision rule of thumb:** if base.en or small.en is within a few WER points of Groq
turbo and keeps most mistakes, local is enough for the app.
