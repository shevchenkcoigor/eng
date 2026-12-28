# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Eng Cards: a personal macOS desktop app for learning English, written in Rust and TypeScript on Tauri 2. Spaced-repetition cards (FSRS), local speech synthesis (Kokoro), and a live voice conversation with a tutor over the Gemini Live API. The UI text is in Russian. `README.md` (in Russian) is the user-facing reference. Everything lives in `app/`: `src-tauri/` is the Rust core, `src/` is the vanilla TypeScript UI (no framework), built by Vite.

## Commands

```bash
cd app && npm ci                       # once per checkout or worktree
cd app && npm run tauri -- dev         # run the app in dev mode (Vite + Rust)
cd app && npm run build                # tsc --noEmit && vite build; also what Tauri embeds (app/dist)
cd app/src-tauri && cargo test         # Rust tests
cd app/src-tauri && cargo test db::    # tests matching a path filter
cd app/src-tauri && cargo fmt --check && cargo clippy --all-targets -- -D warnings   # format and lint (CI)
cd app && npm run fix                  # automatic fixes: cargo clippy --fix and cargo fmt
```

Tauri embeds `app/dist/` at compile time: in a fresh worktree run `npm ci && npm run build` in `app` before `cargo clippy` or `cargo test`.

`.githooks/pre-commit` only checks `cargo fmt` for staged Rust files and runs `gitleaks` on the staged changes (skipped if not installed; `brew install gitleaks`), and changes nothing; `.githooks/pre-push` blocks pushes to `main`. Enable once per clone: `git config core.hooksPath .githooks`. CI (`.github/workflows/`) runs the full set on every pull request, so run the checks locally only for faster feedback.

## Architecture

- `src-tauri/src/main.rs`: the Tauri commands (`queue`, `rate`, `import`, `items`, `delete`, `speak`, `suggest`, `start_talk`, `stop_talk`) and app setup. Commands stay thin: lock state, call a module, map the error to a `String`. A new command is also added to `generate_handler!`.
- `db.rs`: SQLite. Cards plus an append-only review log; FSRS state (`rs-fsrs`) is replayed from the log. `import` takes `front;back;context` lines, an existing front keeps its history.
- `tts.rs`: local Kokoro (`loqui-kokoro`), model loaded on first use, WAV results cached on disk by hash of voice, speed and text. Expects `models/kokoro/model.onnx` and `models/kokoro/voices/` in the app data directory, then in the project root.
- `gemini.rs`: the Live session over WebSocket (system instruction built from the learner `Profile` and the due cards) and `suggest`, which makes new cards from a transcript. The key is `GEMINI_API_KEY` from the environment, then `.env` in the app data directory, then `.env` in the project root.
- `talk.rs`, `audio.rs`: one conversation: microphone and speaker on one macOS `VoiceProcessingIO` audio unit (`coreaudio-rs`), resampling, events to the UI over a Tauri `Channel`.
- `src/main.ts`: the whole UI. It renders state and calls commands with `invoke`; settings live in `localStorage`.

YouTube proof of concept (#28, #94): the main window is built in code in `main.rs` (`"create": false` in `tauri.conf.json`) with `initialization_script_for_all_frames`, so `src-tauri/src/yt_captions.js` also runs inside the `youtube.com` player iframe, reads the caption the player shows and posts it to our page with `postMessage` (no Tauri IPC for the frame). `src/youtube.ts` shows the player and a caption log (`captionLog.ts`) bound to the timeline. The script is plain JavaScript because an injected script has no TypeScript build. The caption selector depends on YouTube's markup. The release bundle (`tauri://localhost`) gets YouTube error 153; only an `http(s)` origin such as `tauri dev` plays the video.

`.env` and `models/` are looked up in the app data directory first (`~/Library/Application Support/local.eng.cards/`, next to `cards.db`), so a build from a worktree needs no copies. The project root (baked in at build time via `CARGO_MANIFEST_DIR`) is only a development fallback for them and the place of the seed `anki_words.txt`. `assets.rs` holds the lookup order.

## Subagents

`.claude/agents/`: `rust-dev` (`app/src-tauri`, preloads `rust-guidelines`), `ts-dev` (`app/src`, preloads `google-ts-style`), `build-dev` (CI, bundling, dependencies) and `reviewer` (read-only, both skills). The skills are the user's own, in `~/.claude/skills`, not part of this repository. The agents do not commit or push; the main session does the delivery steps below.

**New code is written by the subagents, not by the main session.** This is a standing request to spawn them, for features, fixes and refactoring alike: Rust in `app/src-tauri` → `rust-dev`; TypeScript in `app/src` → `ts-dev`; CI, dependencies and builds → `build-dev`. Give each agent the worktree path, the issue and what the other side expects; for a change across both sides agree on the command's shape (name, arguments, returned types) in both prompts, or run `rust-dev` first. Before committing a code change run `reviewer` on the worktree and send its findings back to the owning agent. The main session plans, checks the reports and delivers. Documentation-only changes need no agent.

## Conventions and gotchas

- The stack is Rust, TypeScript and Tauri only. Do not add scripts in other languages, and do not describe the project as anything else.
- Never delete or overwrite the real `cards.db` (the review history is in it); experiment with a copy.
- `.env` and `models/` are local data and stay out of git. Never print or commit the API key.
- Echo cancellation comes from `VoiceProcessingIO` in `audio.rs`: a conversation does not need headphones. The `#[ignore]` test there plays sound and uses the microphone; run it only when the user agrees.
- Rust: edition 2024, the toolchain is pinned in `rust-toolchain.toml` (`rustfmt`, `clippy`); raise the pin on purpose, in its own pull request. The `rust-guidelines` and `google-ts-style` skills apply when writing Rust and TypeScript.
- A new feature requires a GitHub issue; if none exists, `gh issue create` before starting. Reference it in commits (`refs #N`) and in the pull request (`Closes #N`).
- Every feature and **every fix** is developed in its own git worktree next to the repository, never in the main checkout: `git fetch origin && git worktree add ../worktrees/<name> -b <type>/<name> origin/main`.
- **`main` is changed only through a pull request.** Never commit, merge or push to `main` directly; `.claude/settings.json` deny rules and `.githooks/pre-push` stop mistakes earlier. When the work is done:
  1. Run `cd app && npm run fix`, read what it changed, check, then commit in the worktree branch.
  2. `git push -u origin HEAD`.
  3. `gh pr create` into `main`; the body has `Closes #N`.
  4. Enable auto-merge (`gh pr merge --auto`); `main` takes pull requests through a merge queue (squash only, linear history, signed commits), so this only queues the PR: wait for `MERGED`. The required check is `CI gate` (it needs `Checks`, which includes the macOS build). Never merge a red pull request, bypass a check or change the protection to get around one. A failed check is fixed in the same worktree and pushed again.
  5. After the pull request shows `MERGED`: update local `main`, remove the worktree and the local branch (`git branch -D`: after a squash `-d` sees the branch as unmerged).
- CI: `build.yml` runs `checks.yml` (Lint, Frontend, Rust on macOS, Dependency audit, Secrets: gitleaks over the full history; the Rust job also builds the app when called with `bundle: true`), then `CI gate`, the one check that must pass. A new job is added to the `needs` of `CI gate`. `checks.yml` is a reusable workflow, so a release workflow can call it later.
- Dependabot (`.github/dependabot.yml`) opens weekly grouped updates for npm, cargo and GitHub Actions.
- After committing a code change, rebuild and reopen the app from the worktree: `cd app && npm run tauri -- build --bundles app`, then `open -n "app/src-tauri/target/release/bundle/macos/Eng Cards.app"`.
