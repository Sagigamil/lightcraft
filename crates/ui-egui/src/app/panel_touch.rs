//! Touch routing for the Android Edit panel. The framework also receives a mouse
//! event after each touch. A captured slider must take both or it gets edited twice.
use super::{GestureFrame, LightcraftApp, TouchDrag, panels};
use crate::state::RightPanel;
use egui::{Context, Event, Pos2, RawInput, Rect, TouchId, TouchPhase};

#[derive(Default)]
pub struct PanelTouch {
    popup: Option<PopupPress>,
    press: Option<Press>,
    last_tap: Option<(GestureFrame, String, f64, Pos2)>,
    extra: Vec<TouchId>,
}

struct PopupPress {
    finger: TouchId,
    popup: egui::Id,
    start: Pos2,
    last: Pos2,
    scrolling: bool,
    cancelled: bool,
}

struct Press {
    finger: TouchId,
    frame: GestureFrame,
    name: String,
    track: Rect,
    anchor: Option<(f32, f64)>,
    start: Pos2,
    last: Pos2,
    time: f64,
    axis: Axis,
}

#[derive(PartialEq)]
enum Axis {
    Pending,
    Adjust,
    Scroll,
    Cancelled,
}

impl PanelTouch {
    pub fn active(&self) -> bool {
        self.popup.is_some() || self.press.is_some() || !self.extra.is_empty()
    }

    // Android mirrors each touch as a pointer press. Keep both streams away from the
    // underlying panels while a menu owns the finger. A tap clicks on release. A drag
    // uses the popup's wheel handling, even if the finger leaves the panel mid-swipe.
    fn popup_input(&mut self, ctx: &Context, raw: &mut RawInput, other_down: usize) {
        if self.press.is_some() || other_down != 0 || !raw.events.iter().any(|e| matches!(e, Event::Touch { .. })) {
            return;
        }
        let popups = craft::ui::runtime::overlay::open_popups(ctx);
        if self.popup.is_none() && popups.is_empty() {
            return;
        }
        let mut captured = self.popup.is_some();
        let mut forwarded = Vec::new();
        let mut scroll = 0.0;
        let mut anchor = None;
        for event in &raw.events {
            let Event::Touch { id, phase, pos, .. } = *event else { continue };
            if phase == TouchPhase::Start && self.popup.is_none() {
                let Some(&(popup, _, _)) = popups.iter().rev().find(|(_, _, r)| r.contains(pos)) else { return };
                self.popup = Some(PopupPress { finger: id, popup, start: pos, last: pos, scrolling: false, cancelled: false });
                captured = true;
            }
            let Some(p) = self.popup.as_mut() else { continue };
            if p.finger != id {
                p.cancelled = true;
                continue;
            }
            if !popups.iter().any(|(popup, _, _)| *popup == p.popup) || phase == TouchPhase::Cancel {
                p.cancelled = true;
            }
            if !p.cancelled {
                p.scrolling |= pos.distance(p.start) >= 8.0;
                if p.scrolling {
                    scroll += pos.y - p.last.y;
                    p.last = pos;
                    anchor = Some(p.start);
                } else if phase == TouchPhase::End {
                    forwarded.push(Event::PointerMoved(p.start));
                    for pressed in [true, false] {
                        forwarded.push(Event::PointerButton {
                            pos: p.start,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        });
                    }
                }
            }
            if matches!(phase, TouchPhase::End | TouchPhase::Cancel) {
                self.popup = None;
            }
        }
        if captured {
            raw.events
                .retain(|event| !matches!(event, Event::Touch { .. } | Event::PointerMoved(_) | Event::PointerButton { .. } | Event::PointerGone));
            if let Some(pos) = anchor
                && scroll != 0.0
            {
                forwarded.push(Event::PointerMoved(pos));
                forwarded.push(Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, scroll),
                    phase: TouchPhase::Move,
                    source: egui::MouseWheelSource::Trackpad,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            raw.events.extend(forwarded);
            ctx.request_repaint();
        }
    }

    /// Process transitions in order, even if a slow frame contains a complete
    /// tap or two. Only the last move of a horizontal drag needs a render.
    pub fn filter(&mut self, app: &mut LightcraftApp, ctx: &Context, raw: &mut RawInput, other_down: usize) {
        let now = raw.time.unwrap_or_else(|| ctx.input(|i| i.time));
        if !raw.focused || raw.events.iter().any(|e| matches!(e, Event::WindowFocused(false))) {
            self.cancel(app);
            self.press = None;
            self.popup = None;
            self.extra.clear();
            self.last_tap = None;
            return;
        }
        self.popup_input(ctx, raw, other_down);
        if self.popup.is_some() {
            return;
        }
        let mut other = other_down;
        let mut captured = self.active();
        let mut update = false;
        raw.events.retain(|event| {
            let Event::Touch { id, phase, pos, .. } = *event else {
                return !captured || !matches!(event, Event::PointerMoved(_) | Event::PointerButton { .. } | Event::PointerGone);
            };
            let end = matches!(phase, TouchPhase::End | TouchPhase::Cancel);
            if phase == TouchPhase::Start && self.active() {
                self.cancel(app);
                self.extra.push(id);
            }
            if self.extra.contains(&id) {
                if end {
                    self.extra.retain(|i| *i != id);
                }
                captured = true;
                return false;
            }
            if phase == TouchPhase::Start && other == 0 {
                self.press = Press::begin(app, ctx, id, pos, now);
                if self.press.is_some() {
                    panels::right::begin_scroll_touch(ctx, now);
                }
            }
            captured = self.press.as_ref().is_some_and(|p| p.finger == id);
            if !captured {
                if phase == TouchPhase::Start {
                    other += 1;
                    self.last_tap = None;
                } else if end {
                    other = other.saturating_sub(1);
                }
                return true;
            }
            let Some(p) = &mut self.press else { return true };
            if phase == TouchPhase::Cancel || p.frame != app.gesture_frame() {
                self.cancel(app);
            } else if phase != TouchPhase::Start {
                let delta = pos - p.start;
                if p.axis == Axis::Pending && delta.length() >= 8.0 {
                    self.last_tap = None;
                    if delta.x.abs() > delta.y.abs() {
                        p.axis = Axis::Adjust;
                        app.touch_slider(&p.name, p.track, pos, TouchDrag::Start, p.anchor);
                    } else {
                        p.axis = Axis::Scroll;
                    }
                } else if p.axis == Axis::Adjust {
                    update = true;
                }
                if p.axis == Axis::Scroll {
                    panels::right::scroll_touch(ctx, pos.y - p.last.y, now, end);
                }
                if p.axis != Axis::Pending {
                    p.last = pos;
                }
            }
            if end && let Some(p) = self.press.take() {
                update = false;
                match p.axis {
                    Axis::Adjust => app.touch_slider(&p.name, p.track, pos, TouchDrag::End, p.anchor),
                    Axis::Pending if p.anchor.is_none() => {
                        app.touch_slider(&p.name, p.track, p.start, TouchDrag::Tap, None);
                        self.last_tap = None;
                    }
                    Axis::Pending if now - p.time < 0.5 => {
                        let double = self.last_tap.take().is_some_and(|(frame, name, when, at)| {
                            frame == p.frame && name == p.name && now - when <= 0.65 && at.distance(p.start) <= 22.0
                        });
                        if double {
                            app.reset_slider(&p.name);
                        } else {
                            self.last_tap = Some((p.frame, p.name, now, p.start));
                        }
                    }
                    _ => self.last_tap = None,
                }
            }
            ctx.request_repaint();
            false
        });
        if update && let Some(p) = self.press.as_ref().filter(|p| p.axis == Axis::Adjust) {
            app.touch_slider(&p.name, p.track, p.last, TouchDrag::Move, p.anchor);
        }
    }

    fn cancel(&mut self, app: &mut LightcraftApp) {
        self.last_tap = None;
        if let Some(p) = &mut self.press {
            if p.axis == Axis::Adjust {
                app.touch_slider(&p.name, p.track, p.last, TouchDrag::Cancel, p.anchor);
            }
            p.axis = Axis::Cancelled;
        }
    }
}

impl Press {
    fn begin(app: &LightcraftApp, ctx: &Context, finger: TouchId, at: Pos2, time: f64) -> Option<Self> {
        if app.ui.right != RightPanel::Edit || app.ui.dialog.is_some() || !app.widget_rect("region:right-scroll")?.contains(at) {
            return None;
        }
        let (name, track) = app.slider_at(at)?;
        let layer = ctx.layer_id_at(at)?;
        if !app
            .widget_hits
            .iter()
            .any(|(key, hit)| key.strip_prefix("slider:") == Some(name) && hit.enabled && hit.layer_id == layer && hit.interact_rect.contains(at))
        {
            return None;
        }
        let spec = panels::edit::panel_spec(name)?;
        // The registered track runs from thumb centre to thumb centre. Use
        // the rendered position, including effective As Shot white balance.
        let thumb = app.placed_rect(&format!("sliderThumb:{name}")).map(|r| r.center()).unwrap_or_else(|| {
            let value = app.slider_value(name).unwrap_or(spec.default);
            track.lerp_inside(egui::vec2(spec.position_on(value, app.ui.settings.temp_scale) as f32, 0.5))
        });
        let anchor = ((thumb.x - at.x).abs() < 15.0).then(|| {
            let fraction = (thumb.x - track.left()) / track.width().max(1.0);
            (at.x, spec.value_at_on(fraction.into(), app.ui.settings.temp_scale))
        });
        Some(Self { finger, frame: app.gesture_frame(), name: name.to_owned(), track, anchor, start: at, last: at, time, axis: Axis::Pending })
    }
}
