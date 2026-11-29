use std::path::PathBuf;

use nsh_core::{element, file_dialog::OpenDialog, prelude::*};

pub(super) fn button(
    label: &'static str,
    dialog: OpenDialog,
    app_owner: Owner,
    selected: impl Fn(PathBuf) + Copy + 'static,
    failed: impl Fn(String) + Copy + 'static,
) -> AnyElement {
    crate::control(label, move || {
        // A snapshot update can replace the button while its dialog is open.
        let dialog = dialog.clone();
        app_owner.run(|| {
            spawn(async move {
                match element::pick_paths(dialog).await {
                    Ok(Some(paths)) if paths.len() == 1 => {
                        selected(paths.into_iter().next().expect("selected file"));
                    }
                    Ok(None) => (),
                    Ok(Some(_)) => failed("请只选择一项。".into()),
                    Err(error) => failed(error),
                }
            });
        });
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountItem, Points, ROOT_ID, Size,
        time::Clock,
    };
    use std::time::{Duration, SystemTime};

    const REFRESH_PERIOD: Duration = Duration::from_secs(2);

    #[component]
    fn ShareScreen() -> impl IntoElement {
        let app_owner = Owner::current();
        let snapshot = signal(0);
        let picked = signal(None::<PathBuf>);
        element::set_interval(REFRESH_PERIOD, move || snapshot.update(|value| *value += 1));
        view()
            .child(dynamic(move || {
                view()
                    .child(text(format!("refresh {}", snapshot.get())))
                    .child(button(
                        "选择文件…",
                        OpenDialog::files(),
                        app_owner,
                        move |path| picked.set(Some(path)),
                        |error| panic!("file dialog failed: {error}"),
                    ))
            }))
            .child(text(move || {
                picked
                    .get()
                    .map_or_else(String::new, |path| path.display().to_string())
            }))
    }

    #[test]
    fn selected_path_reaches_share_screen_after_refreshes() {
        let clock = Clock::manual(SystemTime::UNIX_EPOCH);
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, Size::new(Points(420.0), Points(680.0)));
        core.set_environment(Environment {
            file_requests: true,
            ..Default::default()
        });
        core.mount_root(&element::Root::of::<ShareScreen>());
        let initial = core.commit().expect("share screen mounted");
        let picker = initial
            .items
            .into_iter()
            .find_map(|item| match item {
                MountItem::Events { id, events } if events.contains(EventKind::Press) => Some(id),
                _ => None,
            })
            .expect("file picker control");
        assert!(core.component_event(picker, EventKind::Press, &EventPayload::None));
        core.run_component_tasks();
        let request = core
            .commit()
            .expect("system file dialog opened")
            .items
            .into_iter()
            .find_map(|item| match item {
                MountItem::Command {
                    id: ROOT_ID,
                    command: Command::FileRequest { id, request },
                } if *request
                    == nsh_core::file_dialog::FileRequest::OpenDialog(OpenDialog::files()) =>
                {
                    Some(id)
                }
                _ => None,
            })
            .expect("single-file dialog request");
        for expected in ["refresh 1", "refresh 2"] {
            clock.advance_to(clock.now() + REFRESH_PERIOD);
            core.run_component_tasks();
            assert!(
                core.commit()
                    .expect("share screen refreshed")
                    .items
                    .iter()
                    .any(|item| {
                        matches!(item, MountItem::Text { text, .. } if text.text == expected)
                    })
            );
        }
        let path = std::env::temp_dir().join("报价单.pdf");
        assert!(core.component_event(
            ROOT_ID,
            EventKind::FileRequest,
            &EventPayload::file_answer(request, vec![path.clone()])
        ));
        core.run_component_tasks();
        let selected = path.to_string_lossy();
        assert!(
            core.commit()
                .is_some_and(|batch| batch.items.iter().any(|item| {
                    matches!(item, MountItem::Text { text, .. } if text.text == selected)
                })),
            "selection returned by the system dialog must reach the refreshed screen"
        );
    }
}
