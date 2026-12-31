// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! The cloud page stays one scroll surface. Measure actual row positions
//! after layout so account cards, text wrapping and display scaling are reflected.
use super::*;
use crate::components::{Button, ButtonVariant};
use gpui::{Pixels, canvas, point, px};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

const SECTIONS: [&str; 8] = [
    "adp.accounts",
    "adp.overview",
    "adp.sync_group",
    "adp.apps",
    "adp.background",
    "adp.storage",
    "adp.navigation",
    "adp.access",
];
#[derive(Default)]
pub(super) struct Anchors {
    top: RefCell<HashMap<&'static str, Pixels>>,
    target: Cell<Option<&'static str>>,
}
impl State {
    pub(in crate::workspace::settings_panel) fn jump(&self, key: &'static str) {
        self.anchors.target.set(Some(key));
    }
}
pub(in crate::workspace::settings_panel) fn anchored(
    key: &'static str,
    content: AnyElement,
    p: &Page<'_>,
) -> AnyElement {
    // The first reply inserts account cards above most targets. Keep the
    // jump pending until the first layout with those cards (or an error).
    let loading = p.panel.drive.busy && p.panel.drive.status.is_null();
    let anchors = Rc::clone(&p.panel.drive.anchors);
    let scroll = p.panel.scroll.clone();
    let offset = scroll.offset().y;
    div()
        .id(key)
        .debug_selector(move || format!("setting-{key}"))
        .relative()
        .w_full()
        .child(content)
        .child(
            canvas(
                move |bounds, window, _| {
                    let top = bounds.top() - scroll.bounds().top() - offset;
                    anchors.top.borrow_mut().insert(key, top);
                    if !loading && anchors.target.get() == Some(key) {
                        anchors.target.set(None);
                        let y = (top - theme::s_8()).clamp(px(0.), scroll.max_offset().y);
                        scroll.set_offset(point(px(0.), -y));
                        window.on_next_frame(|window, _| window.refresh());
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
        .into_any_element()
}
impl SettingsPanel {
    #[cfg(windows)]
    pub(in crate::workspace) fn reached_cloud_group(&self, key: &str) -> bool {
        self.drive.anchors.target.get().is_none() && self.active_cloud_group() == key
    }
    fn active_cloud_group(&self) -> &'static str {
        let y = -self.scroll.offset().y;
        let end = self.scroll.max_offset().y;
        if end > px(0.) && end - y < px(1.) {
            return "adp.access";
        }
        let points = self.drive.anchors.top.borrow();
        SECTIONS
            .into_iter()
            .rev()
            .filter(|key| *key != "adp.apps" || self.drive.supports_apps())
            .find(|key| points.get(key).is_some_and(|at| *at <= y + theme::s_16()))
            .unwrap_or(SECTIONS[0])
    }
    pub(in crate::workspace::settings_panel) fn cloud_shortcuts(
        &self,
        cx: &Context<Self>,
    ) -> AnyElement {
        let active = self.active_cloud_group();
        let mut links = div()
            .w_full()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(theme::s_4());
        for key in SECTIONS {
            if key == "adp.apps" && !self.drive.supports_apps() {
                continue;
            }
            let id = format!("jump-{key}");
            let choice = Button::new(gpui::SharedString::from(id.clone()), t!(key).into_owned())
                .selector(id)
                .variant(ButtonVariant::Subtle)
                .key_stop()
                .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                    panel.drive.jump(key);
                    panel.dropdown = None;
                    cx.notify();
                }))
                .into_div()
                .when(key == active, |e| {
                    e.bg(theme::signal_wash()).text_color(theme::signal())
                });
            links = links.child(choice);
        }
        let mut body = div()
            .w_full()
            .max_w(super::super::page_max_w())
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .child(links);
        if self.drive.error || !self.drive.speed.message.is_empty() {
            let msg = if self.drive.error {
                &self.drive.message
            } else {
                &self.drive.speed.message
            };
            body = body.child(
                div()
                    .text_size(theme::fs_12())
                    .text_color(if self.drive.error || self.drive.speed.error {
                        theme::danger()
                    } else {
                        theme::text_muted()
                    })
                    .child(msg.clone()),
            );
        }
        div()
            .id("cloud-shortcuts")
            .debug_selector(|| "cloud-shortcuts".to_owned())
            .flex_none()
            .flex()
            .justify_center()
            .w_full()
            .px(theme::s_32())
            .pt(theme::s_12())
            .pb(theme::s_8())
            .border_b_1()
            .border_color(theme::line())
            .child(body)
            .into_any_element()
    }
}
