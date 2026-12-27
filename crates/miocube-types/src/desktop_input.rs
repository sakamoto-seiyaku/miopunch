use serde::{Deserialize, Serialize};

/// Local, path-free reasons suitable for status and exported diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopInputEndReason {
    ForceReleased,
    Escape,
    LocalInput,
    SessionLocked,
    Suspended,
    DesktopStream,
    DisplayChanged,
    MotionBlocked,
    AckTimeout,
    Disconnected,
    PeerReleased,
    PeerRevoked,
    Disabled,
    LayoutChanged,
    InputQueueFull,
    Returned,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopInputIssue {
    Unavailable,
    PermissionDenied,
    Busy,
    LayoutChanged,
    NoSharedEdge,
    AmbiguousEdge,
    DisplayChanged,
    Transport,
    InputQueueFull,
}

impl std::fmt::Display for DesktopInputIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for DesktopInputIssue {}

pub const COORDINATE_LIMIT: i32 = 1_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub fn translated(self, offset: Self) -> Self {
        Self::new(
            self.x.saturating_add(offset.x),
            self.y.saturating_add(offset.y),
        )
    }

    pub fn relative_to(self, offset: Self) -> Self {
        Self::new(
            self.x.saturating_sub(offset.x),
            self.y.saturating_sub(offset.y),
        )
    }

    pub fn valid(self) -> bool {
        (-COORDINATE_LIMIT..=COORDINATE_LIMIT).contains(&self.x)
            && (-COORDINATE_LIMIT..=COORDINATE_LIMIT).contains(&self.y)
    }
}

/// A half-open rectangle in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn contains(self, point: Point) -> bool {
        (self.left..self.right).contains(&point.x) && (self.top..self.bottom).contains(&point.y)
    }

    pub fn bounds(monitors: &[Self]) -> Option<Self> {
        monitors.iter().copied().reduce(|a, b| {
            Self::new(
                a.left.min(b.left),
                a.top.min(b.top),
                a.right.max(b.right),
                a.bottom.max(b.bottom),
            )
        })
    }

    pub fn clamp(self, point: Point) -> Point {
        Point::new(
            point.x.clamp(self.left, self.right - 1),
            point.y.clamp(self.top, self.bottom - 1),
        )
    }

    pub fn translated(self, offset: Point) -> Self {
        let start = Point::new(self.left, self.top).translated(offset);
        let end = Point::new(self.right, self.bottom).translated(offset);
        Self::new(start.x, start.y, end.x, end.y)
    }

    pub fn valid(self) -> bool {
        Point::new(self.left, self.top).valid()
            && Point::new(self.right, self.bottom).valid()
            && self.right - self.left >= 3
            && self.bottom - self.top >= 3
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];

    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    pub fn line(self, rect: Rect) -> i32 {
        match self {
            Self::Left => rect.left,
            Self::Right => rect.right,
            Self::Top => rect.top,
            Self::Bottom => rect.bottom,
        }
    }

    pub fn span(self, rect: Rect) -> (i32, i32) {
        match self {
            Self::Left | Self::Right => (rect.top, rect.bottom),
            Self::Top | Self::Bottom => (rect.left, rect.right),
        }
    }

    pub fn coordinates(self, point: Point) -> (i32, i32) {
        match self {
            Self::Left | Self::Right => (point.x, point.y),
            Self::Top | Self::Bottom => (point.y, point.x),
        }
    }

    pub fn point(self, normal: i32, along: i32) -> Point {
        match self {
            Self::Left | Self::Right => Point::new(normal, along),
            Self::Top | Self::Bottom => Point::new(along, normal),
        }
    }

    pub fn outward(self, distance: i32) -> Point {
        let sign = match self {
            Self::Left | Self::Top => -1,
            Self::Right | Self::Bottom => 1,
        };
        self.point(sign * distance, 0)
    }
}

use crate::VerifyingKeyId;
use std::collections::{BTreeMap, BTreeSet};
pub use crate::host_ipc::PlacementDto as Placement;
const MAX_MONITORS: usize = 16;

impl Placement {
    /// Monitor rectangles in the shared arrangement coordinate space.
    pub fn physical_monitors(&self) -> impl Iterator<Item = Rect> + '_ {
        self.monitors
            .iter()
            .map(|rect| rect.translated(self.offset))
    }

    /// Shared lines in arrangement coordinates. The edge axis has zero width
    /// or height so the editor can render the seam independently of its scale.
    pub fn shared_edges(&self, other: &Self) -> Vec<Rect> {
        let mut segments = Vec::new();
        for local in self.physical_monitors() {
            for remote in other.physical_monitors() {
                for edge in Edge::ALL {
                    if let Some((start, end)) = overlap(edge, local, remote) {
                        let a = edge.point(edge.line(local), start);
                        let b = edge.point(edge.line(local), end);
                        segments.push(Rect::new(a.x, a.y, b.x, b.y));
                    }
                }
            }
        }
        segments
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arrangement(Vec<Placement>);

impl Arrangement {
    pub fn new(mut placements: Vec<Placement>) -> Result<Self, &'static str> {
        placements.sort_by_key(|placement| placement.node);
        if placements.len() < 2
            || placements.len() > 8
            || placements.iter().any(|p| {
                !p.offset.valid()
                    || !valid_monitors(&p.monitors)
                    || p.physical_monitors().any(|rect| !rect.valid())
            })
            || placements
                .windows(2)
                .any(|pair| pair[0].node == pair[1].node)
            || placements.iter().enumerate().any(|(index, a)| {
                placements[index + 1..].iter().any(|b| {
                    a.physical_monitors()
                        .any(|x| b.physical_monitors().any(|y| x.overlaps(y)))
                })
            })
        {
            return Err("invalid desktop arrangement");
        }
        Ok(Self(placements))
    }

    pub fn placements(&self) -> &[Placement] {
        &self.0
    }

    pub fn desktop(&self, node: VerifyingKeyId) -> Option<&Placement> {
        self.0.iter().find(|placement| placement.node == node)
    }
}

fn overlap(side: Edge, source: Rect, target: Rect) -> Option<(i32, i32)> {
    if side.line(source) != side.opposite().line(target) {
        return None;
    }
    let (a, b) = side.span(source);
    let (c, d) = side.span(target);
    let (start, end) = (a.max(c), b.min(d));
    (start < end).then_some((start, end))
}

fn valid_monitors(monitors: &[Rect]) -> bool {
    !monitors.is_empty()
        && monitors.len() <= MAX_MONITORS
        && monitors.iter().all(|rect| rect.valid())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DesktopInputStatus {
    pub capable: bool,
    pub enabled: bool,
    pub available: bool,
    pub drop_error: Option<String>,
    pub standby: BTreeSet<VerifyingKeyId>,
    pub suspended_for_stream: BTreeSet<VerifyingKeyId>,
    pub last_reason: Option<DesktopInputEndReason>,
    pub drag: DesktopDragStatus,
    pub arrangement: Option<Arrangement>,
    pub layout_version: Option<DesktopLayoutVersion>,
    /// Peers still awaiting confirmation of a layout authored here.
    pub layout_pending_peers: Option<usize>,
    pub controlling: Option<VerifyingKeyId>,
    pub controlled_by: Option<VerifyingKeyId>,
    pub permitted_members: BTreeSet<VerifyingKeyId>,
    pub display_sizes: BTreeMap<VerifyingKeyId, Vec<Rect>>,
    pub display_refresh_hz: BTreeMap<VerifyingKeyId, Vec<Option<u16>>>,
    pub handoff_issue: Option<(VerifyingKeyId, DesktopInputIssue)>,
}

pub type DesktopLayoutVersion = (u64, VerifyingKeyId);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DesktopDragStatus {
    #[default]
    Idle,
    Hovering,
    Transferring(usize),
}
