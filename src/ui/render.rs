//! One shared Direct2D renderer for every window.
//!
//! A shared software `ID2D1DCRenderTarget` rasterizes into its own internal
//! premultiplied bitmap and copies it into the window's paint DC. The DWM
//! material shows through transparent pixels.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;

use windows::Win32::Foundation::{D2DERR_RECREATE_TARGET, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_BEZIER_SEGMENT, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_FILL_MODE_WINDING, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL,
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_GAMMA_2_2, D2D1_LAYER_OPTIONS_NONE, D2D1_LAYER_PARAMETERS, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget, ID2D1Factory, ID2D1Layer, ID2D1LinearGradientBrush,
    ID2D1PathGeometry, ID2D1RenderTarget, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_EMERGENCY_BREAK, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory,
    IDWriteFactory, IDWriteInlineObject, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HDC;
use windows::core::{HSTRING, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::layout::RectF;
use crate::theme::Rgba;

pub fn rect(r: RectF) -> D2D_RECT_F {
    D2D_RECT_F { left: r.l, top: r.t, right: r.r, bottom: r.b }
}

fn pt(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Align {
    Leading,
    Center,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Wrap {
    /// Single line, ellipsis.
    Line,
    /// Wraps (breaking long words), ellipsis on the last line.
    Multi,
}

type FormatKey = (u32, i32, Align, Wrap, bool);

struct Inner {
    dw: IDWriteFactory,
    d2d: ID2D1Factory,
    rt: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    dpi: Cell<u32>,
    layer: OnceCell<ID2D1Layer>,
}

/// Everything Direct2D/DirectWrite is created lazily and torn down when idle:
/// the D2D factory, render target and text layouts keep glyph/shaping caches
/// (measured ~12 MB with CJK labels) that `ClearResources` does not return.
pub struct Renderer {
    inner: RefCell<Option<Inner>>,
    generation: Cell<u64>,
    painting: RefCell<()>,
    formats: RefCell<HashMap<FormatKey, IDWriteTextFormat>>,
    /// Vector icon geometry, keyed by path-data address; tied to the factory.
    geoms: RefCell<HashMap<usize, ID2D1PathGeometry>>,
    /// Fixed vector fills, tied to the render target.
    gradients: RefCell<HashMap<usize, ID2D1LinearGradientBrush>>,
    pub ui_font: HSTRING,
    pub icon_font: HSTRING,
}

fn dwrite_factory() -> Result<IDWriteFactory> {
    unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
}

impl Renderer {
    pub fn new() -> Result<Self> {
        let dw = dwrite_factory()?;
        let ui_font = pick_font(&dw, &["Segoe UI Variable Text", "Segoe UI"]);
        let icon_font = pick_font(&dw, &["Segoe Fluent Icons", "Segoe MDL2 Assets"]);
        Ok(Renderer {
            inner: RefCell::new(None),
            generation: Cell::new(1),
            painting: RefCell::new(()),
            formats: RefCell::new(HashMap::new()),
            geoms: RefCell::new(HashMap::new()),
            gradients: RefCell::new(HashMap::new()),
            ui_font,
            icon_font,
        })
    }

    fn create_inner() -> Option<Inner> {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
            let dw = dwrite_factory().ok()?;
            let rt = d2d.CreateDCRenderTarget(&props).ok()?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None).ok()?;
            Some(Inner { dw, d2d, rt, brush, dpi: Cell::new(96), layer: OnceCell::new() })
        }
    }

    /// Path geometry for SVG path data (cached until the next release).
    fn geometry(&self, d: &'static str) -> Option<ID2D1PathGeometry> {
        let key = d.as_ptr() as usize;
        if let Some(g) = self.geoms.borrow().get(&key) {
            return Some(g.clone());
        }
        let factory = self.inner.borrow().as_ref().map(|i| i.d2d.clone())?;
        let segs = crate::ui::vector::parse(d)?;
        let v = |p: crate::ui::vector::Pt| Vector2 { X: p.x, Y: p.y };
        let geom = unsafe {
            let geom = factory.CreatePathGeometry().ok()?;
            let sink = geom.Open().ok()?;
            sink.SetFillMode(D2D1_FILL_MODE_WINDING);
            let mut open = false;
            for seg in segs {
                use crate::ui::vector::Seg;
                match seg {
                    Seg::Move(p) => {
                        if open {
                            sink.EndFigure(D2D1_FIGURE_END_OPEN);
                        }
                        sink.BeginFigure(v(p), D2D1_FIGURE_BEGIN_FILLED);
                        open = true;
                    }
                    Seg::Line(p) => sink.AddLine(v(p)),
                    Seg::Cubic(a, b, p) => {
                        sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: v(a), point2: v(b), point3: v(p) })
                    }
                    Seg::Arc { to, rx, ry, rot, large, sweep } => sink.AddArc(&D2D1_ARC_SEGMENT {
                        point: v(to),
                        size: D2D_SIZE_F { width: rx, height: ry },
                        rotationAngle: rot,
                        sweepDirection: if sweep {
                            D2D1_SWEEP_DIRECTION_CLOCKWISE
                        } else {
                            D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                        },
                        arcSize: if large { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
                    }),
                    Seg::Close => {
                        if open {
                            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                            open = false;
                        }
                    }
                }
            }
            if open {
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
            }
            sink.Close().ok()?;
            geom
        };
        self.geoms.borrow_mut().insert(key, geom.clone());
        Some(geom)
    }

    fn dw(&self) -> Option<IDWriteFactory> {
        self.inner.borrow().as_ref().map(|i| i.dw.clone())
    }

    /// Bumped whenever the render target is recreated; device bitmaps from an
    /// older generation must be rebuilt.
    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    /// Frees the text formats, render target and factories.
    /// Callers must also drop any cached `IDWriteTextLayout`s.
    pub fn release(&self) {
        self.formats.borrow_mut().clear();
        self.geoms.borrow_mut().clear();
        self.gradients.borrow_mut().clear();
        if self.inner.borrow_mut().take().is_some() {
            self.generation.set(self.generation.get() + 1);
        }
    }

    /// Draws the dirty rectangle at `dpi`, keeping the canvas in client DIPs.
    pub fn paint(&self, target: HDC, bounds: RECT, dpi: u32, mut draw: impl FnMut(&Canvas)) {
        if target.is_invalid() || bounds.right <= bounds.left || bounds.bottom <= bounds.top || dpi == 0 {
            return;
        }
        let Ok(_painting) = self.painting.try_borrow_mut() else { return };
        let unit = 96.0 / dpi as f32;
        let origin = Matrix3x2 { M31: -(bounds.left as f32) * unit, M32: -(bounds.top as f32) * unit, ..IDENTITY };
        for _ in 0..2 {
            if self.inner.borrow().is_none() {
                *self.inner.borrow_mut() = Self::create_inner();
            }
            let inner = self.inner.borrow();
            let Some(i) = inner.as_ref() else { return };
            let result = unsafe {
                if i.dpi.replace(dpi) != dpi {
                    i.rt.SetDpi(dpi as f32, dpi as f32);
                }
                i.rt.BindDC(target, &bounds).and_then(|()| {
                    i.rt.BeginDraw();
                    i.rt.SetTransform(&origin);
                    i.rt.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
                    let dirty = RectF::new(
                        bounds.left as f32 * unit,
                        bounds.top as f32 * unit,
                        bounds.right as f32 * unit,
                        bounds.bottom as f32 * unit,
                    );
                    let canvas = Canvas { r: self, rt: &i.rt, brush: &i.brush, layer: &i.layer, origin, dirty, dpi };
                    draw(&canvas);
                    i.rt.EndDraw(None, None)
                })
            };
            match result {
                Err(err) if err.code() == D2DERR_RECREATE_TARGET => {
                    drop(inner);
                    self.release();
                }
                Err(err) => {
                    crate::log!("render: {err:?}");
                    return;
                }
                Ok(()) => return,
            }
        }
    }

    pub fn text_format(
        &self,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        align: Align,
        wrap: Wrap,
        icon: bool,
    ) -> Option<IDWriteTextFormat> {
        let key = ((size * 100.0).round() as u32, weight.0, align, wrap, icon);
        if let Some(f) = self.formats.borrow().get(&key) {
            return Some(f.clone());
        }
        let family = if icon { &self.icon_font } else { &self.ui_font };
        let dw = self.dw()?;
        let f = unsafe {
            let f = dw
                .CreateTextFormat(
                    family,
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!(""),
                )
                .ok()?;
            let _ = f.SetTextAlignment(match align {
                Align::Leading => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            } as DWRITE_TEXT_ALIGNMENT);
            match wrap {
                Wrap::Line => {
                    let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                }
                Wrap::Multi => {
                    if f.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK).is_err() {
                        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                    }
                    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
                }
            }
            if !icon {
                let sign: Option<IDWriteInlineObject> = dw.CreateEllipsisTrimmingSign(&f).ok();
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = f.SetTrimming(&trimming, sign.as_ref());
            }
            f
        };
        self.formats.borrow_mut().insert(key, f.clone());
        Some(f)
    }

    pub fn layout(&self, text: &str, fmt: &IDWriteTextFormat, max_w: f32, max_h: f32) -> Option<IDWriteTextLayout> {
        let w: Vec<u16> = text.encode_utf16().collect();
        let dw = self.dw()?;
        unsafe { dw.CreateTextLayout(&w, fmt, max_w.max(1.0), max_h.max(1.0)).ok() }
    }

    pub fn clear_text_cache(&self) {
        self.formats.borrow_mut().clear();
    }
}

fn pick_font(dw: &IDWriteFactory, names: &[&str]) -> HSTRING {
    unsafe {
        let mut coll = None;
        if dw.GetSystemFontCollection(&mut coll, false).is_ok()
            && let Some(coll) = coll
        {
            for n in names {
                let mut idx = 0u32;
                let mut exists = windows::core::BOOL(0);
                if coll.FindFamilyName(&HSTRING::from(*n), &mut idx, &mut exists).is_ok() && exists.as_bool() {
                    return HSTRING::from(*n);
                }
            }
        }
    }
    HSTRING::from(names[names.len() - 1])
}

const IDENTITY: Matrix3x2 = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 };

/// Drawing API handed to window painters (coordinates in DIP).
pub struct Canvas<'a> {
    r: &'a Renderer,
    rt: &'a ID2D1DCRenderTarget,
    brush: &'a ID2D1SolidColorBrush,
    layer: &'a OnceCell<ID2D1Layer>,
    origin: Matrix3x2,
    pub dirty: RectF,
    pub dpi: u32,
}

impl Canvas<'_> {
    fn brush(&self, c: Rgba) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c.d2d()) };
        self.brush
    }

    /// Target for device bitmaps, plus its generation.
    pub fn bitmap_target(&self) -> (&ID2D1RenderTarget, u64) {
        (self.rt, self.r.generation())
    }

    pub fn renderer(&self) -> &Renderer {
        self.r
    }

    pub fn fill_round(&self, r: RectF, radius: f32, c: Rgba) {
        if c.a <= 0.0 {
            return;
        }
        let rr = D2D1_ROUNDED_RECT { rect: rect(r), radiusX: radius, radiusY: radius };
        unsafe { self.rt.FillRoundedRectangle(&rr, self.brush(c)) };
    }

    pub fn stroke_round(&self, r: RectF, radius: f32, c: Rgba, width: f32) {
        if c.a <= 0.0 {
            return;
        }
        let rr = D2D1_ROUNDED_RECT { rect: rect(r), radiusX: radius, radiusY: radius };
        unsafe { self.rt.DrawRoundedRectangle(&rr, self.brush(c), width, None::<&ID2D1StrokeStyle>) };
    }

    pub fn fill_rect(&self, r: RectF, c: Rgba) {
        if c.a <= 0.0 {
            return;
        }
        unsafe { self.rt.FillRectangle(&rect(r), self.brush(c)) };
    }

    pub fn line(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: Rgba, width: f32) {
        unsafe { self.rt.DrawLine(pt(x0, y0), pt(x1, y1), self.brush(c), width, None::<&ID2D1StrokeStyle>) };
    }

    pub fn clip(&self, r: RectF) {
        unsafe { self.rt.PushAxisAlignedClip(&rect(r), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) };
    }

    pub fn unclip(&self) {
        unsafe { self.rt.PopAxisAlignedClip() };
    }

    /// Starts a group drawn at `opacity`, offset by `dy` and scaled by `scale`
    /// around the centre of `bounds` (used for fold transitions). Pair with `pop_group`.
    pub fn push_group(&self, bounds: RectF, opacity: f32, dy: f32, scale: f32) -> bool {
        unsafe {
            if self.layer.get().is_none()
                && let Ok(layer) = self.rt.CreateLayer(None)
            {
                let _ = self.layer.set(layer);
            }
            let Some(layer) = self.layer.get() else { return false };
            let params = D2D1_LAYER_PARAMETERS {
                contentBounds: rect(bounds),
                geometricMask: std::mem::ManuallyDrop::new(None),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: IDENTITY,
                opacity: opacity.clamp(0.0, 1.0),
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS_NONE,
            };
            self.rt.PushLayer(&params, layer);
            let (cx, cy) = ((bounds.l + bounds.r) / 2.0, (bounds.t + bounds.b) / 2.0);
            let m = Matrix3x2 {
                M11: scale,
                M12: 0.0,
                M21: 0.0,
                M22: scale,
                M31: cx - cx * scale + self.origin.M31,
                M32: cy - cy * scale + dy + self.origin.M32,
            };
            self.rt.SetTransform(&m);
        }
        true
    }

    /// Scales subsequent drawing by `k` around (cx, cy); returns the transform to restore.
    pub fn scale_about(&self, cx: f32, cy: f32, k: f32) -> Matrix3x2 {
        let mut cur = IDENTITY;
        unsafe {
            self.rt.GetTransform(&mut cur);
            let m = Matrix3x2 {
                M11: k * cur.M11,
                M12: 0.0,
                M21: 0.0,
                M22: k * cur.M22,
                M31: (cx - cx * k) * cur.M11 + cur.M31,
                M32: (cy - cy * k) * cur.M22 + cur.M32,
            };
            self.rt.SetTransform(&m);
        }
        cur
    }

    /// Fills `r` with a linear gradient from (x0,y0) to (x1,y1) through `stops`.
    pub fn fill_gradient(&self, r: RectF, from: (f32, f32), to: (f32, f32), stops: &[(f32, Rgba)]) {
        let mut stack = [D2D1_GRADIENT_STOP::default(); 8];
        let heap;
        let st: &[D2D1_GRADIENT_STOP] = if stops.len() <= stack.len() {
            for (dst, &(p, c)) in stack.iter_mut().zip(stops) {
                *dst = D2D1_GRADIENT_STOP { position: p, color: c.d2d() };
            }
            &stack[..stops.len()]
        } else {
            heap = stops.iter().map(|&(p, c)| D2D1_GRADIENT_STOP { position: p, color: c.d2d() }).collect::<Vec<_>>();
            &heap
        };
        unsafe {
            let Ok(coll) = self.rt.CreateGradientStopCollection(st, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) else {
                return;
            };
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2 { X: from.0, Y: from.1 },
                endPoint: Vector2 { X: to.0, Y: to.1 },
            };
            if let Ok(b) = self.rt.CreateLinearGradientBrush(&props, None, &coll) {
                self.rt.FillRectangle(&rect(r), &b);
            }
        }
    }

    pub fn set_transform(&self, m: Matrix3x2) {
        unsafe { self.rt.SetTransform(&m) };
    }

    pub fn pop_group(&self) {
        unsafe {
            self.rt.SetTransform(&self.origin);
            self.rt.PopLayer();
        }
    }

    /// Draws a multi-layer vector icon (viewBox `size`×`size`) into `r`.
    pub fn vector(&self, layers: &'static [crate::ui::vector::Layer], size: f32, r: RectF) {
        self.vector_at(layers, r.w() / size, r.l, r.t, Rgba::argb(0));
    }

    /// Draws a monochrome glyph with its path bounds fitted (uniform, centred)
    /// into `r` — XAML `Path Stretch="Uniform"`.
    pub fn glyph_fit(&self, g: &crate::ui::vector::Glyph, r: RectF, color: Rgba) {
        let (x0, y0, x1, y1) = g.bounds;
        let k = (r.w() / (x1 - x0)).min(r.h() / (y1 - y0));
        let ox = r.l + (r.w() - (x1 - x0) * k) / 2.0 - x0 * k;
        let oy = r.t + (r.h() - (y1 - y0) * k) / 2.0 - y0 * k;
        self.vector_at(g.layers, k, ox, oy, color);
    }

    fn vector_at(&self, layers: &'static [crate::ui::vector::Layer], k: f32, ox: f32, oy: f32, color: Rgba) {
        use crate::ui::vector::Fill;
        let mut cur = IDENTITY;
        unsafe { self.rt.GetTransform(&mut cur) };
        let m = Matrix3x2 {
            M11: k * cur.M11,
            M12: 0.0,
            M21: 0.0,
            M22: k * cur.M22,
            M31: ox * cur.M11 + cur.M31,
            M32: oy * cur.M22 + cur.M32,
        };
        unsafe {
            self.rt.SetTransform(&m);
            for layer in layers {
                let Some(geom) = self.r.geometry(layer.d) else { continue };
                match layer.fill {
                    Fill::Current => self.rt.FillGeometry(&geom, self.brush(color), None),
                    Fill::Linear { from, to, stops } => {
                        let mut gradients = self.r.gradients.borrow_mut();
                        let b = match gradients.entry(std::ptr::from_ref(layer) as usize) {
                            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                            std::collections::hash_map::Entry::Vacant(e) => {
                                let st: Vec<D2D1_GRADIENT_STOP> = stops
                                    .iter()
                                    .map(|&(pos, c)| D2D1_GRADIENT_STOP { position: pos, color: Rgba::argb(c).d2d() })
                                    .collect();
                                let Ok(coll) =
                                    self.rt.CreateGradientStopCollection(&st, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
                                else {
                                    continue;
                                };
                                let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                    startPoint: pt(from.0, from.1),
                                    endPoint: pt(to.0, to.1),
                                };
                                let Ok(brush) = self.rt.CreateLinearGradientBrush(&props, None, &coll) else {
                                    continue;
                                };
                                e.insert(brush)
                            }
                        };
                        self.rt.FillGeometry(&geom, &*b, None);
                    }
                }
            }
            self.rt.SetTransform(&cur);
        }
    }

    pub fn bitmap(&self, b: &ID2D1Bitmap, r: RectF, opacity: f32) {
        let sz = unsafe { b.GetPixelSize() };
        let scale = crate::win::scale(self.dpi);
        let dw = (r.w() * scale - sz.width as f32).abs();
        let dh = (r.h() * scale - sz.height as f32).abs();
        let mode = if dw < 0.25 && dh < 0.25 {
            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        } else {
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
        };
        unsafe { self.rt.DrawBitmap(b, Some(&rect(r)), opacity, mode, None) };
    }

    /// Draws `b` aspect-fitted into `r`, bottom-centred like Explorer thumbnails.
    pub fn bitmap_fit(&self, b: &ID2D1Bitmap, r: RectF, opacity: f32) {
        let sz = unsafe { b.GetPixelSize() };
        let (bw, bh) = (sz.width.max(1) as f32, sz.height.max(1) as f32);
        if (bw - bh).abs() < 1.0 {
            return self.bitmap(b, r, opacity);
        }
        let k = (r.w() / bw).min(r.h() / bh);
        let (w, h) = (bw * k, bh * k);
        let px = 1.0 / crate::win::scale(self.dpi).max(1.0);
        let snap = |v: f32| (v / px).round() * px;
        let l = snap(r.l + (r.w() - w) / 2.0);
        let t = snap(r.b - h);
        self.bitmap(b, RectF::new(l, t, l + snap(w), t + snap(h)), opacity);
    }

    pub fn text_layout(&self, l: &IDWriteTextLayout, x: f32, y: f32, c: Rgba) {
        unsafe { self.rt.DrawTextLayout(pt(x, y), l, self.brush(c), D2D1_DRAW_TEXT_OPTIONS_CLIP) };
    }

    /// Layout text with an optional soft shadow (readability on bright wallpapers).
    pub fn text_layout_shadowed(&self, l: &IDWriteTextLayout, x: f32, y: f32, c: Rgba, shadow: Option<Rgba>) {
        if let Some(s) = shadow {
            let d = 1.0 / crate::win::scale(self.dpi).max(1.0);
            unsafe {
                self.rt.DrawTextLayout(pt(x, y + d.max(0.75)), l, self.brush(s), D2D1_DRAW_TEXT_OPTIONS_CLIP);
            }
        }
        self.text_layout(l, x, y, c);
    }

    /// One-off text in a box (title, glyphs, messages).
    pub fn text(&self, s: &str, r: RectF, size: f32, semibold: bool, align: Align, c: Rgba) {
        self.text_ex(s, r, size, semibold, align, c, false);
    }

    pub fn glyph(&self, glyph: char, r: RectF, size: f32, c: Rgba) {
        self.text_ex(&glyph.to_string(), r, size, false, Align::Center, c, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn text_ex(&self, s: &str, r: RectF, size: f32, semibold: bool, align: Align, c: Rgba, icon: bool) {
        let weight = if semibold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
        let Some(fmt) = self.r.text_format(size, weight, align, Wrap::Line, icon) else { return };
        if let Some(l) = self.r.layout(s, &fmt, r.w(), r.h()) {
            self.text_layout(&l, r.l, r.t, c);
        }
    }
}

pub fn text_width(l: &IDWriteTextLayout) -> f32 {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = l.GetMetrics(&mut m);
    }
    m.widthIncludingTrailingWhitespace
}

pub fn invalidate(hwnd: HWND) {
    // InvalidateRect(NULL) would repaint every window on the desktop.
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false);
    }
}

pub fn invalidate_area(hwnd: HWND, area: &RECT) {
    if !hwnd.is_invalid() {
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), Some(area), false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GdiFlush, HBITMAP, HGDIOBJ, SelectObject,
    };

    const W: i32 = 240;
    const H: i32 = 160;

    struct Dib {
        dc: HDC,
        bitmap: HBITMAP,
        previous: HGDIOBJ,
        bits: *const u32,
        width: i32,
    }

    impl Dib {
        fn new(width: i32, height: i32) -> Self {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            unsafe {
                let dc = CreateCompatibleDC(None);
                assert!(!dc.is_invalid());
                let mut bits = std::ptr::null_mut();
                let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                let previous = SelectObject(dc, HGDIOBJ(bitmap.0));
                Self { dc, bitmap, previous, bits: bits.cast(), width }
            }
        }

        fn pixel(&self, x: i32, y: i32) -> u32 {
            unsafe { *self.bits.add((y * self.width + x) as usize) }
        }
    }

    impl Drop for Dib {
        fn drop(&mut self) {
            unsafe {
                let _ = SelectObject(self.dc, self.previous);
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                let _ = DeleteDC(self.dc);
            }
        }
    }

    #[test]
    fn dirty_dc_paint_preserves_client_coordinates_and_alpha() {
        let renderer = Renderer::new().unwrap();
        for dpi in [96, 120, 144, 168, 192] {
            let whole = Dib::new(W, H);
            let dirty = Dib::new(W, H);
            let client = RECT { left: 0, top: 0, right: W, bottom: H };
            let patch = RECT { left: 23, top: 17, right: W - 13, bottom: H - 10 };
            let draw = |cv: &Canvas| {
                cv.fill_rect(RectF::new(5.0, 3.0, 92.0, 72.0), Rgba::argb(0x80FE8040));
                let group = RectF::new(30.0, 24.0, 80.0, 67.0);
                assert!(cv.push_group(group, 0.7, 2.0, 0.96));
                cv.vector(crate::ui::vector::LAPTOP, 20.0, RectF::new(40.0, 32.0, 70.0, 62.0));
                cv.pop_group();
                cv.fill_rect(RectF::new(70.0, 49.0, 115.0, 73.0), Rgba::argb(0x50FFFF00));
            };
            renderer.paint(whole.dc, client, dpi, draw);
            renderer.paint(dirty.dc, patch, dpi, draw);
            unsafe {
                let _ = GdiFlush();
            }

            let alpha = dirty.pixel(29, 27);
            assert_eq!(alpha, 0x807F4020, "DPI {dpi}, premultiplied BGRA");
            assert_eq!(dirty.pixel(patch.left - 1, patch.top), 0, "DPI {dpi}, outside the dirty region");
            let mut max_channel_difference = 0;
            for y in patch.top..patch.bottom {
                for x in patch.left..patch.right {
                    let a = whole.pixel(x, y).to_le_bytes();
                    let b = dirty.pixel(x, y).to_le_bytes();
                    max_channel_difference =
                        max_channel_difference.max(a.into_iter().zip(b).map(|(a, b)| a.abs_diff(b)).max().unwrap());
                }
            }
            // The translated device-space transform can round antialias coverage differently.
            assert!(max_channel_difference <= 8, "DPI {dpi}, maximum channel difference {max_channel_difference}");
        }
    }

    /// Isolates raster/transfer cost from Shell, message dispatch and compositor pacing.
    #[test]
    #[ignore = "run with cargo test --release raster_transfer_profile -- --ignored --nocapture"]
    fn raster_transfer_profile() {
        use std::time::Instant;
        use windows::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};

        for (w, h) in [(560, 800), (1280, 840), (2560, 1440)] {
            let scratch = Dib::new(w, h);
            let dest = Dib::new(w, h);
            let dpi = 168;
            let full = RECT { left: 0, top: 0, right: w, bottom: h };
            let patch = RECT { top: h - 80, ..full };
            let old = Renderer::new().unwrap();
            let direct = Renderer::new().unwrap();
            let dirty = Renderer::new().unwrap();
            let draw = |cv: &Canvas| {
                let px_to_dip = 96.0 / dpi as f32;
                cv.fill_round(
                    RectF::new(0.0, 0.0, w as f32 * px_to_dip, h as f32 * px_to_dip),
                    8.0,
                    Rgba::argb(0x55909090),
                );
                for i in 0..12 {
                    let r = RectF::new(12.0 + i as f32 * 22.0, 12.0, 32.0 + i as f32 * 22.0, 32.0);
                    cv.vector(crate::ui::vector::LAPTOP, 20.0, r);
                }
            };
            let mut samples: [Vec<f64>; 3] = std::array::from_fn(|_| Vec::with_capacity(300));
            for pass in 0..330 {
                for offset in 0..3 {
                    let path = (pass + offset) % 3;
                    let start = Instant::now();
                    match path {
                        0 => {
                            old.paint(scratch.dc, full, dpi, draw);
                            unsafe { BitBlt(dest.dc, 0, 0, w, h, Some(scratch.dc), 0, 0, SRCCOPY).unwrap() };
                        }
                        1 => direct.paint(dest.dc, full, dpi, draw),
                        _ => dirty.paint(dest.dc, patch, dpi, draw),
                    }
                    unsafe {
                        let _ = GdiFlush();
                    }
                    if pass >= 30 {
                        samples[path].push(start.elapsed().as_secs_f64() * 1000.0);
                    }
                }
            }
            for (name, samples) in ["two copies", "direct", "dirty (80 px)"].into_iter().zip(&mut samples) {
                samples.sort_unstable_by(f64::total_cmp);
                println!(
                    "{w}x{h} {name:>13}: P50 {:.3} ms, P95 {:.3} ms, P99 {:.3} ms",
                    samples[149], samples[284], samples[296]
                );
            }
        }
    }
}
