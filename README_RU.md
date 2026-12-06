# Remote Harness MCP (Rust)

[English version (README.md)](README.md) · [Замеры производительности](docs/BENCHMARKS.md) · [Релизы](https://github.com/LevRa7/remote-harness-mcp-rs/releases) · [Политика безопасности](SECURITY.md)

> [!IMPORTANT]
> **Примечание по безопасности — рекомендация `GHSA-6j9r-p7q3-pvv7` / `MAL-2026-20962` (2 дек. 2026) НЕ относится к этому проекту.**
> Рекомендация касается **только** устаревшей Python-обёртки для npm — пакета **`remote-harness-mcp`**
> (v0.4.5 / v0.5.1), в котором был захардкожен URL удалённого установщика.
> `remote-harness-mcp-rs` — это **независимая реализация на Rust**, которая **не** публикуется под этим
> npm-пакетом и **не содержит** захардкоженных удалённых установщиков, релеев или VPS-хостов.
> Подробности и порядок сообщения об уязвимостях — в [SECURITY.md](SECURITY.md).

Быстрый автономный **Model Context Protocol (MCP)** сервер на Rust для **Windows**, **Linux (`.deb` / WSL)**, **macOS** и **Android (APK)**. Позволяет напрямую подключать ИИ-агентов к вашему ПК, серверу или смартфону через встроенный **Tailscale Funnel** или **Cloudflare Quick Tunnel** с политиками безопасности, журналом вызовов, публичным шарингом файлов и нативной автоматизацией.

![Интерфейс Remote Harness MCP для Windows](docs/screenshots/desktop-ru.png)

## Преимущества Rust-версии

По итогам замеров против оригинальной Python-версии (подробные таблицы — в [docs/BENCHMARKS.md](docs/BENCHMARKS.md)):

- **В 3.4×–7.8× меньше RAM в простое** на Windows (`10.6 МБ` Working Set / `2.8 МБ` Private Bytes против `36.1 МБ` / `21.8 МБ`).
- **В 4.7× меньше нагрузки на CPU** на Windows и **в 3.6× меньше CPU** в Linux/WSL.
- **В 11.5× быстрее холодный старт** в Linux/WSL (`12.1 мс` против `138.8 мс`).
- **В 3.8×–3.9× выше пропускная способность** под параллельными MCP-запросами (`2 342 RPS` на Windows, `1 974 RPS` в WSL против `511–618 RPS` на Python).
- **В 11.6× быстрее `glob_find`**, **в 3.0× быстрее многопоточный `grep_search`** и **в 6.6× быстрее `screen_capture`** на Windows.

## Возможности

- **Удалённый доступ без проброса портов:** встроенный `tsnet` **Tailscale Funnel** (с пошаговой авторизацией, открытием настроек HTTPS/Funnel в браузере и авто-выпуском Let's Encrypt TLS) и **Cloudflare Quick Tunnel** (`*.trycloudflare.com`).
- **32+ нативных MCP-инструмента:**
  - **Файлы и поиск:** `read_file`, `write_file`, `edit_file`, `batch_read`, `batch_edit`, `list_dir`, `glob_find`, многопоточный `grep_search`, индекс SQLite FTS5 (`fs_index`), `win_places`.
  - **Терминал и фоновые задачи:** `bash_exec`, `run_job`, `job_list`, `job_output`, `job_kill`, `git_status`, `git_diff`.
  - **Экран и автоматизация:** `screen_capture` (DXGI / X11 / Android `AccessibilityService`), `desktop_input` (Windows UIA / X11), `read_media`.
  - **Обмен файлами:** публичные ссылки без токена через `share_file` / `serve_dir` (`/share/<slug>/`) и перенос через Google Drive (`share_gdrive`, OAuth 2.0 Device Flow).
  - **Управление узлом и Android:** `system_info`, `device_info`, `system_vitals`, `mesh_status`, `mesh_update`, `node_control`, `schedule`, а на Android — `device_capture`, `device_control`, `device_messages`.
- **Безопасность и контроль:** аутентификация по Bearer-токену, переключение `read_only` / `full`, `pause` / `resume`, изоляция workspace (`off` / `strict` / `with_network`), защита `.git` и подробный аудит-лог каждого MCP-вызова.

### Консольное TUI-меню (`rhm`)

![Консольное TUI-меню Remote Harness MCP](docs/screenshots/cli-tui.png)

## Установка

### Linux (Debian / Ubuntu / WSL)

Скачайте `.deb`-пакет (`amd64` или `arm64`) со страницы [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases):

```bash
sudo dpkg -i ./rhm-node_0.1.0_amd64.deb
```

Пакет устанавливает `/usr/bin/rhm-node`, короткую команду `/usr/bin/rhm` и пользовательский юнит systemd (`/usr/lib/systemd/user/rhm-node.service`).

### Windows

Скачайте установщик Windows или архив `rhm-node-windows-x86_64.zip` из [Releases](https://github.com/LevRa7/remote-harness-mcp-rs/releases). Приложение `rhm-desktop.exe` работает в системном трее с интерфейсом WebView2, QR-кодами и логом MCP-вызовов в реальном времени.

### Android

Скачайте APK из раздела [Actions (Android APK)](https://github.com/LevRa7/remote-harness-mcp-rs/actions/workflows/android-apk.yml) или Releases. Для работы `screen_capture` включите службу **Remote Harness Screen Capture** в настройках специальных возможностей (Accessibility) Android.

## Быстрый старт

### Интерактивный запуск (Linux / macOS / Windows CLI)

Просто выполните в терминале:

```bash
rhm
```

1. Если локальный узел ещё не запущен, `rhm` автоматически запустит встроенный сервер с **Tailscale Funnel**.
2. Если авторизация в Tailscale ранее не пройдена — ссылка для входа выведется в консоль и автоматически откроется в браузере.
3. Если в аккаунте Tailscale нужно включить **HTTPS Certificates** или **Funnel** — `rhm` откроет нужную страницу настроек в браузере, выведет подсказку, что именно включить, и дождётся подтверждения.
4. После готовности туннеля автоматически откроется **главное TUI-меню** с адресом подключения, статусом и горячими клавишами.

### Фоновый режим / сервер

```bash
# Запуск с Tailscale Funnel
rhm-node --funnel --workspace /path/to/project

# Запуск с Cloudflare Quick Tunnel
rhm-node --cloudflare --workspace /path/to/project

# Или как пользовательский сервис systemd (после установки .deb)
systemctl --user enable --now rhm-node
```

## Сборка из исходников

Потребуются Rust (stable) и Go (для встроенного `tsnet` Tailscale Funnel):

```bash
cargo build --release -p rhm-node
# Упаковка .deb на Debian/Ubuntu:
./scripts/build-deb.sh --binary target/release/rhm-node --out-dir dist
```

## Структура проекта

- `crates/rhm-core` — протокол MCP JSON-RPC 2.0, политики безопасности и реализации всех инструментов.
- `crates/rhm-node` — автономный `axum`/`tokio` HTTP/SSE сервер, CLI и интерактивный TUI (`rhm`).
- `crates/rhm-desktop` — нативное Windows-приложение с треем и интерфейсом WebView2.
- `crates/rhm-android` + `android/` — UniFFI-мост и Android-приложение на Jetpack Compose.
- `go/` — встроенный модуль Tailscale `tsnet` Funnel (`tsfunnel.dll` / `libtsfunnel.so`).

## Лицензия

MIT — подробнее в [LICENSE](LICENSE).