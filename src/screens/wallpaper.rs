use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_BRUSH_PROPERTIES1, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1,
    D2D1_BRUSH_PROPERTIES, D2D1_EXTEND_MODE_WRAP, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1CreateFactory, ID2D1Bitmap, ID2D1Device,
    ID2D1DeviceContext, ID2D1Factory1,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::core::Interface;
use windows_composition::{
    CompositionDrawingSurface, Compositor, ContainerVisual, SpriteVisual, SurfaceStretch,
};
use windows_reactor::*;

const DOODLE_TILE_PNG: &[u8] = include_bytes!("../components/assets/doodle_tile.png");
const MAX_SURFACE_DIM: i32 = 4096;

static TILE_ALPHA: OnceLock<Option<(u32, u32, Vec<u8>)>> = OnceLock::new();

fn tile_alpha() -> Option<&'static (u32, u32, Vec<u8>)> {
    TILE_ALPHA
        .get_or_init(|| {
            let img = image::load_from_memory(DOODLE_TILE_PNG).ok()?.into_rgba8();
            let (width, height) = img.dimensions();
            let alpha = img.pixels().map(|p| p.0[3]).collect();
            Some((width, height, alpha))
        })
        .as_ref()
}

fn tinted_tile_bgra(scheme: ColorScheme) -> Option<(u32, u32, Vec<u8>)> {
    let (width, height, alpha) = tile_alpha()?;
    let (r, g, b, opacity) = match scheme {
        ColorScheme::Light => (11.0_f32, 20.0_f32, 26.0_f32, 0.075_f32),
        ColorScheme::Dark => (233.0_f32, 237.0_f32, 239.0_f32, 0.055_f32),
    };
    let mut bgra = Vec::with_capacity(alpha.len() * 4);
    for &a in alpha {
        let af = (f32::from(a) / 255.0) * opacity;
        bgra.push((b * af).round().clamp(0.0, 255.0) as u8);
        bgra.push((g * af).round().clamp(0.0, 255.0) as u8);
        bgra.push((r * af).round().clamp(0.0, 255.0) as u8);
        bgra.push((af * 255.0).round().clamp(0.0, 255.0) as u8);
    }
    Some((*width, *height, bgra))
}

fn create_d3d_d2d_devices() -> windows::core::Result<(ID3D11Device, ID2D1Device)> {
    let mut device: Option<ID3D11Device> = None;
    let hw = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    };
    if hw.is_err() || device.is_none() {
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
        }
    }
    let d3d_device = device.ok_or_else(windows::core::Error::from_thread)?;
    let dxgi_device: IDXGIDevice = d3d_device.cast()?;
    let factory: ID2D1Factory1 =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
    let d2d_device = unsafe { factory.CreateDevice(&dxgi_device)? };
    Ok((d3d_device, d2d_device))
}

#[derive(Clone, PartialEq)]
pub struct ChatWallpaperProps {
    pub scheme: ColorScheme,
}

pub enum ChatWallpaperMessage {
    Host(CompositionHostEvent),
}

struct WallpaperGpu {
    _d3d_device: ID3D11Device,
    drawing_surface: CompositionDrawingSurface,
    sprite_visual: SpriteVisual,
    root_visual: ContainerVisual,
    last_drawn: Option<(i32, i32, ColorScheme)>,
}

pub struct ChatWallpaper {
    host_ref: ElementRef<Grid>,
    _host_observation: ElementObservation,
    scheme: ColorScheme,
    size: (f64, f64),
    gpu: Option<WallpaperGpu>,
}

impl ChatWallpaper {
    fn setup_gpu(&mut self, compositor_unknown: windows::core::IUnknown) {
        let Ok(comp) = Compositor::from_host(compositor_unknown) else {
            return;
        };
        let Ok((d3d_device, d2d_device)) = create_d3d_d2d_devices() else {
            return;
        };
        let Ok(comp_graphics) = comp.create_graphics_device(&d2d_device.into()) else {
            return;
        };
        let Ok(drawing_surface) = comp_graphics.create_drawing_surface(16.0, 16.0) else {
            return;
        };
        let brush = comp.create_surface_brush(&drawing_surface);
        brush.set_stretch(SurfaceStretch::Fill);

        let sprite_visual = comp.create_sprite_visual();
        sprite_visual.set_brush(&brush);
        let root_visual = comp.create_container_visual();
        root_visual.children().insert_at_top(&sprite_visual);

        let _ = self
            .host_ref
            .request_set_child_visual(Some(root_visual.host_visual()), |_| {});

        self.gpu = Some(WallpaperGpu {
            _d3d_device: d3d_device,
            drawing_surface,
            sprite_visual,
            root_visual,
            last_drawn: None,
        });
    }

    fn redraw(&mut self) {
        let w = (self.size.0.ceil() as i32).clamp(1, MAX_SURFACE_DIM);
        let h = (self.size.1.ceil() as i32).clamp(1, MAX_SURFACE_DIM);
        if self.size.0 <= 0.0 || self.size.1 <= 0.0 {
            return;
        }
        let scheme = self.scheme;
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };
        if gpu.last_drawn == Some((w, h, scheme)) {
            return;
        }
        let Some((tile_w, tile_h, bgra)) = tinted_tile_bgra(scheme) else {
            return;
        };
        if gpu.drawing_surface.resize(w, h).is_err() {
            return;
        }
        gpu.root_visual.set_size(w as f32, h as f32);
        gpu.sprite_visual.set_size(w as f32, h as f32);

        let Ok((d2d_dc, (ox, oy))) = gpu.drawing_surface.begin_draw::<ID2D1DeviceContext>() else {
            return;
        };
        let bitmap_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        let size_u = D2D_SIZE_U {
            width: tile_w,
            height: tile_h,
        };
        if let Ok(bitmap1) = unsafe {
            d2d_dc.CreateBitmap(
                size_u,
                Some(bgra.as_ptr() as *const c_void),
                tile_w * 4,
                &bitmap_props,
            )
        } && let Ok(bitmap) = bitmap1.cast::<ID2D1Bitmap>()
        {
            let bitmap_brush_props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                extendModeX: D2D1_EXTEND_MODE_WRAP,
                extendModeY: D2D1_EXTEND_MODE_WRAP,
                interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
            };
            let mut brush_props = D2D1_BRUSH_PROPERTIES::default();
            brush_props.opacity = 1.0;
            brush_props.transform.m11 = 1.0;
            brush_props.transform.m22 = 1.0;
            brush_props.transform.m31 = ox as f32;
            brush_props.transform.m32 = oy as f32;
            if let Ok(brush) = unsafe {
                d2d_dc.CreateBitmapBrush(
                    &bitmap,
                    Some(&bitmap_brush_props),
                    Some(&brush_props),
                )
            } {
                let clear = D2D1_COLOR_F {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                };
                let rect = D2D_RECT_F {
                    left: ox as f32,
                    top: oy as f32,
                    right: ox as f32 + w as f32,
                    bottom: oy as f32 + h as f32,
                };
                unsafe {
                    d2d_dc.Clear(Some(&clear));
                    d2d_dc.FillRectangle(&rect, &brush);
                }
            }
        }
        let _ = gpu.drawing_surface.end_draw();
        gpu.last_drawn = Some((w, h, scheme));
    }
}

impl Drop for ChatWallpaper {
    fn drop(&mut self) {
        let _ = self.host_ref.request_set_child_visual(None, |_| {});
    }
}

impl Component for ChatWallpaper {
    type Input = ChatWallpaperProps;
    type Message = ChatWallpaperMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let host_ref = ElementRef::new();
        let observed = context.callback(ChatWallpaperMessage::Host);
        let host_observation =
            host_ref.observe_composition_host(move |event| observed.call(event));
        Self {
            host_ref,
            _host_observation: host_observation,
            scheme: input.scheme,
            size: (0.0, 0.0),
            gpu: None,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        if self.scheme != input.scheme {
            self.scheme = input.scheme;
            self.redraw();
        }
    }

    fn update(&mut self, message: Self::Message, _context: &ComponentContext<Self>) {
        let ChatWallpaperMessage::Host(event) = message;
        match event {
            CompositionHostEvent::Ready {
                compositor,
                width,
                height,
                ..
            } => {
                self.size = (width, height);
                if self.gpu.is_none() {
                    self.setup_gpu(compositor);
                }
                self.redraw();
            }
            CompositionHostEvent::Metrics { width, height, .. } => {
                self.size = (width, height);
                self.redraw();
            }
        }
    }

    fn view(&self, _input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        Grid::new()
            .element_ref(&self.host_ref)
            .grid_row(1)
            .is_hit_test_visible(false)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doodle_tile_decodes_with_transparent_and_opaque_pixels() {
        let (w, h, alpha) = tile_alpha().expect("doodle_tile.png should decode");
        assert_eq!((*w, *h), (360, 360));
        assert_eq!(alpha.len(), 360 * 360);
        assert!(alpha.iter().any(|&a| a == 0));
        assert!(alpha.iter().any(|&a| a > 200));
    }

    #[test]
    fn tinted_tile_bgra_is_premultiplied_for_both_schemes() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let (w, h, bgra) = tinted_tile_bgra(scheme).expect("tint should succeed");
            assert_eq!((w, h), (360, 360));
            assert_eq!(bgra.len(), 360 * 360 * 4);
            assert!(bgra.chunks_exact(4).all(|px| {
                let a = px[3];
                px[0] <= a && px[1] <= a && px[2] <= a
            }));
            assert!(bgra.chunks_exact(4).any(|px| px[3] > 0));
        }
    }
}
