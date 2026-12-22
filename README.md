# OnePC Plus

Your own Windows PCs on one home network, working as one. Rust · egui · part of the BlackFox ecosystem.

## Screenshots

Two demo nodes running on the same PC and paired with monitoring access, so both show the same hardware.

<table>
  <tr>
    <td align="center" valign="top"><a href="docs/screenshots/monitoring.png"><img src="docs/screenshots/monitoring.png" width="420" alt="Monitoring of two paired nodes"></a><br><sub>Monitoring of two paired nodes</sub></td>
    <td align="center" valign="top"><a href="docs/screenshots/devices.png"><img src="docs/screenshots/devices.png" width="420" alt="Devices and access levels"></a><br><sub>Devices and access levels</sub></td>
  </tr>
  <tr>
    <td align="center" valign="top"><a href="docs/screenshots/ai.png"><img src="docs/screenshots/ai.png" width="420" alt="AI model templates and MCP access"></a><br><sub>AI model templates and MCP access</sub></td>
    <td align="center" valign="top"><a href="docs/screenshots/compute.png"><img src="docs/screenshots/compute.png" width="420" alt="Shared compute"></a><br><sub>Shared compute</sub></td>
  </tr>
  <tr>
    <td align="center" valign="top"><a href="docs/screenshots/cluster.png"><img src="docs/screenshots/cluster.png" width="420" alt="Cluster: a new job"></a><br><sub>Cluster: a new job</sub></td>
    <td align="center" valign="top"><a href="docs/screenshots/settings.png"><img src="docs/screenshots/settings.png" width="420" alt="Settings"></a><br><sub>Settings</sub></td>
  </tr>
</table>

## About

**OnePC Plus** is a portable Windows app (a single Rust EXE with an egui interface) that links your own PCs on a home network into one workspace. Paired machines talk over an encrypted Noise channel (X25519, ChaChaPoly). Every new device and every risky action needs the owner's confirmation on the receiving PC.

- **Devices:** finds PCs on the local network or connects by address, pairs them by device code, sets the access level, revokes access at any time.
- **Files:** browse the drives of another PC, copy files and folders between machines with progress. A large file resumes after a break.
- **Programs and processes:** see, start and stop programs on another PC.
- **Shared compute:** splits a batch of files across the CPUs of several PCs and compares the result with a local run.
- **Cluster:** hands out files, video frames and test groups to several PCs by their measured speed, and moves unfinished parts to another PC if one drops out. Program templates stay off until the owner of each PC allows them.
- **Remote windows and desktop:** shows one window or the whole desktop of another PC (WGC/DDA capture, NVENC encoding) with mouse and keyboard input.
- **AI agent:** a chat agent that works across the paired PCs, with approvals, diffs and rollback, voice input and attachments. Works with API models or with subscription CLIs (Claude Code, Codex, Mistral Vibe). An optional MCP server (`onepc-plus.exe mcp`) lets other AI clients use it.
- **Local API for BlackFox Link:** HTTP with SSE.

Status: build 1.0.0+8. Windows only. The interface is in English, Ukrainian and Russian, switched at the top of the window. Paired PCs can pass signed updates to each other. It runs on three PCs of one home network, but the cluster speed-up on separate PCs has not been measured yet. There are no ready-made downloads, build it from source. Never expose its ports to the internet.

<details>
<summary>🇺🇦 Про проєкт (українською)</summary>

**OnePC Plus** це портативна програма для Windows (один EXE на Rust з інтерфейсом egui), яка об'єднує ваші власні ПК у домашній мережі в один робочий простір. Спарені комп'ютери спілкуються зашифрованим каналом Noise (X25519, ChaChaPoly). Кожен новий пристрій і кожна ризикована дія потребують підтвердження власника на ПК, який приймає запит.

- **Пристрої:** пошук ПК у локальній мережі або підключення за адресою, спарювання за кодом пристрою, рівні доступу, відкликання доступу будь-коли.
- **Файли:** перегляд дисків іншого ПК, копіювання файлів і папок між комп'ютерами з показом перебігу. Великий файл продовжується після обриву.
- **Програми та процеси:** перегляд, запуск і зупинка програм на іншому ПК.
- **Спільні обчислення:** розподіл пакета файлів між процесорами кількох ПК і порівняння з локальним запуском.
- **Кластер:** роздає файли, кадри відео та групи тестів кільком ПК за їхньою виміряною швидкістю, а незавершені частини передає іншому ПК, якщо якийсь відключився. Шаблони програм вимкнені, доки власник кожного ПК їх не дозволить.
- **Віддалені вікна та робочий стіл:** показ окремого вікна або всього робочого столу іншого ПК (захоплення WGC/DDA, кодування NVENC) з керуванням мишею та клавіатурою.
- **ШІ-агент:** чат-агент, який працює на всіх спарених ПК, з підтвердженнями, диффом і відкатом, голосовим введенням і вкладеннями. Працює з моделями через API або з CLI за підпискою (Claude Code, Codex, Mistral Vibe). Необов'язковий MCP-сервер (`onepc-plus.exe mcp`) відкриває доступ іншим ШІ-клієнтам.
- **Локальний API для BlackFox Link:** HTTP з SSE.

Стан: збірка 1.0.0+8. Лише Windows. Інтерфейс англійською, українською та російською, перемикач угорі вікна. Спарені ПК можуть передавати один одному підписані оновлення. Програма працює на трьох ПК однієї домашньої мережі, але прискорення кластера на окремих ПК ще не виміряне. Готових файлів для завантаження немає, збирайте з коду. Ніколи не відкривайте її порти в інтернет.

</details>

<details>
<summary>🇷🇺 О проекте (на русском)</summary>

**OnePC Plus** это портативная программа для Windows (один EXE на Rust с интерфейсом egui), которая объединяет ваши собственные ПК в домашней сети в одно рабочее пространство. Сопряжённые компьютеры общаются по зашифрованному каналу Noise (X25519, ChaChaPoly). Каждое новое устройство и каждое рискованное действие требуют подтверждения владельца на принимающем ПК.

- **Устройства:** поиск ПК в локальной сети или подключение по адресу, сопряжение по коду устройства, уровни доступа, отзыв доступа в любой момент.
- **Файлы:** просмотр дисков другого ПК, копирование файлов и папок между компьютерами с показом хода. Большой файл продолжается после обрыва.
- **Программы и процессы:** просмотр, запуск и остановка программ на другом ПК.
- **Совместные вычисления:** распределение пакета файлов по процессорам нескольких ПК и сравнение с локальным запуском.
- **Кластер:** раздаёт файлы, кадры видео и группы тестов нескольким ПК по их измеренной скорости, а незавершённые части передаёт другому ПК, если какой-то отключился. Шаблоны программ выключены, пока владелец каждого ПК их не разрешит.
- **Удалённые окна и рабочий стол:** показ отдельного окна или всего рабочего стола другого ПК (захват WGC/DDA, кодирование NVENC) с управлением мышью и клавиатурой.
- **ИИ-агент:** чат-агент, который работает на всех сопряжённых ПК, с подтверждениями, диффом и откатом, голосовым вводом и вложениями. Работает с моделями по API или с CLI по подписке (Claude Code, Codex, Mistral Vibe). Необязательный MCP-сервер (`onepc-plus.exe mcp`) открывает доступ другим ИИ-клиентам.
- **Локальный API для BlackFox Link:** HTTP с SSE.

Статус: сборка 1.0.0+8. Только Windows. Интерфейс на английском, украинском и русском, переключатель вверху окна. Сопряжённые ПК могут передавать друг другу подписанные обновления. Программа работает на трёх ПК одной домашней сети, но ускорение кластера на отдельных ПК ещё не измерено. Готовых файлов для скачивания нет, собирайте из кода. Никогда не открывайте её порты в интернет.

</details>

> [!NOTE]
> **🇬🇧 A note from the author**
>
> Hi to anyone who clicked the wrong link and ended up here. I'm a beginner "vibe coder" (lol) from Ukraine, and everything you see here is my new hobby, which I picked up in summer 2026. Fair warning: I build all of this mostly for my own needs. A random idea pops into my head, and I start hammering the keyboard like a maniac at night, while something explodes over the rooftops again.
>
> The big idea: an ecosystem for running and managing LLMs comfortably, using every method available, on a tight budget. Long story short, money's tight. Have you SEEN RAM prices?? :(
>
> I'm not chasing attention or stars, but I'll be glad if any of this turns out useful to someone.

<details>
<summary>🇺🇦 Від автора (українською)</summary>

Привіт тим, хто випадково натиснув не те посилання й опинився тут. Я «вайбкодер»-початківець (лол) з України, і все, що ви тут бачите, це моє нове захоплення, яким я займаюся з літа 2026 року. Одразу попереджаю: усе це я роблю насамперед під власні потреби. Приходить випадкова ідея, і я починаю маніакально гамселити по клавішах уночі, поки над дахом знову щось вибухає.

Головна ідея: екосистема для зручного запуску й керування LLM усіма доступними способами за обмеженого бюджету. Коротше, грошей мало. Ви взагалі бачили ціни на пам'ять?? :(

Я не женуся за увагою та зірочками, але буду радий, якщо мої напрацювання комусь знадобляться.

</details>

<details>
<summary>🇷🇺 От автора (на русском)</summary>

Привет тем, кто случайно нажал не ту ссылку и оказался здесь. Я начинающий «вайб-кодер» (лол) из Украины, и всё, что вы тут видите, это моё новое увлечение, которым я занимаюсь с лета 2026 года. Сразу предупреждаю: всё это я делаю в первую очередь под свои нужды. Приходит случайная идея, и я начинаю маниакально долбить по клавишам ночью, пока над крышей что-то опять взрывается.

Основная идея: экосистема для удобного запуска и управления LLM всеми доступными способами при ограниченном бюджете. Короче, денег мало. Вы вообще видели цены на память?? :(

Я не гонюсь за вниманием и звёздочками, но буду рад, если мои наработки кому-то пригодятся.

</details>

## 🦊 BlackFox ecosystem

| Project | What it is |
|---|---|
| [BlackFox Link](https://github.com/donkon773-afk/blackfox-link) | Several PCs as one local AI workstation: one LLM across machines, plus the BFCode agent |
| [BlackFox AI Workstation](https://github.com/donkon773-afk/BlackFoxAI-public) | Web platform for a cluster of local LLMs: hub, node agents, PWA |
| [OnePC Plus](https://github.com/donkon773-afk/OnePC-Plus) | Links your Windows PCs: files, programs, shared compute, remote windows, AI agent |
| [BlackFox Multi-Harness](https://github.com/donkon773-afk/BlackFox-Multi-Harness) | Android remote for Claude Code, Codex, Antigravity and Mistral Vibe on your PC |
| [Antigravity Remote](https://github.com/donkon773-afk/Antigravity-Remote) | Unofficial Android client for Google Antigravity on your PC |

---

## Документация (на русском)

[Окна, совместный расчёт и результаты испытаний](docs/PLUS_REPORT.md) · Для подключения на обоих ПК требуется сборка Plus.

[Кластер нескольких ПК](docs/CLUSTER_RU.md) · [Возможности и ограничения](docs/FEASIBILITY.md) · [Архитектура](docs/ARCHITECTURE.md) · [Испытания и открытые вопросы](docs/CODEX_REPORT.md)

## Первый запуск

1. Скопируйте `target-easy\release\onepc-plus.exe` на оба компьютера в доверенные папки с правом записи. Для сборки используйте `cargo build --release --locked --target-dir target-easy`. Номер сборки задаёт переменная `ONEPC_BUILD`. Файл `release.pub` — открытый ключ автора: с ним программа принимает обновления, подписанные автором. Для своей сборки удалите его, и `release.ps1` создаст ваш ключ.
2. Запустите программу на обоих ПК. Узел автоматически выбирает частные IPv4 и порт 45331 TCP/UDP. Откройте «Устройства» и нажмите «Подключить». Если поиск не работает, используйте «Дополнительно» → «Добавить по адресу».
3. На втором ПК разрешите ожидаемый запрос и выберите уровень доступа. Для полного доступа запустите принимающий узел от администратора. Разрешение на управление конкретным окном запрашивается отдельно.
4. Для обратного подключения повторите шаги в другую сторону. Разрешения сохраняются. Для отзыва на принимающем ПК нажмите «Забыть устройство». [Подробности и проверки](docs/EASY_CONNECT_REPORT.md).
5. На вкладке файлов выберите узел, откройте «Диски» и нажмите на папку или файл. Введите оба абсолютных пути с обратными косыми чертами. Для копии нужно новое имя, родительская папка должна существовать. У папок есть отдельные кнопки копирования. На принимающем узле подтвердите копирование: на папку задаётся один вопрос. При ошибке уже созданные элементы остаются, большой файл после обрыва продолжается. Удаление окончательное, без корзины, для каталогов только если они пусты.
6. В «Процессах» используйте полный путь к EXE на исполнителе, каждый аргумент на отдельной строке. Остановка принудительная, несохранённые данные могут быть потеряны. Проверьте запрос и аргументы на исполнителе.
7. В «Вычислениях» отметьте исполнителей с полным доступом. Введите по одному полному локальному пути в строке. Для замера выберите SHA-256 с дополнительными раундами и сравнение. Для внешней команды заранее назначьте на каждом исполнителе доверенный EXE и фиксированные аргументы. К ним добавляется путь к временному input.bin. Выберите программу, которая умеет работать с таким входом. Не назначайте оболочку или интерпретатор для исполнения входных данных. Возвращается только код выхода. Подтверждение требуется для каждого запуска.
8. Закрытие окна останавливает узел. Ключ и разрешения сохраняются в trust.dat текущего профиля. Журнал сохраняется в profiles-plus рядом с EXE. Он содержит пути, IP и открытые ключи. Храните его как приватные данные.

При блокировке обнаружения используйте прямой адрес. Программа не меняет настройки Windows. Не публикуйте порты в интернете.

## License

[MIT](LICENSE)
