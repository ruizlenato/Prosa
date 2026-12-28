use std::cell::RefCell;
use std::collections::HashSet;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Media::Playback::MediaPlayer;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, D2D1_INTERPOLATION_MODE_LINEAR,
    ID2D1DeviceContext,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows::core::{IInspectable, Interface};
use windows_composition::{
    CompositionColor, CompositionDrawingSurface, Compositor, ContainerVisual, SpriteVisual,
    SurfaceStretch, Vector3,
};
use windows_reactor::*;

use crate::protocol::models::{StatusGroup, StatusItem};
use crate::screens::chat_row::avatar_placeholder;
use crate::screens::status::{
    format_status_time, status_avatar_uri, status_bg_color, status_group_title,
};
use crate::screens::lightbox::{SendHostEvent, create_d3d_d2d_devices, start_source};
use crate::screens::{contact_display_title, image};

const TITLE_ROW_HEIGHT: f64 = 32.0;
const PROGRESS_HEIGHT: f32 = 3.0;
const PROGRESS_GAP: f32 = 4.0;
const STATIC_DURATION_MS: f64 = 5_000.0;
const FALLBACK_VIDEO_DURATION_MS: f64 = 10_000.0;
const FALLBACK_STAGE_WIDTH: f64 = 440.0;
const TAP_MAX_MS: u128 = 300;
const QUICK_REACTIONS: [&str; 8] = ["😍", "😂", "😮", "😢", "🙏", "👏", "🎉", "💯"];

#[derive(Clone, Default)]
pub struct StatusViewerKeyBridge {
    inner: Rc<RefCell<Option<(LocalSender<StatusViewerMessage>, Arc<AtomicBool>)>>>,
}

impl StatusViewerKeyBridge {
    pub fn attach(&self, sender: LocalSender<StatusViewerMessage>, reply_focused: Arc<AtomicBool>) {
        *self.inner.borrow_mut() = Some((sender, reply_focused));
    }

    pub fn detach(&self) {
        self.inner.borrow_mut().take();
    }

    pub fn handle_key(&self, info: KeyEventInfo) -> bool {
        let target = self.inner.borrow().clone();
        let Some((sender, reply_focused)) = target else {
            return false;
        };
        let message = if reply_focused.load(Ordering::Acquire) {
            match info.key {
                VirtualKey::ESCAPE => Some(StatusViewerMessage::ReplyEscape),
                VirtualKey::ENTER if !info.modifiers.contains(InputModifiers::SHIFT) => {
                    Some(StatusViewerMessage::SendReply)
                }
                _ => None,
            }
        } else {
            match info.key {
                VirtualKey::ESCAPE => Some(StatusViewerMessage::Close),
                VirtualKey::LEFT => Some(StatusViewerMessage::Prev),
                VirtualKey::RIGHT => Some(StatusViewerMessage::Next),
                VirtualKey::UP => Some(StatusViewerMessage::PrevContact),
                VirtualKey::DOWN => Some(StatusViewerMessage::NextContact),
                VirtualKey::SPACE => Some(StatusViewerMessage::TogglePause),
                _ => None,
            }
        };
        match message {
            Some(msg) => {
                let _ = sender.send(msg);
                true
            }
            None => false,
        }
    }
}

#[derive(Clone)]
pub struct StatusViewerProps {
    pub groups: Arc<[StatusGroup]>,
    pub sender_jid: String,
    pub item_index: usize,
    pub profile_picture_url: Option<String>,
    pub key_bridge: StatusViewerKeyBridge,
    pub on_close: Callback<()>,
    pub on_navigate: Callback<(String, usize)>,
    pub on_mark_viewed: Callback<(String, String)>,
    pub on_like_status: Callback<(String, String, bool)>,
    pub on_reply_status: Callback<(String, String, String)>,
    pub on_download_media: Callback<String>,
}

impl PartialEq for StatusViewerProps {
    fn eq(&self, other: &Self) -> bool {
        (Arc::ptr_eq(&self.groups, &other.groups) || self.groups == other.groups)
            && self.sender_jid == other.sender_jid
            && self.item_index == other.item_index
            && self.profile_picture_url == other.profile_picture_url
    }
}

#[derive(Clone)]
pub enum StatusViewerMessage {
    Close,
    Prev,
    Next,
    PrevContact,
    NextContact,
    TogglePause,
    ToggleMute,
    ToggleLike,
    ToggleViewers,
    QuickReact(&'static str),
    CardPress,
    CardRelease(f64),
    CardCancel,
    ReplyChanged(String),
    ReplyGotFocus,
    ReplyLostFocus,
    ReplyEscape,
    SendReply,
    AutoAdvance,
    FocusRoot,
    ViewportMetrics(ScrollViewMetrics),
    VideoHost(Arc<SendHostEvent>),
    ProgressHost(Arc<SendHostEvent>),
    RenderFrame,
}

struct GpuPipeline {
    d3d_device: ID3D11Device,
    drawing_surface: CompositionDrawingSurface,
    sprite_visual: SpriteVisual,
    root_visual: ContainerVisual,
    video_size: (u32, u32),
    frame_dxgi_surface: Option<IDXGISurface>,
    frame_d3d_surface: Option<IDirect3DSurface>,
    _frame_texture: Option<ID3D11Texture2D>,
}

struct ProgressBarGpu {
    compositor: Compositor,
    root_visual: ContainerVisual,
    fills: Vec<SpriteVisual>,
    segment_count: usize,
    layout_width: f64,
}

#[derive(Default)]
struct FrameSignal {
    pending: bool,
    stopped: bool,
}

pub struct StatusViewerOverlay {
    root_ref: ElementRef<Border>,
    viewport_probe: ElementRef<ScrollView>,
    _viewport_observation: ElementObservation,
    host_ref: ElementRef<Grid>,
    _host_observation: ElementObservation,
    progress_host_ref: ElementRef<Grid>,
    _progress_host_observation: ElementObservation,
    compositor: Option<windows::core::IUnknown>,
    progress_gpu: Option<ProgressBarGpu>,
    progress_size: (f64, f64),
    stage_size: (f64, f64),
    viewport_size: (f64, f64),
    gpu: Option<GpuPipeline>,
    player: Option<MediaPlayer>,
    video_token: Option<i64>,
    video_status_id: Option<String>,
    video_duration_synced: bool,
    alive: Arc<AtomicBool>,
    frame_signal: Arc<(Mutex<FrameSignal>, Condvar)>,
    _frame_task: Option<ComponentTask>,
    _advance_timer: Option<ComponentTimer>,
    _focus_timer: Option<ComponentTimer>,
    focus_attempts: u8,
    paused: bool,
    muted: bool,
    held: bool,
    held_at: Option<Instant>,
    reply_text: String,
    reply_focused: Arc<AtomicBool>,
    viewers_open: bool,
    elapsed_ms: f64,
    play_started_at: Option<Instant>,
    last_status_id: Option<String>,
    last_media_ready: bool,
    contact_queue: Vec<String>,
    unviewed_only: bool,
    key_bridge: StatusViewerKeyBridge,
    marked_ids: HashSet<String>,
    requested_downloads: HashSet<String>,
}

impl Drop for StatusViewerOverlay {
    fn drop(&mut self) {
        self.key_bridge.detach();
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

fn current_location<'a>(
    groups: &'a [StatusGroup],
    sender_jid: &str,
    item_index: usize,
) -> Option<(usize, &'a StatusGroup, usize, &'a StatusItem)> {
    let group_idx = groups.iter().position(|g| g.sender_jid == sender_jid)?;
    let group = &groups[group_idx];
    if group.items.is_empty() {
        return None;
    }
    let idx = item_index.min(group.items.len() - 1);
    Some((group_idx, group, idx, &group.items[idx]))
}

fn build_contact_queue(groups: &[StatusGroup], sender_jid: &str) -> (Vec<String>, bool) {
    let Some(opened) = groups.iter().find(|g| g.sender_jid == sender_jid) else {
        return (Vec::new(), false);
    };
    if opened.is_from_me {
        return (vec![opened.sender_jid.clone()], false);
    }
    let unviewed_only = opened.unviewed_count > 0;
    let queue = groups
        .iter()
        .filter(|g| {
            !g.is_from_me
                && !g.items.is_empty()
                && if unviewed_only {
                    g.unviewed_count > 0
                } else {
                    g.unviewed_count == 0
                }
        })
        .map(|g| g.sender_jid.clone())
        .collect();
    (queue, unviewed_only)
}

fn find_group<'a>(groups: &'a [StatusGroup], jid: &str) -> Option<&'a StatusGroup> {
    groups.iter().find(|g| g.sender_jid == jid && !g.items.is_empty())
}

fn prev_queued_group<'a>(
    groups: &'a [StatusGroup],
    queue: &[String],
    sender_jid: &str,
) -> Option<&'a StatusGroup> {
    let pos = queue.iter().position(|j| j == sender_jid)?;
    queue[..pos]
        .iter()
        .rev()
        .find_map(|jid| find_group(groups, jid))
}

fn next_queued_group<'a>(
    groups: &'a [StatusGroup],
    queue: &[String],
    sender_jid: &str,
    unviewed_only: bool,
) -> Option<&'a StatusGroup> {
    let pos = queue.iter().position(|j| j == sender_jid)?;
    queue[pos + 1..]
        .iter()
        .find_map(|jid| find_group(groups, jid).filter(|g| !unviewed_only || g.unviewed_count > 0))
}

fn first_unviewed_or_zero(group: &StatusGroup) -> usize {
    group
        .items
        .iter()
        .position(|item| !item.is_viewed)
        .unwrap_or(0)
}

fn prev_target(
    groups: &[StatusGroup],
    queue: &[String],
    sender_jid: &str,
    item_index: usize,
) -> Option<(String, usize)> {
    let (_, group, idx, _) = current_location(groups, sender_jid, item_index)?;
    if idx > 0 {
        return Some((group.sender_jid.clone(), idx - 1));
    }
    let prev_group = prev_queued_group(groups, queue, sender_jid)?;
    Some((prev_group.sender_jid.clone(), prev_group.items.len() - 1))
}

fn next_target(
    groups: &[StatusGroup],
    queue: &[String],
    unviewed_only: bool,
    sender_jid: &str,
    item_index: usize,
) -> Option<(String, usize)> {
    let (_, group, idx, _) = current_location(groups, sender_jid, item_index)?;
    if idx + 1 < group.items.len() {
        return Some((group.sender_jid.clone(), idx + 1));
    }
    let next_group = next_queued_group(groups, queue, sender_jid, unviewed_only)?;
    let next_idx = if unviewed_only {
        first_unviewed_or_zero(next_group)
    } else {
        0
    };
    Some((next_group.sender_jid.clone(), next_idx))
}

fn prev_group_target(
    groups: &[StatusGroup],
    queue: &[String],
    sender_jid: &str,
    item_index: usize,
) -> Option<(String, usize)> {
    current_location(groups, sender_jid, item_index)?;
    let prev_group = prev_queued_group(groups, queue, sender_jid)?;
    Some((prev_group.sender_jid.clone(), first_unviewed_or_zero(prev_group)))
}

fn next_group_target(
    groups: &[StatusGroup],
    queue: &[String],
    unviewed_only: bool,
    sender_jid: &str,
    item_index: usize,
) -> Option<(String, usize)> {
    current_location(groups, sender_jid, item_index)?;
    let next_group = next_queued_group(groups, queue, sender_jid, unviewed_only)?;
    Some((next_group.sender_jid.clone(), first_unviewed_or_zero(next_group)))
}

fn item_media_ready(item: &StatusItem) -> bool {
    if item.media_type == "image" || item.media_type == "video" {
        item.media.as_ref().and_then(|m| m.uri.as_deref()).is_some()
    } else {
        true
    }
}

fn compute_stage_width(viewport: (f64, f64)) -> f64 {
    let (w, h) = viewport;
    if w <= 0.0 || h <= 0.0 {
        return FALLBACK_STAGE_WIDTH;
    }
    let h_avail = (h - 74.0).max(200.0);
    (h_avail * 9.0 / 16.0).clamp(220.0, (w - 240.0).max(220.0))
}

fn adaptive_text_font_size(text: &str) -> f64 {
    let len = text.chars().count();
    if len < 40 {
        30.0
    } else if len < 140 {
        23.0
    } else if len < 400 {
        18.0
    } else {
        15.0
    }
}

impl StatusViewerOverlay {
    fn is_effectively_paused(&self) -> bool {
        self.paused
            || self.held
            || self.viewers_open
            || self.reply_focused.load(Ordering::Acquire)
            || !self.reply_text.is_empty()
    }

    fn current_elapsed_ms(&self, item: &StatusItem) -> f64 {
        if item.media_type == "video"
            && let Some(player) = &self.player
            && let Ok(session) = player.PlaybackSession()
            && let Ok(pos) = session.Position()
        {
            return (pos.duration.max(0) as f64) / 10_000.0;
        }
        let running_extra = self
            .play_started_at
            .map(|started| started.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        self.elapsed_ms + running_extra
    }

    fn snapshot_elapsed(&mut self, item: Option<&StatusItem>) {
        if let Some(started) = self.play_started_at.take() {
            if let Some(item) = item
                && item.media_type == "video"
                && let Some(player) = &self.player
                && let Ok(session) = player.PlaybackSession()
                && let Ok(pos) = session.Position()
            {
                self.elapsed_ms = (pos.duration.max(0) as f64) / 10_000.0;
            } else {
                self.elapsed_ms += started.elapsed().as_secs_f64() * 1000.0;
            }
        }
    }

    fn rebuild_progress_visuals(&mut self, segment_count: usize, width: f64) {
        let Some(gpu) = &mut self.progress_gpu else {
            return;
        };
        if segment_count == 0 || width <= 0.0 {
            return;
        }
        let total_w = width as f32;
        let gap_total = PROGRESS_GAP * (segment_count.saturating_sub(1) as f32);
        let seg_w = ((total_w - gap_total) / segment_count as f32).max(1.0);
        let root_children = gpu.root_visual.children();
        root_children.remove_all();
        gpu.root_visual.set_size(total_w, PROGRESS_HEIGHT);

        let track_brush = gpu
            .compositor
            .create_color_brush(CompositionColor::rgba(0xFF, 0xFF, 0xFF, 0x55));
        let fill_brush = gpu
            .compositor
            .create_color_brush(CompositionColor::rgb(0xFF, 0xFF, 0xFF));

        let mut fills = Vec::with_capacity(segment_count);
        for i in 0..segment_count {
            let x = i as f32 * (seg_w + PROGRESS_GAP);
            let track = gpu.compositor.create_sprite_visual();
            track.set_brush(&track_brush);
            track.set_size(seg_w, PROGRESS_HEIGHT);
            track.set_offset(x, 0.0, 0.0);
            root_children.insert_at_top(&track);

            let fill = gpu.compositor.create_sprite_visual();
            fill.set_brush(&fill_brush);
            fill.set_size(seg_w, PROGRESS_HEIGHT);
            fill.set_offset(x, 0.0, 0.0);
            fill.set_center_point(Vector3 {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            });
            fill.set_scale(Vector3 {
                x: 0.0,
                y: 1.0,
                z: 1.0,
            });
            root_children.insert_at_top(&fill);
            fills.push(fill);
        }

        gpu.fills = fills;
        gpu.segment_count = segment_count;
        gpu.layout_width = width;
    }

    fn sync_progress_and_timer(
        &mut self,
        input: &StatusViewerProps,
        context: &ComponentContext<Self>,
    ) {
        let Some((_, group, active_idx, item)) =
            current_location(&input.groups, &input.sender_jid, input.item_index)
        else {
            self._advance_timer = None;
            self.play_started_at = None;
            return;
        };

        let should_run = !self.is_effectively_paused() && item_media_ready(item);
        let duration_ms = self.current_duration_ms(item).max(1.0);
        let elapsed_now = self.current_elapsed_ms(item).clamp(0.0, duration_ms);
        let progress = (elapsed_now / duration_ms).clamp(0.0, 1.0) as f32;
        let remaining_ms = (duration_ms - elapsed_now).max(0.0);

        if should_run {
            self.elapsed_ms = elapsed_now;
            self.play_started_at = Some(Instant::now());
            self._advance_timer = Some(context.set_timeout(
                Duration::from_millis(remaining_ms.round() as u64),
                StatusViewerMessage::AutoAdvance,
            ));
        } else {
            self.elapsed_ms = elapsed_now;
            self.play_started_at = None;
            self._advance_timer = None;
        }

        let seg_count = group.items.len();
        let width = self.progress_size.0;
        let needs_rebuild = self.progress_gpu.as_ref().is_some_and(|gpu| {
            gpu.segment_count != seg_count || (gpu.layout_width - width).abs() > 0.5
        });
        if needs_rebuild {
            self.rebuild_progress_visuals(seg_count, width);
        }

        let Some(gpu) = &self.progress_gpu else {
            return;
        };
        for (i, fill) in gpu.fills.iter().enumerate() {
            if i < active_idx {
                fill.set_scale(Vector3 {
                    x: 1.0,
                    y: 1.0,
                    z: 1.0,
                });
            } else if i == active_idx {
                if should_run && remaining_ms > 1.0 {
                    let easing = gpu.compositor.create_linear_easing_function();
                    let anim = gpu.compositor.create_vector3_key_frame_animation();
                    anim.insert_key_frame(
                        0.0,
                        Vector3 {
                            x: progress,
                            y: 1.0,
                            z: 1.0,
                        },
                    );
                    anim.insert_key_frame_with_easing(
                        1.0,
                        Vector3 {
                            x: 1.0,
                            y: 1.0,
                            z: 1.0,
                        },
                        &easing,
                    );
                    anim.set_duration(Duration::from_millis(remaining_ms.round() as u64));
                    fill.start_animation("Scale", &anim);
                } else {
                    fill.set_scale(Vector3 {
                        x: progress,
                        y: 1.0,
                        z: 1.0,
                    });
                }
            } else {
                fill.set_scale(Vector3 {
                    x: 0.0,
                    y: 1.0,
                    z: 1.0,
                });
            }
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
            StatusViewerMessage::RenderFrame
        }));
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
        self.video_status_id = None;
        self.video_duration_synced = false;
    }

    fn sync_video_playback(&self) {
        if let Some(player) = &self.player {
            let _ = player.SetIsMuted(self.muted);
            if self.is_effectively_paused() {
                let _ = player.Pause();
            } else {
                let _ = player.Play();
            }
        }
    }

    fn setup_player_and_gpu(
        &mut self,
        compositor_unknown: &windows::core::IUnknown,
        width: f64,
        height: f64,
        status_id: &str,
        uri: &str,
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
        let _ = player.SetIsLoopingEnabled(false);
        let _ = player.SetIsMuted(self.muted);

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

        let _ = start_source(&player, uri);
        if self.is_effectively_paused() {
            let _ = player.Pause();
        }
        self.player = Some(player);
        self.video_token = token;
        self.video_status_id = Some(status_id.to_string());
        self.video_duration_synced = false;
        self.spawn_frame_waiter(context);
    }

    fn render_current_frame(&mut self) -> bool {
        let (Some(player), Some(gpu)) = (self.player.as_ref(), self.gpu.as_mut()) else {
            return false;
        };
        let Ok(session) = player.PlaybackSession() else {
            return false;
        };
        let mut resync_duration = false;
        if !self.video_duration_synced
            && let Ok(dur) = session.NaturalDuration()
            && dur.duration > 0
        {
            self.video_duration_synced = true;
            resync_duration = true;
        }
        let nw = session.NaturalVideoWidth().unwrap_or(0);
        let nh = session.NaturalVideoHeight().unwrap_or(0);
        if nw == 0 || nh == 0 {
            return resync_duration;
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
            let created =
                unsafe { gpu.d3d_device.CreateTexture2D(&desc, None, Some(&mut texture)) };
            let Some(texture) = texture.filter(|_| created.is_ok()) else {
                return resync_duration;
            };
            let Ok(dxgi_surface) = texture.cast::<IDXGISurface>() else {
                return resync_duration;
            };
            let Ok(inspectable) =
                (unsafe { CreateDirect3D11SurfaceFromDXGISurface(&dxgi_surface) })
            else {
                return resync_duration;
            };
            let Ok(d3d_surface) = inspectable.cast::<IDirect3DSurface>() else {
                return resync_duration;
            };
            if gpu.drawing_surface.resize(nw as i32, nh as i32).is_err() {
                return resync_duration;
            }
            gpu.video_size = (nw, nh);
            gpu.frame_dxgi_surface = Some(dxgi_surface);
            gpu.frame_d3d_surface = Some(d3d_surface);
            gpu._frame_texture = Some(texture);
        }
        let (Some(frame_d3d), Some(frame_dxgi)) =
            (&gpu.frame_d3d_surface, &gpu.frame_dxgi_surface)
        else {
            return resync_duration;
        };
        if player.CopyFrameToVideoSurface(frame_d3d).is_err() {
            return resync_duration;
        }
        let Ok((d2d_dc, (ox, oy))) = gpu.drawing_surface.begin_draw::<ID2D1DeviceContext>() else {
            return resync_duration;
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
        resync_duration
    }

    fn sync_current_item(
        &mut self,
        input: &StatusViewerProps,
        context: &ComponentContext<Self>,
    ) -> bool {
        let Some((_, group, active_idx, item)) =
            current_location(&input.groups, &input.sender_jid, input.item_index)
        else {
            self.stop_video();
            return false;
        };

        let ready_now = item_media_ready(item);
        let switched = self.last_status_id.as_deref() != Some(item.id.as_str());
        let became_ready = !switched && ready_now && !self.last_media_ready;
        self.last_media_ready = ready_now;
        if switched {
            self.last_status_id = Some(item.id.clone());
            self.elapsed_ms = 0.0;
            self.play_started_at = None;
            self.held = false;
            self.held_at = None;
            self.reply_text.clear();
            self.reply_focused.store(false, Ordering::Release);
            self.viewers_open = false;
            self.video_duration_synced = false;
        }

        if !item.is_viewed && self.marked_ids.insert(item.id.clone()) {
            input
                .on_mark_viewed
                .call((group.sender_jid.clone(), item.id.clone()));
        }

        if (item.media_type == "image" || item.media_type == "video")
            && item.media.as_ref().and_then(|m| m.uri.as_deref()).is_none()
            && self.requested_downloads.insert(item.id.clone())
        {
            input.on_download_media.call(item.id.clone());
        }

        if let Some(next_item) = group.items.get(active_idx + 1)
            && (next_item.media_type == "image" || next_item.media_type == "video")
            && next_item.media.as_ref().and_then(|m| m.uri.as_deref()).is_none()
            && self.requested_downloads.insert(next_item.id.clone())
        {
            input.on_download_media.call(next_item.id.clone());
        }

        let mut media_changed = switched || became_ready;
        if item.media_type == "video"
            && let Some(uri) = item.media.as_ref().and_then(|m| m.uri.as_deref())
        {
            if self.video_status_id.as_deref() != Some(item.id.as_str()) {
                media_changed = true;
                if let Some(player) = self.player.take() {
                    let _ = player.Pause();
                    let _ = player.SetIsMuted(self.muted);
                    let _ = start_source(&player, uri);
                    if self.is_effectively_paused() {
                        let _ = player.Pause();
                    }
                    self.player = Some(player);
                    self.video_status_id = Some(item.id.clone());
                    self.video_duration_synced = false;
                    if self._frame_task.is_none() {
                        self.spawn_frame_waiter(context);
                    }
                } else if let Some(compositor) = self.compositor.clone() {
                    let (w, h) = self.stage_size;
                    if w > 0.0 && h > 0.0 {
                        self.setup_player_and_gpu(&compositor, w, h, &item.id, uri, context);
                    }
                }
            }
        } else {
            self.stop_video();
        }
        media_changed
    }

    fn current_duration_ms(&self, item: &StatusItem) -> f64 {
        if item.media_type != "video" {
            return STATIC_DURATION_MS;
        }
        if let Some(player) = &self.player
            && let Ok(session) = player.PlaybackSession()
            && let Ok(dur) = session.NaturalDuration()
        {
            let ms = (dur.duration.max(0) as f64) / 10_000.0;
            if ms > 0.0 {
                return ms;
            }
        }
        item.media
            .as_ref()
            .and_then(|m| m.duration_secs)
            .filter(|&s| s > 0)
            .map(|s| f64::from(s) * 1000.0)
            .unwrap_or(FALLBACK_VIDEO_DURATION_MS)
    }
}

impl Component for StatusViewerOverlay {
    type Input = StatusViewerProps;
    type Message = StatusViewerMessage;

    fn create(input: &Self::Input, context: &ComponentContext<Self>) -> Self {
        let root_ref = ElementRef::new();
        let viewport_probe = ElementRef::new();
        let viewport_cb = context.callback(StatusViewerMessage::ViewportMetrics);
        let viewport_observation =
            viewport_probe.observe_view(move |metrics| viewport_cb.call(metrics));

        let host_ref = ElementRef::new();
        let observed = context
            .callback(|event| StatusViewerMessage::VideoHost(Arc::new(SendHostEvent(event))));
        let host_observation = host_ref.observe_composition_host(move |event| observed.call(event));

        let progress_host_ref = ElementRef::new();
        let progress_observed = context
            .callback(|event| StatusViewerMessage::ProgressHost(Arc::new(SendHostEvent(event))));
        let progress_host_observation = progress_host_ref
            .observe_composition_host(move |event| progress_observed.call(event));

        let _ = root_ref.request_focus();
        let focus_timer = Some(context.set_timeout(
            Duration::from_millis(60),
            StatusViewerMessage::FocusRoot,
        ));

        let (contact_queue, unviewed_only) = build_contact_queue(&input.groups, &input.sender_jid);
        let reply_focused = Arc::new(AtomicBool::new(false));
        let key_bridge = input.key_bridge.clone();
        key_bridge.attach(context.sender(), Arc::clone(&reply_focused));
        let mut overlay = Self {
            root_ref,
            viewport_probe,
            _viewport_observation: viewport_observation,
            host_ref,
            _host_observation: host_observation,
            progress_host_ref,
            _progress_host_observation: progress_host_observation,
            compositor: None,
            progress_gpu: None,
            progress_size: (0.0, 0.0),
            stage_size: (0.0, 0.0),
            viewport_size: (0.0, 0.0),
            gpu: None,
            player: None,
            video_token: None,
            video_status_id: None,
            video_duration_synced: false,
            alive: Arc::new(AtomicBool::new(true)),
            frame_signal: Arc::new((Mutex::new(FrameSignal::default()), Condvar::new())),
            _frame_task: None,
            _advance_timer: None,
            _focus_timer: focus_timer,
            focus_attempts: 0,
            paused: false,
            muted: false,
            held: false,
            held_at: None,
            reply_text: String::new(),
            reply_focused,
            viewers_open: false,
            elapsed_ms: 0.0,
            play_started_at: None,
            last_status_id: None,
            last_media_ready: false,
            contact_queue,
            unviewed_only,
            key_bridge,
            marked_ids: HashSet::new(),
            requested_downloads: HashSet::new(),
        };
        overlay.sync_current_item(input, context);
        overlay.sync_progress_and_timer(input, context);
        overlay
    }

    fn input_changed(&mut self, input: &Self::Input, context: &ComponentContext<Self>) {
        let prev_id = self.last_status_id.clone();
        let media_changed = self.sync_current_item(input, context);
        if self.last_status_id != prev_id || media_changed {
            self.sync_progress_and_timer(input, context);
        }
        if self.last_status_id != prev_id {
            self.focus_attempts = 0;
            let _ = self.root_ref.request_focus();
        }
    }

    fn update(&mut self, message: Self::Message, context: &ComponentContext<Self>) {
        let input = context.input();
        match message {
            StatusViewerMessage::Close => {
                if self.viewers_open {
                    self.viewers_open = false;
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                } else {
                    input.on_close.call(());
                }
            }
            StatusViewerMessage::Prev => {
                if let Some(target) = prev_target(
                    &input.groups,
                    &self.contact_queue,
                    &input.sender_jid,
                    input.item_index,
                ) {
                    input.on_navigate.call(target);
                }
            }
            StatusViewerMessage::Next => {
                if let Some(target) = next_target(
                    &input.groups,
                    &self.contact_queue,
                    self.unviewed_only,
                    &input.sender_jid,
                    input.item_index,
                ) {
                    input.on_navigate.call(target);
                } else {
                    input.on_close.call(());
                }
            }
            StatusViewerMessage::PrevContact => {
                if let Some(target) = prev_group_target(
                    &input.groups,
                    &self.contact_queue,
                    &input.sender_jid,
                    input.item_index,
                ) {
                    input.on_navigate.call(target);
                }
            }
            StatusViewerMessage::NextContact => {
                if let Some(target) = next_group_target(
                    &input.groups,
                    &self.contact_queue,
                    self.unviewed_only,
                    &input.sender_jid,
                    input.item_index,
                ) {
                    input.on_navigate.call(target);
                } else {
                    input.on_close.call(());
                }
            }
            StatusViewerMessage::TogglePause => {
                let item =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                        .map(|(_, _, _, item)| item);
                self.snapshot_elapsed(item);
                self.paused = !self.paused;
                self.sync_video_playback();
                self.sync_progress_and_timer(input, context);
                let _ = self.root_ref.request_focus();
            }
            StatusViewerMessage::ToggleMute => {
                self.muted = !self.muted;
                if let Some(player) = &self.player {
                    let _ = player.SetIsMuted(self.muted);
                }
                let _ = self.root_ref.request_focus();
            }
            StatusViewerMessage::ToggleLike => {
                if let Some((_, group, _, item)) =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                    && !group.is_from_me
                {
                    input.on_like_status.call((
                        group.sender_jid.clone(),
                        item.id.clone(),
                        !item.is_liked,
                    ));
                }
            }
            StatusViewerMessage::ToggleViewers => {
                let was_paused = self.is_effectively_paused();
                let item =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                        .map(|(_, _, _, item)| item);
                if !was_paused && !self.viewers_open {
                    self.snapshot_elapsed(item);
                }
                self.viewers_open = !self.viewers_open;
                self.sync_video_playback();
                self.sync_progress_and_timer(input, context);
            }
            StatusViewerMessage::QuickReact(emoji) => {
                if let Some((_, group, _, item)) =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                    && !group.is_from_me
                {
                    self.reply_text.clear();
                    self.reply_focused.store(false, Ordering::Release);
                    input.on_reply_status.call((
                        group.sender_jid.clone(),
                        item.id.clone(),
                        emoji.to_string(),
                    ));
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                    let _ = self.root_ref.request_focus();
                }
            }
            StatusViewerMessage::CardPress => {
                if self.viewers_open {
                    self.viewers_open = false;
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                    return;
                }
                if self.reply_focused.load(Ordering::Acquire) {
                    self.reply_focused.store(false, Ordering::Release);
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                    let _ = self.root_ref.request_focus();
                    return;
                }
                let was_paused = self.is_effectively_paused();
                let item =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                        .map(|(_, _, _, item)| item);
                if !was_paused {
                    self.snapshot_elapsed(item);
                }
                self.held = true;
                self.held_at = Some(Instant::now());
                if !was_paused {
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                }
            }
            StatusViewerMessage::CardRelease(x) => {
                if !self.held {
                    return;
                }
                self.held = false;
                let was_tap = self
                    .held_at
                    .take()
                    .is_some_and(|at| at.elapsed().as_millis() < TAP_MAX_MS);
                if was_tap {
                    let stage_w = compute_stage_width(self.viewport_size);
                    if x < stage_w / 3.0 {
                        if let Some(target) = prev_target(
                            &input.groups,
                            &self.contact_queue,
                            &input.sender_jid,
                            input.item_index,
                        ) {
                            input.on_navigate.call(target);
                        }
                    } else if let Some(target) = next_target(
                        &input.groups,
                        &self.contact_queue,
                        self.unviewed_only,
                        &input.sender_jid,
                        input.item_index,
                    ) {
                        input.on_navigate.call(target);
                    } else {
                        input.on_close.call(());
                    }
                    return;
                }
                self.sync_video_playback();
                self.sync_progress_and_timer(input, context);
            }
            StatusViewerMessage::CardCancel => {
                if !self.held {
                    return;
                }
                self.held = false;
                self.held_at = None;
                self.sync_video_playback();
                self.sync_progress_and_timer(input, context);
            }
            StatusViewerMessage::ReplyChanged(text) => {
                let was_paused = self.is_effectively_paused();
                let item =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                        .map(|(_, _, _, item)| item);
                if !was_paused && !text.is_empty() {
                    self.snapshot_elapsed(item);
                }
                self.reply_text = text;
                if self.is_effectively_paused() != was_paused {
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                }
            }
            StatusViewerMessage::ReplyGotFocus => {
                let was_paused = self.is_effectively_paused();
                let item =
                    current_location(&input.groups, &input.sender_jid, input.item_index)
                        .map(|(_, _, _, item)| item);
                if !was_paused {
                    self.snapshot_elapsed(item);
                }
                self.reply_focused.store(true, Ordering::Release);
                if !was_paused {
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                }
            }
            StatusViewerMessage::ReplyLostFocus => {
                let was_paused = self.is_effectively_paused();
                self.reply_focused.store(false, Ordering::Release);
                if self.is_effectively_paused() != was_paused {
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                }
            }
            StatusViewerMessage::ReplyEscape => {
                if self.reply_text.is_empty() {
                    input.on_close.call(());
                } else {
                    self.reply_focused.store(false, Ordering::Release);
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                    let _ = self.root_ref.request_focus();
                }
            }
            StatusViewerMessage::SendReply => {
                let text = self.reply_text.trim().to_string();
                if !text.is_empty()
                    && let Some((_, group, _, item)) =
                        current_location(&input.groups, &input.sender_jid, input.item_index)
                    && !group.is_from_me
                {
                    self.reply_text.clear();
                    self.reply_focused.store(false, Ordering::Release);
                    input.on_reply_status.call((
                        group.sender_jid.clone(),
                        item.id.clone(),
                        text,
                    ));
                    self.sync_video_playback();
                    self.sync_progress_and_timer(input, context);
                    let _ = self.root_ref.request_focus();
                }
            }
            StatusViewerMessage::AutoAdvance => {
                self._advance_timer = None;
                self.play_started_at = None;
                if self.is_effectively_paused() {
                    return;
                }
                self.elapsed_ms = 0.0;
                if let Some(target) = next_target(
                    &input.groups,
                    &self.contact_queue,
                    self.unviewed_only,
                    &input.sender_jid,
                    input.item_index,
                ) {
                    input.on_navigate.call(target);
                } else {
                    input.on_close.call(());
                }
            }
            StatusViewerMessage::FocusRoot => {
                self._focus_timer = None;
                if !self.reply_focused.load(Ordering::Acquire)
                    && !self.root_ref.request_focus()
                    && self.focus_attempts < 10
                {
                    self.focus_attempts += 1;
                    self._focus_timer = Some(context.set_timeout(
                        Duration::from_millis(60),
                        StatusViewerMessage::FocusRoot,
                    ));
                }
            }
            StatusViewerMessage::ViewportMetrics(metrics) => {
                if metrics.viewport_width > 0.0 && metrics.viewport_height > 0.0 {
                    let changed = (metrics.viewport_width - self.viewport_size.0).abs() > 1.0
                        || (metrics.viewport_height - self.viewport_size.1).abs() > 1.0;
                    if changed {
                        self.viewport_size = (metrics.viewport_width, metrics.viewport_height);
                    }
                }
            }
            StatusViewerMessage::VideoHost(event) => match &event.0 {
                CompositionHostEvent::Ready {
                    compositor,
                    width,
                    height,
                    ..
                } => {
                    self.compositor = Some(compositor.clone());
                    self.stage_size = (*width, *height);
                    if self.gpu.is_none()
                        && *width > 0.0
                        && *height > 0.0
                        && let Some((_, _, _, item)) =
                            current_location(&input.groups, &input.sender_jid, input.item_index)
                        && item.media_type == "video"
                        && let Some(uri) = item.media.as_ref().and_then(|m| m.uri.as_deref())
                    {
                        self.setup_player_and_gpu(compositor, *width, *height, &item.id, uri, context);
                        self.sync_progress_and_timer(input, context);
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
                    } else if self.gpu.is_none()
                        && *width > 0.0
                        && *height > 0.0
                        && let Some(compositor) = self.compositor.clone()
                        && let Some((_, _, _, item)) =
                            current_location(&input.groups, &input.sender_jid, input.item_index)
                        && item.media_type == "video"
                        && let Some(uri) = item.media.as_ref().and_then(|m| m.uri.as_deref())
                    {
                        self.setup_player_and_gpu(&compositor, *width, *height, &item.id, uri, context);
                        self.sync_progress_and_timer(input, context);
                    }
                }
            },
            StatusViewerMessage::ProgressHost(event) => match &event.0 {
                CompositionHostEvent::Ready {
                    compositor,
                    width,
                    height,
                    ..
                } => {
                    self.progress_size = (*width, *height);
                    if let Ok(comp) = Compositor::from_host(compositor.clone()) {
                        let root_visual = comp.create_container_visual();
                        root_visual.set_size((*width).max(1.0) as f32, PROGRESS_HEIGHT);
                        let _ = self
                            .progress_host_ref
                            .request_set_child_visual(Some(root_visual.host_visual()), |_| {});
                        self.progress_gpu = Some(ProgressBarGpu {
                            compositor: comp,
                            root_visual,
                            fills: Vec::new(),
                            segment_count: 0,
                            layout_width: 0.0,
                        });
                        let item = current_location(&input.groups, &input.sender_jid, input.item_index)
                            .map(|(_, _, _, item)| item);
                        self.snapshot_elapsed(item);
                        self.sync_progress_and_timer(input, context);
                    }
                }
                CompositionHostEvent::Metrics { width, height, .. } => {
                    let changed = (*width - self.progress_size.0).abs() > 0.5;
                    self.progress_size = (*width, *height);
                    if changed && self.progress_gpu.is_some() {
                        let item = current_location(&input.groups, &input.sender_jid, input.item_index)
                            .map(|(_, _, _, item)| item);
                        self.snapshot_elapsed(item);
                        self.sync_progress_and_timer(input, context);
                    }
                }
            },
            StatusViewerMessage::RenderFrame => {
                let resync = self.render_current_frame();
                if resync {
                    let item = current_location(&input.groups, &input.sender_jid, input.item_index)
                        .map(|(_, _, _, item)| item);
                    self.snapshot_elapsed(item);
                    self.sync_progress_and_timer(input, context);
                }
                if self.alive.load(Ordering::Acquire) && self.player.is_some() {
                    self.spawn_frame_waiter(context);
                }
            }
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let Some((_, group, _, item)) =
            current_location(&input.groups, &input.sender_jid, input.item_index)
        else {
            return Border::new()
                .background(Color::rgb(0x0C, 0x0C, 0x0C))
                .content(
                    Button::new()
                        .content("Close")
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center)
                        .on_click(context.message(StatusViewerMessage::Close)),
                )
                .into();
        };

        let is_image = item.media_type == "image";
        let is_video = item.media_type == "video";
        let media_uri = item.media.as_ref().and_then(|m| m.uri.as_deref());
        let thumb_uri = item.media.as_ref().and_then(|m| m.thumb_uri.as_deref());
        let ambient_uri = thumb_uri.or(if is_image { media_uri } else { None });

        let backdrop: View = if let Some(uri) = ambient_uri {
            Grid::new()
                .grid_row(0)
                .grid_row_span(2)
                .grid_column(0)
                .rows([GridLength::STAR])
                .columns([GridLength::STAR])
                .children((
                    Border::new()
                        .grid_row(0)
                        .grid_column(0)
                        .background(Color::rgb(0x0C, 0x0C, 0x0C)),
                    image(uri)
                        .grid_row(0)
                        .grid_column(0)
                        .stretch(Stretch::UniformToFill)
                        .opacity(0.4)
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .vertical_alignment(VerticalAlignment::Stretch),
                    Border::new()
                        .grid_row(0)
                        .grid_column(0)
                        .background(Color::argb(0x99, 0x00, 0x00, 0x00)),
                ))
                .into()
        } else {
            Grid::new()
                .grid_row(0)
                .grid_row_span(2)
                .grid_column(0)
                .rows([GridLength::STAR])
                .columns([GridLength::STAR])
                .children((
                    SystemBackdropElement::new()
                        .grid_row(0)
                        .grid_column(0)
                        .system_backdrop(SystemBackdrop::Acrylic),
                    Border::new()
                        .grid_row(0)
                        .grid_column(0)
                        .background(Color::argb(0xE6, 0x22, 0x22, 0x22)),
                ))
                .into()
        };

        let title_strip = Border::new()
            .grid_row(0)
            .grid_column(0)
            .background(Color::argb(0x32, 0x00, 0x00, 0x00));

        let viewport_probe = ScrollView::new()
            .element_ref(&self.viewport_probe)
            .grid_row(0)
            .grid_column(0)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .is_hit_test_visible(false);

        let stage_width = compute_stage_width(self.viewport_size);

        let mut card_layers: Vec<KeyedView> = vec![KeyedView::new(
            "video-host",
            Grid::new()
                .element_ref(&self.host_ref)
                .grid_row(0)
                .grid_column(0)
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .vertical_alignment(VerticalAlignment::Stretch)
                .opacity(if is_video && media_uri.is_some() {
                    1.0
                } else {
                    0.0
                })
                .is_hit_test_visible(false),
        )];
        if is_image {
            if let Some(thumb) = thumb_uri {
                card_layers.push(KeyedView::new(
                    "blur",
                    image(thumb)
                        .grid_row(0)
                        .grid_column(0)
                        .stretch(Stretch::UniformToFill)
                        .opacity(if media_uri.is_some() { 0.35 } else { 0.6 })
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .vertical_alignment(VerticalAlignment::Stretch),
                ));
            }
            if let Some(uri) = media_uri {
                card_layers.push(KeyedView::new(
                    "img",
                    image(uri)
                        .grid_row(0)
                        .grid_column(0)
                        .stretch(Stretch::Uniform)
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .vertical_alignment(VerticalAlignment::Stretch),
                ));
            } else {
                card_layers.push(KeyedView::new(
                    "loading",
                    ProgressRing::new()
                        .grid_row(0)
                        .grid_column(0)
                        .is_active(true)
                        .width(44.0)
                        .height(44.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                ));
            }
        } else if is_video {
            if media_uri.is_none() {
                if let Some(thumb) = thumb_uri {
                    card_layers.push(KeyedView::new(
                        "thumb",
                        image(thumb)
                            .grid_row(0)
                            .grid_column(0)
                            .stretch(Stretch::UniformToFill)
                            .opacity(0.6)
                            .horizontal_alignment(HorizontalAlignment::Stretch)
                            .vertical_alignment(VerticalAlignment::Stretch),
                    ));
                }
                card_layers.push(KeyedView::new(
                    "loading",
                    ProgressRing::new()
                        .grid_row(0)
                        .grid_column(0)
                        .is_active(true)
                        .width(44.0)
                        .height(44.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                ));
            }
        } else {
            let text = item.text_content.as_deref().unwrap_or("");
            card_layers.push(KeyedView::new(
                "text-bg",
                Border::new()
                    .grid_row(0)
                    .grid_column(0)
                    .background(status_bg_color(item.bg_argb))
                    .content(
                        TextBlock::new()
                            .text(text)
                            .font_size(adaptive_text_font_size(text))
                            .font_weight(FontWeight::SEMI_BOLD)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .text_wrapping(TextWrapping::Wrap)
                            .text_alignment(TextAlignment::Center)
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center)
                            .margin(Thickness::new(28.0, 96.0, 28.0, 88.0)),
                    ),
            ));
        }

        let media_surface = Border::new()
            .grid_row(0)
            .grid_column(0)
            .background(Color::rgb(0x00, 0x00, 0x00))
            .capture_pointer_on_press(true)
            .on_pointer_pressed(context.callback(|_| StatusViewerMessage::CardPress))
            .on_pointer_released(
                context.callback(|info: PointerEventInfo| StatusViewerMessage::CardRelease(info.x)),
            )
            .on_pointer_canceled(context.callback(|_| StatusViewerMessage::CardCancel))
            .on_pointer_capture_lost(context.callback(|_| StatusViewerMessage::CardCancel))
            .content(
                Grid::new()
                    .rows([GridLength::STAR])
                    .columns([GridLength::STAR])
                    .keyed_children(card_layers),
            );

        let progress_host = Grid::new()
            .element_ref(&self.progress_host_ref)
            .grid_row(0)
            .grid_column(0)
            .height(PROGRESS_HEIGHT as f64)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Center);

        let avatar = Border::new()
            .grid_row(0)
            .grid_column(0)
            .vertical_alignment(VerticalAlignment::Center)
            .content(avatar_placeholder(
                status_avatar_uri(group, input.profile_picture_url.as_deref()),
                40.0,
                20.0,
                ColorScheme::Dark,
            ));

        let time_row: View = if item.is_reshared {
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(5.0)
                .children((
                    TextBlock::new()
                        .text(format_status_time(item.timestamp))
                        .font_size(12.0)
                        .foreground(Color::argb(0xCC, 0xFF, 0xFF, 0xFF))
                        .vertical_alignment(VerticalAlignment::Center),
                    TextBlock::new()
                        .text("·")
                        .font_size(12.0)
                        .foreground(Color::argb(0xCC, 0xFF, 0xFF, 0xFF))
                        .vertical_alignment(VerticalAlignment::Center),
                    FontIcon::new()
                        .glyph("\u{E8EE}")
                        .font_size(11.0)
                        .foreground(Color::argb(0xCC, 0xFF, 0xFF, 0xFF))
                        .vertical_alignment(VerticalAlignment::Center),
                    TextBlock::new()
                        .text("Reshared")
                        .font_size(12.0)
                        .foreground(Color::argb(0xCC, 0xFF, 0xFF, 0xFF))
                        .vertical_alignment(VerticalAlignment::Center),
                ))
                .into()
        } else {
            TextBlock::new()
                .text(format_status_time(item.timestamp))
                .font_size(12.0)
                .foreground(Color::argb(0xCC, 0xFF, 0xFF, 0xFF))
                .max_lines(1)
                .into()
        };

        let header_info = StackPanel::new()
            .grid_row(0)
            .grid_column(1)
            .spacing(1.0)
            .margin(Thickness::new(10.0, 0.0, 10.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                TextBlock::new()
                    .text(status_group_title(group))
                    .font_size(14.0)
                    .font_weight(FontWeight::SEMI_BOLD)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .max_lines(1),
                time_row,
            ));

        let pause_btn = Button::new()
            .grid_row(0)
            .grid_column(2)
            .style(ButtonStyle::Subtle)
            .width(40.0)
            .height(40.0)
            .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
            .vertical_alignment(VerticalAlignment::Center)
            .content(
                FontIcon::new()
                    .glyph(if self.is_effectively_paused() {
                        "\u{E768}"
                    } else {
                        "\u{E769}"
                    })
                    .font_size(15.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
            )
            .on_click(context.message(StatusViewerMessage::TogglePause));

        let author_row: View = if is_video {
            let mute_btn = Button::new()
                .grid_row(0)
                .grid_column(3)
                .style(ButtonStyle::Subtle)
                .width(40.0)
                .height(40.0)
                .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
                .vertical_alignment(VerticalAlignment::Center)
                .content(
                    FontIcon::new()
                        .glyph(if self.muted { "\u{E74F}" } else { "\u{E767}" })
                        .font_size(15.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                )
                .on_click(context.message(StatusViewerMessage::ToggleMute));
            Grid::new()
                .grid_row(1)
                .grid_column(0)
                .margin(Thickness::new(0.0, 10.0, 0.0, 0.0))
                .rows([GridLength::Auto])
                .columns([
                    GridLength::Auto,
                    GridLength::STAR,
                    GridLength::Auto,
                    GridLength::Auto,
                ])
                .children((avatar, header_info, pause_btn, mute_btn))
                .into()
        } else {
            Grid::new()
                .grid_row(1)
                .grid_column(0)
                .margin(Thickness::new(0.0, 10.0, 0.0, 0.0))
                .rows([GridLength::Auto])
                .columns([GridLength::Auto, GridLength::STAR, GridLength::Auto])
                .children((avatar, header_info, pause_btn))
                .into()
        };

        let top_overlay = Border::new()
            .grid_row(0)
            .grid_column(0)
            .padding(Thickness::new(12.0, 12.0, 12.0, 0.0))
            .background(Color::transparent())
            .vertical_alignment(VerticalAlignment::Top)
            .content(
                Grid::new()
                    .rows([GridLength::Auto, GridLength::Auto])
                    .columns([GridLength::STAR])
                    .children((progress_host, author_row)),
            );

        let mut card_overlays = vec![
            KeyedView::new("media", media_surface),
            KeyedView::new("top", top_overlay),
        ];

        if !group.is_from_me && self.reply_focused.load(Ordering::Acquire) {
            let emoji_buttons: Vec<KeyedView> = QUICK_REACTIONS
                .iter()
                .map(|&emoji| {
                    KeyedView::new(
                        emoji,
                        Button::new()
                            .style(ButtonStyle::Subtle)
                            .padding(Thickness::new(4.0, 2.0, 4.0, 4.0))
                            .on_click(context.message(StatusViewerMessage::QuickReact(emoji)))
                            .content(TextBlock::new().text(emoji).font_size(24.0)),
                    )
                })
                .collect();
            card_overlays.push(KeyedView::new(
                "quick-emojis",
                StackPanel::new()
                    .grid_row(0)
                    .grid_column(0)
                    .spacing(8.0)
                    .margin(Thickness::new(0.0, 0.0, 0.0, 14.0))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Bottom)
                    .children((
                        TextBlock::new()
                            .text("Click to send")
                            .font_size(14.0)
                            .font_weight(FontWeight::SEMI_BOLD)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .horizontal_alignment(HorizontalAlignment::Center),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(2.0)
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .keyed_children(emoji_buttons),
                    )),
            ));
        } else if group.is_from_me && self.viewers_open {
            let header = Grid::new()
                .grid_row(0)
                .grid_column(0)
                .margin(Thickness::new(16.0, 12.0, 10.0, 8.0))
                .rows([GridLength::Auto])
                .columns([GridLength::STAR, GridLength::Auto])
                .children((
                    TextBlock::new()
                        .grid_row(0)
                        .grid_column(0)
                        .text(format!("Viewed by {}", item.view_count))
                        .font_size(15.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                        .vertical_alignment(VerticalAlignment::Center),
                    Button::new()
                        .grid_row(0)
                        .grid_column(1)
                        .style(ButtonStyle::Subtle)
                        .width(28.0)
                        .height(28.0)
                        .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
                        .on_click(context.message(StatusViewerMessage::ToggleViewers))
                        .content(
                            FontIcon::new()
                                .glyph("\u{E711}")
                                .font_size(12.0)
                                .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                        ),
                ));
            let list_body: View = if item.viewers.is_empty() {
                TextBlock::new()
                    .grid_row(1)
                    .grid_column(0)
                    .text("No views yet")
                    .font_size(13.0)
                    .foreground(Color::argb(0xAA, 0xFF, 0xFF, 0xFF))
                    .margin(Thickness::new(16.0, 4.0, 16.0, 16.0))
                    .into()
            } else {
                let rows: Vec<KeyedView> = item
                    .viewers
                    .iter()
                    .map(|viewer| {
                        let name = contact_display_title(
                            &viewer.display_name,
                            &viewer.jid,
                            viewer.saved,
                        );
                        let avatar = viewer
                            .avatar_uri
                            .as_deref()
                            .unwrap_or(crate::components::assets::default_avatar_uri());
                        KeyedView::new(
                            viewer.jid.clone(),
                            Grid::new()
                                .rows([GridLength::Auto])
                                .columns([GridLength::Auto, GridLength::STAR])
                                .column_spacing(10.0)
                                .margin(Thickness::new(16.0, 6.0, 16.0, 6.0))
                                .children((
                                    Border::new()
                                        .grid_row(0)
                                        .grid_column(0)
                                        .vertical_alignment(VerticalAlignment::Center)
                                        .content(avatar_placeholder(
                                            avatar,
                                            32.0,
                                            16.0,
                                            ColorScheme::Dark,
                                        )),
                                    TextBlock::new()
                                        .grid_row(0)
                                        .grid_column(1)
                                        .text(name)
                                        .font_size(14.0)
                                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                                        .text_trimming(TextTrimming::CharacterEllipsis)
                                        .max_lines(1)
                                        .vertical_alignment(VerticalAlignment::Center),
                                )),
                        )
                    })
                    .collect();
                ScrollViewer::new()
                    .grid_row(1)
                    .grid_column(0)
                    .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                    .content(
                        StackPanel::new()
                            .margin(Thickness::new(0.0, 0.0, 0.0, 10.0))
                            .keyed_children(rows),
                    )
                    .into()
            };
            card_overlays.push(KeyedView::new(
                "viewers-panel",
                Border::new()
                    .grid_row(0)
                    .grid_column(0)
                    .width(320.0)
                    .max_height(340.0)
                    .corner_radius(12.0)
                    .background(Color::argb(0xF0, 0x22, 0x22, 0x22))
                    .border_thickness(Thickness::new(1.0, 1.0, 1.0, 1.0))
                    .border_brush(Color::argb(0x29, 0xFF, 0xFF, 0xFF))
                    .margin(Thickness::new(0.0, 0.0, 0.0, 12.0))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Bottom)
                    .content(
                        Grid::new()
                            .rows([GridLength::Auto, GridLength::STAR])
                            .columns([GridLength::STAR])
                            .children((header, list_body)),
                    ),
            ));
        } else if (is_image || is_video)
            && let Some(caption) = item.text_content.as_deref().filter(|c| !c.is_empty())
        {
            card_overlays.push(KeyedView::new(
                "caption",
                Border::new()
                    .grid_row(0)
                    .grid_column(0)
                    .background(Color::argb(0x99, 0x00, 0x00, 0x00))
                    .padding(Thickness::new(20.0, 12.0, 20.0, 12.0))
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .vertical_alignment(VerticalAlignment::Bottom)
                    .content(
                        TextBlock::new()
                            .text(caption)
                            .font_size(15.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .text_wrapping(TextWrapping::Wrap)
                            .text_alignment(TextAlignment::Center)
                            .max_lines(6)
                            .text_trimming(TextTrimming::CharacterEllipsis),
                    ),
            ));
        }

        let stage = Border::new()
            .grid_row(0)
            .grid_column(0)
            .width(stage_width)
            .horizontal_alignment(HorizontalAlignment::Center)
            .vertical_alignment(VerticalAlignment::Stretch)
            .content(
                Grid::new()
                    .rows([GridLength::STAR])
                    .columns([GridLength::STAR])
                    .keyed_children(card_overlays),
            );

        let bottom_bar: View = if !group.is_from_me {
            let reply_box = Border::new()
                .grid_row(0)
                .grid_column(0)
                .background(Color::transparent())
                .vertical_alignment(VerticalAlignment::Center)
                .on_got_focus(context.callback(|_| StatusViewerMessage::ReplyGotFocus))
                .on_lost_focus(context.callback(|_| StatusViewerMessage::ReplyLostFocus))
                .content(
                    TextBox::new()
                        .text(&self.reply_text)
                        .placeholder_text("Type a reply\u{2026}")
                        .height(40.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .on_text_changed(context.callback(|text: std::rc::Rc<str>| {
                            StatusViewerMessage::ReplyChanged(text.to_string())
                        })),
                );

            let send_btn = Button::new()
                .grid_row(0)
                .grid_column(1)
                .style(ButtonStyle::Subtle)
                .width(40.0)
                .height(40.0)
                .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
                .vertical_alignment(VerticalAlignment::Center)
                .on_click(context.message(StatusViewerMessage::SendReply))
                .content(
                    FontIcon::new()
                        .glyph("\u{E724}")
                        .font_size(18.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
                );

            let like_glyph = if item.is_liked { "\u{EB52}" } else { "\u{EB51}" };
            let like_color = if item.is_liked {
                Color::rgb(0x25, 0xD3, 0x66)
            } else {
                Color::rgb(0xFF, 0xFF, 0xFF)
            };
            let like_btn = Button::new()
                .grid_row(0)
                .grid_column(2)
                .style(ButtonStyle::Subtle)
                .width(40.0)
                .height(40.0)
                .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
                .vertical_alignment(VerticalAlignment::Center)
                .on_click(context.message(StatusViewerMessage::ToggleLike))
                .content(
                    FontIcon::new()
                        .glyph(like_glyph)
                        .font_size(18.0)
                        .foreground(like_color),
                );

            Border::new()
                .grid_row(1)
                .grid_column(0)
                .width(stage_width)
                .margin(Thickness::new(0.0, 12.0, 0.0, 18.0))
                .horizontal_alignment(HorizontalAlignment::Center)
                .content(
                    Grid::new()
                        .rows([GridLength::Auto])
                        .columns([GridLength::STAR, GridLength::Auto, GridLength::Auto])
                        .column_spacing(10.0)
                        .children((reply_box, send_btn, like_btn)),
                )
                .into()
        } else {
            let views_text = if item.view_count == 1 {
                "1 view".to_string()
            } else {
                format!("{} views", item.view_count)
            };
            let chevron = if self.viewers_open {
                "\u{E70D}"
            } else {
                "\u{E70E}"
            };
            Border::new()
                .grid_row(1)
                .grid_column(0)
                .height(40.0)
                .min_width(96.0)
                .corner_radius(20.0)
                .background(Color::argb(0xCD, 0x00, 0x00, 0x00))
                .horizontal_alignment(HorizontalAlignment::Center)
                .margin(Thickness::new(0.0, 12.0, 0.0, 18.0))
                .content(
                    Button::new()
                        .style(ButtonStyle::Subtle)
                        .height(40.0)
                        .padding(Thickness::new(14.0, 0.0, 14.0, 0.0))
                        .on_click(context.message(StatusViewerMessage::ToggleViewers))
                        .content(
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(8.0)
                                .children((
                                    FontIcon::new()
                                        .glyph("\u{E7B3}")
                                        .font_size(15.0)
                                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                                        .vertical_alignment(VerticalAlignment::Center),
                                    TextBlock::new()
                                        .text(views_text)
                                        .font_size(14.0)
                                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                                        .vertical_alignment(VerticalAlignment::Center),
                                    FontIcon::new()
                                        .glyph(chevron)
                                        .font_size(11.0)
                                        .foreground(Color::argb(0xCC, 0xFF, 0xFF, 0xFF))
                                        .vertical_alignment(VerticalAlignment::Center),
                                )),
                        ),
                )
                .into()
        };

        let back_btn = Button::new()
            .grid_row(0)
            .grid_column(0)
            .style(ButtonStyle::Subtle)
            .width(40.0)
            .height(40.0)
            .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
            .margin(Thickness::new(20.0, 16.0, 0.0, 0.0))
            .horizontal_alignment(HorizontalAlignment::Left)
            .vertical_alignment(VerticalAlignment::Top)
            .content(
                FontIcon::new()
                    .glyph("\u{E72B}")
                    .font_size(16.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
            )
            .on_click(context.message(StatusViewerMessage::Close));

        let close_btn = Button::new()
            .grid_row(0)
            .grid_column(0)
            .style(ButtonStyle::Subtle)
            .width(40.0)
            .height(40.0)
            .padding(Thickness::new(0.0, 0.0, 0.0, 0.0))
            .margin(Thickness::new(0.0, 16.0, 20.0, 0.0))
            .horizontal_alignment(HorizontalAlignment::Right)
            .vertical_alignment(VerticalAlignment::Top)
            .content(
                FontIcon::new()
                    .glyph("\u{E711}")
                    .font_size(16.0)
                    .foreground(Color::rgb(0xFF, 0xFF, 0xFF)),
            )
            .on_click(context.message(StatusViewerMessage::Close));

        let mut body_layers = vec![
            KeyedView::new("probe", viewport_probe),
            KeyedView::new("stage", stage),
            KeyedView::new("back", back_btn),
            KeyedView::new("close", close_btn),
            KeyedView::new("bottom", bottom_bar),
        ];

        if prev_target(
            &input.groups,
            &self.contact_queue,
            &input.sender_jid,
            input.item_index,
        )
        .is_some()
        {
            body_layers.push(KeyedView::new(
                "prev",
                Border::new()
                    .grid_row(0)
                    .grid_column(0)
                    .width(48.0)
                    .height(48.0)
                    .corner_radius(24.0)
                    .background(Color::argb(0x33, 0xFF, 0xFF, 0xFF))
                    .margin(Thickness::new(48.0, 0.0, 0.0, 0.0))
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .vertical_alignment(VerticalAlignment::Center)
                    .on_pointer_pressed(context.callback(|_| StatusViewerMessage::Prev))
                    .content(
                        FontIcon::new()
                            .glyph("\u{E76B}")
                            .font_size(16.0)
                            .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center),
                    ),
            ));
        }

        body_layers.push(KeyedView::new(
            "next",
            Border::new()
                .grid_row(0)
                .grid_column(0)
                .width(48.0)
                .height(48.0)
                .corner_radius(24.0)
                .background(Color::argb(0x33, 0xFF, 0xFF, 0xFF))
                .margin(Thickness::new(0.0, 0.0, 48.0, 0.0))
                .horizontal_alignment(HorizontalAlignment::Right)
                .vertical_alignment(VerticalAlignment::Center)
                .on_pointer_pressed(context.callback(|_| StatusViewerMessage::Next))
                .content(
                    FontIcon::new()
                        .glyph("\u{E76C}")
                        .font_size(16.0)
                        .foreground(Color::rgb(0xFF, 0xFF, 0xFF))
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                ),
        ));

        let body = Grid::new()
            .grid_row(1)
            .grid_column(0)
            .rows([GridLength::STAR, GridLength::Auto])
            .columns([GridLength::STAR])
            .keyed_children(body_layers);

        let focus_sender = context.sender();
        Border::new()
            .element_ref(&self.root_ref)
            .is_tab_stop(true)
            .allow_focus_on_interaction(true)
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .vertical_alignment(VerticalAlignment::Stretch)
            .on_pointer_pressed(move |_| {
                let _ = focus_sender.send(StatusViewerMessage::FocusRoot);
            })
            .content(
                Grid::new()
                    .rows([GridLength::Pixel(TITLE_ROW_HEIGHT), GridLength::STAR])
                    .columns([GridLength::STAR])
                    .children((backdrop, title_strip, body)),
            )
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_item(id: &str, sender: &str, is_from_me: bool, is_viewed: bool) -> StatusItem {
        StatusItem {
            id: id.to_string(),
            sender_jid: sender.to_string(),
            is_from_me,
            text_content: Some(id.to_string()),
            media_type: "text".to_string(),
            bg_argb: None,
            timestamp: 1_700_000_000_000,
            push_name: sender.to_string(),
            is_viewed,
            is_liked: false,
            is_reshared: false,
            view_count: 0,
            viewers: Vec::new(),
            media: None,
        }
    }

    fn status_group(sender: &str, is_from_me: bool, viewed_flags: &[bool]) -> StatusGroup {
        let items: Vec<StatusItem> = viewed_flags
            .iter()
            .enumerate()
            .map(|(i, &viewed)| status_item(&format!("{sender}_{i}"), sender, is_from_me, viewed))
            .collect();
        let unviewed_count = items.iter().filter(|i| !i.is_viewed).count();
        StatusGroup {
            sender_jid: sender.to_string(),
            is_from_me,
            display_name: sender.to_string(),
            contact_saved: true,
            avatar_uri: None,
            latest_timestamp: 1_700_000_000_000,
            unviewed_count,
            items,
        }
    }

    #[test]
    fn unviewed_queue_advances_only_through_unviewed_contacts() {
        let initial = vec![
            status_group("me", true, &[true]),
            status_group("alice", false, &[false, false]),
            status_group("bob", false, &[false]),
            status_group("dave", false, &[true]),
        ];

        let (queue, unviewed_only) = build_contact_queue(&initial, "alice");
        assert_eq!(queue, vec!["alice".to_string(), "bob".to_string()]);
        assert!(unviewed_only);

        let after_alice_viewed = vec![
            status_group("me", true, &[true]),
            status_group("bob", false, &[false]),
            status_group("alice", false, &[true, true]),
            status_group("dave", false, &[true]),
        ];

        assert_eq!(
            next_target(&after_alice_viewed, &queue, unviewed_only, "alice", 1),
            Some(("bob".to_string(), 0))
        );
        assert_eq!(
            next_group_target(&after_alice_viewed, &queue, unviewed_only, "alice", 0),
            Some(("bob".to_string(), 0))
        );
        assert_eq!(
            prev_target(&after_alice_viewed, &queue, "bob", 0),
            Some(("alice".to_string(), 1))
        );
        assert_eq!(
            next_target(&after_alice_viewed, &queue, unviewed_only, "bob", 0),
            None
        );

        let bob_also_viewed = vec![
            status_group("me", true, &[true]),
            status_group("alice", false, &[true, true]),
            status_group("bob", false, &[true]),
            status_group("dave", false, &[true]),
        ];
        assert_eq!(
            next_target(&bob_also_viewed, &queue, unviewed_only, "alice", 1),
            None
        );
    }

    #[test]
    fn viewed_queue_excludes_unviewed_contacts_and_self() {
        let groups = vec![
            status_group("me", true, &[true]),
            status_group("alice", false, &[false]),
            status_group("dave", false, &[true]),
        ];

        let (queue, unviewed_only) = build_contact_queue(&groups, "dave");
        assert_eq!(queue, vec!["dave".to_string()]);
        assert!(!unviewed_only);
        assert_eq!(next_target(&groups, &queue, unviewed_only, "dave", 0), None);
        assert_eq!(prev_target(&groups, &queue, "dave", 0), None);
    }
}
