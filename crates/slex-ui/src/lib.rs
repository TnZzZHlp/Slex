#![forbid(unsafe_code)]

pub mod components;
pub mod icons;
pub mod logging;
pub mod shell;
pub mod state;
pub mod theme;
pub mod updater;
pub mod views;
pub mod windows;

use rune::{CloseResponse, Tx};

use crate::state::SlexAppState;

pub fn poll(s: &mut SlexAppState, now: f64, tx: &mut Tx) -> bool {
    s.poll_tick_with_tx(now, Some(tx))
}

pub fn on_mini_close_request(s: &mut SlexAppState, tx: &mut Tx) -> CloseResponse {
    if s.has_global_recovery_entry && !s.is_demo_scene {
        if let Some(w) = &s.mini_window {
            w.hide();
        }
        CloseResponse::Defer
    } else {
        tx.quit();
        CloseResponse::Close
    }
}
