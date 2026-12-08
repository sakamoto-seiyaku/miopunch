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
