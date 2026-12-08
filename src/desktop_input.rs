use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};

pub use crate::native_desktop_input::{
    DesktopDragStatus, DesktopInputEndReason, DesktopInputIssue, DesktopInputStatus,
    DesktopLayoutVersion,
};

pub use miocube_types::desktop_input::{Edge, Point, Rect};
use miocube_types::desktop_input::COORDINATE_LIMIT;
const EDGE_SCALE: i64 = 1 << 24;
const MAX_MONITORS: usize = 16;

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

    // The saved rectangles establish the user's direction and along-edge
    // offset. Live dimensions can change without changing that relationship.
    fn side(&self, source: VerifyingKey, target: VerifyingKey, edge: Edge) -> Option<i32> {
        let source = self.desktop(source)?;
        let target = self.desktop(target)?;
        let a = Rect::bounds(&source.monitors)?.translated(source.offset);
        let b = Rect::bounds(&target.monitors)?.translated(target.offset);
        (edge.line(a) == edge.opposite().line(b)).then(|| edge.span(b).0 - edge.span(a).0)
    }

    pub(crate) fn shares_side(
        &self,
        source: VerifyingKey,
        target: VerifyingKey,
        edge: Edge,
    ) -> bool {
        self.side(source, target, edge).is_some()
            || self
                .desktop(source)
                .zip(self.desktop(target))
                .is_some_and(|(a, b)| {
                    a.physical_monitors()
                        .any(|a| b.physical_monitors().any(|b| overlap(edge, a, b).is_some()))
                })
    }

    pub(crate) fn live_pair(
        &self,
        source: VerifyingKey,
        target: VerifyingKey,
        edge: Edge,
        point: Point,
        source_monitors: &[Rect],
        target_monitors: Vec<Rect>,
    ) -> Option<Self> {
        if !valid_monitors(source_monitors) || !valid_monitors(&target_monitors) {
            return None;
        }
        let local = Placement {
            node: source,
            offset: Point::default(),
            monitors: source_monitors.to_vec(),
        };
        let crosses = |remote: Placement| {
            Self::new(vec![local.clone(), remote])
                .ok()
                .filter(|layout| layout.crossing(source, point, edge.outward(2)).is_some())
        };
        if let Some(along) = self.side(source, target, edge)
            && let Some(remote) =
                Placement::beside(target, target_monitors.clone(), &local, edge, along)
            && let Some(layout) = crosses(remote)
        {
            return Some(layout);
        }

        // An inset screen can have its own seam even when the desktop's
        // outer bounds are wider. Keep the contact on the configured monitors.
        let saved_source = self.desktop(source)?;
        let saved_target = self.desktop(target)?;
        let here = *source_monitors
            .iter()
            .find(|screen| screen.contains(point))?;
        let old_here = saved_source
            .monitors
            .iter()
            .find(|screen| (screen.left, screen.top) == (here.left, here.top))?
            .translated(saved_source.offset);
        let mut matched = None;
        for old_remote in &saved_target.monitors {
            let old_contact = old_remote.translated(saved_target.offset);
            if overlap(edge, old_here, old_contact).is_none() {
                continue;
            }
            let Some(&there) = target_monitors
                .iter()
                .find(|screen| (screen.left, screen.top) == (old_remote.left, old_remote.top))
            else {
                continue;
            };
            let along = edge.span(old_contact).0 - edge.span(old_here).0;
            let offset = edge.point(
                edge.line(here) - edge.opposite().line(there),
                edge.span(here).0 - edge.span(there).0 + along,
            );
            if let Some(layout) = crosses(Placement {
                node: target,
                offset,
                monitors: target_monitors.clone(),
            }) {
                if matched.as_ref().is_some_and(|prior| prior != &layout) {
                    return None;
                }
                matched = Some(layout);
            }
        }
        matched
    }

    pub fn crossing(&self, source: VerifyingKey, pointer: Point, delta: Point) -> Option<Crossing> {
        let desktop = self.desktop(source)?;
        let (edge, monitor, along) = leaving_edge(&desktop.monitors, pointer, delta)?;
        let monitor = monitor.translated(desktop.offset);
        let along = along + edge.coordinates(desktop.offset).1;
        let boundary = edge.line(monitor);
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

pub(crate) fn leaving_edge(
    monitors: &[Rect],
    from: Point,
    delta: Point,
) -> Option<(Edge, Rect, i32)> {
    let to = from.translated(delta);
    let monitor = *monitors.iter().find(|rect| rect.contains(from))?;
    if monitors.iter().any(|rect| rect.contains(to)) {
        return None;
    }
    let (_, edge, boundary, along) = Edge::ALL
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
        .min_by_key(|(traveled, _, _, _)| *traveled)?;
    let across = match edge {
        Edge::Left | Edge::Top => boundary - 1,
        Edge::Right | Edge::Bottom => boundary,
    };
    (!monitors
        .iter()
        .any(|rect| rect.contains(edge.point(across, along))))
    .then_some((edge, monitor, along))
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

#[cfg(test)]
mod layout_tests {
    use super::{Arrangement, Edge, Placement, Point, Rect};
    use p2panda_core::SigningKey;

    #[test]
    fn desktop_input_crosses_only_a_shared_physical_edge() {
        let a = SigningKey::generate().verifying_key();
        let b = SigningKey::generate().verifying_key();
        let left = Rect::new(-1280, 0, 0, 1024);
        let primary = Rect::new(0, 0, 1920, 1080);
        let target = Rect::new(0, -256, 1600, 644);
        let layout = Arrangement::new(vec![
            Placement {
                node: a,
                offset: Point::new(0, 0),
                monitors: vec![left, primary],
            },
            Placement {
                node: b,
                offset: Point::new(1920, 360),
                monitors: vec![target],
            },
        ])
        .unwrap();

        assert!(
            layout
                .crossing(a, Point::new(-1, 400), Point::new(4, 0))
                .is_none()
        );
        assert!(
            layout
                .crossing(a, Point::new(1919, 100), Point::new(4, 0))
                .is_none()
        );
        let crossing = layout
            .crossing(a, Point::new(1919, 464), Point::new(4, 0))
            .unwrap();
        assert_eq!((crossing.target, crossing.edge), (b, Edge::Left));
        let landing = layout
            .landing(b, a, crossing.edge, crossing.position)
            .unwrap();
        assert_eq!(landing, Point::new(1, 104));
        assert!(layout.crossing(b, landing, Point::new(0, -4)).is_none());
        let back = layout
            .crossing(b, Point::new(0, 104), Point::new(-4, 0))
            .unwrap();
        assert_eq!(
            layout.landing(a, b, back.edge, back.position),
            Some(Point::new(1918, 464))
        );
    }

    #[test]
    fn desktop_input_vertical_arrangement_survives_reload() {
        let a = SigningKey::generate().verifying_key();
        let b = SigningKey::generate().verifying_key();
        let local = Placement {
            node: a,
            offset: Point::default(),
            monitors: vec![Rect::new(0, -900, 1600, 0)],
        };
        let remote = Placement::beside(
            b,
            vec![Rect::new(-1440, 0, 0, 1200)],
            &local,
            Edge::Bottom,
            200,
        )
        .unwrap();
        let arranged = Arrangement::new(vec![local, remote]).unwrap();
        let reopened: Arrangement =
            serde_json::from_slice(&serde_json::to_vec(&arranged).unwrap()).unwrap();

        assert!(
            reopened
                .crossing(a, Point::new(199, -1), Point::new(0, 3))
                .is_none()
        );
        let crossing = reopened
            .crossing(a, Point::new(700, -1), Point::new(0, 3))
            .unwrap();
        assert_eq!((crossing.target, crossing.edge), (b, Edge::Top));
        assert_eq!(
            reopened.landing(b, a, crossing.edge, crossing.position),
            Some(Point::new(-940, 1)),
        );
    }
}
