# OnePC Plus v2 · этап 7 · локальный API для BlackFox Link и общее обновление (TUF)

15 декабря 2026 года. Ветка `v2/stage7-antigravity` в `G:\Desktop\OnePC-Plus-antigravity`.
Новых внешних зависимостей не добавлено (`Cargo.toml` и `Cargo.lock` не менялись, сборка `--offline --locked`).
Файлы других направлений (`capture*`, `wgc.rs`, `codec.rs`, `view.rs`, `metrics.rs`) не затрагивались.

---

## 1. Что сделано

### 1.1. Локальный API интеграции (`src/integration.rs`, `src/integration_http.rs`)
- Встроенный HTTP/1.1 + SSE сервер на чистом `std::net::TcpListener`, привязка строго к `127.0.0.1:0` (эфемерный порт от ОС).
- Файл обнаружения под Windows DPAPI (`CryptProtectData` с `CRYPTPROTECT_UI_FORBIDDEN` и `pOptionalEntropy = b"OnePC-Plus/IntegrationAPI/v1"`) + приватный NTFS ACL только для SID текущего пользователя (`store::private_acl`), атомарная запись (`NamedTempFile::persist`) с проверкой отсутствия reparse point:
  - рабочий путь: `%LOCALAPPDATA%\OnePC-Plus\api\v1\<profile>.dpapi` и `active.dpapi`;
  - переопределение для тестов/портативного режима: `ONEPC_API_FILE`;
  - в `#[cfg(test)]` при незаданном `ONEPC_API_FILE` файл пишется в каталог тестового профиля (`<profile>/api-v1.dpapi`), не затрагивая `%LOCALAPPDATA%` владельца;
  - при `Node::shutdown()` файл обнаружения удаляется (`active.dpapi` — только при совпадении `pid`).
- Эфемерный 32-байтный Bearer-токен (`ring::rand::SystemRandom`, base64url без `=`) и `session_id` генерируются заново при каждом запуске узла; токен никогда не попадает в `audit.log` и проверяется в постоянном времени.
- Инварианты безопасности HTTP:
  - наличие заголовка `Origin` → немедленный `403 BROWSER_ORIGIN_FORBIDDEN` (CORS-заголовки никогда не отправляются);
  - строгий `Host: 127.0.0.1:<port>` → иначе `421 MISDIRECTED_REQUEST`;
  - токен в query string (`?token=...`) → `400 BAD_REQUEST` (в журнал пишется без значения токена);
  - обязательный `Authorization: Bearer <token>` на всех маршрутах (включая `info` и `events`) → иначе `401 UNAUTHORIZED`;
  - тело запроса ограничено `64 КиБ` (`413 PAYLOAD_TOO_LARGE`), лимиты `16` HTTP + `8` SSE (`429 RATE_LIMITED`);
  - для всех `POST`-запросов выполняется атрибуция локального клиента (PID через `iphlpapi!GetExtendedTcpTable` + имя EXE через `QueryFullProcessImageNameW` + `X-OnePC-Client`) с записью в `audit.log`;
  - поддержка `Idempotency-Key` (окно 10 минут) и per-device rate-limit (`10 с` на `start-agent`, `30 с` на `deploy`).
- Реализованы все маршруты `/api/v1`:
  - `GET /api/v1/info`
  - `GET /api/v1/devices` (с `ETag: "seq-N"` и `If-None-Match` → `304 Not Modified`, фильтры `include_self`, `only_link_allowed`; возвращаются только свой ПК и доверенные сопряжённые устройства из `trust.dat`, без несопряжённых `Seen`)
  - `GET /api/v1/devices/{device_id}`
  - `GET /api/v1/events` (SSE `text/event-stream`, кольцевой буфер 256 событий, `Last-Event-ID` с досылкой или выдачей свежего `snapshot`, троттлинг `metrics_interval_ms`, `: heartbeat` каждые 15 с)
  - `POST /api/v1/devices/{device_id}/link/start-agent`
  - `POST /api/v1/devices/{device_id}/link/deploy`
  - `GET /api/v1/jobs/{job_id}` и `POST /api/v1/jobs/{job_id}/cancel`
  - `POST /api/v1/devices/{device_id}/link/activity`

### 1.2. Переключатель «Разрешить BlackFox Link» и видимая индикация (`src/store.rs`, `src/easy.rs`, `src/main.rs`)
- В `Settings` (`trust.dat`, под DPAPI + NTFS ACL) добавлены обратно-совместимые (`#[serde(default)]`) поля `allow_link_local: bool`, `link_allowed_peers: Vec<Key>` и `link_install_dir: Option<String>`. По умолчанию переключатель **выключен (`false`)** и на этом ПК, и на каждом сопряжённом устройстве.
- В HTTP API намеренно нет методов для включения/изменения флага: попытки `PATCH`/`PUT` на `/api/v1/devices/{id}` или `/api/v1/devices/{id}/link` возвращают `403 LINK_PERMISSION_UI_ONLY`.
- Менять флаг может только человек в GUI OnePC (вкладка «Устройства» — карточка «Этот ПК» и карточка каждого сопряжённого устройства). Для удалённого устройства действует двустороннее правило `allowed = allowed_local && allowed_remote`.
- При выключении флага: немедленно отправляется SSE `link_permission_changed`, отменяются активные задачи для устройства, очищается плашка нагрузки, а запущенный OnePC локальный агент Link немедленно останавливается.
- В шапке окна OnePC (`src/main.rs`) выводится заметная плашка оранжевого/янтарного цвета, когда:
  - BlackFox Link нагружает устройство (движок, модель, слои из `link/activity` lease), и/или
  - агент BlackFox Link запущен через OnePC (с кнопкой немедленной остановки «Остановить агент Link»).
- Пока активен `link/activity` lease, фоновый автоперезапуск OnePC для обновления откладывается.

### 1.3. Безопасный запуск агента Link через RPC OnePC (`src/actions.rs`, `src/node.rs`, `src/integration.rs`)
- Новые варианты добавлены строго в конец `enum Request` (`LinkState`, `LinkStartAgent`, `LinkDeploy`, `LinkActivity`) и `enum Reply` (`LinkInfo`).
- Ни один из запросов API и RPC **не принимает** пути к файлам, аргументы командной строки, переменные окружения или URL (DTO `StartAgentBody`, `DeployBody`, `ActivityBody` помечены `#[serde(deny_unknown_fields)]`, лишние поля отклоняются с `400 BAD_REQUEST`).
- `LinkStartAgent` запускает на целевом узле только собственный зарегистрированный/установленный бинарник `blackfox-link`, проверяя `Access::Full | Access::Control`, права администратора (на loopback в тестах разрешено как в `src/node.rs`), `allow_link == true`, и ждёт готовности `/ping`.
- Первичная установка через `LinkDeploy` всегда требует подтверждения человеком на целевом ПК через модальное окно `Node::prompts` (таймаут 75 с).

### 1.4. Обновление v2 по мотивам TUF и протокол `\xffUP2` (`src/update_v2.rs`, `src/update.rs`, `src/wire.rs`, `src/discovery.rs`, `src/release.rs`)
- Самостоятельный модуль `src/update_v2.rs` без привязки к `egui`, `snow` и сети (готов для повторного использования в `BlackFoxLink-rs`):
  - `manifest.v2.json` (`blackfox.update.manifest.v2`): продукт (`onepc-plus` | `blackfox-link`), платформа `windows-x64`, канал (`stable` | `beta`), версия `<SemVer>+<build>`, монотонный `release_seq`, `issued_at_unix` / `expires_at_unix`, список `files[]` с SHA-256 (64 hex), каноническая подпись Ed25519 с доменным разделителем `"BlackFox/UpdateManifest/v2\n"`;
  - строгая валидация относительных путей (защита от `..`, `\`, `:`, управляющих символов, зарезервированных имён Windows `CON`/`COM1`/…, NTFS case-collision);
  - защита от отката (`version`, `release_seq`, `high_water_version`, `high_water_seq`, `min_upgradable_version`, несовпадение канала);
  - защита от заморозки (`expires_at_unix`, допуск сдвига часов `300 с` и монотонность `effective_now = max(now, last_verified_unix)` против перевода системного времени назад);
  - `root.v2.json` (`blackfox.update.root.v2`) с шаговой ротацией ключа владельца `root_version = N → N + 1` (требуются подписи и действующего, и нового ключей, отзыв `revoked_key_ids`, привязка ключей к `products`);
  - многофайловая транзакционная замена директории (`stage_and_replace_dir`, `recover_incomplete_tx`) с `.update-stage-*`, `.update-backup-*`, `.update-tx.json` и полным откатом всех файлов при сбое;
  - локальный кэш проверенных пакетов `UpdateCache` в `profiles-plus\<profile>\updates-cache\` (квота 512 МиБ).
- Протокол `\xffUP2` поверх `Noise_IK_25519_ChaChaPoly_SHA256` с прологом `OnePC Plus/update/2`:
  - `UpdateHello` / `UpdateInventory`, цепочка `GetRoots`, `GetManifest`, `GetFiles` с `delta_skip` (неизменившиеся файлы не пересылаются) и потоковой проверкой SHA-256 на диск;
  - контроль доверия `self.trusted(key, epoch)` на каждом 60 КиБ-блоке;
  - раздача второго продукта (`blackfox-link`) между доверенными узлами LAN в кэш `updates-cache` и по запросу `deploy`;
  - прежний протокол `\xffUP1` (`serve_update`, `fetch`, `onepc-plus.exe.sig`) полностью сохранён для старых сборок Этапа 1.
- CLI `src/release.rs`: сохранена совместимость с `--release-sign <exe>` (теперь рядом с `onepc-plus.exe.sig` также создаётся `manifest.v2.json`) и добавлена подпись многофайловых каталогов (`--release-sign --dir <папка> --product blackfox-link --channel stable --seq <N> --version <SemVer+build>`).

---

## 2. Сверка разделов «предложение» спецификаций с кодом и принятые решения

| Раздел спецификации | Статус / решение в коде | Расхождения и пояснения |
|---|---|---|
| `INTEGRATION_API.md` §3: проверка Bearer-токена через `ring::constant_time::verify_slices_are_equal` | Реализовано в постоянном времени через `ring::hmac::verify` с эфемерным 32-байтным ключом сессии | В `ring 0.17.14` функция `verify_slices_are_equal` помечена `#[deprecated]` (ломает `clippy -D warnings`). Проверка через сессионный HMAC-SHA256 из `ring` гарантирует постоянное время без утечки длины и без предупреждений. |
| `INTEGRATION_API.md` §3: атрибуция процесса через `GetExtendedTcpTable` | Реализовано (`src/integration_http.rs`) | Подключено напрямую через `#[link(name = "iphlpapi")]` + `windows_sys::Win32::System::Threading::QueryFullProcessImageNameW`, без добавления новых фич в `Cargo.toml` / `Cargo.lock`. |
| `INTEGRATION_API.md` §4.3, §5.1, §5.2: полный VRAM видеокарты (`dxgi_nvml`) и `speed_profile` | Заглушка с пометкой `// TODO(merge): заполнит профиль узла (Mistral)` | По условию задания `metrics.rs` не трогался. В `devices` заполняются текущие данные `Stats` с `vram_source: "sysinfo_fallback"` и `speed_profile.available: false`; в `GET /api/v1/info` возможности `"gpu.full_vram.v1"` и `"node.speed_profile.v1"` намеренно **не** объявлены до слияния с веткой Mistral (строго по §7.3 `INTEGRATION_API.md`). |
| `INTEGRATION_API.md` §2.2: публикация `.dpapi` в `%LOCALAPPDATA%\OnePC-Plus\api\v1\` | Реализовано для обычного запуска и через `ONEPC_API_FILE` | В `#[cfg(test)]` при отсутствии `ONEPC_API_FILE` используется `<profile>/api-v1.dpapi`, чтобы автотесты не перезаписывали реальный `%LOCALAPPDATA%\OnePC-Plus\api\v1\active.dpapi` владельца. |
| `INTEGRATION_API.md` §4.1: `allow_link` для удалённого узла X | Двустороннее `allowed = allowed_local && allowed_remote` | `allowed_local` хранится в `trust.dat` на A (`link_allowed_peers`), `allowed_remote` — в `trust.dat` на X (`allow_link_local`) и запрашивается по `Request::LinkState`. |
| `INTEGRATION_API.md` §5.4–5.5: отсутствие путей/URL в запросах `start-agent` / `deploy` | Усилено через `#[serde(deny_unknown_fields)]` | Попытка передать любое лишнее поле (`exe_path`, `args`, `url` и т. п.) сразу отклоняется с `400 BAD_REQUEST`. |
| `UPDATE_FORMAT.md` §3.4: встроенный `root.v2.json` | Начальный `root.v2.json` версии 1 автоматически собирается из встроенного `ONEPC_KEY` (`release.pub`) | Обеспечивает 100% совместимость со сборкой Этапа 1 (`build.rs` и `release.ps1` не сломаны). При получении `root.v2.json` версии `N+1` по `\xffUP2` корень сохраняется в `updates-cache/root.v2.json`. |
| `UPDATE_FORMAT.md` §5.2: обновление `onepc-plus` по `\xffUP2` и `\xffUP1` | `\xffUP2` реализован для `blackfox-link` и `onepc-plus`; фоновый перезапуск `onepc-plus` сохранил совместимость с `\xffUP1` | В `Node::scan` кэширование/ретрансляция `blackfox-link` идёт по `\xffUP2`, а замена `onepc-plus.exe` продолжает использовать проверенный конвейер `\xffUP1` + `restart::replace` (с поддержкой `manifest.v2.json` рядом с `.exe.sig`). |
| `UPDATE_FORMAT.md` §3.3 / `release.ps1 -Resign` | Расширен CLI `--release-sign --dir ...` | Скрипт `release.ps1` для `onepc-plus` оставлен совместимым с Этапом 1 (теперь автоматически создаёт и `onepc-plus.exe.sig`, и `manifest.v2.json`); отдельный флаг `-Resign` в `release.ps1` можно добавить после слияния веток. |

---

## 3. Как пользоваться (шаги для владельца)

1. Запустите `onepc-plus.exe` на основном ПК и на втором устройстве (для установки/запуска агента Link на принимающем ПК — от администратора, уровень доступа пары — «Полный» или «Полный + управление окнами»).
2. Вкладка **«Устройства»**:
   - На каждом устройстве, которому вы хотите разрешить работу с BlackFox Link, вручную включите флажок **«Разрешить BlackFox Link использовать этот ПК для нейросетей»** (и на основном ПК — флажок у нужного удалённого устройства). По умолчанию оба флажка выключены.
   - Рядом с информацией «Этот ПК» отображается локальный адрес API (`127.0.0.1:<порт>`). Дескриптор с токеном лежит под DPAPI в `%LOCALAPPDATA%\OnePC-Plus\api\v1\default.dpapi` и `active.dpapi`.
3. Когда BlackFox Link (после этапа интеграции на его стороне) нагружает устройство или OnePC запускает его агент, в верхней панели OnePC появляется янтарная плашка с моделью/слоями и кнопкой **«Остановить агент Link»**.
4. Подпись многофайлового выпуска BlackFox Link для раздачи через OnePC:
   ```powershell
   .\onepc-plus.exe --release-sign --dir <папка_релиза_link> --product blackfox-link --channel stable --seq 1 --version 0.3.0+1
   ```
   Подпись выпуска OnePC Plus по-прежнему работает командой `.\release.ps1 -Build <N>` (теперь создаёт и `onepc-plus.exe.sig`, и `manifest.v2.json`).

---

## 4. Проверки и результаты

### Ограничение места на диске `G:`
Перед сборкой на диске `G:` оставалось `0,46 ГБ` свободного места — этого недостаточно для промежуточных файлов `rustc` (только `debug` занимал `433 МБ`, а `release` с тестами требует больше `0,5 ГБ`). Поэтому полная компиляция, `clippy` и автотесты выполнены в изолированном каталоге `--target-dir` на диске `C:` (`103,5 ГБ` свободно), а готовый бинарник скопирован в `G:\Desktop\OnePC-Plus-antigravity\target-antigravity\release\onepc-plus.exe`. Другие папки `OnePC-Plus*` не изменялись.

### Выполненные команды
```powershell
cargo fmt --check
cargo clippy --offline --locked --release --target-dir <scratch> --all-targets -- -D warnings
cargo build --offline --locked --release --target-dir <scratch>
cargo test --offline --locked --release --target-dir <scratch> -- --test-threads=1
```

### Итоги прогона
- **`cargo fmt --check`**: пройдено (0 расхождений).
- **`cargo clippy --all-targets -- -D warnings`**: пройдено (0 ошибок, 0 предупреждений).
- **`cargo build --offline --locked --release`**: пройдено (51,53 с).
- **`cargo test --offline --locked --release -- --test-threads=1`**: **24 прошли, 0 ошибок, 11 ignored** за **92,10 с**.
  - В том числе все 5 новых сквозных тестов этапа 7 (`src/stage7_tests.rs`, ~2,89 с отдельно):
    1. `api_security_and_discovery` — DPAPI-файл обнаружения (нет открытого токена на диске, проверка энтропии), `401` без/с неверным токеном, `400` на `?token=...` (без утечки в `audit.log`), `421` на чужой `Host`, `403` на `Origin` (без CORS), `413` на тело > 64 КиБ, `GET /api/v1/info`, удаление `.dpapi` при `shutdown` и ротация токена/сессии при перезапуске.
    2. `api_devices_etag_allow_link_and_sse` — скрытие несопряжённых `Seen`, `ETag` + `304 Not Modified`, запрет `PATCH`/`PUT` на `allow_link` (`403 LINK_PERMISSION_UI_ONLY`), сохранение GUI-переключателя в `trust.dat`, SSE `snapshot` / `device_added` / `link_permission_changed` / `device_removed`, переподключение с `Last-Event-ID` (досылка из буфера и fallback на `snapshot`), `POST /link/activity` с передачей плашки нагрузки на второй узел, отрисовка egui с плашкой.
    3. `api_start_agent_on_stub` — отказ `400` при передаче `exe_path`, отказ `403 LINK_NOT_ALLOWED` и `403 INSUFFICIENT_ACCESS` при `Access::Monitor`, успешный запуск заглушки агента на эфемерном порту (`202` → `job_updated` → `succeeded`), `Idempotency-Key`, повторный вызов `200 already_running`, мгновенная остановка процесса при выключении `allow_link`, проверка PID-атрибуции в `audit.log` без утечки токена.
    4. `update_v2_manifest_security_and_rotation` — подпись Ed25519 и отказ при порче полей/чужом ключе/битом SHA-256, защита путей (Zip Slip, Windows reserved names, NTFS case-collision), защита от отката (`version`, `release_seq`, `min_upgradable_version`), защита от заморозки (`manifest_expired`, будущее `issued_at`, откат системных часов ниже `last_verified_unix`), ротация `root.v2.json` `v1 → v2` (отказ при пропуске `v1 → v3` и без подписи `K1`, отзыв `K1`, принятие `K2`), многофайловая транзакционная замена с откатом всех файлов при сбое `ready_check`.
    5. `update_v2_relay_and_deploy_loopback` — раздача многофайлового `blackfox-link` (`bflink.exe` + `bfmoe.exe` + `docs/CLUSTER.md`) между двумя узлами на `127.0.0.1` по `\xffUP2`, отказ недоверенному узлу, автоматическая синхронизация `root v1 → v2` и `delta_skip`, API `POST /link/deploy` (отказ `400` на URL, `rejected_by_user` при отклонении промпта, `POST /jobs/{id}/cancel` → `cancelled`, успешная установка после подтверждения пользователем, разрыв доступа после `forget`).
  - Все прежние тесты этапов 1–2 (`update::tests::*` включая `\xffUP1`, `unified::tests::unified_loopback`, `tests::loopback`, `tests::easy_list_and_trust`, `pool::media_loopback` и др.) прошли без регрессий.

---

## 5. Что не проверено и что нужно от владельца

- Не проверена живая связка с реальным `bflink.exe` / портом `50060` (по ограничениям ТЗ: код `BlackFoxLink-rs` только читался, порты `50052`/`50060` и ноутбук `192.168.0.84` не затрагивались). Реальная интеграция со стороны Link выполняется отдельным ТЗ по `LINK_SIDE_PLAN.md`.
- Не проверен выпуск подписанной сборки под реальным ключом `.release-key\owner.dpapi` владельца (текущий EXE собран без `release.pub`).
- После слияния ветки Mistral (`v2/node-profile-mistral`) нужно заменить заполнители в `src/integration.rs` (`hardware_json` / `speed_profile_placeholder`, помечены `TODO(merge)`) на данные профиля узла и добавить `"gpu.full_vram.v1"` и `"node.speed_profile.v1"` в `capabilities`.
- На диске `G:` рекомендуется освободить хотя бы 1–2 ГБ перед следующими сборками прямо в `G:\Desktop\OnePC-Plus-antigravity\target-antigravity`.

---

## 6. Собранный файл

- Путь: `G:\Desktop\OnePC-Plus-antigravity\target-antigravity\release\onepc-plus.exe`
- Размер: `8 557 568` байт
- SHA-256: `8ABC4B7C32859886E46DFC3E34AB2791D7D8301CF53922E1F42A1C28BA90B027`
