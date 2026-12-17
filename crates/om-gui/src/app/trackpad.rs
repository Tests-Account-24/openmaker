//! Preserve the last movement of a desktop trackpad scroll.

use egui::{Event, MouseWheelSource, MouseWheelUnit, TouchPhase};

/// egui 0.37 clears the whole pass's wheel delta on End. Give the scroll
/// areas this pass to use it, then end the gesture before the same window's
/// next input. OpenMaker Go already separates these events in Surface.
#[derive(Default)]
pub(super) struct TrackpadScroll {
    ends: egui::ViewportIdMap<Event>,
}

impl egui::plugin::Plugin for TrackpadScroll {
    fn debug_name(&self) -> &'static str {
        "trackpad scrolling"
    }

    fn input_hook(&mut self, ctx: &egui::Context, input: &mut egui::RawInput) {
        let viewport = input.viewport_id;
        if let Some(end) = self.ends.remove(&viewport) {
            input.events.insert(0, end);
        }
        self.ends.retain(|id, _| input.viewports.contains_key(id));

        let mut moved = false;
        let mut end = None;
        input.events.retain_mut(|event| {
            let Event::MouseWheel {
                phase,
                unit,
                source,
                delta,
                modifiers,
            } = event
            else {
                return true;
            };
            // Outside macOS winit can leave the source unknown.
            let precise = *unit == MouseWheelUnit::Point && *source != MouseWheelSource::Wheel;
            let motion = *delta != egui::Vec2::ZERO;
            match phase {
                TouchPhase::Move => moved |= precise && motion,
                TouchPhase::End if precise && (moved || motion) => {
                    // A stop can itself carry movement (e.g. on Wayland).
                    // Only the zero-distance end belongs in the next pass.
                    end = Some(Event::MouseWheel {
                        unit: *unit,
                        delta: egui::Vec2::ZERO,
                        modifiers: *modifiers,
                        phase: TouchPhase::End,
                        source: *source,
                    });
                    moved = true;
                    *phase = TouchPhase::Move;
                    return motion;
                }
                // A new gesture (including momentum) starts its own scroll.
                // A delayed End must never stop it.
                TouchPhase::Start => end = None,
                TouchPhase::End | TouchPhase::Cancel => {
                    moved = false;
                    end = None;
                }
            }
            true
        });
        if let Some(end) = end {
            self.ends.insert(viewport, end);
            ctx.request_repaint_of(viewport);
        }
    }
}
