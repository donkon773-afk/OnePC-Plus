//! NVENC 12.1, Win64. ABI from NVIDIA nvEncodeAPI.h (n12.1.14.0).
//! Only the prefix of each record is used. The zero-filled, aligned tail
//! covers unused codec unions and all driver-reserved fields.
use anyhow::{Context, Result, ensure};
use std::{ffi::c_void, ptr::null_mut};
use windows::{
    Win32::Graphics::{Direct3D11::*, Dxgi::Common::*},
    core::{GUID, Interface},
};
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    System::LibraryLoader::*,
};
type Ptr = *mut c_void;
const API: u32 = 12 | (1 << 24);
const fn ver(v: u32) -> u32 {
    API | 0x70000000 | (v << 16)
}
const fn ext(v: u32) -> u32 {
    ver(v) | 0x80000000
}
const H264: GUID = GUID::from_u128(0x6bc82762_4e63_4ca4_aa85_1e50f321f6bf);
const P1: GUID = GUID::from_u128(0xfc0a8d3e_45f8_4cf8_80c7_298871590ebf);
const ULL: u32 = 3;
const ARGB: u32 = 0x01000000; // little-endian BGRA
type Command = unsafe extern "system" fn(Ptr, Ptr) -> i32;
type Open = unsafe extern "system" fn(*mut OpenArgs, *mut Ptr) -> i32;
type Preset = unsafe extern "system" fn(Ptr, GUID, GUID, u32, *mut PresetArgs) -> i32;
#[repr(C)]
struct Api {
    version: u32,
    reserved: u32,
    query: [Ptr; 11],
    init: Option<Command>,
    input: [Ptr; 2],
    create: Option<Command>,
    free: Option<Command>,
    encode: Option<Command>,
    lock: Option<Command>,
    unlock: Option<Command>,
    other: [Ptr; 6],
    map: Option<Command>,
    unmap: Option<Command>,
    destroy: Option<unsafe extern "system" fn(Ptr) -> i32>,
    invalidate: Option<unsafe extern "system" fn(Ptr, u64) -> i32>,
    open: Option<Open>,
    register: Option<Command>,
    unregister: Option<Command>,
    reconfigure: Option<Command>,
    extra: [Ptr; 6],
    preset: Option<Preset>,
    tail: [Ptr; 288],
}
#[repr(C)]
struct OpenArgs {
    version: u32,
    kind: u32,
    device: Ptr,
    reserved: Ptr,
    api: u32,
    tail: [u64; 200],
}
#[repr(C)]
struct PresetArgs {
    version: u32,
    pad: u32,
    config: Config,
    tail: [u64; 200],
}
#[repr(C, align(8))]
struct Config {
    version: u32,
    profile: GUID,
    gop: u32,
    interval: i32,
    mono: u32,
    field: u32,
    mv: u32,
    rc_version: u32,
    mode: u32,
    qp: [u32; 3],
    average: u32,
    maximum: u32,
    vbv: u32,
    delay: u32,
    rc_flags: u32,
    rc_rest: [u32; 22],
    flags: u32,
    level: u32,
    idr: u32,
    h264: [u32; 10],
    period: u32,
    count: u32,
    refs: u32,
    tail: [u64; 448],
}
#[repr(C)]
struct Init {
    version: u32,
    codec: GUID,
    preset: GUID,
    width: u32,
    height: u32,
    dar_w: u32,
    dar_h: u32,
    fps: u32,
    den: u32,
    async_mode: u32,
    ptd: u32,
    flags: u32,
    private_size: u32,
    private: Ptr,
    config: *mut Config,
    max_w: u32,
    max_h: u32,
    hints: [u32; 8],
    tune: u32,
    format: u32,
    state: u32,
    stats: u32,
    reserved: [u32; 285],
    tail: [Ptr; 64],
}
#[repr(C)]
struct Reconfigure {
    version: u32,
    init: Init,
    flags: u32,
    reserved: u32,
}
#[repr(C)]
struct Register {
    version: u32,
    kind: u32,
    w: u32,
    h: u32,
    pitch: u32,
    sub: u32,
    texture: Ptr,
    registered: Ptr,
    format: u32,
    tail: [u64; 200],
}
#[repr(C)]
struct Map {
    version: u32,
    sub: u32,
    resource: Ptr,
    registered: Ptr,
    input: Ptr,
    format: u32,
    tail: [u64; 200],
}
#[repr(C)]
struct Bitstream {
    version: u32,
    unused: [u32; 3],
    output: Ptr,
    tail: [u64; 128],
}
#[repr(C)]
struct Picture {
    version: u32,
    w: u32,
    h: u32,
    pitch: u32,
    flags: u32,
    index: u32,
    stamp: u64,
    duration: u64,
    input: Ptr,
    output: Ptr,
    event: Ptr,
    format: u32,
    structure: u32,
    tail: [u64; 512],
}
#[repr(C)]
struct Lock {
    version: u32,
    flags: u32,
    output: Ptr,
    offsets: Ptr,
    index: u32,
    status: u32,
    slices: u32,
    len: u32,
    time: u64,
    duration: u64,
    data: *const u8,
    tail: [u64; 200],
}
const _: () = {
    assert!(size_of::<Init>() == 1808);
    assert!(std::mem::offset_of!(Config, flags) == 168);
    assert!(std::mem::offset_of!(Api, preset) == 320);
};
fn ok(code: i32, name: &str) -> Result<()> {
    ensure!(code == 0, "NVENC {name}: status {code}");
    Ok(())
}
struct Module(HMODULE);
impl Drop for Module {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.0);
        }
    }
}
pub struct Encoder {
    api: Api,
    session: Ptr,
    registered: Ptr,
    output: Ptr,
    params: Box<Reconfigure>,
    _preset: Box<PresetArgs>,
    pub guard: Option<super::black::Check>,
    pub size: (u32, u32),
    pub texture: ID3D11Texture2D,
    _dll: Module,
}
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                if !self.registered.is_null() {
                    (self.api.unregister.unwrap())(self.session, self.registered);
                }
                if !self.output.is_null() {
                    (self.api.free.unwrap())(self.session, self.output);
                }
                (self.api.destroy.unwrap())(self.session);
            }
        }
    }
}
impl Encoder {
    pub fn new(dev: &ID3D11Device, size: (u32, u32), fps: u32, mbps: u32) -> Result<Self> {
        let (w, h) = size;
        let (w, h) = (w.next_multiple_of(2), h.next_multiple_of(2));
        unsafe {
            let dll = LoadLibraryExW(
                windows_sys::w!("nvEncodeAPI64.dll"),
                null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            ensure!(!dll.is_null(), "NVENC недоступен");
            let dll = Module(dll);
            let entry = GetProcAddress(dll.0, c"NvEncodeAPICreateInstance".as_ptr().cast())
                .context("NVENC entry")?;
            let create: unsafe extern "system" fn(*mut Api) -> i32 = std::mem::transmute(entry);
            let mut api: Api = std::mem::zeroed();
            api.version = ver(2);
            ok(create(&mut api), "create instance")?;
            ensure!(
                api.destroy.is_some()
                    && api.open.is_some()
                    && api.preset.is_some()
                    && api.init.is_some()
                    && [
                        api.register,
                        api.unregister,
                        api.create,
                        api.free,
                        api.encode,
                        api.map,
                        api.unmap,
                        api.lock,
                        api.unlock,
                        api.reconfigure
                    ]
                    .iter()
                    .all(Option::is_some)
            );
            let mut texture = None;
            dev.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut texture),
            )?;
            let mut e = Self {
                api,
                guard: None,
                session: null_mut(),
                registered: null_mut(),
                output: null_mut(),
                size,
                texture: texture.unwrap(),
                params: Box::new(std::mem::zeroed()),
                _preset: Box::new(std::mem::zeroed()),
                _dll: dll,
            };
            if size != (w, h) {
                let mut view = None;
                dev.CreateRenderTargetView(&e.texture, None, Some(&mut view))?;
                dev.GetImmediateContext()?
                    .ClearRenderTargetView(view.as_ref().unwrap(), &[0.; 4]);
            }
            let mut open: OpenArgs = std::mem::zeroed();
            open.version = ver(1);
            open.api = API;
            open.device = dev.as_raw();
            ok(e.api.open.unwrap()(&mut open, &mut e.session), "open D3D11")?;
            let s = e.session;
            let p = &mut *e._preset;
            p.version = ext(4);
            p.config.version = ext(8);
            ok(e.api.preset.unwrap()(s, H264, P1, ULL, p), "P1 ULL")?;
            let cfg = &mut p.config;
            cfg.gop = u32::MAX;
            cfg.interval = 1;
            cfg.field = 1;
            cfg.mode = 2;
            cfg.rc_flags = (cfg.rc_flags & !(1 << 5)) | (1 << 9);
            cfg.flags |= (1 << 6) | (1 << 10) | (1 << 12);
            cfg.idr = u32::MAX;
            cfg.period = fps;
            cfg.count = 8;
            cfg.refs = 1;
            e.params.version = ext(1);
            let init = &mut e.params.init;
            init.version = ext(6);
            init.codec = H264;
            init.preset = P1;
            init.width = w;
            init.height = h;
            init.dar_w = w;
            init.dar_h = h;
            init.fps = fps;
            init.den = 1;
            init.ptd = 1;
            init.tune = ULL;
            init.config = cfg;
            e.set_rate(mbps, false)?;
            ok(
                e.api.init.unwrap()(s, (&raw mut e.params.init).cast()),
                "init",
            )?;
            let mut reg: Register = std::mem::zeroed();
            reg.version = ver(4);
            reg.w = w;
            reg.h = h;
            reg.texture = e.texture.as_raw();
            reg.format = ARGB;
            ok(
                e.api.register.unwrap()(s, (&raw mut reg).cast()),
                "register",
            )?;
            e.registered = reg.registered;
            let mut bits: Bitstream = std::mem::zeroed();
            bits.version = ver(1);
            ok(
                e.api.create.unwrap()(s, (&raw mut bits).cast()),
                "bitstream",
            )?;
            e.output = bits.output;
            Ok(e)
        }
    }
    pub fn set_rate(&mut self, mbps: u32, live: bool) -> Result<()> {
        let rate = mbps * 1_000_000;
        let cfg = &mut self._preset.config;
        if live && cfg.average == rate {
            return Ok(());
        }
        cfg.average = rate;
        cfg.maximum = rate;
        cfg.vbv = rate / self.params.init.fps;
        cfg.delay = cfg.vbv;
        self.params.init.config = std::ptr::from_mut(cfg);
        if live {
            unsafe {
                ok(
                    self.api.reconfigure.unwrap()(self.session, (&raw mut *self.params).cast()),
                    "reconfigure",
                )?;
            }
        }
        Ok(())
    }
    pub fn encode(&mut self, number: u64, idr: bool, lost: Option<u64>) -> Result<Vec<u8>> {
        unsafe {
            let s = self.session;
            if let (Some(n), Some(invalidate)) = (lost, self.api.invalidate) {
                // An IDR is authoritative even on drivers without invalidation support.
                invalidate(s, n);
            }
            let mut map: Map = std::mem::zeroed();
            map.version = ver(4);
            map.registered = self.registered;
            ok(self.api.map.unwrap()(s, (&raw mut map).cast()), "map")?;
            let result = (|| {
                let mut pic: Picture = std::mem::zeroed();
                pic.version = ext(6);
                pic.w = self.params.init.width;
                pic.h = self.params.init.height;
                pic.flags = if idr || lost.is_some() { 2 | 4 } else { 0 };
                pic.stamp = number;
                pic.index = number as u32;
                pic.input = map.input;
                pic.output = self.output;
                pic.format = map.format;
                pic.structure = 1;
                ok(self.api.encode.unwrap()(s, (&raw mut pic).cast()), "encode")?;
                let mut lock: Lock = std::mem::zeroed();
                lock.version = ext(1);
                lock.output = self.output;
                ok(self.api.lock.unwrap()(s, (&raw mut lock).cast()), "lock")?;
                let data = if !lock.data.is_null()
                    && (1..=crate::capture::MAX).contains(&(lock.len as usize))
                {
                    Some(std::slice::from_raw_parts(lock.data, lock.len as usize).to_vec())
                } else {
                    None
                };
                ok(self.api.unlock.unwrap()(s, self.output), "unlock")?;
                data.context(crate::i18n::tr("NVENC: пустой кадр"))
            })();
            ok(self.api.unmap.unwrap()(s, map.input), "unmap")?;
            result
        }
    }
}
