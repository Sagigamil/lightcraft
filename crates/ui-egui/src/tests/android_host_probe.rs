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

/// The host's bar: 28 points of status-bar room plus its buttons.
const HOST_BAR: f32 = 28.0 + 30.0;

fn host_frame(width: f32, height: f32, app: &mut LightcraftApp, view: &mut HeadlessView, time: f64) {
    let raw = HeadlessView::raw_input(egui::vec2(width, height), 1.0, time, vec![]);
    view.run(raw, |ui| {
        app.logic(ui.ctx());
        egui::Panel::top("android-storage").exact_size(HOST_BAR).show(ui, |ui| {
            ui.add_space(28.0);
            ui.horizontal_wrapped(|ui| {
                let _ = ui.button("Open Folder");
                let _ = ui.button("Refresh");
            });
        });
        app.ui(ui);
    });
}

#[test]
fn tablet_import_uses_the_requested_album_and_never_the_export_picker() {
    use crate::state::FolderImport;
    use serde_json::json;
    let services = Services {
        host_folder_import: true,
        pick_export_folder: Some(Box::new(|| panic!("export folder picker was used for import"))),
        ..Default::default()
    };
    let mut app = LightcraftApp::new(lightcraft_engine::Session::new(), services);
    assert!(app.run("app.openLibrary", json!({})).is_err());
    assert!(app.run("app.newLibrary", json!({})).is_err());
    app.run("file.addFolder", json!({})).unwrap();
    assert_eq!(app.ui.request_folder_import.take(), Some(FolderImport { album: None, individual: false }));
    let a = app.run("album.create", json!({"name":"Trip"})).unwrap()["id"].as_u64().unwrap();
    let b = app.run("album.create", json!({"name":"Best"})).unwrap()["id"].as_u64().unwrap();
    app.run("library.source", json!({"kind":"album","id":a})).unwrap();
    for (command, individual) in [("file.addFolder", false), ("file.addPhotos", true)] {
        app.run(command, json!({})).unwrap();
        assert_eq!(app.ui.request_folder_import.take(), Some(FolderImport { album: Some(a), individual }));
        app.run(command, json!({"album":b})).unwrap();
        assert_eq!(app.ui.request_folder_import.take(), Some(FolderImport { album: Some(b), individual }));
        assert!(app.scan.is_none() && app.ui.dialog.is_none());
    }
}

#[test]
fn tablet_help_uses_the_host_updater() {
    let services = Services { host_update: Some(Box::new(|| Err("Android updater reached".into()))), ..Default::default() };
    let mut app = LightcraftApp::new(lightcraft_engine::Session::new(), services);
    assert_eq!(app.run("app.checkForUpdates", serde_json::json!({})).unwrap_err(), "Android updater reached");
}

#[test]
fn tablet_menus_are_visible_above_the_search_bar_in_both_orientations() {
    for (width, height) in [(800.0, 1280.0), (1280.0, 800.0)] {
        let mut app = LightcraftApp::new(lightcraft_engine::Session::new(), Services { png: None, ..Default::default() });
        app.ui.touch_ui = true;
        app.services.storage_menu =
            Some(crate::menubar::HostMenu { title: "Storage", items: vec![("storage.add", "Add Album from Destination…", true)], selected: None });
        app.services.host_menu =
            Some(crate::menubar::HostMenu { title: "UGREEN", items: vec![("ugreen.settings", "UGREEN Settings", true)], selected: None });
        let mut view = HeadlessView::new();
        for frame in 0..5 {
            app.install_framework(&view.ctx);
            host_frame(width, height, &mut app, &mut view, f64::from(frame) / 60.0);
        }
        let mut right = 0.0;
        for title in crate::menubar::MENUS.iter().copied().chain(["Storage", "UGREEN"]) {
            let rect = app.widget_rect(&format!("menu:{title}")).unwrap_or_else(|| panic!("{title} missing at {width}"));
            assert!(rect.left() >= right && rect.right() <= width && rect.top() >= HOST_BAR, "{title} {rect:?}");
            right = rect.right();
        }
    }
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
    assert!(canvas.top() >= HOST_BAR, "the app's body starts at {}, over the host's bar (which ends at {HOST_BAR})", canvas.top());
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
    crate::app::RUNS_TITLE.set(0);
    crate::app::RUNS_TOOLS.set(0);
    crate::app::RUNS_BODY.set(0);
    let frames = 10u64;
    for frame in 10..20 {
        app.install_framework(&view.ctx);
        let raw = HeadlessView::raw_input(egui::vec2(1280.0, 800.0), 1.0, f64::from(frame) / 60.0, vec![]);
        view.run(raw, |ui| {
            app.logic(ui.ctx());
            app.ui(ui);
        });
    }
    assert_eq!(crate::app::RUNS_TITLE.get(), frames, "the title slot ran once per frame");
    assert_eq!(crate::app::RUNS_TOOLS.get(), frames, "the tool slot ran once per frame");
    assert_eq!(crate::app::RUNS_BODY.get(), frames, "the body ran once per frame");
}

#[test]
fn touch_temperature_drag_follows_the_displayed_scale_and_undoes_once() {
    let files = crate::tests_fixtures::SyntheticLibrary::with_photos("touch-temperature", 1);
    let mut app = files.app();
    let id = app.session.visible_cloned()[0];
    app.run("library.select", serde_json::json!({"ids":[id.0]})).unwrap();
    app.run("develop.set", serde_json::json!({"control":"wb.temp","value":6000})).unwrap();
    let track = egui::Rect::from_min_size(egui::pos2(20.0, 50.0), egui::vec2(200.0, 20.0));
    let spec = lightcraft_develop::controls::find("wb.temp").unwrap();
    let start = egui::pos2(116.0, 60.0);
    let scale = app.ui.settings.temp_scale;
    let anchor = Some((start.x, 6000.0));
    app.touch_slider("wb.temp", track, start, crate::TouchDrag::Start, anchor);
    let end = start + egui::vec2(20.0, 0.0);
    app.touch_slider("wb.temp", track, end, crate::TouchDrag::End, anchor);
    let actual = app.slider_value("wb.temp").unwrap();
    let travel = spec.position_on(actual, scale) - spec.position_on(6000.0, scale);
    assert!((travel - 0.1).abs() < 0.002, "a tenth of the track moved the thumb by {travel}");
    assert!(app.session.interaction.is_none());
    app.run("edit.undo", serde_json::json!({})).unwrap();
    assert_eq!(app.slider_value("wb.temp"), Some(6000.0));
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
