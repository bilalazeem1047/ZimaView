//! Touch against right-click: egui counts a long touch as a secondary click,
//! and Windows may send a real right button when a held finger lifts.

use eframe::egui;

/// A right button this soon (seconds) after a touch came from the finger.
const AFTER_TOUCH: f64 = 0.7;

fn id() -> egui::Id {
    egui::Id::unique("last-touch")
}

/// Call once a frame: remembers when the screen was last touched.
pub fn note(ctx: &egui::Context) {
    let (touched, now) = ctx.input(|i| (i.events.iter().any(|e| matches!(e, egui::Event::Touch { .. })), i.time));
    if touched {
        ctx.data_mut(|d| d.insert_temp(id(), now));
    }
}

/// The screen was touched a moment ago.
pub fn recent(ctx: &egui::Context) -> bool {
    let now = ctx.input(|i| i.time);
    ctx.data(|d| d.get_temp::<f64>(id())).is_some_and(|t| now - t < AFTER_TOUCH)
}

/// A real right-click on `resp` (never a finger).
pub fn right_clicked(ctx: &egui::Context, resp: &egui::Response) -> bool {
    resp.clicked_by(egui::PointerButton::Secondary) && !resp.long_touched() && !recent(ctx)
}
