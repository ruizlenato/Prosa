use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::Foundation::{TypedEventHandler, Uri};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{MediaPlaybackState, MediaPlayer};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext,
    ID2D1Factory1,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::core::{HSTRING, IInspectable, Interface};
use windows_composition::{
    CompositionDrawingSurface, Compositor, SpriteVisual, SurfaceStretch,
};
use windows_reactor::*;

use crate::protocol::media::format_duration;
use crate::screens::image;

#[derive(Clone, Debug, PartialEq)]
pub struct LightboxItem {
    pub message_id: String,
    pub is_video: bool,
    pub uri: String,
    pub sender_name: String,
    pub timestamp: i64,
    pub caption: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_secs: Option<u32>,
    pub is_gif: bool,
}

#[derive(Clone)]
pub struct LightboxProps {
    pub items: Arc<[LightboxItem]>,
    pub current_index: usize,
    pub on_close: Callback<()>,
    pub on_select_index: Callback<usize>,
}

impl PartialEq for LightboxProps {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.items, &other.items) || self.items == other.items)
            && self.current_index == other.current_index
    }
}

#[derive(Clone)]
pub enum LightboxMessage {
    Close,
    Prev,
    Next,
    ZoomIn,
    ZoomOut,
    ResetZoom,
}

pub struct LightboxOverlay {
    zoom: f64,
    last_index: usize,
}

impl LightboxOverlay {
    fn current_index(&self, input: &LightboxProps) -> usize {
        if input.items.is_empty() {
            0
        } else {
            input.current_index.min(input.items.len() - 1)
        }
    }
}

impl Component for LightboxOverlay {
    type Input = LightboxProps;
    type Message = LightboxMessage;

    fn create(input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        Self {
            zoom: 1.0,
            last_index: input.current_index,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _context: &ComponentContext<Self>) {
        if input.current_index != self.last_index {
            self.last_index = input.current_index;
            self.zoom = 1.0;
        }
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        let input = context.input();
        let idx = self.current_index(input);
        match message {
            LightboxMessage::Close => input.on_close.call(()),
            LightboxMessage::Prev => {
                if idx > 0 {
                    input.on_select_index.call(idx - 1);
                }
            }
            LightboxMessage::Next => {
                if idx + 1 < input.items.len() {
                    input.on_select_index.call(idx + 1);
                }
            }
            LightboxMessage::ZoomIn => self.zoom = (self.zoom + 0.25).min(3.0),
            LightboxMessage::ZoomOut => self.zoom = (self.zoom - 0.25).max(0.5),
            LightboxMessage::ResetZoom => self.zoom = 1.0,
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let idx = self.current_index(input);
        let Some(item) = input.items.get(idx) else {
            return Border::new().into();
        };

        let time_label = format_lightbox_timestamp(item.timestamp);
        let back_btn = lightbox_icon_button("\u{E72B}", context.message(LightboxMessage::Close));

        let header_title = StackPanel::new()
            .spacing(1.0)
            .vertical_alignment(VerticalAlignment::Center)
            .horizontal_alignment(HorizontalAlignment::Center)
            .children((
                TextBlock::new()
                    .text(&item.sender_name)
                    .font_size(14.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center),
                TextBlock::new()
                    .text(&time_label)
                    .font_size(12.0)
                    .foreground(Color::argb(0xB0, 0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center),
            ));

        let right_tools: View = if !item.is_video {
            let pct = format!("{}%", (self.zoom * 100.0).round() as i32);
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(2.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    lightbox_icon_button("\u{E71F}", context.message(LightboxMessage::ZoomOut)),
                    Border::new()
                        .background(Color::transparent())
                        .padding(Thickness::new(6.0, 4.0, 6.0, 4.0))
                        .vertical_alignment(VerticalAlignment::Center)
                        .on_pointer_released({
                            let cb = context.message(LightboxMessage::ResetZoom);
                            move |_| cb.call(())
                        })
                        .content(
                            TextBlock::new()
                                .text(&pct)
                                .font_size(13.0)
                                .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                        ),
                    lightbox_icon_button("\u{E8A3}", context.message(LightboxMessage::ZoomIn)),
                ))
                .into()
        } else {
            Border::new().width(40.0).into()
        };

        let top_bar = Border::new()
            .grid_row(0)
            .height(52.0)
            .background(Color::argb(0xD8, 0x22, 0x22, 0x22))
            .padding(Thickness::new(10.0, 4.0, 10.0, 4.0))
            .content(
                Grid::new()
                    .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
                    .children((
                        Border::new().grid_column(0).content(back_btn),
                        Border::new().grid_column(1).content(header_title),
                        Border::new().grid_column(2).content(right_tools),
                    )),
            );

        let main_media: View = if item.is_video {
            let player = View::component::<VideoPlayerSurface>(VideoPlayerProps {
                uri: item.uri.clone(),
                is_gif: item.is_gif,
                duration_secs: item.duration_secs,
            });
            Grid::new()
                .keyed_children([KeyedView::new(format!("video-{}", item.message_id), player)])
                .into()
        } else if (self.zoom - 1.0).abs() < 0.01 {
            image(&item.uri)
                .stretch(Stretch::Uniform)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness::new(56.0, 12.0, 56.0, 12.0))
                .into()
        } else {
            let (base_w, base_h) = zoomed_base_dimensions(item.width, item.height);
            let zoomed_img = image(&item.uri)
                .stretch(Stretch::Uniform)
                .width(base_w * self.zoom)
                .height(base_h * self.zoom)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center);
            ScrollView::new()
                .content_orientation(ScrollingContentOrientation::Both)
                .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
                .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
                .margin(Thickness::new(56.0, 12.0, 56.0, 12.0))
                .content(zoomed_img)
                .into()
        };

        let mut stage_children = vec![KeyedView::new("media", main_media)];
        if idx > 0 {
            stage_children.push(KeyedView::new(
                "prev",
                lightbox_nav_button(
                    "\u{E76B}",
                    HorizontalAlignment::Left,
                    context.message(LightboxMessage::Prev),
                ),
            ));
        }
        if idx + 1 < input.items.len() {
            stage_children.push(KeyedView::new(
                "next",
                lightbox_nav_button(
                    "\u{E76C}",
                    HorizontalAlignment::Right,
                    context.message(LightboxMessage::Next),
                ),
            ));
        }

        let stage = Grid::new()
            .grid_row(1)
            .keyed_children(stage_children);

        let mut root_rows = vec![GridLength::Auto, GridLength::STAR];
        let mut root_children = vec![
            KeyedView::new("topbar", top_bar),
            KeyedView::new("stage", stage),
        ];

        if let Some(caption) = item.caption.as_deref().filter(|s| !s.trim().is_empty()) {
            root_rows.push(GridLength::Auto);
            root_children.push(KeyedView::new(
                "caption",
                Border::new()
                    .grid_row(2)
                    .margin(Thickness::new(24.0, 4.0, 24.0, 14.0))
                    .padding(Thickness::new(14.0, 8.0, 14.0, 8.0))
                    .corner_radius(6.0)
                    .max_width(720.0)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .background(Color::argb(0xCC, 0x18, 0x18, 0x18))
                    .content(
                        TextBlock::new()
                            .text(caption)
                            .font_size(14.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .text_wrapping(TextWrapping::Wrap)
                            .horizontal_alignment(HorizontalAlignment::Center),
                    ),
            ));
        }

        Border::new()
            .background(Color::argb(0xEB, 0x1C, 0x1C, 0x1C))
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .content(Grid::new().rows(root_rows).keyed_children(root_children))
            .into()
    }
}

fn lightbox_icon_button(glyph: &str, on_click: Callback<()>) -> View {
    Border::new()
        .width(40.0)
        .height(40.0)
        .corner_radius(6.0)
        .background(Color::transparent())
        .vertical_alignment(VerticalAlignment::Center)
        .on_pointer_released(move |_| on_click.call(()))
        .content(
            FontIcon::new()
                .glyph(glyph)
                .font_size(16.0)
                .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
        )
        .into()
}

fn lightbox_nav_button(
    glyph: &str,
    alignment: HorizontalAlignment,
    on_click: Callback<()>,
) -> View {
    Border::new()
        .width(42.0)
        .height(42.0)
        .corner_radius(21.0)
        .margin(Thickness::new(12.0, 0.0, 12.0, 0.0))
        .horizontal_alignment(alignment)
        .vertical_alignment(VerticalAlignment::Center)
        .background(Color::argb(0xAA, 0x2C, 0x2C, 0x2C))
        .on_pointer_released(move |_| on_click.call(()))
        .content(
            FontIcon::new()
                .glyph(glyph)
                .font_size(16.0)
                .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
        )
        .into()
}

fn zoomed_base_dimensions(width: Option<u32>, height: Option<u32>) -> (f64, f64) {
    let (w, h) = match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (f64::from(w), f64::from(h)),
        _ => (640.0, 480.0),
    };
    let scale = (760.0 / w).min(540.0 / h).min(1.0);
    ((w * scale).max(240.0), (h * scale).max(180.0))
}

fn format_lightbox_timestamp(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_default()
}

#[derive(Clone, PartialEq)]
struct VideoPlayerProps {
    uri: String,
    is_gif: bool,
    duration_secs: Option<u32>,
}

struct SendHostEvent(CompositionHostEvent);

// `observe_composition_host` invokes its callback and delivers via `LocalSender` on the UI thread.
unsafe impl Send for SendHostEvent {}
unsafe impl Sync for SendHostEvent {}

#[derive(Clone)]
enum VideoMessage {
    Host(std::sync::Arc<SendHostEvent>),
    RenderFrame,
    PollPlayback,
    TogglePlay,
    Seek(f64),
    ToggleMute,
    SetVolume(f64),
}

struct GpuPipeline {
    d3d_device: ID3D11Device,
    drawing_surface: CompositionDrawingSurface,
    sprite_visual: SpriteVisual,
    root_visual: windows_composition::ContainerVisual,
    video_size: (u32, u32),
    frame_dxgi_surface: Option<IDXGISurface>,
    frame_d3d_surface: Option<IDirect3DSurface>,
    _frame_texture: Option<ID3D11Texture2D>,
}

struct VideoPlayerSurface {
    host_ref: ElementRef<Grid>,
    _host_observation: ElementObservation,
    gpu: Option<GpuPipeline>,
    player: Option<MediaPlayer>,
    video_token: Option<i64>,
    alive: Arc<AtomicBool>,
    frame_signal: Arc<(Mutex<bool>, Condvar)>,
    _frame_task: Option<ComponentTask>,
    _poll_timer: Option<ComponentTimer>,
    is_playing: bool,
    is_muted: bool,
    volume: f64,
    position_secs: f64,
    duration_secs: f64,
    uri: String,
    is_gif: bool,
}

impl Drop for VideoPlayerSurface {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.frame_signal.1.notify_all();
        if let (Some(player), Some(token)) = (&self.player, self.video_token.take()) {
            let _ = player.RemoveVideoFrameAvailable(token);
        }
        if let Some(player) = self.player.take() {
            let _ = player.Pause();
            let _ = player.Close();
        }
    }
}

impl VideoPlayerSurface {
    fn spawn_frame_waiter(&mut self, context: &ComponentContext<Self>) {
        let alive = Arc::clone(&self.alive);
        let signal = Arc::clone(&self.frame_signal);
        self._frame_task = Some(context.spawn_background(move |cancel| {
            let (lock, cvar) = &*signal;
            if let Ok(mut pending) = lock.lock() {
                while !*pending && alive.load(Ordering::Acquire) && !cancel.is_cancelled() {
                    let (guard, _) = match cvar.wait_timeout(pending, Duration::from_millis(100)) {
                        Ok(res) => res,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    pending = guard;
                }
                *pending = false;
            }
            VideoMessage::RenderFrame
        }));
    }

    fn arm_poll_timer(&mut self, context: &ComponentContext<Self>) {
        if self.alive.load(Ordering::Acquire) {
            self._poll_timer =
                Some(context.set_timeout(Duration::from_millis(200), VideoMessage::PollPlayback));
        }
    }

    fn setup_player_and_gpu(
        &mut self,
        compositor_unknown: &windows::core::IUnknown,
        width: f64,
        height: f64,
        context: &ComponentContext<Self>,
    ) {
        let Ok(comp) = Compositor::from_host(compositor_unknown.clone()) else {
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
        brush.set_stretch(SurfaceStretch::Uniform);

        let w = width.max(1.0) as f32;
        let h = height.max(1.0) as f32;
        let sprite_visual = comp.create_sprite_visual();
        sprite_visual.set_brush(&brush);
        sprite_visual.set_size(w, h);

        let root_visual = comp.create_container_visual();
        root_visual.set_size(w, h);
        root_visual.children().insert_at_top(&sprite_visual);
        let _ = self
            .host_ref
            .request_set_child_visual(Some(root_visual.host_visual()), |_| {});

        self.gpu = Some(GpuPipeline {
            d3d_device,
            drawing_surface,
            sprite_visual,
            root_visual,
            video_size: (0, 0),
            frame_dxgi_surface: None,
            frame_d3d_surface: None,
            _frame_texture: None,
        });

        let Ok(player) = MediaPlayer::new() else {
            return;
        };
        let _ = player.SetIsVideoFrameServerEnabled(true);
        let _ = player.SetIsLoopingEnabled(self.is_gif);
        let _ = player.SetVolume(self.volume);
        let _ = player.SetIsMuted(self.is_muted);

        let signal = Arc::clone(&self.frame_signal);
        let token = player
            .VideoFrameAvailable(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
                move |_, _| {
                    let (lock, cvar) = &*signal;
                    if let Ok(mut pending) = lock.lock() {
                        *pending = true;
                        cvar.notify_one();
                    }
                    Ok(())
                },
            ))
            .ok();

        if let Ok(win_uri) = Uri::CreateUri(&HSTRING::from(self.uri.as_str()))
            && let Ok(source) = MediaSource::CreateFromUri(&win_uri)
            && player.SetSource(&source).is_ok()
        {
            let _ = player.Play();
            self.is_playing = true;
        }

        self.player = Some(player);
        self.video_token = token;
        self.spawn_frame_waiter(context);
        self.arm_poll_timer(context);
    }

    fn render_current_frame(&mut self) {
        let (Some(player), Some(gpu)) = (self.player.as_ref(), self.gpu.as_mut()) else {
            return;
        };
        let Ok(session) = player.PlaybackSession() else {
            return;
        };
        let nw = session.NaturalVideoWidth().unwrap_or(0);
        let nh = session.NaturalVideoHeight().unwrap_or(0);
        if nw == 0 || nh == 0 {
            return;
        }

        if gpu.video_size != (nw, nh) {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: nw,
                Height: nh,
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
            let mut texture: Option<ID3D11Texture2D> = None;
            let created = unsafe { gpu.d3d_device.CreateTexture2D(&desc, None, Some(&mut texture)) };
            let Some(texture) = texture.filter(|_| created.is_ok()) else {
                return;
            };
            let Ok(dxgi_surface) = texture.cast::<IDXGISurface>() else {
                return;
            };
            let Ok(inspectable) =
                (unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi_surface) })
            else {
                return;
            };
            let Ok(d3d_surface) = inspectable.cast::<IDirect3DSurface>() else {
                return;
            };
            if gpu.drawing_surface.resize(nw as i32, nh as i32).is_err() {
                return;
            }
            gpu.video_size = (nw, nh);
            gpu.frame_dxgi_surface = Some(dxgi_surface);
            gpu.frame_d3d_surface = Some(d3d_surface);
            gpu._frame_texture = Some(texture);
        }

        let (Some(frame_d3d), Some(frame_dxgi)) =
            (&gpu.frame_d3d_surface, &gpu.frame_dxgi_surface)
        else {
            return;
        };
        if player.CopyFrameToVideoSurface(frame_d3d).is_err() {
            return;
        }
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
        if let Ok(bitmap) =
            unsafe { d2d_dc.CreateBitmapFromDxgiSurface(frame_dxgi, Some(&bitmap_props)) }
        {
            let dest = D2D_RECT_F {
                left: ox as f32,
                top: oy as f32,
                right: ox as f32 + nw as f32,
                bottom: oy as f32 + nh as f32,
            };
            unsafe {
                d2d_dc.DrawBitmap(
                    &bitmap,
                    Some(&dest),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            }
        }
        let _ = gpu.drawing_surface.end_draw();
    }

    fn poll_playback(&mut self) {
        let Some(player) = &self.player else {
            return;
        };
        let Ok(session) = player.PlaybackSession() else {
            return;
        };
        if let Ok(pos) = session.Position() {
            self.position_secs = (pos.duration.max(0) as f64) / 10_000_000.0;
        }
        if let Ok(dur) = session.NaturalDuration() {
            let secs = (dur.duration.max(0) as f64) / 10_000_000.0;
            if secs > 0.0 {
                self.duration_secs = secs;
            }
        }
        if let Ok(state) = session.PlaybackState() {
            self.is_playing = state == MediaPlaybackState::Playing;
        }
    }
}

impl Component for VideoPlayerSurface {
    type Input = VideoPlayerProps;
    type Message = VideoMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let host_ref = ElementRef::new();
        let observed = context.callback(|event| VideoMessage::Host(Arc::new(SendHostEvent(event))));
        let host_observation = host_ref.observe_composition_host(move |event| observed.call(event));
        Self {
            host_ref,
            _host_observation: host_observation,
            gpu: None,
            player: None,
            video_token: None,
            alive: Arc::new(AtomicBool::new(true)),
            frame_signal: Arc::new((Mutex::new(false), Condvar::new())),
            _frame_task: None,
            _poll_timer: None,
            is_playing: false,
            is_muted: input.is_gif,
            volume: 1.0,
            position_secs: 0.0,
            duration_secs: f64::from(input.duration_secs.unwrap_or(1)).max(1.0),
            uri: input.uri.clone(),
            is_gif: input.is_gif,
        }
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        match message {
            VideoMessage::Host(event) => match &event.0 {
                CompositionHostEvent::Ready {
                    compositor,
                    width,
                    height,
                    ..
                } => {
                    if self.gpu.is_none() {
                        self.setup_player_and_gpu(compositor, *width, *height, context);
                    }
                }
                CompositionHostEvent::Metrics { width, height, .. } => {
                    if let Some(gpu) = &self.gpu
                        && *width > 0.0
                        && *height > 0.0
                    {
                        gpu.root_visual.set_size(*width as f32, *height as f32);
                        gpu.sprite_visual.set_size(*width as f32, *height as f32);
                    }
                }
            },
            VideoMessage::RenderFrame => {
                if self.alive.load(Ordering::Acquire) {
                    self.render_current_frame();
                    self.spawn_frame_waiter(context);
                }
            }
            VideoMessage::PollPlayback => {
                if self.alive.load(Ordering::Acquire) {
                    self.poll_playback();
                    self.arm_poll_timer(context);
                }
            }
            VideoMessage::TogglePlay => {
                if let Some(player) = &self.player {
                    if self.is_playing {
                        let _ = player.Pause();
                        self.is_playing = false;
                    } else {
                        let _ = player.Play();
                        self.is_playing = true;
                    }
                }
            }
            VideoMessage::Seek(secs) => {
                if (secs - self.position_secs).abs() > 0.6
                    && let Some(player) = &self.player
                    && let Ok(session) = player.PlaybackSession()
                {
                    let clamped = secs.clamp(0.0, self.duration_secs);
                    let ts = windows_reactor::TimeSpan {
                        duration: (clamped * 10_000_000.0) as i64,
                    };
                    let _ = session.SetPosition(ts);
                    self.position_secs = clamped;
                }
            }
            VideoMessage::ToggleMute => {
                self.is_muted = !self.is_muted;
                if let Some(player) = &self.player {
                    let _ = player.SetIsMuted(self.is_muted);
                }
            }
            VideoMessage::SetVolume(vol) => {
                let clamped = vol.clamp(0.0, 1.0);
                if (clamped - self.volume).abs() > 0.02 {
                    self.volume = clamped;
                    if let Some(player) = &self.player {
                        let _ = player.SetVolume(self.volume);
                        if self.volume > 0.0 && self.is_muted {
                            self.is_muted = false;
                            let _ = player.SetIsMuted(false);
                        }
                    }
                }
            }
        }
    }

    fn view(&self, _input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let video_surface = Grid::new()
            .grid_row(0)
            .element_ref(&self.host_ref)
            .background(Color::transparent())
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .margin(Thickness::new(56.0, 8.0, 56.0, 8.0));

        let play_glyph = if self.is_playing {
            "\u{E769}"
        } else {
            "\u{E768}"
        };
        let play_btn = Border::new()
            .width(36.0)
            .height(36.0)
            .corner_radius(6.0)
            .background(Color::transparent())
            .vertical_alignment(VerticalAlignment::Center)
            .on_pointer_released({
                let cb = context.message(VideoMessage::TogglePlay);
                move |_| cb.call(())
            })
            .content(
                FontIcon::new()
                    .glyph(play_glyph)
                    .font_size(15.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );

        let elapsed = format_duration(self.position_secs.floor().max(0.0) as u32);
        let total = format_duration(self.duration_secs.ceil().max(1.0) as u32);

        let seek_slider = Slider::new()
            .grid_column(2)
            .minimum(0.0)
            .maximum(self.duration_secs.max(1.0))
            .value(self.position_secs.min(self.duration_secs.max(1.0)))
            .step_frequency(0.2)
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(context.callback(VideoMessage::Seek));

        let mute_glyph = if self.is_muted || self.volume <= 0.01 {
            "\u{E74F}"
        } else {
            "\u{E767}"
        };
        let mute_btn = Border::new()
            .width(34.0)
            .height(34.0)
            .corner_radius(6.0)
            .background(Color::transparent())
            .vertical_alignment(VerticalAlignment::Center)
            .on_pointer_released({
                let cb = context.message(VideoMessage::ToggleMute);
                move |_| cb.call(())
            })
            .content(
                FontIcon::new()
                    .glyph(mute_glyph)
                    .font_size(14.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            );

        let vol_slider = Slider::new()
            .minimum(0.0)
            .maximum(1.0)
            .value(if self.is_muted { 0.0 } else { self.volume })
            .step_frequency(0.05)
            .width(84.0)
            .vertical_alignment(VerticalAlignment::Center)
            .on_value_changed(context.callback(VideoMessage::SetVolume));

        let volume_group = StackPanel::new()
            .grid_column(4)
            .orientation(Orientation::Horizontal)
            .spacing(4.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((mute_btn, vol_slider));

        let controls_bar = Border::new()
            .grid_row(1)
            .margin(Thickness::new(24.0, 4.0, 24.0, 12.0))
            .padding(Thickness::new(10.0, 6.0, 12.0, 6.0))
            .corner_radius(8.0)
            .max_width(720.0)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .background(Color::argb(0xCC, 0x24, 0x24, 0x24))
            .content(
                Grid::new()
                    .columns([
                        GridLength::Auto,
                        GridLength::Pixel(52.0),
                        GridLength::STAR,
                        GridLength::Pixel(52.0),
                        GridLength::Auto,
                    ])
                    .children((
                        Border::new().grid_column(0).content(play_btn),
                        TextBlock::new()
                            .grid_column(1)
                            .text(&elapsed)
                            .font_size(12.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center),
                        seek_slider,
                        TextBlock::new()
                            .grid_column(3)
                            .text(&total)
                            .font_size(12.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center),
                        volume_group,
                    )),
            );

        Grid::new()
            .rows([GridLength::STAR, GridLength::Auto])
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .children((video_surface, controls_bar))
            .into()
    }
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
    let d3d_device = device.ok_or_else(|| windows::core::Error::from_thread())?;
    let dxgi_device: IDXGIDevice = d3d_device.cast()?;
    let factory: ID2D1Factory1 =
        unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
    let d2d_device = unsafe { factory.CreateDevice(&dxgi_device)? };
    Ok((d3d_device, d2d_device))
}
