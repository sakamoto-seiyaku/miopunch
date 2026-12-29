//! MioCube's v3 outline icons. The 24-unit artwork stays sharp at 16 or 20 px.

use std::f32::consts::TAU;
#[cfg(test)]
use std::fmt::Write as _;

use nsh_core::{
    Color, SvgPaint,
    canvas::{LineCap, LineJoin, Num, Path, PathOp, svg_path},
    element::AnyElement,
    prelude::{Accessible, CanvasView, IntoElement, Painter, Styled, canvas, px},
};

/// Win11 Fluent 2 refined outline icon stroke width on the 24-unit grid.
#[allow(dead_code)]
pub(crate) const FLUENT_ICON_STROKE: f32 = 1.55;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiIcon {
    Brand,
    Devices,
    Laptop,
    Desktop,
    Mobile,
    CrossScreen,
    HostSliders,
    Network,
    Mesh,
    Settings,
    Search,
    Plus,
    Check,
    Copy,
    Eye,
    EyeOff,
    Lock,
    Shield,
    File,
    Folder,
    Clipboard,
    Terminal,
    Monitor,
    Link,
    Activity,
    Bell,
    Refresh,
    Warning,
    Close,
    ArrowLeft,
    ChevronRight,
    ChevronDown,
    MoreH,
    MoreV,
    Grip,
    Power,
    Pause,
    Play,
    Trash,
    Upload,
    Download,
    Key,
    Server,
    Tablet,
    Cloud,
    Globe,
    Bolt,
    Radar,
    Code,
    Qr,
}

#[derive(Clone, Copy)]
enum Shape {
    Path(&'static str),
    Rect([f32; 4], f32),
    Circle(f32, f32, f32),
    Triangle([[f32; 2]; 3]),
}

impl Shape {
    fn native_path(self) -> Path {
        let c = Num::Const;
        match self {
            Self::Path(data) => svg_path(data),
            Self::Rect(rect, 0.0) => [PathOp::Rect(rect.map(c))].into(),
            Self::Rect(rect, radius) => [PathOp::RoundRect(rect.map(c), [c(radius); 4])].into(),
            Self::Circle(x, y, radius) => [
                PathOp::Arc {
                    x: c(x),
                    y: c(y),
                    radius: c(radius),
                    start: c(0.0),
                    end: c(TAU),
                    ccw: false,
                },
                PathOp::Close,
            ]
            .into(),
            Self::Triangle([[x1, y1], [x2, y2], [x3, y3]]) => [
                PathOp::MoveTo(c(x1), c(y1)),
                PathOp::LineTo(c(x2), c(y2)),
                PathOp::LineTo(c(x3), c(y3)),
                PathOp::Close,
            ]
            .into(),
        }
    }

    #[cfg(test)]
    fn write_svg(self, svg: &mut String) {
        let result = match self {
            Self::Path(data) => write!(svg, r#"<path d="{data}"/>"#),
            Self::Rect([x, y, w, h], 0.0) => {
                write!(svg, r#"<rect x="{x}" y="{y}" width="{w}" height="{h}"/>"#)
            }
            Self::Rect([x, y, w, h], radius) => write!(
                svg,
                r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}"/>"#
            ),
            Self::Circle(x, y, radius) => {
                write!(svg, r#"<circle cx="{x}" cy="{y}" r="{radius}"/>"#)
            }
            Self::Triangle([[x1, y1], [x2, y2], [x3, y3]]) => write!(
                svg,
                r#"<polygon points="{x1} {y1} {x2} {y2} {x3} {y3} {x1} {y1}"/>"#
            ),
        };
        result.expect("writing to a String cannot fail");
    }
}

fn artwork(icon: UiIcon) -> (f32, &'static [Shape]) {
    use Shape::*;

    match icon {
        UiIcon::Brand => (
            1.8,
            &[
                Rect([3.0, 9.5, 11.5, 11.5], 2.8),
                Path("M10 9.5V6a3 3 0 0 1 3-3h5a3 3 0 0 1 3 3v5a3 3 0 0 1-3 3h-3.5"),
            ],
        ),
        UiIcon::Devices => (
            1.75,
            &[
                Path("M14 17H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v3M7 21h6M10 17v4"),
                Rect([15.0, 10.0, 7.0, 11.0], 1.5),
                Path("M18.5 18.5h.01"),
            ],
        ),
        UiIcon::Desktop | UiIcon::Monitor => (
            1.8,
            &[Rect([2.0, 3.0, 20.0, 14.0], 2.0), Path("M8 21h8M12 17v4")],
        ),
        UiIcon::Laptop => (
            1.8,
            &[Path(
                "M20 16V7a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v9m16 0H4m16 0 1.28 2.55a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45L4 16",
            )],
        ),
        UiIcon::Mobile => (
            1.8,
            &[Rect([6.0, 2.0, 12.0, 20.0], 2.5), Path("M12 18h.01")],
        ),
        UiIcon::CrossScreen => (
            1.75,
            &[
                Rect([2.0, 5.0, 8.0, 12.0], 1.5),
                Rect([14.0, 5.0, 8.0, 12.0], 1.5),
                Path("M10 11h4m-1.5-1.5 1.5 1.5-1.5 1.5"),
            ],
        ),
        UiIcon::HostSliders => (
            1.75,
            &[
                Path("M4 6h4M12 6h8M4 12h10M18 12h2M4 18h6M14 18h6"),
                Circle(10.0, 6.0, 2.0),
                Circle(16.0, 12.0, 2.0),
                Circle(12.0, 18.0, 2.0),
            ],
        ),
        UiIcon::Network => (
            1.75,
            &[
                Rect([9.0, 2.0, 6.0, 6.0], 1.5),
                Rect([2.0, 16.0, 6.0, 6.0], 1.5),
                Rect([16.0, 16.0, 6.0, 6.0], 1.5),
                Path("M12 8v4M5 16v-2a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v2"),
            ],
        ),
        UiIcon::Mesh => (
            1.75,
            &[
                Circle(12.0, 4.5, 2.0),
                Circle(4.5, 13.0, 2.0),
                Circle(19.5, 13.0, 2.0),
                Circle(12.0, 19.5, 2.0),
                Path("M10.6 6.1 5.9 11.4M13.4 6.1 18.1 11.4M6.1 14.4 10.4 18.1M17.9 14.4 13.6 18.1M6.5 13h11"),
            ],
        ),
        UiIcon::Shield => (
            1.75,
            &[Path("M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z")],
        ),
        UiIcon::Settings => (
            1.75,
            &[
                Circle(12.0, 12.0, 3.0),
                Path(
                    "M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z",
                ),
            ],
        ),
        UiIcon::Search => (2.0, &[Circle(11.0, 11.0, 8.0), Path("m21 21-4.3-4.3")]),
        UiIcon::Plus => (2.0, &[Path("M12 5v14M5 12h14")]),
        UiIcon::Check => (2.0, &[Path("m5 12 4 4L19 6")]),
        UiIcon::Copy => (
            1.8,
            &[
                Rect([8.0, 8.0, 13.0, 13.0], 2.0),
                Path("M16 5V4a1 1 0 0 0-1-1H5a2 2 0 0 0-2 2v10a1 1 0 0 0 1 1h1"),
            ],
        ),
        UiIcon::Eye => (
            1.8,
            &[
                Path("M2 12s3.5-6 10-6 10 6 10 6-3.5 6-10 6-10-6-10-6Z"),
                Circle(12.0, 12.0, 2.5),
            ],
        ),
        UiIcon::EyeOff => (
            1.8,
            &[Path(
                "m3 3 18 18M7 7.3C3.7 9 2 12 2 12s3.5 6 10 6c1.6 0 3-.4 4.2-1M10 6.2c.6-.1 1.3-.2 2-.2 6.5 0 10 6 10 6s-.9 1.5-2.4 3M10.2 10.2a2.5 2.5 0 0 0 3.6 3.6",
            )],
        ),
        UiIcon::Lock => (
            1.9,
            &[
                Rect([3.0, 11.0, 18.0, 11.0], 2.0),
                Path("M7 11V7a5 5 0 0 1 10 0v4"),
            ],
        ),
        UiIcon::File => (
            1.8,
            &[Path(
                "M13 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V10Zm0 0v7h7M8 14h8m-8 3h6",
            )],
        ),
        UiIcon::Folder => (
            1.8,
            &[Path(
                "M3 19V6a2 2 0 0 1 2-2h4l3 3h7a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2Z",
            )],
        ),
        UiIcon::Clipboard => (
            1.9,
            &[
                Rect([8.0, 2.0, 8.0, 4.0], 1.0),
                Path("M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"),
            ],
        ),
        UiIcon::Terminal => (1.9, &[Path("m4 17 6-6-6-6m8 14h8")]),
        UiIcon::Link => (
            1.8,
            &[Path(
                "m10 13 4-4M9 15l-1 1a3.5 3.5 0 0 1-5-5l4-4a3.5 3.5 0 0 1 5 0m3 2 1-1a3.5 3.5 0 0 1 5 5l-4 4a3.5 3.5 0 0 1-5 0",
            )],
        ),
        UiIcon::Activity => (1.8, &[Path("M2 12h4l3-7 5 14 3-7h5")]),
        UiIcon::Bell => (
            1.8,
            &[Path(
                "M18 8A6 6 0 0 0 6 8c0 7-3 9-3 9h18s-3-2-3-9M13.73 21a2 2 0 0 1-3.46 0",
            )],
        ),
        UiIcon::Refresh => (
            1.8,
            &[Path(
                "M20 4v5h-5M4 20v-5h5m-4.3-5a7.5 7.5 0 0 1 12.8-4.5L20 9M4 15l2.5 3.5A7.5 7.5 0 0 0 19.3 14",
            )],
        ),
        UiIcon::Warning => (
            1.8,
            &[Path(
                "M10.4 4.6a1.8 1.8 0 0 1 3.2 0l7.8 13.5A1.9 1.9 0 0 1 19.8 21H4.2a1.9 1.9 0 0 1-1.6-2.9ZM12 9v4m0 4h.01",
            )],
        ),
        UiIcon::Close => (2.0, &[Path("m6 6 12 12M18 6 6 18")]),
        UiIcon::ChevronRight => (2.0, &[Path("m9 6 6 6-6 6")]),
        UiIcon::ChevronDown => (2.0, &[Path("m6 9 6 6 6-6")]),
        UiIcon::MoreH => (
            1.8,
            &[
                Circle(5.0, 12.0, 1.2),
                Circle(12.0, 12.0, 1.2),
                Circle(19.0, 12.0, 1.2),
            ],
        ),
        UiIcon::MoreV => (
            1.8,
            &[
                Circle(12.0, 5.0, 1.2),
                Circle(12.0, 12.0, 1.2),
                Circle(12.0, 19.0, 1.2),
            ],
        ),
        UiIcon::Grip => (
            1.75,
            &[
                Circle(9.0, 5.0, 1.0),
                Circle(15.0, 5.0, 1.0),
                Circle(9.0, 12.0, 1.0),
                Circle(15.0, 12.0, 1.0),
                Circle(9.0, 19.0, 1.0),
                Circle(15.0, 19.0, 1.0),
            ],
        ),
        UiIcon::Power => (1.8, &[Path("M12 3v9M7 6.5a8 8 0 1 0 10 0")]),
        UiIcon::Pause => (2.0, &[Path("M9 5v14M15 5v14")]),
        UiIcon::ArrowLeft => (1.9, &[Path("M19 12H5"), Path("M12 19l-7-7 7-7")]),
        UiIcon::Play => (2.0, &[Triangle([[6.0, 4.0], [20.0, 12.0], [6.0, 20.0]])]),
        UiIcon::Trash => (
            1.8,
            &[Path(
                "M3 6h18M9 6V3h6v3M5 6l1 13a2 2 0 0 0 2 2h8a2 2 0 0 0 2-2l1-13m-9 4v7m4-7v7",
            )],
        ),
        UiIcon::Upload => (
            1.9,
            &[Path(
                "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4m14-7-5-5-5 5m5-5v12",
            )],
        ),
        UiIcon::Download => (
            1.9,
            &[Path(
                "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4m14-5-5 5-5-5m5 5V3",
            )],
        ),
        UiIcon::Key => (
            1.8,
            &[
                Path("M20 5a5 5 0 0 0-8.3 5.2L3 19v2h4v-3h3v-3h2l2.3-2.3A5 5 0 0 0 20 5Z"),
                Path("M17 8h.01"),
            ],
        ),
        UiIcon::Server => (
            1.8,
            &[
                Rect([2.0, 3.0, 20.0, 7.0], 1.5),
                Rect([2.0, 14.0, 20.0, 7.0], 1.5),
                Path("M6 6.5h.01M6 17.5h.01"),
            ],
        ),
        UiIcon::Tablet => (
            1.8,
            &[Rect([4.0, 2.0, 16.0, 20.0], 2.5), Path("M12 18h.01")],
        ),
        UiIcon::Cloud => (
            1.8,
            &[Path("M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z")],
        ),
        UiIcon::Globe => (
            1.75,
            &[
                Circle(12.0, 12.0, 9.0),
                Path("M3 12h18M12 3a13.5 13.5 0 0 1 0 18M12 3a13.5 13.5 0 0 0 0 18"),
            ],
        ),
        UiIcon::Bolt => (1.8, &[Path("M13 2 4 14h7l-1 8 10-12h-7Z")]),
        UiIcon::Radar => (
            1.75,
            &[
                Circle(12.0, 12.0, 2.0),
                Path("M16.24 7.76a6 6 0 1 1-8.48 0M19.07 4.93a10 10 0 1 1-14.14 0M13.4 10.6 18.5 5.5"),
            ],
        ),
        UiIcon::Code => (1.8, &[Path("m8 8-4 4 4 4m8-8 4 4-4 4m-2.5-11-3 14")]),
        UiIcon::Qr => (
            1.9,
            &[
                Rect([3.0, 3.0, 7.0, 7.0], 0.0),
                Rect([14.0, 3.0, 7.0, 7.0], 0.0),
                Rect([3.0, 14.0, 7.0, 7.0], 0.0),
                Path("M14 14h3v3h-3zM20 14v3h-1M14 20h6"),
            ],
        ),
    }
}

/// Builds an outline SVG. Use `currentColor` to follow an enclosing control's
/// text color, including its hover state. `Qr` is a glyph, not a scannable code.
#[cfg(test)]
pub fn svg_markup(icon: UiIcon, stroke_hex: &str) -> String {
    let (width, artwork) = artwork(icon);
    let mut shapes = String::new();
    for &shape in artwork {
        shape.write_svg(&mut shapes);
    }
    let stroke = stroke_hex
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;");
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{stroke}" stroke-width="{width}" stroke-linecap="round" stroke-linejoin="round">{shapes}</svg>"#
    )
}

/// Draws a native outline icon with the given default stroke color.
pub fn icon_view(icon: UiIcon, size_px: f32, stroke: Color) -> CanvasView {
    canvas(icon_painter(icon, size_px, stroke))
        .size(px(size_px))
        .flex_shrink_0()
        .accessible(false)
}

/// Draws a native outline icon with an explicit stroke width on the 24-unit grid
/// (e.g. `1.55` for Windows 11 Fluent 2).
pub fn icon_view_with_stroke(
    icon: UiIcon,
    size_px: f32,
    stroke: Color,
    stroke_width: f32,
) -> CanvasView {
    canvas(icon_painter_with_stroke(
        icon,
        size_px,
        stroke,
        Some(stroke_width),
    ))
    .size(px(size_px))
    .flex_shrink_0()
    .accessible(false)
}

/// Convenience helper returning `AnyElement` for explicit-stroke icons (e.g. Win11 `1.55px`).
#[allow(dead_code)]
pub(crate) fn icon_with_stroke(kind: UiIcon, size: f32, color: Color, stroke: f32) -> AnyElement {
    icon_view_with_stroke(kind, size, color, stroke).into_element()
}

fn icon_painter(icon: UiIcon, size_px: f32, stroke: Color) -> Painter {
    icon_painter_with_stroke(icon, size_px, stroke, None)
}

fn icon_painter_with_stroke(
    icon: UiIcon,
    size_px: f32,
    stroke: Color,
    stroke_width: Option<f32>,
) -> Painter {
    let (default_width, shapes) = artwork(icon);
    let line_width = stroke_width
        .map(|w| w.clamp(0.5, 4.0))
        .unwrap_or_else(|| default_width.min(1.9));
    let scale = size_px / 24.0;
    // The canvas transform scales both the path and its stroke on Direct2D.
    let mut painter = Painter::new()
        .scale(scale, scale)
        .stroke_style_from_view(SvgPaint::Color(stroke))
        .line_width(line_width)
        .line_cap(LineCap::Round)
        .line_join(LineJoin::Round);
    for &shape in shapes {
        painter = painter.stroke_path(&shape.native_path());
    }
    painter
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::{
        PaintStyle,
        canvas::{CanvasOp, Paint},
        geometry::size,
    };

    #[test]
    fn every_icon_has_native_strokes_and_outline_svg() {
        use UiIcon::*;
        let icons: [UiIcon; 50] = [
            Brand,
            Devices,
            Laptop,
            Desktop,
            Mobile,
            CrossScreen,
            HostSliders,
            Network,
            Mesh,
            Settings,
            Search,
            Plus,
            Check,
            Copy,
            Eye,
            EyeOff,
            Lock,
            Shield,
            File,
            Folder,
            Clipboard,
            Terminal,
            Monitor,
            Link,
            Activity,
            Bell,
            Refresh,
            Warning,
            Close,
            ArrowLeft,
            ChevronRight,
            ChevronDown,
            MoreH,
            MoreV,
            Grip,
            Power,
            Pause,
            Play,
            Trash,
            Upload,
            Download,
            Key,
            Server,
            Tablet,
            Cloud,
            Globe,
            Bolt,
            Radar,
            Code,
            Qr,
        ];
        let stroke = Color::rgba(37, 99, 235, 255);
        let size_px = 18.0;
        let scale = Num::Const(size_px / 24.0);
        for icon in icons {
            let (_, shapes) = artwork(icon);
            let drawing = icon_painter(icon, size_px, stroke).finish().painted(
                &PaintStyle::default(),
                Color::BLACK,
                Color::TRANSPARENT,
                &[],
                size(px(size_px), px(size_px)),
            );
            let [
                CanvasOp::Scale(x, y),
                CanvasOp::StrokeStyle(Paint::Color(color)),
                CanvasOp::LineWidth(Num::Const(width)),
                CanvasOp::LineCap(LineCap::Round),
                CanvasOp::LineJoin(LineJoin::Round),
                strokes @ ..,
            ] = drawing.ops.as_slice()
            else {
                panic!("{icon:?}: unexpected painter commands {:?}", drawing.ops);
            };
            assert_eq!((*x, *y, *color), (scale, scale, stroke), "{icon:?}");
            assert!((1.75..=1.9).contains(width), "{icon:?}: {width}");
            assert!(!strokes.is_empty(), "{icon:?}");
            assert_eq!(strokes.len(), shapes.len(), "{icon:?}");
            for (op, shape) in strokes.iter().zip(shapes) {
                let CanvasOp::Stroke(Some(path)) = op else {
                    panic!("{icon:?}: expected a native path stroke, got {op:?}");
                };
                assert!(
                    path.iter()
                        .any(|op| !matches!(op, PathOp::MoveTo(..) | PathOp::Close)),
                    "{icon:?}: no drawable path segments"
                );
                if let Shape::Path(data) = shape {
                    // The pinned parser returns a valid prefix on error. A
                    // final absolute move proves it reached the end of data.
                    let parsed = svg_path(&format!("{data} M123 456"));
                    let end = PathOp::MoveTo(Num::Const(123.0), Num::Const(456.0));
                    assert_eq!(parsed.split_last(), Some((&end, path.as_ref())), "{icon:?}");
                }
            }

            let svg = svg_markup(icon, "#2563eb");
            assert!(
                svg.starts_with(r#"<svg xmlns="http://www.w3.org/2000/svg" "#),
                "{icon:?}: {svg}"
            );
            assert!(svg.ends_with("</svg>"), "{icon:?}: {svg}");
            assert!(svg.contains(r#"viewBox="0 0 24 24""#), "{icon:?}: {svg}");
            assert!(svg.contains(r#"fill="none""#), "{icon:?}: {svg}");
            assert!(svg.contains(r##"stroke="#2563eb""##), "{icon:?}: {svg}");
            assert!(svg.contains(r#"stroke-linecap="round" stroke-linejoin="round""#));
            assert_eq!(svg.matches("/>").count(), shapes.len(), "{icon:?}: {svg}");
        }
    }

    #[test]
    fn native_stroke_can_follow_the_control_color() {
        let drawing = icon_painter(UiIcon::Close, 18.0, Color::BLACK).finish();
        let current = Color::rgba(82, 96, 109, 255);
        let mut paint = PaintStyle::default();
        paint.stroke = Some(SvgPaint::CurrentColor);
        let resolved = drawing.painted(
            &paint,
            current,
            Color::TRANSPARENT,
            &[],
            size(px(18.0), px(18.0)),
        );
        assert_eq!(
            resolved.ops[1],
            CanvasOp::StrokeStyle(Paint::Color(current))
        );
    }

    #[test]
    fn stroke_can_inherit_the_control_color_and_cannot_add_markup() {
        assert!(svg_markup(UiIcon::Plus, "currentColor").contains(r#"stroke="currentColor""#));
        let svg = svg_markup(UiIcon::Plus, r#""/><svg"#);
        assert_eq!(svg.matches("<svg").count(), 1);
        assert!(svg.contains(r#"stroke="&quot;/>&lt;svg""#));
    }

    #[test]
    fn formerly_colliding_icons_have_distinct_artwork_and_custom_stroke_applies() {
        assert_ne!(
            svg_markup(UiIcon::Network, "#000"),
            svg_markup(UiIcon::Shield, "#000")
        );
        assert_ne!(
            svg_markup(UiIcon::Devices, "#000"),
            svg_markup(UiIcon::Monitor, "#000")
        );
        assert_ne!(
            svg_markup(UiIcon::Network, "#000"),
            svg_markup(UiIcon::Mesh, "#000")
        );

        let drawing = icon_painter_with_stroke(
            UiIcon::Brand,
            16.0,
            Color::BLACK,
            Some(FLUENT_ICON_STROKE),
        )
        .finish()
        .painted(
            &PaintStyle::default(),
            Color::BLACK,
            Color::TRANSPARENT,
            &[],
            size(px(16.0), px(16.0)),
        );
        assert_eq!(
            drawing.ops[2],
            CanvasOp::LineWidth(Num::Const(FLUENT_ICON_STROKE))
        );
    }
}
