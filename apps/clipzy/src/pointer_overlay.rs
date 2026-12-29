//! Draws the mouse pointer over a captured screen image.
//!
//! Desktop Duplication delivers the screen without the pointer and reports its
//! shape and position separately (`screen_duplication.rs`).

use windows::Win32::Graphics::{
    Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    },
    Dxgi::{
        Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
    },
};

/// Compiled from `shaders/pointer.hlsl`; see the commands there.
const VERTEX_SHADER: &[u8] = include_bytes!("shaders/pointer_vs.cso");
const BLEND_SHADER: &[u8] = include_bytes!("shaders/pointer_blend.cso");
const LOGIC_SHADER: &[u8] = include_bytes!("shaders/pointer_logic.cso");

/// Windows limits pointers to 256 pixels; this only rejects corrupt reports.
const LARGEST_POINTER: u32 = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerKind {
    /// Color with transparency.
    Blend,
    /// `(screen AND alpha) XOR color`, for pointers that invert the screen.
    Logic,
}

/// A pointer shape as BGRA pixels, whatever format Windows used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerShape {
    kind: PointerKind,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl PointerShape {
    pub fn decode(info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) -> Option<Self> {
        let monochrome = info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
        // A monochrome shape stores the AND mask above the XOR mask.
        let height = if monochrome {
            info.Height / 2
        } else {
            info.Height
        };
        let width = info.Width;
        if width == 0 || height == 0 || width > LARGEST_POINTER || height > LARGEST_POINTER {
            return None;
        }
        let pitch = info.Pitch as usize;
        let row_bytes = if monochrome {
            width.div_ceil(8) as usize
        } else {
            width as usize * 4
        };
        if pitch < row_bytes || data.len() < pitch * info.Height as usize {
            return None;
        }

        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        let kind = if monochrome {
            let bit = |row: u32, column: u32| {
                let byte = data[row as usize * pitch + column as usize / 8];
                if byte & (0x80 >> (column % 8)) == 0 {
                    0
                } else {
                    u8::MAX
                }
            };
            for row in 0..height {
                for column in 0..width {
                    let color = bit(row + height, column);
                    pixels.extend([color, color, color, bit(row, column)]);
                }
            }
            PointerKind::Logic
        } else {
            for row in data.chunks(pitch).take(height as usize) {
                pixels.extend_from_slice(&row[..row_bytes]);
            }
            if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                // Alpha is already 0 (replace) or 255 (invert).
                PointerKind::Logic
            } else if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
                PointerKind::Blend
            } else {
                return None;
            }
        };
        Some(Self {
            kind,
            width,
            height,
            pixels,
        })
    }
}

/// Part of the pointer that falls inside the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisiblePart {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
    /// Where that part starts inside the pointer image.
    inside_x: u32,
    inside_y: u32,
}

fn visible_part(position: (i32, i32), size: (u32, u32), screen: (u32, u32)) -> Option<VisiblePart> {
    let clip = |start: i32, length: u32, limit: u32| {
        let start = i64::from(start);
        let first = start.clamp(0, i64::from(limit));
        let last = (start + i64::from(length)).clamp(0, i64::from(limit));
        (first < last).then_some((first as u32, last as u32, (first - start) as u32))
    };
    let (left, right, inside_x) = clip(position.0, size.0, screen.0)?;
    let (top, bottom, inside_y) = clip(position.1, size.1, screen.1)?;
    Some(VisiblePart {
        left,
        top,
        right,
        bottom,
        inside_x,
        inside_y,
    })
}

/// Textures for the current pointer shape.
struct LoadedShape {
    kind: PointerKind,
    size: (u32, u32),
    image: ID3D11ShaderResourceView,
    /// Screen pixels under the pointer, read by the shader and used to erase it.
    background: ID3D11Texture2D,
    background_view: ID3D11ShaderResourceView,
}

pub struct PointerOverlay {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex_shader: ID3D11VertexShader,
    blend_shader: ID3D11PixelShader,
    logic_shader: ID3D11PixelShader,
    shape: Option<LoadedShape>,
    /// Area drawn on the screen image, to restore it before moving the pointer.
    drawn: Option<VisiblePart>,
}

impl PointerOverlay {
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self, String> {
        let failed = |error| format!("Could not create the pointer shaders: {error}");
        let (mut vertex, mut blend, mut logic) = (None, None, None);
        // SAFETY: the embedded bytecode is complete and the outputs outlive the
        // calls.
        unsafe {
            device
                .CreateVertexShader(VERTEX_SHADER, None, Some(&mut vertex))
                .map_err(failed)?;
            device
                .CreatePixelShader(BLEND_SHADER, None, Some(&mut blend))
                .map_err(failed)?;
            device
                .CreatePixelShader(LOGIC_SHADER, None, Some(&mut logic))
                .map_err(failed)?;
        }
        let missing = || "D3D11 returned no pointer shader".to_owned();
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vertex_shader: vertex.ok_or_else(missing)?,
            blend_shader: blend.ok_or_else(missing)?,
            logic_shader: logic.ok_or_else(missing)?,
            shape: None,
            drawn: None,
        })
    }

    /// Creates a shader-readable BGRA texture, optionally with its content.
    fn texture(
        &self,
        size: (u32, u32),
        pixels: Option<&[u8]>,
    ) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
        let failed = |error| format!("Could not create a pointer texture: {error}");
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let content = pixels.map(|pixels| D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: size.0 * 4,
            SysMemSlicePitch: 0,
        });
        let (mut texture, mut view) = (None, None);
        // SAFETY: `pixels` holds width * height * 4 bytes, and every pointer
        // outlives the call that uses it.
        unsafe {
            self.device
                .CreateTexture2D(
                    &desc,
                    content.as_ref().map(std::ptr::from_ref),
                    Some(&mut texture),
                )
                .map_err(failed)?;
            let texture = texture.ok_or("D3D11 returned no pointer texture")?;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .map_err(failed)?;
            Ok((texture, view.ok_or("D3D11 returned no pointer view")?))
        }
    }

    /// Replaces the pointer shape. Call `erase` first if one is drawn.
    pub fn set_shape(&mut self, shape: &PointerShape) -> Result<(), String> {
        let size = (shape.width, shape.height);
        let (_, image) = self.texture(size, Some(&shape.pixels))?;
        let (background, background_view) = self.texture(size, None)?;
        self.drawn = None;
        self.shape = Some(LoadedShape {
            kind: shape.kind,
            size,
            image,
            background,
            background_view,
        });
        Ok(())
    }

    /// Forgets the drawn pointer after the whole screen image was replaced.
    pub fn screen_replaced(&mut self) {
        self.drawn = None;
    }

    /// Restores the screen pixels under the pointer.
    pub fn erase(&mut self, screen: &ID3D11Texture2D) {
        let (Some(part), Some(shape)) = (self.drawn.take(), self.shape.as_ref()) else {
            return;
        };
        let area = D3D11_BOX {
            left: part.inside_x,
            top: part.inside_y,
            front: 0,
            right: part.inside_x + part.right - part.left,
            bottom: part.inside_y + part.bottom - part.top,
            back: 1,
        };
        // SAFETY: `visible_part` keeps both areas inside their textures.
        unsafe {
            self.context.CopySubresourceRegion(
                screen,
                0,
                part.left,
                part.top,
                0,
                &shape.background,
                0,
                Some(&area),
            );
        }
    }

    /// Draws the pointer with its top-left corner at `position`.
    pub fn draw(
        &mut self,
        screen: &ID3D11Texture2D,
        screen_view: &ID3D11RenderTargetView,
        screen_size: (u32, u32),
        position: (i32, i32),
    ) {
        let Some(shape) = self.shape.as_ref() else {
            return;
        };
        let Some(part) = visible_part(position, shape.size, screen_size) else {
            return;
        };
        let area = D3D11_BOX {
            left: part.left,
            top: part.top,
            front: 0,
            right: part.right,
            bottom: part.bottom,
            back: 1,
        };
        let shader = match shape.kind {
            PointerKind::Blend => &self.blend_shader,
            PointerKind::Logic => &self.logic_shader,
        };
        // The viewport has the pointer's size, so the parts outside the screen
        // are clipped by the hardware.
        let viewport = D3D11_VIEWPORT {
            TopLeftX: position.0 as f32,
            TopLeftY: position.1 as f32,
            Width: shape.size.0 as f32,
            Height: shape.size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: `visible_part` keeps the copied area inside both textures, and
        // the resources belong to the device behind this context. Everything is
        // unbound at the end because the screen image is copied next.
        unsafe {
            let context = &self.context;
            context.CopySubresourceRegion(
                &shape.background,
                0,
                part.inside_x,
                part.inside_y,
                0,
                screen,
                0,
                Some(&area),
            );
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex_shader, None);
            context.PSSetShader(shader, None);
            context.PSSetShaderResources(
                0,
                Some(&[
                    Some(shape.image.clone()),
                    Some(shape.background_view.clone()),
                ]),
            );
            context.RSSetState(None);
            context.RSSetViewports(Some(&[viewport]));
            context.OMSetBlendState(None, None, u32::MAX);
            context.OMSetDepthStencilState(None, 0);
            context.OMSetRenderTargets(Some(&[Some(screen_view.clone())]), None);
            context.Draw(3, 0);
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None, None]));
        }
        self.drawn = Some(part);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(kind: i32, width: u32, height: u32, pitch: u32) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind as u32,
            Width: width,
            Height: height,
            Pitch: pitch,
            ..Default::default()
        }
    }

    #[test]
    fn monochrome_shapes_become_and_xor_pixels() {
        // Two rows of masks: AND 01, XOR 10 for the first pixels.
        let shape = PointerShape::decode(
            &info(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0, 4, 2, 4),
            &[0b0011_0000, 0, 0, 0, 0b0101_0000, 0, 0, 0],
        )
        .unwrap();
        assert_eq!((shape.width, shape.height), (4, 1));
        assert_eq!(shape.kind, PointerKind::Logic);
        assert_eq!(
            shape.pixels,
            [
                [0, 0, 0, 0],         // black
                [255, 255, 255, 0],   // white
                [0, 0, 0, 255],       // transparent
                [255, 255, 255, 255], // inverted
            ]
            .concat()
        );
    }

    #[test]
    fn color_shapes_drop_the_row_padding() {
        let data = [1, 2, 3, 4, 9, 9, 9, 9, 5, 6, 7, 8, 9, 9, 9, 9];
        for (kind, expected) in [
            (DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0, PointerKind::Blend),
            (
                DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0,
                PointerKind::Logic,
            ),
        ] {
            let shape = PointerShape::decode(&info(kind, 1, 2, 8), &data).unwrap();
            assert_eq!(shape.kind, expected);
            assert_eq!(shape.pixels, [1, 2, 3, 4, 5, 6, 7, 8]);
        }
    }

    #[test]
    fn invalid_shapes_are_rejected() {
        let color = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0;
        for (info, bytes) in [
            (info(color, 0, 2, 8), 64),
            (info(color, 2, 2, 4), 64),     // pitch shorter than a row
            (info(color, 2, 2, 8), 15),     // truncated data
            (info(color, 5_000, 1, 0), 64), // absurd size
            (info(77, 1, 1, 4), 64),        // unknown type
        ] {
            assert_eq!(
                PointerShape::decode(&info, &vec![0; bytes]),
                None,
                "{info:?}"
            );
        }
    }

    #[test]
    fn only_the_part_inside_the_screen_is_used() {
        let screen = (100, 50);
        let whole = visible_part((10, 20), (32, 16), screen).unwrap();
        assert_eq!(
            (whole.left, whole.top, whole.right, whole.bottom),
            (10, 20, 42, 36)
        );
        assert_eq!((whole.inside_x, whole.inside_y), (0, 0));

        let corner = visible_part((-10, -4), (32, 16), screen).unwrap();
        assert_eq!((corner.left, corner.right, corner.inside_x), (0, 22, 10));
        assert_eq!((corner.top, corner.bottom, corner.inside_y), (0, 12, 4));

        let edge = visible_part((90, 40), (32, 16), screen).unwrap();
        assert_eq!((edge.right, edge.bottom), (100, 50));
        for outside in [(-32, 0), (100, 0), (0, 50), (0, -16)] {
            assert_eq!(visible_part(outside, (32, 16), screen), None);
        }
    }

    /// `cargo test -p clipzy pointer_is_drawn -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a graphics card"]
    fn pointer_is_drawn_and_erased_exactly() {
        use windows::Win32::Graphics::Direct3D11::*;

        const SIZE: u32 = 64;
        let (device, context, _) = windows_capture::d3d11::create_d3d_device_for_capture().unwrap();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: SIZE,
            Height: SIZE,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // Every pixel is different, so a shifted copy cannot pass.
        let original: Vec<u8> = (0..SIZE * SIZE)
            .flat_map(|index| [(index % SIZE) as u8 * 3, (index / SIZE) as u8 * 3, 77, 255])
            .collect();
        let content = D3D11_SUBRESOURCE_DATA {
            pSysMem: original.as_ptr().cast(),
            SysMemPitch: SIZE * 4,
            SysMemSlicePitch: 0,
        };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let (mut screen, mut view, mut staging) = (None, None, None);
        unsafe {
            device
                .CreateTexture2D(&desc, Some(&content), Some(&mut screen))
                .unwrap();
            device
                .CreateRenderTargetView(screen.as_ref().unwrap(), None, Some(&mut view))
                .unwrap();
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .unwrap();
        }
        let (screen, view, staging) = (screen.unwrap(), view.unwrap(), staging.unwrap());
        let read = || unsafe {
            context.CopyResource(&staging, &screen);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let rows = (0..SIZE as usize)
                .flat_map(|row| {
                    let start = mapped
                        .pData
                        .cast::<u8>()
                        .add(row * mapped.RowPitch as usize);
                    std::slice::from_raw_parts(start, SIZE as usize * 4).to_vec()
                })
                .collect::<Vec<u8>>();
            context.Unmap(&staging, 0);
            rows
        };

        // 8x8 shapes with a different value in every pixel.
        let color: Vec<u8> = (0..64_u8)
            .flat_map(|index| [index * 4, 255 - index * 4, index, index * 4])
            .collect();
        let masked: Vec<u8> = (0..64_u8)
            .flat_map(|index| {
                [
                    index,
                    index * 2,
                    index * 3,
                    if index % 2 == 0 { 0 } else { 255 },
                ]
            })
            .collect();
        let mut overlay = PointerOverlay::new(&device, &context).unwrap();
        for (kind, pixels) in [
            (DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0, &color),
            (DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0, &masked),
        ] {
            let shape = PointerShape::decode(&info(kind, 8, 8, 32), pixels).unwrap();
            overlay.set_shape(&shape).unwrap();
            for position in [(20, 30), (-3, -5), (60, 59), (0, 0)] {
                overlay.draw(&screen, &view, (SIZE, SIZE), position);
                let mut expected = original.clone();
                for row in 0..8_i32 {
                    for column in 0..8_i32 {
                        let (x, y) = (position.0 + column, position.1 + row);
                        if !(0..SIZE as i32).contains(&x) || !(0..SIZE as i32).contains(&y) {
                            continue;
                        }
                        let source = &pixels[(row * 8 + column) as usize * 4..][..4];
                        let target = &mut expected[(y * SIZE as i32 + x) as usize * 4..][..4];
                        for channel in 0..3 {
                            target[channel] = if shape.kind == PointerKind::Blend {
                                let alpha = f32::from(source[3]) / 255.0;
                                (f32::from(target[channel]) * (1.0 - alpha)
                                    + f32::from(source[channel]) * alpha)
                                    .round() as u8
                            } else {
                                (target[channel] & source[3]) ^ source[channel]
                            };
                        }
                    }
                }
                let worst = read()
                    .iter()
                    .zip(&expected)
                    .map(|(actual, expected)| actual.abs_diff(*expected))
                    .max();
                assert!(worst <= Some(1), "{kind} at {position:?}: {worst:?}");
                overlay.erase(&screen);
                assert!(read() == original, "{kind} at {position:?} left a trace");
            }
        }
    }
}
