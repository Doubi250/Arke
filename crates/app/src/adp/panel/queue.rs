// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Server-side filtering and stable pages; GPUI creates just the visible rows.
use super::controller::FilterKind;
use super::dashboard::{badge, line, number, quiet, rates};
use super::*;
use crate::assets::Icon;
use gpui::{SharedString, uniform_list};
use std::ops::Range;

fn eta_label(seconds: u64) -> String {
    format!(
        "{}  {:02}:{:02}:{:02}",
        t!("adp.eta"),
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}
pub(super) fn row_height() -> gpui::Pixels {
    theme::scaled_px(72.)
}
fn chip(
    id: String,
    label: impl Into<String>,
    selected: bool,
    route: Route,
    cx: &Context<Panel>,
) -> impl IntoElement {
    Button::new(SharedString::from(id.clone()), label.into())
        .selector(id)
        .variant(ButtonVariant::Subtle)
        .key_stop()
        .on_click(cx.listener(move |p, _: &ClickEvent, w, cx| {
            p.navigate(route.clone(), w, cx);
        }))
        .into_div()
        .when(selected, |d| {
            d.bg(theme::signal_wash()).text_color(theme::signal())
        })
}
fn retryable(v: &Value) -> bool {
    matches!(text(v, "state"), "blocked" | "failed" | "retry")
}
fn task_id(item: &Value) -> Value {
    json!({"id":item["id"],"generation":item["generation"],"kind":item["kind"],"batch":item["batch"]})
}
fn title(item: &Value) -> String {
    if item["group"] == true {
        format!(
            "{}   ·   {} / {}    ·    {} {}",
            text(item, "title"),
            number(item, "completed"),
            number(item, "total"),
            t!("adp.matches"),
            number(item, "matched")
        )
    } else {
        text(item, "path").to_owned()
    }
}
fn progress(item: &Value) -> String {
    if item["known"] != true {
        return String::new();
    }
    let size = number(item, "size");
    let sent = number(item, "sent");
    if size == 0 {
        return format_size(sent);
    }
    let percent = sent.saturating_mul(100) / size;
    format!("{} / {}   {percent}%", format_size(sent), format_size(size))
}
impl Panel {
    fn retry(&self, mut args: Value) -> Action {
        args["operation"] = json!(super::super::operation_id());
        args["pool"] = self.data.usage["pool"].clone();
        Action::Rpc("transfer.retryItems", args)
    }
    fn member(&self, alias: &str) -> String {
        self.data.usage["accounts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| text(a, "alias") == alias)
            .and_then(|a| a["display_alias"].as_str())
            .unwrap_or(alias)
            .to_string()
    }
    fn filters(&self, cx: &Context<Self>) -> gpui::Div {
        let q = &self.pos.query;
        let alias = if q.account.is_empty() {
            t!("adp.accounts").into_owned()
        } else {
            self.member(&q.account)
        };
        let kind = match q.direction.as_str() {
            "upload" => t!("adp.sending"),
            "download" => t!("adp.receiving"),
            "metadata" => t!("adp.metadata"),
            _ => t!("adp.direction"),
        };
        let mut filter = row();
        if q.batch.is_empty() {
            filter = filter
                .child(chip(
                    "queue-grouped".into(),
                    t!("adp.grouped"),
                    !q.flat,
                    Route::Grouping(false),
                    cx,
                ))
                .child(chip(
                    "queue-flat".into(),
                    t!("adp.flat"),
                    q.flat,
                    Route::Grouping(true),
                    cx,
                ))
                .child(div().w(gpui::px(1.)).h(theme::s_16()).bg(theme::line()));
        }
        let filters = [
            ("", t!("adp.all")),
            ("active", t!("adp.in_progress")),
            ("queued", t!("adp.queued")),
            ("failed", t!("adp.failed")),
            ("conflict", t!("adp.conflicts")),
        ];
        for (status, label) in filters {
            filter = filter.child(chip(
                format!("queue-status-{status}"),
                label,
                q.status == status,
                Route::Status(status.into()),
                cx,
            ));
        }
        filter = filter
            .child(quiet(
                "queue-account",
                alias,
                Icon::KfUser,
                Action::Go(Route::Filter(FilterKind::Member)),
                cx,
            ))
            .child(quiet(
                "queue-direction",
                kind,
                Icon::ArrowRight,
                Action::Go(Route::Filter(FilterKind::Direction)),
                cx,
            ));
        if !self.bindings().is_empty() || !q.binding.is_empty() {
            let title = self
                .bindings()
                .iter()
                .find(|row| row["id"] == q.binding)
                .map_or_else(
                    || t!("adp.apps").into_owned(),
                    |row| text(row, "cloud").to_string(),
                );
            filter = filter.child(quiet(
                "queue-folders",
                title,
                Icon::Cloud,
                Action::Go(Route::Filter(FilterKind::Folder)),
                cx,
            ));
        }
        if !q.direction.is_empty()
            || !q.binding.is_empty()
            || !q.text.is_empty()
            || !q.account.is_empty()
            || !q.status.is_empty()
        {
            filter = filter.child(quiet(
                "queue-clear",
                t!("adp.clear"),
                Icon::Close,
                Action::Go(Route::Clear),
                cx,
            ));
        }
        let mut controls = div().flex().flex_col().gap(theme::s_4()).child(filter);
        if let Some(kind) = self.filter {
            controls = controls.child(self.filter_choices(kind, cx));
        }
        controls
    }
    fn filter_choices(&self, kind: FilterKind, cx: &Context<Self>) -> gpui::Div {
        let q = &self.pos.query;
        let mut options = row();
        match kind {
            FilterKind::Folder => {
                options = options.child(chip(
                    "folder-all".into(),
                    t!("adp.app_show_all"),
                    q.binding.is_empty(),
                    Route::Folder(String::new()),
                    cx,
                ));
                for folder in self.bindings() {
                    let id = text(folder, "id");
                    options = options.child(chip(
                        format!("folder-{id}"),
                        text(folder, "cloud").to_string(),
                        q.binding == id,
                        Route::Folder(id.into()),
                        cx,
                    ));
                }
            }
            FilterKind::Member => {
                options = options.child(chip(
                    "member-all".into(),
                    t!("adp.all"),
                    q.account.is_empty(),
                    Route::Account(String::new()),
                    cx,
                ));
                for account in self.data.usage["accounts"].as_array().into_iter().flatten() {
                    let id = text(account, "alias");
                    options = options.child(chip(
                        format!("member-{id}"),
                        self.member(id),
                        q.account == id,
                        Route::Account(id.into()),
                        cx,
                    ));
                }
            }
            FilterKind::Direction => {
                for (id, label) in [
                    ("", t!("adp.all")),
                    ("upload", t!("adp.sending")),
                    ("download", t!("adp.receiving")),
                    ("metadata", t!("adp.metadata")),
                ] {
                    options = options.child(chip(
                        format!("direction-{id}"),
                        label,
                        q.direction == id,
                        Route::Direction(id.into()),
                        cx,
                    ));
                }
            }
        }
        options
    }
    fn pager(&self, cx: &Context<Self>) -> gpui::Div {
        let page = &self.data.page;
        let start = number(page, "offset");
        let total = number(page, "total");
        let end = start + self.data.items.len() as u64;
        let step = if self.pos.view == View::Issues {
            20
        } else {
            100
        };
        let mut controls = row();
        if !self.selected.is_empty() {
            let label = format!("{} ({})", t!("adp.retry"), self.selected.len());
            let items = self.selected.values().map(task_id).collect::<Vec<_>>();
            controls = controls.child(button(
                "retry-selected".into(),
                label,
                self.retry(json!({"items":items})),
                cx,
            ));
        }
        if start > 0 {
            let cursor = json!({"offset":start.saturating_sub(step),"revision":page["revision"]});
            controls = controls.child(quiet(
                "queue-prev",
                t!("adp.prev"),
                Icon::ArrowLeft,
                Action::Go(Route::Page(cursor)),
                cx,
            ));
        }
        if total > 0 {
            controls = controls.child(hint(format!("{}–{end} / {total}", start + 1)));
        }
        if !page["next"].is_null() {
            controls = controls.child(quiet(
                "queue-next",
                t!("adp.next"),
                Icon::ArrowRight,
                Action::Go(Route::Page(page["next"].clone())),
                cx,
            ));
        }
        controls
    }
    fn phase(&self, item: &Value) -> String {
        let summary = &self.data.summary;
        if item["group"] == true && number(item, "failed") + number(item, "conflicts") > 0 {
            return format!(
                "{} {}  ·  {} {}",
                t!("adp.failed"),
                number(item, "failed"),
                t!("adp.conflicts"),
                number(item, "conflicts")
            );
        }
        if item["state"] == "conflict" || item["state"] == "done" || retryable(item) {
            return state_name(text(item, "state"));
        }
        if summary["online"] != true {
            return t!("adp.wait_online").into_owned();
        }
        if item["active"] == true {
            if item["known"] == true && number(item, "size") > 0 && item["sent"] == item["size"] {
                return t!("adp.checking").into_owned();
            }
            return t!("adp.in_progress").into_owned();
        }
        if item["kind"] != "pin" && summary["policy"]["paused"] == true {
            return t!("adp.paused").into_owned();
        }
        t!("adp.queued").into_owned()
    }
    fn task_label(&self, item: &Value) -> String {
        let kind = match text(item, "kind") {
            "pin" => t!("adp.manual_pin"),
            "refill" => t!("adp.refill"),
            _ if item["direction"] == "metadata" => t!("adp.metadata"),
            _ => t!("adp.sending"),
        };
        let mut parts = vec![
            kind.into_owned(),
            self.member(text(item, "account")),
            progress(item),
        ];
        if item["active"] == true {
            parts.push(rates(item));
        }
        if self.data.summary["online"] == true
            && (item["kind"] == "pin" || self.data.summary["policy"]["paused"] != true)
            && item["active"] == true
            && item["known"] == true
            && number(item, "sent") < number(item, "size")
            && number(item, "failed") + number(item, "conflicts") == 0
        {
            parts.push(
                item["eta"]
                    .as_u64()
                    .map_or_else(|| t!("adp.estimating").into_owned(), eta_label),
            );
        }
        parts.retain(|s| !s.is_empty());
        parts.join("    ·    ")
    }
    fn primary(&self, item: &Value, cx: &Context<Self>) -> AnyElement {
        let id = text(item, "id");
        if item["state"] == "conflict" {
            button(
                format!("conflict.resolve-{id}"),
                t!("adp.both"),
                Action::Rpc("conflict.resolve", json!({"id":id})),
                cx,
            )
        } else if retryable(item) {
            button(
                format!("retry-{id}"),
                t!("adp.retry"),
                self.retry(json!({"items":[task_id(item)]})),
                cx,
            )
        } else if item["kind"] == "account" || item["kind"] == "mount" {
            let section = if item["kind"] == "account" {
                "cloud-members"
            } else {
                "cloud-status"
            };
            quiet(
                format!("issue-settings-{id}"),
                t!("adp.settings"),
                Icon::Settings,
                Action::Go(Route::Settings(section)),
                cx,
            )
        } else {
            quiet(
                format!("locate-{id}"),
                t!("adp.locate"),
                Icon::Search,
                Action::Go(Route::Reveal(PathBuf::from(text(item, "path")))),
                cx,
            )
        }
    }
    fn task(&self, item: &Value, cx: &Context<Self>) -> AnyElement {
        let key = text(item, "key");
        let group = item["group"] == true;
        let name = title(item);
        let warn = retryable(item) || item["state"] == "conflict" || number(item, "failed") > 0;
        let phase = self.phase(item);
        let detail = self.task_label(item);
        let mut content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(theme::s_4())
            .child(
                div()
                    .truncate()
                    .font_weight(theme::FW_STRONG)
                    .child(name.clone()),
            )
            .child(hint(detail.clone()).truncate());
        if item["known"] == true
            && number(item, "size") > 0
            && (group || item["active"] == true || number(item, "sent") > 0)
        {
            let ratio = number(item, "sent") as f32 / number(item, "size") as f32;
            content = content.child(
                div()
                    .w_full()
                    .h(theme::s_4())
                    .rounded(theme::r_4())
                    .bg(theme::line())
                    .child(
                        div()
                            .h_full()
                            .rounded(theme::r_4())
                            .w(relative(ratio))
                            .bg(theme::signal()),
                    ),
            );
        }
        let mut entry = div()
            .id(SharedString::from(format!("task-{key}")))
            .w_full()
            .h(row_height())
            .flex()
            .items_center()
            .gap(theme::s_8())
            .px(theme::s_8())
            .border_b_1()
            .border_color(theme::line())
            .tooltip(crate::workspace::tooltip(format!("{name}\n{detail}")))
            .child(content)
            .child(badge(phase, warn));
        if group {
            if number(item, "failed") > 0 {
                entry = entry.child(button(
                    format!("retry-batch-{key}"),
                    t!("adp.retry"),
                    self.retry(json!({"batch":item["batch"]})),
                    cx,
                ));
            }
            entry = entry.child(quiet(
                format!("batch-{key}"),
                t!("adp.expand"),
                Icon::ChevronRight,
                Action::Go(Route::Batch(key.into())),
                cx,
            ));
        } else {
            if retryable(item) {
                let label = if self.selected.contains_key(key) {
                    t!("adp.deselect")
                } else {
                    t!("adp.select")
                };
                entry = entry.child(quiet(
                    format!("choose-{key}"),
                    label,
                    Icon::Plus,
                    Action::Go(Route::Select(item.clone())),
                    cx,
                ));
            }
            entry = entry.child(self.primary(item, cx)).child(quiet(
                format!("details-{key}"),
                t!("adp.details"),
                Icon::More,
                Action::Go(Route::Inspect(item.clone())),
                cx,
            ));
        }
        entry.into_any_element()
    }
    pub(super) fn queue(&self, cx: &Context<Self>) -> gpui::Div {
        let s = &self.data.summary;
        let main = row()
            .child(badge(self.sync_status(), false))
            .child(hint(rates(&s["background"])))
            .child(hint(format!(
                "{}  ↓ {}/s",
                t!("adp.manual_pin"),
                bytes(&s["manual"], "down_bps")
            )))
            .child(div().flex_1())
            .child(self.sync_control(cx))
            .child(quiet(
                "queue-limits",
                t!("adp.bandwidth"),
                Icon::Settings,
                Action::Go(Route::Settings("cloud-bandwidth")),
                cx,
            ));
        let mut content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(theme::s_8())
            .child(main)
            .child(self.filters(cx));
        if self.data.items.is_empty() {
            content = content.child(div().flex_1().flex().items_center().justify_center().child(
                hint(if self.data.page.is_null() {
                    t!("adp.working")
                } else {
                    t!("adp.empty")
                }),
            ));
        } else {
            let list = uniform_list(
                "transfer-list",
                self.data.items.len(),
                cx.processor(|p, range: Range<usize>, _, cx| {
                    range
                        .filter_map(|i| p.data.items.get(i).map(|v| p.task(v, cx)))
                        .collect::<Vec<_>>()
                }),
            )
            .track_scroll(&self.pos.list)
            .flex_1();
            content = content.child(
                div()
                    .min_h(theme::scaled_px(150.))
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(list),
            );
        }
        content
            .child(self.pager(cx).flex_none())
            .child(self.activity_view(cx).flex_none())
    }
    pub(super) fn issues(&self, cx: &Context<Self>) -> gpui::Div {
        let mut pane = div().flex().flex_col().gap(theme::s_8());
        if self.data.items.is_empty() {
            return pane.child(hint(t!("adp.empty")));
        }
        for item in &self.data.items {
            let id = text(item, "issue");
            let label = if text(item, "path").is_empty() {
                self.member(text(item, "account"))
            } else {
                text(item, "path").to_owned()
            };
            let state = if item["kind"] == "mount" {
                t!("adp.unmounted").into_owned()
            } else {
                state_name(text(item, "state"))
            };
            pane = pane.child(card(
                row()
                    .child(line(label, Icon::CloudError))
                    .child(badge(state, true))
                    .when(item["seen"] != true, |d| {
                        d.child(badge(t!("adp.unseen"), false))
                    })
                    .child(div().flex_1())
                    .child(quiet(
                        format!("issue-{id}"),
                        t!("adp.details"),
                        Icon::ChevronRight,
                        Action::Go(Route::Inspect(item.clone())),
                        cx,
                    )),
            ));
        }
        pane.child(self.pager(cx))
    }
    pub(super) fn details(&self, item: &Value, cx: &Context<Self>) -> gpui::Div {
        let Some(item) = self.data.items.iter().find(|i| {
            if item["issue"].is_null() {
                i["key"] == item["key"]
            } else {
                i["issue"] == item["issue"]
            }
        }) else {
            return card(div().child(hint(t!("adp.no_longer_listed"))));
        };
        let path = text(item, "path");
        let mut tools = row().child(self.primary(item, cx));
        if !path.is_empty() {
            if retryable(item) || item["state"] == "conflict" {
                tools = tools.child(quiet(
                    "task-locate",
                    t!("adp.locate"),
                    Icon::Search,
                    Action::Go(Route::Reveal(path.into())),
                    cx,
                ));
            }
            tools = tools.child(quiet(
                "task-tools",
                t!("adp.file_actions"),
                Icon::Cloud,
                Action::Go(Route::File(path.into())),
                cx,
            ));
        }
        card(
            div()
                .child(heading(if path.is_empty() {
                    self.member(text(item, "account"))
                } else {
                    path.to_owned()
                }))
                .child(hint(state_name(text(item, "state"))))
                .when(item["issue"].is_null(), |d| {
                    d.child(hint(self.task_label(item)))
                })
                .child(div().child(text(item, "message").to_string()))
                .child(tools),
        )
    }
}
