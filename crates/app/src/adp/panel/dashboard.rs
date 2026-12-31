// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;
use crate::assets::Icon;
use gpui::{KeyDownEvent, SharedString, svg};

pub(super) fn number(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or_default()
}
pub(super) fn rates(v: &Value) -> String {
    format!("↑ {}/s    ↓ {}/s", bytes(v, "up_bps"), bytes(v, "down_bps"))
}
pub(super) fn quiet(
    id: impl Into<String>,
    label: impl Into<String>,
    icon: Icon,
    action: Action,
    cx: &Context<Panel>,
) -> AnyElement {
    let id = id.into();
    Button::new(SharedString::from(id.clone()), label.into())
        .selector(id)
        .variant(ButtonVariant::Quiet)
        .icon(icon)
        .key_stop()
        .on_click(cx.listener(move |p, _: &ClickEvent, w, cx| p.act(action.clone(), w, cx)))
        .into_any_element()
}
pub(super) fn badge(label: impl Into<String>, warning: bool) -> gpui::Div {
    let color = if warning {
        theme::danger()
    } else {
        theme::signal()
    };
    div()
        .flex_none()
        .px(theme::s_8())
        .py(theme::s_2())
        .rounded(theme::r_4())
        .text_size(theme::fs_12())
        .text_color(color)
        .bg(theme::blend(theme::paper(), color, 0.10))
        .child(label.into())
}
pub(super) fn line(title: impl Into<String>, icon: Icon) -> gpui::Div {
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(theme::s_8())
        .child(
            svg()
                .path(icon.path())
                .flex_none()
                .size(theme::icon())
                .text_color(theme::signal()),
        )
        .child(heading(title.into()).truncate())
}
impl Panel {
    fn header(&self, cx: &Context<Self>) -> gpui::Div {
        let v = &self.data.usage;
        let mounted = v["mounted"] == true;
        let online = v["online"] == true;
        let title = if v.is_null() {
            t!("adp.center").into_owned()
        } else {
            format!(
                "{}   {}",
                v["settings"]["volume_name"]
                    .as_str()
                    .unwrap_or("Google Drive"),
                text(v, "volume").trim_end_matches('\\')
            )
        };
        let status = if self.fetch.stale {
            t!("adp.unreachable")
        } else if v.is_null() {
            t!("adp.working")
        } else if !mounted {
            t!("adp.unmounted")
        } else if online {
            t!("adp.connected")
        } else {
            t!("adp.off")
        };
        let mut top = row()
            .child(
                svg()
                    .path(Icon::Cloud.path())
                    .size(theme::s_24())
                    .text_color(theme::signal()),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(theme::FW_STRONG)
                    .text_size(theme::fs_20())
                    .child(title),
            )
            .child(badge(status, !online || !mounted || self.fetch.stale))
            .child(div().flex_1());
        if !v.is_null() && !self.fetch.stale {
            let label = if online {
                t!("adp.offline")
            } else {
                t!("adp.online")
            };
            top = top
                .child(quiet(
                    "sync",
                    t!("adp.sync"),
                    Icon::Refresh,
                    Action::Rpc("pool.refresh", Value::Null),
                    cx,
                ))
                .child(quiet(
                    "offline",
                    label,
                    Icon::CloudLocal,
                    Action::Rpc("pool.online", json!({"online":!online})),
                    cx,
                ));
        }
        top = top.child(quiet(
            "cloud-settings",
            t!("adp.settings"),
            Icon::Settings,
            Action::Go(Route::Settings("cloud-members")),
            cx,
        ));
        self.capacity_header(top)
    }
    fn capacity_header(&self, top: gpui::Div) -> gpui::Div {
        let v = &self.data.usage;
        let mut header = div().flex().flex_col().gap(theme::s_8()).child(top);
        if !v.is_null() {
            let summary = if self.data.summary.is_null() {
                v
            } else {
                &self.data.summary
            };
            let title = format!(
                "{} {}  /  {}",
                t!("adp.free"),
                bytes(v, "available"),
                bytes(v, "capacity")
            );
            let detail = format!(
                "{} {} B   /   {} B",
                t!("adp.available"),
                number(v, "available"),
                number(v, "capacity")
            );
            header = header.child(
                row()
                    .child(
                        heading(title)
                            .id("capacity")
                            .tooltip(crate::workspace::tooltip(detail)),
                    )
                    .child(hint(format!(
                        " ·  {} {}    ·    {} {}    ·    {} {}",
                        t!("adp.largest"),
                        bytes(v, "largest"),
                        t!("adp.pending"),
                        number(summary, "pending"),
                        t!("adp.conflicts"),
                        number(summary, "conflicts")
                    ))),
            );
        }
        header
    }

    fn tabs(&self, cx: &Context<Self>) -> gpui::Div {
        let mut tabs = row()
            .border_b_1()
            .border_color(theme::line())
            .pb(theme::s_8());
        if !self.back.is_empty() || self.inspecting.is_some() {
            tabs = tabs.child(quiet(
                "center-back",
                t!("adp.back"),
                Icon::ArrowLeft,
                Action::Go(Route::Back),
                cx,
            ));
        }
        for (id, v, icon) in [
            ("overview", View::Files, Icon::KfHome),
            ("transfers", View::Transfers, Icon::CloudSyncing),
            ("issues", View::Issues, Icon::CloudError),
            ("trash", View::Trash, Icon::Trash),
            ("snapshots", View::Snapshots, Icon::History),
        ] {
            if v == View::Issues && !self.data.supported() {
                continue;
            }
            let count = number(&self.data.summary, "issues");
            let label = if v == View::Issues && count > 0 {
                format!("{}  {count}", v.name())
            } else if v == View::Files && self.pos.path.is_some() {
                t!("adp.file_actions").into_owned()
            } else {
                v.name()
            };
            let id = format!("cloud-tab-{id}");
            let current = v == self.pos.view;
            let control = Button::new(SharedString::from(id.clone()), label)
                .selector(id)
                .icon(icon)
                .variant(ButtonVariant::Quiet)
                .key_stop()
                .on_click(cx.listener(move |p, _: &ClickEvent, w, cx| p.act(Action::Tab(v), w, cx)))
                .into_div()
                .when(current, |d| {
                    d.bg(theme::signal_wash()).text_color(theme::signal())
                });
            tabs = tabs.child(control);
        }
        if self.pos.view == View::Files && self.data.usage["capabilities"]["content_search_v1"] == 1
        {
            tabs = tabs.child(quiet(
                "content-toggle",
                if self.content.is_some() {
                    t!("adp.collapse")
                } else {
                    t!("adp.content_search")
                },
                Icon::Search,
                Action::Content(content::Command::Toggle),
                cx,
            ));
        }
        if self.pos.view == View::Versions {
            tabs = tabs.child(heading(View::Versions.name()));
        }
        tabs.child(div().flex_1()).child(quiet(
            "refresh",
            t!("adp.refresh"),
            Icon::Refresh,
            Action::Load,
            cx,
        ))
    }

    pub(super) fn sync_control(&self, cx: &Context<Self>) -> AnyElement {
        let policy = &self.data.summary["policy"];
        let paused = policy["paused"] == true;
        let label = if paused {
            t!("adp.resume_bg")
        } else {
            t!("adp.pause_bg")
        };
        let args =
            json!({"pool":self.data.usage["pool"],"revision":policy["revision"],"paused":!paused});
        quiet(
            "background-toggle",
            label,
            if paused { Icon::PlayBadge } else { Icon::Pause },
            Action::Rpc("transfer.control", args),
            cx,
        )
    }
    pub(super) fn sync_status(&self) -> String {
        let s = &self.data.summary;
        if s["online"] != true {
            return t!("adp.off").into_owned();
        }
        if s["pausing"] == true {
            return t!("adp.pausing").into_owned();
        }
        if s["policy"]["paused"] == true {
            return t!("adp.paused").into_owned();
        }
        if number(&s["background"], "active") > 0 {
            return t!("adp.in_progress").into_owned();
        }
        if number(s, "writes") + number(s, "refill") > 0 {
            return t!("adp.queued").into_owned();
        }
        t!("adp.idle").into_owned()
    }
    fn overview(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let stats = &self.data.summary;
        let issues = number(stats, "issues");
        let mut body = div().flex().flex_col().gap(theme::s_12());
        if let Some(search) = self.content.as_ref()
            && self.data.usage["capabilities"]["content_search_v1"] == 1
        {
            body = body.child(self.content_card(search, window, cx));
        }
        if self.pos.path.is_some() {
            return body.child(self.accounts(window, cx));
        }
        if issues > 0 {
            body = body.child(
                row()
                    .rounded(theme::r_8())
                    .p(theme::s_12())
                    .bg(theme::blend(theme::paper(), theme::danger(), 0.08))
                    .child(line(
                        format!("{}  {issues}", t!("adp.issues")),
                        Icon::CloudError,
                    ))
                    .child(hint(format!(
                        "{} {}   ·   {} {}",
                        t!("adp.unseen"),
                        number(stats, "unseen"),
                        t!("adp.failed"),
                        number(stats, "failed")
                    )))
                    .child(div().flex_1())
                    .child(button(
                        "review-issues".into(),
                        t!("adp.review"),
                        Action::Tab(View::Issues),
                        cx,
                    )),
            );
        }
        if !stats.is_null() {
            let main = row()
                .child(line(t!("adp.background"), Icon::CloudSyncing))
                .child(badge(self.sync_status(), false))
                .child(hint(rates(&stats["background"])))
                .child(div().flex_1())
                .child(self.sync_control(cx))
                .child(quiet(
                    "limits",
                    t!("adp.bandwidth"),
                    Icon::Settings,
                    Action::Go(Route::Settings("cloud-bandwidth")),
                    cx,
                ));
            let manual = row()
                .child(line(t!("adp.manual_pin"), Icon::CloudPinned))
                .child(hint(format!(
                    "{} {}    ·    ↓ {}/s",
                    t!("adp.pending"),
                    number(stats, "pins"),
                    bytes(&stats["manual"], "down_bps")
                )))
                .child(div().flex_1())
                .child(quiet(
                    "open-queue",
                    t!("adp.transfers"),
                    Icon::ChevronRight,
                    Action::Tab(View::Transfers),
                    cx,
                ));
            body = body.child(card(
                div()
                    .child(main)
                    .child(manual)
                    .child(self.activity_view(cx)),
            ));
        }
        if self.data.usage["capabilities"]["duplicate_report_v1"] == 1 {
            body = body.child(card(self.duplicate_report(cx)));
        }
        body = self.application_overview(body, cx);
        body = body.child(
            row()
                .child(heading(t!("adp.accounts")))
                .child(div().flex_1())
                .child(quiet(
                    "cloud-accounts",
                    t!("adp.settings"),
                    Icon::Settings,
                    Action::Go(Route::Settings("cloud-members")),
                    cx,
                )),
        );
        body.child(self.accounts(window, cx))
            .child(Self::shortcuts(cx))
    }
    fn application_overview(&self, mut body: gpui::Div, cx: &Context<Self>) -> gpui::Div {
        if !self.bindings().is_empty() {
            body = body.child(
                row()
                    .child(heading(t!("adp.apps")))
                    .child(div().flex_1())
                    .child(quiet(
                        "cloud-apps",
                        t!("adp.settings"),
                        Icon::Settings,
                        Action::Go(Route::Settings("cloud-applications")),
                        cx,
                    )),
            );
            let mut folders = div();
            for b in self.bindings() {
                let id = text(b, "id");
                let status = &b["status"];
                let phase = if b["paused"] == true {
                    "paused"
                } else {
                    text(status, "phase")
                };
                let label = if phase.is_empty() {
                    t!("adp.queued").into_owned()
                } else {
                    crate::adp::binding_phase(phase)
                };
                let mut info = format!("{} {}", t!("adp.pending"), number(status, "pending"));
                if b["mode"] == "hana" {
                    use std::fmt::Write as _;
                    let _ = write!(
                        info,
                        "  ·  {} {}  ·  {}",
                        t!("adp.app_history"),
                        number(status, "versions"),
                        bytes(status, "bytes")
                    );
                }
                folders = folders.child(
                    row()
                        .child(line(text(b, "cloud"), Icon::Cloud))
                        .child(badge(label, status["blocked"] == true))
                        .child(hint(info))
                        .child(div().flex_1())
                        .child(quiet(
                            format!("app-transfers-{id}"),
                            t!("adp.app_filter"),
                            Icon::ChevronRight,
                            Action::Go(Route::Folder(id.to_owned())),
                            cx,
                        )),
                );
            }
            body = body.child(card(folders));
        }
        body
    }
    pub(super) fn bindings(&self) -> &[Value] {
        self.data.summary["bindings"]
            .as_array()
            .map_or(&[], Vec::as_slice)
    }
    fn shortcuts(cx: &Context<Self>) -> gpui::Div {
        row()
            .child(quiet(
                "pool-starred",
                t!("adp.starred"),
                Icon::Pin,
                Action::Go(Route::Search("starred:")),
                cx,
            ))
            .child(quiet(
                "pool-recent",
                t!("adp.recent"),
                Icon::History,
                Action::Go(Route::Search("recent:")),
                cx,
            ))
            .child(quiet(
                "pool-offline",
                t!("adp.pinned"),
                Icon::CloudPinned,
                Action::Go(Route::Search("offline:")),
                cx,
            ))
    }

    pub(super) fn activity_view(&self, cx: &Context<Self>) -> gpui::Div {
        let stats = &self.data.summary["foreground"];
        let expanded = self.activity.is_some();
        let button_label = if expanded {
            t!("adp.collapse")
        } else {
            t!("adp.details")
        };
        let bar = row()
            .child(line(t!("adp.foreground"), Icon::Drive))
            .child(hint(format!(
                "{}    ·    {}",
                number(stats, "active"),
                rates(stats)
            )))
            .child(div().flex_1())
            .child(quiet(
                "activity-toggle",
                button_label,
                Icon::ViewList,
                Action::Go(Route::Activity),
                cx,
            ));
        let mut pane = div().flex().flex_col().gap(theme::s_4()).child(bar);
        if !expanded {
            return pane;
        }
        let list = &self.data.activity;
        for item in list["items"].as_array().into_iter().flatten() {
            let path = text(item, "path");
            let local = number(item, "up_bytes") == 0 && number(item, "down_bytes") == 0;
            let label = if local {
                t!("adp.local_io")
            } else if item["write"] == true {
                t!("adp.sending")
            } else {
                t!("adp.receiving")
            };
            pane = pane.child(
                row()
                    .child(badge(label, false))
                    .child(div().min_w_0().flex_1().truncate().child(path.to_string()))
                    .child(hint(rates(item))),
            );
        }
        let start = number(list, "offset");
        let total = number(list, "total");
        if total == 0 {
            pane = pane.child(hint(t!("adp.idle")));
        }
        if total > 6 {
            pane = pane.child(
                row()
                    .when(start > 0, |d| {
                        d.child(quiet(
                            "act-prev",
                            t!("adp.prev"),
                            Icon::ArrowLeft,
                            Action::Go(Route::ActivityPage(start.saturating_sub(6))),
                            cx,
                        ))
                    })
                    .when(start + 6 < total, |d| {
                        d.child(quiet(
                            "act-next",
                            t!("adp.next"),
                            Icon::ArrowRight,
                            Action::Go(Route::ActivityPage(start + 6)),
                            cx,
                        ))
                    }),
            );
        }
        pane
    }
    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &e.keystroke.modifiers;
        match e.keystroke.key.as_str() {
            "escape" => {
                self.navigate(Route::Back, window, cx);
                cx.stop_propagation();
            }
            "tab" if !(m.control || m.alt || m.platform) => {
                if m.shift {
                    crate::keynav::prev(window, cx);
                } else {
                    crate::keynav::next(window, cx);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}
impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::keynav::set_view(Some(self.pos.scroll.clone()));
        let size = window.viewport_size();
        let compact = size.height < theme::scaled_px(585.) || size.width < theme::scaled_px(1040.);
        let mut content = div()
            .id("drive-center")
            .key_context("CloudPage")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .size_full()
            .flex()
            .flex_col()
            .gap(if compact { theme::s_4() } else { theme::s_12() })
            .ui_font()
            .text_size(theme::fs_14())
            .p(if compact { theme::s_8() } else { theme::s_20() })
            .overflow_y_scroll()
            .text_color(theme::text())
            .when(!compact || self.pos.view == View::Files, |d| {
                d.child(self.header(cx).flex_none())
            })
            .child(self.tabs(cx));
        if !self.notice.is_empty() {
            content = content.child(
                div()
                    .text_size(theme::fs_13())
                    .text_color(if self.failed {
                        theme::danger()
                    } else {
                        theme::text_muted()
                    })
                    .max_h(theme::h_bar())
                    .overflow_hidden()
                    .child(self.notice.clone()),
            );
        }
        if !self.fetch.stale && !self.data.supported() && !self.data.usage.is_null() {
            content = content.child(hint(t!("adp.legacy")));
        }
        let body = if self.fetch.stale {
            card(
                div().child(heading(t!("adp.unreachable"))).child(
                    row()
                        .child(button(
                            "cloud-reconnect".into(),
                            t!("adp.retry"),
                            Action::Load,
                            cx,
                        ))
                        .child(button(
                            "cloud-repair".into(),
                            t!("adp.settings"),
                            Action::Go(Route::Settings("cloud-status")),
                            cx,
                        )),
                ),
            )
            .into_any_element()
        } else if self.data.usage.is_null() {
            hint(t!("adp.working")).into_any_element()
        } else if self.pos.view == View::Transfers
            && self.data.supported()
            && self.inspecting.is_none()
        {
            self.queue(cx).into_any_element()
        } else {
            let body = if let Some(item) = &self.inspecting {
                self.details(item, cx)
            } else if self.pos.view == View::Files {
                self.overview(window, cx)
            } else if self.pos.view == View::Issues {
                self.issues(cx)
            } else {
                self.records(cx)
            };
            div()
                .id("pool-body")
                .min_h(theme::scaled_px(168.))
                .flex_1()
                .overflow_y_scroll()
                .track_scroll(&self.pos.scroll)
                .child(body)
                .into_any_element()
        };
        content.child(body).child(
            div()
                .id("winfsp")
                .text_size(theme::fs_12())
                .text_color(theme::text_subtle())
                .cursor_pointer()
                .truncate()
                .on_click(|_, _, cx| cx.open_url(WINFSP))
                .child(format!("{ATTRIBUTION}   ·   {WINFSP}")),
        )
    }
}
