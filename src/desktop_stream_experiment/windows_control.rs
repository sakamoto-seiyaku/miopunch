use std::{collections::BTreeSet, io};

use crate::{
    desktop_input::{Button, Input, PhysicalKey, Point, Rect},
    windows_desktop_input::{inject_desktop_point, inject_event, interactive, monitor_rects},
};

use super::{MouseButton, ViewerEvent};

const STREAM_INPUT_MARKER: usize = 0x4d49_4f53;

/// Input owned by one authorized stream on one captured Windows monitor.
pub struct WindowsInputSession {
    monitor: Rect,
    keys: BTreeSet<PhysicalKey>,
    buttons: BTreeSet<Button>,
}

impl WindowsInputSession {
    pub fn new(origin: (i32, i32), width: u32, height: u32) -> io::Result<Self> {
        let edge = |start: i32, length: u32| {
            i32::try_from(length)
                .ok()
                .filter(|length| *length > 0)
                .and_then(|length| start.checked_add(length))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid captured monitor bounds",
                    )
                })
        };
        Ok(Self {
            monitor: Rect::new(
                origin.0,
                origin.1,
                edge(origin.0, width)?,
                edge(origin.1, height)?,
            ),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
        })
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
                let monitors = monitor_rects()?;
                if !monitors.contains(&self.monitor) {
                    return Err(io::Error::other("captured display bounds changed"));
                }
                let bounds = Rect::bounds(&monitors).expect("captured monitor is present");
                let map = |coordinate: u16, start: i32, end: i32| {
                    let span = i64::from(end) - i64::from(start) - 1;
                    (i64::from(start) + (i64::from(coordinate) * span + 32767) / 65535) as i32
                };
                let point = Point::new(
                    map(x, self.monitor.left, self.monitor.right),
                    map(y, self.monitor.top, self.monitor.bottom),
                );
                inject_desktop_point(STREAM_INPUT_MARKER, point, bounds)
            }
            ViewerEvent::Key { usage, down } => {
                let key = PhysicalKey { page: 7, usage };
                if !down && !self.keys.contains(&key) {
                    return Ok(());
                }
                inject_event(STREAM_INPUT_MARKER, Input::Key { key, down })?;
                if down {
                    self.keys.insert(key);
                } else {
                    self.keys.remove(&key);
                }
                Ok(())
            }
            ViewerEvent::Button { button, down } => {
                let button = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Middle => Button::Middle,
                    MouseButton::Right => Button::Right,
                };
                if self.buttons.contains(&button) == down {
                    return Ok(());
                }
                inject_event(STREAM_INPUT_MARKER, Input::Button { button, down })?;
                if down {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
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
            ViewerEvent::Presented { .. } | ViewerEvent::KeepAlive => Ok(()),
        }
    }

    pub fn release(&mut self) -> io::Result<()> {
        let mut failure = None;
        self.buttons.retain(|&button| {
            match inject_event(
                STREAM_INPUT_MARKER,
                Input::Button {
                    button,
                    down: false,
                },
            ) {
                Ok(()) => false,
                Err(error) => {
                    failure = Some(error);
                    true
                }
            }
        });
        self.keys.retain(|&key| {
            match inject_event(STREAM_INPUT_MARKER, Input::Key { key, down: false }) {
                Ok(()) => false,
                Err(error) => {
                    failure = Some(error);
                    true
                }
            }
        });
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
