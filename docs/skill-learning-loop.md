# Skill Learning Loop & Curator — Архитектурный дизайн для RHM

## Контекст и отличие от Hermes Agent

В `NousResearch/hermes-agent` автосоздание и модификация скиллов строятся вокруг агентного цикла (`AIAgent`), который целиком видит переписку пользователя. **RHM (`remote-harness-mcp-rs`)** — это MCP-сервер, работающий на границе инструментов (`crates/rhm-node/src/server/mcp.rs`). Он не видит чат целиком, но перехватывает каждый `tools/call`: имя инструмента, аргументы, ошибки, ретраи, `cwd` и тайминги.

Поэтому для RHM проектируется гибридная архитектура с двумя режимами ревьюера:
1. **`caller_nudge`** — без дополнительных API-ключей и LLM-вызовов: RHM подсказывает самой вызывающей модели (Gemini / Claude / Codex), когда пора сохранить или пропатчить скилл.
2. **`background_orchestrator`** — асинхронный фоновый ревьюер через уже существующий `rhm-core/src/orchestrator` (`runner_http.rs` / `runner_cli.rs`), не блокирующий ответы и не ломающий prompt caching.

---

## 1. Раскладка по крейтам и компонентам

Горячая трасса, хранение состояния, security gate и фоновый куратор реализуются на **Rust** (`rhm-core` + `rhm-node`). **Python** используется опционально только для оффлайн-дедупликации и регрессионной оценки патчей.

| Слой | Расположение в RHM | Ответственность |
| :--- | :--- | :--- |
| **Trace Collector** | `rhm-core/src/skill_learning/tracker.rs` + хук в `rhm-node/src/server/mcp.rs` | Перехватывает `tools/call`, вырезает секреты до записи, пишет компактные эпизоды в SQLite, считает итерации и паттерны ошибок/восстановления. |
| **Trigger & Nudge Engine** | `rhm-core/src/skill_learning/nudge.rs` | Определяет момент срабатывания по порогу итераций, «интересности» эпизода (ошибка -> успех) или idle-таймауту. |
| **Reviewer (2 режима)** | 1) Вызывающая модель (`caller_nudge`)<br>2) `rhm-core/src/orchestrator/` (`background_orchestrator`) | Анализирует траекторию и вызывает `manage_skills(action="propose" \| "patch")` с ограниченным набором тулов. |
| **Skill Store & Security Gate** | `rhm-core/src/tools_hub.rs` + `rhm-core/src/skill_learning/staging.rs` | Атомарный `patch`, лимит размера, валидация YAML frontmatter, сканер секретов и prompt-injection, staging-очередь (`pending` -> `approve`/`reject`). |
| **The Curator** | `rhm-core/src/skill_learning/curator.rs` (`tokio::spawn` в `rhm-node`) | Фоновая уборка по расписанию: учёт вызовов `read_skill`, пометка `stale`, архивация в `.archive/`, защита `pinned` и ручных скиллов. |
| **UI / Control** | `rhm-node/src/server/local_control.rs` + `crates/rhm-core/ui/shared_ui.js` | Панель Pending Skill Proposals (unified diff, Approve / Reject), переключатель `write_approval`, кнопки Pin / Adopt / Restore. |
| **Offline Eval (опц.)** | `scripts/skill_curator_eval.py` (Python) | Семантическая дедупликация скиллов (embeddings) и оффлайн-проверка патчей на сохранённых траекториях. |

---

## 2. Сбор траекторий и схема SQLite

Используется `rusqlite` (уже в зависимостях `rhm-core` для `fs_index.rs`). Отдельная БД `skill_learning.db` хранится рядом с конфигом RHM (`%APPDATA%\RemoteHarnessMCP\` / XDG config dir).

### Правила захвата в `mcp.rs`
1. **Фильтрация шума:** игнорируются read-only пинги (`mesh_status`, `system_vitals`, `list_skills`, промежуточный `job_output`).
2. **Санитайзинг ДО записи:** аргументы и короткий превью-ответ (до 512 байт) очищаются regex-редактором секретов (`Bearer`, `sk-...`, `ghp_...`, `Cookie:`, значения `.env`, приватные ключи).
3. **Оценка ценности эпизода (`interestingness_score`):**
   - `error_then_recovery` (`+3`): инструмент завершился ошибкой, а через 1–4 шага похожий вызов прошёл успешно (кандидат в секцию *Pitfalls / Gotchas*).
   - `multi_tool_chain` (`+2`): использовано 3+ разных инструментов или локальный MCP (`mcp_*`).
   - `skill_was_read` (`+2`): в сессии вызывался `read_skill(id)` — сигнал, что существующий скилл стоит **пропатчить**, а не плодить дубликат.

### Схема таблиц
```sql
-- Кольцевой буфер вызовов (ретеншн: 7 дней / 5000 записей)
CREATE TABLE tool_events (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    session_key   TEXT NOT NULL,        -- клиент / токен / окно активности (gap > 20 мин = новая сессия)
    ts_utc        INTEGER NOT NULL,
    tool_name     TEXT NOT NULL,
    cwd           TEXT,
    args_summary  TEXT NOT NULL,        -- обрезано + отредактированы секреты
    ok            INTEGER NOT NULL,
    error_kind    TEXT,                 -- exit_code / timeout / permission / api_error
    duration_ms   INTEGER,
    active_skills TEXT                  -- JSON-массив skill_id, прочитанных через read_skill в сессии
);

-- Телеметрия и происхождение скиллов
CREATE TABLE skill_meta (
    skill_id        TEXT PRIMARY KEY,
    origin          TEXT NOT NULL,      -- 'manual' | 'imported' | 'auto'
    pinned          INTEGER NOT NULL DEFAULT 0,
    use_count       INTEGER NOT NULL DEFAULT 0,
    last_used_at    INTEGER,
    created_at      INTEGER NOT NULL,
    updated_at      INTEGER NOT NULL,
    status          TEXT NOT NULL DEFAULT 'active' -- 'active' | 'stale' | 'archived'
);

-- Staging-очередь (когда включён write_approval или сработал guard)
CREATE TABLE skill_proposals (
    id              TEXT PRIMARY KEY,
    action          TEXT NOT NULL,      -- 'create' | 'patch'
    skill_id        TEXT NOT NULL,
    rationale       TEXT NOT NULL,
    diff_unified    TEXT NOT NULL,
    proposed_md     TEXT NOT NULL,
    source_events   TEXT NOT NULL,      -- JSON диапазон [from_id, to_id]
    created_at      INTEGER NOT NULL,
    state           TEXT NOT NULL DEFAULT 'pending' -- 'pending' | 'approved' | 'rejected'
);
```

---

## 3. Режимы ревьюера (`reviewer_mode`)

### Режим A: `caller_nudge`
- **Триггер:** счётчик нетривиальных `tools/call` в сессии достиг `creation_nudge_interval` (по умолчанию `15`) **или** зафиксировано 2+ `error_then_recovery` при наличии активного скилла.
- **Механизм:** RHM подмешивает в ответ инструмента компактную подсказку (`_rhm_hint` / отдельный text-блок MCP `content`):
  > `[rhm:skill_nudge] 15 tool calls & 2 recovered errors in this session (active skill: <id>). If you discovered a reusable workflow or pitfall, call manage_skills(action="propose"|"patch") after finishing the user's task.`
- **Плюсы:** вызывающая модель владеет всем контекстом диалога (включая правки пользователя), нулевые затраты на отдельные ключи.

### Режим B: `background_orchestrator`
- **Триггер:** сессия ушла в простой (`idle_sec >= idle_review_sec`), накопила `interestingness_score >= 5` (или `tool_calls >= creation_nudge_interval`), и эти события ещё не ревьюились.
- **Механизм:** `rhm-node` запускает фоновую задачу через `orchestrator::runner_http` (модель с `role = "fast"` или локальный endpoint).
- **Вход:** сжатая выжимка `tool_events` сессии + каталог существующих скиллов (`id`, `description`) + содержимое `SKILL.md` активных скиллов.
- **Ограничение тулов:** фоновому ревьюеру доступны **только** `read_skill` и `manage_skills(action="propose")`.

### Режим C: `hybrid` (рекомендуемый по умолчанию)
В активной сессии срабатывает `caller_nudge`; если вызывающая модель проигнорировала подсказку и сессия ушла в простой (`idle_review_sec`), её подбирает `background_orchestrator`.

---

## 4. Расширение `manage_skills` и Security Gate

Новые экшены в `manage_skills` (дополняют текущие `list | install | toggle | delete`):

| Action | Поведение |
| :--- | :--- |
| **`patch`** | Точечная замена `old_string` -> `new_string` в `SKILL.md` (требует уникального совпадения) без полной перезаписи файла. |
| **`propose`** | Создаёт или патчит скилл с учётом `write_approval`: при `true` кладёт unified diff в `skill_proposals` (`pending`), при `false` применяет сразу и помечает `origin = 'auto'`. |
| **`review`** | `subaction: list \| diff \| approve \| reject` для работы со staging-очередью из чата или UI. |
| **`pin` / `adopt`** | `pin=true` защищает скилл от Куратора; `adopt` переводит ручной скилл в `origin = 'auto'` для обслуживания Куратором. |

### Security Gate (синхронные проверки перед записью)
1. **Лимит размера:** `SKILL.md` <= `max_skill_bytes` (по умолчанию `16384` байт).
2. **Валидация YAML frontmatter:** обязательные непустые поля `name` и `description`.
3. **Secret Scanner:** блокировка записи при обнаружении токенов, кук, приватных ключей, значений из `.env`.
4. **Prompt-Injection Guard:** паттерны вроде `ignore previous instructions`, скрытые HTML-инструкции, `curl ... | bash` на неизвестные домены принудительно отправляются в `pending` даже при `write_approval = false`.

---

## 5. The Curator (фоновая уборка в `rhm-node`)

Запускается фоновой задачей `tokio::spawn` в `rhm-node` (проверка раз в 6 часов; фактический прогон не чаще раза в `interval_hours = 168` и только при простое >= `min_idle_hours = 2`).

1. **Учёт использования:** каждый вызов `read_skill(name)` обновляет `use_count` и `last_used_at` в `skill_meta`.
2. **Область действия:** Куратор трогает **только** скиллы с `origin = 'auto'` и `pinned = 0`. Ручные и импортированные из харнесов (`harness_import.rs`) скиллы не затрагиваются.
3. **Старение и архивация:**
   - `14 дней` без использования -> `status = 'stale'` (флаг `stale: true` в `list_skills`).
   - `30 дней` без использования -> перемещение в `<skills_dir>/.archive/<skill_id>/`, `status = 'archived'` (без безвозвратного удаления, с возможностью восстановления).
4. **Опциональный Python-eval (`scripts/skill_curator_eval.py`):** поиск дубликатов по косинусному сходству `description` (с созданием merge-proposal в `skill_proposals`) и регрессионный прогон на сохранённых проваленных траекториях.

---

## 6. Конфигурация (`ToolsHubConfig`)

```toml
[skill_learning]
enabled = true
reviewer_mode = "hybrid"          # "caller_nudge" | "background_orchestrator" | "hybrid" | "off"
write_approval = true             # true = staging diff, false = автоприменение
creation_nudge_interval = 15      # порог нетривиальных tool-calls
idle_review_sec = 300             # простой перед фоновым ревью (background/hybrid)
reviewer_role = "fast"            # роль из orchestrator_config
max_skill_bytes = 16384

[skill_learning.curator]
enabled = true
interval_hours = 168              # 7 дней
min_idle_hours = 2
stale_after_days = 14
archive_after_days = 30
```

---

## 7. План реализации (Итерации 1–3)

### Итерация 1 — MVP (`patch` + `propose` + Security Gate + `caller_nudge`)
- Добавить в `rhm-core/src/tools_hub.rs` и `rhm-core/src/skill_learning/` экшены `patch`, `propose`, `review`, `pin`, `adopt` для `manage_skills`.
- Реализовать Security Gate (лимит размера, валидация YAML frontmatter, secret scanner, prompt-injection guard).
- Добавить SQLite-таблицы `skill_meta` и `skill_proposals`, трекинг `use_count` / `last_used_at` в `read_skill`.
- Встроить лёгкий счётчик tool-calls и `error_then_recovery` в `rhm-node/src/server/mcp.rs` + отдачу `_rhm_hint` в режиме `caller_nudge`.

### Итерация 2 — Фоновый ревьюер (Hermes Loop) и UI
- Добавить таблицу `tool_events` в `skill_learning.db` с санитайзером секретов и кольцевым прунингом (7 дней / 5000 записей).
- Реализовать `background_orchestrator` и режим `hybrid` поверх `orchestrator::runner_http` с ограничением тулов (`read_skill`, `manage_skills(propose)`).
- Добавить эндпоинты в `local_control.rs` и вкладку **Pending Skill Proposals** (unified diff, Approve / Reject, тоггл `write_approval`, Pin / Adopt) в `crates/rhm-core/ui/shared_ui.js`.

### Итерация 3 — The Curator и оффлайн-оценка (Python)
- Запустить фоновую задачу `curator.rs` в `rhm-node` (`stale` после 14 дней, перенос в `.archive/` после 30 дней, восстановление из архива).
- Добавить опциональный скрипт `scripts/skill_curator_eval.py` для поиска дубликатов по embeddings и оффлайн-проверки патчей на сохранённых траекториях.
