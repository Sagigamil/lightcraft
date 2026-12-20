//! `ui.set` arranges the UI; it must not turn a touch screen into a mouse.
//!
//! The Android host turns `touch_ui` on when it starts (a tablet has no pointer), and with it off a
//! tap on a grid cell only selects the photo instead of opening it
//! (`crate::panels::grid::cell_interaction`). A client that switches views with `ui.set` — the
//! device test harness does — then silently changed the meaning of every later tap, which is how a
//! raw tap stopped opening photos while a double tap still worked.

use std::time::Duration;

use serde_json::json;

use crate::LightcraftApp;
use crate::headless::Headless;

const T: Duration = Duration::from_secs(10);

fn demo() -> Headless {
    let services = crate::Services { png: None, ..Default::default() };
    let app = LightcraftApp::new(lightcraft_engine::Session::with_demo(), services);
    Headless::new(app, [1300.0, 900.0], 1.0)
}

#[test]
fn ui_set_keeps_the_touch_screen_a_touch_screen() {
    let mut h = demo();
    h.app.ui.touch_ui = true;
    let r = h.request("ui.set", json!({ "view": "photoGrid" }), T);
    assert_eq!(r["ok"], true, "{r}");
    assert!(h.app.ui.touch_ui, "ui.set turned touch mode off");
    h.step();
    assert!(h.app.ui.touch_ui, "a frame after ui.set still has touch mode off");
}
