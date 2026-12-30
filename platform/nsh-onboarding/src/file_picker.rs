use std::path::PathBuf;

use nsh_core::{file_dialog::FileDialog, prelude::*};

#[derive(Clone, Copy)]
enum PickerKind {
    Files,
    Folders,
}

#[derive(Clone)]
pub(super) struct PickerRequest {
    dialog: FileDialog,
    kind: PickerKind,
    multiple: bool,
}

impl PickerRequest {
    pub(super) fn files() -> Self {
        Self {
            dialog: FileDialog::new(),
            kind: PickerKind::Files,
            multiple: false,
        }
    }

    pub(super) fn folders() -> Self {
        Self {
            dialog: FileDialog::new(),
            kind: PickerKind::Folders,
            multiple: false,
        }
    }

    pub(super) fn multiple(mut self, multiple: bool) -> Self {
        self.multiple = multiple;
        self
    }

    pub(super) fn title(mut self, title: impl Into<String>) -> Self {
        self.dialog = self.dialog.title(title);
        self
    }
}

pub(super) fn button(
    label: &'static str,
    request: PickerRequest,
    app_owner: Owner,
    selected: impl Fn(Vec<PathBuf>) + Clone + 'static,
    failed: impl Fn(String) + Clone + 'static,
) -> AnyElement {
    crate::shares::file_control(label, move || {
        // A snapshot update can replace the button while its dialog is open.
        app_owner.run(|| {
            let request = request.clone();
            let selected = selected.clone();
            let failed = failed.clone();
            spawn(async move {
                let outcome = match (request.kind, request.multiple) {
                    (PickerKind::Files, true) => request.dialog.open_files().await,
                    (PickerKind::Files, false) => request
                        .dialog
                        .open_file()
                        .await
                        .map(|path| path.into_iter().collect()),
                    (PickerKind::Folders, true) => request.dialog.open_folders().await,
                    (PickerKind::Folders, false) => request
                        .dialog
                        .open_folder()
                        .await
                        .map(|path| path.into_iter().collect()),
                };
                match outcome {
                    Ok(paths) if !paths.is_empty() => selected(paths),
                    Ok(_) => (),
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
        element, file_dialog::OpenDialogKind, time::Clock,
    };
    use std::time::{Duration, SystemTime};

    const REFRESH_PERIOD: Duration = Duration::from_secs(2);

    #[component]
    fn ShareScreen() -> impl IntoElement {
        let app_owner = Owner::current();
        let snapshot = signal(0);
        let picked = signal(Vec::<PathBuf>::new());
        element::set_interval(REFRESH_PERIOD, move || snapshot.update(|value| *value += 1));
        view()
            .child(dynamic(move || {
                view()
                    .child(text(format!("refresh {}", snapshot.get())))
                    .child(button(
                        "选择文件…",
                        PickerRequest::files().multiple(true),
                        app_owner,
                        move |paths| picked.set(paths),
                        |error| panic!("file dialog failed: {error}"),
                    ))
            }))
            .child(text(move || {
                picked
                    .get()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            }))
    }

    #[test]
    fn selected_paths_reach_share_screen_after_refreshes() {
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
                } if matches!(
                    request.as_ref(),
                    nsh_core::file_dialog::FileRequest::OpenDialog(dialog)
                        if dialog.kind == OpenDialogKind::Files && dialog.multiple
                ) =>
                {
                    Some(id)
                }
                _ => None,
            })
            .expect("multi-file dialog request");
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
        let base = std::env::temp_dir();
        let paths = vec![
            base.join("empty.txt"),
            base.join("报价单 1.pdf"),
            base.join("first").join("同名.txt"),
            base.join("second").join("同名.txt"),
            base.join("last.txt"),
        ];
        assert!(core.component_event(
            ROOT_ID,
            EventKind::FileRequest,
            &EventPayload::file_answer(request, paths.clone())
        ));
        core.run_component_tasks();
        let selected = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            core.commit()
                .is_some_and(|batch| batch.items.iter().any(|item| {
                    matches!(item, MountItem::Text { text, .. } if text.text == selected)
                })),
            "selection returned by the system dialog must reach the refreshed screen"
        );
    }
}
