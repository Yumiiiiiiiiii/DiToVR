//! SteamVR Dashboard transport for the Windows OpenVR overlay session.
use super::{
    connect_if_enabled, open_overlay_session, overlay_result, OverlayError, OverlayHandle,
    OverlayTable, RgbaFrame, Session, MAX_RAW_HEIGHT, MAX_RAW_WIDTH,
};
use std::{
    cell::{Cell, RefCell},
    ffi::c_char,
    ffi::CStr,
    mem::size_of,
    rc::Rc,
};

const INPUT_MOUSE: i32 = 1;
const SEND_DISCRETE_SCROLL: i32 = 64;
const MOUSE_MOVE: u32 = 300;
const MOUSE_DOWN: u32 = 301;
const MOUSE_UP: u32 = 302;
const FOCUS_LEAVE: u32 = 304;
const SCROLL_DISCRETE: u32 = 305;
const SCROLL_SMOOTH: u32 = 309;
const MAX_POLLED_EVENTS: usize = 64;
// Valve's sample uses 1.5 m and Advanced Settings uses 2.5 m. At 1280:800,
// 2.0 m wide yields a 1.25 m panel: a middle ground for Dashboard readability.
const DASHBOARD_WIDTH_METERS: f32 = 2.0;
const DASHBOARD_KEY: &CStr = c"ditovr.desktop.dashboard";
#[cfg(test)]
const DASHBOARD_CURSOR_KEY: &str = "ditovr.desktop.dashboard.cursor";
const DASHBOARD_CURSOR_KEY_CSTR: &CStr = c"ditovr.desktop.dashboard.cursor";
pub const DASHBOARD_CURSOR_DOT_PX: f32 = 8.0;
const DASHBOARD_CURSOR_SORT_ORDER: u32 = 1;
const DASHBOARD_CURSOR_HOTSPOT: [f32; 2] = [0.5, 0.5];

/// Physical width in meters for the beam pointer dot (8 px equivalent on the 2.0 m panel).
pub fn dashboard_cursor_width_meters(panel_width_px: u32) -> f32 {
    if panel_width_px == 0 {
        return 0.0;
    }
    DASHBOARD_WIDTH_METERS * DASHBOARD_CURSOR_DOT_PX / panel_width_px as f32
}

/// Convert top-left Dashboard UI pixel coordinates to OpenVR overlay mouse coordinates
/// (`SetOverlayMouseScale` space: bottom-left origin, Y pointing upward).
pub fn dashboard_pixel_to_overlay_mouse(
    position: [f32; 2],
    width: u32,
    height: u32,
) -> Option<[f32; 2]> {
    if width == 0 || height == 0 || !position.into_iter().all(f32::is_finite) {
        return None;
    }
    let w = width as f32;
    let h = height as f32;
    let x = position[0].clamp(0.0, w);
    let y = (h - position[1]).clamp(0.0, h);
    Some([x, y])
}

/// Convert top-left Dashboard UI pixel coordinates to center-origin panel meter coordinates
/// (2.0 m wide x 1.25 m tall at 1280x800, +X right, +Y up).
pub fn dashboard_pixel_to_panel_meters(
    position: [f32; 2],
    width: u32,
    height: u32,
) -> Option<[f32; 2]> {
    if width == 0 || height == 0 || !position.into_iter().all(f32::is_finite) {
        return None;
    }
    let w = width as f32;
    let h = height as f32;
    let panel_width_m = DASHBOARD_WIDTH_METERS;
    let panel_height_m = DASHBOARD_WIDTH_METERS * (h / w);
    let x = position[0].clamp(0.0, w);
    let y = position[1].clamp(0.0, h);
    let meter_x = (x / w - 0.5) * panel_width_m;
    let meter_y = (0.5 - y / h) * panel_height_m;
    Some([meter_x, meter_y])
}

pub(super) type CreateDashboard =
    unsafe extern "system" fn(*const c_char, *const c_char, *mut u64, *mut u64) -> i32;
pub(super) type PollOverlayEvent = unsafe extern "system" fn(u64, *mut RawOverlayEvent, u32) -> u8;

#[repr(C)]
#[derive(Clone, Copy)]
struct Mouse {
    x: f32,
    y: f32,
    button: u32,
    cursor: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Scroll {
    x: f32,
    y: f32,
    _unused: u32,
    _viewport_scale: f32,
    cursor: u32,
}

#[repr(C)]
union EventData {
    // VREvent_ProgressUpdate_t sets the Windows union size and alignment.
    _storage: [u64; 6],
    mouse: Mouse,
    scroll: Scroll,
}

#[repr(C)]
pub(super) struct RawOverlayEvent {
    pub(super) kind: u32,
    device: u32,
    age_seconds: f32,
    data: EventData,
}

/// Pointer positions are in overlay pixels from the upper-left corner.
/// Button values are OpenVR mouse button masks (left = 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DashboardEvent {
    Move {
        position: [f32; 2],
        cursor: u32,
    },
    Down {
        position: [f32; 2],
        button: u32,
        cursor: u32,
    },
    Up {
        position: [f32; 2],
        button: u32,
        cursor: u32,
    },
    Scroll {
        delta: [f32; 2],
        cursor: u32,
    },
    FocusLost,
    Shown,
    Hidden,
    Activated,
    Deactivated,
}

impl RawOverlayEvent {
    fn event(&self, height: f32) -> Option<DashboardEvent> {
        match self.kind {
            MOUSE_MOVE | MOUSE_DOWN | MOUSE_UP => {
                // SAFETY: these event types carry VREvent_Mouse_t and every field accepts all bits.
                let Mouse {
                    x,
                    y,
                    button,
                    cursor,
                } = unsafe { self.data.mouse };
                let position = [x, height - y];
                if !position.into_iter().all(f32::is_finite) {
                    return None;
                }
                Some(match self.kind {
                    MOUSE_MOVE => DashboardEvent::Move { position, cursor },
                    MOUSE_DOWN => DashboardEvent::Down {
                        position,
                        button,
                        cursor,
                    },
                    _ => DashboardEvent::Up {
                        position,
                        button,
                        cursor,
                    },
                })
            }
            SCROLL_DISCRETE | SCROLL_SMOOTH => {
                // SAFETY: both scroll types carry VREvent_Scroll_t, with no invalid bit patterns.
                let Scroll { x, y, cursor, .. } = unsafe { self.data.scroll };
                let delta = [x, y];
                delta
                    .into_iter()
                    .all(f32::is_finite)
                    .then_some(DashboardEvent::Scroll { delta, cursor })
            }
            FOCUS_LEAVE => Some(DashboardEvent::FocusLost),
            500 => Some(DashboardEvent::Shown),
            501 => Some(DashboardEvent::Hidden),
            502 => Some(DashboardEvent::Activated),
            503 => Some(DashboardEvent::Deactivated),
            _ => None,
        }
    }
}

struct DashboardCursor {
    overlay: OverlayHandle,
    visible: Cell<bool>,
    last_mouse_position: Cell<Option<[f32; 2]>>,
    updates: Cell<u64>,
}

impl DashboardCursor {
    fn table_supports_cursor(table: &OverlayTable) -> bool {
        table.create.is_some()
            && table.raw.is_some()
            && table.set_sort_order.is_some()
            && table.set_transform_cursor.is_some()
            && table.set_cursor.is_some()
            && table.set_cursor_position_override.is_some()
            && table.clear_cursor_position_override.is_some()
            && table.show.is_some()
            && table.hide.is_some()
    }

    fn create(
        table: OverlayTable,
        panel: &OverlayHandle,
        panel_width: u32,
    ) -> Result<Option<Self>, OverlayError> {
        if !Self::table_supports_cursor(&table) {
            return Ok(None);
        }
        // Uses IVROverlay_028's SetOverlayTransformCursor + SetOverlayCursor +
        // SetOverlayCursorPositionOverride so the cursor texture is uploaded once and
        // pointer moves never call SetOverlayRaw.
        let overlay = match OverlayHandle::create_with_key(
            table,
            DASHBOARD_CURSOR_KEY_CSTR,
            c"DiToVR Cursor",
        ) {
            Ok(overlay) => overlay,
            Err(error) => {
                eprintln!(
                    "Dashboard cursor overlay creation failed; continuing without cursor: {error}"
                );
                return Ok(None);
            }
        };
        let dot = super::super::overlay_render::render_dashboard_cursor_dot();
        let setup = (|| -> Result<(), OverlayError> {
            overlay.upload_rgba(dot.width(), dot.height(), dot.pixels())?;
            overlay.set_width(dashboard_cursor_width_meters(panel_width))?;
            overlay.set_sort_order(DASHBOARD_CURSOR_SORT_ORDER)?;
            overlay.set_transform_cursor(DASHBOARD_CURSOR_HOTSPOT)?;
            overlay.set_visible(false)?;
            panel.set_cursor(overlay.handle)?;
            Ok(())
        })();
        if let Err(error) = setup {
            eprintln!("Dashboard cursor overlay setup failed; continuing without cursor: {error}");
            return Ok(None);
        }
        Ok(Some(Self {
            overlay,
            visible: Cell::new(false),
            last_mouse_position: Cell::new(None),
            updates: Cell::new(0),
        }))
    }
}

struct DashboardHandles {
    // Field order guarantees cursor is destroyed before thumbnail and panel after Drop unbinds it.
    cursor: Option<DashboardCursor>,
    thumbnail: OverlayHandle,
    panel: OverlayHandle,
    poll: PollOverlayEvent,
    active: unsafe extern "system" fn(u64) -> u8,
    width: u32,
    height: u32,
    shared_texture_changed: Cell<bool>,
}

impl Drop for DashboardHandles {
    fn drop(&mut self) {
        if let Some(cursor) = &self.cursor {
            if cursor.visible.get() || cursor.last_mouse_position.get().is_some() {
                let _ = self.panel.clear_cursor_position_override();
            }
            let _ = self.panel.set_cursor(0);
        }
    }
}

impl DashboardHandles {
    fn create(table: OverlayTable, width: u32, height: u32) -> Result<Self, OverlayError> {
        if !(1..=MAX_RAW_WIDTH).contains(&width) || !(1..=MAX_RAW_HEIGHT).contains(&height) {
            return Err(OverlayError::InvalidInput(
                "Dashboard dimensions are out of range",
            ));
        }
        // SteamVR keeps a closed app's Dashboard overlay tile alive so users can relaunch it,
        // and duplicate DiToVR instances are already prevented by the single-instance mutex.
        // Probe with FindOverlay for informational logging only and call CreateDashboardOverlay
        // directly so restarts recreate the settings page with a new handle. Real errors from
        // CreateDashboardOverlay (such as KeyInUse) still propagate to the 10-second retry loop.
        OverlayHandle::log_existing_key(&table, DASHBOARD_KEY);
        let create = table
            .create_dashboard
            .ok_or(OverlayError::MissingFunction("CreateDashboardOverlay"))?;
        let destroy = table
            .destroy
            .ok_or(OverlayError::MissingFunction("DestroyOverlay"))?;
        let poll = table
            .poll_event
            .ok_or(OverlayError::MissingFunction("PollNextOverlayEvent"))?;
        let active = table
            .is_active_dashboard
            .ok_or(OverlayError::MissingFunction("IsActiveDashboardOverlay"))?;
        let set_method = table
            .set_input_method
            .ok_or(OverlayError::MissingFunction("SetOverlayInputMethod"))?;
        let set_scale = table
            .set_mouse_scale
            .ok_or(OverlayError::MissingFunction("SetOverlayMouseScale"))?;
        let set_flag = table
            .set_flag
            .ok_or(OverlayError::MissingFunction("SetOverlayFlag"))?;
        let mut panel = 0;
        let mut thumbnail = 0;
        // SAFETY: both names are NUL-terminated and the handle outputs are writable.
        let started = super::super::overlay_trace::start();
        let code = unsafe {
            create(
                DASHBOARD_KEY.as_ptr(),
                c"DiToVR".as_ptr(),
                &mut panel,
                &mut thumbnail,
            )
        };
        super::super::overlay_trace::log(|| {
            format!(
                "CreateDashboardOverlay result={code} elapsed_us={}",
                super::super::overlay_trace::elapsed(started)
            )
        });
        overlay_result("CreateDashboardOverlay", code)?;
        let own = |handle| {
            (handle != 0).then(|| OverlayHandle {
                handle,
                table,
                destroy,
            })
        };
        let panel_owner = own(panel);
        let thumbnail_owner = (thumbnail != panel).then(|| own(thumbnail)).flatten();
        let (Some(panel_owner), Some(thumbnail_owner)) = (panel_owner, thumbnail_owner) else {
            return Err(OverlayError::InvalidHandle);
        };
        let mut handles = Self {
            cursor: None,
            thumbnail: thumbnail_owner,
            panel: panel_owner,
            poll,
            active,
            width,
            height,
            shared_texture_changed: Cell::new(false),
        };
        handles.panel.set_width(DASHBOARD_WIDTH_METERS)?;
        let scale = [width as f32, height as f32];
        // SAFETY: the newly created panel and its session are live. Scale has HmdVector2_t layout.
        unsafe {
            overlay_result("SetOverlayInputMethod", set_method(panel, INPUT_MOUSE))?;
            overlay_result("SetOverlayMouseScale", set_scale(panel, &scale))?;
            overlay_result(
                "SetOverlayFlag",
                set_flag(panel, SEND_DISCRETE_SCROLL, true),
            )?;
        }
        handles.cursor = DashboardCursor::create(table, &handles.panel, width)?;
        Ok(handles)
    }

    fn poll_events(&self, mut on_event: impl FnMut(DashboardEvent)) {
        let trace = super::super::overlay_trace::enabled();
        let mut counts = [0usize; 10];
        let mut other = std::collections::BTreeMap::<u32, usize>::new();
        for _ in 0..MAX_POLLED_EVENTS {
            let mut raw = RawOverlayEvent {
                kind: 0,
                device: 0,
                age_seconds: 0.0,
                data: EventData { _storage: [0; 6] },
            };
            // SAFETY: the panel is live and raw is writable with the Windows VREvent_t layout.
            if unsafe {
                (self.poll)(
                    self.panel.handle,
                    &mut raw,
                    size_of::<RawOverlayEvent>() as u32,
                )
            } == 0
            {
                break;
            }
            let event = raw.event(self.height as f32);
            if raw.kind == 513 {
                self.shared_texture_changed.set(true);
            }
            if trace {
                let index = match event {
                    Some(DashboardEvent::Move { .. }) => 0,
                    Some(DashboardEvent::Down { .. }) => 1,
                    Some(DashboardEvent::Up { .. }) => 2,
                    Some(DashboardEvent::Scroll { .. }) => 3,
                    Some(DashboardEvent::FocusLost) => 4,
                    Some(DashboardEvent::Shown) => 5,
                    Some(DashboardEvent::Hidden) => 6,
                    Some(DashboardEvent::Activated) => 7,
                    Some(DashboardEvent::Deactivated) => 8,
                    None => {
                        *other.entry(raw.kind).or_default() += 1;
                        9
                    }
                };
                counts[index] += 1;
            }
            if let Some(event) = event {
                on_event(event);
            }
        }
        if trace {
            super::super::overlay_trace::log(|| {
                format!("dashboard poll total={} move={} down={} up={} scroll={} focus_lost={} shown={} hidden={} activated={} deactivated={} other={} other_kinds={other:?}", counts.iter().sum::<usize>(), counts[0], counts[1], counts[2], counts[3], counts[4], counts[5], counts[6], counts[7], counts[8], counts[9])
            });
        }
    }

    fn set_cursor_position(&self, position: [f32; 2]) -> Result<(), OverlayError> {
        let mouse_pos = dashboard_pixel_to_overlay_mouse(position, self.width, self.height).ok_or(
            OverlayError::InvalidInput("Dashboard cursor position must be finite"),
        )?;
        let meters = dashboard_pixel_to_panel_meters(position, self.width, self.height)
            .unwrap_or([0.0, 0.0]);
        let Some(cursor) = &self.cursor else {
            return Ok(());
        };
        if cursor.visible.get() && cursor.last_mouse_position.get() == Some(mouse_pos) {
            return Ok(());
        }
        let started = super::super::overlay_trace::start();
        let result = (|| -> Result<(), OverlayError> {
            self.panel.set_cursor_position_override(mouse_pos)?;
            if !cursor.visible.get() {
                cursor.overlay.set_visible(true)?;
                cursor.visible.set(true);
            }
            cursor.last_mouse_position.set(Some(mouse_pos));
            Ok(())
        })();
        let count = if result.is_ok() {
            let next = cursor.updates.get() + 1;
            cursor.updates.set(next);
            next
        } else {
            cursor.updates.get()
        };
        super::super::overlay_trace::log(|| {
            format!(
                "dashboard cursor_update count={count} px=[{:.1},{:.1}] mouse=[{:.1},{:.1}] meters=[{:.4},{:.4}] raw_uploads=0 texture_uploads=0 result={result:?} elapsed_us={}",
                position[0],
                position[1],
                mouse_pos[0],
                mouse_pos[1],
                meters[0],
                meters[1],
                super::super::overlay_trace::elapsed(started)
            )
        });
        result
    }

    fn hide_cursor(&self) -> Result<(), OverlayError> {
        let Some(cursor) = &self.cursor else {
            return Ok(());
        };
        if !cursor.visible.get() && cursor.last_mouse_position.get().is_none() {
            return Ok(());
        }
        let started = super::super::overlay_trace::start();
        let clear_res = self.panel.clear_cursor_position_override();
        let hide_res = cursor.overlay.set_visible(false);
        cursor.visible.set(false);
        cursor.last_mouse_position.set(None);
        let result = clear_res.and(hide_res);
        super::super::overlay_trace::log(|| {
            format!(
                "dashboard cursor_hide count={} raw_uploads=0 texture_uploads=0 result={result:?} elapsed_us={}",
                cursor.updates.get(),
                super::super::overlay_trace::elapsed(started)
            )
        });
        result
    }
}

/// Dashboard handles stay on the OpenVR worker and are destroyed before its session.
///
/// When created from [`super::OpenVrOverlay::create_dashboard`], this handle shares the
/// same `Rc<Session>` and must be dropped alongside the notification overlay on `VREvent_Quit`
/// so `VR_ShutdownInternal` is not delayed.
pub struct OpenVrDashboard {
    gpu: RefCell<Option<super::d3d11_overlay::DashboardGpu>>,
    handles: DashboardHandles,
    _session: Rc<Session>,
}

fn gpu_or_raw<T>(
    gpu: &mut Option<T>,
    upload_gpu: impl FnOnce(&mut T) -> Result<(&'static str, u64), String>,
    upload_raw: impl FnOnce() -> Result<(), OverlayError>,
) -> Result<Option<(&'static str, u64)>, OverlayError> {
    if let Some(transfer) = gpu.as_mut() {
        match upload_gpu(transfer) {
            Ok(result) => return Ok(Some(result)),
            Err(error) => {
                eprintln!("Dashboard D3D11 transfer failed; falling back to raw: {error}");
                *gpu = None;
            }
        }
    }
    upload_raw()?;
    Ok(None)
}

impl OpenVrDashboard {
    /// Connect when no OpenVR overlay session is already owned by this worker.
    /// Diagnostic mode, preview mode, and unavailable SteamVR return None.
    pub fn connect(
        debug: bool,
        ui_preview: bool,
        width: u32,
        height: u32,
    ) -> Result<Option<Self>, OverlayError> {
        connect_if_enabled(debug, ui_preview, || {
            open_overlay_session()?
                .map(|(session, table)| Self::create(session, table, width, height))
                .transpose()
        })
    }

    pub(super) fn create(
        session: Rc<Session>,
        table: OverlayTable,
        width: u32,
        height: u32,
    ) -> Result<Self, OverlayError> {
        let handles = DashboardHandles::create(table, width, height)?;
        let gpu = if cfg!(test) {
            None
        } else {
            match super::d3d11_overlay::DashboardGpu::new(
                &session,
                table,
                handles.panel.handle,
                width,
                height,
            ) {
                Ok(gpu) => Some(gpu),
                Err(error) => {
                    eprintln!("Dashboard D3D11 unavailable; using raw: {error}");
                    None
                }
            }
        };
        Ok(Self {
            gpu: RefCell::new(gpu),
            handles,
            _session: session,
        })
    }

    pub fn is_active(&self) -> bool {
        // SAFETY: the panel and its session are live.
        (unsafe { (self.handles.active)(self.handles.panel.handle) }) != 0
    }

    /// Process up to 64 queued events per call so polling cannot monopolize the worker.
    pub fn poll_events(&self, on_event: impl FnMut(DashboardEvent)) {
        self.handles.poll_events(on_event);
        let changed = self.handles.shared_texture_changed.replace(false);
        if let Some(gpu) = self.gpu.borrow_mut().as_mut() {
            gpu.after_poll(changed);
        }
    }

    pub fn upload_panel(&self, frame: &RgbaFrame) -> Result<(), OverlayError> {
        let started = super::super::overlay_trace::start();
        if (frame.width(), frame.height()) != (self.handles.width, self.handles.height) {
            let result = Err(OverlayError::InvalidInput(
                "Dashboard frame must match its mouse scale",
            ));
            super::super::overlay_trace::log(|| {
                format!(
                    "upload_panel {}x{} result={result:?} elapsed_us={}",
                    frame.width(),
                    frame.height(),
                    super::super::overlay_trace::elapsed(started)
                )
            });
            return result;
        }
        let mut gpu = self.gpu.borrow_mut();
        let result = gpu_or_raw(
            &mut gpu,
            |transfer| transfer.upload(frame, frame.damage()),
            || {
                self.handles
                    .panel
                    .upload_rgba(frame.width(), frame.height(), frame.pixels())
            },
        );
        super::super::overlay_trace::log(|| match &result {
            Ok(Some((mode, bytes))) => format!(
                "upload_panel mode={mode} rects={:?} bytes={bytes} elapsed_us={}",
                frame.damage(),
                super::super::overlay_trace::elapsed(started)
            ),
            _ => format!(
                "upload_panel mode=raw {}x{} result={result:?} elapsed_us={}",
                frame.width(),
                frame.height(),
                super::super::overlay_trace::elapsed(started)
            ),
        });
        result.map(|_| ())
    }

    pub fn upload_thumbnail(&self, frame: &RgbaFrame) -> Result<(), OverlayError> {
        let started = super::super::overlay_trace::start();
        let result =
            self.handles
                .thumbnail
                .upload_rgba(frame.width(), frame.height(), frame.pixels());
        super::super::overlay_trace::log(|| {
            format!(
                "upload_thumbnail {}x{} result={result:?} elapsed_us={}",
                frame.width(),
                frame.height(),
                super::super::overlay_trace::elapsed(started)
            )
        });
        result
    }

    /// Update the Dashboard beam pointer dot position without uploading any texture.
    pub fn set_cursor_position(&self, position: [f32; 2]) -> Result<(), OverlayError> {
        self.handles.set_cursor_position(position)
    }

    /// Hide the Dashboard beam pointer dot (on FocusLost or Dashboard hidden/inactive).
    pub fn hide_cursor(&self) -> Result<(), OverlayError> {
        self.handles.hide_cursor()
    }
}

/// Input event source implemented by `OpenVrDashboard` and test fakes.
pub trait DashboardEventSource {
    fn poll_dashboard_events(&mut self, on_event: impl FnMut(DashboardEvent));
}

impl DashboardEventSource for OpenVrDashboard {
    fn poll_dashboard_events(&mut self, on_event: impl FnMut(DashboardEvent)) {
        self.poll_events(on_event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        collections::VecDeque,
        ffi::{c_void, CStr},
        mem::offset_of,
    };

    #[test]
    fn gpu_failure_releases_gpu_before_raw_and_does_not_retry_gpu() {
        struct FakeGpu(Rc<RefCell<Vec<&'static str>>>);
        impl Drop for FakeGpu {
            fn drop(&mut self) {
                self.0.borrow_mut().push("drop_gpu");
            }
        }
        let calls = Rc::new(RefCell::new(Vec::new()));
        let mut gpu = Some(FakeGpu(calls.clone()));
        assert_eq!(
            gpu_or_raw(
                &mut gpu,
                |_| {
                    calls.borrow_mut().push("gpu");
                    Err("failed".into())
                },
                || {
                    calls.borrow_mut().push("raw");
                    Ok(())
                }
            ),
            Ok(None)
        );
        assert!(gpu.is_none());
        assert_eq!(*calls.borrow(), ["gpu", "drop_gpu", "raw"]);
        calls.borrow_mut().clear();
        assert_eq!(
            gpu_or_raw(
                &mut gpu,
                |_| panic!("disabled GPU must not be retried"),
                || {
                    calls.borrow_mut().push("raw");
                    Ok(())
                }
            ),
            Ok(None)
        );
        assert_eq!(*calls.borrow(), ["raw"]);
    }

    #[derive(Debug, PartialEq)]
    enum Call {
        Find(String),
        Create(String, String),
        CreateOverlay(String, String),
        Width(u64, f32),
        SortOrder(u64, u32),
        TransformCursor(u64, [f32; 2]),
        Show(u64),
        Hide(u64),
        Method(u64, i32),
        Scale(u64, [f32; 2]),
        Flag(u64, i32, bool),
        SetCursor(u64, u64),
        SetCursorPos(u64, [f32; 2]),
        ClearCursorPos(u64),
        Raw(u64, u32, u32, u32),
        Poll(u64, u32),
        Destroy(u64),
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<Call>,
        events: VecDeque<RawOverlayEvent>,
        create_error: i32,
        create_overlay_error: i32,
        scale_error: i32,
        find_result: Option<i32>,
        find_handle: u64,
    }

    thread_local! {
        static FAKE: RefCell<Fake> = RefCell::new(Fake::default());
    }

    unsafe extern "system" fn create(
        key: *const c_char,
        name: *const c_char,
        panel: *mut u64,
        thumbnail: *mut u64,
    ) -> i32 {
        let error = FAKE.with_borrow(|fake| fake.create_error);
        // SAFETY: the adapter supplies valid C strings and writable handle outputs.
        unsafe {
            record(Call::Create(
                CStr::from_ptr(key).to_string_lossy().into_owned(),
                CStr::from_ptr(name).to_string_lossy().into_owned(),
            ));
            if error == 0 {
                *panel = 12;
                *thumbnail = 13;
            }
        }
        error
    }

    unsafe extern "system" fn find(key: *const c_char, out: *mut u64) -> i32 {
        // SAFETY: the adapter passes a NUL-terminated key and writable output handle.
        record(Call::Find(
            unsafe { CStr::from_ptr(key) }
                .to_string_lossy()
                .into_owned(),
        ));
        let (code, handle) =
            FAKE.with_borrow(|fake| (fake.find_result.unwrap_or(10), fake.find_handle));
        if code == 0 {
            unsafe { *out = handle };
        }
        code
    }

    unsafe extern "system" fn width(handle: u64, value: f32) -> i32 {
        record(Call::Width(handle, value));
        0
    }

    unsafe extern "system" fn destroy(handle: u64) -> i32 {
        record(Call::Destroy(handle));
        0
    }

    unsafe extern "system" fn method(handle: u64, method: i32) -> i32 {
        record(Call::Method(handle, method));
        0
    }

    unsafe extern "system" fn scale(handle: u64, scale: *const [f32; 2]) -> i32 {
        // SAFETY: the adapter supplies a pointer to two floats.
        record(Call::Scale(handle, unsafe { *scale }));
        FAKE.with_borrow(|fake| fake.scale_error)
    }

    unsafe extern "system" fn flag(handle: u64, flag: i32, enabled: bool) -> i32 {
        record(Call::Flag(handle, flag, enabled));
        0
    }

    unsafe extern "system" fn active(handle: u64) -> u8 {
        u8::from(handle == 12)
    }

    unsafe extern "system" fn poll(handle: u64, event: *mut RawOverlayEvent, size: u32) -> u8 {
        record(Call::Poll(handle, size));
        if let Some(next) = FAKE.with_borrow_mut(|fake| fake.events.pop_front()) {
            // SAFETY: the adapter supplies a writable RawOverlayEvent.
            unsafe { event.write(next) };
            return 2;
        }
        0
    }

    fn record(call: Call) {
        FAKE.with_borrow_mut(|fake| fake.calls.push(call));
    }

    unsafe extern "system" fn create_overlay(
        key: *const c_char,
        name: *const c_char,
        out: *mut u64,
    ) -> i32 {
        let error = FAKE.with_borrow(|fake| fake.create_overlay_error);
        // SAFETY: the adapter supplies valid C strings and a writable handle output.
        unsafe {
            record(Call::CreateOverlay(
                CStr::from_ptr(key).to_string_lossy().into_owned(),
                CStr::from_ptr(name).to_string_lossy().into_owned(),
            ));
            if error == 0 {
                *out = 14;
            }
        }
        error
    }

    unsafe extern "system" fn sort_order(handle: u64, value: u32) -> i32 {
        record(Call::SortOrder(handle, value));
        0
    }

    unsafe extern "system" fn transform_cursor(handle: u64, hotspot: *const [f32; 2]) -> i32 {
        // SAFETY: the adapter passes a valid pointer to [f32; 2].
        record(Call::TransformCursor(handle, unsafe { *hotspot }));
        0
    }

    unsafe extern "system" fn show(handle: u64) -> i32 {
        record(Call::Show(handle));
        0
    }

    unsafe extern "system" fn hide(handle: u64) -> i32 {
        record(Call::Hide(handle));
        0
    }

    unsafe extern "system" fn set_cursor(panel: u64, cursor: u64) -> i32 {
        record(Call::SetCursor(panel, cursor));
        0
    }

    unsafe extern "system" fn set_cursor_pos(panel: u64, pos: *const [f32; 2]) -> i32 {
        // SAFETY: the adapter passes a valid pointer to [f32; 2].
        record(Call::SetCursorPos(panel, unsafe { *pos }));
        0
    }

    unsafe extern "system" fn clear_cursor_pos(panel: u64) -> i32 {
        record(Call::ClearCursorPos(panel));
        0
    }

    unsafe extern "system" fn raw(
        handle: u64,
        _pixels: *mut c_void,
        w: u32,
        h: u32,
        bpp: u32,
    ) -> i32 {
        record(Call::Raw(handle, w, h, bpp));
        0
    }

    fn table() -> OverlayTable {
        FAKE.with_borrow_mut(|fake| *fake = Fake::default());
        OverlayTable {
            find: Some(find),
            width: Some(width),
            create_dashboard: Some(create),
            destroy: Some(destroy),
            set_input_method: Some(method),
            set_mouse_scale: Some(scale),
            set_flag: Some(flag),
            is_active_dashboard: Some(active),
            poll_event: Some(poll),
            ..OverlayTable::default()
        }
    }

    fn table_with_cursor() -> OverlayTable {
        OverlayTable {
            create: Some(create_overlay),
            set_sort_order: Some(sort_order),
            set_transform_cursor: Some(transform_cursor),
            show: Some(show),
            hide: Some(hide),
            set_cursor: Some(set_cursor),
            set_cursor_position_override: Some(set_cursor_pos),
            clear_cursor_position_override: Some(clear_cursor_pos),
            raw: Some(raw),
            ..table()
        }
    }

    fn event(kind: u32, data: EventData) -> RawOverlayEvent {
        RawOverlayEvent {
            kind,
            device: 0,
            age_seconds: 0.0,
            data,
        }
    }

    #[test]
    fn windows_event_matches_openvr_layout() {
        assert_eq!(size_of::<Mouse>(), 16);
        assert_eq!(size_of::<Scroll>(), 20);
        assert_eq!(offset_of!(RawOverlayEvent, data), 16);
        assert_eq!(size_of::<RawOverlayEvent>(), 64);
    }

    #[test]
    fn visibility_event_numbers_follow_valve_header() {
        for (number, expected) in [
            (500, DashboardEvent::Shown),
            (501, DashboardEvent::Hidden),
            (502, DashboardEvent::Activated),
            (503, DashboardEvent::Deactivated),
        ] {
            assert_eq!(
                event(number, EventData { _storage: [0; 6] }).event(800.0),
                Some(expected)
            );
        }
    }

    #[test]
    fn existing_dashboard_key_still_recreates_without_destroying_old_handle() {
        // FindOverlay returning 0 (leftover Dashboard overlay from a previous DiToVR process)
        // must NOT block CreateDashboardOverlay or destroy the old handle (999).
        let table = table();
        FAKE.with_borrow_mut(|fake| {
            fake.find_result = Some(0);
            fake.find_handle = 999;
        });
        let handles = DashboardHandles::create(table, 1280, 800).unwrap();
        FAKE.with_borrow(|fake| {
            assert_eq!(
                fake.calls,
                [
                    Call::Find("ditovr.desktop.dashboard".into()),
                    Call::Create("ditovr.desktop.dashboard".into(), "DiToVR".into()),
                    Call::Width(12, 2.0),
                    Call::Method(12, 1),
                    Call::Scale(12, [1280.0, 800.0]),
                    Call::Flag(12, 64, true),
                ]
            );
        });
        drop(handles);
        FAKE.with_borrow(|fake| {
            assert_eq!(fake.calls[6..], [Call::Destroy(13), Call::Destroy(12)]);
        });

        // FindOverlay returning an error (42) or being absent still proceeds to CreateDashboardOverlay.
        FAKE.with_borrow_mut(|fake| {
            fake.calls.clear();
            fake.find_result = Some(42);
        });
        let handles = DashboardHandles::create(table, 1280, 800).unwrap();
        drop(handles);
        FAKE.with_borrow(|fake| {
            assert_eq!(fake.calls[0], Call::Find("ditovr.desktop.dashboard".into()));
            assert_eq!(
                fake.calls[1],
                Call::Create("ditovr.desktop.dashboard".into(), "DiToVR".into())
            );
            assert_eq!(fake.calls[6..], [Call::Destroy(13), Call::Destroy(12)]);
        });

        FAKE.with_borrow_mut(|fake| fake.calls.clear());
        let no_find = OverlayTable {
            find: None,
            ..table
        };
        let handles = DashboardHandles::create(no_find, 1280, 800).unwrap();
        drop(handles);
        FAKE.with_borrow(|fake| {
            assert_eq!(
                fake.calls[0],
                Call::Create("ditovr.desktop.dashboard".into(), "DiToVR".into())
            );
            assert_eq!(fake.calls[5..], [Call::Destroy(13), Call::Destroy(12)]);
        });

        // Actual CreateDashboardOverlay error (e.g. KeyInUse = 17) is still returned for the 10s retry loop.
        FAKE.with_borrow_mut(|fake| {
            fake.calls.clear();
            fake.find_result = Some(0);
            fake.create_error = 17;
        });
        assert_eq!(
            DashboardHandles::create(table, 1280, 800).err(),
            Some(OverlayError::Call("CreateDashboardOverlay", 17))
        );
        FAKE.with_borrow(|fake| {
            assert_eq!(
                fake.calls,
                [
                    Call::Find("ditovr.desktop.dashboard".into()),
                    Call::Create("ditovr.desktop.dashboard".into(), "DiToVR".into()),
                ]
            );
        });
    }

    #[test]
    fn dashboard_creates_mouse_panel_and_polls_input_without_a_dll() {
        let handles = DashboardHandles::create(table(), 1280, 800).unwrap();
        FAKE.with_borrow_mut(|fake| {
            fake.events.extend([300, 301, 302].map(|kind| {
                event(
                    kind,
                    EventData {
                        mouse: Mouse {
                            x: 40.0,
                            y: 700.0,
                            button: 1,
                            cursor: 2,
                        },
                    },
                )
            }));
            fake.events.extend([305, 309].map(|kind| {
                event(
                    kind,
                    EventData {
                        scroll: Scroll {
                            x: 0.0,
                            y: -1.0,
                            _unused: 0,
                            _viewport_scale: 1.0,
                            cursor: 2,
                        },
                    },
                )
            }));
            fake.events
                .push_back(event(304, EventData { _storage: [0; 6] }));
            fake.events
                .push_back(event(999, EventData { _storage: [0; 6] }));
            fake.events.push_back(event(
                300,
                EventData {
                    mouse: Mouse {
                        x: f32::NAN,
                        y: 0.0,
                        button: 0,
                        cursor: 2,
                    },
                },
            ));
        });
        let mut events = Vec::new();
        handles.poll_events(|event| events.push(event));
        let position = [40.0, 100.0];
        let scroll = DashboardEvent::Scroll {
            delta: [0.0, -1.0],
            cursor: 2,
        };
        assert_eq!(
            events,
            [
                DashboardEvent::Move {
                    position,
                    cursor: 2
                },
                DashboardEvent::Down {
                    position,
                    button: 1,
                    cursor: 2
                },
                DashboardEvent::Up {
                    position,
                    button: 1,
                    cursor: 2
                },
                scroll,
                scroll,
                DashboardEvent::FocusLost,
            ]
        );
        drop(handles);
        FAKE.with_borrow(|fake| {
            assert_eq!(
                fake.calls[..6],
                [
                    Call::Find("ditovr.desktop.dashboard".into()),
                    Call::Create("ditovr.desktop.dashboard".into(), "DiToVR".into()),
                    Call::Width(12, 2.0),
                    Call::Method(12, 1),
                    Call::Scale(12, [1280.0, 800.0]),
                    Call::Flag(12, 64, true),
                ]
            );
            assert_eq!(
                fake.calls[6..15],
                std::array::from_fn::<_, 9, _>(|_| Call::Poll(12, 64))
            );
            assert_eq!(fake.calls[15..], [Call::Destroy(13), Call::Destroy(12)]);
        });
    }

    #[test]
    fn failed_input_configuration_releases_both_handles() {
        let table = table();
        FAKE.with_borrow_mut(|fake| fake.scale_error = 10);
        assert!(matches!(
            DashboardHandles::create(table, 1280, 800),
            Err(OverlayError::Call("SetOverlayMouseScale", 10))
        ));
        FAKE.with_borrow(|fake| {
            assert_eq!(fake.calls[5..], [Call::Destroy(13), Call::Destroy(12)])
        });
    }

    #[test]
    fn missing_dll_disables_dashboard_and_preview_skips_connection() {
        let missing =
            super::super::with_overlay_dll::<()>(Ok(None), |_| panic!("unexpected DLL load"));
        assert_eq!(missing, Ok(None));
        assert!(OpenVrDashboard::connect(true, false, 1280, 800)
            .unwrap()
            .is_none());
        assert!(OpenVrDashboard::connect(false, true, 1280, 800)
            .unwrap()
            .is_none());
    }

    #[test]
    fn polled_dashboard_events_drive_settings_page_without_a_dll() {
        use crate::config::Config;
        use crate::vr::settings_page::{
            apply_dashboard_event, DashboardInput, HitPart, HitRect, HitRegion, SettingId,
            SettingsCommand, SettingsPage, SettingsPatch,
        };

        let handles = DashboardHandles::create(table(), 1280, 800).unwrap();
        FAKE.with_borrow_mut(|fake| {
            fake.events.extend([301, 302].map(|kind| {
                event(
                    kind,
                    EventData {
                        mouse: Mouse {
                            x: 120.0,
                            y: 680.0,
                            button: 1,
                            cursor: 0,
                        },
                    },
                )
            }));
            fake.events.push_back(event(
                305,
                EventData {
                    scroll: Scroll {
                        x: 0.0,
                        y: -1.0,
                        _unused: 0,
                        _viewport_scale: 1.0,
                        cursor: 0,
                    },
                },
            ));
        });
        let regions = [HitRegion {
            item: SettingId::OverlayX,
            part: HitPart::Increment,
            rect: HitRect {
                x: 100.0,
                y: 100.0,
                width: 80.0,
                height: 64.0,
            },
        }];
        let mut input = DashboardInput::default();
        let mut page = SettingsPage::from_config(&Config::default());
        let mut commands = Vec::new();
        handles.poll_events(|ev| {
            let outcome = apply_dashboard_event(&input, &page, &regions, ev);
            input = outcome.input;
            page = outcome.page;
            if let Some(command) = outcome.command {
                commands.push(command);
            }
        });
        assert_eq!(page.values.overlay_x, 0.05);
        assert_eq!(page.focused(), SettingId::OverlayY);
        assert_eq!(
            commands,
            vec![SettingsCommand::SaveSettings(SettingsPatch {
                overlay_x: Some(0.05),
                ..SettingsPatch::default()
            })]
        );
    }

    #[test]
    fn cursor_coordinate_conversions_and_dot_width_match_panel_geometry() {
        assert!((dashboard_cursor_width_meters(1280) - (2.0 * 8.0 / 1280.0)).abs() < 1e-6);
        assert_eq!(dashboard_cursor_width_meters(0), 0.0);

        // Top-left UI pixel (0, 0) -> OpenVR mouse (0, 800), panel meters (-1.0, +0.625).
        assert_eq!(
            dashboard_pixel_to_overlay_mouse([0.0, 0.0], 1280, 800),
            Some([0.0, 800.0])
        );
        assert_eq!(
            dashboard_pixel_to_panel_meters([0.0, 0.0], 1280, 800),
            Some([-1.0, 0.625])
        );

        // Center UI pixel (640, 400) -> OpenVR mouse (640, 400), panel meters (0.0, 0.0).
        assert_eq!(
            dashboard_pixel_to_overlay_mouse([640.0, 400.0], 1280, 800),
            Some([640.0, 400.0])
        );
        assert_eq!(
            dashboard_pixel_to_panel_meters([640.0, 400.0], 1280, 800),
            Some([0.0, 0.0])
        );

        // Bottom-right UI pixel (1280, 800) -> OpenVR mouse (1280, 0), panel meters (+1.0, -0.625).
        assert_eq!(
            dashboard_pixel_to_overlay_mouse([1280.0, 800.0], 1280, 800),
            Some([1280.0, 0.0])
        );
        assert_eq!(
            dashboard_pixel_to_panel_meters([1280.0, 800.0], 1280, 800),
            Some([1.0, -0.625])
        );

        // Out-of-bounds values clamp cleanly; NaN/Inf and zero dimensions return None.
        assert_eq!(
            dashboard_pixel_to_overlay_mouse([-20.0, 950.0], 1280, 800),
            Some([0.0, 0.0])
        );
        assert_eq!(
            dashboard_pixel_to_panel_meters([2000.0, -10.0], 1280, 800),
            Some([1.0, 0.625])
        );
        assert_eq!(
            dashboard_pixel_to_overlay_mouse([f32::NAN, 100.0], 1280, 800),
            None
        );
        assert_eq!(
            dashboard_pixel_to_panel_meters([100.0, f32::INFINITY], 1280, 800),
            None
        );
        assert_eq!(dashboard_pixel_to_overlay_mouse([10.0, 10.0], 0, 800), None);
    }

    #[test]
    fn cursor_uploads_once_moves_without_raw_uploads_hides_and_recreates() {
        let table = table_with_cursor();
        // Even if FindOverlay sees a leftover key (rc=0), creation must NOT be blocked.
        FAKE.with_borrow_mut(|fake| {
            fake.find_result = Some(0);
            fake.find_handle = 777;
        });
        let handles = DashboardHandles::create(table, 1280, 800).unwrap();

        FAKE.with_borrow(|fake| {
            assert_eq!(
                fake.calls,
                [
                    Call::Find("ditovr.desktop.dashboard".into()),
                    Call::Create("ditovr.desktop.dashboard".into(), "DiToVR".into()),
                    Call::Width(12, 2.0),
                    Call::Method(12, 1),
                    Call::Scale(12, [1280.0, 800.0]),
                    Call::Flag(12, 64, true),
                    Call::Find(DASHBOARD_CURSOR_KEY.into()),
                    Call::CreateOverlay(DASHBOARD_CURSOR_KEY.into(), "DiToVR Cursor".into()),
                    Call::Raw(14, 32, 32, 4),
                    Call::Width(14, 0.0125),
                    Call::SortOrder(14, 1),
                    Call::TransformCursor(14, [0.5, 0.5]),
                    Call::Hide(14),
                    Call::SetCursor(12, 14),
                ]
            );
        });

        // 50 cursor Move updates must trigger ZERO SetOverlayRaw calls and only 1 ShowOverlay.
        FAKE.with_borrow_mut(|fake| fake.calls.clear());
        for i in 0..50 {
            let x = 100.0 + i as f32 * 10.0;
            let y = 200.0 + i as f32 * 4.0;
            handles.set_cursor_position([x, y]).unwrap();
        }
        // Repeated identical position is a no-op.
        handles.set_cursor_position([590.0, 396.0]).unwrap();
        FAKE.with_borrow(|fake| {
            let raw_calls = fake
                .calls
                .iter()
                .filter(|c| matches!(c, Call::Raw(..)))
                .count();
            let pos_calls = fake
                .calls
                .iter()
                .filter(|c| matches!(c, Call::SetCursorPos(12, _)))
                .count();
            let show_calls = fake
                .calls
                .iter()
                .filter(|c| matches!(c, Call::Show(14)))
                .count();
            assert_eq!(raw_calls, 0);
            assert_eq!(pos_calls, 50);
            assert_eq!(show_calls, 1);
            // First move [100, 200] -> OpenVR mouse [100, 600].
            assert_eq!(fake.calls[0], Call::SetCursorPos(12, [100.0, 600.0]));
            assert_eq!(fake.calls[1], Call::Show(14));
        });

        // Hiding clears override and hides cursor once; repeated hide is a no-op.
        FAKE.with_borrow_mut(|fake| fake.calls.clear());
        handles.hide_cursor().unwrap();
        handles.hide_cursor().unwrap();
        FAKE.with_borrow(|fake| {
            assert_eq!(fake.calls, [Call::ClearCursorPos(12), Call::Hide(14)]);
        });

        // Re-showing then dropping unbinds cursor and destroys cursor before thumbnail & panel.
        FAKE.with_borrow_mut(|fake| fake.calls.clear());
        handles.set_cursor_position([640.0, 400.0]).unwrap();
        FAKE.with_borrow_mut(|fake| fake.calls.clear());
        drop(handles);
        FAKE.with_borrow(|fake| {
            assert_eq!(
                fake.calls,
                [
                    Call::ClearCursorPos(12),
                    Call::SetCursor(12, 0),
                    Call::Destroy(14),
                    Call::Destroy(13),
                    Call::Destroy(12),
                ]
            );
        });

        // Recreation after destroy succeeds cleanly (e.g. SteamVR restart/recovery).
        let recreated = DashboardHandles::create(table, 1280, 800).unwrap();
        recreated.set_cursor_position([320.0, 160.0]).unwrap();
        drop(recreated);

        // A stale cursor key must not destroy the dashboard panel or thumbnail.
        FAKE.with_borrow_mut(|fake| {
            fake.calls.clear();
            fake.create_overlay_error = 17;
        });
        let dashboard = DashboardHandles::create(table, 1280, 800).unwrap();
        assert!(dashboard.cursor.is_none());
        FAKE.with_borrow(|fake| {
            assert!(!fake
                .calls
                .iter()
                .any(|call| matches!(call, Call::Destroy(_))));
        });
        drop(dashboard);
    }
}
