//! Pure multi-display routing rules shared by the host capture worker, the
//! host pointer remapper and the viewer controls (overlay, hotkey, panel).

use super::DisplayDescriptor;

/// Virtual-desktop rectangle of one display in physical pixels. Origins may be
/// negative for monitors placed left of / above the primary display.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl DesktopRect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn of(display: &DisplayDescriptor) -> Self {
        Self::new(
            display.origin_x,
            display.origin_y,
            display.width,
            display.height,
        )
    }

    /// Exclusive `(right, bottom)` edge, or `None` for an empty or overflowing rectangle.
    pub fn edges(self) -> Option<(i32, i32)> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let right = self.x.checked_add(i32::try_from(self.width).ok()?)?;
        let bottom = self.y.checked_add(i32::try_from(self.height).ok()?)?;
        Some((right, bottom))
    }

    /// Maps normalized `[0, 65535]` viewer pointer coordinates onto a physical
    /// virtual-desktop pixel inside this rectangle (rounded, edge inclusive).
    pub fn map_pointer(self, x: u16, y: u16) -> Option<(i32, i32)> {
        let (right, bottom) = self.edges()?;
        let map = |coordinate: u16, start: i32, end: i32| {
            let span = i64::from(end) - i64::from(start) - 1;
            (i64::from(start) + (i64::from(coordinate) * span + 32767) / 65535) as i32
        };
        Some((map(x, self.x, right), map(y, self.y, bottom)))
    }
}

/// Resolves the display to capture: the requested id when it still exists,
/// otherwise the primary display, otherwise the first one.
pub fn pick_display(
    displays: &[DisplayDescriptor],
    requested: Option<u32>,
) -> Option<&DisplayDescriptor> {
    requested
        .and_then(|id| displays.iter().find(|display| display.id == id))
        .or_else(|| displays.iter().find(|display| display.primary))
        .or_else(|| displays.first())
}

/// Next display id for `Ctrl+Shift+D`: displays are ordered left-to-right,
/// top-to-bottom by desktop position (then id) and the cycle wraps. Returns
/// `None` when there is no other display to switch to.
pub fn next_display_id(displays: &[DisplayDescriptor], active: Option<u32>) -> Option<u32> {
    if displays.len() < 2 {
        return None;
    }
    let mut ordered: Vec<&DisplayDescriptor> = displays.iter().collect();
    ordered.sort_by_key(|display| (display.origin_x, display.origin_y, display.id));
    let position = active.and_then(|id| ordered.iter().position(|display| display.id == id));
    let next = match position {
        Some(index) => ordered[(index + 1) % ordered.len()],
        None => ordered[0],
    };
    Some(next.id)
}

/// Stable user-visible name for a display id.
pub fn descriptor_name(id: u32) -> String {
    format!("显示器 {id}")
}

/// Compact overlay button label: `2 · 2560×1440`, with a primary marker.
pub fn short_display_label(display: &DisplayDescriptor) -> String {
    let marker = if display.primary { "★" } else { "" };
    format!(
        "{}{} · {}×{}",
        display.id, marker, display.width, display.height
    )
}

/// Full label for lists: `显示器 2 · 2560×1440 @144Hz · 主屏`.
pub fn display_label(display: &DisplayDescriptor) -> String {
    let mut label = format!("{} · {}×{}", display.name, display.width, display.height);
    if display.refresh_hz > 0 {
        label.push_str(&format!(" @{}Hz", display.refresh_hz));
    }
    if display.primary {
        label.push_str(" · 主屏");
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(
        id: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        primary: bool,
    ) -> DisplayDescriptor {
        DisplayDescriptor {
            id,
            name: descriptor_name(id),
            width,
            height,
            refresh_hz: 60,
            origin_x: x,
            origin_y: y,
            primary,
            device_name: format!("\\\\.\\DISPLAY{id}"),
        }
    }

    fn three() -> Vec<DisplayDescriptor> {
        vec![
            display(1, 0, 0, 1920, 1080, true),
            display(2, -2560, 0, 2560, 1440, false),
            display(3, 1920, -200, 1280, 720, false),
        ]
    }

    #[test]
    fn pick_prefers_requested_then_primary_then_first() {
        let displays = three();
        assert_eq!(pick_display(&displays, Some(3)).unwrap().id, 3);
        assert_eq!(pick_display(&displays, Some(9)).unwrap().id, 1);
        assert_eq!(pick_display(&displays, None).unwrap().id, 1);
        let no_primary = vec![
            display(4, 0, 0, 800, 600, false),
            display(5, 800, 0, 800, 600, false),
        ];
        assert_eq!(pick_display(&no_primary, Some(9)).unwrap().id, 4);
        assert!(pick_display(&[], Some(1)).is_none());
    }

    #[test]
    fn hotkey_cycles_in_desktop_order_and_wraps() {
        let displays = three();
        // Desktop order is 2 (x=-2560), 1 (x=0), 3 (x=1920).
        assert_eq!(next_display_id(&displays, Some(2)), Some(1));
        assert_eq!(next_display_id(&displays, Some(1)), Some(3));
        assert_eq!(next_display_id(&displays, Some(3)), Some(2));
        assert_eq!(next_display_id(&displays, None), Some(2));
        assert_eq!(next_display_id(&displays, Some(99)), Some(2));
        assert_eq!(next_display_id(&displays[..1], Some(1)), None);
        assert_eq!(next_display_id(&[], None), None);
    }

    #[test]
    fn pointer_maps_to_active_display_rect_with_negative_origin() {
        let left = DesktopRect::of(&three()[1]);
        assert_eq!(left.map_pointer(0, 0), Some((-2560, 0)));
        assert_eq!(left.map_pointer(65535, 65535), Some((-1, 1439)));
        let primary = DesktopRect::of(&three()[0]);
        assert_eq!(primary.map_pointer(0, 0), Some((0, 0)));
        assert_eq!(primary.map_pointer(65535, 65535), Some((1919, 1079)));
        let upper = DesktopRect::of(&three()[2]);
        assert_eq!(upper.map_pointer(0, 0), Some((1920, -200)));
        assert_eq!(upper.map_pointer(65535, 65535), Some((3199, 519)));
        let centre = primary.map_pointer(32768, 32768).unwrap();
        assert!((959..=960).contains(&centre.0) && (539..=540).contains(&centre.1));
    }

    #[test]
    fn empty_or_overflowing_rect_has_no_mapping() {
        assert_eq!(DesktopRect::new(0, 0, 0, 100).map_pointer(1, 1), None);
        assert_eq!(
            DesktopRect::new(i32::MAX, 0, 10, 10).map_pointer(1, 1),
            None
        );
    }

    #[test]
    fn labels_describe_display() {
        let primary = display(1, 0, 0, 1920, 1080, true);
        assert_eq!(display_label(&primary), "显示器 1 · 1920×1080 @60Hz · 主屏");
        assert_eq!(short_display_label(&primary), "1★ · 1920×1080");
        assert_eq!(short_display_label(&three()[1]), "2 · 2560×1440");
    }
}
