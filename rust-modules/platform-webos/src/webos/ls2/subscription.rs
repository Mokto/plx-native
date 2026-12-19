//! Generic worker-owned LS2 subscription (`LSCall`), mirroring `ls2::uri`'s single-owner model.
//!
//! **One worker owns the bus handle.** [`Subscription::start`] spawns a thread that registers an
//! anonymous LS2 client on its own glib context, submits one `LSCall`, waits for notifications by
//! pumping that context every [`PUMP_EVERY`], and cancels + unregisters when dropped. The caller
//! never touches the `LSHandle` and `poll()` / `Drop` never block on the bus.
//!
//! If `LSUnregister` is refused by the hub, both the callback context box and the `Registration`
//! are intentionally leaked (matching `ls2::uri`) so no live firmware callback can dereference
//! freed storage.
use super::{
    error_text, g_main_context_iteration, register, LSCall, LSCallCancel, LSError, LSErrorFree,
    LSErrorInit, LSMessageGetPayload, Registration,
};
use std::ffi::{CStr, CString};
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const PUMP_EVERY: Duration = Duration::from_millis(5);
const PUMP_ROUNDS: usize = 64;

/// Why [`Subscription::start`] did not yield an initial reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubFail {
    /// Registration or `LSCall` failed before any reply could arrive.
    Setup,
    /// The worker exited or could not be spawned before delivering an initial reply.
    Disconnected,
    /// The initial-reply budget elapsed without a message.
    Timeout,
}

/// Non-blocking poll result from [`Subscription::poll`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Poll {
    /// A new message arrived since `start` or the previous `Message`.
    Message(String),
    /// Subscription is still running and no newer message has arrived.
    Idle,
    /// The subscription worker terminated (hub drop, forced close, or stop).
    Closed,
}

struct Slot {
    initial: Option<Result<String, SubFail>>,
    latest: Option<String>,
    unseen: bool,
    closed: bool,
}

struct Shared {
    slot: Mutex<Slot>,
    ready: Condvar,
}

struct CallbackCtx {
    shared: Arc<Shared>,
}

/// Handle to a running LS2 subscription. Dropping it asks the worker to cancel and unregister
/// without blocking the caller.
pub struct Subscription {
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
}

impl Subscription {
    /// Start an LS2 subscription for `(uri, payload)` and wait up to `first_reply_budget` for the
    /// initial reply. Blocks the calling thread (worker-only).
    pub fn start(
        uri: &str,
        payload: &str,
        first_reply_budget: Duration,
        #[cfg(feature = "devtriggers")] drop_trigger: Option<&'static str>,
    ) -> Result<(Self, String), SubFail> {
        let _block = plx_base::task::assert_may_block(
            const { &plx_base::task::BlockingLabel::new("LS2 subscription start") },
        );
        let uri_c = CString::new(uri).map_err(|_| SubFail::Setup)?;
        let payload_c = CString::new(payload).map_err(|_| SubFail::Setup)?;
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot {
                initial: None,
                latest: None,
                unseen: false,
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let worker_stop = Arc::clone(&stop);
        let worker_shared = Arc::clone(&shared);
        let spawned = plx_base::task::spawn("ls2sub", move || {
            run(
                uri_c,
                payload_c,
                worker_stop,
                worker_shared,
                #[cfg(feature = "devtriggers")]
                drop_trigger,
            );
        });
        if spawned.is_none() {
            return Err(SubFail::Disconnected);
        }

        let deadline = Instant::now() + first_reply_budget;
        let initial = {
            let mut guard = shared.slot.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if let Some(res) = guard.initial.take() {
                    break Some(res);
                }
                if guard.closed {
                    break Some(Err(SubFail::Disconnected));
                }
                let now = Instant::now();
                if now >= deadline {
                    break None;
                }
                let (next, _) = shared
                    .ready
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .unwrap_or_else(|p| p.into_inner());
                guard = next;
            }
        };

        match initial {
            Some(Ok(first)) => Ok((Self { stop, shared }, first)),
            Some(Err(err)) => {
                stop.store(true, Ordering::Release);
                Err(err)
            }
            None => {
                stop.store(true, Ordering::Release);
                Err(SubFail::Timeout)
            }
        }
    }

    /// Non-blocking read of the latest unseen notification, if any.
    pub fn poll(&self) -> Poll {
        let mut guard = self.shared.slot.lock().unwrap_or_else(|p| p.into_inner());
        if guard.unseen {
            guard.unseen = false;
            return Poll::Message(guard.latest.clone().unwrap_or_default());
        }
        if guard.closed {
            return Poll::Closed;
        }
        Poll::Idle
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

extern "C" fn on_message(_handle: *mut c_void, message: *mut c_void, context: *mut c_void) -> bool {
    if context.is_null() || message.is_null() {
        return true;
    }
    // SAFETY: `context` is the worker-owned `CallbackCtx` box, kept alive until after the
    // registration is unregistered (or leaked if unregister fails).
    let ctx = unsafe { &*(context as *const CallbackCtx) };
    let payload = unsafe { LSMessageGetPayload(message) };
    let text = if payload.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(payload) }.to_string_lossy().into_owned()
    };
    let mut guard = ctx.shared.slot.lock().unwrap_or_else(|p| p.into_inner());
    if guard.initial.is_none() && guard.latest.is_none() {
        guard.latest = Some(text.clone());
        guard.initial = Some(Ok(text));
        ctx.shared.ready.notify_all();
    } else {
        guard.latest = Some(text);
        guard.unseen = true;
    }
    true
}

fn pump(registration: &Registration) {
    for _ in 0..PUMP_ROUNDS {
        if unsafe { g_main_context_iteration(registration.context, 0) } == 0 {
            break;
        }
    }
}

fn finish_with_error(shared: &Shared, err: SubFail) {
    let mut guard = shared.slot.lock().unwrap_or_else(|p| p.into_inner());
    if guard.initial.is_none() && guard.latest.is_none() {
        guard.initial = Some(Err(err));
    }
    guard.closed = true;
    shared.ready.notify_all();
}

fn run(
    uri: CString,
    payload: CString,
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
    #[cfg(feature = "devtriggers")] drop_trigger: Option<&'static str>,
) {
    let mut registration = match register() {
        Ok(reg) => reg,
        Err(fail) => {
            plx_base::eventlog::log(&format!("ls2sub: register failed ({fail})"));
            finish_with_error(&shared, SubFail::Setup);
            return;
        }
    };
    let ctx = Box::new(CallbackCtx { shared: Arc::clone(&shared) });
    let mut token: libc::c_ulong = 0;
    let mut error: LSError = unsafe { std::mem::zeroed() };
    unsafe { LSErrorInit(&mut error) };
    let called = unsafe {
        LSCall(
            registration.handle,
            uri.as_ptr(),
            payload.as_ptr(),
            on_message,
            &*ctx as *const CallbackCtx as *mut c_void,
            &mut token,
            &mut error,
        )
    };
    if !called {
        let detail = error_text(&error);
        unsafe { LSErrorFree(&mut error) };
        plx_base::eventlog::log(&format!("ls2sub: LSCall failed ({detail})"));
        let released = registration.unregister();
        if !released {
            std::mem::forget(ctx);
            std::mem::forget(registration);
        }
        finish_with_error(&shared, SubFail::Setup);
        return;
    }
    unsafe { LSErrorFree(&mut error) };

    #[cfg(feature = "devtriggers")]
    let mut tick: u32 = 0;

    while !stop.load(Ordering::Acquire) {
        pump(&registration);
        #[cfg(feature = "devtriggers")]
        if let Some(name) = drop_trigger {
            tick = tick.wrapping_add(1);
            if tick % 10 == 0 && plx_base::devtrig::flag(name) {
                plx_base::eventlog::log("ls2sub: devtrigger closed sound output watch");
                break;
            }
        }
        std::thread::sleep(PUMP_EVERY);
    }

    if token != 0 {
        let mut cancel_err: LSError = unsafe { std::mem::zeroed() };
        unsafe { LSErrorInit(&mut cancel_err) };
        let _ = unsafe { LSCallCancel(registration.handle, token, &mut cancel_err) };
        unsafe { LSErrorFree(&mut cancel_err) };
    }
    let released = registration.unregister();
    if !released {
        std::mem::forget(ctx);
        std::mem::forget(registration);
    }
    let mut guard = shared.slot.lock().unwrap_or_else(|p| p.into_inner());
    guard.closed = true;
    shared.ready.notify_all();
}
