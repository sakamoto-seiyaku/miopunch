use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};

pub use crate::native_desktop_input::DesktopInputStatus;

const COORDINATE_LIMIT: i32 = 1_000_000;
const EDGE_SCALE: i64 = 1 << 24;
const MAX_MONITORS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

impl Point {
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub(crate) fn translated(self, offset: Self) -> Self {
        Self::new(
            self.x.saturating_add(offset.x),
            self.y.saturating_add(offset.y),
        )
    }

    pub(crate) fn relative_to(self, offset: Self) -> Self {
        Self::new(
            self.x.saturating_sub(offset.x),
            self.y.saturating_sub(offset.y),
        )
    }

    fn valid(self) -> bool {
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

    pub(crate) fn clamp(self, point: Point) -> Point {
        Point::new(
            point.x.clamp(self.left, self.right - 1),
            point.y.clamp(self.top, self.bottom - 1),
        )
    }

    fn translated(self, offset: Point) -> Self {
        let start = Point::new(self.left, self.top).translated(offset);
        let end = Point::new(self.right, self.bottom).translated(offset);
        Self::new(start.x, start.y, end.x, end.y)
    }

    fn valid(self) -> bool {
        Point::new(self.left, self.top).valid()
            && Point::new(self.right, self.bottom).valid()
            && self.right - self.left >= 3
            && self.bottom - self.top >= 3
    }

    fn overlaps(self, other: Self) -> bool {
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
    const ALL: [Self; 4] = [Self::Left, Self::Right, Self::Top, Self::Bottom];

    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    fn line(self, rect: Rect) -> i32 {
        match self {
            Self::Left => rect.left,
            Self::Right => rect.right,
            Self::Top => rect.top,
            Self::Bottom => rect.bottom,
        }
    }

    fn span(self, rect: Rect) -> (i32, i32) {
        match self {
            Self::Left | Self::Right => (rect.top, rect.bottom),
            Self::Top | Self::Bottom => (rect.left, rect.right),
        }
    }

    fn coordinates(self, point: Point) -> (i32, i32) {
        match self {
            Self::Left | Self::Right => (point.x, point.y),
            Self::Top | Self::Bottom => (point.y, point.x),
        }
    }

    fn point(self, normal: i32, along: i32) -> Point {
        match self {
            Self::Left | Self::Right => Point::new(normal, along),
            Self::Top | Self::Bottom => Point::new(along, normal),
        }
    }

    #[cfg(windows)]
    pub(crate) fn outward(self, distance: i32) -> Point {
        let sign = match self {
            Self::Left | Self::Top => -1,
            Self::Right | Self::Bottom => 1,
        };
        self.point(sign * distance, 0)
    }
}

/// Monitor coordinates stay local to each desktop. The offset places them in
/// the arrangement's common physical-pixel coordinate space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub node: VerifyingKey,
    pub offset: Point,
    pub monitors: Vec<Rect>,
}

impl Placement {
    pub fn beside(
        node: VerifyingKey,
        monitors: Vec<Rect>,
        neighbor: &Placement,
        edge: Edge,
        along: i32,
    ) -> Option<Self> {
        if !(-COORDINATE_LIMIT..=COORDINATE_LIMIT).contains(&along) {
            return None;
        }
        let source = Rect::bounds(&neighbor.monitors)?.translated(neighbor.offset);
        let target = Rect::bounds(&monitors)?;
        let normal = edge.line(source) - edge.opposite().line(target);
        let tangent = edge.span(source).0 - edge.span(target).0 + along;
        Some(Self {
            node,
            offset: edge.point(normal, tangent),
            monitors,
        })
    }

    fn physical_monitors(&self) -> impl Iterator<Item = Rect> + '_ {
        self.monitors
            .iter()
            .map(|rect| rect.translated(self.offset))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

    pub fn desktop(&self, node: VerifyingKey) -> Option<&Placement> {
        self.0.iter().find(|placement| placement.node == node)
    }

    pub fn crossing(&self, source: VerifyingKey, pointer: Point, delta: Point) -> Option<Crossing> {
        let desktop = self.desktop(source)?;
        let from = pointer.translated(desktop.offset);
        let to = from.translated(delta);
        let monitor = desktop
            .physical_monitors()
            .find(|rect| rect.contains(from))?;
        if desktop.physical_monitors().any(|rect| rect.contains(to)) {
            return None;
        }
        let (edge, boundary, along) = Edge::ALL
            .into_iter()
            .filter_map(|side| {
                let (start, start_along) = side.coordinates(from);
                let (end, end_along) = side.coordinates(to);
                let line = side.line(monitor);
                let boundary_pixel = match side {
                    Edge::Left | Edge::Top if end < line => line,
                    Edge::Right | Edge::Bottom if end >= line => line - 1,
                    _ => return None,
                };
                let steps = i64::from(end) - i64::from(start);
                let distance = i64::from(boundary_pixel - start);
                let traveled = distance * EDGE_SCALE / steps;
                let along = i64::from(start_along)
                    + (i64::from(end_along) - i64::from(start_along)) * distance / steps;
                Some((traveled, side, line, along as i32))
            })
            .min_by_key(|(traveled, _, _, _)| *traveled)
            .map(|(_, side, line, along)| (side, line, along))?;

        // Another local monitor flush with this edge owns the transition.
        let across = match edge {
            Edge::Left | Edge::Top => boundary - 1,
            Edge::Right | Edge::Bottom => boundary,
        };
        if desktop
            .physical_monitors()
            .any(|rect| rect.contains(edge.point(across, along)))
        {
            return None;
        }
        let entry = edge.opposite();
        for peer in self.0.iter().filter(|placement| placement.node != source) {
            for target in peer.physical_monitors() {
                if let Some((start, end)) = overlap(edge, monitor, target)
                    && (start..end).contains(&along)
                {
                    return Some(Crossing {
                        target: peer.node,
                        edge: entry,
                        position: EdgePosition {
                            boundary,
                            start,
                            end,
                            fraction: ((i64::from(along - start) * EDGE_SCALE)
                                / i64::from(end - start))
                                as u32,
                        },
                    });
                }
            }
        }
        None
    }

    pub fn landing(
        &self,
        target: VerifyingKey,
        source: VerifyingKey,
        entry: Edge,
        position: EdgePosition,
    ) -> Option<Point> {
        let destination = self.desktop(target)?;
        let source = self.desktop(source)?;
        let along = position.along()?;
        for monitor in destination.physical_monitors() {
            if entry.line(monitor) != position.boundary {
                continue;
            }
            if source
                .physical_monitors()
                .any(|other| overlap(entry, monitor, other) == Some((position.start, position.end)))
            {
                let inset = match entry {
                    Edge::Left | Edge::Top => 1,
                    Edge::Right | Edge::Bottom => -2,
                };
                return Some(
                    entry
                        .point(position.boundary + inset, along)
                        .relative_to(destination.offset),
                );
            }
        }
        None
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

pub(crate) fn valid_monitors(monitors: &[Rect]) -> bool {
    !monitors.is_empty()
        && monitors.len() <= MAX_MONITORS
        && monitors.iter().all(|rect| rect.valid())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgePosition {
    boundary: i32,
    start: i32,
    end: i32,
    fraction: u32,
}

impl EdgePosition {
    fn along(self) -> Option<i32> {
        let length = i64::from(self.end) - i64::from(self.start);
        if length <= 0 || i64::from(self.fraction) >= EDGE_SCALE {
            return None;
        }
        let offset =
            ((i64::from(self.fraction) * length + EDGE_SCALE / 2) / EDGE_SCALE).min(length - 1);
        Some((i64::from(self.start) + offset) as i32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crossing {
    pub target: VerifyingKey,
    pub edge: Edge,
    pub position: EdgePosition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct PhysicalKey {
    pub page: u16,
    pub usage: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Input {
    Motion(Point),
    Key { key: PhysicalKey, down: bool },
    Button { button: Button, down: bool },
    Wheel { horizontal: bool, delta: i16 },
}
