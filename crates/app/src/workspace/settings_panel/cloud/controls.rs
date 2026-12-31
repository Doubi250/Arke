// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;

pub(super) fn sub_row(title: Label, control: AnyElement) -> AnyElement {
    card(None, title.into_owned(), None, control)
}

pub(super) fn field(input: &Entity<TextInput>, p: &Page<'_>, cx: &App) -> AnyElement {
    editor(input, p, cx, 212.)
}

pub(super) fn editor(input: &Entity<TextInput>, p: &Page<'_>, cx: &App, width: f32) -> AnyElement {
    crate::components::field_frame(input.focus_handle(cx).is_focused(p.window))
        .w(theme::scaled_px(width))
        .max_w_full()
        .child(input.clone())
        .into_any_element()
}

pub(super) fn button(
    id: &'static str,
    label: Label,
    cx: &Cx<'_>,
    run: impl Fn(&mut SettingsPanel, &mut Window, &mut Cx<'_>) + 'static,
) -> AnyElement {
    crate::components::Button::new(id, label.into_owned())
        .in_row()
        .key_stop()
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| run(this, window, cx)))
        .into_any_element()
}

pub(super) fn line(items: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(theme::s_8())
        .children(items)
        .into_any_element()
}

pub(super) fn stack(items: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(theme::s_4())
        .children(items)
        .into_any_element()
}

pub(super) fn toggle(key: &'static str, p: &Page<'_>, cx: &Cx<'_>) -> AnyElement {
    let on = p.panel.drive.cfg()[key] == true;
    let panel = cx.entity().downgrade();
    needs(
        p.panel.drive.available(),
        crate::components::Switch::new(key, on)
            .key_stop()
            .on_toggle(move |_, _, cx| {
                let _ = panel.update(cx, |this, cx| this.patch_drive(json!({(key):!on}), cx));
            })
            .into_any_element(),
    )
}

pub(super) fn select<T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(T, Label)],
    current: T,
    p: &Page<'_>,
    cx: &Cx<'_>,
    run: impl Fn(T, &mut SettingsPanel, &mut Cx<'_>) + Clone + 'static,
) -> AnyElement {
    let panel = cx.entity().downgrade();
    choice_with(
        id,
        options,
        current,
        move |v, cx| {
            let _ = panel.update(cx, |this, cx| run(v, this, cx));
        },
        None,
        p.ui,
    )
}

pub(super) fn setting(
    key: &'static str,
    options: &[(&'static str, Label)],
    p: &Page<'_>,
    cx: &Cx<'_>,
) -> AnyElement {
    let d = &p.panel.drive;
    let cur = options
        .iter()
        .find(|(k, _)| d.cfg()[key] == *k)
        .map_or(options[0].0, |o| o.0);
    needs(
        d.available(),
        select(key, options, cur, p, cx, move |v, this, cx| {
            this.patch_drive(json!({(key):v}), cx);
        }),
    )
}
