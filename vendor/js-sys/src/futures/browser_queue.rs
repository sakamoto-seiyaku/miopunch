use alloc::{collections::VecDeque, rc::Rc};
use core::{
    cell::{Cell, RefCell},
    panic::AssertUnwindSafe,
};
use wasm_bindgen::{prelude::*, JsError};

use super::task::Task;
use crate::{Function, Promise};

// Borrow the RAIL 60 Hz frame's application budget, leaving the rest of the
// frame for the browser: https://web.dev/articles/rail#animation-produce-a-frame-in-10ms
// This only bounds cooperative batches; it cannot preempt a single poll.
const READY_WORK_BUDGET_MS: f64 = 10.0;

#[wasm_bindgen]
extern "C" {
    type MessageChannel;
    #[wasm_bindgen(constructor)]
    fn new() -> MessageChannel;
    #[wasm_bindgen(method, getter)]
    fn port1(this: &MessageChannel) -> MessagePort;
    #[wasm_bindgen(method, getter)]
    fn port2(this: &MessageChannel) -> MessagePort;

    type MessagePort;
    #[wasm_bindgen(method, setter, js_name = onmessage)]
    fn set_onmessage(
        this: &MessagePort,
        callback: &Closure<dyn FnMut(JsValue) -> Result<(), JsError>>,
    );
    #[wasm_bindgen(method, js_name = postMessage)]
    fn post_message(this: &MessagePort, value: &JsValue);

    fn queueMicrotask(callback: &Closure<dyn FnMut(JsValue) -> Result<(), JsError>>);
    type Global;
    #[wasm_bindgen(method, getter, js_name = queueMicrotask)]
    fn queue_microtask_property(this: &Global) -> JsValue;
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn performance_now() -> f64;
}

pub(crate) struct Queue {
    tasks: RefCell<VecDeque<Rc<Task>>>,
    // Also true while draining: wakes during a poll must not post a second
    // callback or bypass a host turn chosen at the end of the batch.
    scheduled: Cell<bool>,
    ready_work_ms: Cell<f64>,
    last_completed_ms: Cell<f64>,
    callback: Closure<dyn FnMut(JsValue) -> Result<(), JsError>>,
    turn: MessageChannel,
    microtask_fallback: Option<Promise>,
}

impl Queue {
    fn new() -> Self {
        let run = AssertUnwindSafe(Closure::<dyn Fn()>::new(|| Self::with(Self::run_batch)));
        let callback = Closure::new(move |_| {
            let started = performance_now();
            // Catch at the JS boundary so traps without Rust unwinding also
            // restore the queue. Rethrow the original exception afterwards.
            let result = run
                .as_ref()
                .unchecked_ref::<Function>()
                .call0(&JsValue::UNDEFINED);
            Self::with(|queue| queue.finish_batch(started));
            if let Err(exception) = result {
                wasm_bindgen::throw_val(exception);
            }
            Ok(())
        });
        let channel = MessageChannel::new();
        channel.port1().set_onmessage(&callback);
        let has_queue_microtask = crate::global()
            .unchecked_into::<Global>()
            .queue_microtask_property()
            .is_function();

        Self {
            tasks: RefCell::default(),
            scheduled: Cell::new(false),
            ready_work_ms: Cell::new(0.0),
            last_completed_ms: Cell::new(f64::NEG_INFINITY),
            callback,
            turn: channel,
            microtask_fallback: (!has_queue_microtask)
                .then(|| Promise::resolve(&JsValue::UNDEFINED)),
        }
    }

    fn schedule(&self) {
        if self.scheduled.replace(true) {
            return;
        }
        // Keep sparse work on the fast path, even after a previous burst.
        if performance_now() - self.last_completed_ms.get() >= READY_WORK_BUDGET_MS {
            self.ready_work_ms.set(0.0);
        }
        if self.ready_work_ms.get() >= READY_WORK_BUDGET_MS {
            self.ready_work_ms.set(0.0);
            self.turn.port2().post_message(&JsValue::UNDEFINED);
        } else if let Some(promise) = &self.microtask_fallback {
            let _ = promise.then_map(&self.callback);
        } else {
            queueMicrotask(&self.callback);
        }
    }

    fn run_batch(&self) {
        let remaining = READY_WORK_BUDGET_MS - self.ready_work_ms.get();
        let deadline = performance_now() + remaining;
        // Poll only the tasks ready at the start; wakes enqueue for a later batch.
        let ready = self.tasks.borrow().len();
        for _ in 0..ready {
            let task = self.tasks.borrow_mut().pop_front().expect("ready task");
            task.run();
            if performance_now() >= deadline {
                break;
            }
        }
    }

    fn finish_batch(&self, started: f64) {
        let end = performance_now();
        self.ready_work_ms
            .set(self.ready_work_ms.get() + (end - started));
        self.last_completed_ms.set(end);
        self.scheduled.set(false);
        if !self.tasks.borrow().is_empty() {
            self.schedule();
        }
    }

    pub(crate) fn schedule_task(&self, task: Rc<Task>) {
        self.tasks.borrow_mut().push_back(task);
        self.schedule();
    }

    #[cfg(not(target_feature = "atomics"))]
    pub(crate) fn push_task(&self, task: Rc<Task>) {
        self.schedule_task(task);
    }

    pub(crate) fn with<R>(f: impl FnOnce(&Self) -> R) -> R {
        use wasm_bindgen::__rt::LazyCell;

        #[cfg_attr(target_feature = "atomics", thread_local)]
        static QUEUE: LazyCell<Queue> = LazyCell::new(Queue::new);

        f(&QUEUE)
    }
}
