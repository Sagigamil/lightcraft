//! The Android host draws its own bar above the app's window, then the whole LightCraft window.
//! It also has no mouse: a finger both taps and scrolls, so a press's travel decides which.
//!
//! Three things these pin down, all seen on the tablet:
//!
//! - The window shell mounts to the viewport whatever the host reserved, so it painted its chrome
//!   over the host's bar and pushed the top bar under the system status bar. A host that reserved
//!   room gets the embedded shell at that room instead.
//! - One frame must run each slot and the body once. A second run doubles the UI pass, which a
//!   tablet shows as lag; the counters live in `app::shell`.
//! - A press that travels is a scroll, not a tap: without this the grid never scrolled (the cell
//!   took the finger for a photo drag) and a scroll over the presets applied the row it started on.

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

/// One pass of a bare context with `events`, so the helpers read the input a real frame would.
fn pass(ctx: &egui::Context, events: Vec<egui::Event>, time: f64) {
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0))),
        time: Some(time),
        events,
        ..Default::default()
    };
    raw.viewports.entry(egui::ViewportId::ROOT).or_default();
    crate::widgets::track_press(ctx, &raw);
    let mut out = ctx.run_ui(raw, |ui| {
        ui.label("field");
    });
    // no host applies the font atlas delta in this bare context
    out.textures_delta.clear();
}

fn button(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
}

#[test]
fn a_press_that_travels_is_a_scroll_not_a_tap() {
    for (travel, tap) in [(0.0, true), (3.0, true), (40.0, false), (120.0, false)] {
        let ctx = egui::Context::default();
        let from = egui::pos2(100.0, 100.0);
        let to = egui::pos2(100.0 + travel, 100.0);
        // the press, then the finger's travel, then the release: a real drag spans frames
        pass(&ctx, vec![egui::Event::PointerMoved(from), button(from, true)], 0.0);
        pass(&ctx, vec![egui::Event::PointerMoved(to)], 1.0 / 60.0);
        pass(&ctx, vec![egui::Event::PointerMoved(to), button(to, false)], 2.0 / 60.0);
        assert_eq!(!crate::widgets::press_moved(&ctx), tap, "travel {travel} points");
    }
}

#[test]
fn a_release_with_no_press_this_pass_is_not_a_drag() {
    let ctx = egui::Context::default();
    let at = egui::pos2(50.0, 50.0);
    pass(&ctx, vec![button(at, false)], 0.0);
    assert!(!crate::widgets::press_moved(&ctx), "a keyboard or AccessKit activation is a click");
}

#[test]
fn probe_album_field_caret_ids() {
    let mut app = LightcraftApp::new(lightcraft_engine::Session::with_demo(), Services { png: None, ..Default::default() });
    let mut view = HeadlessView::new();
    let mut frame = 0u64;
    let mut step = |app: &mut LightcraftApp, view: &mut HeadlessView, events: Vec<egui::Event>| {
        app.install_framework(&view.ctx);
        let raw = HeadlessView::raw_input(egui::vec2(1200.0, 800.0), 1.0, frame as f64 / 60.0, events);
        view.run(raw, |ui| {
            app.logic(ui.ctx());
            app.ui(ui);
        });
        frame += 1;
    };
    app.run("dialog.newAlbum", serde_json::json!({})).expect("dialog");
    for _ in 0..6 {
        step(&mut app, &mut view, vec![]);
    }
    step(&mut app, &mut view, vec![egui::Event::Text("Hello".into())]);
    let ctx = &view.ctx;
    let focused = ctx.memory(|m| m.focused());
    let rec = craft::ui::runtime::focus::focused_rec(ctx);
    let caret = |i: egui::Id| egui::text_edit::TextEditState::load(ctx, i).and_then(|s| s.cursor.char_range()).map(|r| r.primary.index.0);
    eprintln!("focused caret={:?}", focused.and_then(caret));
    if let Some(rec) = rec {
        eprintln!("stop.id caret={:?} stop.root caret={:?}", caret(rec.stop.id), caret(rec.stop.root));
    }
}
