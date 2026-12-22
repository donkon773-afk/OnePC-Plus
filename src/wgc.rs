use crate::capture::Window;
use anyhow::{Context, Result, ensure};
use windows::{
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HWND, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN},
            Direct3D11::*,
            Dwm::*,
            Dxgi::*,
        },
        System::WinRT::{Direct3D11::*, Graphics::Capture::IGraphicsCaptureItemInterop, *},
    },
    core::{Interface, factory},
};
use windows_sys::Win32::{Foundation::POINT, Graphics::Gdi::ClientToScreen};
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
// SystemRelativeTime is a QPC timestamp in 100 ns units.
fn age(t: i64) -> u64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(v: *mut i64) -> i32;
        fn QueryPerformanceFrequency(v: *mut i64) -> i32;
    }
    let (mut now, mut hz) = (0, 0);
    unsafe {
        if QueryPerformanceFrequency(&mut hz) == 0
            || hz <= 0
            || QueryPerformanceCounter(&mut now) == 0
            || t <= 0
        {
            return 0;
        }
    }
    ((now as i128 * 1_000_000 / hz as i128) - (t as i128 / 10)).clamp(0, 1_000_000) as u64
}
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}
/// NVENC работает только с устройством своей карты. На ПК с двумя видеокартами Windows
/// по умолчанию отдаёт ту, к которой подключён монитор, поэтому карта NVIDIA выбирается
/// явно; если их несколько — с наибольшей памятью.
fn nvidia() -> Option<IDXGIAdapter> {
    let mut best: Option<(usize, IDXGIAdapter)> = None;
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        for adapter in (0..16).map_while(|i| factory.EnumAdapters1(i).ok()) {
            let Ok(d) = adapter.GetDesc1() else { continue };
            if d.VendorId == 0x10DE
                && d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0
                && best.as_ref().is_none_or(|b| d.DedicatedVideoMemory > b.0)
            {
                best = Some((d.DedicatedVideoMemory, adapter.cast().ok()?));
            }
        }
    }
    best.map(|b| b.1)
}
pub fn device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    if let Some(adapter) = nvidia()
        && let Ok(found) = create(Some(&adapter))
    {
        return Ok(found);
    }
    create(None)
}
fn create(adapter: Option<&IDXGIAdapter>) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut dev, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            adapter,
            if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
    }
    Ok((dev.unwrap(), ctx.unwrap()))
}
pub struct Source {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    rt: IDirect3DDevice,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    size: SizeInt32,
    staging: Option<ID3D11Texture2D>,
    pub age_us: u64,
    _apt: Apartment,
}
impl Drop for Source {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
fn valid(size: SizeInt32) -> Result<()> {
    ensure!((1..=4352).contains(&size.Width) && (1..=2416).contains(&size.Height));
    Ok(())
}
impl Source {
    pub fn new(w: &Window) -> Result<Self> {
        unsafe {
            // Keep the MTA alive for cached agile WinRT factories across capture threads.
            static MTA: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            ensure!(
                *MTA.get_or_init(|| windows::Win32::System::Com::CoIncrementMTAUsage().is_ok())
            );
            RoInitialize(RO_INIT_MULTITHREADED).context("RoInitialize")?;
            let apt = Apartment;
            let supported=GraphicsCaptureSession::IsSupported().map_err(|e|{
                if e.code().0 as u32==0x80070424{
                    anyhow::anyhow!("IsSupported: Windows не нашла службу захвата (0x80070424). Проверьте CaptureService текущего сеанса")
                }else{anyhow::anyhow!("IsSupported: {e}")}
            })?;
            ensure!(supported, "WGC не поддерживается на этом рабочем столе");
            let (dev, ctx) = device()?;
            let rt: IDirect3DDevice =
                CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>()?)?.cast()?;
            let item: GraphicsCaptureItem =
                factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?
                    .CreateForWindow(HWND(w.target()?))
                    .context("CreateForWindow")?;
            let size = item.Size()?;
            valid(size)?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&rt, FORMAT, 2, size)?;
            let session = pool.CreateCaptureSession(&item)?;
            let _ = session.SetIsCursorCaptureEnabled(false);
            let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 0 });
            session.StartCapture().context("StartCapture")?;
            Ok(Self {
                session,
                pool,
                rt,
                dev,
                ctx,
                size,
                staging: None,
                age_us: 0,
                _apt: apt,
            })
        }
    }
    pub fn device(&self) -> &ID3D11Device {
        &self.dev
    }
    pub fn copy(&mut self, w: &Window, dst: &ID3D11Texture2D) -> Result<bool> {
        Ok(self.read(w, Some(dst))?.is_some())
    }
    pub fn next(&mut self, w: &Window) -> Result<Option<Vec<u8>>> {
        self.read(w, None)
    }
    fn read(&mut self, w: &Window, gpu: Option<&ID3D11Texture2D>) -> Result<Option<Vec<u8>>> {
        let mut frame = match self.pool.TryGetNextFrame() {
            Ok(f) => f,
            Err(e) if e.code().0 == 0 => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // Drop a queued old surface before encoding, never a submitted P-frame.
        if gpu.is_some()
            && let Ok(newer) = self.pool.TryGetNextFrame()
        {
            frame.Close()?;
            frame = newer;
        }
        self.age_us = frame
            .SystemRelativeTime()
            .map(|t| age(t.Duration))
            .unwrap_or_default();
        let size = frame.ContentSize()?;
        valid(size)?;
        if size != self.size {
            frame.Close()?;
            self.staging = None;
            self.pool.Recreate(&self.rt, FORMAT, 2, size)?;
            self.size = size;
            return Ok(None);
        }
        let (width, height) = w.dimensions()?;
        let hwnd = w.target()?;
        unsafe {
            let mut bounds = RECT::default();
            let mut p = POINT::default();
            DwmGetWindowAttribute(
                HWND(hwnd),
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut bounds as *mut RECT).cast(),
                size_of::<RECT>() as u32,
            )?;
            ensure!(ClientToScreen(hwnd, &mut p) != 0);
            let (x, y) = (p.x - bounds.left, p.y - bounds.top);
            if x < 0 || y < 0 || x + width as i32 > size.Width || y + height as i32 > size.Height {
                return Ok(None);
            }
            let tex: ID3D11Texture2D = frame
                .Surface()?
                .cast::<IDirect3DDxgiInterfaceAccess>()?
                .GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            ensure!(desc.Width == size.Width as u32 && desc.Height == size.Height as u32);
            if let Some(dst) = gpu {
                let mut target = D3D11_TEXTURE2D_DESC::default();
                dst.GetDesc(&mut target);
                if target.Width != width.next_multiple_of(2) as u32
                    || target.Height != height.next_multiple_of(2) as u32
                {
                    return Ok(None);
                }
                let region = D3D11_BOX {
                    left: x as u32,
                    top: y as u32,
                    front: 0,
                    right: x as u32 + width as u32,
                    bottom: y as u32 + height as u32,
                    back: 1,
                };
                self.ctx
                    .CopySubresourceRegion(dst, 0, 0, 0, 0, &tex, 0, Some(&region));
                frame.Close()?;
                return Ok(Some(Vec::new()));
            }
            if self.staging.is_none() {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.MiscFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                self.dev
                    .CreateTexture2D(&desc, None, Some(&mut self.staging))?;
            }
            let dst = self.staging.as_ref().unwrap();
            self.ctx.CopyResource(dst, &tex);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            let mut pixels = Vec::with_capacity(width * height * 4);
            self.ctx.Map(dst, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            for row in y as usize..y as usize + height {
                let offset = row * map.RowPitch as usize + x as usize * 4;
                pixels.extend_from_slice(std::slice::from_raw_parts(
                    map.pData.cast::<u8>().add(offset),
                    width * 4,
                ));
            }
            self.ctx.Unmap(dst, 0);
            frame.Close()?;
            Ok(Some(pixels))
        }
    }
}

#[test]
fn device_prefers_the_nvidia_adapter() -> Result<()> {
    // На ПК без видеокарты (виртуальная машина) устройства может не быть вовсе.
    let Ok((dev, _ctx)) = device() else {
        println!("Нет устройства D3D11");
        return Ok(());
    };
    let used = unsafe { dev.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
    if let Some(a) = nvidia() {
        let want = unsafe { a.GetDesc()? };
        assert_eq!(
            (used.AdapterLuid.LowPart, used.AdapterLuid.HighPart),
            (want.AdapterLuid.LowPart, want.AdapterLuid.HighPart)
        );
    }
    Ok(())
}
