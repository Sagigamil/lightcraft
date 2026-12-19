//! The Android host draws its own bar above the app's window, then the whole LightCraft window.
//! Two things this pinned down, both visible on the tablet:
//!
//! - The window shell mounts to the viewport whatever the host reserved, so it painted its chrome
//!   over the host's bar and pushed the top bar under the system status bar. A host that reserved
//!   room gets the embedded shell at that room instead.
//! - One frame must run each slot and the body once. A second run doubles the UI pass, which a
//!   tablet shows as lag; the counters live in `app::shell`.

use crate::headless::HeadlessView;
use crate::{LightcraftApp, Services};
use std::sync::atomic::Ordering;

/// The host's bar: 28 points of status-bar room plus its buttons.
const HOST_BAR: f32 = 28.0 + 30.0;

fn host_frame(width: f32, height: f32, app: &mut LightcraftApp, view: &mut HeadlessView, time: f64) {
    let raw = HeadlessView::raw_input(egui::vec2(width, height), 1.0, time, vec![]);
    view.run(raw, |ui| {
        app.logic(ui.ctx());
        egui::Panel::top("android-storage").show(ui, |ui| {
            ui.add_space(28.0);
            ui.horizontal_wrapped(|ui| {
                ui.button("Open Folder");
                ui.button("Refresh");
            });
        });
        app.ui(ui);
    });
}

#[test]
fn the_window_starts_below_the_host_bar() {
    let mut app = LightcraftApp::new(lightcraft_engine::Session::with_demo(), Services { png: None, ..Default::default() });
    let mut view = HeadlessView::new();
    for frame in 0..6 {
        app.install_framework(&view.ctx);
        host_frame(1280.0, 800.0, &mut app, &mut view, f64::from(frame) / 60.0);
    }
    let canvas = app.canvas_rect.expect("the body drew");
    assert!(
        canvas.top() >= HOST_BAR,
        "the app's body starts at {}, over the host's bar (which ends at {HOST_BAR})",
        canvas.top()
    );
}

#[test]
fn one_frame_draws_each_slot_and_the_body_once() {
    let mut app = LightcraftApp::new(lightcraft_engine::Session::new(), Services { png: None, ..Default::default() });
    let mut view = HeadlessView::new();
    for frame in 0..10 {
        app.install_framework(&view.ctx);
        let raw = HeadlessView::raw_input(egui::vec2(1280.0, 800.0), 1.0, f64::from(frame) / 60.0, vec![]);
        view.run(raw, |ui| {
            app.logic(ui.ctx());
            app.ui(ui);
        });
    }
    crate::app::RUNS_TITLE.store(0, Ordering::Relaxed);
    crate::app::RUNS_TOOLS.store(0, Ordering::Relaxed);
    crate::app::RUNS_BODY.store(0, Ordering::Relaxed);
    let frames = 10u64;
    for frame in 10..20 {
        app.install_framework(&view.ctx);
        let raw = HeadlessView::raw_input(egui::vec2(1280.0, 800.0), 1.0, f64::from(frame) / 60.0, vec![]);
        view.run(raw, |ui| {
            app.logic(ui.ctx());
            app.ui(ui);
        });
    }
    let runs = |v: &std::sync::atomic::AtomicU64| v.load(Ordering::Relaxed);
    assert_eq!(runs(&crate::app::RUNS_TITLE), frames, "the title slot ran once per frame");
    assert_eq!(runs(&crate::app::RUNS_TOOLS), frames, "the tool slot ran once per frame");
    assert_eq!(runs(&crate::app::RUNS_BODY), frames, "the body ran once per frame");
}
