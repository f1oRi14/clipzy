//! Draws the notification with transparency, ready for a layered window.

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, POINT, RECT, SIZE},
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_GRADIENT_STOP,
                    D2D1_PIXEL_FORMAT,
                },
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_EXTEND_MODE_CLAMP,
                D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_GAMMA_2_2,
                D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES,
                D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT,
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget,
                ID2D1Factory, ID2D1GradientStopCollection, ID2D1SolidColorBrush,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_ISOLATED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT, DWRITE_LINE_METRICS, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE,
                DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory5,
                IDWriteFontCollection1, IDWriteInMemoryFontFileLoader, IDWriteTextLayout,
                IDWriteTextLayout1,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
                CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
                HBITMAP, HDC, SelectObject,
            },
        },
        UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
    },
    core::{HSTRING, Interface, Result, w},
};
use windows_numerics::Vector2;

use crate::monitors::Area;

const NAME_FONT: &[u8] = include_bytes!("../../../../assets/fonts/Prompt-Bold.ttf");
const TEXT_FONT: &[u8] = include_bytes!("../../../../assets/fonts/InterDisplay-SemiBold.otf");

/// Empty room around the panel, for its shadow. Like every other size here, in
/// units of 1/96 of an inch.
pub(super) const MARGIN: f32 = 24.0;
const HEIGHT: f32 = 38.0;
const CORNER: f32 = 11.0;
const PADDING: f32 = 14.0;
const NAME_SIZE: f32 = 17.5;
const TEXT_SIZE: f32 = 11.0;
const DOT_RADIUS: f32 = 2.2;
const GLOW_RADIUS: f32 = 14.0;
const DETAIL_GAP: f32 = 7.0;

pub(super) type Rgb = u32;
const PANEL: Rgb = 0x0014_1416;
const NAME: Rgb = 0x00F7_F7F7;
const TEXT: Rgb = 0x00ED_EDED;
const DETAIL: Rgb = 0x008A_8A91;
const LINE: Rgb = 0x003A_3A3F;

/// What a notification says.
pub(super) struct Content<'a> {
    pub(super) text: &'a str,
    /// Goes after the text, dimmer. It can be empty.
    pub(super) detail: &'a str,
    /// Of the dot, once it is lit.
    pub(super) light: Rgb,
}

pub(super) struct Picture {
    target: ID2D1DCRenderTarget,
    canvas: Canvas,
    size: SIZE,
    /// Without the margin.
    width: f32,
    name: Line,
    text: Line,
    detail: Line,
    light: Rgb,
    _fonts: Fonts,
}

impl Picture {
    /// `scale` is 1 on a screen at 100 %.
    pub(super) fn new(content: &Content<'_>, scale: f32) -> Result<Self> {
        let fonts = Fonts::new()?;
        let name = fonts.line("clipzy", Font::Name)?;
        let text = fonts.line(content.text, Font::Text)?;
        let detail = fonts.line(content.detail, Font::Text)?;
        let mut width = Places::new(&name).text + text.width + PADDING;
        if detail.width > 0.0 {
            width += DETAIL_GAP + detail.width;
        }
        let pixels = |length: f32| ((length + 2.0 * MARGIN) * scale).ceil() as i32;
        let size = SIZE {
            cx: pixels(width),
            cy: pixels(HEIGHT),
        };
        let canvas = Canvas::new(size)?;
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            // The graphics card is for the game, and this is tiny.
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0 * scale,
            dpiY: 96.0 * scale,
            ..Default::default()
        };
        let area = RECT {
            left: 0,
            top: 0,
            right: size.cx,
            bottom: size.cy,
        };
        // SAFETY: the canvas lives as long as the target that draws in it.
        let target = unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let target = factory.CreateDCRenderTarget(&properties)?;
            target.BindDC(canvas.dc, &area)?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target
        };
        Ok(Self {
            target,
            canvas,
            size,
            width,
            name,
            text,
            detail,
            light: content.light,
            _fonts: fonts,
        })
    }

    pub(super) fn size(&self) -> SIZE {
        self.size
    }

    /// `lit` goes from 0, with the dot off, to 1.
    pub(super) fn draw(&self, lit: f32) -> Result<()> {
        // SAFETY: everything is drawn between BeginDraw and EndDraw, on the
        // thread that created the target.
        unsafe {
            self.target.BeginDraw();
            self.target.Clear(None);
            let drawn = self.draw_parts(lit);
            self.target.EndDraw(None, None)?;
            drawn
        }
    }

    unsafe fn draw_parts(&self, lit: f32) -> Result<()> {
        let target = &self.target;
        let places = Places::new(&self.name);
        unsafe {
            self.draw_shadow()?;
            let panel = self.panel(0.0, 0.0);
            target.FillRoundedRectangle(&panel, &self.brush(color(PANEL, 0.97))?);

            let dot = Vector2 {
                X: MARGIN + places.dot,
                Y: places.name_baseline - DOT_RADIUS,
            };
            let glow = target.CreateRadialGradientBrush(
                &D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                    center: dot,
                    gradientOriginOffset: Vector2::default(),
                    radiusX: GLOW_RADIUS,
                    radiusY: GLOW_RADIUS,
                },
                None,
                &self.stops(&[
                    (0.0, color(self.light, 0.55 * lit)),
                    (0.25, color(self.light, 0.26 * lit)),
                    (0.6, color(self.light, 0.06 * lit)),
                    (1.0, color(self.light, 0.0)),
                ])?,
            )?;
            target.FillEllipse(&circle(dot, GLOW_RADIUS), &glow);
            let dot_color = mix(LINE, self.light, lit);
            target.FillEllipse(&circle(dot, DOT_RADIUS), &self.brush(dot_color)?);

            // Light from above, on the edge.
            let edge = target.CreateLinearGradientBrush(
                &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: Vector2 { X: 0.0, Y: MARGIN },
                    endPoint: Vector2 {
                        X: 0.0,
                        Y: MARGIN + HEIGHT,
                    },
                },
                None,
                &self.stops(&[(0.0, color(0xFF_FFFF, 0.18)), (1.0, color(0xFF_FFFF, 0.05))])?,
            )?;
            target.DrawRoundedRectangle(&self.panel(-0.5, 0.0), &edge, 1.0, None);

            let middle = MARGIN + HEIGHT / 2.0;
            let line = D2D_RECT_F {
                left: MARGIN + places.line,
                top: middle - 7.0,
                right: MARGIN + places.line + 1.0,
                bottom: middle + 7.0,
            };
            target.FillRectangle(&line, &self.brush(color(LINE, 1.0))?);

            let detail_x = places.text + self.text.width + DETAIL_GAP;
            let text_baseline = places.text_baseline;
            for (line, x, baseline, rgb) in [
                (&self.name, places.name, places.name_baseline, NAME),
                (&self.text, places.text, text_baseline, TEXT),
                (&self.detail, detail_x, text_baseline, DETAIL),
            ] {
                let origin = Vector2 {
                    X: MARGIN + x,
                    Y: baseline - line.baseline,
                };
                let brush = self.brush(color(rgb, 1.0))?;
                target.DrawTextLayout(origin, &line.layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
        }
        Ok(())
    }

    /// Many faint shapes, each one a little larger, look like a blurred one.
    unsafe fn draw_shadow(&self) -> Result<()> {
        const LAYERS: u8 = 16;
        unsafe {
            let brush = self.brush(color(0, 0.026))?;
            for layer in 0..LAYERS {
                let shape = self.panel(f32::from(layer) - 1.0, 5.0);
                self.target.FillRoundedRectangle(&shape, &brush);
            }
        }
        Ok(())
    }

    fn panel(&self, grow: f32, down: f32) -> D2D1_ROUNDED_RECT {
        D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: MARGIN - grow,
                top: MARGIN - grow + down,
                right: MARGIN + self.width + grow,
                bottom: MARGIN + HEIGHT + grow + down,
            },
            radiusX: CORNER + grow,
            radiusY: CORNER + grow,
        }
    }

    unsafe fn brush(&self, color: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
        unsafe { self.target.CreateSolidColorBrush(&color, None) }
    }

    unsafe fn stops(&self, stops: &[(f32, D2D1_COLOR_F)]) -> Result<ID2D1GradientStopCollection> {
        let stops: Vec<_> = stops
            .iter()
            .map(|&(position, color)| D2D1_GRADIENT_STOP { position, color })
            .collect();
        unsafe {
            self.target
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        }
    }

    /// Puts the picture in a layered window, without the part that does not fit in
    /// `screen`: the shadow would show on the next monitor. `opacity` goes from 0 to 1.
    pub(super) fn show(&self, window: HWND, at: POINT, screen: &Area, opacity: f32) -> Result<()> {
        let from = POINT {
            x: (screen.left - at.x).max(0),
            y: (screen.top - at.y).max(0),
        };
        let size = SIZE {
            cx: self.size.cx.min(screen.right - at.x) - from.x,
            cy: self.size.cy.min(screen.bottom - at.y) - from.y,
        };
        let at = POINT {
            x: at.x + from.x,
            y: at.y + from.y,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: (opacity * 255.0).round() as u8,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        // SAFETY: every pointer lives until the call returns.
        unsafe {
            UpdateLayeredWindow(
                window,
                None,
                Some(&at),
                Some(&size),
                Some(self.canvas.dc),
                Some(&from),
                COLORREF::default(),
                Some(&blend),
                ULW_ALPHA,
            )
        }
    }
}

/// Where each part goes: from the left of the panel, except the baselines, which
/// are from the top of the picture.
struct Places {
    name: f32,
    dot: f32,
    line: f32,
    text: f32,
    name_baseline: f32,
    text_baseline: f32,
}

impl Places {
    fn new(name: &Line) -> Self {
        let middle = MARGIN + HEIGHT / 2.0;
        let dot = PADDING + name.width + 1.0 + DOT_RADIUS;
        let line = dot + DOT_RADIUS + 11.0;
        Self {
            name: PADDING,
            dot,
            line,
            text: line + 12.0,
            name_baseline: middle + 4.6,
            text_baseline: middle + 4.1,
        }
    }
}

/// A bitmap in memory that both GDI and Direct2D can use.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
}

impl Canvas {
    fn new(size: SIZE) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                // Negative: the first row is the top one.
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: `info` and `pixels` outlive the calls. Drop frees both objects.
        unsafe {
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            let dc = CreateCompatibleDC(None);
            SelectObject(dc, bitmap.into());
            Ok(Self { dc, bitmap })
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: both were created by `new`. Without its DC, nothing uses the
        // bitmap.
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

#[derive(Clone, Copy)]
enum Font {
    Name,
    Text,
}

/// The fonts of the window, which are not installed in Windows.
struct Fonts {
    factory: IDWriteFactory5,
    loader: IDWriteInMemoryFontFileLoader,
    collection: IDWriteFontCollection1,
}

impl Fonts {
    fn new() -> Result<Self> {
        // SAFETY: the fonts are part of the program, so they are always valid.
        unsafe {
            let factory: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED)?;
            let loader = factory.CreateInMemoryFontFileLoader()?;
            factory.RegisterFontFileLoader(&loader)?;
            let builder = factory.CreateFontSetBuilder()?;
            for font in [NAME_FONT, TEXT_FONT] {
                let data = font.as_ptr().cast();
                let file = loader.CreateInMemoryFontFileReference(
                    &factory,
                    data,
                    font.len() as u32,
                    None,
                )?;
                builder.AddFontFile(&file)?;
            }
            let collection = factory.CreateFontCollectionFromFontSet(&builder.CreateFontSet()?)?;
            Ok(Self {
                factory,
                loader,
                collection,
            })
        }
    }

    fn line(&self, text: &str, font: Font) -> Result<Line> {
        let (family, weight, size, spacing) = match font {
            Font::Name => (w!("Prompt"), 700, NAME_SIZE, 0.0),
            Font::Text => (w!("Inter Display"), 600, TEXT_SIZE, 0.3),
        };
        let text = HSTRING::from(text);
        // SAFETY: every pointer lives until its call returns.
        unsafe {
            let format = self.factory.CreateTextFormat(
                family,
                &self.collection,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let layout = self.factory.CreateTextLayout(&text, &format, 0.0, 0.0)?;
            let all = DWRITE_TEXT_RANGE {
                startPosition: 0,
                length: text.len() as u32,
            };
            layout
                .cast::<IDWriteTextLayout1>()?
                .SetCharacterSpacing(0.0, spacing, 0.0, all)?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let mut line = [DWRITE_LINE_METRICS::default()];
            layout.GetLineMetrics(Some(&mut line), &mut 0)?;
            Ok(Line {
                layout,
                width: metrics.widthIncludingTrailingWhitespace,
                baseline: line[0].baseline,
            })
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        // SAFETY: `new` registered the loader in this same factory.
        let _ = unsafe { self.factory.UnregisterFontFileLoader(&self.loader) };
    }
}

struct Line {
    layout: IDWriteTextLayout,
    width: f32,
    /// From the top of the layout.
    baseline: f32,
}

fn color(rgb: Rgb, alpha: f32) -> D2D1_COLOR_F {
    let part = |shift: u32| ((rgb >> shift) & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F {
        r: part(16),
        g: part(8),
        b: part(0),
        a: alpha,
    }
}

/// Between two colors; `part` goes from 0 to 1.
fn mix(from: Rgb, to: Rgb, part: f32) -> D2D1_COLOR_F {
    let (from, to) = (color(from, 1.0), color(to, 1.0));
    let between = |a: f32, b: f32| a + (b - a) * part;
    D2D1_COLOR_F {
        r: between(from.r, to.r),
        g: between(from.g, to.g),
        b: between(from.b, to.b),
        a: 1.0,
    }
}

fn circle(center: Vector2, radius: f32) -> D2D1_ELLIPSE {
    D2D1_ELLIPSE {
        point: center,
        radiusX: radius,
        radiusY: radius,
    }
}
