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
                let sample = sample.context("Нет результата DXVA")?;
                let number = (sample.GetSampleTime()? / duration) as u64;
                let dx: IMFDXGIBuffer = sample
                    .GetBufferByIndex(0)?
                    .cast()
                    .context("Декодер не отдал DXGI")?;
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
    swap: IDXGISwapChain1,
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
                swap,
                output,
                size,
                tear,
                video: None,
            })
        }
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
            self.swap
                .Present(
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
