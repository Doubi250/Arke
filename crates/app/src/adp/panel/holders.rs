// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Local Windows inspection runs under the desktop user's identity.
use super::{Context, Panel, div, heading, hint, row, theme, work};
use crate::{platform::SystemShell, shell::Shell as _};
use arke_platform::{file_holders, types::Holder};
use gpui::prelude::*;

#[derive(Default)]
pub(super) struct Check {
    work: Option<work::Work>,
    rows: Vec<Holder>,
    at: String,
}

impl Panel {
    pub(super) fn holders_active(&self) -> bool {
        self.holders.work.is_some() || !self.holders.at.is_empty()
    }
    pub(super) fn check_holders(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.pos.path.clone().filter(|p| p.parent().is_some()) else {
            return;
        };
        self.holders = Check::default();
        self.holders.work = Some(work::run(
            cx,
            move |_| Ok(file_holders(&path)),
            |p, result, _| {
                p.holders.work = None;
                match result {
                    Ok(found) => {
                        p.holders.at = SystemShell.format_time(std::time::SystemTime::now());
                        p.holders.rows = found;
                    }
                    Err(e) => {
                        p.failed = true;
                        p.notice = e.to_string();
                    }
                }
            },
        ));
        cx.notify();
    }
    pub(super) fn holder_details(&self, dir: bool) -> gpui::Div {
        let state = &self.holders;
        if state.work.is_some() {
            return hint(t!("adp.checking"));
        }
        let mut body = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .child(hint(format!("{}  {}", t!("adp.holders"), state.at)));
        if state.rows.is_empty() {
            body = body.child(hint(t!("adp.holder_none")));
        }
        for item in &state.rows {
            body = body.child(
                row()
                    .child(heading(item.app.clone()))
                    .child(hint(format!("PID {}", item.pid))),
            );
        }
        body.when(dir, |e| e.child(hint(t!("adp.holder_limit"))))
    }
}

#[cfg(test)]
mod tests {
    use super::file_holders;
    use std::path::PathBuf;
    #[test]
    #[ignore = "use the paired external process in tests/holders.ps1"]
    #[expect(
        clippy::print_stdout,
        reason = "The external holder test records the matching process and PID for each volume"
    )]
    fn probe_selected_path() {
        let path = PathBuf::from(std::env::var_os("ADP_HOLDER_PATH").unwrap());
        let pid = std::env::var("ADP_HOLDER_PID")
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let expected = std::env::var("ADP_HOLDER_EXPECTED").unwrap() == "1";
        let rows = file_holders(&path);
        let found = rows.iter().find(|r| r.pid == pid);
        println!(
            "holder {} expected={expected} pid={pid} result={found:?}",
            std::env::var("ADP_HOLDER_CASE").unwrap()
        );
        assert_eq!(found.is_some_and(|r| !r.app.is_empty()), expected);
    }
}
