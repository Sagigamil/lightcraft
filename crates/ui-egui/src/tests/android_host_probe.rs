//! The Android host draws its own bar above the app's window, then the whole LightCraft window.
//! The window shell must take what the host left instead of mounting over the full viewport: over
//! the whole window it paints its chrome across that bar and pushes the top bar under the system
//! status bar, which is exactly what the tablet showed.

use crate::headless::HeadlessView;
use crate::{LightcraftApp, Services};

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
