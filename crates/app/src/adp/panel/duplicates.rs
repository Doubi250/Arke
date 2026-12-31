// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;
use dashboard::number;
use std::sync::atomic::Ordering;

#[derive(Clone)]
pub(super) enum Command {
    Start,
    Close,
    Page(Option<u64>, u64),
    Locate(u64, u64),
}
struct Lease(String);
impl Drop for Lease {
    fn drop(&mut self) {
        let id = std::mem::take(&mut self.0);
        crate::explorer::spawn_thread("cloud-release-report", move || {
            // Closing the window is best effort. The service also expires reports.
            let _ = manage("duplicate.cancel", &json!({"report":id}), QUICK);
        });
    }
}
#[derive(Default)]
pub(super) struct Report {
    task: Option<work::Work>,
    lease: Option<Lease>,
    page: Value,
    error: String,
}
const LIMIT: u64 = 12;
fn page(
    id: &str,
    group: Option<u64>,
    offset: u64,
    cancel: &std::sync::atomic::AtomicBool,
) -> io::Result<Value> {
    let args = json!({"report":id,"group":group,"offset":offset,"limit":LIMIT});
    while !cancel.load(Ordering::Relaxed) {
        let response = work::request("duplicate.page", &args, cancel, QUICK)?;
        if response["state"] != "running" {
            return Ok(response);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(io::ErrorKind::Interrupted.into())
}
impl Panel {
    pub(super) fn duplicate_command(&mut self, cmd: Command, cx: &mut Context<Self>) {
        if matches!(cmd, Command::Close) {
            self.report = Report::default();
            cx.notify();
            return;
        }
        let state = &mut self.report;
        if state.task.is_some() {
            return;
        }
        state.error.clear();
        match cmd {
            Command::Start => {
                if state.lease.is_some() {
                    return;
                }
                let root = self
                    .data
                    .selected
                    .as_ref()
                    .filter(|v| v["dir"] == true)
                    .map(|n| n["path"].clone());
                state.task = Some(work::run(
                    cx,
                    move |cancel| {
                        let reply = manage("duplicate.start", &json!({"root":root}), QUICK)?;
                        let lease = Lease(
                            reply["report"]
                                .as_str()
                                .ok_or(io::ErrorKind::InvalidData)?
                                .to_owned(),
                        );
                        let report = page(&lease.0, None, 0, cancel)?;
                        Ok((lease, report))
                    },
                    |p, result, _| {
                        p.report.task = None;
                        match result {
                            Ok((lease, page)) => {
                                p.report.lease = Some(lease);
                                p.report.page = page;
                            }
                            Err(e) => p.report.error = e.to_string(),
                        }
                    },
                ));
            }
            Command::Page(group, offset) => {
                let Some(id) = state.lease.as_ref().map(|l| l.0.clone()) else {
                    return;
                };
                state.task = Some(work::run(
                    cx,
                    move |cancel| page(&id, group, offset, cancel),
                    |p, result, _| {
                        p.report.task = None;
                        match result {
                            Ok(v) => p.report.page = v,
                            Err(e) => p.report.error = e.to_string(),
                        }
                    },
                ));
            }
            Command::Locate(group, index) => {
                let Some(id) = state.lease.as_ref().map(|l| l.0.clone()) else {
                    return;
                };
                state.task = Some(work::run(
                    cx,
                    move |cancel| {
                        work::request(
                            "duplicate.locate",
                            &json!({"report":id,"group":group,"index":index}),
                            cancel,
                            QUICK,
                        )
                    },
                    |p, result, cx| {
                        p.report.task = None;
                        match result {
                            Ok(v) => cx.emit(CenterEvent::Reveal(PathBuf::from(text(&v, "path")))),
                            Err(e) => p.report.error = e.to_string(),
                        }
                    },
                ));
            }
            Command::Close => unreachable!(),
        }
        cx.notify();
    }
    pub(super) fn duplicate_report(&self, cx: &Context<Self>) -> gpui::Div {
        let control =
            |id: &str, label: String, cmd| button(id.to_owned(), label, Action::Report(cmd), cx);
        let state = &self.report;
        let reply = &state.page;
        let active = state.task.is_some() || !reply.is_null();
        let mut bar = row()
            .child(heading(t!("adp.space_scan")))
            .child(div().flex_1());
        if self.pos.path.is_none()
            && self.data.usage["capabilities"]["directory_usage_v1"] == 1
            && self.data.usage["mounted"] == true
        {
            let path = self.data.usage["validation_root"]
                .as_str()
                .unwrap_or_else(|| text(&self.data.usage, "volume"));
            bar = bar.child(button(
                "folder-root".into(),
                t!("adp.folder_usage"),
                Action::Go(Route::File(path.into())),
                cx,
            ));
        }
        if state.task.is_some() {
            bar = bar.child(hint(t!("adp.working")));
        }
        bar = if active {
            bar.child(control(
                "duplicates-close",
                if state.task.is_some() {
                    t!("adp.cancel_scan")
                } else {
                    t!("adp.collapse")
                }
                .into_owned(),
                Command::Close,
            ))
        } else {
            bar.child(control(
                "duplicates-start",
                t!("adp.duplicates").into_owned(),
                Command::Start,
            ))
        };
        let mut body = div().child(bar);
        if !state.error.is_empty() {
            body = body.child(hint(&state.error).text_color(theme::danger()));
        }
        if reply.is_null() {
            return body;
        }
        body = body
            .child(
                row()
                    .child(heading(format!(
                        "{}  {}",
                        t!("adp.duplicate_bytes"),
                        bytes(reply, "bytes")
                    )))
                    .child(hint(format!(
                        "{}  {}   ·   {}",
                        t!("adp.groups"),
                        reply["groups"],
                        text(reply, "at")
                    ))),
            )
            .child(hint(t!("adp.scan_note")))
            .child(hint(format!(
                "{} {}   ·   {} {}   ·   {} {}   ·   {} {}   ·   {} {}",
                t!("adp.scanned"),
                reply["examined"],
                t!("adp.excluded"),
                reply["excluded"],
                t!("adp.same_object"),
                reply["aliases"],
                t!("adp.zero_bytes"),
                reply["empty"],
                t!("adp.no_checksum"),
                reply["missing"]
            )));
        Self::duplicate_rows(body, reply, cx)
    }
    fn duplicate_rows(mut body: gpui::Div, reply: &Value, cx: &Context<Self>) -> gpui::Div {
        let control =
            |id: &str, label: String, cmd| button(id.to_owned(), label, Action::Report(cmd), cx);
        let group = reply["group"].as_u64();
        let offset = number(reply, "offset");
        let total = number(reply, "total");
        let entries = reply["items"].as_array().map_or(&[][..], Vec::as_slice);
        for item in entries {
            let index = number(item, "index");
            let (desc, command, label) = if let Some(group) = group {
                (
                    format!("{}   ·   {}", text(item, "account"), bytes(item, "size")),
                    Command::Locate(group, index),
                    t!("adp.locate"),
                )
            } else {
                (
                    format!(
                        "{} × {}   ·   {}",
                        item["count"],
                        bytes(item, "size"),
                        bytes(item, "bytes")
                    ),
                    Command::Page(Some(index), 0),
                    t!("adp.details"),
                )
            };
            let path = text(item, "path").to_owned();
            body = body.child(
                row()
                    .child(hint(desc))
                    .child(
                        hint(path.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .id(gpui::SharedString::from(format!("duplicate-path-{index}")))
                            .tooltip(crate::workspace::tooltip(path)),
                    )
                    .child(control(
                        &format!("duplicates-row-{index}"),
                        label.into_owned(),
                        command,
                    )),
            );
        }
        let next = offset + entries.len() as u64;
        let mut controls = row();
        if let Some(group) = group {
            controls = controls.child(control(
                "duplicates-up",
                t!("adp.back").into_owned(),
                Command::Page(None, group / LIMIT * LIMIT),
            ));
        }
        if offset > 0 {
            controls = controls.child(control(
                "duplicates-prev",
                t!("adp.prev").into_owned(),
                Command::Page(group, offset.saturating_sub(LIMIT)),
            ));
        }
        if total > 0 {
            controls = controls.child(hint(format!("{}–{next} / {total}", offset + 1)));
        }
        if next < total {
            controls = controls.child(control(
                "duplicates-next",
                t!("adp.next").into_owned(),
                Command::Page(group, next),
            ));
        }
        body.child(controls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{px, size};
    #[gpui::test]
    fn read_only_results_and_legacy_visibility(cx: &mut gpui::TestAppContext) {
        let (panel, cx) = cx.add_window_view(|w, cx| {
            let mut p = Panel::new(Memory::default(), w, cx);
            p.data.usage = json!({"volume":"W:\\","capabilities":{"transfer_center":1}});
            p
        });
        cx.simulate_resize(size(px(1050.), px(900.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("duplicates-start").is_none());
        panel.update(cx, |p, cx| {
            p.data.usage["capabilities"]["duplicate_report_v1"] = json!(1);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("duplicates-start").is_some());
        panel.update(cx,|p,cx|{
            p.report.page=json!({"group":0,"total":14,"items":[{"account":"B","index":1,"path":"W:\\a.bin","size":1200}]});
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("duplicates-row-1").is_some());
        assert!(cx.debug_bounds("duplicates-next").is_some());
        assert!(cx.debug_bounds("duplicates-up").is_some());
        panel.update(cx, |p, cx| p.duplicate_command(Command::Close, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("duplicates-start").is_some());
    }
}
