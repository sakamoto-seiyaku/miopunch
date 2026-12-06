//! DXGI desktop-duplication pointer state, kept free of Windows types so the
//! decision logic is testable on every host.
//!
//! `IDXGIOutputDuplication` reports the hardware pointer separately from the
//! desktop image: `LastMouseUpdateTime != 0` makes `PointerPosition.Visible`
//! valid and `PointerShapeBufferSize > 0` announces a new shape. Both can
//! arrive on frames that carry no new pixels (`AccumulatedFrames == 0`), so
//! they must be consumed before such frames are skipped.

/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME`.
pub const POINTER_SHAPE_MONOCHROME: u32 = 1;
/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR`.
pub const POINTER_SHAPE_COLOR: u32 = 2;
/// `DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR`.
pub const POINTER_SHAPE_MASKED_COLOR: u32 = 4;
/// Largest shape buffer fetched from DXGI; protects against absurd driver values.
pub const MAX_POINTER_SHAPE_BUFFER: u32 = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerShapeKind {
    Monochrome,
    Color,
    MaskedColor,
}

/// One pointer shape exactly as DXGI reports it. For
/// [`PointerShapeKind::Monochrome`], `height` is the combined AND + XOR height.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PointerShape {
    pub kind: PointerShapeKind,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    pub data: Vec<u8>,
}

impl PointerShape {
    /// Build a shape from the raw `DXGI_OUTDUPL_POINTER_SHAPE_INFO` fields and
    /// buffer. Returns `None` for unknown types, empty or inconsistent
    /// geometry, negative hotspots and buffers shorter than `pitch * height`.
    pub fn from_dxgi(
        shape_type: u32,
        width: u32,
        height: u32,
        pitch: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        mut data: Vec<u8>,
    ) -> Option<Self> {
        let kind = match shape_type {
            POINTER_SHAPE_MONOCHROME => PointerShapeKind::Monochrome,
            POINTER_SHAPE_COLOR => PointerShapeKind::Color,
            POINTER_SHAPE_MASKED_COLOR => PointerShapeKind::MaskedColor,
            _ => return None,
        };
        if width == 0 || height == 0 || pitch == 0 {
            return None;
        }
        let hotspot_x = u32::try_from(hotspot_x).ok()?;
        let hotspot_y = u32::try_from(hotspot_y).ok()?;
        let needed = u64::from(pitch) * u64::from(height);
        if (data.len() as u64) < needed {
            return None;
        }
        // DXGI may hand back a larger buffer than the pixels; keep exactly
        // what the geometry describes so equal shapes compare equal.
        data.truncate(needed as usize);
        Some(Self {
            kind,
            width,
            height,
            pitch,
            hotspot_x,
            hotspot_y,
            data,
        })
    }
}

/// What one acquired duplication frame says about the pointer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerObservation {
    /// `Some(visible)` only when DXGI marks the position as valid.
    pub visible: Option<bool>,
    /// A new shape must be fetched with `GetFramePointerShape` before the
    /// frame is released.
    pub fetch_shape: bool,
}

/// Interpret `DXGI_OUTDUPL_FRAME_INFO`'s pointer fields.
pub fn observe_pointer(
    last_mouse_update_time: i64,
    pointer_visible: bool,
    shape_buffer_size: u32,
) -> PointerObservation {
    PointerObservation {
        visible: (last_mouse_update_time != 0).then_some(pointer_visible),
        fetch_shape: shape_buffer_size > 0,
    }
}

/// Whether an acquired frame brought pointer news but no new desktop pixels.
/// Such frames deliver a [`PointerUpdate`] and are then dropped without
/// forcing a redundant video frame.
pub fn is_pointer_only_frame(
    accumulated_frames: u32,
    last_present_qpc: i64,
    observation: &PointerObservation,
) -> bool {
    let no_pixels = accumulated_frames == 0 || last_present_qpc == 0;
    no_pixels && (observation.visible.is_some() || observation.fetch_shape)
}

/// Pointer changes collected since the host last asked.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PointerUpdate {
    pub visible: Option<bool>,
    pub shape: Option<PointerShape>,
    /// DXGI announced a shape that could not be fetched or understood; the
    /// viewer should fall back to its own cursor.
    pub shape_unavailable: bool,
}

impl PointerUpdate {
    pub fn is_empty(&self) -> bool {
        self.visible.is_none() && self.shape.is_none() && !self.shape_unavailable
    }

    /// Fold a newer observation in; the newest visibility and shape win.
    pub fn merge(&mut self, newer: PointerUpdate) {
        if newer.visible.is_some() {
            self.visible = newer.visible;
        }
        if newer.shape.is_some() {
            self.shape = newer.shape;
            self.shape_unavailable = false;
        } else if newer.shape_unavailable {
            self.shape = None;
            self.shape_unavailable = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_is_only_valid_with_a_mouse_update_time() {
        assert_eq!(
            observe_pointer(0, true, 0),
            PointerObservation {
                visible: None,
                fetch_shape: false
            }
        );
        assert_eq!(observe_pointer(5, false, 0).visible, Some(false));
        assert_eq!(observe_pointer(5, true, 0).visible, Some(true));
        assert!(observe_pointer(0, false, 128).fetch_shape);
        assert!(!observe_pointer(9, true, 0).fetch_shape);
    }

    #[test]
    fn pointer_only_frames_are_recognised_without_forcing_video() {
        let moved = observe_pointer(7, true, 0);
        let reshaped = observe_pointer(0, false, 4096);
        let idle = observe_pointer(0, false, 0);
        assert!(is_pointer_only_frame(0, 0, &moved));
        assert!(is_pointer_only_frame(0, 100, &reshaped));
        assert!(is_pointer_only_frame(1, 0, &moved));
        assert!(!is_pointer_only_frame(0, 0, &idle));
        // A real desktop update with pointer metadata is a normal frame.
        assert!(!is_pointer_only_frame(2, 100, &moved));
        // The skip decision itself is unchanged by pointer activity.
        assert!(!crate::should_accept_acquired_frame(false, 0, 0));
    }

    #[test]
    fn dxgi_shapes_convert_for_all_three_types() {
        let mono =
            PointerShape::from_dxgi(POINTER_SHAPE_MONOCHROME, 8, 4, 1, 1, 1, vec![0; 4]).unwrap();
        assert_eq!(mono.kind, PointerShapeKind::Monochrome);
        let color =
            PointerShape::from_dxgi(POINTER_SHAPE_COLOR, 2, 2, 8, 0, 0, vec![1; 16]).unwrap();
        assert_eq!(color.kind, PointerShapeKind::Color);
        let masked =
            PointerShape::from_dxgi(POINTER_SHAPE_MASKED_COLOR, 2, 2, 8, 1, 1, vec![2; 24])
                .unwrap();
        assert_eq!(masked.kind, PointerShapeKind::MaskedColor);
        assert_eq!(masked.data.len(), 16, "extra buffer bytes are dropped");
    }

    #[test]
    fn dxgi_shapes_reject_bad_geometry() {
        assert!(PointerShape::from_dxgi(3, 2, 2, 8, 0, 0, vec![0; 16]).is_none());
        assert!(PointerShape::from_dxgi(POINTER_SHAPE_COLOR, 0, 2, 8, 0, 0, vec![0; 16]).is_none());
        assert!(PointerShape::from_dxgi(POINTER_SHAPE_COLOR, 2, 2, 0, 0, 0, vec![0; 16]).is_none());
        assert!(PointerShape::from_dxgi(POINTER_SHAPE_COLOR, 2, 2, 8, -1, 0, vec![0; 16]).is_none());
        assert!(PointerShape::from_dxgi(POINTER_SHAPE_COLOR, 2, 2, 8, 0, 0, vec![0; 15]).is_none());
    }

    #[test]
    fn updates_merge_to_the_latest_state() {
        let shape = PointerShape::from_dxgi(POINTER_SHAPE_COLOR, 1, 1, 4, 0, 0, vec![1; 4]).unwrap();
        let mut pending = PointerUpdate::default();
        assert!(pending.is_empty());
        pending.merge(PointerUpdate {
            visible: Some(true),
            shape: Some(shape.clone()),
            shape_unavailable: false,
        });
        pending.merge(PointerUpdate {
            visible: Some(false),
            ..PointerUpdate::default()
        });
        assert_eq!(pending.visible, Some(false));
        assert_eq!(pending.shape.as_ref(), Some(&shape));
        pending.merge(PointerUpdate {
            shape_unavailable: true,
            ..PointerUpdate::default()
        });
        assert!(pending.shape.is_none() && pending.shape_unavailable);
        pending.merge(PointerUpdate {
            shape: Some(shape),
            ..PointerUpdate::default()
        });
        assert!(!pending.shape_unavailable && pending.shape.is_some());
    }
}
