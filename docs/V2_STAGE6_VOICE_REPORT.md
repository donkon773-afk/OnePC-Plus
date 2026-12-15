# Этап 6 v2 (часть Mistral) — голосовой ввод и чтение вложений. Отчёт

Ветка: `v2/stage6-mistral` (от `release/1.0`). Сборка и тесты — только с
`--target-dir F:\onepc-build\stage6m`. GUI-окно и вкладки делает отдельная часть (Claude) —
здесь только два модуля без GUI: `src/voice.rs` и `src/attach.rs`.

## Что сделано

### `src/voice.rs` — запись и распознавание речи
- `pub fn start() -> Result<Recorder>` — запись с микрофона по умолчанию через WASAPI
  (крейт `windows`): общий режим + `AUTOCONVERTPCM`, формат 16 кГц / моно / PCM16.
  Вся работа с COM — в отдельном потоке; `start()` ждёт готовности устройства (таймаут 15 с).
- `Recorder::stop(self) -> Result<Vec<u8>>` — возвращает WAV (RIFF, 44-байтный заголовок)
  в памяти. Предел 5 минут: по достижении запись обрезается и возвращается.
  `Drop` сам останавливает запись, если `stop()` не вызвали.
- `pub fn transcribe(wav: &[u8], how: &Transcriber) -> Result<String>`:
  - `Transcriber::Api { base, model, key }` — OpenAI-совместимый
    `POST <base>/audio/transcriptions`, multipart (поле `file` = `audio.wav`, поле `model`),
    в т.ч. локальный whisper-сервер. `base` может включать путь-префикс (напр.
    `http://127.0.0.1:8000/v1`). http и https (https — через `native-tls`/schannel,
    крейт был в кэше cargo). Ответ разбирается как JSON, поле `text`.
    **Ключ не пишется в журнал**: он уходит только в заголовке `Authorization: Bearer`,
    ни одно сообщение об ошибке и `Debug`-вывод `Transcriber` его не содержат
    (есть тест). Таймауты: подключение 10 с, чтение/запись 60 с, ответ ≤ 8 МиБ;
    поддержаны `Content-Length`, `Transfer-Encoding: chunked` и ответ до EOF.
  - `Transcriber::Windows { language }` — WinRT `SpeechRecognition` (см. ограничение ниже).
- `pub fn winrt_languages() -> Result<Vec<String>>` и
  `pub fn winrt_language_available("ru") -> bool` — проверка наличия русского языкового
  пакета распознавания (списки `SupportedGrammarLanguages` + `SupportedTopicLanguages`).
- `pub fn transcribe_windows_live(language) -> Result<String>` — распознавание одной фразы
  с микрофона через WinRT (блокирующий опрос `IAsyncOperation` без рантайма).

**Ограничение WinRT:** в `windows`-crate 0.62 нет привязки `SpeechRecognitionStream`,
поэтому WinRT-распознаватель не принимает записанный WAV — только живой микрофон
(`transcribe_windows_live`). Для распознавания записанного WAV используйте
`Transcriber::Api` (локальный whisper-сервер или совместимый endpoint).

### `src/attach.rs` — подготовка вложений
- `pub fn prepare(name: &str, bytes: Vec<u8>) -> Result<Prepared>`;
  `Prepared { name, mime, text: Option<String>, bytes }`:
  - PNG/JPEG — как есть (`bytes`), в `text` — размер (`W×H px`, из IHDR/SOF);
  - текст и код — UTF-8 или UTF-16 с BOM (LE/BE), предел 1 МиБ (больше — ошибка);
  - CSV/TSV — в Markdown-таблицу, первые 200 строк (кавычки, `""`, разделитель
    определяется автоматически, `|` экранируется);
  - XLSX — офлайн-чтение значений: zip (store/deflate через `miniz_oxide`) +
    `xl/sharedStrings.xml` + `xl/worksheets/sheet1.xml` (shared/inline/числа/bool) →
    Markdown-таблица, первые 200 строк; если прочитать не удалось — файл уходит как есть;
  - PDF и неизвестные типы — файлом (`text: None`, `mime: application/pdf` /
    `application/octet-stream`).
- `pub fn from_clipboard() -> Result<Option<Prepared>>` — вставка из буфера обмена через
  `arboard`: картинка → PNG (кодирование через `image`, крейт уже в lock), текст → как
  `clipboard.txt`. `Ok(None)` — в буфере ни того ни другого.

### Зависимости
Новые: `native-tls 0.2` (https; в кэше cargo, на Windows — schannel) и прямой `image 0.25`
с `png` (уже был в lock как зависимость arboard). `arboard` получил feature `image-data`
(чтение картинок из буфера). `windows` — только новые feature-флаги (`Win32_Media_Audio`,
`Win32_System_Threading`, `Win32_Foundation`, `Win32_Security`, `Win32_System_Variant`,
`Win32_System_Com_StructuredStorage`, `Globalization`, `Media_SpeechRecognition`). Сеть не
использовалась: `cargo build/test/clippy --offline`. `rfd` в кэше есть (0.17.2), но этой части
не понадобился — выбор файлов делает GUI-часть.

## Как пользоваться (шаги для владельца)
1. Локальный whisper-сервер, например: `whisper-server -m model.bin --port 8000`
   (или любой OpenAI-совместимый endpoint).
2. Проверка русского языкового пакета WinRT: вызов `winrt_language_available("ru")`
   (или `winrt_languages()` — список доступных тегов языков распознавания).
3. Живой микрофон (ручной запуск, см. ниже): запись 5 с → WAV → при наличии переменных
   среды — распознавание через whisper-сервер.
4. GUI-часть (Claude) подключает `voice::start()/stop()/transcribe()` к кнопке микрофона и
   `attach::prepare()/from_clipboard()` — к перетаскиванию, выбору файлов и Ctrl+V.

## Что проверено и как (числа)
`cargo test --offline --target-dir F:\onepc-build\stage6m` — **55 passed, 0 failed, 16 ignored**
(из них stage6: 15 passed + 1 ignored). Из них:
- поддельный whisper-сервер на `127.0.0.1`: multipart принят (проверены
  `POST /v1/audio/transcriptions`, `name="file"; filename="audio.wav"`, `name="model"`,
  `whisper-1`, `Authorization: Bearer …`, байты RIFF в теле), ответ `{"text":"привет, мир"}`
  разобран; отдельно — chunked-ответ; отдельно — HTTP 500: в тексте ошибки ключа нет
  (и в `Debug` тоже);
- WAV-заголовок: все поля (RIFF/WAVE/fmt /data, PCM, 1 канал, 16000 Гц, 32000 байт/с, 16 бит);
- вложения: UTF-8, UTF-16 LE/BE с BOM, CSV (кавычки с `;` и переводом строки внутри,
  302 строки → 200 в таблице + пометка «всего строк»), XLSX (собранный в тесте zip:
  store + deflate, sharedStrings с entity `&amp;`, inlineStr, число, bool),
  предел 1 МиБ (1 МиБ+1 → ошибка), неизвестный тип → octet-stream, PNG/JPEG размеры,
  PDF passthrough, PNG-кодирование из RGBA (заголовок/IHDR);
- `cargo clippy --offline --all-targets --target-dir F:\onepc-build\stage6m` — **0 замечаний**.

## Что не проверено
- Живой микрофон (WASAPI-устройство) и живое WinRT-распознавание — в this-среде нет
  аудиоустройства; ручная команда ниже.
- Облачный https-endpoint (напр. api.openai.com) — нет сети; TLS-путь проверен только
  компиляцией, http-путь — живым тестом на 127.0.0.1.
- Буфер обмена (arboard) — зависит от сеанса рабочего стола.

## Что нужно от владельца
Живой микрофон и живое распознавание одной командой:
```
cargo test --offline --target-dir F:\onepc-build\stage6m voice_live_mic -- --ignored --nocapture
```
С распознаванием через локальный whisper-сервер:
```
set ONECPC_WHISPER_BASE=http://127.0.0.1:8000
set ONECPC_WHISPER_MODEL=whisper-1
set ONECPC_WHISPER_KEY=...        (опционально)
cargo test --offline --target-dir F:\onepc-build\stage6m voice_live_mic -- --ignored --nocapture
```
Тест пишет в консоль размер WAV и секунды записи (ожидается ~5 с, 16 кГц моно PCM16) и,
если заданы переменные, распознанный текст. WinRT-вариант: `winrt_language_available("ru")`
и `transcribe_windows_live("ru-RU")` — проверить наличие RU-пакета и одну фразу с микрофона.

## Путь к exe
`F:\onepc-build\stage6m\release\onepc-plus.exe` (release, ~9 МБ, `cargo build --release --offline
--target-dir F:\onepc-build\stage6m`).
