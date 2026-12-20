use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use windows::{
    Win32::Graphics::{
        Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
        Direct3D11::*,
        Dxgi::{Common::*, *},
    },
    core::Interface,
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub name: String,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}
impl Monitor {
    pub fn label(&self) -> String {
        format!("{} · {} × {}", self.name, self.width, self.height)
    }
    pub fn point(&self, x: u16, y: u16) -> (i32, i32) {
        let scale = |n: u16, dim: u32| (u32::from(n) * (dim - 1) / 65535) as i32;
        (
            self.left + scale(x, self.width),
            self.top + scale(y, self.height),
        )
    }
}
fn outputs() -> Result<Vec<(Monitor, IDXGIAdapter1, IDXGIOutput)>> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut result = vec![];
        for i in 0..32 {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            for j in 0..32 {
                let Ok(output) = adapter.EnumOutputs(j) else {
                    break;
                };
                let d = output.GetDesc()?;
                if !d.AttachedToDesktop.as_bool() {
                    continue;
                }
                let r = d.DesktopCoordinates;
                let m = Monitor {
                    name: String::from_utf16_lossy(&d.DeviceName)
                        .trim_end_matches('\0')
                        .to_owned(),
                    left: r.left,
                    top: r.top,
                    width: (r.right - r.left) as u32,
                    height: (r.bottom - r.top) as u32,
                };
                result.push((m, adapter.clone(), output))
            }
        }
        Ok(result)
    }
}
pub fn list() -> Result<Vec<Monitor>> {
    Ok(outputs()?.into_iter().map(|o| o.0).collect())
}
pub struct Dup {
    pub dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    pub monitor: Monitor,
}
impl Dup {
    pub fn new(m: &Monitor) -> Result<Self> {
        let (_, a, out) = outputs()?
            .into_iter()
            .find(|o| &o.0 == m)
            .context(crate::i18n::tr("Монитор изменился. Обновите список."))?;
        ensure!(
            (1..=4096).contains(&m.width) && (1..=2160).contains(&m.height),
            "Размер вне 4096 × 2160"
        );
        unsafe {
            ensure!(
                out.GetDesc()?.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                "Поворот монитора не поддерживается"
            );
            let (mut dev, mut ctx) = (None, None);
            D3D11CreateDevice(
                &a.cast::<IDXGIAdapter>()?,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let dev = dev.unwrap();
            let dup = out
                .cast::<IDXGIOutput1>()?
                .DuplicateOutput(&dev)
                .context("Desktop Duplication")?;
            Ok(Self {
                dev,
                ctx: ctx.unwrap(),
                dup,
                staging: None,
                monitor: m.clone(),
            })
        }
    }
    pub fn read(&mut self, dst: Option<&ID3D11Texture2D>) -> Result<Option<Vec<u8>>> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match self.dup.AcquireNextFrame(5, &mut info, &mut resource) {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
                r => r?,
            }
            let result = (|| {
                ensure!(
                    !info.ProtectedContentMaskedOut.as_bool(),
                    "Защищённое содержимое"
                );
                let tex: ID3D11Texture2D = resource.context("DXGI frame")?.cast()?;
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                ensure!(
                    (d.Width, d.Height) == (self.monitor.width, self.monitor.height)
                        && d.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                );
                if let Some(dst) = dst {
                    self.ctx
                        .CopySubresourceRegion(dst, 0, 0, 0, 0, &tex, 0, None);
                    return Ok(Some(vec![]));
                }
                if self.staging.is_none() {
                    d.BindFlags = 0;
                    d.MiscFlags = 0;
                    d.Usage = D3D11_USAGE_STAGING;
                    d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                    self.dev
                        .CreateTexture2D(&d, None, Some(&mut self.staging))?;
                }
                let staging = self.staging.as_ref().unwrap();
                self.ctx.CopyResource(staging, &tex);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                let mut pixels = Vec::with_capacity((d.Width * d.Height * 4) as usize);
                self.ctx
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                for y in 0..d.Height {
                    pixels.extend_from_slice(std::slice::from_raw_parts(
                        map.pData.cast::<u8>().add((y * map.RowPitch) as usize),
                        d.Width as usize * 4,
                    ));
                }
                self.ctx.Unmap(staging, 0);
                Ok(Some(pixels))
            })();
            self.dup.ReleaseFrame()?;
            result
        }
    }
}

#[test]
fn virtual_origin() {
    let m = Monitor {
        name: "left".into(),
        left: -1920,
        top: -50,
        width: 1920,
        height: 1080,
    };
    assert_eq!(m.point(0, 0), (-1920, -50));
    assert_eq!(m.point(65535, 65535), (-1, 1029));
}
