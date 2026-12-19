# Eng Cards

A desktop app (Tauri 2: Rust core, TypeScript UI) for learning English: spaced-repetition cards,
speech synthesis on your own machine, and a voice conversation with a tutor.

| Tab | What it does |
|---|---|
| Review (Повторение) | A card queue scheduled by FSRS (`rs-fsrs`); rate a card again / hard / good / easy; a button reads the phrase and the example aloud |
| Talk (Разговор) | A live voice dialogue over Gemini Live: microphone, speakers, you can interrupt the tutor. The cards due today are practised in the conversation; "Interview" mode runs a job interview |
| Add (Добавить) | Import lines `front;back;context`; after a conversation Gemini suggests new cards from the transcript, skipping ones you already have |
| Cards (Карточки) | List and delete |
| Settings (Настройки) | Voice and speech speed, level (A2–C1), a few words about yourself, how mistakes are corrected (right away / only serious ones / at the end) |

The UI text is in Russian.

Storage: SQLite (`cards.db` in the app data folder). The review log is append-only and the FSRS state is
replayed from it. Speech: Kokoro through ONNX, fully local; generated WAV files are cached on disk.
On the first start an empty database is filled from `anki_words.txt` (an Anki export, fields separated by `;`).

## Резервная копия и восстановление базы

Перед миграцией схемы (когда в `cards.db` есть данные и версия схемы ниже последней) приложение рядом с базой
делает копию `cards.db.bak-v<версия>-<время>` через `VACUUM INTO` и хранит три последние. Все шаги миграции
выполняются в одной транзакции и проверяются (`integrity_check`, `foreign_key_check`, число карточек и записей
журнала не уменьшилось); при ошибке база остаётся как была, а приложение не запускается.

Файлы копий содержат все карточки, поэтому не клади их в общую или синхронизируемую папку.

Ручное восстановление:

1. Закрой приложение.
2. Перенеси испорченный `cards.db` в сторону (не удаляй его), например `mv cards.db cards.db.broken`.
3. Скопируй нужный `cards.db.bak-v*` поверх `cards.db`: `cp cards.db.bak-v1-20261216103000000 cards.db`.
4. Запусти ту версию приложения, которая была до этой миграции.

## Requirements

- macOS. The app is built and checked there; the microphone permission is set in `Info.plist` and `Entitlements.plist`.
- Rust: the version is pinned in `rust-toolchain.toml`, `rustup` installs it by itself.
- Node.js: the version is in `.nvmrc`.
- Ключ Gemini API: переменная окружения `GEMINI_API_KEY` или файл `.env` в папке данных приложения
  (`~/Library/Application Support/local.eng.cards/.env`; запасной вариант для разработки: `.env` в корне репозитория, его нет в git):

  ```
  GEMINI_API_KEY=...
  ```

- Модель Kokoro в `~/Library/Application Support/local.eng.cards/models/kokoro/`: `model.onnx` и папка `voices/` с
  файлами `<voice>.bin` (`af_heart`, `am_michael`, `bf_emma`, `bm_george`, ...). Запасной вариант для разработки:
  `models/kokoro/` в корне репозитория (его нет в git).

Приложение сначала ищет модель и `.env` в папке данных, поэтому сборка из git worktree не требует копий этих файлов.

Записи разговоров лежат в `~/Library/Application Support/local.eng.cards/recordings/<сессия>/<id>.wav`
(по одному WAV на реплику, ученик и тьютор). Галочка «Записывать звук» действует только на следующие разговоры;
уже сохранённые файлы приложение никогда не удаляет само.

## Run and build

```bash
cd app
npm ci
npm run tauri -- dev                        # development: Vite + Rust
npm run tauri -- build --bundles app        # Eng Cards.app in app/src-tauri/target/release/bundle/macos/
```

Headphones are not required: conversations use the macOS voice-processing audio unit, which cancels the tutor's voice in the microphone signal. While a conversation runs, macOS may turn other apps' sound down.

## Checks

The same ones CI runs (`.github/workflows/checks.yml`):

```bash
cd app && npm run build                                    # tsc --noEmit && vite build
cd app/src-tauri && cargo fmt --check
cd app/src-tauri && cargo clippy --all-targets -- -D warnings
cd app/src-tauri && cargo test
cd app && npm audit --audit-level=high && (cd src-tauri && cargo audit)
```

`cd app && npm run fix` applies the automatic fixes (`cargo clippy --fix`, `cargo fmt`). After cloning, enable the
hooks once: `git config core.hooksPath .githooks` (`pre-commit` checks `cargo fmt` and runs `gitleaks` on staged changes, `brew install gitleaks`; `pre-push` blocks pushes to `main`).

## Contributing

`main` changes only through a pull request: a branch in its own worktree, a green `CI gate`, then the merge.
Details and the code layout are in `CLAUDE.md`.
