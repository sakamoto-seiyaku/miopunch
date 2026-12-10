//! The Cross-Screen workbench for the `跨屏` rail route.

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use nsh_core::Color;
use nsh_core::prelude::*;

#[cfg(any(windows, test, not(feature = "host-runtime")))]
use crate::ui_kit::{RADIUS_SM, UiPalette, tab_button};
use crate::{Ui, clipboard};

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
    clipboard::panel(ui)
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

    let mut tabs = view()
        .flex_row()
        .role(AccessibilityRole::Tablist)
        .self_start()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(RADIUS_SM + 1.0))
        .bg(p.bg_subtle);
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

    view()
        .w_full()
        .flex_col()
        .gap(px(14.0))
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .child(
                    text("跨屏")
                        .text_size(px(18.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text_1),
                )
                .child(tabs),
        )
        .child(
            when(input_active, move || ui.desktop_input.render(ui))
                .otherwise(move || clipboard::panel(ui)),
        )
        .into_element()
}
