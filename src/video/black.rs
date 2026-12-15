//! Only a one-word predicate crosses to the CPU. The captured image stays on the GPU.
use anyhow::Result;
use windows::{
    Win32::Graphics::{Direct3D::Fxc::D3DCompile, Direct3D11::*, Dxgi::Common::*},
    core::s,
};
const CHECK: &[u8] = br"
Texture2D<float4> image : register(t0);
RWTexture2D<uint> result : register(u0);
groupshared uint light;
[numthreads(16,16,1)]
void main(uint3 pos:SV_DispatchThreadID,uint i:SV_GroupIndex){
    if(i==0)light=0;
    GroupMemoryBarrierWithGroupSync();
    if(any(image.Load(int3(pos.xy,0)).rgb>0)) InterlockedOr(light,1);
    GroupMemoryBarrierWithGroupSync();
    if(i==0 && light) InterlockedOr(result[uint2(0,0)],1);
}";
pub struct Check {
    ctx: ID3D11DeviceContext,
    shader: ID3D11ComputeShader,
    input: ID3D11ShaderResourceView,
    result: ID3D11Texture2D,
    view: ID3D11UnorderedAccessView,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}
impl Check {
    pub fn new(dev: &ID3D11Device, tex: &ID3D11Texture2D) -> Result<Self> {
        unsafe {
            let mut code = None;
            D3DCompile(
                CHECK.as_ptr().cast(),
                CHECK.len(),
                None,
                None,
                None,
                s!("main"),
                s!("cs_5_0"),
                0,
                0,
                &mut code,
                None,
            )?;
            let code = code.unwrap();
            let mut shader = None;
            dev.CreateComputeShader(
                std::slice::from_raw_parts(code.GetBufferPointer().cast(), code.GetBufferSize()),
                None,
                Some(&mut shader),
            )?;
            let mut input = None;
            dev.CreateShaderResourceView(tex, None, Some(&mut input))?;
            let mut size = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut size);
            let mut d = D3D11_TEXTURE2D_DESC {
                Width: 1,
                Height: 1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R32_UINT,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: D3D11_BIND_UNORDERED_ACCESS.0 as u32,
                ..Default::default()
            };
            let mut result = None;
            dev.CreateTexture2D(&d, None, Some(&mut result))?;
            let result = result.unwrap();
            let mut view = None;
            dev.CreateUnorderedAccessView(&result, None, Some(&mut view))?;
            d.BindFlags = 0;
            d.Usage = D3D11_USAGE_STAGING;
            d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut staging = None;
            dev.CreateTexture2D(&d, None, Some(&mut staging))?;
            Ok(Self {
                ctx: dev.GetImmediateContext()?,
                shader: shader.unwrap(),
                input: input.unwrap(),
                result,
                view: view.unwrap(),
                staging: staging.unwrap(),
                width: size.Width,
                height: size.Height,
            })
        }
    }
    pub fn submit(&self) {
        unsafe {
            self.ctx.ClearUnorderedAccessViewUint(&self.view, &[0; 4]);
            self.ctx.CSSetShader(&self.shader, None);
            self.ctx
                .CSSetShaderResources(0, Some(&[Some(self.input.clone())]));
            self.ctx
                .CSSetUnorderedAccessViews(0, 1, Some(&Some(self.view.clone())), None);
            self.ctx
                .Dispatch(self.width.div_ceil(16), self.height.div_ceil(16), 1);
            self.ctx.CSSetShaderResources(0, Some(&[None]));
            self.ctx.CSSetUnorderedAccessViews(0, 1, Some(&None), None);
            self.ctx.CopyResource(&self.staging, &self.result);
        }
    }
    pub fn black(&self) -> Result<bool> {
        unsafe {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let value = *map.pData.cast::<u32>();
            self.ctx.Unmap(&self.staging, 0);
            Ok(value == 0)
        }
    }
}
