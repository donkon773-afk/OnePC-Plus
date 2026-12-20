//! Media Foundation H.264 MFT with DXGI device manager. Refuse software
//! samples on this path. The fallback decoder is explicit.
use anyhow::{Context, Result, bail, ensure};
use std::mem::ManuallyDrop;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        Media::MediaFoundation::*,
        System::Com::*,
    },
    core::Interface,
};

struct Runtime;
impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            CoUninitialize()
        }
    }
}
pub struct Decoder {
    mft: IMFTransform,
    _manager: IMFDXGIDeviceManager,
    _runtime: Runtime,
}
pub struct Surface {
    // Retain the decoder sample until VideoProcessorBlt has consumed its slice.
    _sample: IMFSample,
    tex: ID3D11Texture2D,
    slice: u32,
    pub number: u64,
}
impl Decoder {
    pub fn new(dev: &ID3D11Device, size: (u32, u32), fps: u32) -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(e.into());
            }
            let runtime = Runtime;
            let mut token = 0;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let manager = mgr.unwrap();
            let mt: ID3D11Multithread = dev.GetImmediateContext()?.cast()?;
            let _ = mt.SetMultithreadProtected(true);
            manager.ResetDevice(dev, token)?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
            let attr = mft.GetAttributes()?;
            ensure!(attr.GetUINT32(&MF_SA_D3D11_AWARE)? != 0, "Нет D3D11VA");
            attr.SetUINT32(&MF_LOW_LATENCY, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let ty = MFCreateMediaType()?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            ty.SetUINT64(
                &MF_MT_FRAME_SIZE,
                ((size.0.next_multiple_of(2) as u64) << 32) | size.1.next_multiple_of(2) as u64,
            )?;
            ty.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
            ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
            ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &ty, 0)?;
            let d = Self {
                mft,
                _manager: manager,
                _runtime: runtime,
            };
            d.format()?;
            d.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            d.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(d)
        }
    }
    fn format(&self) -> Result<()> {
        unsafe {
            for i in 0..32 {
                let ty = self.mft.GetOutputAvailableType(0, i)?;
                if ty.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &ty, 0)?;
                    return Ok(());
                }
            }
        }
        bail!("Нет NV12")
    }
    pub fn submit(&self, data: &[u8], number: u64, fps: u32) -> Result<Option<Surface>> {
        unsafe {
            let sample = MFCreateSample()?;
            let buffer = MFCreateMemoryBuffer(data.len().try_into()?)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            sample.AddBuffer(&buffer)?;
            let duration = 10_000_000 / fps as i64;
            sample.SetSampleTime(
                i64::try_from(number)?
                    .checked_mul(duration)
                    .context("timestamp")?,
            )?;
            sample.SetSampleDuration(duration)?;
            self.mft.ProcessInput(0, &sample, 0)?;
            for _ in 0..3 {
                let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
                let result = self.mft.ProcessOutput(0, &mut output, &mut 0);
                let sample = ManuallyDrop::take(&mut output[0].pSample);
                drop(ManuallyDrop::take(&mut output[0].pEvents));
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.format()?;
                        continue;
                    }
                    r => r?,
                }
                let sample = sample.context(crate::i18n::tr("Нет результата DXVA"))?;
                let number = (sample.GetSampleTime()? / duration) as u64;
                let dx: IMFDXGIBuffer = sample
                    .GetBufferByIndex(0)?
                    .cast()
                    .context(crate::i18n::tr("Декодер не отдал DXGI"))?;
                let mut raw = std::ptr::null_mut();
                dx.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
                let tex = ID3D11Texture2D::from_raw(raw);
                let slice = dx.GetSubresourceIndex()?;
                return Ok(Some(Surface {
                    _sample: sample,
                    tex,
                    slice,
                    number,
                }));
            }
            bail!("Нестабильный формат декодера")
        }
    }
}
pub struct Display {
    swap: Option<IDXGISwapChain1>,
    staging: Option<ID3D11Texture2D>,
    output: ID3D11Texture2D,
    tear: bool,
    video: Option<(
        ID3D11VideoDevice,
        ID3D11VideoContext,
        ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessor,
        ID3D11VideoProcessorOutputView,
    )>,
    pub size: (u32, u32),
}
impl Display {
    pub fn new(dev: &ID3D11Device, hwnd: HWND, size: (u32, u32)) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
            let mut allow = 0u32;
            let tear = factory.cast::<IDXGIFactory5>().is_ok_and(|f| {
                f.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                    (&raw mut allow).cast(),
                    4,
                )
                .is_ok()
                    && allow != 0
            });
            let swap = factory.CreateSwapChainForHwnd(
                dev,
                hwnd,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: size.0,
                    Height: size.1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    Flags: if tear {
                        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                    } else {
                        0
                    },
                    ..Default::default()
                },
                None,
                None,
            )?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            let output = swap.GetBuffer(0)?;
            Ok(Self {
                swap: Some(swap),
                staging: None,
                output,
                size,
                tear,
                video: None,
            })
        }
    }
    // OnePC uses glow. Keep the normal swap-chain path copy-free; only the
    // composited desktop needs a bounded readback from the D3D11 output.
    pub fn embedded(dev: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let (mut output, mut staging) = (None, None);
        unsafe {
            dev.CreateTexture2D(&desc, None, Some(&mut output))?;
            desc.BindFlags = 0;
            desc.Usage = D3D11_USAGE_STAGING;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            dev.CreateTexture2D(&desc, None, Some(&mut staging))?;
        }
        Ok(Self {
            swap: None,
            staging,
            output: output.unwrap(),
            size,
            tear: false,
            video: None,
        })
    }
    pub fn image(&self, ctx: &ID3D11DeviceContext) -> Result<crate::egui::ColorImage> {
        let dst = self
            .staging
            .as_ref()
            .context(crate::i18n::tr("Ожидалась текстура стола"))?;
        let (w, h) = (self.size.0 as usize, self.size.1 as usize);
        let mut pixels = Vec::with_capacity(w * h);
        unsafe {
            ctx.CopyResource(dst, &self.output);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(dst, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            for y in 0..h {
                let row = std::slice::from_raw_parts(
                    map.pData
                        .cast::<[u8; 4]>()
                        .byte_add(y * map.RowPitch as usize),
                    w,
                );
                pixels.extend(
                    row.iter()
                        .map(|&[b, g, r, _]| crate::Color32::from_rgb(r, g, b)),
                );
            }
            ctx.Unmap(dst, 0);
        }
        Ok(crate::egui::ColorImage {
            size: [w, h],
            pixels,
        })
    }
    pub fn upload(&self, ctx: &ID3D11DeviceContext, raw: &[u8]) -> Result<()> {
        ensure!(raw.len() == self.size.0 as usize * self.size.1 as usize * 4);
        unsafe {
            ctx.UpdateSubresource(
                &self.output,
                0,
                None,
                raw.as_ptr().cast(),
                self.size.0 * 4,
                0,
            );
        }
        self.present()
    }
    pub fn blit(&mut self, dev: &ID3D11Device, surface: &Surface) -> Result<()> {
        unsafe {
            let (w, h) = self.size;
            if self.video.is_none() {
                let vd: ID3D11VideoDevice = dev.cast()?;
                let vc: ID3D11VideoContext = dev.GetImmediateContext()?.cast()?;
                let rate = DXGI_RATIONAL {
                    Numerator: 144,
                    Denominator: 1,
                };
                let en =
                    vd.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                        InputFrameRate: rate,
                        OutputFrameRate: rate,
                        InputWidth: w.next_multiple_of(2),
                        InputHeight: h.next_multiple_of(2),
                        OutputWidth: w,
                        OutputHeight: h,
                        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                    })?;
                let proc = vd.CreateVideoProcessor(&en, 0)?;
                let mut out = None;
                vd.CreateVideoProcessorOutputView(
                    &self.output,
                    &en,
                    &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    },
                    Some(&mut out),
                )?;
                vc.VideoProcessorSetStreamSourceRect(
                    &proc,
                    0,
                    true,
                    Some(&RECT {
                        left: 0,
                        top: 0,
                        right: w as i32,
                        bottom: h as i32,
                    }),
                );
                vc.VideoProcessorSetStreamAutoProcessingMode(&proc, 0, false);
                self.video = Some((vd, vc, en, proc, out.unwrap()));
            }
            let (vd, vc, en, proc, out) = self.video.as_ref().unwrap();
            let mut input = None;
            vd.CreateVideoProcessorInputView(
                &surface.tex,
                en,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: surface.slice,
                        },
                    },
                    ..Default::default()
                },
                Some(&mut input),
            )?;
            let mut stream = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            }];
            let result = vc.VideoProcessorBlt(proc, out, 0, &stream);
            ManuallyDrop::drop(&mut stream[0].pInputSurface);
            result?;
        }
        self.present()
    }
    fn present(&self) -> Result<()> {
        unsafe {
            let Some(swap) = &self.swap else {
                return Ok(());
            };
            swap.Present(
                0,
                if self.tear {
                    DXGI_PRESENT_ALLOW_TEARING
                } else {
                    DXGI_PRESENT(0)
                },
            )
            .ok()?;
        }
        Ok(())
    }
}

#[test]
fn embedded_bgra_readback() -> Result<()> {
    let (dev, ctx) = crate::wgc::device()?;
    let screen = Display::embedded(&dev, (127, 49))?;
    let mut bytes = [13, 27, 41, 0].repeat(127 * 49);
    bytes[127 * 4] = 99;
    screen.upload(&ctx, &bytes)?;
    let image = screen.image(&ctx)?;
    assert_eq!(image.size, [127, 49]);
    assert_eq!(image.pixels[0], crate::Color32::from_rgb(41, 27, 13));
    assert_eq!(image.pixels[127], crate::Color32::from_rgb(41, 27, 99));
    Ok(())
}
