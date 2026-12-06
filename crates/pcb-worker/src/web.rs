//! Glue between a Web Worker and the [`Engine`]: messages in, work in
//! slices of about [`SLICE_MS`], messages out.

use std::cell::{Cell, RefCell};

use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{DedicatedWorkerGlobalScope, MessageEvent};

use crate::{decode, encode, Engine, Request, Response};

/// How long one slice of work may run before the worker reads messages.
pub const SLICE_MS: f64 = 12.0;

thread_local! {
    static ENGINE: RefCell<Engine> = RefCell::new(Engine::new());
    static SCHEDULED: Cell<bool> = const { Cell::new(false) };
    static TICK: RefCell<Option<Closure<dyn FnMut()>>> = const { RefCell::new(None) };
}

fn scope() -> DedicatedWorkerGlobalScope {
    js_sys::global().unchecked_into()
}

fn post(r: &Response) {
    let _ = scope().post_message(&JsValue::from_str(&encode(r)));
}

/// Start listening; called once when the worker's wasm has loaded.
pub fn serve() {
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(|e: MessageEvent| {
        let Some(text) = e.data().as_string() else {
            return;
        };
        match decode::<Request>(&text) {
            Ok(req) => ENGINE.with(|en| en.borrow_mut().handle(req)),
            Err(message) => post(&Response::Error { message }),
        }
        schedule();
    });
    scope().set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();
    TICK.with(|t| *t.borrow_mut() = Some(Closure::new(tick)));
    post(&Response::Ready);
}

/// Run a slice soon if there is work; a timeout lets messages in between.
fn schedule() {
    if SCHEDULED.get() || !ENGINE.with(|en| en.borrow().has_work()) {
        return;
    }
    SCHEDULED.set(true);
    TICK.with(|t| {
        if let Some(cb) = t.borrow().as_ref() {
            let _ = scope().set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.as_ref().unchecked_ref(),
                0,
            );
        }
    });
}

fn tick() {
    SCHEDULED.set(false);
    let start = js_sys::Date::now();
    let out = ENGINE.with(|en| {
        en.borrow_mut()
            .work(|| js_sys::Date::now() - start < SLICE_MS)
    });
    for r in &out {
        post(r);
    }
    schedule();
}
