// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! A directory's logical size is not a Drive quota. Keep this optional
//! result separate from the frequently refreshed transfer snapshot.
use super::{
    Action, Context, Duration, Panel, Value, button, bytes, div, heading, hint, json, row, text,
    work,
};
use gpui::prelude::*;
use std::time::Instant;
#[derive(Default)]
pub(super) struct Usage {
    task: Option<work::Work>,
    stamp: Value,
    started: Option<Instant>,
    data: Value,
    failure: String,
}
impl Panel {
    pub(super) fn refresh_usage(&mut self, manual: bool, cx: &mut Context<Self>) {
        let Some(file) = self
            .data
            .selected
            .as_ref()
            .filter(|n| n["dir"] == true && !n["index_activity"].is_null())
        else {
            self.usage = Usage::default();
            return;
        };
        if self.data.usage["capabilities"]["directory_usage_v1"] != 1 || cfg!(test) {
            return;
        }
        let stamp = &file["index_activity"];
        // Coalesce bursts of committed writes. A busy lookup finishes before
        // the next one starts and is cancelled on navigation.
        if self.usage.task.is_some()
            || (!manual
                && (self.usage.stamp == *stamp
                    || self
                        .usage
                        .started
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(2))))
        {
            return;
        }
        let args = json!({"path":file["path"]});
        self.usage.stamp = stamp.clone();
        self.usage.failure.clear();
        self.usage.started = Some(Instant::now());
        self.usage.task = Some(work::run(
            cx,
            move |cancel| work::request("directory.usage", &args, cancel, Duration::from_secs(30)),
            |p, r, _| {
                p.usage.task = None;
                match r {
                    Ok(result)
                        if p.data
                            .selected
                            .as_ref()
                            .is_some_and(|n| n["id"] == result["id"]) =>
                    {
                        p.usage.data = result;
                    }
                    Ok(_) => p.usage = Usage::default(),
                    Err(e) => p.usage.failure = e.to_string(),
                }
            },
        ));
        cx.notify();
    }
    pub(super) fn folder_totals(&self, cx: &Context<Self>) -> gpui::Div {
        let data = &self.usage.data;
        let mut bar = row().child(heading(t!("adp.folder_usage")));
        if !data.is_null() {
            bar = bar.child(heading(bytes(data, "size")));
        }
        bar = bar.child(div().flex_1());
        if self.usage.task.is_some() {
            bar = bar.child(hint(t!("adp.estimating")));
        } else {
            bar = bar.child(button(
                "folder-refresh".into(),
                t!("adp.refresh"),
                Action::FolderUsage,
                cx,
            ));
        }
        let mut body = div().child(bar);
        if !self.usage.failure.is_empty() {
            body = body.child(hint(&self.usage.failure).text_color(super::theme::danger()));
        }
        if !data.is_null() {
            let mut owners = row();
            for owner in data["accounts"].as_array().map_or(&[][..], Vec::as_slice) {
                let name = if text(owner, "account").is_empty() {
                    t!("adp.unassigned").into_owned()
                } else {
                    owner["label"]
                        .as_str()
                        .unwrap_or_else(|| text(owner, "account"))
                        .to_owned()
                };
                owners = owners.child(hint(format!("{name}  {}", bytes(owner, "bytes"))));
            }
            body = body
                .child(hint(format!(
                    "{} {}   ·   {} {}   ·   {} {}   ·   {} {}",
                    t!("adp.files"),
                    data["files"],
                    t!("adp.subfolders"),
                    data["folders"],
                    t!("adp.cloud_docs"),
                    data["documents"],
                    t!("adp.drive_links"),
                    data["shortcuts"]
                )))
                .child(owners)
                .child(
                    row()
                        .child(hint(format!(
                            "{}  {}",
                            t!("adp.local_index"),
                            text(data, "as_of")
                        )))
                        .when(self.data.usage["online"] != true, |e| {
                            e.child(hint(t!("adp.off")))
                        })
                        .when(data["syncing"] == true, |e| {
                            e.child(hint(t!("adp.in_progress")))
                        })
                        .when(data["incomplete"] == true, |e| {
                            e.child(hint(t!("adp.partial_index")))
                        }),
                );
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adp::panel::Memory;
    use gpui::{px, size};

    #[gpui::test]
    fn directory_summary_follows_the_selected_folder(cx: &mut gpui::TestAppContext) {
        let (panel,cx)=cx.add_window_view(|win,cx|{
            let mut p=Panel::new(Memory::default(),win,cx);
            p.data.usage=json!({"mounted":true,"volume":"W:\\","capabilities":{"duplicate_report_v1":1,"directory_usage_v1":1,"local_holders_v1":1,"transfer_center":1}});
            p
        });
        cx.simulate_resize(size(px(1050.), px(950.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("folder-root").is_some());
        panel.update(cx, |p, cx| {
            p.pos.path = Some(r"W:\dir".into());
            p.data.selected = Some(json!({"dir":true,"index_activity":["test",7]}));
            p.usage.data = json!({"size":15,"accounts":[{"account":"","bytes":15}]});
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("folder-refresh").is_some());
        #[cfg(windows)]
        assert!(cx.debug_bounds("holders").is_some());
        panel.update(cx, |p, cx| {
            p.data.selected = Some(json!({"dir":false,"mime":"text/plain"}));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("folder-refresh").is_none());
    }
}
