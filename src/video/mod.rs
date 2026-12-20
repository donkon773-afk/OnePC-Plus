mod black;
mod host;
mod nvenc;
use crate::capture::{Frame, Input, Options, Window};
use anyhow::{Result, ensure};
pub use host::serve;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Target {
    Window(Window),
    Desktop(desktop::Monitor),
}
impl Target {
    pub fn is_desktop(&self) -> bool {
        matches!(self, Self::Desktop(_))
    }
    pub fn label(&self) -> String {
        match self {
            Self::Window(w) => crate::i18n::trs(format!("Окно PID {}", w.pid)),
            Self::Desktop(m) => crate::i18n::trs(format!("Рабочий стол {}", m.label())),
        }
    }
    pub fn validate(&self, o: Options) -> Result<()> {
        ensure!(matches!(o.fps, 30 | 60 | 120 | 144) && (1..=120).contains(&o.mbps) && !o.game);
        match self {
            Self::Desktop(m) => ensure!(
                o.full && !o.print && desktop::list()?.contains(m),
                "Обновите список мониторов"
            ),
            Self::Window(w) => {
                w.verify()?;
                if o.full {
                    crate::capture::input::verify(w)?;
                }
            }
        }
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
enum Control {
    Input(u64, Vec<Input>),
    Lost(u64),
    Ack(u64, u64),
    ReadText,
    WriteText(String),
    Tcp,
    Raw,
}
#[derive(Serialize, Deserialize)]
enum Message {
    Frame(Frame),
    Text(String),
    Ping(u64),
}
const MAX_TEXT: usize = 16 * 1024;
fn clipboard() -> Result<String> {
    let s = arboard::Clipboard::new()?.get_text()?;
    ensure!(s.len() <= MAX_TEXT, "Буфер больше 16 КиБ");
    Ok(s)
}
fn paste(s: String) -> Result<()> {
    ensure!(s.len() <= MAX_TEXT);
    arboard::Clipboard::new()?.set_text(s)?;
    Ok(())
}

pub(crate) mod client;
mod decode;
pub mod desktop;
mod native;
mod udp;
#[test]
#[ignore = "local D3D11 / NVIDIA driver"]
fn driver() -> anyhow::Result<()> {
    let (dev, ctx) = crate::wgc::device()?;
    for size in [(1920, 1080), (801, 449)] {
        let mut enc = nvenc::Encoder::new(&dev, size, 144, 40)?;
        let mut view = None;
        let decoder = decode::Decoder::new(&dev, size, 144)?;
        let mut decoded = 0;
        unsafe {
            dev.CreateRenderTargetView(&enc.texture, None, Some(&mut view))?;
        }
        let check = black::Check::new(&dev, &enc.texture)?;
        unsafe { ctx.ClearRenderTargetView(view.as_ref().unwrap(), &[0., 0., 0., 1.]) }
        check.submit();
        assert!(check.black()?);
        for i in 1..=20 {
            unsafe {
                ctx.ClearRenderTargetView(view.as_ref().unwrap(), &[0.1, 0.2, i as f32 / 25., 1.])
            };
            check.submit();
            assert!(!check.black()?);
            if i == 6 {
                enc.set_rate(30, true)?;
            }
            let data = enc.encode(i, i == 1, (i == 10).then_some(9))?;
            if let Some(s) = decoder.submit(&data, i, 144)? {
                decoded += 1;
                assert!(s.number <= i);
            }
            let key = data
                .windows(4)
                .any(|p| p[..3] == [0, 0, 1] && p[3] & 31 == 5);
            if i == 1 || i == 10 {
                assert!(key)
            }
            if i == 2 {
                assert!(!key)
            }
            println!("{size:?} {i} bytes={} IDR={key}", data.len());
        }
        assert!(decoded >= 18, "decoded {decoded}");
    }
    Ok(())
}
