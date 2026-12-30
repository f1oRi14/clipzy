//! Scales the screen images and converts their colors on the graphics card.
//!
//! Smaller images are cheaper to encode and to copy. If the video has the size of the
//! monitor there is nothing to scale.

mod pool;

use std::{
    mem::ManuallyDrop,
    sync::atomic::{AtomicBool, Ordering},
};

use parking_lot::Mutex;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::{BOOL, Interface};

use crate::{
    gpu_timing::{GpuStepTime, GpuStepTimer},
    nv12_shader::{Nv12Planes, Nv12Shader},
};

pub use pool::GpuNv12PoolLedger;

// Bits of D3D11_VIDEO_PROCESSOR_COLOR_SPACE: YCbCr_Matrix is bit 2, and
// Nominal_Range occupies bits 4-5 with 1 meaning 16-235.
const COLOR_SPACE_BT709_MATRIX: u32 = 1 << 2;
const COLOR_SPACE_STUDIO_RANGE: u32 = 1 << 4;

/// Size of the video for a monitor, keeping its proportions. Both sides are even,
/// as H.264 needs. `None` if the monitor is not larger than the target.
pub fn scaled_output_dimensions(
    native_width: u32,
    native_height: u32,
    target_height: u32,
) -> Option<(u32, u32)> {
    let target_height = target_height & !1;
    if native_width == 0 || native_height == 0 || target_height == 0 {
        return None;
    }
    if target_height >= native_height {
        return None;
    }
    let exact_width = f64::from(native_width) * f64::from(target_height) / f64::from(native_height);
    let width = ((exact_width / 2.0).round() as u32)
        .saturating_mul(2)
        .max(2);
    Some((width, target_height))
}

/// Scales images to a fixed size with the video processor of the graphics card.
pub struct GpuScaler {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    output_desc: D3D11_TEXTURE2D_DESC,
    input_width: u32,
    input_height: u32,
}

impl GpuScaler {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
    ) -> Result<Self, String> {
        let video_device: ID3D11VideoDevice = device.cast().map_err(|error| {
            format!("The capture D3D11 device does not expose a video device: {error}")
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|error| {
            format!("The capture D3D11 context does not expose a video context: {error}")
        })?;

        let frame_rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: frame_rate,
            InputWidth: input_width,
            InputHeight: input_height,
            OutputFrameRate: frame_rate,
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: `content` is a fully initialized descriptor.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
            .map_err(|error| format!("Could not create the video processor enumerator: {error}"))?;

        // SAFETY: plain capability query on the enumerator created above.
        let support = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
            .map_err(|error| {
            format!("Could not query video processor BGRA support: {error}")
        })?;
        let required = (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0
            | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0) as u32;
        if support & required != required {
            return Err(format!(
                "The video processor cannot use BGRA8 as both input and output (support flags {support:#x})"
            ));
        }

        // SAFETY: rate conversion index 0 always exists.
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|error| format!("Could not create the video processor: {error}"))?;

        let output_desc = D3D11_TEXTURE2D_DESC {
            Width: output_width,
            Height: output_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output_texture = None;
        // SAFETY: `output_desc` is valid and `output_texture` receives the result.
        unsafe { device.CreateTexture2D(&output_desc, None, Some(&mut output_texture)) }
            .map_err(|error| format!("Could not allocate the scaled output texture: {error}"))?;
        let output_texture =
            output_texture.ok_or_else(|| "D3D11 returned no scaled output texture".to_owned())?;

        let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        // SAFETY: the texture, enumerator and descriptor are valid and compatible.
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &output_texture,
                &enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|error| format!("Could not create the video processor output view: {error}"))?;
        let output_view = output_view
            .ok_or_else(|| "D3D11 returned no video processor output view".to_owned())?;

        // The same colors on both sides: this only changes the size.
        let color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        let rectangle = RECT {
            left: 0,
            top: 0,
            right: output_width as i32,
            bottom: output_height as i32,
        };
        // SAFETY: configures the processor created above; every pointer outlives the calls.
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &color_space);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &color_space);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&rectangle as *const RECT),
            );
            video_context.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&rectangle as *const RECT),
            );
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            output_texture,
            output_view,
            output_desc,
            input_width,
            input_height,
        })
    }

    /// The scaled image. The next `scale` call replaces it.
    pub fn output_texture(&self) -> &ID3D11Texture2D {
        &self.output_texture
    }

    pub fn output_desc(&self) -> D3D11_TEXTURE2D_DESC {
        self.output_desc
    }

    /// Whether this scaler was built for source frames of this size.
    pub fn accepts_input(&self, width: u32, height: u32) -> bool {
        self.input_width == width && self.input_height == height
    }

    /// Scales `source` into the output texture, without waiting for the graphics card.
    pub fn scale(&self, source: &ID3D11Texture2D) -> Result<(), String> {
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        // SAFETY: `source` is the current WGC frame texture on the same device.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|error| format!("Could not create the video processor input view: {error}"))?;
        let input_view =
            input_view.ok_or_else(|| "D3D11 returned no video processor input view".to_owned())?;

        let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL::from(true),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        }];
        // SAFETY: the stream array and the views it references outlive the call.
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
        };
        // The stream holds the input view in a ManuallyDrop; release it here.
        for stream in streams {
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
        }
        result.map_err(|error| format!("GPU scaling (VideoProcessorBlt) failed: {error}"))
    }
}

/// Converts BGRA images to NV12, the format of the encoders, and scales them in the same
/// pass. `convert` always uses the same output; `convert_into` writes to a surface made
/// with `create_surface`.
pub struct GpuNv12Converter {
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_texture: ID3D11Texture2D,
    output_desc: D3D11_TEXTURE2D_DESC,
    output_view: ID3D11VideoProcessorOutputView,
    output_planes: Option<Nv12Planes>,
    /// Converts with less work than the video processor, where the card can.
    shader: Option<Nv12Shader>,
    shader_failed: AtomicBool,
    timer: Mutex<Option<GpuStepTimer>>,
    input_size: (u32, u32),
    fps: u32,
}

/// Keeps other threads out of a Direct3D context during a group of commands.
struct ContextLock(Option<ID3D11Multithread>);

impl ContextLock {
    fn new(context: &ID3D11DeviceContext) -> Self {
        let lock = context.cast::<ID3D11Multithread>().ok();
        if let Some(lock) = lock.as_ref() {
            // SAFETY: balanced by `drop`. Without multithread protection this
            // does nothing, and then only one thread uses the context.
            unsafe { lock.Enter() };
        }
        Self(lock)
    }
}

impl Drop for ContextLock {
    fn drop(&mut self) {
        if let Some(lock) = self.0.as_ref() {
            // SAFETY: entered by `new` on this same thread.
            unsafe { lock.Leave() };
        }
    }
}

/// Lets a test measure the video processor.
fn video_processor_forced() -> bool {
    cfg!(test) && std::env::var_os("CLIPZY_TEST_VIDEO_PROCESSOR").is_some()
}

/// An NV12 image with the view that the video processor needs to write to it.
pub struct GpuNv12Surface {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    planes: Option<Nv12Planes>,
}

impl GpuNv12Surface {
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

impl GpuNv12Converter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        Self::with_input_size(device, context, (width, height), width, height, fps)
    }

    /// Like `new`, for source images of another size.
    pub fn with_input_size(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input_size: (u32, u32),
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!(
                "BGRA-to-NV12 conversion requires non-zero even dimensions; received {width}x{height}"
            ));
        }
        if input_size.0 == 0 || input_size.1 == 0 {
            return Err("BGRA-to-NV12 conversion requires a non-empty source".to_owned());
        }

        let video_device: ID3D11VideoDevice = device.cast().map_err(|error| {
            format!("The capture D3D11 device does not expose a video device: {error}")
        })?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|error| {
            format!("The capture D3D11 context does not expose a video context: {error}")
        })?;
        if fps == 0 {
            return Err("BGRA-to-NV12 conversion requires a positive frame rate".to_owned());
        }
        let frame_rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: frame_rate,
            InputWidth: input_size.0,
            InputHeight: input_size.1,
            OutputFrameRate: frame_rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator =
            unsafe { video_device.CreateVideoProcessorEnumerator(&content) }.map_err(|error| {
                format!("Could not create BGRA-to-NV12 video processor enumerator: {error}")
            })?;

        let bgra_support =
            unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
                .map_err(|error| format!("Could not query BGRA input support: {error}"))?;
        if bgra_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 {
            return Err(format!(
                "D3D11 video processor does not support BGRA input (flags {bgra_support:#x})"
            ));
        }

        let nv12_support = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }
            .map_err(|error| format!("Could not query NV12 output support: {error}"))?;
        if nv12_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            return Err(format!(
                "D3D11 video processor does not support NV12 output (flags {nv12_support:#x})"
            ));
        }

        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|error| format!("Could not create BGRA-to-NV12 video processor: {error}"))?;
        let output_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output_texture = None;
        unsafe { device.CreateTexture2D(&output_desc, None, Some(&mut output_texture)) }
            .map_err(|error| format!("Could not allocate the NV12 output texture: {error}"))?;
        let output_texture =
            output_texture.ok_or_else(|| "D3D11 returned no NV12 output texture".to_owned())?;

        let output_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &output_texture,
                &enumerator,
                &output_view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|error| format!("Could not create the NV12 output view: {error}"))?;
        let output_view =
            output_view.ok_or_else(|| "D3D11 returned no NV12 output view".to_owned())?;

        // The desktop is full-range RGB, which is the all-zero description.
        let source_color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        // The encoded stream declares BT.709 studio range, the convention every
        // player assumes for HD video. The default output matrix is BT.601.
        let output_color_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: COLOR_SPACE_BT709_MATRIX | COLOR_SPACE_STUDIO_RANGE,
        };
        let rectangle = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &source_color_space);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output_color_space);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamDestRect(
                &processor,
                0,
                true,
                Some(&rectangle as *const RECT),
            );
            video_context.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&rectangle as *const RECT),
            );
        }

        let shader = match Nv12Shader::new(device, context, input_size, (width, height)) {
            _ if video_processor_forced() => None,
            Ok(shader) => Some(shader),
            Err(error) => {
                tracing::info!(%error, "The video processor converts the screen images");
                None
            }
        };
        let output_planes = shader
            .as_ref()
            .and_then(|_| Nv12Planes::new(device, &output_texture).ok());

        Ok(Self {
            output_planes,
            shader,
            shader_failed: AtomicBool::new(false),
            timer: Mutex::new(GpuStepTimer::new(device, context)),
            device: device.clone(),
            device_context: context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            output_texture,
            output_desc,
            output_view,
            input_size,
            fps,
        })
    }

    pub fn accepts_input(&self, width: u32, height: u32) -> bool {
        self.input_size == (width, height)
    }

    /// The same conversion for source images of another size. `surfaces` keep
    /// their textures and get the output views the new converter needs.
    pub fn resized_input(
        &self,
        input_size: (u32, u32),
        surfaces: &mut [GpuNv12Surface],
    ) -> Result<Self, String> {
        let converter = Self::with_input_size(
            &self.device,
            &self.device_context,
            input_size,
            self.output_desc.Width,
            self.output_desc.Height,
            self.fps,
        )?;
        let views = surfaces
            .iter()
            .map(|surface| converter.create_output_view(&surface.texture))
            .collect::<Result<Vec<_>, _>>()?;
        for (surface, view) in surfaces.iter_mut().zip(views) {
            surface.output_view = view;
        }
        Ok(converter)
    }

    pub fn output_texture(&self) -> &ID3D11Texture2D {
        &self.output_texture
    }

    pub fn output_desc(&self) -> D3D11_TEXTURE2D_DESC {
        self.output_desc
    }

    /// Creates a surface with these bind flags. The video processor also writes to it.
    pub fn create_surface(&self, bind_flags: u32) -> Result<GpuNv12Surface, String> {
        let mut desc = self.output_desc;
        desc.BindFlags = bind_flags | D3D11_BIND_RENDER_TARGET.0 as u32;
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(
            |error| format!("Could not allocate an independent NV12 output surface: {error}"),
        )?;
        let texture = texture
            .ok_or_else(|| "D3D11 returned no independent NV12 output surface".to_owned())?;
        let output_view = self.create_output_view(&texture)?;
        // Without planes the video processor converts into this surface.
        let planes = Nv12Planes::new(&self.device, &texture)
            .inspect_err(|error| tracing::debug!(%error, "This card cannot draw on NV12"))
            .ok();
        Ok(GpuNv12Surface {
            texture,
            output_view,
            planes,
        })
    }

    fn create_output_view(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView, String> {
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view = None;
        // SAFETY: the texture, enumerator and descriptor are valid and compatible.
        unsafe {
            self.video_device.CreateVideoProcessorOutputView(
                texture,
                &self.enumerator,
                &view_desc,
                Some(&mut output_view),
            )
        }
        .map_err(|error| {
            format!("Could not create an output view for an independent NV12 surface: {error}")
        })?;
        output_view.ok_or_else(|| {
            "D3D11 returned no output view for an independent NV12 surface".to_owned()
        })
    }

    /// Copies an already converted image into another surface.
    pub fn copy_surface(&self, source: &GpuNv12Surface, destination: &GpuNv12Surface) {
        // SAFETY: both textures were created by `create_surface` with the same
        // size, format and device.
        unsafe {
            self.device_context
                .CopyResource(&destination.texture, &source.texture)
        };
    }
    /// Converts an image into the output of the converter.
    pub fn convert(&self, source: &ID3D11Texture2D) -> Result<(), String> {
        self.convert_with_output_view(source, &self.output_view, self.output_planes.as_ref())
    }

    /// Converts an image into another surface.
    pub fn convert_into(
        &self,
        source: &ID3D11Texture2D,
        destination: &GpuNv12Surface,
    ) -> Result<(), String> {
        self.convert_with_output_view(
            source,
            &destination.output_view,
            destination.planes.as_ref(),
        )
    }

    /// How the images are converted, for the log.
    pub fn method(&self) -> &'static str {
        if self.shader.is_some()
            && self.output_planes.is_some()
            && !self.shader_failed.load(Ordering::Relaxed)
        {
            "shader"
        } else {
            "video processor"
        }
    }

    /// Work of the graphics card per conversion since the last call.
    pub fn take_gpu_time(&self) -> GpuStepTime {
        self.timer
            .lock()
            .as_mut()
            .map(GpuStepTimer::take)
            .unwrap_or_default()
    }

    /// Sends the work to the graphics card before someone else uses the result.
    pub fn flush(&self) {
        unsafe { self.device_context.Flush() };
    }

    fn convert_with_output_view(
        &self,
        source: &ID3D11Texture2D,
        output_view: &ID3D11VideoProcessorOutputView,
        planes: Option<&Nv12Planes>,
    ) -> Result<(), String> {
        let _lock = ContextLock::new(&self.device_context);
        let mut timer = self.timer.lock();
        if let Some(timer) = timer.as_mut() {
            timer.begin();
        }
        let result = self.queue_conversion(source, output_view, planes);
        if let Some(timer) = timer.as_mut() {
            timer.end();
        }
        result
    }

    fn queue_conversion(
        &self,
        source: &ID3D11Texture2D,
        output_view: &ID3D11VideoProcessorOutputView,
        planes: Option<&Nv12Planes>,
    ) -> Result<(), String> {
        if let (Some(shader), Some(planes), false) = (
            self.shader.as_ref(),
            planes,
            self.shader_failed.load(Ordering::Relaxed),
        ) {
            match shader.draw(source, planes) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(%error, "The video processor converts the screen images from now on");
                    self.shader_failed.store(true, Ordering::Relaxed);
                }
            }
        }
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|error| {
            format!("Could not create BGRA input view for NV12 conversion: {error}")
        })?;
        let input_view = input_view
            .ok_or_else(|| "D3D11 returned no BGRA input view for NV12 conversion".to_owned())?;
        let streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL::from(true),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        }];
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&self.processor, output_view, 0, &streams)
        };
        for stream in streams {
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
        }
        result.map_err(|error| format!("GPU BGRA-to-NV12 VideoProcessorBlt failed: {error}"))
    }
}

#[cfg(test)]
mod tests;
