//! Scales a BGRA image and converts it to NV12 with two small draws.
//!
//! The D3D11 video processor does the same (`gpu_scaler.rs`), but how much work
//! it costs is up to each driver, and on integrated graphics it takes time away
//! from the game. It remains the fallback for cards that cannot draw on NV12.

use windows::{
    Win32::Graphics::{
        Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        Direct3D11::{
            D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_FLOAT32_MAX,
            D3D11_RENDER_TARGET_VIEW_DESC, D3D11_RENDER_TARGET_VIEW_DESC_0,
            D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC, D3D11_TEX2D_RTV,
            D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_VIEWPORT, ID3D11Device, ID3D11DeviceContext,
            ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11Texture2D,
            ID3D11VertexShader,
        },
        Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM},
    },
    core::Error,
};

/// Compiled from `shaders/nv12.hlsl`; see the commands there.
const VERTEX_SHADER: &[u8] = include_bytes!("shaders/nv12_vs.cso");
const LUMA: &[u8] = include_bytes!("shaders/nv12_luma.cso");
const CHROMA: &[u8] = include_bytes!("shaders/nv12_chroma.cso");
const LUMA_SMALL: &[u8] = include_bytes!("shaders/nv12_luma_small.cso");
const CHROMA_SMALL: &[u8] = include_bytes!("shaders/nv12_chroma_small.cso");

/// Beyond this reduction the shader would skip pixels of the source.
const LARGEST_REDUCTION: u32 = 4;

/// The brightness and color planes of an NV12 texture, to draw on them.
pub struct Nv12Planes {
    luma: ID3D11RenderTargetView,
    chroma: ID3D11RenderTargetView,
}

impl Nv12Planes {
    pub fn new(device: &ID3D11Device, texture: &ID3D11Texture2D) -> Result<Self, String> {
        let plane = |format: DXGI_FORMAT| {
            let desc = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            };
            let mut view = None;
            // SAFETY: the texture belongs to this device and the pointers
            // outlive the call.
            unsafe { device.CreateRenderTargetView(texture, Some(&desc), Some(&mut view)) }
                .map_err(|error| format!("Could not open a plane of an NV12 texture: {error}"))?;
            view.ok_or_else(|| "D3D11 returned no view of an NV12 plane".to_owned())
        };
        Ok(Self {
            luma: plane(DXGI_FORMAT_R8_UNORM)?,
            chroma: plane(DXGI_FORMAT_R8G8_UNORM)?,
        })
    }
}

pub struct Nv12Shader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex: ID3D11VertexShader,
    luma: ID3D11PixelShader,
    chroma: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    output: (u32, u32),
}

impl Nv12Shader {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
    ) -> Result<Self, String> {
        if input.0 > output.0 * LARGEST_REDUCTION || input.1 > output.1 * LARGEST_REDUCTION {
            return Err(format!("{input:?} is too large for {output:?}"));
        }
        // Up to half the size, one bilinear read already uses every pixel.
        let smaller = input.0 > output.0 * 2 || input.1 > output.1 * 2;
        let (luma_code, chroma_code) = if smaller {
            (LUMA_SMALL, CHROMA_SMALL)
        } else {
            (LUMA, CHROMA)
        };
        let failed = |error: Error| format!("Could not create the NV12 shaders: {error}");
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: D3D11_FLOAT32_MAX,
            ..Default::default()
        };
        let (mut vertex, mut luma, mut chroma, mut sampler) = (None, None, None, None);
        // SAFETY: the embedded bytecode is complete and the outputs outlive the
        // calls.
        unsafe {
            device
                .CreateVertexShader(VERTEX_SHADER, None, Some(&mut vertex))
                .map_err(failed)?;
            device
                .CreatePixelShader(luma_code, None, Some(&mut luma))
                .map_err(failed)?;
            device
                .CreatePixelShader(chroma_code, None, Some(&mut chroma))
                .map_err(failed)?;
            device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                .map_err(failed)?;
        }
        let missing = || "D3D11 returned no NV12 shader".to_owned();
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vertex: vertex.ok_or_else(missing)?,
            luma: luma.ok_or_else(missing)?,
            chroma: chroma.ok_or_else(missing)?,
            sampler: sampler.ok_or_else(missing)?,
            output,
        })
    }

    /// Queues the conversion of `source` into `planes`. Other threads use the
    /// same context, so the caller must hold its lock.
    pub fn draw(&self, source: &ID3D11Texture2D, planes: &Nv12Planes) -> Result<(), String> {
        let mut screen = None;
        // SAFETY: `source` belongs to this device and the output outlives the call.
        unsafe {
            self.device
                .CreateShaderResourceView(source, None, Some(&mut screen))
        }
        .map_err(|error| format!("The screen image cannot be read by a shader: {error}"))?;
        let (width, height) = (self.output.0 as f32, self.output.1 as f32);
        let area = |scale: f32| D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width * scale,
            Height: height * scale,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: every resource belongs to the device behind this context, and
        // all of them are unbound at the end because the encoder uses the planes
        // next.
        unsafe {
            let context = &self.context;
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[screen]));
            context.RSSetState(None);
            context.OMSetBlendState(None, None, u32::MAX);
            context.OMSetDepthStencilState(None, 0);
            for (shader, plane, scale) in [
                (&self.luma, &planes.luma, 1.0),
                (&self.chroma, &planes.chroma, 0.5),
            ] {
                context.PSSetShader(shader, None);
                context.RSSetViewports(Some(&[area(scale)]));
                context.OMSetRenderTargets(Some(&[Some(plane.clone())]), None);
                context.Draw(3, 0);
            }
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }
}
