// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Opt-in extension of the existing window benchmark. The process only reads
//! the demo service. The harness supplies the fixtures and feedback workload.
use super::{View, Workspace};
use crate::adp;
use gpui::{App, Context, Window};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy)]
enum Step {
    Overview,
    Settings(&'static str, &'static str),
    Queue,
    Filter(&'static str, u64),
    Feedback(u64),
    Progress(bool),
}
impl Step {
    fn name(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Settings(..) => "settings",
            Self::Queue => "queue",
            Self::Filter(..) => "filter",
            Self::Feedback(_) => "feedback",
            Self::Progress(true) => "upload",
            Self::Progress(false) => "download",
        }
    }
    fn start(self, i: usize, ws: &mut Workspace, w: &mut Window, cx: &mut Context<Workspace>) {
        match self {
            Self::Overview => ws.open_cloud(None, View::Files, w, cx),
            Self::Queue => ws.open_cloud(None, View::Transfers, w, cx),
            Self::Settings(key, _) => ws.cloud_settings_at(key, w, cx),
            Self::Filter(q, _) => {
                if let Some(p) = &ws.pages.cloud {
                    p.view
                        .update(cx, |p, cx| p.benchmark_filter(q, i.is_multiple_of(2), cx));
                }
            }
            Self::Feedback(_) | Self::Progress(_) => {}
        }
    }
    fn ready(self, pending: u64, ws: &Workspace, cx: &App) -> bool {
        if let Self::Settings(_, group) = self {
            return ws.settings_open()
                && ws
                    .pages
                    .settings
                    .as_ref()
                    .is_some_and(|p| p.panel.read(cx).reached_cloud_group(group));
        }
        let (pending, results) = match self {
            Self::Queue => (pending, Some(pending)),
            Self::Filter(_, n) => (pending, Some(n)),
            Self::Feedback(n) => (n, None),
            _ => (pending, None),
        };
        ws.cloud_open()
            && ws
                .pages
                .cloud
                .as_ref()
                .is_some_and(|p| p.view.read(cx).benchmark_ready(pending, results))
    }
}

fn workload(n: u64, measure_io: bool) -> io::Result<Vec<(usize, Step)>> {
    let mut steps = Vec::new();
    match n {
        882 => {
            for i in 0..=30 {
                steps.push((i, Step::Overview));
                steps.push((
                    i,
                    if i % 2 == 0 {
                        Step::Settings("cloud-bandwidth", "adp.background")
                    } else {
                        Step::Settings("cloud-members", "adp.accounts")
                    },
                ));
            }
            steps.push((0, Step::Overview));
            if measure_io {
                for i in 0..=30 {
                    steps.push((i, Step::Progress(true)));
                    steps.push((i, Step::Progress(false)));
                }
            }
            for i in 0..=30 {
                steps.push((i, Step::Feedback(n + i as u64 + 1)));
            }
        }
        10000 => {
            steps.push((0, Step::Queue));
            for i in 0..=30 {
                steps.push((
                    i,
                    match i % 3 {
                        0 => Step::Filter("part-00101.", 1),
                        1 => Step::Filter("part-10000.", 1),
                        _ => Step::Filter("part-0", 9999),
                    },
                ));
            }
        }
        _ => return Err(io::Error::other("unexpected benchmark fixture")),
    }
    Ok(steps)
}
fn check_lab(s: &Value) -> io::Result<()> {
    if s["demo"] != true || s["mounted"] != true || s["transfer_policy"]["paused"] != true {
        return Err(io::Error::other(
            "cloud benchmark needs a paused, mounted lab drive",
        ));
    }
    Ok(())
}
pub(crate) fn benchmark_cloud(window: &Window, cx: &App, path: PathBuf) {
    window
        .spawn(cx, async move |cx| {
            let result = async {
                let s = cx
                    .background_executor()
                    .spawn(async { adp::manage("pool.status", &Value::Null, adp::QUICK) })
                    .await?;
                check_lab(&s)?;
                let pending = s["pending"].as_u64().unwrap_or_default();
                let mut out = std::fs::File::create_new(&path)?;
                let measure_io = std::env::var_os("ARKE_BENCH_TRANSFER_IO").is_some()
                    && s["capabilities"]["transfer_events"] == 1;
                for (iteration, step) in workload(pending, measure_io)? {
                    let started = Instant::now();
                    let name = step.name();
                    let mut observed = None;
                    let mut before = 0;
                    if let Step::Progress(up) = step {
                        before = cx.update(|w, cx| w.root::<Workspace>().flatten()
                            .and_then(|ws| ws.read(cx).pages.cloud.as_ref().map(|p|
                                p.view.read(cx).benchmark_io(up).0)))
                            .map_err(io::Error::other)?
                            .ok_or_else(||io::Error::other("missing cloud page"))?;
                        writeln!(out, "{}", json!({"io":name,"sample":iteration}))?;
                    }
                    if let Step::Feedback(target) = step {
                        writeln!(out, "{}", json!({"expect":target}))?;
                    }
                    cx.update(|w, cx| {
                        if let Some(Some(root)) = w.root::<Workspace>() {
                            root.update(cx, |ws, cx| step.start(iteration, ws, w, cx));
                        }
                    })
                    .map_err(io::Error::other)?;
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(4))
                            .await;
                        let ready = cx
                            .update(|w, cx| {
                                w.root::<Workspace>()
                                    .flatten()
                                    .is_some_and(|ws| {
                                        if let Step::Progress(up) = step {
                                            let Some((bytes, stamp)) = ws.read(cx).pages.cloud.as_ref()
                                                .map(|p| p.view.read(cx).benchmark_io(up)) else {return false};
                                            if bytes > before && stamp > 0 {
                                                observed = Some(stamp);
                                                return true;
                                            }
                                            return false;
                                        }
                                        step.ready(pending, ws.read(cx), cx)
                                    })
                            })
                            .map_err(io::Error::other)?;
                        if ready {
                            break;
                        }
                        if started.elapsed() > Duration::from_secs(15) {
                            return Err(io::Error::other(format!(
                                "timed out on {name} sample {iteration}"
                            )));
                        }
                    }
                    // Count a real frame boundary after the requested data is ready.
                    let (tx, rx) = flume::bounded(1);
                    cx.update(|w, _| {
                        w.on_next_frame(move |_, _| {
                            let _ = tx.send(());
                        });
                        w.refresh();
                    })
                    .map_err(io::Error::other)?;
                    rx.recv_async().await.map_err(io::Error::other)?;
                    let elapsed = started.elapsed().as_secs_f64() * 1000.;
                    let seen = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(io::Error::other)?
                        .as_millis();
                    writeln!(
                        out,
                        "{}",
                        json!({"name":name,"iteration":iteration,"ms":observed.map_or(elapsed, |at|seen as f64-at as f64),"seen":seen, "observed":observed})
                    )?;
                }
                Ok::<(), io::Error>(())
            }
            .await;
            if let Err(err) = result {
                log::error!("cloud benchmark: {err}");
            }
            let _ = cx.update(|w, _| w.remove_window());
        })
        .detach();
}
