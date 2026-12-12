//! The Cross-Screen workbench for the `跨屏` rail route.

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use nsh_core::Color;
use nsh_core::prelude::*;

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use crate::ui_kit::tab_button;
use crate::{
    Ui, clipboard,
    ui_kit::{self, UiPalette},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CrossTab {
    #[cfg(any(windows, test, not(feature = "host-runtime")))]
    Input,
    Clipboard,
}

impl Default for CrossTab {
    fn default() -> Self {
        #[cfg(any(windows, test, not(feature = "host-runtime")))]
        return Self::Input;
        #[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
        Self::Clipboard
    }
}

#[cfg(not(any(windows, test, not(feature = "host-runtime"))))]
pub(crate) fn render(ui: Ui, _: Signal<CrossTab>) -> AnyElement {
    cross_page(ui, None, clipboard::panel(ui), UiPalette::light())
}

/// Render inside the shell's scrolling content. The shell owns the tab signal
/// and the single diagnostic strip, including its `复制诊断摘要` action.
#[cfg(any(windows, test, not(feature = "host-runtime")))]
pub(crate) fn render(ui: Ui, active_tab: Signal<CrossTab>) -> AnyElement {
    let p = UiPalette::light();
    let input_active = computed(move || active_tab.get() == CrossTab::Input);
    effect(move || {
        if input_active.get() {
            ui.state
                .with_untracked(|state| ui.desktop_input.open(ui, state));
        }
    });

    let mut tabs = ui_kit::segmented_bar(p).role(AccessibilityRole::Tablist);
    for (tab, label) in [
        (CrossTab::Input, "键鼠共享"),
        (CrossTab::Clipboard, "剪贴板"),
    ] {
        let selected = move || active_tab.get() == tab;
        tabs = tabs.child(
            tab_button(label, false, None, move || active_tab.set(tab), p)
                .selected(selected)
                .bg(move || {
                    if selected() {
                        p.bg_card
                    } else {
                        Color::TRANSPARENT
                    }
                })
                .text_color(move || if selected() { p.accent } else { p.text_2 }),
        );
    }

    let body = when(input_active, move || ui.desktop_input.render(ui))
        .otherwise(move || clipboard::panel(ui))
        .into_element();
    cross_page(ui, Some(tabs), body, p)
}

fn cross_page(ui: Ui, seg: Option<View>, body: AnyElement, p: UiPalette) -> AnyElement {
    view()
        .w_full()
        .flex_col()
        .gap(px(14.0))
        .child(
            ui_kit::page_header(
                "跨屏",
                Some("局域网与私有网多设备无缝协作".to_owned()),
                seg,
                p,
            )
            .sticky()
            .top(px(0.0))
            .mt(px(-18.0))
            .mx(move || {
                px(if ui.devices_home.width.get() < 780.0 {
                    -14.0
                } else {
                    -28.0
                })
            }),
        )
        // Grow across the viewport; let the shell measure the full height of the tab.
        .child(
            view()
                .flex_row()
                .child(view().flex_1().min_h(px(0.0)).child(body)),
        )
        .into_element()
}
