# OnePC Plus v2 · этап 5 · протокол нейросетей и инструменты агента

15 декабря 2026 года. Ветка `v2/stage5-antigravity` (от `release/1.0`) в `G:\Desktop\OnePC-Plus-agent`.
Новых внешних зависимостей не добавлено (`Cargo.toml` и `Cargo.lock` не изменялись, сборка `--offline --locked --target-dir F:\onepc-build\stage5`).
Запрещённые к правке модули (`video/`, `capture*`, `wgc.rs`, `codec.rs`, `view.rs`, `desktop.rs`, `update*`, `release.rs`, `restart.rs`, `integration*`, `cas*.rs`, `metrics.rs`, `profile.rs`) не затрагивались.

---

## 1. Что сделано

### 1.1. Профили нейросетей (`src/agent/profiles.rs`, `src/agent/http.rs`, `src/agent/ui.rs`)
- **HTTP/HTTPS-клиент без новых крейтов (`src/agent/http.rs`)**: прямой Win64 FFI к системной библиотеке Windows `winhttp.dll` (`WinHttpOpen` / `WinHttpConnect` / `WinHttpOpenRequest` / `WinHttpSendRequest` / `WinHttpReadData`), с поддержкой TLS (Schannel), потокового чтения (SSE/chunked), обхода системного прокси для `localhost`/частных LAN-адресов и мгновенной отмены активного запроса через `CancelToken` (`WinHttpCloseHandle`).
- **Шаблоны провайдеров (добавление в 1–2 клика)**:
  - OpenAI-совместимые: **LM Studio** (`http://127.0.0.1:1234/v1`), **Ollama** (`http://127.0.0.1:11434/v1`), **llama.cpp server** (`http://127.0.0.1:8080/v1`), **vLLM** (`http://127.0.0.1:8000/v1`), **Хаб BlackFox** (`http://127.0.0.1:50060/v1`), произвольный OpenAI-совместимый адрес;
  - Облачные: **Anthropic**, **OpenAI**, **Mistral AI**, **Google Gemini**, **OpenRouter**.
- **Хранение ключей под DPAPI**: профили сохраняются в `<профиль>\agent-profiles.dpapi` с шифрованием `CryptProtectData` (`CRYPTPROTECT_UI_FORBIDDEN`, энтропия `OnePC-Plus/AgentProfiles/v1`), приватным NTFS ACL (`store::private_acl`), проверкой отсутствия reparse point и атомарной записью (`NamedTempFile::persist`).
- **Изоляция секретов**: API-ключи никогда не возвращаются в публичный `ProfileInfo`, не отображаются в интерфейсе после сохранения, маскируются в `Debug` (`[REDACTED]`) и вырезаются функцией `redact_secrets` из любых ошибок и записей `audit.log` (для Gemini ключ передаётся в заголовке `x-goog-api-key`, а не в URL).
- **Автопроверка подключения (`profiles::check`, `profiles::check_connection`)**: запрашивает `/models` с нужными заголовками провайдера, возвращает статус `Connected` / `Error`, список моделей и автоподставляет первую найденную модель, если поле модели было пустым.
- **Минимальная вкладка «Нейросети» (`src/agent/ui.rs`, `src/main.rs`)**: выбор шаблона в 1 клик, поле ключа/адреса, кнопка «2. Добавить и проверить», список сохранённых профилей с индикатором проверки, переключателем «Разрешить веб-запросы», кнопками «Проверить» и «Удалить». Отдельное окно агента (этап 6) намеренно не делалось.

### 1.2. Адаптеры моделей и цикл агента (`src/agent/llm.rs`, `src/agent/run.rs`, `src/agent/mod.rs`)
- **Потоковые протоколы tool calling**:
  - OpenAI Chat Completions (`/chat/completions`, SSE `delta.content`, `delta.reasoning_content` / `delta.reasoning`, `delta.tool_calls` + fallback на обычный JSON);
  - Anthropic Messages API (`/messages`, заголовки `x-api-key` и `anthropic-version: 2023-06-01`, SSE `text_delta`, `thinking_delta`, `content_block_start` + `input_json_delta`);
  - Google Gemini API (`/models/{model}:streamGenerateContent?alt=sse`, заголовок `x-goog-api-key`, SSE `text`, `thought`, `functionCall`).
  - Поддержка вложений `Attachment` (изображения как base64 для vision-моделей, текстовые/кодовые файлы встроенным блоком).
- **Описание среды OnePC в системном промпте (`tools::describe_environment`)**: автоматически собирает данные этого ПК и всех сопряжённых устройств из `Node::known()` и снимков `Monitor` (имя, код, адрес, права доступа, ОС, CPU, RAM, диски, GPU).
- **Публичный контракт для окна агента (этап 6) в `src/agent/mod.rs`**:
  - `pub struct Session` с методами `new(node, profile_id, mode)`, неблокирующим `send(text, attachments)`, однополучательным `events() -> mpsc::Receiver<AgentEvent>`, `approve(request_id, allow)`, `stop()`, `set_mode(mode)` (а также вспомогательными `mode()`, `is_running()`, `set_allow_web(bool)`, `rollback_file(device, backup)`).
  - `pub enum AccessMode { AskAll, AskDangerous, Full }` (по умолчанию `AskDangerous`).
  - `pub struct Attachment { pub name: String, pub mime: String, pub bytes: Vec<u8> }`.
  - `pub enum AgentEvent { Text, Thinking, ToolCall, ToolResult, FileChanged, NeedApproval, Done, Stopped, Error }`.
  - Сброс флага занятости и снятие плашек гарантированно выполняются **до** отправки финального события (`Done` / `Stopped` / `Error`), исключая гонку при немедленном повторном `Session::send()`.

### 1.3. Инструменты с параметром `device`, RPC OnePC и откат (`src/agent/tools.rs`, `src/actions.rs`, `src/node.rs`, `src/wire.rs`)
- **Реализованные инструменты**:
  - `run_command` — PowerShell или cmd с возвратом `exit_code`, `stdout`, `stderr`, `timed_out`, `stopped`; процесс помещается в Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), что мгновенно завершает всё дерево дочерних процессов при нажатии «Стоп»;
  - `read_file` — чтение текстовых файлов с `offset_lines`/`limit_lines` (через `actions::checked` локально или `Request::Read` удалённо);
  - `write_file` и `edit_file` — запись и точечная правка файлов с унифицированным диффом и обязательным созданием резервной копии до изменения в `<профиль>\agent-backups\`;
  - `rollback_file` (и `Session::rollback_file`) — восстановление исходного файла из резервной копии (или удаление, если файл был создан заново);
  - `list_dir` — список дисков и содержимого каталогов (`Request::List`);
  - `search_files` — рекурсивный поиск по именам и тексту файлов (с пропуском reparse points и двоичных файлов);
  - `list_processes`, `start_process`, `stop_process` — управление процессами через `Request::Processes`, `Request::Run` (обычный запуск без обхода UAC) и `Request::Stop`;
  - `copy_between_devices` — копирование файлов и папок между устройствами через `tree::transfer` (с использованием хранилища по содержимому CAS);
  - `web_fetch` — HTTP/HTTPS-запрос (отключён по умолчанию, разрешается флагом профиля/сессии);
  - `get_metrics` — замеры CPU/RAM/дисков/GPU/сети из `Node::stats` и `Request::Monitor`.
- **Новые RPC-варианты (строго в конец `enum Request` и `enum Reply`)**:
  - `Request`: `AgentShell`, `AgentWriteFile`, `AgentEditFile`, `AgentSearch`, `AgentRollback`, `AgentActivity`;
  - `Reply`: `AgentShellResult`, `AgentFileEdited`, `AgentSearchHits`.
  - На принимающем узле (`Node::serve`) все `Request::Agent*` выполняются строго после общей проверки `check()?`: устройство сопряжено, выдан `Access::Full | Access::Control`, соблюдается проверка администратора (`admin()` или `loopback` в тестах), не отозвано доверие (`epoch`), и выполняется повторная проверка жёстких запретов безопасности.
  - Для удалённой отмены посреди команды добавлены `Node::call_cancellable` и `Channel::peer_disconnected`: нажатие «Стоп» закрывает сокет со стороны инициатора, принимающий узел обнаруживает разрыв за ≤ 25 мс и завершает Job Object удалённой команды.

### 1.4. Подтверждение на принимающем ПК
- Режимы доступа агента (`AskAll` / `AskDangerous` / `Full`) управляют подтверждениями **на устройстве инициатора** (там, где запущен агент) и **не заменяют согласия владельца принимающего ПК**.
- Входящие RPC `AgentShell`, `AgentWriteFile`, `AgentEditFile` и `AgentRollback` в `Node::serve` проходят через модальное подтверждение владельца `self.ask(...)` (как `Request::Console` и `Request::Write`), с последующей повторной проверкой `check()?` после ответа и человекочитаемым текстом запроса в `Node::ask` (без вывода сырых байтов файлов). Команда показывается целиком; число символов и строк стоит в первой строке запроса, рабочая папка — отдельной строкой. Кнопки разрешения становятся доступны через 0,7 с после появления запроса, чтобы не разрешить запрос, который только что занял место другого. Запрос длиннее 20 000 символов отклоняется без вопроса. Таймаут ожидания ответа на стороне инициатора увеличен до `timeout_sec + 85 с` (75 с окно подтверждения + выполнение). При отказе владельца принимающего ПК возвращается «Отклонено владельцем», команда и правки не выполняются.
- **Режим единого компьютера** подтверждений не отменяет: без запроса в нём доступны только обмен текстом, новые файлы в Inbox, создание папок и списки окон и мониторов — то же, что обещает текст первого включения.
- **«Доверенная пара»** — единственная настройка, которая снимает вопрос. Её включает владелец принимающего ПК для выбранного устройства. Плашка «Работает агент», кнопка «Стоп» (`Ctrl+Alt+F8`), журнал `audit.log`, резервные копии и жёсткие запреты безопасности при этом сохраняются. Снятая галочка сразу прерывает и начатую без вопроса команду, и передачу файлов. После «Стоп» пара снова спрашивает, пока владелец не нажмёт «Снова доверять» в «Устройствах» или не включит галочку заново. Остановка переживает перезапуск программы, в том числе ради обновления; сам остановленный ПК отменить её не может.

### 1.5. Режимы доступа, политика безопасности и плашка «Стоп» (`src/agent/policy.rs`, `src/agent/banner.rs`, `src/main.rs`)
- **Режимы доступа**:
  - `AccessMode::AskAll` — спрашивать подтверждение перед каждым вызовом инструмента;
  - `AccessMode::AskDangerous` (по умолчанию) — спрашивать только для опасных операций (удаление, системные папки `Windows`/`Program Files`/`ProgramData`, реестр, службы/планировщик, установка ПО, остановка процессов, перезагрузка и т. п.);
  - `AccessMode::Full` — выполнение без вопросов.
- **Жёсткие запреты (действуют даже в `AccessMode::Full` и на принимающем узле)**: агент не может отключать антивирус/Защитник Windows (`Set-MpPreference`, `WinDefend`, `MsMpEng` и др.), брандмауэр (`netsh advfirewall ... off`, `Set-NetFirewallProfile ... False`), UAC (`EnableLUA`, `ConsentPromptBehaviorAdmin`), применять техники обхода UAC (`fodhelper`, `eventvwr`, `sdclt`, `computerdefaults` и т. п.) или завершать защитные/критические процессы.
- **Видимость и остановка на каждом устройстве (`src/agent/banner.rs`, `src/main.rs`)**:
  - Пока агент действует локально или на удалённом устройстве, на нём активны: нативная плашка поверх окон с горячей клавишей **`Ctrl+Alt+F8`** и заметная плашка в шапке окна OnePC с кнопкой **«Стоп»**. Щелчок по нативной плашке агента тоже останавливает его. Операция другого ПК остаётся на плашке до своего конца, даже если тот ПК сообщил, что закончил.
  - Все запуски агента, команды, правки, откаты, отклонения и запреты записываются в `audit.log` на соответствующих узлах без API-ключей.
  - Пока агент активен, отложен автоматический перезапуск OnePC для обновлений.

---

## 2. Как пользоваться (шаги для владельца)

1. Запустите `onepc-plus.exe` и откройте вкладку **«Нейросети»**.
2. В 1–2 клика добавьте профиль:
   - Для локальной нейросети (LM Studio, Ollama, llama.cpp, vLLM, хаб BlackFox): выберите шаблон, при необходимости поправьте адрес и нажмите **«2. Добавить и проверить»** — модель определится автоматически.
   - Для облачного API (Anthropic, OpenAI, Mistral, Google Gemini, OpenRouter): выберите шаблон, вставьте API-ключ и нажмите **«2. Добавить и проверить»**. Ключ сохранится под DPAPI в `profiles-plus\<профиль>\agent-profiles.dpapi` и сразу очистится из поля ввода.
3. При желании включите флажок **«Разрешить веб-запросы»** у конкретного профиля (по умолчанию выключен).
4. Для работы агента на втором компьютере убедитесь, что устройства сопряжены с уровнем **«Полный»** (или **«Полный + управление окнами»**).
5. Когда агент активен на любом устройстве, сверху отображается плашка с кнопкой **«Стоп»** и работает глобальная горячая клавиша **`Ctrl+Alt+F8`** для немедленной остановки.
6. Подключение окна чата поверх `agent::Session` и `agent::profiles` выполняется на этапе 6.

---

## 3. Проверки и результаты

Все команды выполнены строго офлайн со сборкой в `F:\onepc-build\stage5`:

```powershell
cargo fmt --check
cargo clippy --offline --locked --release --target-dir F:\onepc-build\stage5 --all-targets -- -D warnings
cargo build --offline --locked --release --target-dir F:\onepc-build\stage5
cargo test --offline --locked --release --target-dir F:\onepc-build\stage5 -- --test-threads=1
```

### Итоги прогона
- **`cargo fmt --check`**: пройдено (0 расхождений).
- **`cargo clippy --offline --locked --all-targets -- -D warnings`**: пройдено (0 ошибок, 0 предупреждений).
- **`cargo build --offline --locked --release`**: пройдено (40,64 с инкрементально).
- **`cargo test --offline --locked -- --test-threads=1`**: **38 пройдено, 0 ошибок, 15 ignored** за **100,38 с**.
  - Новые сквозные тесты этапа 5 (`src/agent/tests.rs`, все 8 пройдены):
    1. `profiles_dpapi_and_mock_servers` — проверка наличия всех 10+ шаблонов, автоопределение модели на OpenAI-совместимом сервере, проверки Anthropic (`x-api-key` + `anthropic-version`) и Gemini (`x-goog-api-key`), шифрование ключа под DPAPI (нет открытого ключа в файле, `ProfileInfo`, `Debug`), вырезание ключа даже при эхе в HTTP 401.
    2. `agent_two_nodes_tools_and_rollback` — два реальных узла `A` и `B` на `127.0.0.1` (`Access::Full`), поддельная SSE-модель с потоковыми `Thinking`, `Text` и `tool_calls`: передача описания среды OnePC, вызов 9 инструментов на обоих узлах (`write_file`, `edit_file`, `run_command`, `read_file`, `search_files`, `list_dir`, `list_processes`, `get_metrics`, `copy_between_devices` через `tree::transfer`), подтверждение владельцем узла `B` вне единого режима (3 запроса: `edit`, `shell`, `rollback`), проверка диффа и отката правок на обоих узлах (`rollback_file`), проверка `audit.log` без утечки API-ключа.
    3. `anthropic_and_gemini_mock_tool_calling` — потоковый вызов инструментов через адаптеры Anthropic Messages SSE и Google Gemini SSE с проверкой заголовков авторизации и отсутствия ключей в журнале.
    4. `agent_denied_without_full_access` — отказ выполнения `run_command`, `write_file` и `AgentActivity` на узле с `Access::Monitor` («Полный доступ не разрешён») и на неизвестном устройстве; файлы не создаются.
    5. `agent_access_modes_and_security_policy` — режимы `AskAll` (запрос на безопасную операцию, отказ и одобрение), `AskDangerous` (безопасная без запроса, опасная `del` с `NeedApproval { dangerous: true }`), `Full` (без запросов), переключение `set_mode` на лету, жёсткая блокировка команд отключения Defender / брандмауэра / UAC даже в `Full`, запрет и разрешение `web_fetch`.
    6. `agent_stop_mid_command_local_and_remote_and_gui` — немедленная остановка долгой команды `Start-Sleep -Seconds 30` по `Session::stop()` (< 5 с) локально и удалённо на узле `B` (после подтверждения `AgentShell` владельцем `B`), проверка активации плашки агента на `B` и отрисовки вкладки «Нейросети» и плашки в `egui`.
    7. `agent_start_and_stop_process` — запуск тестового процесса (`start_process`) и его завершение по PID (`stop_process`) через цикл агента.
    8. `agent_remote_owner_approval_deny_and_unified_mode` — проверка подтверждения на принимающем ПК: при отказе владельца `B` (даже если на `A` выбран `AccessMode::Full`) команда `run_command`, `write_file` и `edit_file` не выполняются и не меняют файлы; в активном режиме единого компьютера `run_command`, `write_file`, `edit_file` и `rollback_file` на `B` точно так же спрашивают владельца: отказ ничего не меняет, согласие действует на одно действие; после выключения режима запрос и блокировка при отказе сохраняются.
  - Все существующие тесты этапов 1, 2, 3, CAS и этапа 7 прошли без регрессий.

---

## 4. Что не проверено и что нужно от владельца

- **Реальные облачные API (OpenAI, Anthropic, Mistral, Gemini, OpenRouter)** и живые локальные серверы (LM Studio, Ollama, llama.cpp, vLLM, хаб BlackFox): в тестовой среде нет выхода в сеть и чужие порты (`1234`, `11434`, `8080`, `8000`, `50060`) не трогались; все протоколы проверены на локальных поддельных HTTP/SSE-серверах на эфемерных портах `127.0.0.1:0`.
  - **Что проверить владельцу**: открыть вкладку «Нейросети» в собранном `onepc-plus.exe`, добавить свой локальный сервер (например LM Studio/Ollama) и/или облачный ключ и нажать «Проверить».
- **Живая нативная плашка и глобальная клавиша `Ctrl+Alt+F8`**: в `#[cfg(test)]` создание реального Win32-окна и `RegisterHotKey` отключены, чтобы автотесты не вмешивались в рабочий стол владельца; рекомендуется проверить клик по плашке и `Ctrl+Alt+F8` после подключения окна агента на этапе 6.
- **Реальная работа между двумя физическими ПК в LAN** (ПК ↔ ноутбук) — оставлена владельцу.

---

## 5. Собранный файл

- Путь: `F:\onepc-build\stage5\release\onepc-plus.exe`
- Размер: `9 353 728` байт
- SHA-256: `AC54822778DF1D6FA152B14906D398C128099B1B2E5CAA403598B039AF1F1AE1`
