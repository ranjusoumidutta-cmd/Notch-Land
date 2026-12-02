//! Windows.UI.Composition hosting.
//!
//! Visual tree (bottom → top):
//!   root
//!   ├── backdrop  – HostBackdropBrush (real blur of what is behind the
//!   │               window), clipped to the notch body by a rounded-rect
//!   │               geometry that follows the animation.
//!   ├── content   – 2-buffer composition swap chain rendered with Direct2D
//!                   (fixed, small memory footprint; drawing surfaces pool
//!                   large atlas tiles and cost ~60 MB more on iGPUs).
//!   └── bars      – audio visualizer, animated entirely by the compositor
//!                   (zero CPU on our side while music plays).
//!

use std::mem::ManuallyDrop;
use windows::core::{Interface, Result, HSTRING};

use windows::Foundation::TimeSpan;
use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIDevice1, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_CREATE_FACTORY_FLAGS,
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::WinRT::Composition::{ICompositorDesktopInterop, ICompositorInterop};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
};
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;
use windows_numerics::{Vector2, Vector3};

use crate::gfx::Gfx;
use crate::util::{Color, Rect};

pub struct Host {
    _dq: Option<DispatcherQueueController>,
    pub compositor: Compositor,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    backdrop: SpriteVisual,
    backdrop_geom: CompositionRoundedRectangleGeometry,
    backdrop_visible: bool,
    backdrop_last: [f32; 5],
    /// A second blur, for a second piece of glass.
    backdrop2: SpriteVisual,
    backdrop2_geom: CompositionRoundedRectangleGeometry,
    backdrop2_visible: bool,
    backdrop2_last: [f32; 5],
    hb1: CompositionBackdropBrush,
    hb2: CompositionBackdropBrush,
    fx1: Option<CompositionEffectBrush>,
    fx2: Option<CompositionEffectBrush>,
    glass_on: bool,
    fx_failed: bool,
    lens1: Vec<LensRing>,
    lens2: Vec<LensRing>,
    lens_last1: [f32; 6],
    lens_last2: [f32; 6],
    lens_amt: f32,
    /// How much this window's pieces of glass bend at their edges (None: the setting for all of them).
    piece_amt: Option<f32>,
    /// How each piece of glass bends (by its place in the list; 0 = the usual way).
    styles: Vec<u8>,
    lens_failed: bool,
    _content: SpriteVisual,
    sbrush: CompositionSurfaceBrush,
    swapchain: IDXGISwapChain1,
    dc: ID2D1DeviceContext,
    pub size: (i32, i32),
    pub bars: Bars,
    /// Extra pieces of blur (see `set_glass`).
    glass: Vec<Glass>,
}

fn v2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

impl Host {
    pub fn new(hwnd: HWND, gfx: &Gfx, w: i32, h: i32) -> Result<Self> {
        Self::build(hwnd, gfx, w, h, None)
    }

    /// Another window drawn with the compositor of the first one (the dock).
    pub fn new_shared(hwnd: HWND, gfx: &Gfx, w: i32, h: i32, compositor: Compositor) -> Result<Self> {
        Self::build(hwnd, gfx, w, h, Some(compositor))
    }

    fn build(hwnd: HWND, gfx: &Gfx, w: i32, h: i32, shared: Option<Compositor>) -> Result<Self> {
        unsafe {
            let (dq, compositor) = match shared {
                Some(c) => (None, c),
                None => {
                    let dq = CreateDispatcherQueueController(DispatcherQueueOptions {
                        dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
                        threadType: DQTYPE_THREAD_CURRENT,
                        apartmentType: DQTAT_COM_NONE,
                    })?;
                    (Some(dq), Compositor::new()?)
                }
            };
            let desktop: ICompositorDesktopInterop = compositor.cast()?;
            let target = desktop.CreateDesktopWindowTarget(hwnd, true)?;
            let root = compositor.CreateContainerVisual()?;
            root.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
            target.SetRoot(&root)?;
            crate::glasscap::register(root.as_raw() as usize, hwnd);

            // Blurred backdrop
            let backdrop = compositor.CreateSpriteVisual()?;
            let brush = compositor.CreateHostBackdropBrush()?;
            backdrop.SetBrush(&brush)?;
            backdrop.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
            let backdrop_geom = compositor.CreateRoundedRectangleGeometry()?;
            let clip = compositor.CreateGeometricClipWithGeometry(&backdrop_geom)?;
            backdrop.SetClip(&clip)?;
            backdrop.SetIsVisible(false)?;
            root.Children()?.InsertAtTop(&backdrop)?;
            let backdrop2 = compositor.CreateSpriteVisual()?;
            let brush2 = compositor.CreateHostBackdropBrush()?;
            backdrop2.SetBrush(&brush2)?;
            backdrop2.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
            let backdrop2_geom = compositor.CreateRoundedRectangleGeometry()?;
            let clip2 = compositor.CreateGeometricClipWithGeometry(&backdrop2_geom)?;
            backdrop2.SetClip(&clip2)?;
            backdrop2.SetIsVisible(false)?;
            root.Children()?.InsertAtTop(&backdrop2)?;

            // Direct2D content
            let swapchain = create_swapchain(gfx, w, h)?;
            let interop: ICompositorInterop = compositor.cast()?;
            let surface = interop.CreateCompositionSurfaceForSwapChain(&swapchain)?;
            let sbrush = compositor.CreateSurfaceBrushWithSurface(&surface)?;
            let dc = gfx.d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            sbrush.SetStretch(CompositionStretch::None)?;
            sbrush.SetHorizontalAlignmentRatio(0.0)?;
            sbrush.SetVerticalAlignmentRatio(0.0)?;
            let content = compositor.CreateSpriteVisual()?;
            content.SetBrush(&sbrush)?;
            content.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
            root.Children()?.InsertAtTop(&content)?;

            let bars = Bars::new(&compositor)?;
            root.Children()?.InsertAtTop(&bars.root)?;

            Ok(Self {
                _dq: dq,
                compositor,
                _target: target,
                _root: root,
                backdrop,
                backdrop_geom,
                backdrop_visible: false,
                backdrop_last: [f32::NAN; 5],
                backdrop2,
                backdrop2_geom,
                backdrop2_visible: false,
                backdrop2_last: [f32::NAN; 5],
                hb1: brush.clone(),
                hb2: brush2.clone(),
                fx1: None,
                fx2: None,
                glass_on: false,
                fx_failed: false,
                lens1: Vec::new(),
                lens2: Vec::new(),
                lens_last1: [f32::NAN; 6],
                lens_last2: [f32::NAN; 6],
                lens_amt: 0.0,
                piece_amt: None,
                styles: Vec::new(),
                lens_failed: false,
                _content: content,
                sbrush,
                swapchain,
                dc,
                size: (w, h),
                bars,
                glass: Vec::new(),
            })
        }
    }

    pub fn resize(&mut self, w: i32, h: i32) -> Result<()> {
        if (w, h) != self.size {
            unsafe {
                self.swapchain.ResizeBuffers(2, w as u32, h as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
            }
            self.size = (w, h);
        }
        Ok(())
    }

    /// Begin drawing into the back buffer. Returns the DC and the pixel
    /// offset of the drawable area (always 0,0 for a swap chain).
    pub fn begin_draw(&self) -> Result<(ID2D1DeviceContext, POINT)> {
        unsafe {
            let buf: IDXGISurface = self.swapchain.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: ManuallyDrop::new(None),
            };
            let target = self.dc.CreateBitmapFromDxgiSurface(&buf, Some(&props))?;
            self.dc.SetTarget(&target);
            self.dc.BeginDraw();
        }
        Ok((self.dc.clone(), POINT::default()))
    }

    pub fn end_draw(&self) -> Result<()> {
        unsafe {
            let r = self.dc.EndDraw(None, None);
            // drop the back buffer reference so ResizeBuffers keeps working
            self.dc.SetTarget(None);
            r?;
            self.swapchain.Present(0, DXGI_PRESENT(0)).ok()
        }
    }

    /// Replace the render context. A D2D device context keeps glyph caches
    /// and scratch buffers alive; dropping it when the notch goes idle hands
    /// that memory back (tens of MB on integrated GPUs).
    pub fn reset_dc(&mut self, gfx: &Gfx) {
        if let Ok(dc) = unsafe { gfx.d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) } {
            self.dc = dc;
        }
    }

    /// After a device loss: rebuild the swap chain on the new device.
    pub fn set_rendering_device(&mut self, gfx: &Gfx) -> Result<()> {
        unsafe {
            let (w, h) = self.size;
            let swapchain = create_swapchain(gfx, w, h)?;
            let interop: ICompositorInterop = self.compositor.cast()?;
            let surface = interop.CreateCompositionSurfaceForSwapChain(&swapchain)?;
            self.sbrush.SetSurface(&surface)?;
            self.dc = gfx.d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            self.swapchain = swapchain;
        }
        Ok(())
    }

    /// Position the blur behind the notch body (pixel coordinates).
    /// The rounded rect extends above the window so only the bottom corners are round.
    pub fn set_backdrop(&mut self, body_px: Rect, radius_px: f32, opacity: f32) {
        let visible = opacity > 0.002;
        if visible != self.backdrop_visible {
            let _ = self.backdrop.SetIsVisible(visible);
            self.backdrop_visible = visible;
        }
        if !visible {
            return;
        }
        let r = radius_px.max(0.0);
        let now = [body_px.x, body_px.y, body_px.w, body_px.h, r + opacity * 1000.0];
        if now == self.backdrop_last {
            return;
        }
        self.backdrop_last = now;
        let _ = self.backdrop_geom.SetOffset(v2(body_px.x, body_px.y - r));
        let _ = self.backdrop_geom.SetSize(v2(body_px.w, body_px.h + r));
        let _ = self.backdrop_geom.SetCornerRadius(v2(r, r));
        let _ = self.backdrop.SetOpacity(opacity);
    }
}

impl Host {
    /// The second blur (pixel coordinates, all four corners round); `opacity` 0 hides it.
    pub fn set_backdrop2_rounded(&mut self, body_px: Rect, radius_px: f32, opacity: f32) {
        self.lens_place(2, body_px, radius_px, opacity);
        let visible = opacity > 0.002;
        if visible != self.backdrop2_visible {
            let _ = self.backdrop2.SetIsVisible(visible);
            self.backdrop2_visible = visible;
        }
        if !visible {
            return;
        }
        let r = radius_px.max(0.0);
        let now = [body_px.x, body_px.y, body_px.w, body_px.h, r + opacity * 1000.0];
        if now == self.backdrop2_last {
            return;
        }
        self.backdrop2_last = now;
        let _ = self.backdrop2_geom.SetOffset(v2(body_px.x, body_px.y));
        let _ = self.backdrop2_geom.SetSize(v2(body_px.w, body_px.h));
        let _ = self.backdrop2_geom.SetCornerRadius(v2(r, r));
        let _ = self.backdrop2.SetOpacity(opacity);
    }
}

impl Host {
    /// The blur behind a bar with all four corners round (pixel coordinates).
    pub fn set_backdrop_rounded(&mut self, body_px: Rect, radius_px: f32, opacity: f32) {
        self.lens_place(1, body_px, radius_px, opacity);
        let visible = opacity > 0.002;
        if visible != self.backdrop_visible {
            let _ = self.backdrop.SetIsVisible(visible);
            self.backdrop_visible = visible;
        }
        if !visible {
            return;
        }
        let r = radius_px.max(0.0);
        let now = [body_px.x, body_px.y, body_px.w, body_px.h, r + opacity * 1000.0];
        if now == self.backdrop_last {
            return;
        }
        self.backdrop_last = now;
        let _ = self.backdrop_geom.SetOffset(v2(body_px.x, body_px.y));
        let _ = self.backdrop_geom.SetSize(v2(body_px.w, body_px.h));
        let _ = self.backdrop_geom.SetCornerRadius(v2(r, r));
        let _ = self.backdrop.SetOpacity(opacity);
    }
}

unsafe fn create_swapchain(gfx: &Gfx, w: i32, h: i32) -> Result<IDXGISwapChain1> {
    let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: w.max(1) as u32,
        Height: h.max(1) as u32,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: 0,
    };
    let sc = factory.CreateSwapChainForComposition(&gfx.d3d, &desc, None)?;
    if let Ok(d) = gfx.d3d.cast::<IDXGIDevice1>() {
        let _ = d.SetMaximumFrameLatency(1);
    }
    Ok(sc)
}

// ---------------------------------------------------------------------------
// Visualizer bars
// ---------------------------------------------------------------------------

const BAR_COUNT: usize = 4;

pub struct Bars {
    compositor: Compositor,
    pub root: ContainerVisual,
    shape: ShapeVisual,
    geoms: Vec<CompositionRoundedRectangleGeometry>,
    brush: CompositionColorBrush,
    playing: bool,
    dims: (f32, f32),
    color: Color,
    visible: bool,
}

impl Bars {
    fn new(c: &Compositor) -> Result<Self> {
        let root = c.CreateContainerVisual()?;
        let shape = c.CreateShapeVisual()?;
        let brush = c.CreateColorBrushWithColor(windows::UI::Color { A: 255, R: 255, G: 255, B: 255 })?;
        let mut geoms = Vec::new();
        for _ in 0..BAR_COUNT {
            let g = c.CreateRoundedRectangleGeometry()?;
            let s = c.CreateSpriteShapeWithGeometry(&g)?;
            s.SetFillBrush(&brush)?;
            shape.Shapes()?.Append(&s)?;
            geoms.push(g);
        }
        root.Children()?.InsertAtTop(&shape)?;
        root.SetIsVisible(false)?;
        Ok(Self {
            compositor: c.clone(),
            root,
            shape,
            geoms,
            brush,
            playing: false,
            dims: (0.0, 0.0),
            color: Color::white(1.0),
            visible: false,
        })
    }

    pub fn hide(&mut self) {
        if self.visible {
            let _ = self.root.SetIsVisible(false);
            self.visible = false;
        }
    }

    /// Place the bars inside `r` (pixels) with the given opacity.
    pub fn update(&mut self, r: Rect, color: Color, opacity: f32, playing: bool) {
        if opacity <= 0.003 || r.w < 2.0 {
            self.hide();
            return;
        }
        if !self.visible {
            let _ = self.root.SetIsVisible(true);
            self.visible = true;
        }
        let _ = self.root.SetOffset(Vector3 { X: r.x, Y: r.y, Z: 0.0 });
        let _ = self.root.SetOpacity(opacity);
        if color != self.color {
            self.color = color;
            let to8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            let _ =
                self.brush.SetColor(windows::UI::Color { A: 255, R: to8(color.r), G: to8(color.g), B: to8(color.b) });
        }
        let dims = ((r.w * 2.0).round() / 2.0, (r.h * 2.0).round() / 2.0);
        if dims != self.dims || playing != self.playing {
            self.dims = dims;
            self.playing = playing;
            let _ = self.shape.SetSize(Vector2 { X: dims.0, Y: dims.1 });
            let _ = self.rebuild();
        }
    }

    fn rebuild(&self) -> Result<()> {
        let (w, h) = self.dims;
        let n = BAR_COUNT as f32;
        let bw = (w / (n * 1.9)).max(1.0);
        let gap = (w - bw * n) / (n - 1.0);
        let min_h = bw.max(h * 0.18);
        // Pseudo-random but stable patterns per bar.
        const PATTERNS: [[f32; 6]; BAR_COUNT] = [
            [0.35, 0.90, 0.50, 1.00, 0.40, 0.75],
            [0.80, 0.40, 1.00, 0.55, 0.95, 0.45],
            [0.50, 1.00, 0.35, 0.85, 0.60, 0.95],
            [0.95, 0.55, 0.75, 0.40, 1.00, 0.60],
        ];
        const DURATIONS: [i64; BAR_COUNT] = [1150, 950, 1250, 1050];
        let size_name = HSTRING::from("Size");
        let off_name = HSTRING::from("Offset");
        for (i, g) in self.geoms.iter().enumerate() {
            let x = i as f32 * (bw + gap);
            g.SetCornerRadius(v2(bw * 0.5, bw * 0.5))?;
            let _ = g.StopAnimation(&size_name);
            let _ = g.StopAnimation(&off_name);
            if !self.playing {
                let bh = min_h;
                g.SetSize(v2(bw, bh))?;
                g.SetOffset(v2(x, (h - bh) * 0.5))?;
                continue;
            }
            let size_anim = self.compositor.CreateVector2KeyFrameAnimation()?;
            let off_anim = self.compositor.CreateVector2KeyFrameAnimation()?;
            let pat = PATTERNS[i];
            let steps = pat.len();
            for (k, &f) in pat.iter().chain(std::iter::once(&pat[0])).enumerate() {
                let t = k as f32 / steps as f32;
                let bh = (h * f).max(min_h);
                size_anim.InsertKeyFrame(t, v2(bw, bh))?;
                off_anim.InsertKeyFrame(t, v2(x, (h - bh) * 0.5))?;
            }
            let dur = TimeSpan { Duration: DURATIONS[i] * 10_000 };
            size_anim.SetDuration(dur)?;
            off_anim.SetDuration(dur)?;
            size_anim.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
            off_anim.SetIterationBehavior(AnimationIterationBehavior::Forever)?;
            g.StartAnimation(&size_name, &size_anim)?;
            g.StartAnimation(&off_name, &off_anim)?;
        }
        Ok(())
    }
}

/// One extra piece of blur (see `Host::set_glass`).
struct Glass {
    sprite: SpriteVisual,
    geom: CompositionRoundedRectangleGeometry,
    visible: bool,
    last: [f32; 5],
    op: f32,
    /// The edge bend on this piece: the live layer over it (none until it is used), and where it was put last.
    cap: Option<CapLayer>,
    rlast: [f32; 8],
}

impl Host {
    fn make_glass(&self) -> Result<Glass> {
        let c = &self.compositor;
        let sprite = c.CreateSpriteVisual()?;
        sprite.SetBrush(&c.CreateHostBackdropBrush()?)?;
        sprite.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
        let geom = c.CreateRoundedRectangleGeometry()?;
        sprite.SetClip(&c.CreateGeometricClipWithGeometry(&geom)?)?;
        sprite.SetIsVisible(false)?;
        self._root.Children()?.InsertAtBottom(&sprite)?;
        Ok(Glass { sprite, geom, visible: false, last: [f32::NAN; 5], op: -1.0, cap: None, rlast: [f32::NAN; 8] })
    }

    /// Create `n` pieces of blur ahead of time, so the first panel does not wait for them.
    pub fn prewarm_glass(&mut self, n: usize) {
        while self.glass.len() < n {
            match self.make_glass() {
                Ok(g) => self.glass.push(g),
                Err(_) => break,
            }
        }
    }

    /// Pieces of blur under the content (pixel coordinates: rectangle, corner radius, opacity). Pieces past the
    /// end of the list are hidden. The top bar uses them for its panels.
    /// How the pieces of glass of the next `set_glass` bend, by their place in its list (0 the usual way, 2 like
    /// Apple's Control Center buttons); pieces past the end bend the usual way.
    pub fn set_glass_styles(&mut self, styles: &[u8]) {
        self.styles.clear();
        self.styles.extend_from_slice(styles);
    }

    pub fn set_glass(&mut self, shapes: &[(Rect, f32, f32)]) {
        while self.glass.len() < shapes.len() {
            match self.make_glass() {
                Ok(g) => self.glass.push(g),
                Err(_) => break,
            }
        }
        let amt = self.piece_amt.unwrap_or_else(bend_amount);
        let key = self._root.as_raw() as usize;
        let c = self.compositor.clone();
        for (i, g) in self.glass.iter_mut().enumerate() {
            let (r, rad, op) = shapes.get(i).copied().unwrap_or((Rect::default(), 0.0, 0.0));
            let on = op > 0.002 && r.w > 1.0 && r.h > 1.0;
            if on != g.visible {
                let _ = g.sprite.SetIsVisible(on);
                g.visible = on;
            }
            if !on {
                bend_piece(&c, key, i, g, r, rad, 0.0, 0.0, 0);
                continue;
            }
            // the shape and the opacity are set apart: a fade should not touch the (costly) clip
            let now = [r.x, r.y, r.w, r.h, rad];
            if now != g.last {
                g.last = now;
                let _ = g.geom.SetOffset(v2(r.x, r.y));
                let _ = g.geom.SetSize(v2(r.w, r.h));
                let _ = g.geom.SetCornerRadius(v2(rad, rad));
            }
            if (op - g.op).abs() > 0.004 {
                g.op = op;
                let _ = g.sprite.SetOpacity(op);
            }
            let style = self.styles.get(i).copied().unwrap_or(0);
            // the Siri orb is a glass ball whatever the edge-bend slider says
            let amt = if style & 15 == 3 { amt.max(0.6) } else { amt };
            // the Siri orb is a glass ball whatever the edge-bend slider says
            // (a light-glass piece shows its own blur even with the edge bend off)
            let amt = if style & 0x80 != 0 { amt.max(0.002) } else { amt };
            let amt = match style & 15 {
                3 => amt.max(0.6),
                // the launcher's own blur shows even with the edge bend off (it then bends nothing)
                4 | 7 | 8 => amt.max(0.002), // the launcher's buttons are lenses: they always bend a little
                6 => amt.max(0.45),
                _ => amt,
            };
            bend_piece(&c, key, i, g, r, rad, op, amt, style);
        }
        // the live picture follows the pieces at once, even while the screen behind stands still
        crate::glasscap::flush();
    }

    /// The window moved (a widget being dragged): its live glass looks at the screen where the window is now.
    pub fn glass_follow(&mut self) {
        let key = self._root.as_raw() as usize;
        let Some((ox, oy)) = crate::glasscap::offset(key) else { return };
        for g in &self.glass {
            if let Some((_, _, b, _, _)) = g.cap.as_ref() {
                let _ = b.SetOffset(v2(ox, oy));
            }
        }
        crate::glasscap::moved();
    }
}

/// The optional "glassy" blur: Windows' live blur run through a saturation boost, so the colours behind the glass
/// stay rich instead of going grey. Built from a small hand-made effect graph (Windows has no ready-made one for
/// plain Win32 apps).
mod glassfx {
    use std::cell::RefCell;
    use windows::core::{implement, Interface, Result, GUID, HSTRING, PCWSTR};
    use windows::Foundation::{IPropertyValue, PropertyValue};
    use windows::Graphics::Effects::{
        IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectSource_Impl, IGraphicsEffect_Impl,
    };
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
    use windows::Win32::System::WinRT::Graphics::Direct2D::{
        IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl, GRAPHICS_EFFECT_PROPERTY_MAPPING,
    };
    use windows::UI::Composition::{
        CompositionBackdropBrush, CompositionEffectBrush, CompositionEffectSourceParameter, Compositor,
    };

    /// CLSID_D2D1Saturation: one source, one float property (the saturation).
    const SATURATION: GUID = GUID::from_u128(0x5cb2d9cf_327d_459f_a0ce_40c0b2086bf7);

    #[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
    struct Saturate {
        amount: f32,
        source: IGraphicsEffectSource,
        name: RefCell<HSTRING>,
    }

    impl IGraphicsEffect_Impl for Saturate_Impl {
        fn Name(&self) -> Result<HSTRING> {
            Ok(self.name.borrow().clone())
        }
        fn SetName(&self, name: &HSTRING) -> Result<()> {
            *self.name.borrow_mut() = name.clone();
            Ok(())
        }
    }

    impl IGraphicsEffectSource_Impl for Saturate_Impl {}

    impl IGraphicsEffectD2D1Interop_Impl for Saturate_Impl {
        fn GetEffectId(&self) -> Result<GUID> {
            Ok(SATURATION)
        }
        fn GetNamedPropertyMapping(
            &self,
            _name: &PCWSTR,
            _index: *mut u32,
            _mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
        ) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn GetPropertyCount(&self) -> Result<u32> {
            Ok(1)
        }
        fn GetProperty(&self, _index: u32) -> Result<IPropertyValue> {
            PropertyValue::CreateSingle(self.amount)?.cast()
        }
        fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
            if index == 0 {
                Ok(self.source.clone())
            } else {
                Err(E_INVALIDARG.into())
            }
        }
        fn GetSourceCount(&self) -> Result<u32> {
            Ok(1)
        }
    }

    /// A brush that shows `host` (the live blur) with its colours pushed to `amount` times their saturation.
    pub fn saturate_brush(
        c: &Compositor,
        host: &CompositionBackdropBrush,
        amount: f32,
    ) -> Result<CompositionEffectBrush> {
        let name = HSTRING::from("backdrop");
        let source: IGraphicsEffectSource = CompositionEffectSourceParameter::Create(&name)?.cast()?;
        let effect: IGraphicsEffect = Saturate { amount, source, name: RefCell::new(HSTRING::new()) }.into();
        let brush = c.CreateEffectFactory(&effect)?.CreateBrush()?;
        brush.SetSourceParameter(&name, host)?;
        Ok(brush)
    }
}

impl Host {
    /// Switches the live blur between the classic look (`false`) and the glassy one (`true`, richer colour).
    /// If the glassy brush cannot be built on this PC the classic look stays.
    pub fn set_glass_blur(&mut self, on: bool) {
        if on == self.glass_on {
            return;
        }
        if on && self.fx1.is_none() {
            if self.fx_failed {
                return;
            }
            let built = (|| -> Result<_> {
                let c = self.backdrop.Compositor()?;
                Ok((glassfx::saturate_brush(&c, &self.hb1, 1.7)?, glassfx::saturate_brush(&c, &self.hb2, 1.7)?))
            })();
            match built {
                Ok((a, b)) => {
                    self.fx1 = Some(a);
                    self.fx2 = Some(b);
                }
                Err(_) => {
                    self.fx_failed = true;
                    return;
                }
            }
        }
        self.glass_on = on;
        match (on, &self.fx1, &self.fx2) {
            (true, Some(a), Some(b)) => {
                let _ = self.backdrop.SetBrush(a);
                let _ = self.backdrop2.SetBrush(b);
            }
            _ => {
                let _ = self.backdrop.SetBrush(&self.hb1);
                let _ = self.backdrop2.SetBrush(&self.hb2);
            }
        }
    }
}

/// The glass edge bend: Windows' live blur drawn again in thin rings toward the edge, each one magnified a little
/// more, so what is behind the glass looks pulled outward at its rim (like the bend at the edge of real glass).
mod glasslens {
    use std::cell::RefCell;
    use windows::core::{implement, Interface, Result, GUID, HSTRING, PCWSTR};
    use windows::Foundation::{IPropertyValue, PropertyValue};
    use windows::Graphics::Effects::{
        IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectSource_Impl, IGraphicsEffect_Impl,
    };
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL};
    use windows::Win32::System::WinRT::Graphics::Direct2D::{
        IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl, GRAPHICS_EFFECT_PROPERTY_MAPPING,
        GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT,
    };
    use windows::UI::Composition::{
        CompositionBackdropBrush, CompositionEffectBrush, CompositionEffectSourceParameter, Compositor,
    };

    /// CLSID_D2D12DAffineTransform: properties interpolation mode (0), border mode (1), matrix (2), sharpness (3).
    const AFFINE: GUID = GUID::from_u128(0x6aa97485_6354_4cfc_908c_e4a74f62c96c);
    /// The name the matrix is changed by while the shape moves.
    pub const MATRIX: &str = "lens.TransformMatrix";

    #[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
    struct Affine {
        source: IGraphicsEffectSource,
        name: RefCell<HSTRING>,
    }

    impl IGraphicsEffect_Impl for Affine_Impl {
        fn Name(&self) -> Result<HSTRING> {
            Ok(self.name.borrow().clone())
        }
        fn SetName(&self, name: &HSTRING) -> Result<()> {
            *self.name.borrow_mut() = name.clone();
            Ok(())
        }
    }

    impl IGraphicsEffectSource_Impl for Affine_Impl {}

    impl IGraphicsEffectD2D1Interop_Impl for Affine_Impl {
        fn GetEffectId(&self) -> Result<GUID> {
            Ok(AFFINE)
        }
        fn GetNamedPropertyMapping(
            &self,
            name: &PCWSTR,
            index: *mut u32,
            mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
        ) -> Result<()> {
            let n = unsafe { name.to_string() }.unwrap_or_default();
            if !n.eq_ignore_ascii_case("TransformMatrix") || index.is_null() || mapping.is_null() {
                return Err(E_INVALIDARG.into());
            }
            unsafe {
                *index = 2;
                *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
            }
            Ok(())
        }
        fn GetPropertyCount(&self) -> Result<u32> {
            Ok(4)
        }
        fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
            match index {
                // linear sampling, soft edges
                0 => PropertyValue::CreateUInt32(1)?.cast(),
                1 => PropertyValue::CreateUInt32(0)?.cast(),
                // no change until the shape is placed
                2 => PropertyValue::CreateSingleArray(&[1.0, 0.0, 0.0, 1.0, 0.0, 0.0])?.cast(),
                3 => PropertyValue::CreateSingle(0.0)?.cast(),
                _ => Err(E_NOTIMPL.into()),
            }
        }
        fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
            if index == 0 {
                Ok(self.source.clone())
            } else {
                Err(E_INVALIDARG.into())
            }
        }
        fn GetSourceCount(&self) -> Result<u32> {
            Ok(1)
        }
    }

    /// A brush that shows `host` (the live blur) through a matrix that can change (`MATRIX`).
    pub fn lens_brush(
        c: &Compositor,
        host: &windows::UI::Composition::CompositionBrush,
    ) -> Result<CompositionEffectBrush> {
        let src = HSTRING::from("backdrop");
        let source: IGraphicsEffectSource = CompositionEffectSourceParameter::Create(&src)?.cast()?;
        let effect: IGraphicsEffect = Affine { source, name: RefCell::new(HSTRING::from("lens")) }.into();
        let names: windows_collections::IIterable<HSTRING> = vec![HSTRING::from(MATRIX)].into();
        let brush = c.CreateEffectFactoryWithProperties(&effect, &names)?.CreateBrush()?;
        brush.SetSourceParameter(&src, host)?;
        Ok(brush)
    }
}

/// How many rings the bend is drawn with (the innermost shows the blur as it is).
const LENS_RINGS: usize = 7;

impl Host {
    /// The glass edge bend for the two rounded blurs: 0 = off, 1 = the strongest. Built the first time it is used;
    /// if this PC cannot build it, the plain blur stays.
    pub fn set_glass_lens(&mut self, amount: f32) {
        let amount = amount.clamp(0.0, 1.0);
        if amount > 0.001 && self.lens1.is_empty() && !self.lens_failed {
            let built = (|| -> Result<_> {
                let c = self.backdrop.Compositor()?;
                let mut make = |base: &SpriteVisual, host: &CompositionBackdropBrush| -> Result<Vec<LensRing>> {
                    let mut out: Vec<LensRing> = Vec::with_capacity(LENS_RINGS);
                    let parent = base.Parent()?;
                    for i in 0..LENS_RINGS {
                        let v = c.CreateSpriteVisual()?;
                        v.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
                        let g = c.CreateRoundedRectangleGeometry()?;
                        v.SetClip(&c.CreateGeometricClipWithGeometry(&g)?)?;
                        let b = if i + 1 < LENS_RINGS { Some(glasslens::lens_brush(&c, &host.cast()?)?) } else { None };
                        match &b {
                            Some(b) => v.SetBrush(b)?,
                            None => v.SetBrush(host)?,
                        }
                        v.SetIsVisible(false)?;
                        let below: Visual = match out.last() {
                            Some(r) => r.0.cast()?,
                            None => base.cast()?,
                        };
                        parent.Children()?.InsertAbove(&v, &below)?;
                        out.push((v, g, b));
                    }
                    Ok(out)
                };
                let a = make(&self.backdrop, &self.hb1)?;
                let b = make(&self.backdrop2, &self.hb2)?;
                Ok((a, b))
            })();
            match built {
                Ok((a, b)) => {
                    self.lens1 = a;
                    self.lens2 = b;
                }
                Err(_) => self.lens_failed = true,
            }
        }
        if (amount - self.lens_amt).abs() > 0.0005 {
            self.lens_amt = amount;
            self.lens_last1 = [f32::NAN; 6];
            self.lens_last2 = [f32::NAN; 6];
        }
    }

    /// Puts the rings of blur `which` (1 = the bar and card, 2 = the results panel) on its shape.
    fn lens_place(&mut self, which: u8, body: Rect, radius: f32, opacity: f32) {
        let glassy = if self.glass_on {
            if which == 1 {
                self.fx1.clone()
            } else {
                self.fx2.clone()
            }
        } else {
            None
        };
        let host = if which == 1 { self.hb1.clone() } else { self.hb2.clone() };
        let amt = self.lens_amt;
        let (rings, last) =
            if which == 1 { (&self.lens1, &mut self.lens_last1) } else { (&self.lens2, &mut self.lens_last2) };
        if rings.is_empty() {
            return;
        }
        let visible = opacity > 0.002 && amt > 0.001 && body.w > 4.0 && body.h > 4.0;
        let now = [
            body.x,
            body.y,
            body.w,
            body.h,
            radius,
            if visible { opacity + glassy.is_some() as u8 as f32 * 10.0 } else { -1.0 },
        ];
        if now == *last {
            return;
        }
        *last = now;
        for r in rings.iter() {
            let _ = r.0.SetIsVisible(visible);
        }
        if !visible {
            return;
        }
        // the band that bends: a quarter of the shorter side, at most 26 px
        let bezel = (body.w.min(body.h) * 0.25).min(26.0);
        let (cx, cy) = (body.x + body.w * 0.5, body.y + body.h * 0.5);
        let n = rings.len();
        for (i, (v, g, b)) in rings.iter().enumerate() {
            let t = i as f32 / (n - 1) as f32;
            let inset = bezel * t;
            let _ = g.SetOffset(v2(body.x + inset, body.y + inset));
            let _ = g.SetSize(v2((body.w - 2.0 * inset).max(1.0), (body.h - 2.0 * inset).max(1.0)));
            let rr = (radius - inset).max(0.0);
            let _ = g.SetCornerRadius(v2(rr, rr));
            let _ = v.SetOpacity(opacity);
            match b {
                Some(b) => {
                    // strongest at the rim, easing to nothing toward the middle (the curve of a convex lens edge)
                    let s = 1.0 + amt * 0.14 * (1.0 - t) * (1.0 - t);
                    let m = windows_numerics::Matrix3x2 {
                        M11: s,
                        M12: 0.0,
                        M21: 0.0,
                        M22: s,
                        M31: cx * (1.0 - s),
                        M32: cy * (1.0 - s),
                    };
                    if let Ok(p) = b.Properties() {
                        let _ = p.InsertMatrix3x2(&HSTRING::from(glasslens::MATRIX), m);
                    }
                }
                None => {
                    // the middle shows the blur as it is (the glassy one when that is on)
                    let _ = match &glassy {
                        Some(f) => v.SetBrush(f),
                        None => v.SetBrush(&host),
                    };
                }
            }
        }
    }
}

/// One ring of the edge bend: its visual, its shape, and the brush that magnifies (none for the middle).
type LensRing = (SpriteVisual, CompositionRoundedRectangleGeometry, Option<CompositionEffectBrush>);

/// How many thin bands the blur under the top bar fades out over.
const FADE_STEPS: usize = 8;

thread_local! {
    /// BLUR_BANDS: the top bar's blur, per strip: one solid band of Windows' live blur and then thin bands of it that
    /// get more see-through toward the lower edge (with where they were put last and how strong).
    static FADES: std::cell::RefCell<Vec<(Vec<SpriteVisual>, [f32; 5])>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Host {
    /// Strips of Windows' live blur that are solid down to `solid` (a part of their height) and then fade out to
    /// nothing at their lower edge, so there is no line where the blur stops (pixel coordinates). Strips past the
    /// end of the list are hidden. Plain blur sprites only (the same kind as the menus'), faded by their opacity:
    /// a blur used as the source of a mask brush can come out black or not at all.
    pub fn set_blur_fade(&mut self, strips: &[Rect], solid: f32, op: f32) {
        let _ = FADES.with(|f| -> Result<()> {
            let mut f = f.borrow_mut();
            while f.len() < strips.len() {
                let mut bands = Vec::with_capacity(FADE_STEPS + 1);
                for _ in 0..=FADE_STEPS {
                    let sprite = self.compositor.CreateSpriteVisual()?;
                    sprite.SetBrush(&self.compositor.CreateHostBackdropBrush()?)?;
                    sprite.SetIsVisible(false)?;
                    self._root.Children()?.InsertAtBottom(&sprite)?;
                    bands.push(sprite);
                }
                f.push((bands, [f32::NAN; 5]));
            }
            let s = solid.clamp(0.0, 0.95);
            for (i, (bands, last)) in f.iter_mut().enumerate() {
                let r = strips.get(i).copied().unwrap_or_default();
                if op <= 0.002 || r.w <= 1.0 || r.h <= 1.0 {
                    if !last[0].is_nan() {
                        for b in bands.iter() {
                            b.SetIsVisible(false)?;
                        }
                        *last = [f32::NAN; 5];
                    }
                    continue;
                }
                let now = [r.x, r.y, r.w, r.h, op];
                if now == *last {
                    continue; // nothing moved: nothing to send to the compositor
                }
                *last = now;
                let top = (r.h * s).round();
                let step = (r.h - top) / FADE_STEPS as f32;
                for (k, b) in bands.iter().enumerate() {
                    let (y0, y1, a) = if k == 0 {
                        (0.0, top, 1.0)
                    } else {
                        let j = (k - 1) as f32;
                        let t = (j + 0.5) / FADE_STEPS as f32;
                        // smooth fall-off: strong just under the solid part, a whisper at the lower edge
                        ((top + step * j).round(), (top + step * (j + 1.0)).round(), 1.0 - t * t * (3.0 - 2.0 * t))
                    };
                    let on = y1 - y0 >= 1.0;
                    b.SetIsVisible(on)?;
                    if on {
                        b.SetOffset(Vector3 { X: r.x, Y: r.y + y0, Z: 0.0 })?;
                        b.SetSize(v2(r.w, y1 - y0))?;
                        b.SetOpacity(a * op)?;
                    }
                }
            }
            Ok(())
        });
    }
}

impl Host {
    /// GLASS_RENEW: fresh pieces of Windows' live blur (two are made if there are none yet), run through the glassy
    /// colour boost when `glassy` is on. Called when a window opens, so a blur that a compositor hiccup left black
    /// or clear is replaced instead of kept for as long as the app runs.
    pub fn renew_glass(&mut self, glassy: bool) {
        self.prewarm_glass(2);
        let c = self.compositor.clone();
        for g in self.glass.iter_mut() {
            let Ok(hb) = c.CreateHostBackdropBrush() else {
                return;
            };
            let fx = if glassy && !self.fx_failed { glassfx::saturate_brush(&c, &hb, 1.7).ok() } else { None };
            let _ = match &fx {
                Some(b) => g.sprite.SetBrush(b),
                None => g.sprite.SetBrush(&hb),
            };
        }
    }
}

// GLASS_BEND: the edge bend of the pieces of glass (the launcher, the menus, Control Center; the dock if asked): a
// layer over each piece showing the live picture behind it (glasscap), bent smoothly at the rim and fading into
// Windows' own blur toward the middle. The layer is only touched when its piece moves; the picture is redrawn only
// when the screen behind changes, and the capture stops when no bent glass shows.

/// The edge bend for all pieces of glass (0 - 1; the "Glass edge bend" setting), as the bits of an f32.
static BEND: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// This PC could not build the rings (they are not tried again; the plain glass stays).
static BEND_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The first rings made were written to the log (once).
static BEND_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Sets the edge bend for all pieces of glass (from the settings).
pub fn set_bend(amount: f32) {
    let bits = amount.clamp(0.0, 1.0).to_bits();
    if BEND.swap(bits, std::sync::atomic::Ordering::Relaxed) != bits {
        crate::log!("glass bend: setting {:.2}", f32::from_bits(bits));
    }
}

fn bend_amount() -> f32 {
    f32::from_bits(BEND.load(std::sync::atomic::Ordering::Relaxed))
}

/// The edge bend setting for all pieces of glass (0 - 1).
pub fn bend_level() -> f32 {
    bend_amount()
}

/// The bend on the dock too (its own switch, off by default: the dock is open all the time, so it would keep the
/// live picture running).
static BEND_DOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_bend_dock(on: bool) {
    BEND_DOCK.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn dock_bend() -> bool {
    BEND_DOCK.load(std::sync::atomic::Ordering::Relaxed)
}

impl Host {
    /// This window's own edge bend (0 - 1) instead of the setting for all (the dock's switch).
    pub fn set_glass_bend(&mut self, amount: f32) {
        self.piece_amt = Some(amount.clamp(0.0, 1.0));
    }
}

/// The live layer over a piece of glass, its shape and the picture it shows, and the glass's thin bright rim (a
/// stroke round the same shape) with its shape.
type CapLayer = (
    SpriteVisual,
    CompositionRoundedRectangleGeometry,
    CompositionSurfaceBrush,
    ShapeVisual,
    CompositionRoundedRectangleGeometry,
);

fn build_cap(c: &Compositor, base: &SpriteVisual) -> Result<CapLayer> {
    let surface = crate::glasscap::source(c).ok_or_else(crate::glasscap::fail)?;
    let b = c.CreateSurfaceBrushWithSurface(&surface)?;
    b.SetStretch(CompositionStretch::None)?;
    b.SetHorizontalAlignmentRatio(0.0)?;
    b.SetVerticalAlignmentRatio(0.0)?;
    b.SetScale(v2(crate::glasscap::DOWN, crate::glasscap::DOWN))?;
    let v = c.CreateSpriteVisual()?;
    v.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
    let g = c.CreateRoundedRectangleGeometry()?;
    v.SetClip(&c.CreateGeometricClipWithGeometry(&g)?)?;
    v.SetBrush(&b)?;
    v.SetIsVisible(false)?;
    let below: Visual = base.cast()?;
    base.Parent()?.Children()?.InsertAbove(&v, &below)?;
    // the thin bright rim of Liquid Glass: a hairline round the piece, brightest toward the top left and the
    // bottom right where the light catches the rounded edge, faint in between
    let rg = c.CreateRoundedRectangleGeometry()?;
    let shape = c.CreateSpriteShapeWithGeometry(&rg)?;
    let grad = c.CreateLinearGradientBrush()?;
    grad.SetStartPoint(v2(0.0, 0.0))?;
    grad.SetEndPoint(v2(1.0, 1.0))?;
    for (o, a) in [(0.0f32, 140u8), (0.5, 26), (1.0, 105)] {
        let stop =
            c.CreateColorGradientStopWithOffsetAndColor(o, windows::UI::Color { A: a, R: 255, G: 255, B: 255 })?;
        grad.ColorStops()?.Append(&stop)?;
    }
    shape.SetStrokeBrush(&grad)?;
    shape.SetStrokeThickness(1.0)?;
    let sv = c.CreateShapeVisual()?;
    sv.SetRelativeSizeAdjustment(v2(1.0, 1.0))?;
    sv.Shapes()?.Append(&shape)?;
    sv.SetIsVisible(false)?;
    let over: Visual = v.cast()?;
    base.Parent()?.Children()?.InsertAbove(&sv, &over)?;
    Ok((v, g, b, sv, rg))
}

/// Puts piece `idx`'s live layer on its shape (`op` 0 or `amt` 0: hidden), bent the way `style` says (0 the usual
/// way, 2 like Apple's Control Center buttons). Made the first time it is needed; only touched when the shape, the
/// opacity, the strength or the style changed (or the capture has to start again).
#[allow(clippy::too_many_arguments)]
fn bend_piece(c: &Compositor, key: usize, idx: usize, g: &mut Glass, r: Rect, rad: f32, op: f32, amt: f32, style: u8) {
    // ("Liquid glass" off: only the desktop widgets keep their live glass; the rest is plain blur)
    let want = amt > 0.001 && op > 0.002 && r.w > 8.0 && r.h > 8.0 && crate::glasscap::glass_allowed(key);
    if want && g.cap.is_none() && !BEND_FAILED.load(std::sync::atomic::Ordering::Relaxed) {
        match build_cap(c, &g.sprite) {
            Ok(l) => {
                if !BEND_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    crate::log!("glass bend: live layer ready (strength {:.2})", amt);
                }
                g.cap = Some(l);
            }
            Err(e) => {
                crate::log!("glass bend: the live layer could not be made ({e}); the plain glass stays");
                BEND_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        g.rlast = [f32::NAN; 8];
    }
    if g.cap.is_none() {
        return;
    }
    // the capture stopped while this piece was out of sight: it starts again
    let restart = want && !crate::glasscap::running();
    // (the window may have moved since: the live picture is looked up where it is now)
    if want {
        if let (Some((_, _, b, _, _)), Some((ox, oy))) = (g.cap.as_ref(), crate::glasscap::offset(key)) {
            let _ = b.SetOffset(v2(ox, oy));
        }
    }
    let now = if want { [r.x, r.y, r.w, r.h, rad, op, amt, f32::from(style)] } else { [-1.0; 8] };
    if now == g.rlast && !restart {
        return;
    }
    let was_on = g.rlast[0].is_finite() && g.rlast[0] != -1.0;
    g.rlast = now;
    let Some((v, geo, b, sv, rg)) = g.cap.as_ref() else {
        return;
    };
    if !want {
        let _ = v.SetIsVisible(false);
        let _ = sv.SetIsVisible(false);
        crate::glasscap::place(key, idx, None, 0, 0.0);
        return;
    }
    if !was_on || restart {
        if let Some(s) = crate::glasscap::source(c) {
            let _ = b.SetSurface(&s);
        }
    }
    if let Some((ox, oy)) = crate::glasscap::offset(key) {
        let _ = b.SetOffset(v2(ox, oy));
    }
    let _ = geo.SetOffset(v2(r.x, r.y));
    let _ = geo.SetSize(v2(r.w, r.h));
    let _ = geo.SetCornerRadius(v2(rad, rad));
    let _ = rg.SetOffset(v2(r.x + 0.5, r.y + 0.5));
    let _ = rg.SetSize(v2((r.w - 1.0).max(1.0), (r.h - 1.0).max(1.0)));
    let _ = rg.SetCornerRadius(v2((rad - 0.5).max(0.0), (rad - 0.5).max(0.0)));
    let _ = v.SetOpacity(op);
    let _ = sv.SetOpacity(op);
    let _ = v.SetIsVisible(true);
    let _ = sv.SetIsVisible(true);
    crate::glasscap::place(key, idx, Some([r.x, r.y, r.w, r.h, rad, amt]), style, op);
}
