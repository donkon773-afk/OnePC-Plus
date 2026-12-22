//! Шаблоны программ для заданий кластера. Шаблон описывает один запуск: какой EXE, с какими
//! аргументами, что на входе и что на выходе. Запускаются только шаблоны, которые разрешил
//! владелец принимающего ПК; разрешение привязано к содержимому шаблона, поэтому
//! изменённые аргументы требуют нового разрешения. Командная строка нигде не участвует:
//! программа получает готовый список аргументов.
use crate::{actions::checked, agent::tools::ProcessJob};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Input {
    /// Вход не нужен: части различаются номером.
    #[default]
    None,
    File,
    Folder,
}
/// Что считать результатом, если программа не пишет файл `{out}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capture {
    #[default]
    None,
    Stdout,
    /// И вывод, и сообщения: некоторые программы пишут отчёт в stderr.
    Both,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Int { min: i64, max: i64 },
    Choice(Vec<String>),
}
/// Настройка, которую выбирает отправитель задания — только в объявленных пределах.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    pub default: String,
    pub kind: Kind,
}
/// Путь, который задаёт владелец принимающего ПК, а отправитель изменить не может.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Site {
    pub name: String,
    pub title: String,
    pub folder: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Template {
    pub id: String,
    pub title: String,
    pub note: String,
    /// Имя EXE без пути: полный путь у каждого ПК свой.
    pub program: String,
    pub args: Vec<String>,
    /// Рабочая папка; обычно `{dir}` из `site`.
    pub cwd: String,
    pub ext: String,
    pub input: Input,
    pub capture: Capture,
    pub params: Vec<Param>,
    pub site: Vec<Site>,
    /// Ненулевые коды выхода, при которых результат всё равно есть: например, «тесты упали».
    pub soft_codes: Vec<i32>,
    /// Сколько потоков занимает один запуск; 0 — все.
    pub threads: u32,
    /// Нужна видеокарта NVIDIA.
    pub nvidia: bool,
}

/// Разрешение владельца этого ПК.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    pub template: Template,
    /// Полный путь, найденный при разрешении: подмена PATH не подсунет другую программу.
    pub exe: String,
    #[serde(default)]
    pub site: BTreeMap<String, String>,
}

/// Оболочки и запускатели чужого кода: через них шаблон превратился бы в командную строку.
const SHELLS: &[&str] = &[
    "bash",
    "cmd",
    "conhost",
    "cscript",
    "explorer",
    "forfiles",
    "installutil",
    "msbuild",
    "mshta",
    "msiexec",
    "powershell",
    "powershell_ise",
    "pwsh",
    "reg",
    "regsvr32",
    "rundll32",
    "schtasks",
    "sh",
    "wmic",
    "wscript",
    "wsl",
    "wt",
];
const MAX_TEMPLATE: usize = 16 * 1024;
/// Вывод программы больше этого — признак зацикливания.
const MAX_OUTPUT: u64 = 1024 * 1024 * 1024;

fn word(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Template {
    /// Код «тестов нет»: группе не досталось ни одного, и это не ошибка.
    pub fn idle(&self, code: i32) -> bool {
        matches!(
            (self.program.as_str(), code),
            ("pytest.exe", 5) | ("cargo-nextest.exe", 4)
        )
    }
    /// Отпечаток того, что влияет на запуск. Название и пояснение сюда не входят.
    pub fn digest(&self) -> String {
        let bare = Template {
            title: String::new(),
            note: String::new(),
            ..self.clone()
        };
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&bare).unwrap_or_default())
        )
    }
    pub fn name(&self) -> String {
        if self.title.is_empty() {
            self.id.clone()
        } else {
            crate::i18n::trs(self.title.as_str())
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_TEMPLATE,
            "Шаблон слишком большой"
        );
        ensure!(
            word(&self.id, 40),
            "Имя шаблона: латинские буквы, цифры и дефис"
        );
        let stem = self
            .program
            .to_ascii_lowercase()
            .strip_suffix(".exe")
            .map(str::to_owned)
            .context(crate::i18n::tr("Программа шаблона — имя EXE без пути"))?;
        ensure!(
            !stem.is_empty()
                && stem.len() <= 80
                && !stem.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|'])
                && !stem.contains(".."),
            "Программа шаблона — имя EXE без пути"
        );
        ensure!(
            !SHELLS.contains(&stem.as_str()),
            "Оболочки и запускатели сценариев в шаблонах запрещены"
        );
        ensure!(
            (1..=10).contains(&self.ext.len())
                && self.ext.bytes().all(|b| b.is_ascii_alphanumeric()),
            "Расширение без точки"
        );
        ensure!(
            self.args.len() <= 100 && self.params.len() <= 20 && self.site.len() <= 10,
            "Шаблон слишком большой"
        );
        let mut names = vec!["in", "out", "i", "n"];
        for name in self
            .params
            .iter()
            .map(|p| p.name.as_str())
            .chain(self.site.iter().map(|s| s.name.as_str()))
        {
            ensure!(
                word(name, 20) && !names.contains(&name),
                "Неверное имя настройки шаблона: {name}"
            );
            names.push(name);
        }
        // Перевод строки в аргументе или названии подделал бы текст запроса владельцу.
        let choices = self.params.iter().filter_map(|p| match &p.kind {
            Kind::Choice(all) => Some(all.iter()),
            Kind::Int { .. } => None,
        });
        ensure!(
            [&self.program, &self.title, &self.note, &self.cwd]
                .into_iter()
                .chain(&self.args)
                .chain(self.site.iter().map(|s| &s.title))
                .chain(choices.flatten())
                .all(|s| !s.contains(char::is_control)),
            "Управляющие символы в шаблоне запрещены"
        );
        let mut used = vec![];
        for text in self.args.iter().chain([&self.cwd]) {
            expand(text, &mut |key| {
                ensure!(names.contains(&key), "Неизвестная подстановка {{{key}}}");
                used.push(key.to_owned());
                Ok(String::new())
            })?;
        }
        let has = |k: &str| used.iter().any(|u| u == k);
        ensure!(
            has("in") == (self.input != Input::None),
            "Подстановка {{in}} нужна тогда и только тогда, когда у шаблона есть вход"
        );
        ensure!(
            has("out") == (self.capture == Capture::None),
            "Нужна подстановка {{out}} или запись вывода программы"
        );
        for p in &self.params {
            p.accept(&p.default)?;
        }
        crate::agent::policy::check_forbidden_command(&format!(
            "{} {}",
            self.program,
            self.args.join(" ")
        ))
    }
    /// Значения настроек задания: незаданные берутся по умолчанию, лишние — ошибка.
    pub fn settings(&self, given: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
        for name in given.keys() {
            ensure!(
                self.params.iter().any(|p| p.name == *name),
                "У шаблона нет настройки {name}"
            );
        }
        self.params
            .iter()
            .map(|p| {
                let v = given.get(&p.name).unwrap_or(&p.default);
                p.accept(v)?;
                Ok((p.name.clone(), v.clone()))
            })
            .collect()
    }
    /// Текст для владельца: что именно будет запускаться.
    pub fn describe(&self) -> String {
        let mut s = format!("{} {}", self.program, self.args.join(" "));
        // Многие программы сами выполняют то, что лежит в рабочей папке.
        if !self.cwd.is_empty() {
            s.push('\n');
            s.push_str(&folder_text(&self.cwd));
        }
        for p in &self.params {
            let range = match &p.kind {
                Kind::Int { min, max } => format!("{min}…{max}"),
                Kind::Choice(v) => v.join(", "),
            };
            s.push_str(&format!("\n{{{}}} = {range}", p.name));
        }
        for v in &self.site {
            s.push_str(&format!(
                "\n{{{}}} = {}",
                v.name,
                crate::i18n::trs(v.title.as_str())
            ));
        }
        s
    }
}
pub fn folder_text(path: &str) -> String {
    crate::i18n::trs(format!("Рабочая папка: {path}"))
}
impl Param {
    fn accept(&self, v: &str) -> Result<()> {
        let ok = match &self.kind {
            Kind::Int { min, max } => v.parse::<i64>().is_ok_and(|n| (*min..=*max).contains(&n)),
            Kind::Choice(all) => all.iter().any(|x| x == v),
        };
        ensure!(
            ok && !v.is_empty(),
            "Недопустимое значение настройки {}: {v}",
            self.name
        );
        Ok(())
    }
}

/// Одна замена за проход: значения не разбираются повторно, поэтому имя файла со скобками
/// не превратится в другую подстановку.
fn expand(text: &str, value: &mut dyn FnMut(&str) -> Result<String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let tail = &rest[open + 1..];
        let Some(close) = tail.find('}') else {
            bail!("Незакрытая скобка в аргументе шаблона")
        };
        out.push_str(&value(&tail[..close])?);
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Готовые шаблоны. Ни один не разрешён, пока владелец ПК не включит его сам.
pub fn builtin() -> Vec<Template> {
    let list = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
    let int = |name: &str, default: &str, min, max| Param {
        name: name.into(),
        default: default.into(),
        kind: Kind::Int { min, max },
    };
    let choice = |name: &str, default: &str, all: &str| Param {
        name: name.into(),
        default: default.into(),
        kind: Kind::Choice(list(all)),
    };
    let site = |name: &str, title: &str, folder| Site {
        name: name.into(),
        title: title.into(),
        folder,
    };
    let video = "-nostdin -v error -n -protocol_whitelist file -i {in} -map 0:v:0 -map 0:a?";
    vec![
        Template {
            id: "ffmpeg-h264".into(),
            title: "FFmpeg: видео в H.264 (процессор)".into(),
            note: "Много файлов. Один длинный файл быстрее считать в «Рабочий стол» → «Расчёты»: там он делится на части.".into(),
            program: "ffmpeg.exe".into(),
            args: list(&format!(
                "{video} -c:v libx264 -preset {{preset}} -crf {{crf}} -pix_fmt yuv420p -c:a aac -b:a 192k {{out}}"
            )),
            ext: "mp4".into(),
            input: Input::File,
            params: vec![
                choice("preset", "medium", "veryfast faster fast medium slow"),
                int("crf", "20", 0, 51),
            ],
            ..Default::default()
        },
        Template {
            id: "ffmpeg-nvenc".into(),
            title: "FFmpeg: видео в H.264 (видеокарта NVIDIA)".into(),
            note: "Без видеокарты NVIDIA этот ПК честно откажется, а не подменит кодер.".into(),
            program: "ffmpeg.exe".into(),
            args: list(&format!(
                "{video} -c:v h264_nvenc -preset {{preset}} -rc vbr -cq {{cq}} -b:v 0 -pix_fmt yuv420p -c:a aac -b:a 192k {{out}}"
            )),
            ext: "mp4".into(),
            input: Input::File,
            params: vec![
                choice("preset", "p4", "p1 p2 p3 p4 p5 p6 p7"),
                int("cq", "23", 1, 51),
            ],
            nvidia: true,
            ..Default::default()
        },
        Template {
            id: "blender-frames".into(),
            title: "Blender: кадры анимации".into(),
            note: "Сцена передаётся каждому ПК один раз. Текстуры упакуйте в .blend: внешние файлы не передаются.".into(),
            program: "blender.exe".into(),
            // Сценарии внутри сцены не запускаются: разрешена только отрисовка.
            args: list("--disable-autoexec -b {in} -o {out} -F PNG -x 1 -f {i}"),
            ext: "png".into(),
            input: Input::File,
            ..Default::default()
        },
        Template {
            id: "7zip-folders".into(),
            title: "7-Zip: архив каждой папки".into(),
            note: "Полезно при сильном сжатии: быстрое сжатие медленнее самой передачи по сети.".into(),
            program: "7z.exe".into(),
            args: list("a -t7z -mx={level} -bd -y {out} {in}"),
            ext: "7z".into(),
            input: Input::Folder,
            params: vec![int("level", "7", 1, 9)],
            ..Default::default()
        },
        Template {
            id: "pytest-shards".into(),
            title: "pytest: тесты по группам".into(),
            note: "Нужен плагин pytest-split. На каждом ПК должна лежать та же версия проекта.".into(),
            program: "pytest.exe".into(),
            args: list("-q -p no:cacheprovider --splits {n} --group {i}"),
            cwd: "{dir}".into(),
            ext: "txt".into(),
            capture: Capture::Both,
            site: vec![site("dir", "папка проекта на этом ПК", true)],
            soft_codes: vec![1, 5],
            ..Default::default()
        },
        Template {
            id: "nextest-shards".into(),
            title: "cargo-nextest: тесты по группам".into(),
            note: "Каждый ПК собирает проект сам, поэтому выгодно только при долгих тестах.".into(),
            program: "cargo-nextest.exe".into(),
            args: list("nextest run --no-fail-fast --color never --partition hash:{i}/{n}"),
            cwd: "{dir}".into(),
            ext: "txt".into(),
            capture: Capture::Both,
            site: vec![site("dir", "папка проекта на этом ПК", true)],
            // Упавшие тесты и группа, которой не досталось ни одного теста. Сборка, которая не
            // удалась (101), остаётся ошибкой части.
            soft_codes: vec![100, 4],
            ..Default::default()
        },
        Template {
            id: "whisper-files".into(),
            title: "whisper.cpp: расшифровка записей".into(),
            note: "Файл модели должен лежать на каждом ПК.".into(),
            program: "whisper-cli.exe".into(),
            args: list("-m {model} -l {lang} -np -nt -f {in}"),
            ext: "txt".into(),
            input: Input::File,
            capture: Capture::Stdout,
            params: vec![choice("lang", "auto", "auto uk ru en de fr es pl")],
            site: vec![site("model", "файл модели на этом ПК", false)],
            ..Default::default()
        },
        Template {
            id: "llama-files".into(),
            title: "llama.cpp: ответ модели на каждый файл".into(),
            note: "Целая модель работает на каждом ПК. Одну модель на несколько ПК делит BlackFox Link.".into(),
            program: "llama-completion.exe".into(),
            args: list("-m {model} -n {tokens} --temp 0 --no-display-prompt -no-cnv -f {in}"),
            ext: "txt".into(),
            input: Input::File,
            capture: Capture::Stdout,
            params: vec![int("tokens", "512", 1, 8192)],
            site: vec![site("model", "файл модели на этом ПК", false)],
            ..Default::default()
        },
    ]
}

/// Полный путь к программе на этом ПК: системная папка, PATH, затем обычные папки установки.
pub fn find(program: &str) -> Result<PathBuf> {
    // Порядок как у самой Windows: программа из PATH не подменяет системную с тем же именем.
    let system = std::env::var_os("SystemRoot")
        .map(|r| PathBuf::from(r).join("System32").join(program))
        .filter(|p| p.is_file());
    let found = system
        .map_or_else(|| crate::pool::binary(program), Ok)
        .or_else(|e| {
            let roots = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"];
            for root in roots.iter().filter_map(std::env::var_os).map(PathBuf::from) {
                // Blender ставит каждую версию в свою папку: нужна самая новая.
                let mut dirs = vec![root.join("7-Zip")];
                if let Ok(all) = std::fs::read_dir(root.join("Blender Foundation")) {
                    let mut all: Vec<_> = all.flatten().map(|e| e.path()).collect();
                    all.sort();
                    dirs.extend(all.into_iter().rev());
                }
                if let Some(p) = dirs.iter().map(|d| d.join(program)).find(|p| p.is_file()) {
                    return Ok(p);
                }
            }
            Err(e)
        })?;
    // Установщики кладут в PATH ссылки; разрешение выдаётся настоящему файлу.
    let real = found.canonicalize()?;
    let real = real.to_string_lossy();
    checked(real.strip_prefix(r"\\?\").unwrap_or(&real))
}

impl Allowed {
    pub fn new(template: Template, exe: &str, site: BTreeMap<String, String>) -> Result<Self> {
        template.validate()?;
        let exe = if exe.trim().is_empty() {
            find(&template.program)?
        } else {
            checked(exe.trim())?
        };
        ensure!(
            exe.is_file()
                && exe
                    .file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&template.program)),
            "Укажите полный путь к {}",
            template.program
        );
        let allowed = Self {
            exe: exe.display().to_string(),
            site: template
                .site
                .iter()
                .map(|s| {
                    let v = site.get(&s.name).map_or("", |v| v.trim());
                    ensure!(!v.is_empty(), "Укажите: {}", s.title);
                    Ok((s.name.clone(), v.to_owned()))
                })
                .collect::<Result<_>>()?,
            template,
        };
        allowed.ready()?;
        Ok(allowed)
    }
    /// Подставляет настройки задания и пути этого ПК; то, что у каждой части своё, остаётся
    /// в скобках.
    fn fill(&self, text: &str, settings: &BTreeMap<String, String>) -> String {
        let mut value = |key: &str| {
            let known = settings.get(key).or_else(|| self.site.get(key));
            Ok(known.map_or_else(|| format!("{{{key}}}"), String::clone))
        };
        expand(text, &mut value).unwrap_or_else(|_| text.to_owned())
    }
    /// Команда целиком, как она запустится на этом ПК. Аргумент с пробелом или невидимым
    /// символом показывается в кавычках: иначе его не отличить от соседних.
    pub fn command(&self, settings: &BTreeMap<String, String>) -> String {
        let mut s = self.exe.clone();
        for a in &self.template.args {
            let a = self.fill(a, settings);
            s.push(' ');
            let odd = |c: char| c.is_whitespace() || (c != '\\' && c.escape_debug().len() > 1);
            if a.is_empty() || a.contains(odd) {
                s.push_str(&format!("{a:?}"));
            } else {
                s.push_str(&a);
            }
        }
        s
    }
    /// Рабочая папка запуска; None — временная папка части.
    pub fn folder(&self, settings: &BTreeMap<String, String>) -> Option<String> {
        (!self.template.cwd.is_empty()).then(|| self.fill(&self.template.cwd, settings))
    }
    /// Всё ли ещё на месте: программу могли удалить после разрешения.
    pub fn ready(&self) -> Result<PathBuf> {
        let exe = checked(&self.exe)?;
        ensure!(exe.is_file(), "Программа не найдена: {}", self.exe);
        for s in &self.template.site {
            let path = checked(self.site.get(&s.name).map_or("", String::as_str))?;
            ensure!(
                if s.folder {
                    path.is_dir()
                } else {
                    path.is_file()
                },
                "Не найдено: {}",
                path.display()
            );
        }
        Ok(exe)
    }
}

/// Один запуск шаблона.
pub struct Run<'a> {
    pub allowed: &'a Allowed,
    pub settings: &'a BTreeMap<String, String>,
    pub input: Option<&'a Path>,
    /// Папка этой попытки: сюда программа пишет результат.
    pub dir: &'a Path,
    pub i: u32,
    pub n: u32,
    pub timeout: Duration,
}
#[derive(Debug, Default)]
pub struct Finished {
    pub file: PathBuf,
    pub code: i32,
    /// Конец вывода программы, если она завершилась не с кодом 0.
    pub tail: String,
}

impl Run<'_> {
    /// Запускает программу и ждёт её. `stop` проверяется несколько раз в секунду: при ошибке
    /// закрывается вся группа процессов.
    pub fn start(&self, stop: &mut dyn FnMut() -> Result<()>) -> Result<Finished> {
        let t = &self.allowed.template;
        let exe = self.allowed.ready()?;
        let results = self.dir.join("out");
        std::fs::create_dir(&results)?;
        let out = results.join(format!("{:06}.{}", self.i, t.ext));
        let input = self.input.map(|p| p.display().to_string());
        let mut value = |key: &str| -> Result<String> {
            Ok(match key {
                "in" => input.clone().context(crate::i18n::tr("Нет входа части"))?,
                "out" => out.display().to_string(),
                "i" => self.i.to_string(),
                "n" => self.n.to_string(),
                _ => self
                    .settings
                    .get(key)
                    .or_else(|| self.allowed.site.get(key))
                    .context(crate::i18n::tr("Настройка шаблона не задана"))?
                    .clone(),
            })
        };
        let args = t
            .args
            .iter()
            .map(|a| expand(a, &mut value))
            .collect::<Result<Vec<_>>>()?;
        let cwd = if t.cwd.is_empty() {
            self.dir.to_owned()
        } else {
            checked(&expand(&t.cwd, &mut value)?)?
        };
        let log = self.dir.join("messages.log");
        let messages = File::create(&log)?;
        let output = match t.capture {
            Capture::None => messages.try_clone()?,
            _ => File::create(&out)?,
        };
        let mut c = Command::new(exe);
        c.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stderr(if t.capture == Capture::Both {
                output.try_clone()?
            } else {
                messages
            })
            .stdout(output)
            // Без окна и с пониженным приоритетом: владелец ПК может работать дальше.
            .creation_flags(0x0800_0000 | 0x0000_4000);
        let tree = ProcessJob::create_kill_on_close()
            .context(crate::i18n::tr("Не удалось создать группу процессов"))?;
        let start = Instant::now();
        let mut child = c
            .spawn()
            .with_context(|| crate::i18n::trs(format!("Запуск {}", t.program)))?;
        tree.assign(&child);
        let mut sized = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            let mut halt = stop().err();
            if halt.is_none() && start.elapsed() >= self.timeout {
                halt = Some(anyhow::anyhow!(
                    "Превышено время части: {} с",
                    self.timeout.as_secs()
                ));
            }
            if halt.is_none() && sized.elapsed() >= Duration::from_secs(1) {
                sized = Instant::now();
                let big = |p: &Path| p.metadata().is_ok_and(|m| m.len() > MAX_OUTPUT);
                if big(&log) || (t.capture != Capture::None && big(&out)) {
                    halt = Some(anyhow::anyhow!("Программа вывела больше 1 ГиБ текста"));
                }
            }
            if let Some(e) = halt {
                tree.terminate();
                child.wait()?;
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        let code = status.code().unwrap_or(-1);
        let tail = if code == 0 {
            String::new()
        } else {
            tail(&log).or_else(|| tail(&out)).unwrap_or_default()
        };
        if code != 0 && !t.soft_codes.contains(&code) {
            ensure!(!tail.is_empty(), "{} · код {code}", t.program);
            bail!("{} · код {code} · {tail}", t.program);
        }
        // Blender дописывает к имени номер кадра, поэтому единственный файл в папке
        // результата тоже считается результатом.
        let file = if out.is_file() {
            out
        } else {
            let mut found = std::fs::read_dir(&results)?.flatten().map(|e| e.path());
            match (found.next(), found.next()) {
                (Some(p), None) if p.is_file() => p,
                _ => bail!("Программа не создала файл результата"),
            }
        };
        ensure!(
            t.capture != Capture::None || file.metadata()?.len() > 0,
            "Результат пуст"
        );
        Ok(Finished { file, code, tail })
    }
}

/// Последние строки вывода: там обычно и написана причина ошибки.
fn tail(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(1500))).ok()?;
    let mut buf = vec![];
    f.take(1500).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let last = lines[lines.len().saturating_sub(4)..].join(" | ");
    (!last.is_empty()).then_some(last)
}

pub fn sha256(path: &Path) -> Result<String> {
    crate::actions::local(crate::actions::Job::Sha256, path)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Системная программа с настоящими входом и выходом, которая есть в любой Windows.
    pub fn sort() -> Template {
        Template {
            id: "sort-lines".into(),
            title: "Сортировка строк".into(),
            program: "sort.exe".into(),
            args: vec!["{in}".into(), "/O".into(), "{out}".into()],
            ext: "txt".into(),
            input: Input::File,
            ..Default::default()
        }
    }
    /// Программа, которая просто работает `secs` секунд.
    pub fn wait() -> Template {
        Template {
            id: "wait".into(),
            title: "Ожидание".into(),
            program: "ping.exe".into(),
            args: vec!["-n".into(), "{secs}".into(), "127.0.0.1".into()],
            ext: "txt".into(),
            capture: Capture::Stdout,
            params: vec![Param {
                name: "secs".into(),
                default: "2".into(),
                kind: Kind::Int { min: 1, max: 60 },
            }],
            ..Default::default()
        }
    }

    #[test]
    fn builtin_templates_are_valid() {
        let all = builtin();
        for t in &all {
            t.validate().unwrap_or_else(|e| panic!("{}: {e:#}", t.id));
            assert!(t.settings(&BTreeMap::new()).is_ok());
        }
        let mut ids: Vec<_> = all.iter().map(|t| &t.id).collect();
        ids.dedup();
        assert_eq!(ids.len(), all.len());
    }

    /// Коды из документации программ: упавшие тесты дают результат с ошибкой, пустая группа —
    /// результат без ошибки, а неудачная сборка — не результат.
    #[test]
    fn test_runners_report_failed_and_empty_groups() {
        let all = builtin();
        let of = |id: &str| all.iter().find(|t| t.id == id).unwrap();
        for (id, failed, empty, broken) in
            [("nextest-shards", 100, 4, 101), ("pytest-shards", 1, 5, 2)]
        {
            let t = of(id);
            assert!(t.soft_codes.contains(&failed) && !t.idle(failed), "{id}");
            assert!(t.soft_codes.contains(&empty) && t.idle(empty), "{id}");
            assert!(!t.soft_codes.contains(&broken) && !t.idle(broken), "{id}");
        }
        assert!(!of("ffmpeg-nvenc").idle(4));
    }

    #[test]
    fn unsafe_templates_are_rejected() {
        let bad = |change: &dyn Fn(&mut Template)| {
            let mut t = sort();
            change(&mut t);
            t.validate().is_err()
        };
        assert!(sort().validate().is_ok());
        for shell in ["cmd.exe", "PowerShell.exe", "wscript.exe", "bash.exe"] {
            assert!(bad(&|t| t.program = shell.into()), "{shell}");
        }
        assert!(bad(&|t| t.program = r"C:\tools\sort.exe".into()));
        assert!(bad(&|t| t.program = "sort.bat".into()));
        assert!(bad(&|t| t.args.push("{secret}".into())));
        assert!(bad(&|t| t.args.push("{in".into())));
        assert!(bad(&|t| t.args.push("a\nРазрешено".into())));
        assert!(bad(&|t| t.args = vec!["{in}".into()]), "нет {{out}}");
        assert!(bad(&|t| t.ext = "../x".into()));
        assert!(bad(&|t| t.input = Input::None));
    }

    #[test]
    fn settings_stay_inside_declared_limits() {
        let t = &builtin()[0];
        let with = |k: &str, v: &str| t.settings(&BTreeMap::from([(k.into(), v.into())]));
        assert_eq!(with("crf", "28").unwrap()["crf"], "28");
        assert!(with("crf", "99").is_err());
        assert!(with("crf", "20 -y C:\\x").is_err());
        assert!(with("preset", "placebo").is_err());
        assert!(with("exe", "1").is_err());
    }

    #[test]
    fn digest_follows_the_command_not_the_title() {
        let a = sort();
        let mut b = a.clone();
        b.title = "Другое имя".into();
        assert_eq!(a.digest(), b.digest());
        b.args.push("/R".into());
        assert_ne!(a.digest(), b.digest());
    }

    #[test]
    fn owner_sees_the_folder_and_the_whole_command() -> Result<()> {
        let mut t = sort();
        t.cwd = r"C:\Users\X\Downloads\pkg".into();
        assert!(t.describe().contains(&t.cwd), "{}", t.describe());
        t.cwd = "{dir}".into();
        t.args.insert(0, "a b".into());
        t.params = vec![Param {
            name: "level".into(),
            default: "3".into(),
            kind: Kind::Int { min: 1, max: 9 },
        }];
        t.args.push("/L{level}".into());
        t.args.push("x\u{202e}y".into());
        let a = Allowed {
            exe: r"C:\Windows\System32\sort.exe".into(),
            site: BTreeMap::from([("dir".into(), r"D:\work".into())]),
            template: t,
        };
        let settings = a.template.settings(&BTreeMap::new())?;
        assert_eq!(
            a.command(&settings),
            r#"C:\Windows\System32\sort.exe "a b" {in} /O {out} /L3 "x\u{202e}y""#
        );
        assert_eq!(a.folder(&settings).as_deref(), Some(r"D:\work"));
        Ok(())
    }

    #[test]
    fn values_are_not_expanded_twice() -> Result<()> {
        // Имя входного файла похоже на подстановку.
        let mut value = |k: &str| {
            Ok(match k {
                "in" => "C:\\a {out}.txt".to_owned(),
                _ => "RESULT".to_owned(),
            })
        };
        assert_eq!(expand("{in}|{out}", &mut value)?, "C:\\a {out}.txt|RESULT");
        Ok(())
    }

    #[test]
    fn runs_a_real_program_and_reports_errors() -> Result<()> {
        let base = std::env::current_dir()?.join("target");
        std::fs::create_dir_all(&base)?;
        let tmp = tempfile::tempdir_in(base)?;
        let input = tmp.path().join("in put.txt");
        std::fs::write(&input, "b\r\na\r\nc\r\n")?;
        let allowed = Allowed::new(sort(), "", BTreeMap::new())?;
        let settings = BTreeMap::new();
        let go = |dir: &str, input: &Path| -> Result<Finished> {
            let dir = tmp.path().join(dir);
            std::fs::create_dir(&dir)?;
            Run {
                allowed: &allowed,
                settings: &settings,
                input: Some(input),
                dir: &dir,
                i: 1,
                n: 1,
                timeout: Duration::from_secs(20),
            }
            .start(&mut || Ok(()))
        };
        let done = go("1", &input)?;
        assert_eq!(std::fs::read_to_string(&done.file)?, "a\r\nb\r\nc\r\n");
        let e = go("2", &tmp.path().join("missing.txt")).unwrap_err();
        assert!(e.to_string().contains("sort.exe"), "{e:#}");
        Ok(())
    }
}
