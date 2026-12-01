use std::{future::poll_fn, task::Poll};

use js_sys::Function;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub fn enqueue_callback(callback: Function) {
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(exception) = callback.call0(&JsValue::UNDEFINED) {
            wasm_bindgen::throw_val(exception);
        }
    });
}

#[wasm_bindgen]
pub async fn run_ready_work(polls: u32, work_ms: f64, first_poll: Function) {
    let clock = web_sys::window().unwrap().performance().unwrap();
    let mut remaining = polls;
    poll_fn(|cx| {
        if remaining == polls {
            first_poll.call0(&JsValue::UNDEFINED).unwrap();
        }
        let started = clock.now();
        while clock.now() - started < work_ms {}
        remaining -= 1;
        if remaining == 0 {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}
