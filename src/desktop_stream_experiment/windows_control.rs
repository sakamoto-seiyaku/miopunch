use std::{
    io,
    sync::{Arc, Mutex},
};

use crate::{
    desktop_input::{Button, Input, PhysicalKey, Point, Rect},
    windows_desktop_input::{inject_desktop_point, inject_event, interactive, monitor_rects},
};

use super::{
    MouseButton, ViewerEvent, display_routing::DesktopRect, viewer_input::HeldControls,
};

pub(super) const STREAM_INPUT_MARKER: usize = 0x4d49_4f53;

/// Physical rectangle of the display currently streamed, shared between the
/// capture worker (which switches displays) and the input session. `None`
/// while a display switch is in flight: pointer events are dropped meanwhile.
#[derive(Clone, Default)]
pub struct ActiveMonitor(Arc<Mutex<Option<DesktopRect>>>);

impl ActiveMonitor {
    pub fn new(origin: (i32, i32), width: u32, height: u32) -> io::Result<Self> {
        let monitor = Self::default();
        monitor.set(origin, width, height)?;
        Ok(monitor)
    }

    pub fn set(&self, origin: (i32, i32), width: u32, height: u32) -> io::Result<()> {
        let rect = DesktopRect::new(origin.0, origin.1, width, height);
        if rect.edges().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid captured monitor bounds",
            ));
        }
        *self.0.lock().unwrap() = Some(rect);
        Ok(())
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }

    fn get(&self) -> Option<DesktopRect> {
        *self.0.lock().unwrap()
    }
}

/// Input owned by one authorized stream on the captured Windows monitor.
pub struct WindowsInputSession {
    monitor: ActiveMonitor,
    held: HeldControls,
}

impl WindowsInputSession {
    pub fn new(origin: (i32, i32), width: u32, height: u32) -> io::Result<Self> {
        Ok(Self::with_monitor(ActiveMonitor::new(origin, width, height)?))
    }

    /// Input session whose target display follows `monitor` (live display switching).
    pub fn with_monitor(monitor: ActiveMonitor) -> Self {
        Self {
            monitor,
            held: HeldControls::default(),
        }
    }

    pub fn apply(&mut self, event: ViewerEvent) -> io::Result<()> {
        if matches!(
            event,
            ViewerEvent::Presented { .. } | ViewerEvent::KeepAlive
        ) {
            return Ok(());
        }
        if !interactive() {
            return Err(io::Error::other("the Windows input desktop is unavailable"));
        }
        match event {
            ViewerEvent::Pointer { x, y } => {
                // Duplication dimensions are physical pixels. Use the same
                // coordinate space for the desktop passed to SendInput.
                let Some(active) = self.monitor.get() else {
                    return Ok(());
                };
                let (right, bottom) = active.edges().expect("validated monitor bounds");
                let target = Rect::new(active.x, active.y, right, bottom);
                let monitors = monitor_rects()?;
                if !monitors.contains(&target) {
                    // The host topology moved before the capture worker reopened
                    // and refreshed the active monitor. Drop this single pointer
                    // event; the worker recovers the stream without ending it.
                    return Ok(());
                }
                let bounds = Rect::bounds(&monitors).expect("captured monitor is present");
                let (px, py) = active
                    .map_pointer(x, y)
                    .expect("validated monitor bounds");
                let point = Point::new(px, py);
                inject_desktop_point(STREAM_INPUT_MARKER, point, bounds)
            }
            ViewerEvent::Key { down, .. } => {
                if down || self.held.contains(event) {
                    self.inject_control(event)?;
                }
                Ok(())
            }
            ViewerEvent::Button { down, .. } => {
                if self.held.contains(event) != down {
                    self.inject_control(event)?;
                }
                Ok(())
            }
            ViewerEvent::Wheel { delta } => inject_event(
                STREAM_INPUT_MARKER,
                Input::Wheel {
                    horizontal: false,
                    delta,
                },
            ),
            ViewerEvent::ReleaseInput => self.release(),
            ViewerEvent::Presented { .. }
            | ViewerEvent::RequestKeyframe { .. }
            | ViewerEvent::KeepAlive => Ok(()),
        }
    }

    fn inject_control(&mut self, event: ViewerEvent) -> io::Result<()> {
        let input = match event {
            ViewerEvent::Key { usage, down } => Input::Key {
                key: PhysicalKey { page: 7, usage },
                down,
            },
            ViewerEvent::Button { button, down } => Input::Button {
                button: match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Middle => Button::Middle,
                    MouseButton::Right => Button::Right,
                },
                down,
            },
            _ => unreachable!("not a held control"),
        };
        inject_event(STREAM_INPUT_MARKER, input)?;
        self.held.record(event);
        Ok(())
    }

    pub fn release(&mut self) -> io::Result<()> {
        let mut failure = None;
        for event in self.held.releases() {
            if let Err(error) = self.inject_control(event) {
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl Drop for WindowsInputSession {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            eprintln!("could not release Windows streaming input: {error}");
        }
    }
}
