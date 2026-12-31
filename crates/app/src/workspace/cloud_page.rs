// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! One Drive management tab per workspace, with the same tab, keyboard and
//! navigation ownership as the other native pages.
#[cfg(windows)]
pub(crate) mod benchmark;

use gpui::{AnyElement, App, Context, Entity, FocusHandle, Subscription, Window, div, prelude::*};
use std::path::PathBuf;

use super::Workspace;
use crate::adp::panel::{CenterEvent, Panel, View};
use crate::assets::Icon;
use crate::page_filter::FilterPage;
use crate::theme;

pub(super) struct CloudPage {
    pub(super) owner: super::pages::Owner,
    pub(super) focus: FocusHandle,
    view: Entity<Panel>,
    _events: Subscription,
}

impl Workspace {
    #[cfg(all(windows, feature = "drive-preview"))]
    pub(crate) fn preview_drive(
        &mut self,
        key: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match key {
            "overview" => self.open_cloud(None, View::Files, window, cx),
            "queue" => self.open_cloud(None, View::Transfers, window, cx),
            "issues" => self.open_cloud(None, View::Issues, window, cx),
            _ => self.cloud_settings_at(key, window, cx),
        }
    }
    pub(super) fn cloud_open(&self) -> bool {
        self.pages
            .cloud
            .as_ref()
            .is_some_and(|p| self.shows(&p.owner))
    }
    pub(super) fn cloud_tab(&self) -> Option<usize> {
        self.pages
            .cloud
            .as_ref()
            .and_then(|p| self.tab_of(&p.owner))
    }
    pub(super) fn cloud_filter_page<'a>(&'a self, cx: &'a App) -> Option<&'a dyn FilterPage> {
        let p = self.pages.cloud.as_ref().filter(|p| self.shows(&p.owner))?;
        Some(p.view.read(cx))
    }
    pub(crate) fn open_cloud(
        &mut self,
        path: Option<PathBuf>,
        view: View,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.pages.cloud.as_ref().map(|p| p.owner.clone());
        if self.go_to_page(existing.as_ref(), window, cx) {
            if let Some(page) = &self.pages.cloud {
                page.view
                    .update(cx, |panel, cx| panel.enter(path, view, window, cx));
                window.focus(&page.focus, cx);
            }
        } else {
            self.open_page_tab(window, cx);
            self.show_cloud(path, view, window, cx);
        }
    }
    pub(super) fn show_cloud(
        &mut self,
        path: Option<PathBuf>,
        view: View,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let memory = self.pages.cloud_memory.clone();
        let panel = cx.new(|cx| Panel::new(memory, window, cx));
        let events = cx.subscribe_in(&panel, window, Self::on_cloud_event);
        let focus = panel.read(cx).focus.clone();
        window.focus(&focus, cx);
        let owner = self.owner_here(true, cx);
        panel.update(cx, |p, cx| p.enter(path, view, window, cx));
        self.pages.cloud = Some(CloudPage {
            owner,
            view: panel,
            focus,
            _events: events,
        });
        cx.notify();
    }
    fn on_cloud_event(
        &mut self,
        _: &Entity<Panel>,
        event: &CenterEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CenterEvent::Close => {
                if let Some(p) = self.pages.cloud.take() {
                    self.dismiss_page(&p.owner, window, cx);
                }
            }
            CenterEvent::Settings(target) => self.cloud_settings_at(target, window, cx),
            CenterEvent::Reveal(path) => {
                if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
                    self.open_child_tab(self.active, dir.to_path_buf(), true, window, cx);
                    self.active_view().update(cx, |v, cx| {
                        v.select_in_folder(
                            dir,
                            vec![name.to_string_lossy().into_owned().into()],
                            cx,
                        )
                    });
                }
            }
            CenterEvent::Search(query) => {
                self.open_child_tab(self.active, self.current_dir(cx), true, window, cx);
                self.search_computer((*query).into(), window, cx);
            }
        }
    }
    pub(super) fn cloud_follow_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = &self.pages.cloud else {
            return;
        };
        if !self.owner_alive(&page.owner, cx) {
            self.pages.cloud = None;
            return;
        }
        let shown = self.shows(&page.owner);
        if shown != page.view.read(cx).visible {
            page.view
                .update(cx, |p, cx| p.visibility(shown, window, cx));
        }
    }
    pub(super) fn render_cloud_page(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let page = self.pages.cloud.as_ref().filter(|p| self.shows(&p.owner))?;
        let search = page.view.read(cx).search_box();
        let in_title = Self::tabs_in_title(cx);
        let search_row = search
            .clone()
            .filter(|_| in_title)
            .map(|s| crate::explorer::page_search_row(s.into_any_element(), None, cx));
        let top = (!in_title).then(|| {
            let middle = Self::page_title_middle(
                t!("adp.center").into_owned(),
                Icon::Cloud,
                search.map(IntoElement::into_any_element),
                ["cloud-drag", "cloud-drag-end"],
                &cx.entity().downgrade(),
                window,
                cx,
            );
            div()
                .h(theme::h_bar())
                .flex_none()
                .flex()
                .items_center()
                .gap(theme::s_2())
                .pr(theme::s_8())
                .children(Self::page_lead(cx))
                .children(middle)
                .children(self.page_caption(window, cx))
        });
        Some(
            div()
                .id("cloud-page")
                .debug_selector(|| "cloud-page".to_owned())
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .children(top)
                .children(self.tab_strip_under_bar(window, cx))
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .mr(theme::paper_gap())
                        .mb(theme::paper_gap())
                        .rounded(theme::r_paper())
                        .bg(theme::paper())
                        .shadow(theme::elev_2())
                        .overflow_hidden()
                        .children(search_row)
                        .child(div().flex().flex_1().min_h_0().child(page.view.clone())),
                )
                .into_any_element(),
        )
    }
}
