//! A frame-independent timer for the web build.
//!
//! Browsers stop `requestAnimationFrame` in hidden tabs, so anything driven only
//! from the egui frame (lease renewals, streamed tokens, inbox drain) stalls the
//! moment the tab is backgrounded. `setInterval` keeps firing there, though the
//! browser clamps it to once a second (and, after about five minutes hidden,
//! "intensive throttling" can stretch it to once a minute).

use wasm_bindgen::{JsCast as _, closure::Closure};

/// A running `setInterval`; dropping it clears the interval.
pub struct Ticker {
    handle: i32,
    _callback: Closure<dyn FnMut()>,
}

impl Ticker {
    /// Call `f` roughly every `period_ms` milliseconds.
    pub fn start(period_ms: i32, f: impl FnMut() + 'static) -> Option<Self> {
        let window = web_sys::window()?;
        let callback = Closure::<dyn FnMut()>::new(f);
        let handle = window
            .set_interval_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                period_ms,
            )
            .ok()?;
        Some(Self {
            handle,
            _callback: callback,
        })
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        if let Some(window) = web_sys::window() {
            window.clear_interval_with_handle(self.handle);
        }
    }
}
