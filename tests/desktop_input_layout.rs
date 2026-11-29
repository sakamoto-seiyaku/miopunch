use miopunch_native_probe::desktop_input::{Arrangement, Edge, Placement, Point, Rect};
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
