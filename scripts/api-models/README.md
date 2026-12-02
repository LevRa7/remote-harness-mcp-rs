# Universal API Models Toolkit (`universal_api.py`)

Универсальный zero-dependency CLI на Python 3.10+ (только stdlib) для вызова всех типов моделей через OpenAI-compatible, OpenCode, TypeSafe и провайдерские API.

## Настройка

- **Базовый URL**: `--base-url` → `API_BASE_URL` → `https://opencode.ai/inference/go/v1`
- **API-ключ**: `--api-key` → `OPENCODE_API_KEY` → `OPENAI_API_KEY` → `~/.local/share/opencode/auth.json` (`opencode-go` / `opencode`)
- **Сессия и заголовки**: для `opencode.ai` автоматически генерируется UUID и передаётся заголовок `x-opencode-session` (можно переопределить через `--session-id`). Все запросы отправляются с `User-Agent: remote-harness-mcp-cli/1.0`. Дополнительные заголовки: `--header Key=Value` (можно указывать несколько раз).
- **Общие флаги** (`--base-url`, `--api-key`, `--session-id`, `--header`, `--timeout`, `--raw`) работают как до, так и после подкоманды.

---

## 1. Список моделей (`models`)

```bash
python scripts/api-models/universal_api.py models
python scripts/api-models/universal_api.py models --filter gemini
```

## 2. Chat / Coding LLM (`chat` -> `/chat/completions`)

```bash
# Обычный запрос
python scripts/api-models/universal_api.py chat \
  --model gpt-5 \
  --system "Отвечай кратко и по делу" \
  --prompt "Напиши однострочник на Python для подсчёта SHA-256 файла"

# Стриминг (SSE) + прикрепление изображения
python scripts/api-models/universal_api.py chat \
  --model claude-sonnet-4-5 \
  --prompt "Опиши архитектуру на схеме" \
  --image ./diagram.png \
  --stream
```

## 3. Decision / System One (`decide` -> `/decisions` или `/systemone`)

Поддерживает модели `jev-1.14`, `jev-1.13`, `gemini-decision-1`, быстрые флаги (`--noul`, `--choice`, `--score`, `--box`), JSON-файлы (`--questions-json @file.json`) и изображения (`--image`, кодируются в base64 внутри `assets`).

```bash
# Быстрые CLI-флаги + изображение (jev-1.14)
python scripts/api-models/universal_api.py decide \
  --model jev-1.14 \
  --image ./frame.jpg \
  --noul "Есть ли человек в кадре?" \
  --choice "Тип плана | общий,средний,крупный" \
  --score "Качество освещения" --min-score 0 --max-score 10 \
  --box "Найди главный объект в кадре"

# Через /systemone и готовый JSON-файл
python scripts/api-models/universal_api.py decide \
  --model gemini-decision-1 \
  --systemone \
  --questions-json @questions.json \
  --image ./scene.png
```

## 4. Эмбеддинги и косинусное сходство (`embed` -> `/embeddings`)

Поддерживает `gemini-embedding-2`, `text-embedding-3-small`, `qwen3-embedding-8b`, `bge-m3`.

```bash
# Сравнение двух текстов (выведет cosine_similarity)
python scripts/api-models/universal_api.py embed \
  --model gemini-embedding-2 \
  --input "Быстрый CLI на Rust для удалённого управления" \
  --compare "Remote MCP harness written in Rust"

# Пакетное сравнение 3+ текстов
python scripts/api-models/universal_api.py embed \
  --model qwen3-embedding-8b \
  -i "Закат на море" -i "Пляж вечером" -i "База данных SQLite" \
  --similarity
```

## 5. Генерация изображений (`image` -> `/images/generations`)

Поддерживает `gpt-image-2.5-sunburst`, `grok-imagine-image-2.0`, `gemini-nano-banana-2.1`. Автоматически сохраняет PNG (из `b64_json`, `url` или бинарного ответа).

```bash
python scripts/api-models/universal_api.py image \
  --model gpt-image-2.5-sunburst \
  --prompt "Минималистичная иконка терминала в стиле неонового стекла, тёмный фон" \
  --size 1024x1024 \
  --output ./out/icon.png
```

## 6. Транскрибация аудио и медиа (`transcribe` -> `/audio/transcriptions`)

Чистый stdlib `multipart/form-data`. Поддерживает `gpt-transcribe`, `grok-voice-transcribe-2.0`.

```bash
python scripts/api-models/universal_api.py transcribe \
  --model gpt-transcribe \
  --file ./voice.mp3 \
  --language ru

# Субтитры SRT через Grok Voice
python scripts/api-models/universal_api.py transcribe \
  --model grok-voice-transcribe-2.0 \
  --file ./clip.m4a \
  --response-format srt
```

## 7. Синтез речи (`tts` -> `/audio/speech`)

```bash
python scripts/api-models/universal_api.py tts \
  --model gpt-4o-mini-tts \
  --voice alloy \
  --format mp3 \
  --input "Привет! Система готова к работе." \
  --output ./out/hello.mp3
```

## 8. Генерация музыки (`music` -> настраиваемый эндпоинт)

Эндпоинт задаётся через `--endpoint` или `MUSIC_API_ENDPOINT` (по умолчанию `/audio/music`).

```bash
python scripts/api-models/universal_api.py music \
  --model lyria \
  --endpoint /audio/music \
  --prompt "Глубокий атмосферный эмбиент с тёплым аналоговым синтезатором, 95 BPM" \
  --duration 30 \
  --format wav \
  --poll \
  --output ./out/ambient.wav
```

## 9. Генерация видео (`video` -> `/videos`)

Поддерживает `grok-imagine-video-1.5`, стартовый кадр (`--image`), асинхронный поллинг (`--poll`) и автоскачивание результата (`--output`).

```bash
# Создание задачи + ожидание завершения и сохранение MP4
python scripts/api-models/universal_api.py video \
  --model grok-imagine-video-1.5 \
  --prompt "Плавный пролёт дрона над пальмовым пляжем на закате, кинематографичный свет" \
  --aspect-ratio 16:9 \
  --duration 5 \
  --poll \
  --output ./out/beach.mp4

# Проверка статуса существующей задачи
python scripts/api-models/universal_api.py video \
  --status-id vid_123456 \
  --poll \
  --output ./out/beach.mp4
```

## Полезные приёмы

- Передача любого текста/JSON из файла: используйте префикс `@` (например, `--prompt @prompt.txt`, `--questions-json @q.json`, `--extra-json @extra.json`).
- Нестандартные параметры провайдера: `--extra-json '{"reasoning_effort": "high"}'`.
- Кастомный провайдер и заголовки:
  ```bash
  python scripts/api-models/universal_api.py \
    --base-url https://api.openai.com/v1 \
    --header X-Custom-Trace=dev-01 \
    models
  ```
