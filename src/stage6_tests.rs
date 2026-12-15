//! Тесты этапа 6 (часть Mistral): голосовой ввод (voice) и вложения (attach).
//! Живой микрофон и облачные API здесь не запускаются — см. #[ignore]-тест voice_live_mic.

use crate::{
    attach::{self, MAX_TEXT_BYTES},
    voice::{self, Transcriber},
};
use anyhow::Result;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

fn sample_wav(pcm_bytes: usize) -> Vec<u8> {
    let mut w = voice::wav_header(pcm_bytes).to_vec();
    w.extend(std::iter::repeat_n(0xAB, pcm_bytes));
    w
}

// ---------------------------------------------------------------------------
// WAV-заголовок
// ---------------------------------------------------------------------------

#[test]
fn wav_header_fields() {
    let h = voice::wav_header(32_000);
    assert_eq!(&h[0..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 36 + 32_000);
    assert_eq!(&h[8..12], b"WAVE");
    assert_eq!(&h[12..16], b"fmt ");
    assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 16);
    assert_eq!(u16::from_le_bytes(h[20..22].try_into().unwrap()), 1, "PCM");
    assert_eq!(u16::from_le_bytes(h[22..24].try_into().unwrap()), 1, "моно");
    assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16_000);
    assert_eq!(
        u32::from_le_bytes(h[28..32].try_into().unwrap()),
        32_000,
        "байт/сек"
    );
    assert_eq!(
        u16::from_le_bytes(h[32..34].try_into().unwrap()),
        2,
        "выравнивание"
    );
    assert_eq!(u16::from_le_bytes(h[34..36].try_into().unwrap()), 16, "бит");
    assert_eq!(&h[36..40], b"data");
    assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 32_000);
}

// ---------------------------------------------------------------------------
// Поддельный whisper-сервер на 127.0.0.1
// ---------------------------------------------------------------------------

enum Resp {
    Json,
    Chunked,
    Error500,
}

/// Поднять сервер на 127.0.0.1:0, вернуть порт и захваченный сырой запрос.
fn spawn_fake_whisper(resp: Resp) -> (u16, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let cap = Arc::clone(&captured);
    thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 65_536];
        let header_end = loop {
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
            let n = s.read(&mut chunk).unwrap();
            assert!(n > 0, "запрос оборван до конца заголовков");
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let cl: usize = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse().ok())
            })
            .unwrap_or(0);
        let mut body = buf.split_off(header_end);
        while body.len() < cl {
            let n = s.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        let mut all = buf[..header_end].to_vec();
        all.extend_from_slice(&body);
        *cap.lock().unwrap() = all;
        let payload = "{\"text\":\"привет, мир\"}".as_bytes();
        let response = match resp {
            Resp::Json => format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            )
            .into_bytes(),
            Resp::Chunked => {
                let mut r = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                r.extend_from_slice(format!("{:x}\r\n", payload.len()).as_bytes());
                r.extend_from_slice(payload);
                r.extend_from_slice(b"\r\n0\r\n\r\n");
                r
            }
            Resp::Error500 => b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 11\r\nConnection: close\r\n\r\nbad request"
                .to_vec(),
        };
        let mut response = response;
        if matches!(resp, Resp::Json) {
            response.extend_from_slice(payload);
        }
        s.write_all(&response).unwrap();
        let _ = s.flush();
    });
    (port, captured)
}

#[test]
fn transcribe_via_fake_whisper_server() -> Result<()> {
    let wav = sample_wav(3200);
    // base с префиксом пути, как у OpenAI (/v1)
    let (port, captured) = spawn_fake_whisper(Resp::Json);
    let how = Transcriber::Api {
        base: format!("http://127.0.0.1:{port}/v1"),
        model: "whisper-1".to_string(),
        key: Some("test-key-123".to_string()),
    };
    let text = voice::transcribe(&wav, &how)?;
    assert_eq!(text, "привет, мир");
    let req = captured.lock().unwrap().clone();
    let req_str = String::from_utf8_lossy(&req);
    assert!(
        req_str.contains("POST /v1/audio/transcriptions HTTP/1.1"),
        "путь запроса"
    );
    assert!(
        req_str.contains("multipart/form-data; boundary="),
        "multipart"
    );
    assert!(
        req_str.contains("name=\"file\"; filename=\"audio.wav\""),
        "поле file"
    );
    assert!(req_str.contains("name=\"model\""), "поле model");
    assert!(req_str.contains("whisper-1"), "значение model");
    assert!(
        req_str.contains("Authorization: Bearer test-key-123"),
        "ключ в заголовке"
    );
    assert!(req.windows(4).any(|w| w == b"RIFF"), "WAV в теле запроса");
    Ok(())
}

#[test]
fn transcribe_chunked_response() -> Result<()> {
    let wav = sample_wav(100);
    let (port, _) = spawn_fake_whisper(Resp::Chunked);
    let how = Transcriber::Api {
        base: format!("http://127.0.0.1:{port}"),
        model: "whisper-1".to_string(),
        key: None,
    };
    let text = voice::transcribe(&wav, &how)?;
    assert_eq!(text, "привет, мир");
    Ok(())
}

#[test]
fn transcribe_error_does_not_leak_key() -> Result<()> {
    let wav = sample_wav(100);
    let (port, _) = spawn_fake_whisper(Resp::Error500);
    let how = Transcriber::Api {
        base: format!("http://127.0.0.1:{port}"),
        model: "whisper-1".to_string(),
        key: Some("test-key-123".to_string()),
    };
    let err = voice::transcribe(&wav, &how).unwrap_err();
    let msg = format!("{err}");
    let dbg = format!("{err:?}");
    assert!(msg.contains("500"), "в ошибке есть статус: {msg}");
    assert!(
        !msg.contains("test-key-123"),
        "ключ не в сообщении об ошибке"
    );
    assert!(
        !dbg.contains("test-key-123"),
        "ключ не в debug-формате ошибки"
    );
    let how_dbg = format!("{how:?}");
    assert!(
        !how_dbg.contains("test-key-123"),
        "ключ не в Debug Transcriber"
    );
    Ok(())
}

#[test]
fn endpoint_parsing() -> Result<()> {
    let e = voice::endpoint("http://127.0.0.1:9000/v1/")?;
    assert!(!e.tls && e.host == "127.0.0.1" && e.port == 9000 && e.prefix == "/v1");
    let e = voice::endpoint("https://api.openai.com")?;
    assert!(e.tls && e.port == 443 && e.prefix.is_empty());
    assert!(voice::endpoint("api.openai.com").is_err());
    Ok(())
}

// ---------------------------------------------------------------------------
// Вложения
// ---------------------------------------------------------------------------

#[test]
fn attach_text_utf8() -> Result<()> {
    let p = attach::prepare("note.md", "Привет, **мир**!".as_bytes().to_vec())?;
    assert_eq!(p.mime, "text/markdown");
    assert_eq!(p.text.as_deref(), Some("Привет, **мир**!"));
    assert_eq!(p.bytes, "Привет, **мир**!".as_bytes());
    Ok(())
}

#[test]
fn attach_text_utf16_bom() -> Result<()> {
    let s = "текст в юникоде";
    let mut le = vec![0xFF, 0xFE];
    le.extend(s.encode_utf16().flat_map(|u| u.to_le_bytes()));
    let p = attach::prepare("a.txt", le)?;
    assert_eq!(p.mime, "text/plain");
    assert_eq!(p.text.as_deref(), Some(s));
    let mut be = vec![0xFE, 0xFF];
    be.extend(s.encode_utf16().flat_map(|u| u.to_be_bytes()));
    let p = attach::prepare("b.txt", be)?;
    assert_eq!(p.text.as_deref(), Some(s));
    Ok(())
}

#[test]
fn attach_csv_to_markdown() -> Result<()> {
    let mut csv = String::from("Имя;Значение\n\"Иван;Иванов\";42\n");
    for i in 0..300 {
        csv.push_str(&format!("row{i};{i}\n"));
    }
    let p = attach::prepare("data.csv", csv.into_bytes())?;
    assert_eq!(p.mime, "text/csv");
    let t = p.text.expect("csv должен дать таблицу");
    assert!(t.contains("| Имя | Значение |"), "заголовок: {t}");
    assert!(t.contains("| --- | --- |"), "разделитель: {t}");
    assert!(t.contains("Иван;Иванов"), "значение в кавычках: {t}");
    // 200 строк таблицы: заголовок + кавычочная + row0..row197
    assert!(t.contains("row197"), "200-я строка на месте");
    assert!(!t.contains("row198"), "201-я строка обрезана");
    assert!(
        t.contains("всего строк: 302"),
        "примечание о числе строк: {t}"
    );
    Ok(())
}

#[test]
fn attach_csv_quoted_newline_and_comma() -> Result<()> {
    let p = attach::prepare("x.csv", "\"a\nb, c\";2\nplain;3\n".as_bytes().to_vec())?;
    let t = p.text.unwrap();
    assert!(
        t.contains("a b, c"),
        "перевод строки внутри кавычек заменён пробелом: {t}"
    );
    Ok(())
}

// --- минимальный zip-writer для тестового xlsx ---

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        table[i as usize] = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

fn zip_write(entries: &[(&str, &str, u16)]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data, method) in entries {
        let data = data.as_bytes();
        let off = out.len() as u32;
        let crc = crc32(data);
        let stored: Vec<u8> = if *method == 8 {
            miniz_oxide::deflate::compress_to_vec(data, 6)
        } else {
            data.to_vec()
        };
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&stored);
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn make_xlsx() -> Vec<u8> {
    let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#;
    // sharedStrings намеренно сжат deflate (метод 8), чтобы проверить inflate-путь
    let shared = r#"<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3"><si><t>Имя</t></si><si><t>Значение</t></si><si><t>Привет &amp; пока</t></si></sst>"#;
    let sheet = r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row><row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>42</v></c></row><row r="3"><c r="A3" t="inlineStr"><is><t>inline ячейка</t></is></c><c r="B3" t="b"><v>1</v></c></row></sheetData></worksheet>"#;
    zip_write(&[
        ("[Content_Types].xml", content_types, 0),
        ("xl/sharedStrings.xml", shared, 8),
        ("xl/worksheets/sheet1.xml", sheet, 0),
    ])
}

#[test]
fn attach_xlsx_to_markdown() -> Result<()> {
    let p = attach::prepare("book.xlsx", make_xlsx())?;
    assert_eq!(
        p.mime,
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    );
    let t = p.text.expect("xlsx должен дать таблицу");
    assert!(t.contains("| Имя | Значение |"), "заголовок: {t}");
    assert!(t.contains("Привет & пока"), "sharedStrings + entity: {t}");
    assert!(t.contains("42"), "числовая ячейка: {t}");
    assert!(t.contains("inline ячейка"), "inlineStr: {t}");
    Ok(())
}

#[test]
fn attach_text_size_limit() {
    let big = vec![b'a'; MAX_TEXT_BYTES + 1];
    let err = attach::prepare("big.txt", big).unwrap_err();
    assert!(err.to_string().contains("1 МиБ"), "сообщение: {err}");
    let ok = attach::prepare("ok.txt", vec![b'a'; MAX_TEXT_BYTES]).unwrap();
    assert!(ok.text.is_some());
}

#[test]
fn attach_unknown_type() -> Result<()> {
    let bytes = vec![0x00, 0x9F, 0x92, 0x96, 0x00];
    let p = attach::prepare("blob.bin", bytes.clone())?;
    assert_eq!(p.mime, "application/octet-stream");
    assert!(p.text.is_none());
    assert_eq!(p.bytes, bytes);
    Ok(())
}

#[test]
fn attach_png_and_jpeg() -> Result<()> {
    // минимальный PNG: сигнатура + IHDR с размерами
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&640u32.to_be_bytes());
    png.extend_from_slice(&480u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]);
    let p = attach::prepare("pic.png", png)?;
    assert_eq!(p.mime, "image/png");
    assert!(
        p.text.as_deref().unwrap().contains("640×480"),
        "размер: {p:?}"
    );
    // минимальный JPEG: SOI + SOF0
    let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xC0];
    jpg.extend_from_slice(&17u16.to_be_bytes());
    jpg.push(8);
    jpg.extend_from_slice(&1080u16.to_be_bytes());
    jpg.extend_from_slice(&1920u16.to_be_bytes());
    let p = attach::prepare("photo.jpg", jpg)?;
    assert_eq!(p.mime, "image/jpeg");
    assert!(
        p.text.as_deref().unwrap().contains("1920×1080"),
        "размер: {p:?}"
    );
    Ok(())
}

#[test]
fn attach_pdf_passthrough() -> Result<()> {
    let pdf = b"%PDF-1.7 fake body".to_vec();
    let p = attach::prepare("doc.pdf", pdf.clone())?;
    assert_eq!(p.mime, "application/pdf");
    assert!(p.text.is_none());
    assert_eq!(p.bytes, pdf);
    Ok(())
}

#[test]
fn png_encode_roundtrip_header() -> Result<()> {
    let rgba = vec![255u8; 2 * 3 * 4];
    let png = attach::encode_png_rgba(&rgba, 2, 3)?;
    assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(&png[12..16], b"IHDR");
    assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 2);
    assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 3);
    Ok(())
}

// ---------------------------------------------------------------------------
// Живой микрофон — только вручную владельцем:
//   cargo test --offline --target-dir F:\onepc-build\stage6m voice_live_mic -- --ignored --nocapture
//   Распознавание через локальный whisper-сервер задаётся переменными среды:
//   ONECPC_WHISPER_BASE=http://127.0.0.1:8000  ONECPC_WHISPER_MODEL=whisper-1  ONECPC_WHISPER_KEY=...
// ---------------------------------------------------------------------------

#[test]
#[ignore = "живой микрофон — запускать вручную владельцу"]
fn voice_live_mic() -> Result<()> {
    let rec = voice::start()?;
    thread::sleep(Duration::from_secs(5));
    let wav = rec.stop()?;
    let secs = (wav.len() - 44) as f64 / (voice::SAMPLE_RATE as f64 * 2.0);
    println!("WAV: {} байт, {:.1} с", wav.len(), secs);
    assert!(wav.len() > 44 + 16_000 * 2 * 4, "слишком короткая запись");
    if let Ok(base) = std::env::var("ONEPC_WHISPER_BASE") {
        let how = Transcriber::Api {
            base,
            model: std::env::var("ONEPC_WHISPER_MODEL").unwrap_or_else(|_| "whisper-1".into()),
            key: std::env::var("ONEPC_WHISPER_KEY").ok(),
        };
        let text = voice::transcribe(&wav, &how)?;
        println!("Распознано: {text}");
    }
    Ok(())
}
