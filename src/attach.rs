//! Подготовка вложений для модели: картинки (PNG/JPEG — как есть + размер), текст и код
//! (UTF-8 / UTF-16 с BOM, предел 1 МиБ текста), CSV (в таблицу Markdown, первые 200 строк),
//! XLSX (zip + sharedStrings + sheet1, чтение значений офлайн), PDF и прочее — файлом.
//! Вставка из буфера обмена (текст и картинка) — [`from_clipboard`].

use anyhow::{Context, Result, bail, ensure};

/// Предел читаемого текста, байт (1 МиБ).
pub const MAX_TEXT_BYTES: usize = 1 << 20;
/// Сколько первых строк CSV/XLSX попадает в Markdown-таблицу.
pub const MAX_TABLE_ROWS: usize = 200;
/// Предел длины одной ячейки в таблице, символов.
const MAX_CELL_CHARS: usize = 500;

const MIME_XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

/// Готовое к отправке модели вложение.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub name: String,
    pub mime: &'static str,
    /// Текстовое представление для модели (текст/код, Markdown-таблица, описание картинки).
    /// `None` — передавать только `bytes` как файл (PDF, неизвестный тип).
    pub text: Option<String>,
    /// Байты вложения: картинка/файл — как есть; текст — исходные байты.
    pub bytes: Vec<u8>,
}

/// Подготовить вложение по имени файла и байтам.
pub fn prepare(name: &str, bytes: Vec<u8>) -> Result<Prepared> {
    let ext = match name.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => String::new(),
    };
    if is_png(&bytes) || ext == "png" {
        let (w, h) = png_size(&bytes).unwrap_or((0, 0));
        return Ok(Prepared {
            name: name.to_string(),
            mime: "image/png",
            text: Some(crate::i18n::trs(format!(
                "Изображение PNG {}×{} px, {} байт (передано как файл)",
                w,
                h,
                bytes.len()
            ))),
            bytes,
        });
    }
    if is_jpeg(&bytes) || matches!(ext.as_str(), "jpg" | "jpeg") {
        let (w, h) = jpeg_size(&bytes).unwrap_or((0, 0));
        return Ok(Prepared {
            name: name.to_string(),
            mime: "image/jpeg",
            text: Some(crate::i18n::trs(format!(
                "Изображение JPEG {}×{} px, {} байт (передано как файл)",
                w,
                h,
                bytes.len()
            ))),
            bytes,
        });
    }
    if is_pdf(&bytes) || ext == "pdf" {
        return Ok(Prepared {
            name: name.to_string(),
            mime: "application/pdf",
            text: None,
            bytes,
        });
    }
    if is_zip(&bytes) && (ext == "xlsx" || ext == "xlsm") {
        return match xlsx_to_markdown(&bytes) {
            Ok(text) => Ok(Prepared {
                name: name.to_string(),
                mime: MIME_XLSX,
                text: Some(text),
                bytes,
            }),
            Err(_) => Ok(Prepared {
                name: name.to_string(),
                mime: MIME_XLSX,
                text: None,
                bytes,
            }),
        };
    }
    if ext == "csv" || ext == "tsv" {
        let text = decode_text(&bytes).context(crate::i18n::tr("CSV не в UTF-8/UTF-16"))?;
        ensure!(
            bytes.len() <= MAX_TEXT_BYTES,
            "вложение «{name}» больше 1 МиБ ({} байт)",
            bytes.len()
        );
        let delim = if ext == "tsv" {
            '\t'
        } else {
            sniff_delimiter(&text)
        };
        let rows = parse_csv(&text, delim);
        return Ok(Prepared {
            name: name.to_string(),
            mime: "text/csv",
            text: Some(rows_to_markdown(&rows, MAX_TABLE_ROWS)),
            bytes,
        });
    }
    if let Some(text) = decode_text(&bytes) {
        ensure!(
            bytes.len() <= MAX_TEXT_BYTES,
            "текстовое вложение «{name}» больше 1 МиБ ({} байт)",
            bytes.len()
        );
        return Ok(Prepared {
            name: name.to_string(),
            mime: text_mime(&ext),
            text: Some(text),
            bytes,
        });
    }
    Ok(Prepared {
        name: name.to_string(),
        mime: "application/octet-stream",
        text: None,
        bytes,
    })
}

/// Вставка из буфера обмена: сначала картинка (в PNG), затем текст.
/// `Ok(None)` — в буфере нет ни картинки, ни текста.
pub fn from_clipboard() -> Result<Option<Prepared>> {
    let mut cb = arboard::Clipboard::new().context(crate::i18n::tr("буфер обмена недоступен"))?;
    if let Ok(img) = cb.get_image() {
        let w = img.width as u32;
        let h = img.height as u32;
        let png = encode_png_rgba(&img.bytes, w, h)
            .context(crate::i18n::tr("кодирование PNG из буфера обмена"))?;
        return Ok(Some(Prepared {
            name: "clipboard.png".to_string(),
            mime: "image/png",
            text: Some(crate::i18n::trs(format!(
                "Изображение PNG из буфера обмена {}×{} px, {} байт",
                w,
                h,
                png.len()
            ))),
            bytes: png,
        }));
    }
    match cb.get_text() {
        Ok(text) if !text.is_empty() => {
            let p = prepare("clipboard.txt", text.into_bytes())?;
            Ok(Some(p))
        }
        _ => Ok(None),
    }
}

/// RGBA → PNG (для картинки из буфера обмена).
pub(crate) fn encode_png_rgba(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(rgba, w, h, ExtendedColorType::Rgba8)
        .context("PNG encode")?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Определение типа
// ---------------------------------------------------------------------------

fn is_png(b: &[u8]) -> bool {
    b.len() >= 8 && &b[0..8] == b"\x89PNG\r\n\x1a\n"
}
fn is_jpeg(b: &[u8]) -> bool {
    b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF
}
fn is_pdf(b: &[u8]) -> bool {
    b.len() >= 5 && &b[0..5] == b"%PDF-"
}
fn is_zip(b: &[u8]) -> bool {
    b.len() >= 4 && &b[0..4] == b"PK\x03\x04"
}

/// Ширина×высота из IHDR (смещение 16 после сигнатуры и длины/типа chunk).
fn png_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() >= 24 && &b[12..16] == b"IHDR" {
        let w = u32::from_be_bytes(b[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(b[20..24].try_into().ok()?);
        Some((w, h))
    } else {
        None
    }
}

/// Ширина×высота из SOF-маркера JPEG.
fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    if !is_jpeg(b) {
        return None;
    }
    let mut i = 2;
    while i + 9 <= b.len() {
        if b[i] != 0xFF {
            i += 1;
            continue;
        }
        let m = b[i + 1];
        if m == 0xD8 || m == 0x01 || (0xD0..=0xD7).contains(&m) {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
            let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
            let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
            return Some((w, h));
        }
        if len < 2 {
            return None;
        }
        i += 2 + len;
    }
    None
}

fn text_mime(ext: &str) -> &'static str {
    match ext {
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "json" => "application/json",
        "csv" => "text/csv",
        "log" => "text/plain",
        _ => "text/plain",
    }
}

/// Декодирование текста: UTF-8, либо UTF-16 с BOM (LE/BE).
fn decode_text(bytes: &[u8]) -> Option<String> {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    std::str::from_utf8(bytes).ok().map(str::to_string)
}

// ---------------------------------------------------------------------------
// CSV → Markdown-таблица
// ---------------------------------------------------------------------------

fn sniff_delimiter(text: &str) -> char {
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut best = ',';
    let mut best_n = 0;
    for d in [',', ';', '\t'] {
        let n = first.chars().filter(|&c| c == d).count();
        if n > best_n {
            best = d;
            best_n = n;
        }
    }
    best
}

/// Разбор CSV (кавычки `"..."` с `""`, разделитель и переводы строк внутри кавычек).
fn parse_csv(text: &str, delim: char) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cell.push(c);
            }
        } else if c == '"' && cell.is_empty() {
            in_quotes = true;
        } else if c == delim {
            row.push(std::mem::take(&mut cell));
        } else if c == '\n' {
            row.push(std::mem::take(&mut cell));
            if !(row.len() == 1 && row[0].is_empty()) {
                rows.push(std::mem::take(&mut row));
            }
        } else if c == '\r' {
            // игнорируем
        } else {
            cell.push(c);
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

fn rows_to_markdown(rows: &[Vec<String>], max_rows: usize) -> String {
    let mut out = String::new();
    let take = rows.len().min(max_rows);
    for (i, row) in rows.iter().take(take).enumerate() {
        let cells: Vec<String> = row
            .iter()
            .map(|c| {
                let c: String = c.chars().take(MAX_CELL_CHARS).collect();
                c.replace('|', "\\|").replace('\n', " ").replace('\r', "")
            })
            .collect();
        out.push_str("| ");
        out.push_str(&cells.join(" | "));
        out.push_str(" |\n");
        if i == 0 {
            out.push('|');
            for _ in row {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    if rows.len() > max_rows {
        out.push_str(&crate::i18n::trs(format!(
            "… всего строк: {}\n",
            rows.len()
        )));
    }
    out
}

// ---------------------------------------------------------------------------
// XLSX (zip + sharedStrings + sheet1), только чтение значений
// ---------------------------------------------------------------------------

/// Прочитать zip-архив (store/deflate) в карту имя → содержимое.
fn zip_entries(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    ensure!(is_zip(bytes), "не zip");
    // End of Central Directory: ищем сигнатуру с конца.
    let sig = b"PK\x05\x06";
    let mut eocd = None;
    let start = bytes.len().saturating_sub(65_557);
    for i in (start..=bytes.len() - 4).rev() {
        if &bytes[i..i + 4] == sig {
            eocd = Some(i);
            break;
        }
    }
    let eocd = eocd.context(crate::i18n::tr("нет End of Central Directory"))?;
    ensure!(bytes.len() >= eocd + 22, "EOCD обрезан");
    let count = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]) as usize;
    let cd_off = u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
    let mut out = Vec::with_capacity(count);
    let mut p = cd_off;
    for _ in 0..count {
        ensure!(
            p + 46 <= bytes.len() && &bytes[p..p + 4] == b"PK\x01\x02",
            "битая central directory"
        );
        let method = u16::from_le_bytes([bytes[p + 10], bytes[p + 11]]);
        let csize = u32::from_le_bytes(bytes[p + 20..p + 24].try_into().unwrap()) as usize;
        let uncomp = u32::from_le_bytes(bytes[p + 24..p + 28].try_into().unwrap()) as usize;
        let nlen = u16::from_le_bytes([bytes[p + 28], bytes[p + 29]]) as usize;
        let elen = u16::from_le_bytes([bytes[p + 30], bytes[p + 31]]) as usize;
        let clen = u16::from_le_bytes([bytes[p + 32], bytes[p + 33]]) as usize;
        let local = u32::from_le_bytes(bytes[p + 42..p + 46].try_into().unwrap()) as usize;
        ensure!(
            p + 46 + nlen <= bytes.len(),
            "битая central directory (имя)"
        );
        let name = String::from_utf8_lossy(&bytes[p + 46..p + 46 + nlen]).to_string();
        p += 46 + nlen + elen + clen;
        // Локальный заголовок: там свои длины имени/extra.
        ensure!(
            local + 30 <= bytes.len() && &bytes[local..local + 4] == b"PK\x03\x04",
            "битой local header"
        );
        let lnlen = u16::from_le_bytes([bytes[local + 26], bytes[local + 27]]) as usize;
        let lelen = u16::from_le_bytes([bytes[local + 28], bytes[local + 29]]) as usize;
        let data_start = local + 30 + lnlen + lelen;
        ensure!(
            data_start + csize <= bytes.len(),
            "данные zip за пределами файла"
        );
        let raw = &bytes[data_start..data_start + csize];
        let data = match method {
            0 => raw.to_vec(),
            8 => miniz_oxide::inflate::decompress_to_vec_with_limit(raw, uncomp)
                .map_err(|e| anyhow::anyhow!("inflate zip entry: {e:?}"))?,
            m => bail!("метод сжатия zip {m} не поддержан"),
        };
        out.push((name, data));
    }
    Ok(out)
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find(';');
        match end {
            Some(e) => {
                let ent = &tail[1..e];
                let rep: String = match ent {
                    "amp" => "&".to_string(),
                    "lt" => "<".to_string(),
                    "gt" => ">".to_string(),
                    "quot" => "\"".to_string(),
                    "apos" => "'".to_string(),
                    _ => {
                        if let Some(num) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
                        {
                            u32::from_str_radix(num, 16)
                                .ok()
                                .and_then(char::from_u32)
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| tail[..=e].to_string())
                        } else if let Some(num) = ent.strip_prefix('#') {
                            num.parse::<u32>()
                                .ok()
                                .and_then(char::from_u32)
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| tail[..=e].to_string())
                        } else {
                            tail[..=e].to_string()
                        }
                    }
                };
                out.push_str(&rep);
                rest = &tail[e + 1..];
            }
            None => {
                out.push_str(tail);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Inner-содержимое всех блоков `<tag ...>...</tag>` (без вложенных одноимённых тегов).
fn xml_blocks<'a>(xml: &'a str, tag: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut rest = xml;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        // граница тега: пробел, '>' или '/'
        let c = after.chars().next();
        if !matches!(c, Some(' ') | Some('>') | Some('/') | None) {
            rest = after;
            continue;
        }
        let body_start = match after.find('>') {
            Some(g) => i + open.len() + g + 1,
            None => break,
        };
        match rest[body_start..].find(&close) {
            Some(e) => {
                out.push(&rest[body_start..body_start + e]);
                rest = &rest[body_start + e + close.len()..];
            }
            None => break,
        }
    }
    out
}

/// Значение атрибута в открывающем теге.
fn xml_attr(open_tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let i = open_tag.find(&key)? + key.len();
    let rest = &open_tag[i..];
    let e = rest.find('"')?;
    Some(rest[..e].to_string())
}

fn parse_shared_strings(xml: &str) -> Vec<String> {
    xml_blocks(xml, "si")
        .iter()
        .map(|si| {
            let mut s = String::new();
            for t in xml_blocks(si, "t") {
                s.push_str(&xml_unescape(t));
            }
            s
        })
        .collect()
}

/// Колонка из референса ячейки ("B3" → 1).
fn col_index(cell_ref: &str) -> usize {
    let mut n = 0usize;
    for c in cell_ref.chars() {
        if c.is_ascii_alphabetic() {
            n = n * 26 + (c.to_ascii_uppercase() as usize - 'A' as usize + 1);
        } else {
            break;
        }
    }
    n.saturating_sub(1)
}

fn parse_sheet(xml: &str, shared: &[String]) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for row_xml in xml_blocks(xml, "row") {
        let mut cells: Vec<(usize, String)> = Vec::new();
        let mut rest = row_xml;
        while let Some(i) = rest.find("<c") {
            let after = &rest[i + 2..];
            match after.chars().next() {
                Some(' ') | Some('>') | Some('/') => {}
                _ => {
                    rest = after;
                    continue;
                }
            }
            let g = match after.find('>') {
                Some(g) => g,
                None => break,
            };
            let open_tag = &rest[i..i + 2 + g + 1];
            let inner_start = i + 2 + g + 1;
            if open_tag.ends_with("/>") {
                rest = &rest[inner_start..];
                continue;
            }
            let (inner, next) = match rest[inner_start..].find("</c>") {
                Some(e) => (
                    &rest[inner_start..inner_start + e],
                    &rest[inner_start + e + 4..],
                ),
                None => break,
            };
            let r = xml_attr(open_tag, "r").unwrap_or_default();
            let t = xml_attr(open_tag, "t").unwrap_or_default();
            let val = match t.as_str() {
                "s" => xml_blocks(inner, "v")
                    .first()
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .and_then(|i| shared.get(i).cloned())
                    .unwrap_or_default(),
                "inlineStr" => xml_blocks(inner, "is")
                    .first()
                    .map(|is| {
                        xml_blocks(is, "t")
                            .iter()
                            .map(|t| xml_unescape(t))
                            .collect::<String>()
                    })
                    .unwrap_or_default(),
                _ => xml_blocks(inner, "v")
                    .first()
                    .map(|v| xml_unescape(v.trim()))
                    .unwrap_or_default(),
            };
            cells.push((col_index(&r), val));
            rest = next;
        }
        if cells.is_empty() {
            continue;
        }
        let width = cells.iter().map(|(i, _)| i + 1).max().unwrap_or(0);
        let mut row = vec![String::new(); width];
        for (i, v) in cells {
            row[i] = v;
        }
        rows.push(row);
    }
    rows
}

fn xlsx_to_markdown(bytes: &[u8]) -> Result<String> {
    let entries = zip_entries(bytes).context(crate::i18n::tr("чтение xlsx (zip)"))?;
    let get = |name: &str| {
        entries
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, d)| d.clone())
    };
    let shared_xml = get("xl/sharedStrings.xml").unwrap_or_default();
    let shared = parse_shared_strings(&String::from_utf8_lossy(&shared_xml));
    let sheet_name = entries
        .iter()
        .find(|(n, _)| n == "xl/worksheets/sheet1.xml")
        .map(|(n, _)| n.clone())
        .or_else(|| {
            entries
                .iter()
                .find(|(n, _)| n.starts_with("xl/worksheets/") && n.ends_with(".xml"))
                .map(|(n, _)| n.clone())
        })
        .context(crate::i18n::tr("в xlsx нет листа"))?;
    let sheet_xml = get(&sheet_name).context(crate::i18n::tr("чтение листа"))?;
    let sheet_xml = String::from_utf8_lossy(&sheet_xml).to_string();
    let rows = parse_sheet(&sheet_xml, &shared);
    ensure!(!rows.is_empty(), "лист пуст");
    Ok(rows_to_markdown(&rows, MAX_TABLE_ROWS))
}
