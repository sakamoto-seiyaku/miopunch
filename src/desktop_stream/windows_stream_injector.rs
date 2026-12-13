//! Stream-only Win32 operations. One instance per input desktop worker.
//! The caller owns the key/button ledger (durable in the service agent).
use super::{MouseButton, TouchFrame, TouchPhase, ViewerEvent, display_routing::DesktopRect};
use crate::{
    desktop_input::{Button, Input, Point, Rect},
    windows_desktop_input::{PhysicalPixels, inject_event, inject_unicode, inject_wheel},
};
use miocube_types::desktop_stream::MAX_CONTACTS;
use std::{
    io,
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{POINT, RECT};

/// Validate the leased physical target without enumerating every display.
/// Query live virtual bounds too: adding a monitor to the left changes
/// absolute SendInput scaling even when the target itself did not move.
pub(crate) fn point_bounds(target: Rect) -> io::Result<Option<Rect>> {
    use windows_sys::Win32::{
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint},
        UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        },
    };
    let _physical = PhysicalPixels::enter()?;
    let origin = POINT {
        x: target.left,
        y: target.top,
    };
    // SAFETY: user32 receives a point by value and a correctly sized local
    // MONITORINFO; the monitor handle is borrowed, never retained.
    unsafe {
        let handle = MonitorFromPoint(origin, MONITOR_DEFAULTTONULL);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if handle.is_null() || GetMonitorInfoW(handle, &mut info) == 0 {
            return Ok(None);
        }
        let r = info.rcMonitor;
        if target != Rect::new(r.left, r.top, r.right, r.bottom) {
            return Ok(None);
        }
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let (Some(right), Some(bottom)) = (x.checked_add(width), y.checked_add(height)) else {
            return Ok(None);
        };
        Ok((width > 0
            && height > 0
            && x <= r.left
            && y <= r.top
            && right >= r.right
            && bottom >= r.bottom)
            .then(|| Rect::new(x, y, right, bottom)))
    }
}

// user32 ABI: the workspace enables KeyboardAndMouse but not the optional
// windows-sys UI_Input_Pointer module. No pointer data crosses IPC.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PointerInfo {
    kind: u32,
    id: u32,
    frame: u32,
    flags: u32,
    device: usize,
    target: usize,
    pixel: POINT,
    himetric: POINT,
    pixel_raw: POINT,
    himetric_raw: POINT,
    time: u32,
    history: u32,
    data: i32,
    keys: u32,
    performance: u64,
    change: i32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PointerTouchInfo {
    pointer: PointerInfo,
    flags: u32,
    mask: u32,
    contact: RECT,
    raw: RECT,
    orientation: u32,
    pressure: u32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn InitializeTouchInjection(count: u32, feedback: u32) -> i32;
    fn InjectTouchInput(count: u32, contacts: *const PointerTouchInfo) -> i32;
}

const POINTER_FLAG_CANCELED: u32 = 0x8000;
const POINTER_FLAG_UP: u32 = 0x40000;
const CONTACT_UPDATE: u32 = 0x20000 | 2 | 4;
const CONTACT_DOWN: u32 = 0x10000 | 2 | 4;
const PT_TOUCH: u32 = 2;

pub(crate) fn button(which: MouseButton) -> Button {
    match which {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
        MouseButton::X1 => Button::Back,
        MouseButton::X2 => Button::Forward,
    }
}

fn submit(points: &[PointerTouchInfo]) -> io::Result<()> {
    if points.is_empty() {
        return Ok(());
    }
    static INITIALIZED: OnceLock<Result<(), i32>> = OnceLock::new();
    if let Err(code) = INITIALIZED.get_or_init(|| {
        // TOUCH_FEEDBACK_NONE
        if unsafe { InitializeTouchInjection(u32::from(MAX_CONTACTS), 3) } == 0 {
            Err(io::Error::last_os_error().raw_os_error().unwrap_or(1))
        } else {
            Ok(())
        }
    }) {
        return Err(io::Error::from_raw_os_error(*code));
    }
    for attempt in 0..=1 {
        if unsafe { InjectTouchInput(points.len() as u32, points.as_ptr()) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // ERROR_NOT_READY: the preceding update used the same timestamp tick.
        if attempt != 0 || error.raw_os_error() != Some(21) {
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    unreachable!()
}

#[derive(Default)]
pub(crate) struct StreamInjector {
    contacts: Vec<PointerTouchInfo>,
    display: Option<DesktopRect>,
    last_update: Option<Instant>,
    remainder: [i64; 4],
}

impl StreamInjector {
    pub(crate) fn needs_refresh(&self) -> bool {
        !self.contacts.is_empty()
    }

    pub(crate) fn release(&mut self) -> io::Result<()> {
        self.remainder = [0; 4];
        self.display = None;
        self.last_update = None;
        let mut points = self.contacts.clone();
        for p in &mut points {
            p.pointer.flags = POINTER_FLAG_CANCELED | POINTER_FLAG_UP;
        }
        // Retain the ledger on failure so worker shutdown can retry cancellation.
        submit(&points)?;
        self.contacts.clear();
        Ok(())
    }

    pub(crate) fn refresh(&mut self, display: Option<DesktopRect>) -> io::Result<()> {
        if self.contacts.is_empty() {
            return Ok(());
        }
        if self.display != display {
            return self.release();
        }
        if self
            .last_update
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(50))
        {
            submit(&self.contacts)?;
            self.last_update = Some(Instant::now());
        }
        Ok(())
    }

    fn whole(&mut self, axis: usize, delta: i32, scale: i64) -> i32 {
        let sum = self.remainder[axis] + i64::from(delta) * scale;
        self.remainder[axis] = sum % 65536;
        (sum / 65536) as i32
    }

    pub(crate) fn apply(
        &mut self,
        marker: usize,
        event: &ViewerEvent,
        display: Option<DesktopRect>,
    ) -> io::Result<()> {
        match event {
            ViewerEvent::Wheel { delta_x, delta_y } => {
                for (i, delta) in [*delta_x, *delta_y].into_iter().enumerate() {
                    let units = self.whole(i, delta, 120);
                    if units != 0 {
                        inject_wheel(marker, i == 0, units)?;
                    }
                }
                Ok(())
            }
            ViewerEvent::RelativePointer { dx, dy } => {
                let x = self.whole(2, *dx, 1);
                let y = self.whole(3, *dy, 1);
                if x != 0 || y != 0 {
                    inject_event(marker, Input::Motion(Point::new(x, y)))?;
                }
                Ok(())
            }
            ViewerEvent::TextCommit(text) if text.is_valid() => inject_unicode(marker, &text.text),
            ViewerEvent::TouchFrame(frame) => {
                if let Err(error) = self.touch(frame, display) {
                    let _ = self.release();
                    return Err(error);
                }
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid stream input",
            )),
        }
    }

    fn touch(&mut self, frame: &TouchFrame, display: Option<DesktopRect>) -> io::Result<()> {
        let invalid =
            || io::Error::new(io::ErrorKind::InvalidData, "invalid stream touch snapshot");
        let target = display.ok_or_else(invalid)?;
        let (right, bottom) = target.edges().ok_or_else(invalid)?;
        if self.display.is_some_and(|old| old != target)
            || point_bounds(Rect::new(target.x, target.y, right, bottom))?.is_none()
        {
            return Err(invalid());
        }
        let contacts = &frame.contacts;
        if contacts.is_empty()
            || contacts.len() > usize::from(MAX_CONTACTS)
            || contacts.len() < self.contacts.len()
        {
            return Err(invalid());
        }
        if contacts.iter().all(|c| c.phase == TouchPhase::Cancel) {
            return self.release();
        }
        let mut points = Vec::with_capacity(contacts.len());
        let mut edge = false;
        for (i, c) in contacts.iter().enumerate() {
            let id = u32::from(c.pointer_id) + 1;
            let old = self.contacts.get(i);
            if id > 32 || old.is_some_and(|p| p.pointer.id != id) {
                return Err(invalid());
            }
            let flags = match c.phase {
                TouchPhase::Down
                    if !edge
                        && i == self.contacts.len()
                        && !self.contacts.iter().any(|p| p.pointer.id == id) =>
                {
                    edge = true;
                    CONTACT_DOWN
                }
                TouchPhase::Move if old.is_some() => CONTACT_UPDATE,
                TouchPhase::Up if !edge && old.is_some() => {
                    edge = true;
                    POINTER_FLAG_UP
                }
                _ => return Err(invalid()),
            };
            let (x, y) = target.map_pointer(c.x, c.y).ok_or_else(invalid)?;
            points.push(PointerTouchInfo {
                pointer: PointerInfo {
                    kind: PT_TOUCH,
                    id,
                    flags,
                    pixel: POINT { x, y },
                    ..Default::default()
                },
                mask: 1 | 4, // CONTACTAREA | PRESSURE
                contact: RECT {
                    left: x.saturating_sub(2).max(target.x),
                    top: y.saturating_sub(2).max(target.y),
                    right: x.saturating_add(3).min(right),
                    bottom: y.saturating_add(3).min(bottom),
                },
                pressure: (u32::from(c.pressure.unwrap_or(u16::MAX)) * 1024 + 32767) / 65535,
                ..Default::default()
            });
        }
        // Win32 requires the UP position to equal the last update.
        if points.iter().zip(&self.contacts).any(|(new, old)| {
            new.pointer.flags == POINTER_FLAG_UP
                && (new.pointer.pixel.x != old.pointer.pixel.x
                    || new.pointer.pixel.y != old.pointer.pixel.y)
        }) {
            let mut update = points.clone();
            for p in &mut update {
                p.pointer.flags = CONTACT_UPDATE;
            }
            submit(&update)?;
            self.contacts = update;
        }
        submit(&points)?;
        points.retain(|p| p.pointer.flags != POINTER_FLAG_UP);
        for p in &mut points {
            p.pointer.flags = CONTACT_UPDATE;
        }
        self.contacts = points;
        self.last_update = Some(Instant::now());
        self.display = (!self.contacts.is_empty()).then_some(target);
        Ok(())
    }
}

impl Drop for StreamInjector {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
