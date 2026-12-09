use std::num::NonZeroU32;
use std::sync::{mpsc, Arc, OnceLock};

use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseButton, Touch, TouchPhase, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::window::{Fullscreen, Window, WindowId, WindowLevel};

// ── Public types ──────────────────────────────────────────────────────────────

/// Commands sent into the event loop (from async tasks or begin_capture).
pub enum CaptureCommand {
    /// Begin a new capture session with fresh screenshot data.
    StartCapture {
        rgba: Vec<u8>,
        img_w: u32,
        img_h: u32,
        scale_factor: f64,
        desktop_x: i32,
        desktop_y: i32,
        monitor_count: usize,
        event_tx: mpsc::Sender<CaptureEvent>,
    },
    /// Display a translated result image over the selection area.
    ShowResult {
        rgba_bytes: Vec<u8>,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    },
    /// Show a spinning loader over the current selection while API call is in progress.
    ShowLoading,
    /// Stop the loader without closing the window, so a failed translation leaves
    /// the selection on screen and the user can retry instead of waiting forever.
    HideLoading,
    /// Close the current capture window.
    Close,
}

/// Events emitted from the capture window to Rust async tasks.
pub enum CaptureEvent {
    /// User finished dragging a selection.
    Selection { x: u32, y: u32, w: u32, h: u32 },
    /// User pressed ESC or the window was closed.
    Cancelled,
}

// ── Singleton event loop ───────────────────────────────────────────────────────
//
// winit on Windows only allows ONE EventLoop per process (building a second one
// panics with "RecreationAttempt"). We keep a single background thread running
// the event loop for the entire app lifetime. Individual captures are started by
// sending CaptureCommand::StartCapture through the proxy.

static CAPTURE_PROXY: OnceLock<EventLoopProxy<CaptureCommand>> = OnceLock::new();

/// Get (or lazily create) the singleton event-loop proxy.
/// The event loop lives on a dedicated background thread for the app's lifetime.
pub fn capture_proxy() -> EventLoopProxy<CaptureCommand> {
    CAPTURE_PROXY
        .get_or_init(|| {
            let (proxy_tx, proxy_rx) = mpsc::sync_channel::<EventLoopProxy<CaptureCommand>>(1);
            std::thread::Builder::new()
                .name("capture-event-loop".into())
                .spawn(move || {
                    let mut builder = EventLoop::<CaptureCommand>::with_user_event();
                    #[cfg(target_os = "windows")]
                    {
                        use winit::platform::windows::EventLoopBuilderExtWindows;
                        builder.with_any_thread(true);
                    }
                    #[cfg(target_os = "linux")]
                    {
                        // winit prefers Wayland whenever WAYLAND_DISPLAY exists.
                        // Honor an explicit X11 desktop session instead.
                        use winit::platform::x11::EventLoopBuilderExtX11;
                        if std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("x11") {
                            builder.with_x11();
                        }
                        // The capture event loop lives on its own thread, but winit
                        // requires event loops to be created on the main thread by
                        // default and panics otherwise ("Initializing the event loop
                        // outside of the main thread is a significant cross-platform
                        // compatibility hazard"). X11 is fine with the loop living
                        // elsewhere, so opt in explicitly -- mirroring the Windows
                        // branch above.
                        builder.with_any_thread(true);
                    }
                    let event_loop = builder
                        .build()
                        .expect("failed to build capture event loop");

                    let proxy = event_loop.create_proxy();
                    let _ = proxy_tx.send(proxy);

                    let mut handler = CaptureHandler::idle();
                    event_loop
                        .run_app(&mut handler)
                        .expect("capture event loop crashed");
                })
                .expect("failed to spawn capture thread");

            proxy_rx
                .recv()
                .expect("capture event loop died before sending proxy")
        })
        .clone()
}

/// Begin a new capture session.  Does not block — the window appears asynchronously.
pub fn start_capture(
    rgba: Vec<u8>,
    img_w: u32,
    img_h: u32,
    scale_factor: f64,
    desktop_x: i32,
    desktop_y: i32,
    monitor_count: usize,
    event_tx: mpsc::Sender<CaptureEvent>,
) -> Result<(), String> {
    capture_proxy()
        .send_event(CaptureCommand::StartCapture {
            rgba,
            img_w,
            img_h,
            scale_factor,
            desktop_x,
            desktop_y,
            monitor_count,
            event_tx,
        })
        .map_err(|e| format!("failed to start capture window: {e}"))
}

// ── Keyboard focus (X11) ──────────────────────────────────────────────────────

/// Give the overlay the X11 input focus so it receives key events (ESC to cancel).
///
/// On X11 an `override_redirect` window is deliberately invisible to the window
/// manager: the WM neither positions it nor assigns it the input focus. That is
/// exactly what we want for positioning (see `open_window`), but it means the
/// overlay never becomes the focus window, so `KeyboardInput` never arrives and
/// ESC silently does nothing. Windows has no such split -- its overlay is focused
/// on creation, which is why ESC works there and not here.
///
/// `set_input_focus` talks to the X server directly and therefore works on
/// unmanaged windows, which is the same call winit itself makes when it grants a
/// window fullscreen (`set_fullscreen_hint`); it just never exposes it publicly.
fn grab_keyboard_focus(window: &Window) {
    #[cfg(target_os = "linux")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use xcb::XidNew;

        let Ok(handle) = window.window_handle() else {
            tracing::warn!("[capture_window] no window handle; cannot set input focus");
            return;
        };
        let RawWindowHandle::Xlib(xlib) = handle.as_raw() else {
            // Wayland and other backends manage focus themselves; nothing to do.
            tracing::debug!("[capture_window] non-Xlib window handle; skipping input focus");
            return;
        };

        let Ok((conn, _screen)) = xcb::Connection::connect(None) else {
            tracing::warn!("[capture_window] could not open X connection for input focus");
            return;
        };

        // `send_request_checked` + `check_request` is the correct pair for void
        // requests: the server reports errors immediately instead of the request
        // failing silently. `check_request` requires the `Checked` cookie type.
        let Ok(window_id) = u32::try_from(xlib.window) else {
            tracing::warn!("[capture_window] X window id out of range; skipping input focus");
            return;
        };
        let cookie = conn.send_request_checked(&xcb::x::SetInputFocus {
            revert_to: xcb::x::InputFocus::PointerRoot,
            // `xlib.window` is a raw XID (`u64`) coming from winit; xcb wants its
            // own newtype. `XidNew::new` is the crate's sanctioned constructor
            // (`XidNew::new_unchecked` would skip validity checks we want here).
            focus: xcb::x::Window::new(window_id),
            // XCB_CURRENT_TIME == 0; the xcb crate does not re-export it.
            time: 0,
        });
        match conn.check_request(cookie) {
            Ok(()) => tracing::debug!("[capture_window] input focus set on overlay"),
            Err(err) => tracing::warn!("[capture_window] set_input_focus failed: {err}"),
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
    }
}

/// Hand keyboard focus back to the desktop after the overlay closes.
///
/// Pairs with [`grab_keyboard_focus`]. X11 does not automatically move focus away
/// from a destroyed window, so without this the key events would keep targeting a
/// dead window and the desktop would look frozen.
fn release_keyboard_focus() {
    #[cfg(target_os = "linux")]
    {
        let Ok((conn, screen)) = xcb::Connection::connect(None) else {
            tracing::warn!("[capture_window] could not open X connection to release focus");
            return;
        };
        // Focus the root window: keyboard input goes back to the desktop instead
        // of the overlay that is about to be destroyed.
        let root = conn
            .get_setup()
            .roots()
            .nth(screen as usize)
            .map(|r| r.root());
        let Some(root) = root else {
            tracing::warn!("[capture_window] no root window to hand focus back to");
            return;
        };
        let cookie = conn.send_request_checked(&xcb::x::SetInputFocus {
            revert_to: xcb::x::InputFocus::PointerRoot,
            focus: root,
            // XCB_CURRENT_TIME == 0; the xcb crate does not re-export it.
            time: 0,
        });
        if let Err(err) = conn.check_request(cookie) {
            tracing::warn!("[capture_window] releasing input focus failed: {err}");
        }
    }
}

// ── Internal handler ──────────────────────────────────────────────────────────
/// Possible states the handler can be in.
enum HandlerState {
    /// No active capture; window is closed.
    Idle,
    /// Active capture: window exists, user is selecting.
    Selecting(CaptureSession),
}

struct CaptureSession {
    img_w: u32,
    img_h: u32,
    scale_factor: f64,
    original_pixels: Vec<u32>,
    darkened_pixels: Vec<u32>,
    event_tx: mpsc::Sender<CaptureEvent>,
    window: Arc<Window>,
    surface: Surface<Arc<Window>, Arc<Window>>,
    // Drag state
    drag_start: Option<PhysicalPosition<f64>>,
    selection: Option<(u32, u32, u32, u32)>,
    is_dragging: bool,
    mouse_pos: PhysicalPosition<f64>,
    /// Primary finger currently drawing a selection. Windows touch/pen arrives as
    /// `WindowEvent::Touch` (WM_POINTER), not as synthesized mouse events.
    active_touch: Option<u64>,
    touch_start: Option<PhysicalPosition<f64>>,
    touch_moved: bool,
    // Result overlay
    result: Option<ResultOverlay>,
    // Loading animation
    loading: bool,
    loading_start: Option<std::time::Instant>,
    // Track whether the surface has been resized to the window's real physical size.
    surface_ready: bool,
    // Track whether the window has been made visible after the first successful paint.
    shown: bool,
}

struct ResultOverlay {
    pixels: Vec<u32>,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    /// Whether the translated overlay is currently shown. When false, the
    /// original (un-translated) screenshot region is shown instead, letting the
    /// user toggle between original text and translation via right-click.
    visible: bool,
}

struct CaptureHandler {
    state: HandlerState,
    /// Kept alive for the lifetime of the handler so the softbuffer Context lives.
    _ctx_storage: Option<Context<Arc<Window>>>,
}

impl CaptureHandler {
    fn idle() -> Self {
        Self {
            state: HandlerState::Idle,
            _ctx_storage: None,
        }
    }

    /// Create a new capture window for the given RGBA snapshot.
    fn open_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        rgba: Vec<u8>,
        img_w: u32,
        img_h: u32,
        scale_factor: f64,
        desktop_x: i32,
        desktop_y: i32,
        monitor_count: usize,
        event_tx: mpsc::Sender<CaptureEvent>,
    ) {
        let attrs = Window::default_attributes()
            .with_title("Capture")
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_visible(false);

        // A single borderless window over the virtual desktop keeps a drag
        // active when the pointer crosses from one monitor to another.
        //
        // X11 is sized explicitly rather than via `Fullscreen::Borderless`: the
        // window manager is free to ignore a fullscreen request made before the
        // window is mapped, and winit then never delivers the `Resized` event the
        // pre-paint below waits for, so the overlay silently never appears.
        // Positioning the window ourselves is what the multi-monitor path already
        // does and it matches the buffer we are about to upload exactly.
        let attrs = if monitor_count == 1 && !cfg!(target_os = "linux") {
            let target_monitor = event_loop.available_monitors().find(|m| {
                let pos = m.position();
                pos.x == desktop_x && pos.y == desktop_y
            });
            let fullscreen = match target_monitor {
                Some(m) => Fullscreen::Borderless(Some(m)),
                None => Fullscreen::Borderless(None),
            };
            attrs.with_fullscreen(Some(fullscreen))
        } else {
            attrs
                .with_position(PhysicalPosition::new(desktop_x, desktop_y))
                .with_inner_size(PhysicalSize::new(img_w, img_h))
        };

        // X11: the window manager must not touch this overlay at all.
        //
        // A normal managed window that asks for (0, 0) gets shifted down by the
        // panel/top bar (GNOME Shell reserves the top ~32px), so the overlay
        // started at y=32 and hung 32px off the bottom of the screen. The result
        // was that the top bar could never be selected -- and the bottom strip of
        // the desktop was captured even though it was off-screen. Windows does not
        // have this problem because its capture overlay is not subject to the same
        // tiling constraints.
        //
        // `override_redirect` tells X to bypass the WM entirely for this window,
        // and the `Notification` window type marks it as an overlay so compositors
        // neither reserve space for it nor animate it. Combined, the window lands
        // exactly on the rectangle we asked for.
        #[cfg(target_os = "linux")]
        let attrs = {
            use winit::platform::x11::{WindowAttributesExtX11, WindowType};
            attrs
                .with_override_redirect(true)
                .with_x11_window_type(vec![WindowType::Notification])
        };

        #[cfg(target_os = "macos")]
        let attrs = {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attrs.with_fullsize_content_view(true)
        };

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                tracing::error!("Failed to create capture window: {e}");
                let _ = event_tx.send(CaptureEvent::Cancelled);
                return;
            }
        };

        let ctx = Context::new(window.clone()).expect("softbuffer context");
        let surface = Surface::new(&ctx, window.clone()).expect("softbuffer surface");

        let original_pixels = rgba_to_softbuffer(&rgba);
        let darkened_pixels = darken_pixels(&original_pixels, 0.55);

        self._ctx_storage = Some(ctx);
        self.state = HandlerState::Selecting(CaptureSession {
            img_w,
            img_h,
            scale_factor,
            original_pixels,
            darkened_pixels,
            event_tx,
            window,
            surface,
            drag_start: None,
            selection: None,
            is_dragging: false,
            mouse_pos: PhysicalPosition::new(0.0, 0.0),
            active_touch: None,
            touch_start: None,
            touch_moved: false,
            result: None,
            loading: false,
            loading_start: None,
            surface_ready: false,
            shown: false,
        });

        // Pre-paint before showing the window to avoid white flash.
        // Windows does not send WM_SIZE to invisible windows, so we must resize
        // the surface ourselves using the known screenshot dimensions.
        //
        // A size mismatch here used to leave `shown` false forever: the window
        // stayed hidden and no event ever arrived to retry, so the hotkey looked
        // like it did nothing. Make the window visible regardless and let
        // `redraw_session` do the painting once the surface is ready.
        if let HandlerState::Selecting(ref mut session) = self.state {
            if let (Some(nz_w), Some(nz_h)) = (NonZeroU32::new(img_w), NonZeroU32::new(img_h)) {
                if session.surface.resize(nz_w, nz_h).is_ok() {
                    session.surface_ready = true;
                    tracing::debug!("[capture_window] pre-paint buffer, about to set_visible");
                    if let Ok(mut buffer) = session.surface.buffer_mut() {
                        if buffer.len() == (img_w * img_h) as usize {
                            buffer.copy_from_slice(&session.darkened_pixels);
                            let _ = buffer.present();
                            tracing::debug!("[capture_window] present done, now set_visible");
                        } else {
                            tracing::warn!(
                                "[capture_window] pre-paint skipped: buffer {} != {}",
                                buffer.len(),
                                (img_w * img_h) as usize
                            );
                        }
                    }
                } else {
                    tracing::warn!("[capture_window] pre-paint surface resize failed");
                }
            }
            if !session.shown {
                session.shown = true;
                session.window.set_visible(true);
                grab_keyboard_focus(&session.window);
                session.window.request_redraw();
                tracing::debug!("[capture_window] set_visible done");
            }
        }
    }

    fn close_window(&mut self) {
        // Hand the keyboard back before the overlay goes away, otherwise X keeps
        // delivering keys to a window that no longer exists and the desktop stops
        // responding until the user clicks something. `PointerRoot` lets focus
        // follow the pointer, which is the normal desktop behaviour.
        release_keyboard_focus();
        // Dropping the session closes the window (Arc<Window> refcount → 0).
        self.state = HandlerState::Idle;
        self._ctx_storage = None;
    }
}

impl ApplicationHandler<CaptureCommand> for CaptureHandler {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        let session = match &mut self.state {
            HandlerState::Selecting(s) => s,
            HandlerState::Idle => return,
        };

        match event {
            // ── Once the OS tells us the window's real physical size, mark surface ready.
            WindowEvent::Resized(size) => {
                if size.width > 0 && size.height > 0 {
                    let _ = session.surface.resize(
                        NonZeroU32::new(size.width).unwrap(),
                        NonZeroU32::new(size.height).unwrap(),
                    );
                    session.surface_ready = true;
                    session.window.request_redraw();
                }
            }

            WindowEvent::RedrawRequested => {
                redraw_session(session);
            }

            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                use winit::keyboard::{KeyCode, PhysicalKey};
                if key_event.state == ElementState::Pressed {
                    if let PhysicalKey::Code(KeyCode::Escape) = key_event.physical_key {
                        let _ = session.event_tx.send(CaptureEvent::Cancelled);
                        self.close_window();
                    }
                }
            }

            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                // WM_POINTER already became Touch; ignore the leftover mouse
                // synthesis if a finger is currently driving the selection.
                if session.active_touch.is_none() {
                    match state {
                        ElementState::Pressed => begin_drag(session, session.mouse_pos),
                        ElementState::Released => end_drag(session, session.mouse_pos),
                    }
                    session.window.request_redraw();
                }
            }

            WindowEvent::CursorMoved { position, .. } => {
                if session.active_touch.is_none() {
                    session.mouse_pos = position;
                    if session.is_dragging {
                        session.window.request_redraw();
                    }
                }
            }

            WindowEvent::Touch(touch) => {
                if handle_touch(session, touch) {
                    let _ = session.event_tx.send(CaptureEvent::Cancelled);
                    self.close_window();
                }
            }

            // Right-click: when a translation result is shown and the cursor is
            // inside the selected region, toggle between translation and original
            // text. Otherwise, right-click cancels the capture.
            //
            // Handle this on Released (not Pressed): closing the window on the
            // press would let the button-up event fall through to whatever window
            // is now underneath, triggering its native context menu. Consuming
            // both press and release here keeps the right-click fully contained.
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Right,
                ..
            } => {
                if apply_secondary_action(session, session.mouse_pos) {
                    let _ = session.event_tx.send(CaptureEvent::Cancelled);
                    self.close_window();
                }
            }

            WindowEvent::CloseRequested => {
                let _ = session.event_tx.send(CaptureEvent::Cancelled);
                self.close_window();
            }

            _ => {}
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: CaptureCommand) {
        match event {
            CaptureCommand::StartCapture {
                rgba,
                img_w,
                img_h,
                scale_factor,
                desktop_x,
                desktop_y,
                monitor_count,
                event_tx,
            } => {
                // Always close any previous window before opening a new one.
                self.close_window();
                self.open_window(event_loop, rgba, img_w, img_h, scale_factor, desktop_x, desktop_y, monitor_count, event_tx);
            }

            CaptureCommand::ShowResult {
                rgba_bytes,
                x,
                y,
                w,
                h,
            } => {
                if let HandlerState::Selecting(session) = &mut self.state {
                    let pixels = rgba_to_softbuffer(&rgba_bytes);
                    session.result = Some(ResultOverlay { pixels, x, y, w, h, visible: true });
                    session.loading = false;
                    session.window.request_redraw();
                }
            }

            CaptureCommand::ShowLoading => {
                if let HandlerState::Selecting(session) = &mut self.state {
                    session.loading = true;
                    session.loading_start = Some(std::time::Instant::now());
                    session.window.request_redraw();
                }
            }

            CaptureCommand::HideLoading => {
                if let HandlerState::Selecting(session) = &mut self.state {
                    session.loading = false;
                    session.loading_start = None;
                    session.window.request_redraw();
                }
            }

            CaptureCommand::Close => {
                if let HandlerState::Selecting(session) = &mut self.state {
                    let _ = session.event_tx.send(CaptureEvent::Cancelled);
                }
                self.close_window();
            }
        }
    }
}

// ── Per-frame rendering ───────────────────────────────────────────────────────

fn redraw_session(session: &mut CaptureSession) {
    if !session.surface_ready {
        return;
    }

    let mut buffer = match session.surface.buffer_mut() {
        Ok(b) => b,
        Err(_) => return,
    };

    let buf_len = buffer.len();
    let expected = (session.img_w * session.img_h) as usize;

    if buf_len != expected {
        buffer.fill(0);
        let _ = buffer.present();
        return;
    }

    let width = session.img_w;
    let height = session.img_h;

    // Start with darkened screenshot.
    buffer.copy_from_slice(&session.darkened_pixels);

    // If there's a result overlay, paint the translation on top — or, when the
    // user has toggled it off, show the original (un-darkened) screenshot region
    // so they can read the source text. Right-click inside the region flips this.
    // The selection border is drawn in both states so toggling never removes it.
    if let Some(ref res) = session.result {
        if res.visible {
            // res.pixels is a compact res.w×res.h image — stride equals res.w, offset (0,0).
            blit_pixels(
                &mut buffer,
                width,
                &res.pixels,
                res.w,
                0,
                0,
                res.x,
                res.y,
                res.w,
                res.h,
            );
        } else if let Some((sx, sy, sw, sh)) = session.selection {
            // Show the original screenshot for the selected region (bright, not dimmed).
            blit_pixels(
                &mut buffer,
                width,
                &session.original_pixels,
                session.img_w,
                sx,
                sy,
                sx,
                sy,
                sw,
                sh,
            );
        }
        if let Some((sx, sy, sw, sh)) = session.selection {
            draw_border(&mut buffer, width, height, sx, sy, sw, sh, 0x004A9EFF, 2);
        }
        let _ = buffer.present();
        return;
    }

    // Determine current selection rect.
    let sel = if session.is_dragging {
        session
            .drag_start
            .map(|start| normalize_rect(start, session.mouse_pos))
    } else {
        session.selection
    };

    if let Some((sx, sy, sw, sh)) = sel {
        if sw > 0 && sh > 0 {
            // original_pixels is the full img_w×img_h screenshot — stride = img_w,
            // source origin = (sx, sy) so we read the correct region.
            blit_pixels(
                &mut buffer,
                width,
                &session.original_pixels,
                session.img_w,
                sx,
                sy,
                sx,
                sy,
                sw,
                sh,
            );
            draw_border(&mut buffer, width, height, sx, sy, sw, sh, 0x004A9EFF, 2);
        }
    }

    // Loading spinner overlay.
    if session.loading {
        if let Some((sx, sy, sw, sh)) = session.selection {
            let elapsed = session
                .loading_start
                .map(|t| t.elapsed().as_secs_f32())
                .unwrap_or(0.0);
            draw_spinner(&mut buffer, width, height, sx, sy, sw, sh, elapsed);
        }
        session.window.request_redraw();
    }

    let _ = buffer.present();

    // Reveal the window only after the first successful paint — prevents the
    // white-flash that occurs when the OS shows the window before pixels are ready.
    if !session.shown {
        session.shown = true;
        session.window.set_visible(true);
    }
}

const TOUCH_TAP_SLOP: f64 = 10.0;

fn pointer_in_selection(session: &CaptureSession, pos: PhysicalPosition<f64>) -> bool {
    session
        .selection
        .map(|(sx, sy, sw, sh)| {
            pos.x >= sx as f64
                && pos.x < (sx + sw) as f64
                && pos.y >= sy as f64
                && pos.y < (sy + sh) as f64
        })
        .unwrap_or(false)
}

fn begin_drag(session: &mut CaptureSession, pos: PhysicalPosition<f64>) {
    session.mouse_pos = pos;
    session.drag_start = Some(pos);
    session.is_dragging = true;
    session.selection = None;
    session.result = None;
}

fn end_drag(session: &mut CaptureSession, pos: PhysicalPosition<f64>) {
    session.mouse_pos = pos;
    if session.is_dragging {
        if let Some(start) = session.drag_start {
            session.selection = Some(normalize_rect(start, session.mouse_pos));
        }
        session.is_dragging = false;
        session.drag_start = None;
        finish_selection(session);
    }
}

/// Toggle original/translation when the pointer is inside a result; otherwise
/// cancel. Returns `true` when the capture window should close.
fn apply_secondary_action(session: &mut CaptureSession, pos: PhysicalPosition<f64>) -> bool {
    session.mouse_pos = pos;
    if session.result.is_some() && pointer_in_selection(session, pos) {
        if let Some(res) = &mut session.result {
            res.visible = !res.visible;
        }
        session.window.request_redraw();
        false
    } else {
        true
    }
}

/// Handle a finger/pen event. Returns `true` when the capture should cancel.
fn handle_touch(session: &mut CaptureSession, touch: Touch) -> bool {
    match touch.phase {
        TouchPhase::Started => {
            if session.active_touch.is_some() {
                return apply_secondary_action(session, touch.location);
            }
            session.active_touch = Some(touch.id);
            session.touch_start = Some(touch.location);
            session.touch_moved = false;
            session.mouse_pos = touch.location;
            session.drag_start = Some(touch.location);
            session.is_dragging = true;
            if session.result.is_none() {
                session.selection = None;
            }
            session.window.request_redraw();
            false
        }
        TouchPhase::Moved => {
            if session.active_touch != Some(touch.id) {
                return false;
            }
            if let Some(start) = session.touch_start {
                if (touch.location.x - start.x).abs() > TOUCH_TAP_SLOP
                    || (touch.location.y - start.y).abs() > TOUCH_TAP_SLOP
                {
                    if !session.touch_moved && session.result.is_some() {
                        session.result = None;
                        session.selection = None;
                    }
                    session.touch_moved = true;
                }
            }
            session.mouse_pos = touch.location;
            if session.is_dragging {
                session.window.request_redraw();
            }
            false
        }
        TouchPhase::Ended | TouchPhase::Cancelled => {
            if session.active_touch != Some(touch.id) {
                return false;
            }
            session.active_touch = None;
            let moved = session.touch_moved;
            session.touch_start = None;
            session.touch_moved = false;

            if touch.phase == TouchPhase::Cancelled {
                session.is_dragging = false;
                session.drag_start = None;
                session.window.request_redraw();
                return false;
            }

            session.mouse_pos = touch.location;
            if !moved && session.result.is_some() {
                session.is_dragging = false;
                session.drag_start = None;
                return apply_secondary_action(session, touch.location);
            }

            end_drag(session, touch.location);
            session.window.request_redraw();
            false
        }
    }
}

fn finish_selection(session: &CaptureSession) {
    if let Some((x, y, w, h)) = session.selection {
        if w > 4 && h > 4 {
            let _ = session
                .event_tx
                .send(CaptureEvent::Selection { x, y, w, h });
        }
    }
}

// ── Pixel helpers ─────────────────────────────────────────────────────────────

/// Convert RGBA bytes (as returned by `screenshots` crate) to softbuffer's 0x00RRGGBB u32s.
fn rgba_to_softbuffer(rgba: &[u8]) -> Vec<u32> {
    rgba.chunks_exact(4)
        .map(|px| ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | (px[2] as u32))
        .collect()
}

fn darken_pixels(pixels: &[u32], factor: f32) -> Vec<u32> {
    pixels
        .iter()
        .map(|&p| {
            let r = (((p >> 16) & 0xFF) as f32 * factor) as u32;
            let g = (((p >> 8) & 0xFF) as f32 * factor) as u32;
            let b = ((p & 0xFF) as f32 * factor) as u32;
            (r << 16) | (g << 8) | b
        })
        .collect()
}

/// Blit a rectangular region from `src` into `dst`.
///
/// - `src_stride`: row stride of `src` in pixels (may differ from `w` when `src` is a
///   sub-region of a larger image, e.g. the full-resolution screenshot).
/// - `src_ox`, `src_oy`: pixel offset within `src` where reading starts.
fn blit_pixels(
    dst: &mut [u32],
    dst_w: u32,
    src: &[u32],
    src_stride: u32,
    src_ox: u32,
    src_oy: u32,
    dx: u32,
    dy: u32,
    w: u32,
    h: u32,
) {
    let dst_w = dst_w as usize;
    let src_stride = src_stride as usize;
    let len = w as usize;
    for row in 0..(h as usize) {
        let dst_start = (dy as usize + row) * dst_w + dx as usize;
        let src_start = (src_oy as usize + row) * src_stride + src_ox as usize;
        if dst_start + len <= dst.len() && src_start + len <= src.len() {
            dst[dst_start..dst_start + len].copy_from_slice(&src[src_start..src_start + len]);
        }
    }
}

fn draw_border(
    buf: &mut [u32],
    buf_w: u32,
    buf_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: u32,
    thickness: u32,
) {
    let bw = buf_w as usize;
    let x2 = (x + w).min(buf_w);
    let y2 = (y + h).min(buf_h);
    for t in 0..thickness {
        let top = (y + t) as usize;
        let bot = y2.saturating_sub(1).saturating_sub(t) as usize;
        for col in x..x2 {
            let c = col as usize;
            if top < buf_h as usize {
                let i = top * bw + c;
                if i < buf.len() {
                    buf[i] = color;
                }
            }
            if bot != top && bot < buf_h as usize {
                let i = bot * bw + c;
                if i < buf.len() {
                    buf[i] = color;
                }
            }
        }
        let left = (x + t) as usize;
        let right = x2.saturating_sub(1).saturating_sub(t) as usize;
        for row in y..y2 {
            let r = row as usize;
            if r < buf_h as usize {
                let li = r * bw + left;
                if li < buf.len() {
                    buf[li] = color;
                }
                if right != left {
                    let ri = r * bw + right;
                    if ri < buf.len() {
                        buf[ri] = color;
                    }
                }
            }
        }
    }
}

/// Draw a spinning arc loader centered on the selection rect.
fn draw_spinner(
    buf: &mut [u32],
    buf_w: u32,
    buf_h: u32,
    sx: u32,
    sy: u32,
    sw: u32,
    sh: u32,
    elapsed: f32,
) {
    let cx = sx as f32 + sw as f32 / 2.0;
    let cy = sy as f32 + sh as f32 / 2.0;
    let r = (sw.min(sh) as f32 * 0.15).clamp(12.0, 28.0);
    let line_w = 3u32;
    let arc_span = std::f32::consts::PI * 1.5; // 270°
    let angle_start = elapsed * std::f32::consts::TAU; // 1 rotation/sec

    let steps = ((r + line_w as f32) * std::f32::consts::TAU * 2.0) as usize + 8;
    for i in 0..steps {
        let a = angle_start + (i as f32 / steps as f32) * arc_span;
        for w in 0..line_w {
            let rr = r - line_w as f32 / 2.0 + w as f32;
            let px = (cx + rr * a.cos()).round() as i32;
            let py = (cy + rr * a.sin()).round() as i32;
            if px >= 0 && py >= 0 && px < buf_w as i32 && py < buf_h as i32 {
                let idx = py as usize * buf_w as usize + px as usize;
                if idx < buf.len() {
                    buf[idx] = 0x004A9EFF;
                }
            }
        }
    }
}

fn normalize_rect(a: PhysicalPosition<f64>, b: PhysicalPosition<f64>) -> (u32, u32, u32, u32) {
    let x1 = a.x.min(b.x).max(0.0) as u32;
    let y1 = a.y.min(b.y).max(0.0) as u32;
    let x2 = a.x.max(b.x).max(0.0) as u32;
    let y2 = a.y.max(b.y).max(0.0) as u32;
    (x1, y1, x2.saturating_sub(x1), y2.saturating_sub(y1))
}

// ── Crop / encode helpers (used by commands.rs) ───────────────────────────────

pub fn crop_rgba(rgba: &[u8], img_w: u32, x: u32, y: u32, w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in y..(y + h) {
        let start = ((row * img_w + x) * 4) as usize;
        let end = start + (w * 4) as usize;
        if end <= rgba.len() {
            out.extend_from_slice(&rgba[start..end]);
        }
    }
    out
}

pub fn encode_png(rgba: &[u8], w: u32, h: u32) -> crate::error::AppResult<Vec<u8>> {
    use image::{ImageBuffer, RgbaImage};
    let img: RgbaImage = ImageBuffer::from_raw(w, h, rgba.to_vec())
        .ok_or_else(|| crate::error::AppError::Capture("invalid RGBA dimensions for PNG".into()))?;
    let mut png_bytes: Vec<u8> = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut png_bytes),
        image::ImageFormat::Png,
    )
    .map_err(|e| crate::error::AppError::Capture(format!("PNG encode error: {e}")))?;
    Ok(png_bytes)
}