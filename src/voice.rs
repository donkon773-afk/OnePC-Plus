//! Голосовой ввод: запись с микрофона через WASAPI и распознавание речи.
//!
//! Запись: 16 кГц, моно, PCM16, предел 5 минут, результат — WAV в памяти.
//! Распознавание на выбор ([`Transcriber`]): WinRT `SpeechRecognition` (наличие языкового
//! пакета — [`winrt_language_available`]) или OpenAI-совместимый
//! `POST <base>/audio/transcriptions` (multipart, поле `file` + `model`), в т.ч. локальный
//! whisper-сервер. Ключ API передаётся параметром и не попадает в журнал: ни одно сообщение
//! об ошибке и Debug-вывод его не содержат.

use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    future::IntoFuture,
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Media::SpeechRecognition::{SpeechRecognitionResultStatus, SpeechRecognizer},
    Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        Media::Audio::{
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
            IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eCapture,
            eConsole,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoIncrementMTAUsage,
                CoInitializeEx,
            },
            Threading::{CreateEventW, WaitForSingleObject},
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize},
        },
    },
};

/// Частота дискретизации записи, Гц.
pub const SAMPLE_RATE: u32 = 16_000;
/// Каналов.
pub const CHANNELS: u16 = 1;
/// Бит на отсчёт.
pub const BITS: u16 = 16;
/// Предел записи, секунд (5 минут).
pub const MAX_RECORD_SEC: u64 = 300;
const MAX_PCM_BYTES: usize =
    SAMPLE_RATE as usize * CHANNELS as usize * (BITS as usize / 8) * MAX_RECORD_SEC as usize;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Запись с микрофона (WASAPI)
// ---------------------------------------------------------------------------

/// Активная запись с микрофона. `stop()` завершает запись и возвращает WAV.
pub struct Recorder {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<Vec<u8>>>>,
}

/// Начать запись с микрофона по умолчанию (16 кГц, моно, PCM16).
pub fn start() -> Result<Recorder> {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let (ready_tx, ready_rx) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("onepc-voice-rec".into())
        .spawn(move || record(flag, ready_tx))?;
    match ready_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(())) => Ok(Recorder {
            stop,
            worker: Some(worker),
        }),
        Ok(Err(e)) => {
            let _ = worker.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            let _ = worker.join();
            bail!("таймаут инициализации микрофона")
        }
    }
}

impl Recorder {
    /// Остановить запись и получить WAV (RIFF) в памяти.
    pub fn stop(mut self) -> Result<Vec<u8>> {
        self.stop.store(true, Ordering::SeqCst);
        match self.worker.take() {
            Some(w) => w
                .join()
                .map_err(|_| anyhow::anyhow!("паника потока записи голоса"))?,
            None => bail!("запись уже остановлена"),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn record(stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<()>>) -> Result<Vec<u8>> {
    unsafe {
        // COM живёт в этом потоке; RPC_E_CHANGED_MODE не страшен.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("MMDeviceEnumerator")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eConsole)
            .context(crate::i18n::tr(
                "GetDefaultAudioEndpoint: микрофон по умолчанию не найден",
            ))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("Activate IAudioClient")?;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * (BITS as u32 / 8),
            nBlockAlign: CHANNELS * (BITS / 8),
            wBitsPerSample: BITS,
            cbSize: 0,
        };
        // Общий режим + AUTOCONVERTPCM: движок Windows сам сконвертирует в наш формат.
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, // 20 мс буфера в 100-нс единицах
                0,
                &format,
                None,
            )
            .context(crate::i18n::tr(
                "IAudioClient::Initialize: 16 кГц моно PCM16 не принято устройством",
            ))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .context("GetService IAudioCaptureClient")?;
        let event = CreateEventW(None, true, false, None).context("CreateEventW")?;
        client.SetEventHandle(event).context("SetEventHandle")?;
        let init = client.Start().context("IAudioClient::Start");
        let _ = ready.send(
            init.as_ref()
                .map(|_| ())
                .map_err(|e| anyhow::anyhow!("{e}")),
        );
        if let Err(e) = init {
            let _ = client.Stop();
            let _ = CloseHandle(event);
            return Err(e);
        }
        let mut pcm: Vec<u8> = Vec::new();
        let started = Instant::now();
        'outer: loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            // Предел 5 минут: останавливаемся и возвращаем записанное.
            if started.elapsed() >= Duration::from_secs(MAX_RECORD_SEC) {
                break;
            }
            if WaitForSingleObject(event, 100) == WAIT_OBJECT_0 {
                loop {
                    let packet = capture.GetNextPacketSize().context("GetNextPacketSize")?;
                    if packet == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames: u32 = 0;
                    let mut flags: u32 = 0;
                    capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                        .context("GetBuffer")?;
                    if !data.is_null() && frames > 0 {
                        let len = frames as usize * CHANNELS as usize * (BITS as usize / 8);
                        let take = len.min(MAX_PCM_BYTES.saturating_sub(pcm.len()));
                        pcm.extend_from_slice(std::slice::from_raw_parts(data, take));
                        if take < len {
                            // достигнут предел 5 минут — хватит
                            capture.ReleaseBuffer(frames).context("ReleaseBuffer")?;
                            break 'outer;
                        }
                    }
                    capture.ReleaseBuffer(frames).context("ReleaseBuffer")?;
                }
            }
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
        Ok(wav(&pcm))
    }
}

/// WAV (RIFF/WAVE, PCM16) из сырых PCM-данных.
pub(crate) fn wav(pcm: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(&wav_header(pcm.len()));
    out.extend_from_slice(pcm);
    out
}

/// 44-байтный заголовок WAV для 16 кГц моно PCM16.
pub(crate) fn wav_header(data_len: usize) -> [u8; 44] {
    let byte_rate = SAMPLE_RATE * CHANNELS as u32 * (BITS as u32 / 8);
    let block = CHANNELS * (BITS / 8);
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_len as u32).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&CHANNELS.to_le_bytes());
    h[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    h[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    h[32..34].copy_from_slice(&block.to_le_bytes());
    h[34..36].copy_from_slice(&BITS.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&(data_len as u32).to_le_bytes());
    h
}

// ---------------------------------------------------------------------------
// Распознавание речи
// ---------------------------------------------------------------------------

/// Как распознавать речь.
pub enum Transcriber {
    /// WinRT `SpeechRecognition` на микрофоне (одна фраза, живой ввод).
    Windows { language: String },
    /// OpenAI-совместимый `POST <base>/audio/transcriptions` (multipart: `file` + `model`),
    /// в т.ч. локальный whisper-сервер. `key` — опциональный Bearer-токен, в журнал не пишется.
    Api {
        base: String,
        model: String,
        key: Option<String>,
    },
}

// Ключ не должен утечь через {:?} в журнал.
impl std::fmt::Debug for Transcriber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Transcriber::Windows { language } => {
                write!(f, "Windows {{ language: {language:?} }}")
            }
            Transcriber::Api { base, model, .. } => {
                write!(
                    f,
                    "Api {{ base: {base:?}, model: {model:?}, key: <не выводится> }}"
                )
            }
        }
    }
}

/// Распознать записанный WAV.
pub fn transcribe(wav_bytes: &[u8], how: &Transcriber) -> Result<String> {
    match how {
        Transcriber::Windows { language } => transcribe_windows_live(language),
        Transcriber::Api { base, model, key } => {
            ensure!(
                wav_bytes.len() >= 44 && &wav_bytes[0..4] == b"RIFF",
                "ожидался WAV (RIFF-заголовок)"
            );
            let ep = endpoint(base)?;
            let boundary = new_boundary();
            let body = multipart_body(&boundary, wav_bytes, model);
            let (status, resp) = http_post(
                &ep,
                "/audio/transcriptions",
                &boundary,
                &body,
                key.as_deref(),
            )?;
            if !(200..300).contains(&status) {
                // В сообщении только статус и тело ответа сервера; заголовки запроса
                // (а с ними и ключ) сюда не попадают.
                let snippet: String = String::from_utf8_lossy(&resp).chars().take(300).collect();
                bail!("распознавание речи: HTTP {status}, ответ: {snippet}");
            }
            let v: serde_json::Value = serde_json::from_slice(&resp)
                .context(crate::i18n::tr("распознавание речи: ответ не JSON"))?;
            v.get("text")
                .and_then(|t| t.as_str())
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("распознавание речи: в ответе нет поля \"text\""))
        }
    }
}

pub(crate) struct Endpoint {
    pub(crate) tls: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) prefix: String,
}

pub(crate) fn endpoint(base: &str) -> Result<Endpoint> {
    let base = base.trim().trim_end_matches('/');
    let (tls, rest) = match base.strip_prefix("https://") {
        Some(r) => (true, r),
        None => match base.strip_prefix("http://") {
            Some(r) => (false, r),
            None => bail!("адрес распознавания должен начинаться с http:// или https://"),
        },
    };
    ensure!(!rest.is_empty(), "пустой адрес распознавания");
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, String::new()),
    };
    ensure!(
        !authority.contains('@'),
        "userinfo в адресе не поддерживается"
    );
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => {
            (
                h.to_string(),
                p.parse::<u16>().context(crate::i18n::tr("порт"))?,
            )
        }
        _ => (authority.to_string(), if tls { 443 } else { 80 }),
    };
    ensure!(!host.is_empty(), "пустой хост в адресе распознавания");
    Ok(Endpoint {
        tls,
        host,
        port,
        prefix: path,
    })
}

fn new_boundary() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("onepcplus{t:032x}{:08x}", N.fetch_add(1, Ordering::Relaxed))
}

fn multipart_body(boundary: &str, wav: &[u8], model: &str) -> Vec<u8> {
    let mut b = Vec::with_capacity(wav.len() + 512);
    b.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    b.extend_from_slice(wav);
    b.extend_from_slice(
        format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{boundary}--\r\n")
            .as_bytes(),
    );
    b
}

enum Conn {
    Plain(TcpStream),
    Tls(Box<native_tls::TlsStream<TcpStream>>),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

fn http_post(
    ep: &Endpoint,
    path: &str,
    boundary: &str,
    body: &[u8],
    key: Option<&str>,
) -> Result<(u16, Vec<u8>)> {
    let addr = (ep.host.as_str(), ep.port)
        .to_socket_addrs()?
        .next()
        .context(crate::i18n::tr("не удалось разрешить адрес распознавания"))?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .context(crate::i18n::tr("подключение"))?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let mut conn: Conn = if ep.tls {
        let connector = native_tls::TlsConnector::new().context("TLS connector")?;
        Conn::Tls(Box::new(
            connector
                .connect(&ep.host, stream)
                .context("TLS handshake")?,
        ))
    } else {
        Conn::Plain(stream)
    };
    let req_path = format!("{}{path}", ep.prefix);
    let mut req = Vec::with_capacity(body.len() + 512);
    req.extend_from_slice(
        format!(
            "POST {req_path} HTTP/1.1\r\nHost: {}:{}\r\n",
            ep.host, ep.port
        )
        .as_bytes(),
    );
    if let Some(k) = key {
        req.extend_from_slice(format!("Authorization: Bearer {k}\r\n").as_bytes());
    }
    req.extend_from_slice(
        format!(
            "Content-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\nAccept: application/json\r\nConnection: close\r\nUser-Agent: onepc-plus\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    );
    req.extend_from_slice(body);
    conn.write_all(&req)
        .context(crate::i18n::tr("отправка запроса"))?;
    let _ = conn.flush();
    read_response(&mut conn)
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn read_response(conn: &mut Conn) -> Result<(u16, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let header_end = loop {
        if let Some(p) = find_subslice(&buf, b"\r\n\r\n") {
            break p + 4;
        }
        ensure!(buf.len() <= 64 * 1024, "заголовки ответа слишком большие");
        let n = conn
            .read(&mut chunk)
            .context(crate::i18n::tr("чтение ответа"))?;
        if n == 0 {
            bail!("соединение закрыто до конца заголовков ответа");
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().context(crate::i18n::tr("пустой ответ"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context(crate::i18n::tr("в строке статуса нет кода"))?;
    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let mut body = buf.split_off(header_end);
    let chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        body = dechunk(conn, &mut body)?;
    } else if let Some(cl) = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
    {
        while body.len() < cl {
            ensure!(body.len() <= MAX_RESPONSE_BYTES, "ответ слишком большой");
            let n = conn
                .read(&mut chunk)
                .context(crate::i18n::tr("чтение тела ответа"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(cl.min(body.len()));
    } else {
        loop {
            ensure!(body.len() <= MAX_RESPONSE_BYTES, "ответ слишком большой");
            let n = conn
                .read(&mut chunk)
                .context(crate::i18n::tr("чтение тела ответа"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }
    Ok((status, body))
}

/// Dechunk из уже прочитанного буфера с дочитыванием по мере надобности.
fn dechunk(conn: &mut Conn, body: &mut Vec<u8>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        // строка размера
        let size_end = loop {
            if let Some(p) = find_subslice(&body[pos..], b"\r\n") {
                break pos + p;
            }
            let n = conn
                .read(&mut chunk)
                .context(crate::i18n::tr("чтение chunked-ответа"))?;
            if n == 0 {
                bail!("chunked-ответ оборван на строке размера");
            }
            body.extend_from_slice(&chunk[..n]);
        };
        let size_str = String::from_utf8_lossy(&body[pos..size_end]).to_string();
        let size_str = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .context(crate::i18n::tr("неверный размер chunk"))?;
        pos = size_end + 2;
        if size == 0 {
            break;
        }
        while body.len() < pos + size + 2 {
            ensure!(body.len() <= MAX_RESPONSE_BYTES, "ответ слишком большой");
            let n = conn
                .read(&mut chunk)
                .context(crate::i18n::tr("чтение chunked-ответа"))?;
            if n == 0 {
                bail!("chunked-ответ оборван внутри chunk");
            }
            body.extend_from_slice(&chunk[..n]);
        }
        out.extend_from_slice(&body[pos..pos + size]);
        pos += size + 2; // данные + CRLF
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// WinRT SpeechRecognition
// ---------------------------------------------------------------------------

fn winrt_ensure() -> Result<()> {
    static MTA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Держим MTA живым для кэшированных WinRT-фабрик (как в wgc.rs).
    ensure!(
        *MTA.get_or_init(|| unsafe { CoIncrementMTAUsage().is_ok() }),
        "WinRT недоступен (CoIncrementMTAUsage)"
    );
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    Ok(())
}

/// Теги языков, доступных распознаванию речи WinRT (грамматики + темы).
pub fn winrt_languages() -> Result<Vec<String>> {
    winrt_ensure()?;
    let mut out: Vec<String> = Vec::new();
    for view in [
        SpeechRecognizer::SupportedGrammarLanguages(),
        SpeechRecognizer::SupportedTopicLanguages(),
    ] {
        let view = view.context("SupportedLanguages")?;
        let n = view.Size().context("Size")?;
        for i in 0..n {
            if let Ok(l) = view.GetAt(i)
                && let Ok(tag) = l.LanguageTag()
            {
                let tag = tag.to_string();
                if !out.contains(&tag) {
                    out.push(tag);
                }
            }
        }
    }
    Ok(out)
}

/// Установлен ли языковой пакет распознавания с данным префиксом тега (например, `"ru"`).
pub fn winrt_language_available(tag_prefix: &str) -> bool {
    winrt_languages()
        .map(|ls| {
            ls.iter().any(|t| {
                let t = t.to_ascii_lowercase();
                t == tag_prefix || t.starts_with(&format!("{tag_prefix}-"))
            })
        })
        .unwrap_or(false)
}

/// Распознавание одной фразы с микрофона через WinRT `SpeechRecognizer`.
///
/// В windows-crate 0.62 нет привязки `SpeechRecognitionStream`, поэтому подать записанный
/// WAV в WinRT нельзя — этот вариант слушает микрофон напрямую. Для распознавания
/// записанного WAV используйте [`Transcriber::Api`].
pub fn transcribe_windows_live(language: &str) -> Result<String> {
    use windows::Globalization::Language;
    winrt_ensure()?;
    let lang = Language::CreateLanguage(&windows::core::HSTRING::from(language))
        .context("Language::CreateLanguage")?;
    let recognizer = SpeechRecognizer::Create(&lang).context("SpeechRecognizer::Create")?;
    block_on(recognizer.CompileConstraintsAsync()?.into_future())?;
    let result = block_on(recognizer.RecognizeAsync()?.into_future())?;
    let status = result.Status().context("Status")?;
    let text = result.Text().map(|t| t.to_string()).unwrap_or_default();
    ensure!(
        status == SpeechRecognitionResultStatus::Success,
        "WinRT распознавание не удалось: {status:?} (текст: {text:?})"
    );
    Ok(text)
}

/// Минимальный блокирующий исполнитель для WinRT-async (thread park/unpark).
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    struct Parker(thread::Thread);
    impl Wake for Parker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Parker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => return v,
            Poll::Pending => thread::park(),
        }
    }
}
