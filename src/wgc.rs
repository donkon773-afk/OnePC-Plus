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
        Graphics::{Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*, Dwm::*, Dxgi::IDXGIDevice},
        System::WinRT::{Direct3D11::*, Graphics::Capture::IGraphicsCaptureItemInterop, *},
    },
    core::{Interface, factory},
};
use windows_sys::Win32::{Foundation::POINT, Graphics::Gdi::ClientToScreen};
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}
pub fn device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut dev, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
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
            ensure!(GraphicsCaptureSession::IsSupported().context("IsSupported")?);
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
            session.StartCapture().context("StartCapture")?;
            Ok(Self {
                session,
                pool,
                rt,
                dev,
                ctx,
                size,
                staging: None,
                _apt: apt,
            })
        }
    }
    pub fn next(&mut self, w: &Window) -> Result<Option<Vec<u8>>> {
        let frame = match self.pool.TryGetNextFrame() {
            Ok(f) => f,
            Err(e) if e.code().0 == 0 => return Ok(None),
            Err(e) => return Err(e.into()),
        };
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
