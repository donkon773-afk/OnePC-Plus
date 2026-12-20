//! Interface language: Russian (source text), English, Ukrainian.
//!
//! Source strings stay Russian. `tr` translates a literal, `trs` translates a
//! finished `format!` result by matching it against catalog templates
//! (`{}` = any text), translating the inserted values too. Until `init` is
//! called the language is Russian, so tests see the original text.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Ru = 0,
    En = 1,
    Uk = 2,
}

impl Lang {
    pub const ALL: [Lang; 3] = [Lang::En, Lang::Uk, Lang::Ru];

    /// Name of the language in that language, for the switcher.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Uk => "Українська",
            Lang::Ru => "Русский",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Uk => "uk",
            Lang::Ru => "ru",
        }
    }

    fn from_code(code: &str) -> Option<Lang> {
        match code.trim() {
            "en" => Some(Lang::En),
            "uk" => Some(Lang::Uk),
            "ru" => Some(Lang::Ru),
            _ => None,
        }
    }
}

static LANG: AtomicU8 = AtomicU8::new(Lang::Ru as u8);

pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::En,
        2 => Lang::Uk,
        _ => Lang::Ru,
    }
}

fn settings_path() -> Option<std::path::PathBuf> {
    Some(
        std::env::current_exe()
            .ok()?
            .with_file_name("profiles-plus")
            .join("language.txt"),
    )
}

/// Saved choice, otherwise the Windows display language (uk, ru, else English).
pub fn init() {
    let saved = settings_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| Lang::from_code(&s));
    LANG.store(saved.unwrap_or_else(system_lang) as u8, Ordering::Relaxed);
}

/// Switch now and remember the choice for the next start.
pub fn set(lang: Lang) {
    LANG.store(lang as u8, Ordering::Relaxed);
    if let Some(p) = settings_path() {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, lang.code());
    }
    if let Ok(mut cache) = cache().lock() {
        cache.clear();
    }
}

/// Language switcher for a header bar.
pub fn picker(ui: &mut eframe::egui::Ui) {
    let current = lang();
    eframe::egui::ComboBox::from_id_salt("ui_language")
        .selected_text(current.native_name())
        .width(110.)
        .show_ui(ui, |ui| {
            for l in Lang::ALL {
                if ui.selectable_label(l == current, l.native_name()).clicked() && l != current {
                    set(l);
                }
            }
        });
}

#[cfg(windows)]
fn system_lang() -> Lang {
    // Primary language id: 0x22 Ukrainian, 0x19 Russian.
    let id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() } & 0x3ff;
    match id {
        0x22 => Lang::Uk,
        0x19 => Lang::Ru,
        _ => Lang::En,
    }
}

#[cfg(not(windows))]
fn system_lang() -> Lang {
    Lang::En
}

struct Entry {
    en: &'static str,
    uk: &'static str,
}

struct Template {
    /// literal pieces between `{}` placeholders (len = placeholders + 1)
    parts: Vec<String>,
    en: Vec<String>,
    uk: Vec<String>,
    /// order of placeholders in the translation (`{1}`, `{2}` or plain `{}`)
    en_order: Vec<usize>,
    uk_order: Vec<usize>,
}

struct Catalog {
    plain: HashMap<&'static str, Entry>,
    templates: Vec<Template>,
}

#[derive(serde::Deserialize)]
struct Raw {
    ru: String,
    #[serde(default)]
    en: String,
    #[serde(default)]
    uk: String,
    #[serde(default)]
    kind: String,
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Split a template on `{}` / `{N}` placeholders, turning `{{` `}}` into braces.
fn split_template(t: &str) -> (Vec<String>, Vec<usize>) {
    let mut parts = vec![String::new()];
    let mut order = Vec::new();
    let mut it = t.chars().peekable();
    let mut next = 0usize;
    while let Some(c) = it.next() {
        match c {
            '{' if it.peek() == Some(&'{') => {
                it.next();
                parts.last_mut().unwrap().push('{');
            }
            '}' if it.peek() == Some(&'}') => {
                it.next();
                parts.last_mut().unwrap().push('}');
            }
            '{' => {
                let mut inner = String::new();
                for d in it.by_ref() {
                    if d == '}' {
                        break;
                    }
                    inner.push(d);
                }
                let idx = inner
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1)
                    .map(|n| n - 1);
                order.push(idx.unwrap_or(next));
                next += 1;
                parts.push(String::new());
            }
            _ => parts.last_mut().unwrap().push(c),
        }
    }
    (parts, order)
}

fn catalog() -> &'static Catalog {
    static CAT: OnceLock<Catalog> = OnceLock::new();
    CAT.get_or_init(|| {
        let raw: Vec<Raw> =
            serde_json::from_str(include_str!("i18n/catalog.json")).unwrap_or_default();
        let mut plain = HashMap::new();
        let mut templates = Vec::new();
        for r in raw {
            if r.kind == "template" && r.ru.contains("{}") {
                let (parts, _) = split_template(&r.ru);
                let fill = |t: &str| {
                    if t.is_empty() {
                        split_template(&r.ru)
                    } else {
                        split_template(t)
                    }
                };
                let (en, en_order) = fill(&r.en);
                let (uk, uk_order) = fill(&r.uk);
                // a translation must keep the same number of placeholders
                if en.len() != parts.len() || uk.len() != parts.len() {
                    continue;
                }
                templates.push(Template {
                    parts,
                    en,
                    uk,
                    en_order,
                    uk_order,
                });
            } else {
                let unbrace = |s: &str| s.replace("{{", "{").replace("}}", "}");
                let ru = if r.kind == "template" {
                    unbrace(&r.ru)
                } else {
                    r.ru.clone()
                };
                let en = if r.en.is_empty() {
                    ru.clone()
                } else if r.kind == "template" {
                    unbrace(&r.en)
                } else {
                    r.en
                };
                let uk = if r.uk.is_empty() {
                    ru.clone()
                } else if r.kind == "template" {
                    unbrace(&r.uk)
                } else {
                    r.uk
                };
                plain.insert(
                    leak(ru),
                    Entry {
                        en: leak(en),
                        uk: leak(uk),
                    },
                );
            }
        }
        // longer literal text first: more specific templates win
        templates
            .sort_by_key(|t| std::cmp::Reverse(t.parts.iter().map(|p| p.len()).sum::<usize>()));
        Catalog { plain, templates }
    })
}

fn cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Does `hay` contain `ru` in any interface language? For checks on messages
/// that may come from another PC (or an earlier run) in a different language.
pub fn contains_any(hay: &str, ru: &'static str) -> bool {
    if hay.contains(ru) {
        return true;
    }
    match catalog().plain.get(ru) {
        Some(e) => (!e.en.is_empty() && hay.contains(e.en)) || (!e.uk.is_empty() && hay.contains(e.uk)),
        None => false,
    }
}

/// Translate a string literal.
pub fn tr(ru: &'static str) -> &'static str {
    match lang() {
        Lang::Ru => ru,
        l => match catalog().plain.get(ru) {
            Some(e) if l == Lang::En => e.en,
            Some(e) => e.uk,
            None => ru,
        },
    }
}

/// Translate a finished message (a `format!` result, an error text, a status line).
pub fn trs(s: impl Into<String>) -> String {
    let s = s.into();
    let l = lang();
    if l == Lang::Ru || s.is_empty() || !has_cyrillic(&s) {
        return s;
    }
    if let Ok(cache) = cache().lock() {
        if let Some(hit) = cache.get(&s) {
            return hit.clone();
        }
    }
    let out = translate(&s, l, 0);
    if let Ok(mut cache) = cache().lock() {
        if cache.len() > 4096 {
            cache.clear();
        }
        cache.insert(s, out.clone());
    }
    out
}

fn has_cyrillic(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{0400}'..='\u{04FF}'))
}

fn translate(s: &str, l: Lang, depth: u8) -> String {
    if !has_cyrillic(s) || depth > 4 {
        return s.to_string();
    }
    let cat = catalog();
    if let Some(e) = cat.plain.get(s) {
        return if l == Lang::En { e.en } else { e.uk }.to_string();
    }
    for t in &cat.templates {
        if let Some(caps) = match_template(&t.parts, s) {
            let (out_parts, order) = if l == Lang::En {
                (&t.en, &t.en_order)
            } else {
                (&t.uk, &t.uk_order)
            };
            let mut out = out_parts[0].clone();
            for (i, part) in out_parts[1..].iter().enumerate() {
                let cap = order
                    .get(i)
                    .and_then(|&k| caps.get(k))
                    .copied()
                    .unwrap_or("");
                out.push_str(&translate(cap, l, depth + 1));
                out.push_str(part);
            }
            return out;
        }
    }
    // Composite messages: translate each piece around common separators.
    for sep in ["\n", " · ", ": ", " — ", "; ", ". "] {
        if s.contains(sep) {
            let pieces: Vec<String> = s.split(sep).map(|p| translate(p, l, depth + 1)).collect();
            let joined = pieces.join(sep);
            if joined != s {
                return joined;
            }
        }
    }
    // trailing punctuation or surrounding spaces
    let trimmed = s.trim_end_matches(['.', '…', ':', ' ', '!']);
    if trimmed.len() != s.len() && !trimmed.is_empty() {
        if let Some(e) = cat.plain.get(trimmed) {
            let tail = &s[trimmed.len()..];
            return format!("{}{tail}", if l == Lang::En { e.en } else { e.uk });
        }
    }
    s.to_string()
}

/// Match `s` against literal parts with lazy wildcards between them.
fn match_template<'a>(parts: &[String], s: &'a str) -> Option<Vec<&'a str>> {
    let first = parts.first()?;
    let rest = s.strip_prefix(first.as_str())?;
    let mut caps = Vec::with_capacity(parts.len() - 1);
    if go(&parts[1..], rest, &mut caps) {
        Some(caps)
    } else {
        None
    }
}

fn go<'a>(parts: &[String], s: &'a str, caps: &mut Vec<&'a str>) -> bool {
    let Some((lit, more)) = parts.split_first() else {
        return s.is_empty();
    };
    if more.is_empty() {
        // last literal must be the suffix
        if let Some(cap) = s.strip_suffix(lit.as_str()) {
            caps.push(cap);
            return true;
        }
        return false;
    }
    if lit.is_empty() {
        // two placeholders in a row: give the first one nothing extra to keep it simple
        caps.push("");
        return go(more, s, caps);
    }
    let mut from = 0;
    while let Some(pos) = s[from..].find(lit.as_str()) {
        let at = from + pos;
        caps.push(&s[..at]);
        if go(more, &s[at + lit.len()..], caps) {
            return true;
        }
        caps.pop();
        from = at + s[at..].chars().next().map_or(1, |c| c.len_utf8());
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_matching_and_order() {
        let (parts, _) = split_template("Скопировано {} из {}");
        let caps = match_template(&parts, "Скопировано 3 из 10").unwrap();
        assert_eq!(caps, vec!["3", "10"]);
        let (_, order) = split_template("{2} of {1} copied");
        assert_eq!(order, vec![1, 0]);
        assert!(match_template(&parts, "Другое").is_none());
    }

    /// Every catalog entry must come back translated through the real lookup.
    #[test]
    fn whole_catalog_translates() {
        let raw: Vec<Raw> = serde_json::from_str(include_str!("i18n/catalog.json")).unwrap();
        let mut misses = Vec::new();
        for r in &raw {
            for (l, want) in [(Lang::En, &r.en), (Lang::Uk, &r.uk)] {
                if r.kind == "template" && r.ru.contains("{}") {
                    // fill placeholders with distinct ASCII values
                    let (parts, _) = split_template(&r.ru);
                    let mut sample = parts[0].clone();
                    for (i, p) in parts[1..].iter().enumerate() {
                        sample.push_str(&format!("V{i}"));
                        sample.push_str(p);
                    }
                    let (wparts, order) = split_template(want);
                    let mut expect = wparts[0].clone();
                    for (i, p) in wparts[1..].iter().enumerate() {
                        expect.push_str(&format!("V{}", order[i]));
                        expect.push_str(p);
                    }
                    let got = translate(&sample, l, 0);
                    // another, more specific template may legitimately win; only flag untranslated text
                    if got == sample && expect != sample {
                        misses.push(format!("{:?}: {sample}", l));
                    }
                } else {
                    let ru = if r.kind == "template" {
                        r.ru.replace("{{", "{").replace("}}", "}")
                    } else {
                        r.ru.clone()
                    };
                    let want = if r.kind == "template" {
                        want.replace("{{", "{").replace("}}", "}")
                    } else {
                        want.clone()
                    };
                    let got = translate(&ru, l, 0);
                    if got != want {
                        misses.push(format!("{:?}: {ru} -> {got}", l));
                    }
                }
            }
        }
        assert!(
            misses.is_empty(),
            "{} untranslated:\n{}",
            misses.len(),
            misses[..misses.len().min(15)].join("\n")
        );
    }

    #[test]
    fn russian_is_default() {
        assert_eq!(tr("Готово"), "Готово");
        assert_eq!(trs("Ошибка · что-то"), "Ошибка · что-то");
    }
}
