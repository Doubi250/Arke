// Copyright (C) 2026 Koimsurai
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! What each frame does besides drawing: the start timing logs (first frame, first listing)
//! and the scroll benchmark's steps.

use std::time::{Duration, Instant};

use gpui::{ScrollStrategy, Window};

use super::{Explorer, StartClock};
use crate::bench::BenchStep;

impl Explorer {
    /// Takes the window's start timing: this pane is the one its first frame shows.
    pub(crate) const fn time_start(&mut self, clock: StartClock) {
        if self.metrics.first_frame.is_none() {
            self.metrics.clock = clock;
        }
    }

    pub(super) fn on_frame(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let since_start = self.started_at.elapsed();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        if self.metrics.first_frame.is_none() {
            self.metrics.first_frame = Some(since_start);
            self.metrics.timed_listing = self
                .pending
                .as_ref()
                .map(|p| p.generation)
                .or_else(|| self.model.as_ref().map(|m| m.generation));
            if let StartClock::Cold(at) | StartClock::Request(at) = self.metrics.clock {
                self.metrics.clock_first_frame = Some(at.elapsed());
            }
            if let StartClock::Cold(at) = self.metrics.clock {
                log::info!("cold start: first frame {:.1} ms", ms(at.elapsed()));
            }
        }
        if self.metrics.first_listing.is_none() {
            self.metrics.frames += 1;
        }
        let listing_ready = self.metrics.listing_ready && self.metrics.first_listing.is_none();
        if listing_ready {
            self.metrics.first_listing = Some(since_start);
            self.log_opening();
            match self.metrics.clock {
                StartClock::Cold(at) => log::info!(
                    "cold start: first full listing {:.1} ms ({} items)",
                    ms(at.elapsed()),
                    self.entry_count()
                ),
                StartClock::Request(at) => log::info!(
                    "opened on request: first frame {:.1} ms, first full listing {:.1} ms ({} items)",
                    self.metrics.clock_first_frame.map_or(-1.0, ms),
                    ms(at.elapsed()),
                    self.entry_count()
                ),
                StartClock::Untimed => {}
            }
        }

        // Scroll metrics count rows; a grid row holds several items.
        let count = if self.grid_active() {
            self.entry_count().div_ceil(self.measured.grid_cols.max(1))
        } else {
            self.entry_count()
        };
        let ready = self.metrics.first_listing.is_some();
        let Some(bench) = self.bench.as_mut() else {
            return;
        };
        let ready = ready
            && (bench.mode() != crate::bench::BenchMode::Relist
                || (self.pending.is_none()
                    && self.model.as_ref().is_some_and(|m| m.complete)
                    && !self.showing_cached));
        match bench.on_frame(ready, count) {
            BenchStep::Relist => {
                let view = cx.entity().downgrade();
                window.on_next_frame(move |_, cx| {
                    let _ = view.update(cx, |view, cx| {
                        if let Some(b) = view.bench.as_mut() {
                            b.start_relist();
                        }
                        view.reload(cx);
                    });
                });
            }
            BenchStep::Continue => {}
            BenchStep::ScrollTo(row) => self.scroll.scroll_to_item_strict(row, ScrollStrategy::Top),
            BenchStep::Finish => {
                let header = format!(
                    "{}
media_loaded: {}",
                    self.bench_header(),
                    self.media.read(cx).loaded_count()
                );
                if let Some(bench) = &self.bench {
                    bench.write_report(&header);
                    #[cfg(windows)]
                    if std::env::var_os("ARKE_BENCH_CLOUD").as_deref()
                        == Some(std::ffi::OsStr::new("1"))
                        && let Some(out) = bench.cloud_output()
                    {
                        crate::workspace::benchmark_cloud(window, cx, out);
                        return;
                    }
                }
                #[cfg(all(windows, feature = "drive-preview"))]
                if let Some(folder) = std::env::var_os("ARKE_DRIVE_PREVIEW") {
                    capture_demo(window, cx, folder.into());
                    return;
                }
                // Close only this window. In background mode the process stays; otherwise closing
                // the last window exits.
                window.remove_window();
            }
        }
        window.request_animation_frame();
    }

    /// One line for a window whose start is timed, as it draws its first full listing: where the
    /// time since it was asked for went, to measure a change by (`RUST_LOG=arke::open=debug`).
    /// Each time but the listing's own three counts from the start.
    fn log_opening(&self) {
        let (StartClock::Cold(start) | StartClock::Request(start)) = self.metrics.clock else {
            return;
        };
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let at = |t: Option<Instant>| t.map_or(-1., |t| ms(t.saturating_duration_since(start)));
        let timing = self.last_timing.unwrap_or_default();
        log::debug!(
            target: "arke::open",
            "opening: window {:.1} ms, first frame {:.1}, listing in {:.1} (took {:.1}: enumerate \
             {:.1}, sort {:.1}), drawn {:.1} in frame {}; {} items",
            at(self.metrics.made),
            self.metrics.clock_first_frame.map_or(-1., ms),
            at(self.metrics.listed),
            ms(timing.total),
            ms(timing.enumerate),
            ms(timing.sort),
            ms(start.elapsed()),
            self.metrics.frames,
            self.entry_count()
        );
    }

    fn bench_header(&self) -> String {
        let ms = |d: Option<Duration>| d.map_or(-1.0, |d| d.as_secs_f64() * 1e3);
        // Wall clock (Unix ms) so external scripts can compare Arke and other file managers on the
        // same scale.
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let elapsed = self.started_at.elapsed();
        let unix_ms = |d: Option<Duration>| {
            d.map_or(-1.0, |d| {
                (now_unix.saturating_sub(elapsed.saturating_sub(d))).as_secs_f64() * 1e3
            })
        };
        let timing = self.last_timing.unwrap_or_default();
        format!(
            "== arke bench {}\npath: {}\nentries: {}\nfirst_frame_ms: {:.1}\nfirst_listing_ms: {:.1}\nlist_enumerate_ms: {:.1}\nlist_sort_ms: {:.1}\nlist_total_ms: {:.1}\nfirst_frame_unix_ms: {:.1}\nfirst_listing_unix_ms: {:.1}",
            crate::build_info::VERSION,
            self.current_path()
                .map_or_default(|p| p.display().to_string()),
            self.entry_count(),
            ms(self.metrics.first_frame),
            ms(self.metrics.first_listing),
            timing.enumerate.as_secs_f64() * 1e3,
            timing.sort.as_secs_f64() * 1e3,
            timing.total.as_secs_f64() * 1e3,
            unix_ms(self.metrics.first_frame),
            unix_ms(self.metrics.first_listing),
        )
    }
}
#[cfg(all(windows, feature = "drive-preview"))]
fn capture_demo(window: &Window, cx: &gpui::App, folder: std::path::PathBuf) {
    use crate::adp;
    window
        .spawn(cx, async move |cx| {
            let result = async {
                let status = cx
                    .background_executor()
                    .spawn(async {
                        adp::manage("pool.status", &serde_json::Value::Null, adp::QUICK)
                    })
                    .await?;
                if status["demo"] != true || status["mounted"] != true {
                    return Err(std::io::Error::other("requires a mounted lab volume"));
                }
                if folder.join("center").is_dir() {
                    for key in [
                        "overview",
                        "queue",
                        "issues",
                        "cloud-members",
                        "cloud-status",
                        "cloud-bandwidth",
                        "cloud-usage",
                        "cloud-show-accounts",
                        "cloud-grants",
                    ] {
                        cx.update(|window, cx| {
                            if let Some(Some(root)) = window.root::<crate::workspace::Workspace>() {
                                root.update(cx, |ws, cx| ws.preview_drive(key, window, cx));
                            }
                        })
                        .map_err(std::io::Error::other)?;
                        cx.background_executor()
                            .timer(Duration::from_millis(1000))
                            .await;
                        let frame = cx
                            .update(|window, _| window.render_to_image())
                            .map_err(std::io::Error::other)?
                            .map_err(std::io::Error::other)?;
                        frame
                            .save(folder.join("center").join(format!("{key}.png")))
                            .map_err(std::io::Error::other)?;
                    }
                    return Ok(());
                }
                for (file, section) in [
                    ("browser.png", None),
                    ("settings.png", Some(0.25)),
                    ("navigation.png", Some(0.5)),
                    ("accounts.png", Some(0.75)),
                    ("policy.png", Some(1.0)),
                    ("storage.png", None),
                ] {
                    cx.background_executor()
                        .timer(Duration::from_millis(1800))
                        .await;
                    let frame = cx
                        .update(|window, _| window.render_to_image())
                        .map_err(std::io::Error::other)?
                        .map_err(std::io::Error::other)?;
                    frame
                        .save(folder.join(file))
                        .map_err(std::io::Error::other)?;
                    if let Some(fraction) = section {
                        cx.update(|window, cx| {
                            if let Some(Some(root)) = window.root::<crate::workspace::Workspace>() {
                                root.update(cx, |ws, cx| ws.scroll_cloud_preview(fraction, cx));
                            }
                        })
                        .map_err(std::io::Error::other)?;
                    } else if file == "browser.png" {
                        cx.update(|window, cx| {
                            window
                                .dispatch_action(Box::new(crate::workspace::OpenCloudSettings), cx);
                        })
                        .map_err(std::io::Error::other)?;
                    }
                }
                Ok::<(), std::io::Error>(())
            }
            .await;
            if let Err(e) = result {
                log::error!("drive-preview: {e}");
            }
            let _ = cx.update(|window, _| window.remove_window());
        })
        .detach();
}
