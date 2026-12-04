use std::{sync::Mutex, time::Duration};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{
    AppHandle, Emitter, EventTarget, Manager, PhysicalPosition, PhysicalSize, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, Window, WindowEvent,
};
use tokio::sync::oneshot;

use crate::{
    popup::PopupDismissGuard, providers::codex::ResetCreditSubject, service::ProviderService,
    window::MAIN_WINDOW,
};

pub(crate) const DETAIL_WINDOW: &str = "detail-popover";
const INTERACTION_EVENT: &str = "detail-popover-interaction";
const GAP: f64 = 8.0;
const MIN_WIDTH: f64 = 200.0;
const MEASURE_TIMEOUT: Duration = Duration::from_secs(4);

type Result<T = ()> = std::result::Result<T, String>;
type ShowResult = oneshot::Sender<Result>;

#[derive(Debug, Clone, Copy, Deserialize)]
struct Anchor {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum DetailKind {
    Model,
    Cycle,
    QuotaHistory,
    Reset,
}

impl DetailKind {
    fn width(self) -> f64 {
        // Match the inline card widths at the panel's 320 px viewport.
        match self {
            Self::Model => 280.0,
            Self::Cycle | Self::QuotaHistory => 304.0,
            Self::Reset => 250.0,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct DetailContent {
    kind: DetailKind,
    #[serde(flatten)]
    fields: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DetailRequest {
    id: u64,
    anchor: Anchor,
    content: DetailContent,
    appearance: Value,
    focus: bool,
    reset_credit_generation: Option<u64>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InteractionKind {
    Enter,
    Leave,
    Focus,
    Blur,
    Escape,
}

#[derive(Clone, Serialize)]
struct Interaction {
    id: u64,
    kind: &'static str,
}

impl InteractionKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Leave => "leave",
            Self::Focus => "focus",
            Self::Blur => "blur",
            Self::Escape => "escape",
        }
    }
}

#[derive(Serialize)]
struct Presentation<'a> {
    id: u64,
    content: &'a DetailContent,
    appearance: &'a Value,
    focus: bool,
}

struct ActiveDetail {
    request: DetailRequest,
    height: Option<f64>,
    frame: Option<Placement>,
    focus_pending: bool,
    first_show: Option<ShowResult>,
}

impl ActiveDetail {
    fn new(request: DetailRequest, first_show: ShowResult) -> Self {
        Self {
            focus_pending: request.focus,
            request,
            height: None,
            frame: None,
            first_show: Some(first_show),
        }
    }

    fn update(&mut self, request: DetailRequest) -> bool {
        // A confirmation already displayed in the child cannot be rebound to another observation.
        if self.request.reset_credit_generation != request.reset_credit_generation {
            return false;
        }
        self.focus_pending |= request.focus && !self.request.focus;
        self.request = request;
        true
    }

    fn measured_action(&mut self) -> (bool, bool) {
        let measured = self.height.is_some();
        (
            measured && self.first_show.is_some(),
            measured && std::mem::take(&mut self.focus_pending),
        )
    }

    fn finish(&mut self, result: Result) {
        if let Some(first_show) = self.first_show.take() {
            let _ = first_show.send(result);
        }
    }
}

#[derive(Default)]
struct DetailSession {
    // The child only receives its card, without access to the app event bus.
    content_channel: Option<Channel<InvokeResponseBody>>,
    newest_id: Option<u64>,
    active: Option<ActiveDetail>,
}

impl DetailSession {
    fn accepts_open(&self, id: u64) -> bool {
        self.newest_id.is_none_or(|newest| id > newest)
            || self
                .active
                .as_ref()
                .is_some_and(|active| active.request.id == id)
    }

    fn active_mut(&mut self, id: u64) -> Option<&mut ActiveDetail> {
        self.active
            .as_mut()
            .filter(|active| active.request.id == id)
    }

    fn close_through(&mut self, id: u64) -> Option<ActiveDetail> {
        if self.newest_id.is_some_and(|newest| id < newest) {
            return None;
        }
        self.newest_id = Some(id);
        self.active.take()
    }

    fn reset_claim_generation(
        &self,
        id: u64,
        expiry: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<u64> {
        if self.content_channel.is_none() || expiry <= now {
            return None;
        }
        let active = self.active.as_ref()?;
        let generation = active.request.reset_credit_generation?;
        let content = &active.request.content;
        (active.request.id == id
            && active.first_show.is_none()
            && matches!(content.kind, DetailKind::Reset)
            && content
                .fields
                .get("count")
                .and_then(Value::as_u64)
                .is_some_and(|count| count > 0)
            && content
                .fields
                .get("expiries")
                .and_then(Value::as_array)
                .is_some_and(|expiries| {
                    expiries.iter().any(|listed| {
                        listed
                            .as_str()
                            .and_then(|listed| DateTime::parse_from_rfc3339(listed).ok())
                            .is_some_and(|listed| listed == expiry)
                    })
                }))
        .then_some(generation)
    }
}

#[derive(Default)]
pub(crate) struct DetailPopover(Mutex<DetailSession>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

impl Rect {
    fn from_physical(position: PhysicalPosition<i32>, size: PhysicalSize<u32>) -> Self {
        Self {
            x: i64::from(position.x),
            y: i64::from(position.y),
            width: i64::from(size.width),
            height: i64::from(size.height),
        }
    }

    fn right(self) -> i64 {
        self.x + self.width
    }

    fn bottom(self) -> i64 {
        self.y + self.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    frame: Rect,
    scale: f64,
}

fn row_rect(anchor: Anchor, client: Rect, scale: f64) -> Option<Rect> {
    if anchor.width <= 0.0 || anchor.height <= 0.0 {
        return None;
    }
    let clamp_x = |x: f64| ((x * scale).round() as i64).clamp(0, client.width);
    let clamp_y = |y: f64| ((y * scale).round() as i64).clamp(0, client.height);
    let x = clamp_x(anchor.x);
    let y = clamp_y(anchor.y);
    let right = clamp_x(anchor.x + anchor.width);
    let bottom = clamp_y(anchor.y + anchor.height);
    (right > x && bottom > y).then_some(Rect {
        x: client.x + x,
        y: client.y + y,
        width: right - x,
        height: bottom - y,
    })
}

fn place(
    main: Rect,
    row: Rect,
    work: Rect,
    scale: f64,
    preferred_width: f64,
    measured_height: f64,
) -> Option<Placement> {
    if work.width <= 0 || work.height <= 0 {
        return None;
    }
    let gap = (GAP * scale).round() as i64;
    let width = (preferred_width * scale).round() as i64;
    let min_width = (MIN_WIDTH * scale).ceil() as i64;
    let right_x = (main.right() + gap).max(work.x);
    let left_end = (main.x - gap).min(work.right());
    let right_space = work.right() - right_x;
    let left_space = left_end - work.x;
    let (x, width) = if right_space >= left_space {
        (right_x, width.min(right_space))
    } else {
        let width = width.min(left_space);
        (left_end - width, width)
    };
    if width < min_width {
        return None;
    }
    let height = ((measured_height * scale).ceil() as i64).clamp(1, work.height);
    Some(Placement {
        frame: Rect {
            x,
            y: row.y.clamp(work.y, work.bottom() - height),
            width,
            height,
        },
        scale,
    })
}

fn native_placement(
    main: &WebviewWindow,
    request: &DetailRequest,
    height: f64,
) -> Result<Placement> {
    let unavailable = || "The detail popup could not be positioned next to the panel.".to_owned();
    if !main.is_visible().unwrap_or(false) || main.is_minimized().unwrap_or(false) {
        return Err(unavailable());
    }
    let client = Rect::from_physical(
        main.inner_position().map_err(|_| unavailable())?,
        main.inner_size().map_err(|_| unavailable())?,
    );
    let main_frame = Rect::from_physical(
        main.outer_position().map_err(|_| unavailable())?,
        main.outer_size().map_err(|_| unavailable())?,
    );
    let row = row_rect(
        request.anchor,
        client,
        main.scale_factor().map_err(|_| unavailable())?,
    )
    .ok_or_else(unavailable)?;
    // Win32 uses a common physical virtual-desktop coordinate space. GTK and AppKit's
    // reported physical origins instead use each window/monitor's own scale.
    #[cfg(windows)]
    let anchor_monitor = main
        .monitor_from_point(
            (row.x + row.width / 2) as f64,
            (row.y + row.height / 2) as f64,
        )
        .map_err(|_| unavailable())?;
    #[cfg(not(windows))]
    let anchor_monitor = None;
    let monitor = match anchor_monitor {
        Some(monitor) => monitor,
        None => main
            .current_monitor()
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?,
    };
    let work = monitor.work_area();
    place(
        main_frame,
        row,
        Rect::from_physical(work.position, work.size),
        monitor.scale_factor(),
        request.content.kind.width(),
        height,
    )
    .ok_or_else(unavailable)
}

fn build_window(app: &AppHandle, main: &WebviewWindow, width: f64) -> Result<WebviewWindow> {
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("GDK_BACKEND").ok().as_deref() != Some("x11")
    {
        // Wayland's xdg_toplevel protocol does not allow clients to position windows.
        return Err("Adjacent detail windows are unavailable on Wayland.".into());
    }
    let builder = WebviewWindowBuilder::new(
        app,
        DETAIL_WINDOW,
        WebviewUrl::App("index.html?detail-popover".into()),
    )
    .parent(main)
    .map_err(|error| error.to_string())?
    .title("TokenLedger OMP details")
    .inner_size(width, 1.0)
    .visible(false)
    .focused(false)
    .resizable(false)
    .maximizable(false)
    .minimizable(false)
    .decorations(false)
    .shadow(false)
    .skip_taskbar(true)
    .always_on_top(main.is_always_on_top().map_err(|error| error.to_string())?)
    .accept_first_mouse(true);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.transparent(true);
    builder.build().map_err(|error| error.to_string())
}

#[cfg(windows)]
fn apply_frame(child: &WebviewWindow, placement: Placement, show: bool) -> Result {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SWP_SHOWWINDOW,
    };

    let window = child.hwnd().map_err(|error| error.to_string())?;
    let frame = placement.frame;
    let flags =
        SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOZORDER | if show { SWP_SHOWWINDOW } else { 0 };
    // Tao's regular show activates reused windows on Windows. Set both frame and
    // visibility without activation; the first click can still activate the owner group.
    let positioned = unsafe {
        SetWindowPos(
            window.0 as _,
            std::ptr::null_mut(),
            frame.x as i32,
            frame.y as i32,
            frame.width as i32,
            frame.height as i32,
            flags,
        )
    };
    if positioned == 0 {
        Err("The detail popup could not be positioned.".into())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn apply_frame(child: &WebviewWindow, placement: Placement, show: bool) -> Result {
    let frame = placement.frame;
    let scale = placement.scale;
    child
        .set_position(tauri::LogicalPosition::new(
            frame.x as f64 / scale,
            frame.y as f64 / scale,
        ))
        .and_then(|_| {
            child.set_size(tauri::LogicalSize::new(
                frame.width as f64 / scale,
                frame.height as f64 / scale,
            ))
        })
        .map_err(|error| error.to_string())?;
    if show {
        #[cfg(target_os = "macos")]
        {
            // AppKit normally makes the window key when Tao orders it in.
            child
                .set_focusable(false)
                .map_err(|error| error.to_string())?;
            let visible = child.show();
            child
                .set_focusable(true)
                .map_err(|error| error.to_string())?;
            visible.map_err(|error| error.to_string())?;
        }
        #[cfg(not(target_os = "macos"))]
        child.show().map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(windows)]
fn hide_detail(child: &WebviewWindow) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

    // Pair with SetWindowPos: this window is never shown through Tao's visibility flag.
    if let Ok(hwnd) = child.hwnd() {
        unsafe { ShowWindow(hwnd.0 as _, SW_HIDE) };
    }
}

#[cfg(not(windows))]
fn hide_detail(child: &WebviewWindow) {
    let _ = child.hide();
}

#[cfg(windows)]
fn focus_detail(child: &WebviewWindow, _id: u64) {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

    if let Ok(hwnd) = child.hwnd() {
        if unsafe { SetForegroundWindow(hwnd.0 as _) } != 0 {
            let _ = child.as_ref().set_focus();
        }
    }
}

#[cfg(target_os = "linux")]
fn focus_detail(child: &WebviewWindow, id: u64) {
    // GTK queues mapping after show(), and Tao will not focus an unmapped window.
    let app = child.app_handle().clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let _ = on_main(&app, move |app| {
            if active_id(app) == Some(id)
                && app
                    .get_webview_window(MAIN_WINDOW)
                    .is_some_and(|main| window_has_focus(&main))
            {
                if let Some(child) = app.get_webview_window(DETAIL_WINDOW) {
                    let _ = child.set_focus();
                }
            }
            Ok(())
        })
        .await;
    });
}

#[cfg(not(any(windows, target_os = "linux")))]
fn focus_detail(child: &WebviewWindow, _id: u64) {
    let _ = child.set_focus();
}

fn emit_interaction(app: &AppHandle, id: u64, kind: &'static str) {
    let _ = app.emit_to(
        EventTarget::webview_window(MAIN_WINDOW),
        INTERACTION_EVENT,
        Interaction { id, kind },
    );
}

fn send_content(
    channel: Option<&Channel<InvokeResponseBody>>,
    presentation: Option<Presentation<'_>>,
) -> Result {
    if let Some(channel) = channel {
        let body = serde_json::to_string(&presentation).map_err(|error| error.to_string())?;
        channel
            .send(InvokeResponseBody::Json(body))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn emit_content(session: &DetailSession) -> Result {
    let presentation = session.active.as_ref().map(|active| Presentation {
        id: active.request.id,
        content: &active.request.content,
        appearance: &active.request.appearance,
        focus: active.focus_pending,
    });
    send_content(session.content_channel.as_ref(), presentation)
}

fn active_id(app: &AppHandle) -> Option<u64> {
    app.state::<DetailPopover>()
        .0
        .lock()
        .unwrap()
        .active
        .as_ref()
        .map(|active| active.request.id)
}

fn visible_id(app: &AppHandle) -> Option<u64> {
    app.state::<DetailPopover>()
        .0
        .lock()
        .unwrap()
        .active
        .as_ref()
        .filter(|active| active.first_show.is_none())
        .map(|active| active.request.id)
}

fn clear_window(app: &AppHandle) {
    if let Some(child) = app.get_webview_window(DETAIL_WINDOW) {
        hide_detail(&child);
        let state = app.state::<DetailPopover>();
        let session = state.0.lock().unwrap();
        let _ = send_content(session.content_channel.as_ref(), None);
    }
}

fn cancel_matching(app: &AppHandle, id: u64, error: Option<String>, notify: bool) {
    let state = app.state::<DetailPopover>();
    let removed = {
        let mut session = state.0.lock().unwrap();
        if session.active_mut(id).is_none() {
            return;
        }
        session.active.take()
    };
    if let Some(mut active) = removed {
        clear_window(app);
        let waiting_to_show = active.first_show.is_some();
        active.finish(error.map_or(Ok(()), Err));
        if notify && !waiting_to_show {
            emit_interaction(app, id, "closed");
        }
    }
}

fn render(app: &AppHandle, id: u64, force: bool) -> Result {
    let state = app.state::<DetailPopover>();
    let main = app
        .get_webview_window(MAIN_WINDOW)
        .ok_or("The panel is unavailable.")?;
    let child = app
        .get_webview_window(DETAIL_WINDOW)
        .ok_or("The detail window is unavailable.")?;
    let (placement, frame_changed, show, focus) = {
        let mut session = state.0.lock().unwrap();
        let Some(active) = session.active_mut(id) else {
            return Ok(());
        };
        let placement = native_placement(&main, &active.request, active.height.unwrap_or(1.0))?;
        let frame_changed = active.frame.replace(placement) != Some(placement);
        let (show, focus) = active.measured_action();
        (placement, frame_changed, show, focus)
    };
    if force || frame_changed || show {
        // A Win32 DPI change can also reapply Tao's (hidden) creation flags.
        // Reassert a measured detail's visibility on that forced correction.
        let make_visible = show || (cfg!(windows) && force && visible_id(app) == Some(id));
        apply_frame(&child, placement, make_visible)?;
    }
    if show {
        if let Some(active) = state.0.lock().unwrap().active_mut(id) {
            active.finish(Ok(()));
        }
    }
    if focus && window_has_focus(&main) {
        focus_detail(&child, id);
    }
    Ok(())
}

async fn on_main<T: Send + 'static>(
    app: &AppHandle,
    task: impl FnOnce(&AppHandle) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (send, recv) = oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = send.send(task(&handle));
    })
    .map_err(|error| error.to_string())?;
    recv.await
        .map_err(|_| "The detail window is unavailable.".to_owned())?
}

pub(crate) async fn authorize_reset_claim(
    app: &AppHandle,
    id: u64,
    expiry: DateTime<Utc>,
) -> Result<ResetCreditSubject> {
    on_main(app, move |app| {
        let subject = app
            .state::<DetailPopover>()
            .0
            .lock()
            .unwrap()
            .reset_claim_generation(id, expiry, Utc::now())
            .and_then(|generation| {
                app.state::<std::sync::Arc<ProviderService>>()
                    .codex_reset_subject(generation, expiry)
            });
        subject.ok_or_else(|| "This reset is not available in the open detail card.".into())
    })
    .await
}

fn open(app: &AppHandle, request: DetailRequest) -> Result<Option<oneshot::Receiver<Result>>> {
    let id = request.id;
    let state = app.state::<DetailPopover>();
    if !state.0.lock().unwrap().accepts_open(id) {
        return Ok(None);
    }
    let (first_show, replacing) = {
        let mut session = state.0.lock().unwrap();
        if let Some(active) = session.active_mut(id) {
            if !active.update(request) {
                return Ok(None);
            }
            (None, false)
        } else {
            let (send, recv) = oneshot::channel();
            session.newest_id = Some(id);
            let mut previous = session.active.replace(ActiveDetail::new(request, send));
            if let Some(previous) = &mut previous {
                previous.finish(Ok(()));
            }
            (Some(recv), previous.is_some())
        }
    };
    if replacing {
        clear_window(app);
    }
    let result = (|| {
        let main = app
            .get_webview_window(MAIN_WINDOW)
            .ok_or("The panel is unavailable.")?;
        match app.get_webview_window(DETAIL_WINDOW) {
            Some(child) if first_show.is_some() => {
                // The hidden reusable window may have been built in a different
                // panel mode. Never change Win32 styles while showing the card.
                let topmost = main.is_always_on_top().map_err(|error| error.to_string())?;
                if child
                    .is_always_on_top()
                    .map_err(|error| error.to_string())?
                    != topmost
                {
                    child
                        .set_always_on_top(topmost)
                        .map_err(|error| error.to_string())?;
                }
            }
            Some(_) => {}
            None => {
                let width = {
                    let session = state.0.lock().unwrap();
                    let active = session.active.as_ref().unwrap();
                    native_placement(&main, &active.request, 1.0)?;
                    active.request.content.kind.width()
                };
                build_window(app, &main, width)?;
            }
        }
        emit_content(&state.0.lock().unwrap())?;
        render(app, id, false)
    })();
    if let Err(error) = result {
        cancel_matching(app, id, Some(error.clone()), false);
        return Err(error);
    }
    Ok(first_show)
}

#[tauri::command]
pub(crate) async fn detail_open(app: AppHandle, request: DetailRequest) -> Result {
    let id = request.id;
    if let Some(mut first_show) = on_main(&app, move |app| open(app, request)).await? {
        let result = match tokio::time::timeout(MEASURE_TIMEOUT, &mut first_show).await {
            Ok(result) => result,
            Err(_) => {
                let timed_out = on_main(&app, move |app| {
                    let state = app.state::<DetailPopover>();
                    let waiting = state
                        .0
                        .lock()
                        .unwrap()
                        .active_mut(id)
                        .is_some_and(|active| active.first_show.is_some());
                    if waiting {
                        cancel_matching(app, id, None, false);
                    }
                    Ok(waiting)
                })
                .await?;
                if timed_out {
                    return Err("The detail window did not report its size.".into());
                }
                first_show.await
            }
        };
        result.map_err(|_| "The detail window closed before it was shown.".to_owned())??;
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn detail_close(app: AppHandle, id: u64) -> Result {
    on_main(&app, move |app| {
        let removed = app
            .state::<DetailPopover>()
            .0
            .lock()
            .unwrap()
            .close_through(id);
        if let Some(mut active) = removed {
            clear_window(app);
            active.finish(Ok(()));
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub(crate) async fn detail_ready(app: AppHandle, content: Channel<InvokeResponseBody>) -> Result {
    on_main(&app, move |app| {
        let state = app.state::<DetailPopover>();
        let mut session = state.0.lock().unwrap();
        session.content_channel = Some(content);
        emit_content(&session)
    })
    .await
}

#[tauri::command]
pub(crate) async fn detail_resize(app: AppHandle, id: u64, height: f64) -> Result {
    if !height.is_finite() || height <= 0.0 {
        return Err("The detail popup height must be positive.".into());
    }
    on_main(&app, move |app| {
        let state = app.state::<DetailPopover>();
        {
            let mut session = state.0.lock().unwrap();
            let Some(active) = session.active_mut(id) else {
                return Ok(());
            };
            active.height = Some(height);
        }
        if let Err(error) = render(app, id, false) {
            cancel_matching(app, id, Some(error.clone()), true);
            return Err(error);
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub(crate) async fn detail_interaction(app: AppHandle, id: u64, kind: InteractionKind) -> Result {
    on_main(&app, move |app| {
        if active_id(app) != Some(id) {
            return Ok(());
        }
        match kind {
            InteractionKind::Escape => {
                let child_focused = has_focus(app);
                let main = app.get_webview_window(MAIN_WINDOW);
                let main_focused = main.as_ref().is_some_and(window_has_focus);
                if child_focused || main_focused {
                    app.state::<PopupDismissGuard>().cancel_pending();
                }
                cancel_matching(app, id, None, false);
                if child_focused {
                    if let Some(main) = main {
                        let _ = main.set_focus();
                        let _ = main.as_ref().set_focus();
                    }
                }
                if !child_focused && !main_focused {
                    // Do not take focus back from another app if the Escape arrived late.
                    emit_interaction(app, id, "closed");
                    return Ok(());
                }
            }
            // DOM focus can change in a hidden webview. Native activation is authoritative.
            InteractionKind::Focus if !has_focus(app) => return Ok(()),
            InteractionKind::Blur if has_focus(app) => return Ok(()),
            _ => {}
        }
        emit_interaction(app, id, kind.as_str());
        Ok(())
    })
    .await
}

pub(crate) fn close_active(app: &AppHandle) {
    if let Some(id) = active_id(app) {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            if active_id(&handle) == Some(id) {
                cancel_matching(&handle, id, None, false);
                emit_interaction(&handle, id, "closed");
            }
        });
    }
}

pub(crate) fn is_active(app: &AppHandle) -> bool {
    active_id(app).is_some()
}

fn window_has_focus(window: &WebviewWindow) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        // Read user32 instead of depending on which webview delivered its focus
        // event first. Only the actual foreground HWND can suppress dismissal.
        window
            .hwnd()
            .is_ok_and(|hwnd| unsafe { std::ptr::eq(GetForegroundWindow(), hwnd.0 as _) })
    }
    #[cfg(not(windows))]
    window.is_focused().unwrap_or(false)
}

pub(crate) fn has_focus(app: &AppHandle) -> bool {
    is_active(app)
        && app
            .get_webview_window(DETAIL_WINDOW)
            .is_some_and(|child| window_has_focus(&child))
}

pub(crate) fn reposition(app: &AppHandle) {
    if let Some(id) = active_id(app) {
        if app.get_webview_window(MAIN_WINDOW).is_some_and(|main| {
            main.is_minimized().unwrap_or(false) || main.is_visible().is_ok_and(|visible| !visible)
        }) {
            close_active(app);
            return;
        }
        if let Err(error) = render(app, id, false) {
            cancel_matching(app, id, Some(error), true);
        }
    }
}

pub(crate) fn handle_window_event(window: &Window, event: &WindowEvent) {
    let app = window.app_handle();
    match event {
        WindowEvent::Focused(true) if has_focus(app) => {
            app.state::<PopupDismissGuard>().cancel_pending();
            if let Some(id) = visible_id(app) {
                emit_interaction(app, id, "focus");
            }
        }
        WindowEvent::Focused(false) if !has_focus(app) => {
            if let Some(id) = visible_id(app) {
                emit_interaction(app, id, "blur");
            }
        }
        WindowEvent::ScaleFactorChanged { .. } => {
            // Tao can apply its suggested DPI rect after delivering this event.
            // Queue the corrected physical frame after that event has unwound.
            if let Some(id) = active_id(app) {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = on_main(&app, move |app| {
                        if active_id(app) == Some(id) {
                            if let Err(error) = render(app, id, true) {
                                cancel_matching(app, id, Some(error), true);
                            }
                        }
                        Ok(())
                    })
                    .await;
                });
            }
        }
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            close_active(app);
        }
        WindowEvent::Destroyed => {
            let state = app.state::<DetailPopover>();
            let removed = {
                let mut session = state.0.lock().unwrap();
                session.content_channel = None;
                session.active.take()
            };
            if let Some(mut active) = removed {
                if active.first_show.is_some() {
                    active.finish(Err("The detail window closed before it was shown.".into()));
                } else {
                    emit_interaction(app, active.request.id, "closed");
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn can_invoke(label: &str, command: &str) -> bool {
    match command {
        "detail_open" | "detail_close" | "claim_codex_reset_credit" => label == MAIN_WINDOW,
        "detail_ready"
        | "detail_resize"
        | "detail_interaction"
        | "detail_claim_codex_reset_credit" => label == DETAIL_WINDOW,
        _ => label != DETAIL_WINDOW,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_parent_can_open_details_and_the_child_cannot_use_settings_or_quit() {
        assert!(can_invoke(MAIN_WINDOW, "detail_open"));
        assert!(!can_invoke(DETAIL_WINDOW, "detail_open"));
        assert!(!can_invoke(MAIN_WINDOW, "detail_resize"));
        assert!(can_invoke(DETAIL_WINDOW, "detail_resize"));
        assert!(can_invoke(MAIN_WINDOW, "claim_codex_reset_credit"));
        assert!(!can_invoke(DETAIL_WINDOW, "claim_codex_reset_credit"));
        assert!(!can_invoke(MAIN_WINDOW, "detail_claim_codex_reset_credit"));
        assert!(can_invoke(DETAIL_WINDOW, "detail_claim_codex_reset_credit"));
        assert!(!can_invoke(DETAIL_WINDOW, "save_app_settings"));
        assert!(!can_invoke(DETAIL_WINDOW, "quit_app"));
    }

    fn rect(x: i64, y: i64, width: i64, height: i64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn uses_the_client_scale_for_the_row_and_the_monitor_scale_for_the_card() {
        let main = rect(-1582, -12, 404, 505);
        let client = rect(-1580, -10, 400, 500);
        let anchor = Anchor {
            x: 10.0,
            y: 10.4,
            width: 200.0,
            height: 32.0,
        };
        let row = row_rect(anchor, client, 1.25).unwrap();
        let card = place(main, row, rect(-1920, -40, 1920, 1000), 1.5, 280.0, 112.2).unwrap();

        assert_eq!(card.frame, rect(-1166, 3, 420, 169));
    }

    #[test]
    fn flips_to_the_left_at_the_work_area_edge_and_clamps_above_the_taskbar() {
        let work = rect(-1920, -220, 1840, 1080);
        let main = rect(-409, 320, 320, 530);
        let row = rect(-394, 800, 290, 20);

        let card = place(main, row, work, 1.0, 304.0, 200.0).unwrap();
        assert_eq!(card.frame, rect(-721, 660, 304, 200));
    }

    #[test]
    fn uses_the_wider_side_even_when_both_fit_and_breaks_ties_to_the_right() {
        let work = rect(0, 0, 1920, 1080);
        let row = rect(0, 200, 296, 20);

        for (main_x, card_x) in [(1000, 688), (600, 928), (800, 1128)] {
            let main = rect(main_x, 180, 320, 530);
            let card = place(main, row, work, 1.0, 304.0, 200.0).unwrap();
            assert_eq!(card.frame, rect(card_x, 200, 304, 200));
        }
    }

    #[test]
    fn constrains_large_cards_without_overlapping_the_main_window() {
        let main = rect(244, 200, 320, 320);
        let row = rect(260, 306, 288, 30);
        let work = rect(40, 70, 765, 490);

        let card = place(main, row, work, 1.0, 280.0, 1200.0).unwrap();
        assert_eq!(card.frame, rect(572, 70, 233, 490));
        assert!(place(main, row, rect(40, 70, 700, 490), 1.0, 280.0, 1200.0).is_none());
    }

    #[test]
    fn an_anchor_scrolled_out_of_the_client_area_does_not_get_a_native_card() {
        let client = rect(200, 100, 400, 500);
        let visible = Anchor {
            x: 20.0,
            y: -8.0,
            width: 280.0,
            height: 32.0,
        };
        assert_eq!(
            row_rect(visible, client, 1.25),
            Some(rect(225, 100, 350, 30))
        );
        assert!(row_rect(
            Anchor {
                y: 400.0,
                ..visible
            },
            client,
            1.25,
        )
        .is_none());
    }

    fn request(id: u64, focus: bool) -> DetailRequest {
        DetailRequest {
            id,
            anchor: Anchor {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 20.0,
            },
            content: DetailContent {
                kind: DetailKind::Model,
                fields: Map::new(),
            },
            appearance: Value::Null,
            focus,
            reset_credit_generation: None,
        }
    }

    #[test]
    fn a_stale_close_or_measurement_cannot_touch_a_replacement() {
        let (show, _open) = oneshot::channel();
        let mut session = DetailSession {
            content_channel: None,
            newest_id: Some(12),
            active: Some(ActiveDetail::new(request(12, false), show)),
        };
        assert!(session.close_through(11).is_none());
        assert!(session.active_mut(11).is_none());
        assert!(session.active_mut(12).is_some());
        assert!(!session.accepts_open(11));
        assert!(session.accepts_open(12));

        assert!(session.close_through(13).is_some());
        assert!(!session.accepts_open(12));
        assert!(!session.accepts_open(13));
        assert!(session.accepts_open(14));
    }

    #[test]
    fn only_a_shown_reset_card_authorizes_its_own_unexpired_credit() {
        let now = "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let expiry = now + chrono::Duration::hours(1);
        let (show, _open) = oneshot::channel();
        let mut observed = request(12, false);
        observed.reset_credit_generation = Some(1);
        observed.content.kind = DetailKind::Reset;
        observed.content.fields = serde_json::from_value(serde_json::json!({
            "count": 2,
            "expiries": [now, expiry],
        }))
        .unwrap();
        let mut session = DetailSession {
            newest_id: Some(12),
            active: Some(ActiveDetail::new(observed, show)),
            content_channel: Some(Channel::new(|_| Ok(()))),
        };

        assert_eq!(session.reset_claim_generation(12, expiry, now), None);
        session.active_mut(12).unwrap().finish(Ok(()));
        session.active_mut(12).unwrap().request.content.kind = DetailKind::Model;
        assert_eq!(session.reset_claim_generation(12, expiry, now), None);
        session.active_mut(12).unwrap().request.content.kind = DetailKind::Reset;
        assert_eq!(session.reset_claim_generation(12, expiry, now), Some(1));
        assert_eq!(session.reset_claim_generation(11, expiry, now), None);
        assert_eq!(
            session.reset_claim_generation(12, expiry + chrono::Duration::minutes(1), now),
            None
        );
        assert_eq!(session.reset_claim_generation(12, now, now), None);
        session.active_mut(12).unwrap().request.content.fields["count"] = Value::from(0);
        assert_eq!(session.reset_claim_generation(12, expiry, now), None);
        session.active_mut(12).unwrap().request.content.fields["count"] = Value::from(2);
        let mut newer = request(12, false);
        newer.reset_credit_generation = Some(2);
        newer.content.kind = DetailKind::Reset;
        newer.content.fields = session
            .active_mut(12)
            .unwrap()
            .request
            .content
            .fields
            .clone();
        assert!(!session.active_mut(12).unwrap().update(newer));
        assert_eq!(session.reset_claim_generation(12, expiry, now), Some(1));
        let channel = session.content_channel.take();
        assert_eq!(session.reset_claim_generation(12, expiry, now), None);
        session.content_channel = channel;
        assert!(session.close_through(12).is_some());
        assert_eq!(session.reset_claim_generation(12, expiry, now), None);
    }

    #[test]
    fn focus_promotion_waits_for_measurement_and_is_not_replayed_on_update() {
        let (show, _open) = oneshot::channel();
        let mut active = ActiveDetail::new(request(1, false), show);
        assert_eq!(active.measured_action(), (false, false));
        active.update(request(1, true));
        active.update(request(1, false));
        assert_eq!(active.measured_action(), (false, false));
        active.height = Some(80.0);
        assert_eq!(active.measured_action(), (true, true));
        active.finish(Ok(()));
        active.update(request(1, false));
        assert_eq!(active.measured_action(), (false, false));

        active.update(request(1, true));
        assert_eq!(active.measured_action(), (false, true));
        active.update(request(1, true));
        assert_eq!(active.measured_action(), (false, false));

        let (show, _open) = oneshot::channel();
        let mut hovered = ActiveDetail::new(request(2, false), show);
        hovered.height = Some(80.0);
        assert_eq!(hovered.measured_action(), (true, false));
    }
}
