use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::{AsyncStatus, TypedEventHandler, Uri};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{MediaPlaybackState, MediaPlayer};
use windows::Storage::Pickers::{FileSavePicker, PickerLocationId};
use windows::Win32::Foundation::{HMODULE, HWND};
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
use windows::Win32::UI::Shell::{
    IInitializeWithWindow, OAIF_EXEC, OPENASINFO, SHOpenWithDialog, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::core::{HSTRING, IInspectable, Interface, PCWSTR};
use windows_collections::IVector;
use windows_composition::{
    CompositionDrawingSurface, Compositor, SpriteVisual, SurfaceStretch,
};
use windows_reactor::*;

use crate::protocol::media::format_duration;
use crate::protocol::models::MessageItem;
use crate::screens::image;
use crate::screens::{contact_display_title, jid_phone};

const TITLE_ROW_HEIGHT: f64 = 32.0;
const TOP_BAR_HEIGHT: f64 = 48.0;
const BUTTON_SIZE: f64 = 40.0;
const ICON_SIZE: f64 = 16.0;
const FILM_ITEM_SIZE: f64 = 48.0;
const FILM_ITEM_PITCH: f64 = 52.0;
const MAX_SCALE: f64 = 8.0;
const ZOOM_STEP: f64 = 1.25;
const ZOOM_PRESETS: [i32; 9] = [25, 50, 75, 100, 125, 150, 200, 300, 400];
const FALLBACK_STAGE: (f64, f64) = (760.0, 540.0);
const IDLE_HIDE_DELAY: Duration = Duration::from_millis(3000);
const NOTICE_DELAY: Duration = Duration::from_millis(4000);
const SAVE_FAILED: &str = "Couldn't save this file";
const OPEN_FAILED: &str = "Couldn't open this file";

#[derive(Clone, Debug, PartialEq)]
pub struct LightboxItem {
    pub message_id: String,
    pub is_video: bool,
    pub uri: String,
    pub thumb_uri: Option<String>,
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
    pub on_select_message: Callback<String>,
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
    ZoomRepeatStart(bool),
    ZoomRepeatTick,
    ZoomRepeatStop,
    ZoomHoverEnter(bool),
    ZoomHoverExit(bool),
    ToggleZoomMode,
    ComboZoom(Option<usize>),
    DoubleTap,
    DragStart(PointerEventInfo),
    DragMove(PointerEventInfo),
    DragEnd,
    ToggleCaption,
    FocusRoot,
    VideoHost(Arc<SendHostEvent>),
    RenderFrame,
    PollPlayback,
    TogglePlay,
    Seek(f64),
    SetVolume(f64),
    PointerActivity,
    HideControls,
    EnableActivity,
    WindowHandle(isize),
    SaveAs,
    OpenWith,
    SaveFinished(Option<String>),
    ClearNotice,
    Noop,
}

pub(crate) struct SendHostEvent(pub(crate) CompositionHostEvent);

// `observe_composition_host` invokes its callback and delivers via `LocalSender` on the UI thread.
unsafe impl Send for SendHostEvent {}
unsafe impl Sync for SendHostEvent {}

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

#[derive(Default)]
struct FrameSignal {
    pending: bool,
    stopped: bool,
}

pub struct LightboxOverlay {
    root_ref: ElementRef<Border>,
    host_ref: ElementRef<Grid>,
    _host_observation: ElementObservation,
    compositor: Option<windows::core::IUnknown>,
    stage_size: (f64, f64),
    scale: f64,
    pan: (f64, f64),
    drag: Option<(f64, f64)>,
    last_index: usize,
    caption_expanded: bool,
    zoom_repeat: Option<bool>,
    zoom_hover: Option<bool>,
    _zoom_repeat_timer: Option<ComponentTimer>,
    gpu: Option<GpuPipeline>,
    player: Option<MediaPlayer>,
    video_token: Option<i64>,
    video_message_id: Option<String>,
    alive: Arc<AtomicBool>,
    frame_signal: Arc<(Mutex<FrameSignal>, Condvar)>,
    _frame_task: Option<ComponentTask>,
    _poll_timer: Option<ComponentTimer>,
    is_playing: bool,
    is_muted: bool,
    volume: f64,
    position_secs: f64,
    duration_secs: f64,
    controls_visible: bool,
    activity_pending: Rc<Cell<bool>>,
    _idle_timer: Option<ComponentTimer>,
    _activity_timer: Option<ComponentTimer>,
    playback_guard_until: Option<Instant>,
    focus_attempts: u8,
    notice: Option<String>,
    _notice_timer: Option<ComponentTimer>,
    window_handle: Option<isize>,
    accent: Color,
    last_window_title: RefCell<Option<String>>,
    _focus_timer: Option<ComponentTimer>,
    _save_task: Option<ComponentTask>,
}

impl Drop for LightboxOverlay {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        {
            let mut state = self
                .frame_signal
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.stopped = true;
        }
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

impl LightboxOverlay {
    fn current_index(&self, input: &LightboxProps) -> usize {
        if input.items.is_empty() {
            0
        } else {
            input.current_index.min(input.items.len() - 1)
        }
    }

    fn stage_size(&self) -> (f64, f64) {
        if self.stage_size.0 > 0.0 && self.stage_size.1 > 0.0 {
            self.stage_size
        } else {
            FALLBACK_STAGE
        }
    }

    fn fit_scale_for(&self, item: &LightboxItem) -> f64 {
        fit_scale(natural_size(item), self.stage_size())
    }

    fn effective_scale(&self, item: &LightboxItem) -> f64 {
        if self.scale <= 0.0 {
            self.fit_scale_for(item)
        } else {
            clamp_scale(self.scale, self.fit_scale_for(item))
        }
    }

    fn zoom_percent(&self, item: &LightboxItem) -> i32 {
        (self.effective_scale(item) * 100.0).round() as i32
    }

    fn set_scale(&mut self, item: &LightboxItem, scale: f64) {
        self.scale = clamp_scale(scale, self.fit_scale_for(item));
        self.clamp_pan(item);
    }

    fn step_zoom(&mut self, item: Option<&LightboxItem>, factor: f64) {
        let Some(item) = item.filter(|item| !item.is_video) else {
            return;
        };
        let current = self.effective_scale(item);
        self.set_scale(item, current * factor);
    }

    fn clamp_pan(&mut self, item: &LightboxItem) {
        let (natural_w, natural_h) = natural_size(item);
        let scale = self.effective_scale(item);
        self.pan = clamp_pan(
            self.pan,
            (natural_w * scale, natural_h * scale),
            self.stage_size(),
        );
    }

    fn show_notice(&mut self, text: &str, context: &ComponentContext<Self>) {
        self.notice = Some(text.to_string());
        self._notice_timer = Some(context.set_timeout(NOTICE_DELAY, LightboxMessage::ClearNotice));
    }

    fn show_controls(&mut self, context: &ComponentContext<Self>) {
        self.controls_visible = true;
        self.activity_pending.set(false);
        self._idle_timer = None;
        self._activity_timer = Some(context.set_timeout(
            Duration::from_millis(200),
            LightboxMessage::EnableActivity,
        ));
        if self.is_playing {
            self._idle_timer =
                Some(context.set_timeout(IDLE_HIDE_DELAY, LightboxMessage::HideControls));
        }
    }

    fn spawn_frame_waiter(&mut self, context: &ComponentContext<Self>) {
        let alive = Arc::clone(&self.alive);
        let signal = Arc::clone(&self.frame_signal);
        self._frame_task = Some(context.spawn_background(move |cancel| {
            let (lock, cvar) = &*signal;
            let mut state = lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while !state.pending
                && !state.stopped
                && alive.load(Ordering::Acquire)
                && !cancel.is_cancelled()
            {
                state = cvar
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            state.pending = false;
            LightboxMessage::RenderFrame
        }));
    }

    fn arm_poll_timer(&mut self, context: &ComponentContext<Self>) {
        if self.is_playing && self.player.is_some() && self.alive.load(Ordering::Acquire) {
            self._poll_timer = Some(context.set_timeout(
                Duration::from_millis(200),
                LightboxMessage::PollPlayback,
            ));
        } else {
            self._poll_timer = None;
        }
    }

    fn setup_player_and_gpu(
        &mut self,
        compositor_unknown: &windows::core::IUnknown,
        width: f64,
        height: f64,
        item: &LightboxItem,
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
        let _ = player.SetIsLoopingEnabled(item.is_gif);
        self.is_muted = item.is_gif;
        let _ = player.SetVolume(self.volume);
        let _ = player.SetIsMuted(self.is_muted);

        self.frame_signal = Arc::new((Mutex::new(FrameSignal::default()), Condvar::new()));
        let signal = Arc::clone(&self.frame_signal);
        let token = player
            .VideoFrameAvailable(&TypedEventHandler::<MediaPlayer, IInspectable>::new(
                move |_, _| {
                    let (lock, cvar) = &*signal;
                    if let Ok(mut state) = lock.lock() {
                        state.pending = true;
                        cvar.notify_one();
                    }
                    Ok(())
                },
            ))
            .ok();

        if start_source(&player, &item.uri) {
            self.is_playing = true;
        }

        self.player = Some(player);
        self.video_token = token;
        self.video_message_id = Some(item.message_id.clone());
        self.spawn_frame_waiter(context);
        self.arm_poll_timer(context);
    }

    fn load_video(&mut self, item: &LightboxItem, context: &ComponentContext<Self>) {
        self.position_secs = 0.0;
        self.duration_secs = f64::from(item.duration_secs.unwrap_or(1)).max(1.0);
        self.is_playing = false;
        self.playback_guard_until = None;
        self.video_message_id = Some(item.message_id.clone());
        if let Some(player) = self.player.take() {
            let _ = player.Pause();
            let _ = player.SetIsLoopingEnabled(item.is_gif);
            self.is_muted = item.is_gif;
            let _ = player.SetIsMuted(self.is_muted);
            let _ = player.SetVolume(self.volume);
            if start_source(&player, &item.uri) {
                self.is_playing = true;
            }
            self.player = Some(player);
            self.arm_poll_timer(context);
        } else if let Some(compositor) = self.compositor.clone() {
            let (width, height) = self.stage_size;
            if width > 0.0 && height > 0.0 {
                self.setup_player_and_gpu(&compositor, width, height, item, context);
            }
        }
        self.show_controls(context);
    }

    fn stop_video(&mut self) {
        if let (Some(player), Some(token)) = (&self.player, self.video_token.take()) {
            let _ = player.RemoveVideoFrameAvailable(token);
        }
        if let Some(player) = self.player.take() {
            let _ = player.Pause();
            let _ = player.Close();
        }
        if let Some(task) = self._frame_task.take() {
            task.cancel();
        }
        self._poll_timer = None;
        self._idle_timer = None;
        self.playback_guard_until = None;
        if self.gpu.take().is_some() {
            let _ = self.host_ref.request_set_child_visual(None, |_| {});
        }
        {
            let mut state = self
                .frame_signal
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.pending = false;
            state.stopped = true;
        }
        self.frame_signal.1.notify_all();
        self.video_message_id = None;
        self.is_playing = false;
    }

    fn sync_video(&mut self, item: Option<&LightboxItem>, context: &ComponentContext<Self>) {
        match item {
            Some(item) if item.is_video => {
                if self.video_message_id.as_deref() != Some(item.message_id.as_str()) {
                    self.load_video(item, context);
                }
            }
            _ => self.stop_video(),
        }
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
        if self
            .playback_guard_until
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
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
            self.is_playing = matches!(
                state,
                MediaPlaybackState::Playing
                    | MediaPlaybackState::Opening
                    | MediaPlaybackState::Buffering
            );
        }
    }

    fn start_save(
        &mut self,
        item: &LightboxItem,
        context: &ComponentContext<Self>,
    ) -> Option<String> {
        self.try_start_save(item, context).err()
    }

    fn try_start_save(
        &mut self,
        item: &LightboxItem,
        context: &ComponentContext<Self>,
    ) -> Result<(), String> {
        let failed = || SAVE_FAILED.to_string();
        let source = local_path_from_uri(&item.uri).ok_or_else(failed)?;
        let extension = source
            .extension()
            .ok_or_else(failed)?
            .to_string_lossy()
            .to_ascii_lowercase();
        let window_handle = self.window_handle.ok_or_else(failed)?;
        let picker = FileSavePicker::new().map_err(|_| failed())?;
        unsafe {
            picker
                .cast::<IInitializeWithWindow>()
                .map_err(|_| failed())?
                .Initialize(HWND(window_handle as *mut c_void))
                .map_err(|_| failed())?;
        }
        let location = if item.is_video {
            PickerLocationId::VideosLibrary
        } else {
            PickerLocationId::PicturesLibrary
        };
        picker
            .SetSuggestedStartLocation(location)
            .map_err(|_| failed())?;
        picker
            .SetSuggestedFileName(&HSTRING::from(save_file_name(item.is_video, item.timestamp)))
            .map_err(|_| failed())?;
        picker
            .SetDefaultFileExtension(&HSTRING::from(format!(".{extension}")))
            .map_err(|_| failed())?;
        let kind = if item.is_video { "Video" } else { "Image" };
        let extensions = IVector::<HSTRING>::from(vec![HSTRING::from(format!(".{extension}"))]);
        picker
            .FileTypeChoices()
            .map_err(|_| failed())?
            .Insert(&HSTRING::from(kind), &extensions)
            .map_err(|_| failed())?;
        let operation = picker.PickSaveFileAsync().map_err(|_| failed())?;
        self._save_task = Some(context.spawn_background(move |_| {
            LightboxMessage::SaveFinished(save_to_destination(&operation, &source))
        }));
        Ok(())
    }

    fn open_with(&mut self, item: &LightboxItem) -> bool {
        let Some(path) = local_path_from_uri(&item.uri) else {
            return false;
        };
        let owner = self.window_handle.map(|handle| HWND(handle as *mut c_void));
        let file = HSTRING::from(path.to_string_lossy().as_ref());
        let info = OPENASINFO {
            pcszFile: PCWSTR(file.as_ptr()),
            pcszClass: PCWSTR::null(),
            oaifInFlags: OAIF_EXEC,
        };
        if unsafe { SHOpenWithDialog(owner, &info) }.is_ok() {
            return true;
        }
        let result = unsafe {
            ShellExecuteW(
                owner,
                &HSTRING::from("open"),
                &file,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        result.0 as usize > 32
    }

    fn top_bar(
        &self,
        item: &LightboxItem,
        time_label: &str,
        context: &mut ViewContext<Self>,
    ) -> View {
        let back: View = icon_button("\u{E72B}", context.message(LightboxMessage::Close))
            .grid_column(0)
            .into();
        let title_text = if time_label.is_empty() {
            item.sender_name.clone()
        } else {
            format!("{} \u{2022} {}", item.sender_name, time_label)
        };
        let title: View = TextBlock::new()
            .text(title_text)
            .font_size(12.0)
            .foreground(title_foreground())
            .vertical_alignment(VerticalAlignment::Center)
            .horizontal_alignment(HorizontalAlignment::Center)
            .margin(Thickness::new(16.0, 0.0, 0.0, 0.0))
            .grid_column(0)
            .grid_column_span(9)
            .into();

        let mut cells = vec![KeyedView::new("back", back), KeyedView::new("title", title)];
        if !item.is_video {
            let at_fit = (self.effective_scale(item) - self.fit_scale_for(item)).abs() < 0.001;
            let mode_glyph = if at_fit { "\u{ECE8}" } else { "\u{E9A6}" };
            cells.push(KeyedView::new(
                "zoom-level",
                self.zoom_combo(item, context),
            ));
            cells.push(KeyedView::new(
                "zoom-mode",
                icon_button(mode_glyph, context.message(LightboxMessage::ToggleZoomMode))
                    .grid_column(3),
            ));
            cells.push(KeyedView::new("zoom-in", zoom_button(true, self, context)));
            cells.push(KeyedView::new("zoom-out", zoom_button(false, self, context)));
            cells.push(KeyedView::new(
                "separator",
                Border::new()
                    .width(1.0)
                    .height(20.0)
                    .margin(Thickness::new(9.0, 0.0, 9.0, 0.0))
                    .background(Color::argb(0x33, 0xFF, 0xFF, 0xFF))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(6),
            ));
        }
        cells.push(KeyedView::new(
            "more",
            Button::new()
                .style(ButtonStyle::Subtle)
                .width(BUTTON_SIZE)
                .height(BUTTON_SIZE)
                .padding(Thickness::new(12.0, 12.0, 12.0, 12.0))
                .vertical_alignment(VerticalAlignment::Center)
                .grid_column(10)
                .content(icon_glyph("\u{E712}"))
                .menu(Menu::new(
                    [
                        MenuItem::item("save", "Save as..."),
                        MenuItem::item("open", "Open with another app"),
                    ],
                    context.callback(|key: Key| match key.as_str() {
                        Some("save") => LightboxMessage::SaveAs,
                        Some("open") => LightboxMessage::OpenWith,
                        _ => LightboxMessage::Noop,
                    }),
                )),
        ));

        Border::new()
            .grid_row(1)
            .height(TOP_BAR_HEIGHT)
            .margin(Thickness::new(10.0, 0.0, 10.0, 0.0))
            .content(
                Grid::new()
                    .columns([
                        GridLength::Auto,
                        GridLength::STAR,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                        GridLength::Auto,
                    ])
                    .keyed_children(cells),
            )
            .into()
    }

    fn zoom_combo(&self, item: &LightboxItem, context: &mut ViewContext<Self>) -> View {
        let percent = self.zoom_percent(item);
        let has_custom = !ZOOM_PRESETS.contains(&percent);
        let mut labels: Vec<String> = Vec::with_capacity(ZOOM_PRESETS.len() + 1);
        if has_custom {
            labels.push(format!("{percent}%"));
        }
        labels.extend(ZOOM_PRESETS.iter().map(|preset| format!("{preset}%")));
        let selected = if has_custom {
            Some(0)
        } else {
            ZOOM_PRESETS.iter().position(|preset| *preset == percent)
        };
        ComboBox::new()
            .items_source(labels)
            .selected_index(selected)
            .min_width(78.0)
            .margin(Thickness::new(5.0, 0.0, 5.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .grid_column(2)
            .on_selection_changed(context.callback(LightboxMessage::ComboZoom))
            .into()
    }

    fn stage(&self, item: &LightboxItem, context: &mut ViewContext<Self>) -> View {
        let host = Grid::new()
            .element_ref(&self.host_ref)
            .background(Color::transparent())
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .opacity(if item.is_video { 1.0 } else { 0.0 })
            .is_hit_test_visible(item.is_video);

        let mut children = vec![KeyedView::new("video", host)];
        if !item.is_video {
            let (natural_w, natural_h) = natural_size(item);
            let scale = self.effective_scale(item);
            let media = image(&item.uri)
                .stretch(Stretch::Uniform)
                .width(natural_w * scale)
                .height(natural_h * scale)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center);
            children.push(KeyedView::new(
                "image",
                ScrollView::new()
                    .content_orientation(ScrollingContentOrientation::None)
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .vertical_alignment(VerticalAlignment::Stretch)
                    .is_hit_test_visible(false)
                    .content(
                        Border::new()
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center)
                            .translation(self.pan.0, self.pan.1)
                            .content(media),
                    ),
            ));
        }

        Border::new()
            .grid_row(2)
            .grid_row_span(6)
            .margin(Thickness::new(68.0, 0.0, 68.0, 10.0))
            .capture_pointer_on_press(true)
            .on_pointer_pressed(context.callback(LightboxMessage::DragStart))
            .on_pointer_moved(context.callback(LightboxMessage::DragMove))
            .on_pointer_released({
                let end = context.message(LightboxMessage::DragEnd);
                move |_| end.call(())
            })
            .on_pointer_canceled({
                let end = context.message(LightboxMessage::DragEnd);
                move || end.call(())
            })
            .on_pointer_capture_lost({
                let end = context.message(LightboxMessage::DragEnd);
                move || end.call(())
            })
            .on_double_tapped(context.message(LightboxMessage::DoubleTap))
            .content(Grid::new().keyed_children(children))
            .into()
    }

    fn comment_view(&self, caption: &str, active: bool, context: &mut ViewContext<Self>) -> View {
        let long = needs_read_more(caption);
        let expanded = self.caption_expanded || !long;
        let background = if expanded {
            Color::argb(0xCD, 0x00, 0x00, 0x00)
        } else {
            Color::argb(0x81, 0x00, 0x00, 0x00)
        };

        let mut text = TextBlock::new()
            .text(caption)
            .font_size(14.0)
            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
            .text_alignment(TextAlignment::Center)
            .text_wrapping(TextWrapping::Wrap)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .is_text_selection_enabled(true)
            .margin(Thickness::new(10.0, 4.0, 10.0, 4.0));
        if !expanded {
            text = text.max_lines(2);
        }
        let scroll = ScrollView::new()
            .content_orientation(ScrollingContentOrientation::Vertical)
            .horizontal_scroll_bar_visibility(ScrollingScrollBarVisibility::Hidden)
            .vertical_scroll_bar_visibility(ScrollingScrollBarVisibility::Auto)
            .grid_column(0)
            .grid_column_span(if long { 1 } else { 2 })
            .content(text);

        let mut cells = vec![KeyedView::new("text", scroll)];
        if long {
            let toggle = context.message(LightboxMessage::ToggleCaption);
            cells.push(KeyedView::new(
                "read-more",
                Border::new()
                    .grid_column(1)
                    .margin(Thickness::new(-10.0, 4.0, 10.0, 4.0))
                    .background(Color::transparent())
                    .on_pointer_released(move |_| toggle.call(()))
                    .content(
                        TextBlock::new()
                            .text(if expanded { "Read less" } else { "Read more" })
                            .font_size(14.0)
                            .font_weight(FontWeight::SEMI_BOLD)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                    ),
            ));
        }

        Border::new()
            .grid_row(4)
            .margin(Thickness::new(16.0, 0.0, 16.0, 10.0))
            .max_height(400.0)
            .padding(Thickness::new(2.0, 4.0, 2.0, 4.0))
            .corner_radius(6.0)
            .background(background)
            .horizontal_alignment(HorizontalAlignment::Center)
            .translation(0.0, if active { 0.0 } else { 46.0 })
            .translation_transition(Duration::from_millis(100))
            .opacity(if active { 1.0 } else { 0.0 })
            .opacity_transition(Duration::from_millis(100))
            .is_hit_test_visible(active)
            .content(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::STAR])
                    .keyed_children(cells),
            )
            .into()
    }

    fn transport_controls(&self, context: &mut ViewContext<Self>) -> View {
        let elapsed = format_duration(self.position_secs.floor().max(0.0) as u32);
        let remaining =
            format_duration((self.duration_secs - self.position_secs).ceil().max(0.0) as u32);
        let play_glyph = if self.is_playing {
            "\u{E769}"
        } else {
            "\u{E768}"
        };
        let play = context.message(LightboxMessage::TogglePlay);
        let play_button = Button::new()
            .style(ButtonStyle::Subtle)
            .width(46.0)
            .height(BUTTON_SIZE)
            .grid_column(0)
            .content(icon_glyph(play_glyph))
            .on_click(move || play.call(()));

        let seek = Slider::new()
            .grid_column(2)
            .margin(Thickness::new(10.0, 0.0, 10.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .minimum(0.0)
            .maximum(self.duration_secs.max(1.0))
            .value(self.position_secs.min(self.duration_secs.max(1.0)))
            .step_frequency(0.2)
            .on_value_changed(context.callback(LightboxMessage::Seek));

        let volume_glyph = if self.is_muted || self.volume <= 0.01 {
            "\u{E74F}"
        } else {
            "\u{E767}"
        };
        let volume_slider = Slider::new()
            .minimum(0.0)
            .maximum(1.0)
            .value(if self.is_muted { 0.0 } else { self.volume })
            .step_frequency(0.01)
            .on_value_changed(context.callback(LightboxMessage::SetVolume));
        let volume_button = Button::new()
            .style(ButtonStyle::Subtle)
            .width(46.0)
            .height(BUTTON_SIZE)
            .grid_column(4)
            .content(icon_glyph(volume_glyph))
            .flyout_with(
                Flyout::rich(
                    Grid::new()
                        .min_width(150.0)
                        .keyed_children([KeyedView::new("volume", volume_slider)]),
                )
                .placement(FlyoutPlacement::TopEdgeAlignedRight),
            );

        let bar = Border::new().corner_radius(4.0).content(
            Grid::new().keyed_children([
                KeyedView::new(
                    "backdrop",
                    SystemBackdropElement::new()
                        .system_backdrop(SystemBackdrop::Acrylic)
                        .corner_radius(4.0),
                ),
                KeyedView::new(
                    "tint",
                    Border::new()
                        .corner_radius(4.0)
                        .background(Color::argb(0xCC, 0x29, 0x29, 0x29)),
                ),
                KeyedView::new(
                    "content",
                    Grid::new()
                        .columns([
                            GridLength::Auto,
                            GridLength::Pixel(60.0),
                            GridLength::STAR,
                            GridLength::Pixel(60.0),
                            GridLength::Auto,
                        ])
                        .keyed_children([
                            KeyedView::new("play", play_button),
                            KeyedView::new("elapsed", time_label(&elapsed).grid_column(1)),
                            KeyedView::new("seek", seek),
                            KeyedView::new("remaining", time_label(&remaining).grid_column(3)),
                            KeyedView::new("volume", volume_button),
                        ]),
                ),
            ]),
        );

        let visible = self.controls_visible;
        Border::new()
            .grid_row(7)
            .margin(Thickness::new(100.0, 0.0, 100.0, 16.0))
            .translation(0.0, if visible { 0.0 } else { 46.0 })
            .translation_transition(Duration::from_millis(100))
            .opacity(if visible { 1.0 } else { 0.0 })
            .opacity_transition(Duration::from_millis(100))
            .is_hit_test_visible(visible)
            .content(bar)
            .into()
    }
}

impl Component for LightboxOverlay {
    type Input = LightboxProps;
    type Message = LightboxMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let root_ref = ElementRef::new();
        let host_ref = ElementRef::new();
        let observed =
            context.callback(|event| LightboxMessage::VideoHost(Arc::new(SendHostEvent(event))));
        let host_observation = host_ref.observe_composition_host(move |event| observed.call(event));
        let _ = context
            .run_window(|handle| LightboxMessage::WindowHandle(handle.as_raw() as isize));
        let _ = root_ref.request_focus();
        let focus_timer = Some(context.set_timeout(
            Duration::from_millis(60),
            LightboxMessage::FocusRoot,
        ));

        Self {
            root_ref,
            host_ref,
            _host_observation: host_observation,
            compositor: None,
            stage_size: (0.0, 0.0),
            scale: 0.0,
            pan: (0.0, 0.0),
            drag: None,
            last_index: input.current_index,
            caption_expanded: false,
            zoom_repeat: None,
            zoom_hover: None,
            _zoom_repeat_timer: None,
            gpu: None,
            player: None,
            video_token: None,
            video_message_id: None,
            alive: Arc::new(AtomicBool::new(true)),
            frame_signal: Arc::new((Mutex::new(FrameSignal::default()), Condvar::new())),
            _frame_task: None,
            _poll_timer: None,
            is_playing: false,
            is_muted: false,
            volume: 1.0,
            position_secs: 0.0,
            duration_secs: 1.0,
            controls_visible: true,
            activity_pending: Rc::new(Cell::new(false)),
            _idle_timer: None,
            _activity_timer: None,
            playback_guard_until: None,
            focus_attempts: 0,
            notice: None,
            _notice_timer: None,
            window_handle: None,
            accent: system_accent(),
            last_window_title: RefCell::new(None),
            _focus_timer: focus_timer,
            _save_task: None,
        }
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        let index = self.current_index(input);
        if index != self.last_index {
            self.scale = 0.0;
            self.pan = (0.0, 0.0);
            self.drag = None;
            self.caption_expanded = false;
            self.zoom_repeat = None;
            self.zoom_hover = None;
            self._zoom_repeat_timer = None;
        }
        self.last_index = index;
        self._idle_timer = None;
        self.controls_visible = true;
        self.sync_video(input.items.get(index), context);
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        let input = context.input();
        let index = self.current_index(input);
        let item = input.items.get(index);
        let is_video = item.is_some_and(|item| item.is_video);

        match message {
            LightboxMessage::Close => input.on_close.call(()),
            LightboxMessage::Prev => {
                if index > 0 {
                    input
                        .on_select_message
                        .call(input.items[index - 1].message_id.clone());
                }
            }
            LightboxMessage::Next => {
                if index + 1 < input.items.len() {
                    input
                        .on_select_message
                        .call(input.items[index + 1].message_id.clone());
                }
            }
            LightboxMessage::ZoomIn => self.step_zoom(item, ZOOM_STEP),
            LightboxMessage::ZoomOut => self.step_zoom(item, 1.0 / ZOOM_STEP),
            LightboxMessage::ZoomRepeatStart(zoom_in) => {
                self.step_zoom(item, if zoom_in { ZOOM_STEP } else { 1.0 / ZOOM_STEP });
                self.zoom_repeat = Some(zoom_in);
                self._zoom_repeat_timer = Some(context.set_timeout(
                    Duration::from_millis(500),
                    LightboxMessage::ZoomRepeatTick,
                ));
            }
            LightboxMessage::ZoomRepeatTick => {
                if let Some(zoom_in) = self.zoom_repeat {
                    self.step_zoom(item, if zoom_in { ZOOM_STEP } else { 1.0 / ZOOM_STEP });
                    self._zoom_repeat_timer = Some(context.set_timeout(
                        Duration::from_millis(250),
                        LightboxMessage::ZoomRepeatTick,
                    ));
                }
            }
            LightboxMessage::ZoomRepeatStop => {
                self.zoom_repeat = None;
                self._zoom_repeat_timer = None;
            }
            LightboxMessage::ZoomHoverEnter(zoom_in) => self.zoom_hover = Some(zoom_in),
            LightboxMessage::ZoomHoverExit(zoom_in) => {
                if self.zoom_hover == Some(zoom_in) {
                    self.zoom_hover = None;
                }
                if self.zoom_repeat == Some(zoom_in) {
                    self.zoom_repeat = None;
                    self._zoom_repeat_timer = None;
                }
            }
            LightboxMessage::ToggleZoomMode => {
                let Some(item) = item.filter(|item| !item.is_video) else {
                    return;
                };
                let fit = self.fit_scale_for(item);
                let at_fit = (self.effective_scale(item) - fit).abs() < 0.001;
                self.scale = if at_fit {
                    if (fit - 1.0).abs() < 0.001 { 2.0 } else { 1.0 }
                } else {
                    0.0
                };
                self.pan = (0.0, 0.0);
            }
            LightboxMessage::ComboZoom(selection) => {
                let Some(item) = item.filter(|item| !item.is_video) else {
                    return;
                };
                let Some(selection) = selection else {
                    return;
                };
                if let Some(percent) = preset_for_selection(selection, self.zoom_percent(item)) {
                    self.set_scale(item, f64::from(percent) / 100.0);
                }
            }
            LightboxMessage::DoubleTap => {
                let Some(item) = item.filter(|item| !item.is_video) else {
                    return;
                };
                let fit = self.fit_scale_for(item);
                let at_fit = (self.effective_scale(item) - fit).abs() < 0.001;
                self.scale = if at_fit {
                    clamp_scale(fit * 2.0, fit)
                } else {
                    0.0
                };
                self.pan = (0.0, 0.0);
            }
            LightboxMessage::DragStart(info) => {
                if !is_video && is_primary_press(&info) {
                    self.drag = Some((info.window_x, info.window_y));
                }
            }
            LightboxMessage::DragMove(info) => {
                if let (Some((last_x, last_y)), Some(item)) = (self.drag, item) {
                    self.pan.0 += info.window_x - last_x;
                    self.pan.1 += info.window_y - last_y;
                    self.drag = Some((info.window_x, info.window_y));
                    self.clamp_pan(item);
                }
            }
            LightboxMessage::DragEnd => {
                self.drag = None;
                let _ = self.root_ref.request_focus();
            }
            LightboxMessage::ToggleCaption => self.caption_expanded = !self.caption_expanded,
            LightboxMessage::FocusRoot => {
                self._focus_timer = None;
                if !self.root_ref.request_focus() && self.focus_attempts < 10 {
                    self.focus_attempts += 1;
                    self._focus_timer = Some(context.set_timeout(
                        Duration::from_millis(60),
                        LightboxMessage::FocusRoot,
                    ));
                }
            }
            LightboxMessage::VideoHost(event) => match &event.0 {
                CompositionHostEvent::Ready {
                    compositor,
                    width,
                    height,
                    ..
                } => {
                    self.compositor = Some(compositor.clone());
                    self.stage_size = (*width, *height);
                    if self.gpu.is_none()
                        && let Some(item) = item.filter(|item| item.is_video)
                    {
                        self.setup_player_and_gpu(compositor, *width, *height, item, context);
                    }
                }
                CompositionHostEvent::Metrics { width, height, .. } => {
                    self.stage_size = (*width, *height);
                    if let Some(gpu) = &self.gpu
                        && *width > 0.0
                        && *height > 0.0
                    {
                        gpu.root_visual.set_size(*width as f32, *height as f32);
                        gpu.sprite_visual.set_size(*width as f32, *height as f32);
                    }
                    if let Some(item) = item.filter(|item| !item.is_video) {
                        self.clamp_pan(item);
                    }
                }
            },
            LightboxMessage::RenderFrame => {
                if self.player.is_some() && self.alive.load(Ordering::Acquire) {
                    self.render_current_frame();
                    self.spawn_frame_waiter(context);
                }
            }
            LightboxMessage::PollPlayback => {
                self._poll_timer = None;
                if self.player.is_some() && self.alive.load(Ordering::Acquire) {
                    self.poll_playback();
                    self.arm_poll_timer(context);
                }
            }
            LightboxMessage::TogglePlay => {
                if let Some(player) = &self.player {
                    if self.is_playing {
                        let _ = player.Pause();
                        self.is_playing = false;
                        self._poll_timer = None;
                    } else {
                        if self.position_secs >= self.duration_secs - 0.1
                            && let Ok(session) = player.PlaybackSession()
                        {
                            let _ = session.SetPosition(windows_reactor::TimeSpan { duration: 0 });
                            self.position_secs = 0.0;
                        }
                        let _ = player.Play();
                        self.is_playing = true;
                        self.arm_poll_timer(context);
                    }
                }
                self.playback_guard_until = Some(Instant::now() + Duration::from_millis(500));
                self.show_controls(context);
            }
            LightboxMessage::Seek(secs) => {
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
                    self.playback_guard_until = Some(Instant::now() + Duration::from_millis(1000));
                }
            }
            LightboxMessage::SetVolume(vol) => {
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
            LightboxMessage::PointerActivity => {
                if is_video {
                    self.show_controls(context);
                }
            }
            LightboxMessage::HideControls => {
                self._idle_timer = None;
                if self.is_playing {
                    self.controls_visible = false;
                }
                self.activity_pending.set(true);
            }
            LightboxMessage::EnableActivity => {
                self._activity_timer = None;
                self.activity_pending.set(true);
            }
            LightboxMessage::WindowHandle(handle) => self.window_handle = Some(handle),
            LightboxMessage::SaveAs => {
                if let Some(item) = item
                    && let Some(error) = self.start_save(item, context)
                {
                    self.show_notice(&error, context);
                }
            }
            LightboxMessage::OpenWith => {
                if let Some(item) = item
                    && !self.open_with(item)
                {
                    self.show_notice(OPEN_FAILED, context);
                }
            }
            LightboxMessage::SaveFinished(error) => {
                if let Some(error) = error {
                    self.show_notice(&error, context);
                }
            }
            LightboxMessage::ClearNotice => {
                self.notice = None;
                self._notice_timer = None;
            }
            LightboxMessage::Noop => {}
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let index = self.current_index(input);
        let Some(item) = input.items.get(index) else {
            return Border::new().into();
        };
        let time_label = format_lightbox_timestamp(item.timestamp);
        let title = window_title(&item.sender_name, &time_label);
        {
            let mut last_title = self.last_window_title.borrow_mut();
            if last_title.as_deref() != Some(title.as_str()) {
                context.window_title(title.clone());
                *last_title = Some(title.clone());
            }
        }

        let mut children: Vec<KeyedView> = Vec::with_capacity(10);
        children.push(KeyedView::new("backdrop", backdrop_layer()));
        children.push(KeyedView::new(
            "title",
            Border::new()
                .grid_row(0)
                .background(Color::argb(0x32, 0x00, 0x00, 0x00))
                .content(
                    TextBlock::new()
                        .text(title)
                        .font_size(12.0)
                        .foreground(title_foreground())
                        .vertical_alignment(VerticalAlignment::Center)
                        .margin(Thickness::new(16.0, 0.0, 0.0, 0.0)),
                ),
        ));
        children.push(KeyedView::new(
            "topbar",
            self.top_bar(item, &time_label, context),
        ));
        children.push(KeyedView::new("stage", self.stage(item, context)));
        if index > 0 {
            children.push(KeyedView::new(
                "prev",
                nav_button(
                    "\u{E76B}",
                    HorizontalAlignment::Left,
                    context.message(LightboxMessage::Prev),
                ),
            ));
        }
        if index + 1 < input.items.len() {
            children.push(KeyedView::new(
                "next",
                nav_button(
                    "\u{E76C}",
                    HorizontalAlignment::Right,
                    context.message(LightboxMessage::Next),
                ),
            ));
        }
        if let Some(caption) = item.caption.as_deref().filter(|text| !text.trim().is_empty()) {
            children.push(KeyedView::new(
                "comment",
                self.comment_view(
                    caption,
                    !item.is_video || self.controls_visible,
                    context,
                ),
            ));
        }
        if let Some(notice) = self.notice.as_deref() {
            children.push(KeyedView::new("notice", notice_view(notice)));
        }
        if item.is_video {
            children.push(KeyedView::new(
                "transport",
                self.transport_controls(context),
            ));
        }
        if input.items.len() > 1 {
            children.push(KeyedView::new(
                "filmstrip",
                Border::new()
                    .grid_row(9)
                    .margin(Thickness::new(0.0, 0.0, 0.0, 10.0))
                    .content(View::component::<FilmStrip>(FilmStripProps {
                        items: Arc::clone(&input.items),
                        selected_id: item.message_id.clone(),
                        available_width: self.stage_size().0 + 136.0,
                        on_select: input.on_select_message.clone(),
                        accent: self.accent,
                    })),
            ));
        }

        let key_sender = context.sender();
        let activity_sender = context.sender();
        let activity = Rc::clone(&self.activity_pending);
        Border::new()
            .element_ref(&self.root_ref)
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .on_preview_key_down(RoutedCallback::new(move |info: KeyEventInfo| {
                let control = info.modifiers.contains(InputModifiers::CONTROL);
                let message = match info.key {
                    VirtualKey::ESCAPE => Some(LightboxMessage::Close),
                    VirtualKey::LEFT if !control => Some(LightboxMessage::Prev),
                    VirtualKey::RIGHT if !control => Some(LightboxMessage::Next),
                    key if control && is_zoom_in_key(key) => Some(LightboxMessage::ZoomIn),
                    key if control && is_zoom_out_key(key) => Some(LightboxMessage::ZoomOut),
                    _ => None,
                };
                match message {
                    Some(message) => {
                        let _ = key_sender.send(message);
                        true
                    }
                    None => false,
                }
            }))
            .on_pointer_moved(RoutedCallback::new(move |_info: PointerEventInfo| {
                if activity.get() {
                    let _ = activity_sender.send(LightboxMessage::PointerActivity);
                }
                false
            }))
            .content(Grid::new().rows(root_rows()).keyed_children(children))
            .into()
    }
}

#[derive(Clone)]
struct FilmStripProps {
    items: Arc<[LightboxItem]>,
    selected_id: String,
    available_width: f64,
    on_select: Callback<String>,
    accent: Color,
}

impl PartialEq for FilmStripProps {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.items, &other.items) || self.items == other.items)
            && self.selected_id == other.selected_id
            && (self.available_width - other.available_width).abs() < 0.5
            && self.accent == other.accent
    }
}

struct FilmStrip;

impl Component for FilmStrip {
    type Input = FilmStripProps;
    type Message = ();

    fn create(_input: &Self::Input, _context: &ComponentContext<Self>) -> Self {
        Self
    }

    fn view(&self, input: &Self::Input, _context: &mut ViewContext<Self>) -> View {
        let (start, end) = film_window(input);
        let items: Vec<KeyedView> = input.items[start..end]
            .iter()
            .map(|item| {
                KeyedView::new(
                    item.message_id.clone(),
                    film_item(
                        item,
                        item.message_id == input.selected_id,
                        &input.on_select,
                        input.accent,
                    ),
                )
            })
            .collect();
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .keyed_children(items)
            .into()
    }
}

fn film_window(input: &FilmStripProps) -> (usize, usize) {
    let total = input.items.len();
    let selected = input
        .items
        .iter()
        .position(|item| item.message_id == input.selected_id)
        .unwrap_or(0);
    let capacity = film_capacity(input.available_width).min(total);
    let start = selected.saturating_sub(capacity / 2).min(total - capacity);
    (start, start + capacity)
}

fn film_capacity(available_width: f64) -> usize {
    let fit = (available_width / FILM_ITEM_PITCH).floor().max(1.0) as usize;
    if fit > 1 && fit % 2 == 0 { fit - 1 } else { fit }
}

pub fn build_items(messages: &[Arc<MessageItem>], chat_jid: &str) -> Vec<LightboxItem> {
    messages
        .iter()
        .filter(|message| !message.is_deleted)
        .filter_map(|message| {
            let attachment = message.media.as_ref()?;
            if attachment.is_view_once || attachment.is_audio {
                return None;
            }
            let uri = attachment.uri.as_ref()?.clone();
            Some(LightboxItem {
                message_id: message.id.clone(),
                is_video: attachment.is_video,
                uri,
                thumb_uri: attachment.thumb_uri.clone(),
                sender_name: sender_label(message, chat_jid),
                timestamp: message.timestamp,
                caption: message.text_content.clone(),
                width: attachment.width,
                height: attachment.height,
                duration_secs: attachment.duration_secs,
                is_gif: attachment.is_gif,
            })
        })
        .collect()
}

fn sender_label(message: &MessageItem, chat_jid: &str) -> String {
    if message.is_from_me {
        return "You".to_string();
    }
    let fallback = if message.sender_name.is_empty() {
        message.push_name.as_str()
    } else {
        message.sender_name.as_str()
    };
    let jid = if chat_jid.ends_with("@g.us") {
        message.sender_jid.as_str()
    } else {
        chat_jid
    };
    let title = contact_display_title(jid, fallback, message.sender_saved);
    if !title.is_empty() {
        return title;
    }
    let phone = jid_phone(jid);
    if !phone.is_empty() {
        phone
    } else {
        "Unknown contact".to_string()
    }
}

fn root_rows() -> [GridLength; 10] {
    [
        GridLength::Pixel(TITLE_ROW_HEIGHT),
        GridLength::Auto,
        GridLength::Auto,
        GridLength::STAR,
        GridLength::Auto,
        GridLength::Auto,
        GridLength::Auto,
        GridLength::Auto,
        GridLength::Auto,
        GridLength::Auto,
    ]
}

fn backdrop_layer() -> View {
    Grid::new()
        .grid_row(0)
        .grid_row_span(10)
        .children((
            SystemBackdropElement::new().system_backdrop(SystemBackdrop::Acrylic),
            Border::new().background(Color::argb(0xE6, 0x33, 0x33, 0x33)),
        ))
        .into()
}

fn notice_view(text: &str) -> View {
    Border::new()
        .grid_row(6)
        .margin(Thickness::new(16.0, 0.0, 16.0, 20.0))
        .padding(Thickness::new(8.0, 8.0, 8.0, 8.0))
        .corner_radius(6.0)
        .background(Color::argb(0x81, 0x00, 0x00, 0x00))
        .horizontal_alignment(HorizontalAlignment::Center)
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    icon_glyph("\u{E946}"),
                    TextBlock::new()
                        .text(text)
                        .font_size(12.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                )),
        )
        .into()
}

fn nav_button(glyph: &str, alignment: HorizontalAlignment, on_click: Callback<()>) -> View {
    Button::new()
        .style(ButtonStyle::Subtle)
        .width(BUTTON_SIZE)
        .height(BUTTON_SIZE)
        .margin(Thickness::new(12.0, 12.0, 12.0, 12.0))
        .grid_row(2)
        .grid_row_span(7)
        .horizontal_alignment(alignment)
        .vertical_alignment(VerticalAlignment::Center)
        .content(icon_glyph(glyph))
        .on_click(move || on_click.call(()))
        .into()
}

fn icon_button(glyph: &str, on_click: Callback<()>) -> Button {
    Button::new()
        .style(ButtonStyle::Subtle)
        .width(BUTTON_SIZE)
        .height(BUTTON_SIZE)
        .padding(Thickness::new(12.0, 12.0, 12.0, 12.0))
        .vertical_alignment(VerticalAlignment::Center)
        .content(icon_glyph(glyph))
        .on_click(move || on_click.call(()))
}

fn zoom_button(
    zoom_in: bool,
    state: &LightboxOverlay,
    context: &mut ViewContext<LightboxOverlay>,
) -> View {
    let enter = context.message(LightboxMessage::ZoomHoverEnter(zoom_in));
    let exit_entered = context.message(LightboxMessage::ZoomHoverExit(zoom_in));
    let exit_released = context.message(LightboxMessage::ZoomHoverExit(zoom_in));
    let start = context.message(LightboxMessage::ZoomRepeatStart(zoom_in));
    let stop_released = context.message(LightboxMessage::ZoomRepeatStop);
    let stop_canceled = context.message(LightboxMessage::ZoomRepeatStop);
    let stop_capture_lost = context.message(LightboxMessage::ZoomRepeatStop);
    let pressed = state.zoom_repeat == Some(zoom_in);
    let overlay = if pressed {
        Color::argb(0x1A, 0xFF, 0xFF, 0xFF)
    } else if state.zoom_hover == Some(zoom_in) {
        Color::argb(0x12, 0xFF, 0xFF, 0xFF)
    } else {
        Color::transparent()
    };
    let glyph = if zoom_in { "\u{E8A3}" } else { "\u{E71F}" };
    Border::new()
        .width(BUTTON_SIZE)
        .height(BUTTON_SIZE)
        .corner_radius(4.0)
        .background(overlay)
        .vertical_alignment(VerticalAlignment::Center)
        .grid_column(if zoom_in { 4 } else { 5 })
        .capture_pointer_on_press(true)
        .on_pointer_entered(move |_| enter.call(()))
        .on_pointer_exited(move |_| exit_entered.call(()))
        .on_pointer_pressed(move |_| start.call(()))
        .on_pointer_released(move |info: PointerEventInfo| {
            let inside = (0.0..=BUTTON_SIZE).contains(&info.x)
                && (0.0..=BUTTON_SIZE).contains(&info.y);
            if inside {
                stop_released.call(());
            } else {
                exit_released.call(());
            }
        })
        .on_pointer_canceled(move || stop_canceled.call(()))
        .on_pointer_capture_lost(move || stop_capture_lost.call(()))
        .content(
            icon_glyph(glyph)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center),
        )
        .into()
}

fn icon_glyph(glyph: &str) -> FontIcon {
    FontIcon::new()
        .glyph(glyph)
        .font_size(ICON_SIZE)
        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
}

fn time_label(text: &str) -> TextBlock {
    TextBlock::new()
        .text(text)
        .font_size(12.0)
        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
        .margin(Thickness::new(4.0, 0.0, 4.0, 0.0))
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
}

fn title_foreground() -> Color {
    Color::argb(0x9A, 0xFF, 0xFF, 0xFF)
}

fn film_item(
    item: &LightboxItem,
    selected: bool,
    on_select: &Callback<String>,
    accent: Color,
) -> View {
    let thumb: View = match item.thumb_uri.as_deref() {
        Some(uri) => image(uri)
            .stretch(Stretch::UniformToFill)
            .grid_row(0)
            .grid_row_span(2)
            .into(),
        None => FontIcon::new()
            .glyph(if item.is_video { "\u{E714}" } else { "\u{E8B9}" })
            .font_size(ICON_SIZE)
            .foreground(Color::argb(0x99, 0xFF, 0xFF, 0xFF))
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Center)
            .grid_row(0)
            .grid_row_span(2)
            .into(),
    };
    let mut tile_children = vec![KeyedView::new("thumb", thumb)];
    if item.is_video
        && let Some(seconds) = item.duration_secs
    {
        tile_children.push(KeyedView::new("duration", duration_pill(seconds)));
    }
    let tile = Border::new()
        .width(FILM_ITEM_SIZE)
        .height(FILM_ITEM_SIZE)
        .corner_radius(4.0)
        .background(Color::argb(0x33, 0xFF, 0xFF, 0xFF))
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .content(
            Grid::new()
                .rows([GridLength::STAR, GridLength::STAR])
                .keyed_children(tile_children),
        );

    let ring_brush = if selected {
        accent
    } else {
        Color::transparent()
    };
    let outer_brush = if selected {
        Color::rgb(0x33, 0x33, 0x33)
    } else {
        Color::transparent()
    };
    let outer = Border::new()
        .margin(Thickness::new(-1.0, -1.0, -1.0, -1.0))
        .border_brush(outer_brush)
        .border_thickness(Thickness::new(2.0, 2.0, 2.0, 2.0))
        .corner_radius(6.0);
    let inner = Border::new()
        .margin(Thickness::new(1.0, 1.0, 1.0, 1.0))
        .border_brush(ring_brush)
        .border_thickness(Thickness::new(2.0, 2.0, 2.0, 2.0))
        .corner_radius(5.0);

    let message_id = item.message_id.clone();
    let select = on_select.clone();
    Border::new()
        .width(FILM_ITEM_PITCH)
        .height(FILM_ITEM_PITCH)
        .background(Color::transparent())
        .on_pointer_pressed(move |info: PointerEventInfo| {
            if is_primary_press(&info) {
                select.call(message_id.clone());
            }
        })
        .content(Grid::new().keyed_children(vec![
            KeyedView::new("outer", outer),
            KeyedView::new("inner", inner),
            KeyedView::new("tile", tile),
        ]))
        .into()
}

fn duration_pill(seconds: u32) -> View {
    Border::new()
        .grid_row(1)
        .padding(Thickness::new(4.0, 2.0, 4.0, 2.0))
        .corner_radius(4.0)
        .background(Color::argb(0xCC, 0x00, 0x00, 0x00))
        .horizontal_alignment(HorizontalAlignment::Center)
        .vertical_alignment(VerticalAlignment::Center)
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(2.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children((
                    FontIcon::new()
                        .glyph("\u{E714}")
                        .font_size(10.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                    TextBlock::new()
                        .text(format_duration(seconds))
                        .font_size(10.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                )),
        )
        .into()
}

fn system_accent() -> Color {
    UISettings::new()
        .ok()
        .and_then(|settings| settings.GetColorValue(UIColorType::Accent).ok())
        .map(|color| Color::argb(color.A, color.R, color.G, color.B))
        .unwrap_or(Color::rgb(0x00, 0x78, 0xD4))
}

fn is_primary_press(info: &PointerEventInfo) -> bool {
    info.is_left_button_pressed && !info.is_right_button_pressed && !info.is_middle_button_pressed
}

fn is_zoom_in_key(key: VirtualKey) -> bool {
    key == VirtualKey(0xBB) || key == VirtualKey(0x6B)
}

fn is_zoom_out_key(key: VirtualKey) -> bool {
    key == VirtualKey(0xBD) || key == VirtualKey(0x6D)
}

fn natural_size(item: &LightboxItem) -> (f64, f64) {
    match (item.width, item.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            (f64::from(width), f64::from(height))
        }
        _ => (640.0, 480.0),
    }
}

fn fit_scale(natural: (f64, f64), stage: (f64, f64)) -> f64 {
    (stage.0 / natural.0).min(stage.1 / natural.1).min(MAX_SCALE)
}

fn clamp_scale(scale: f64, fit: f64) -> f64 {
    scale.clamp(fit.min(1.0), MAX_SCALE)
}

fn clamp_pan(pan: (f64, f64), displayed: (f64, f64), stage: (f64, f64)) -> (f64, f64) {
    let max_x = ((displayed.0 - stage.0) / 2.0).max(0.0);
    let max_y = ((displayed.1 - stage.1) / 2.0).max(0.0);
    (pan.0.clamp(-max_x, max_x), pan.1.clamp(-max_y, max_y))
}

fn preset_for_selection(selection: usize, current_percent: i32) -> Option<i32> {
    let has_custom = !ZOOM_PRESETS.contains(&current_percent);
    let index = if has_custom {
        selection.checked_sub(1)?
    } else {
        selection
    };
    ZOOM_PRESETS.get(index).copied()
}

fn needs_read_more(caption: &str) -> bool {
    caption.chars().count() > 110 || caption.contains('\n')
}

fn window_title(sender: &str, time_label: &str) -> String {
    if time_label.is_empty() {
        format!("Prosa - {sender}")
    } else {
        format!("Prosa - {sender}, {time_label}")
    }
}

fn format_lightbox_timestamp(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    chrono::DateTime::from_timestamp_millis(ts_ms)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%d/%m/%Y %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn save_file_name(is_video: bool, ts_ms: i64) -> String {
    let kind = if is_video { "Video" } else { "Image" };
    let stamp = if ts_ms <= 0 {
        String::new()
    } else {
        chrono::DateTime::from_timestamp_millis(ts_ms)
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d at %H.%M.%S")
                    .to_string()
            })
            .unwrap_or_default()
    };
    if stamp.is_empty() {
        format!("WhatsApp {kind}")
    } else {
        format!("WhatsApp {kind} {stamp}")
    }
}

fn local_path_from_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file:///")
        .or_else(|| uri.strip_prefix("file://"))?;
    let mut decoded: Vec<u8> = Vec::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let escape = (bytes[index] == b'%')
            .then(|| rest.get(index + 1..index + 3))
            .flatten()
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        match escape {
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    Some(PathBuf::from(
        String::from_utf8_lossy(&decoded).replace('/', "\\"),
    ))
}

fn save_to_destination(
    operation: &windows::Foundation::IAsyncOperation<windows::Storage::StorageFile>,
    source: &PathBuf,
) -> Option<String> {
    let file = match operation.join() {
        Ok(file) => file,
        Err(_) if operation.Status() == Ok(AsyncStatus::Canceled) => return None,
        Err(_) => return Some(SAVE_FAILED.to_string()),
    };
    if file.as_raw().is_null() {
        return None;
    }
    let destination = file.Path().ok()?;
    std::fs::copy(source, PathBuf::from(destination.to_string_lossy()))
        .err()
        .map(|_| SAVE_FAILED.to_string())
}

pub(crate) fn start_source(player: &MediaPlayer, uri: &str) -> bool {
    match Uri::CreateUri(&HSTRING::from(uri)).and_then(|uri| MediaSource::CreateFromUri(&uri)) {
        Ok(source) if player.SetSource(&source).is_ok() => {
            let _ = player.Play();
            true
        }
        _ => false,
    }
}

pub(crate) fn create_d3d_d2d_devices() -> windows::core::Result<(ID3D11Device, ID2D1Device)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_scale_uses_the_tightest_axis() {
        assert_eq!(fit_scale((1000.0, 500.0), (500.0, 500.0)), 0.5);
        assert_eq!(fit_scale((500.0, 1000.0), (500.0, 500.0)), 0.5);
        assert_eq!(fit_scale((100.0, 100.0), (500.0, 500.0)), 5.0);
    }

    #[test]
    fn scale_is_clamped_between_fit_and_maximum() {
        assert_eq!(clamp_scale(0.1, 0.5), 0.5);
        assert_eq!(clamp_scale(2.0, 0.5), 2.0);
        assert_eq!(clamp_scale(50.0, 0.5), MAX_SCALE);
        assert_eq!(clamp_scale(0.2, 3.0), 1.0);
        assert_eq!(clamp_scale(4.0, 3.0), 4.0);
    }

    #[test]
    fn pan_is_limited_to_the_overflow_of_each_axis() {
        assert_eq!(clamp_pan((100.0, -100.0), (1000.0, 500.0), (500.0, 500.0)), (100.0, 0.0));
        assert_eq!(clamp_pan((-400.0, 400.0), (1000.0, 1000.0), (500.0, 500.0)), (-250.0, 250.0));
        assert_eq!(clamp_pan((30.0, 30.0), (200.0, 200.0), (500.0, 500.0)), (0.0, 0.0));
    }

    #[test]
    fn combo_selection_maps_to_presets() {
        assert_eq!(preset_for_selection(3, 100), Some(100));
        assert_eq!(preset_for_selection(0, 63), None);
        assert_eq!(preset_for_selection(1, 63), Some(25));
        assert_eq!(preset_for_selection(9, 100), None);
    }

    #[test]
    fn timestamp_is_empty_when_missing() {
        assert_eq!(format_lightbox_timestamp(0), "");
        assert_eq!(format_lightbox_timestamp(-1), "");
        assert!(!format_lightbox_timestamp(1_700_000_000_000).is_empty());
    }

    #[test]
    fn save_name_uses_a_filesystem_safe_stamp() {
        let name = save_file_name(true, 1_700_000_000_000);
        assert!(name.starts_with("WhatsApp Video "));
        assert!(!name.contains(':'));
        assert_eq!(save_file_name(false, 0), "WhatsApp Image");
    }

    #[test]
    fn uri_is_converted_back_to_a_local_path() {
        assert_eq!(
            local_path_from_uri("file:///C:/Users/Renato/media/images/a.jpg"),
            Some(PathBuf::from("C:\\Users\\Renato\\media\\images\\a.jpg"))
        );
        assert_eq!(
            local_path_from_uri("file:///C:/a%20b/c.jpg"),
            Some(PathBuf::from("C:\\a b\\c.jpg"))
        );
        assert_eq!(local_path_from_uri("https://example.com/a.jpg"), None);
    }

    #[test]
    fn read_more_only_for_long_captions() {
        assert!(!needs_read_more("short caption"));
        assert!(needs_read_more(&"a".repeat(111)));
        assert!(needs_read_more("line one\nline two"));
    }

    #[test]
    fn window_title_falls_back_to_the_sender() {
        assert_eq!(window_title("Ana", ""), "Prosa - Ana");
        assert_eq!(window_title("Ana", "17/12/2026 10:00"), "Prosa - Ana, 17/12/2026 10:00");
    }

    #[test]
    fn zoom_shortcuts_match_plus_and_minus_keys() {
        assert!(is_zoom_in_key(VirtualKey(0xBB)));
        assert!(is_zoom_in_key(VirtualKey(0x6B)));
        assert!(!is_zoom_in_key(VirtualKey(0xBD)));
        assert!(is_zoom_out_key(VirtualKey(0xBD)));
        assert!(is_zoom_out_key(VirtualKey(0x6D)));
    }

    #[test]
    fn film_capacity_is_odd_and_fits_the_width() {
        assert_eq!(film_capacity(52.0 * 10.0), 9);
        assert_eq!(film_capacity(52.0 * 11.0 + 10.0), 11);
        assert_eq!(film_capacity(10.0), 1);
    }

    #[test]
    fn fit_scale_never_exceeds_the_maximum() {
        assert_eq!(fit_scale((10.0, 10.0), (500.0, 500.0)), MAX_SCALE);
    }
}
