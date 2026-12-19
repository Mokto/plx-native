//! Active sound-output subscription for receiver passthrough on webOS.
//!
//! On webOS 5 and 6, subscribes to `luna://com.webos.service.audio/getSoundOutput` (`{"subscribe":true}`),
//! which reports the television's active audio output (and notifies when an AVR powers off or the
//! viewer switches to TV speakers).
//!
//! On webOS < 5 (the W19H 4.10.2 dev set lacks `getSoundOutput`), `getSystemSettings` reports the
//! *configured* output rather than the active output, so subscribing to it is compiled ONLY under
//! `devtriggers` for the W19H verification rig and never used on webOS 5/6 or release builds.
//!
//! Gated out of `hosted-entry` (LG Store / webOS 26), where receiver passthrough is not offered.

use plx_os::tv::sound::{WatchStart, WatchStatus};

#[cfg(not(test))]
mod live {
    use super::{WatchStart, WatchStatus};
    use crate::webos::ls2::subscription::{Poll, SubFail, Subscription};
    use plx_os::tv::sound::{parse_active_output, reply_refused};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const FIRST_REPLY_BUDGET: Duration = Duration::from_millis(300);

    struct ActiveWatch {
        sub: Subscription,
        parser: fn(&str) -> Option<String>,
        last_output: String,
    }

    static WATCH: Mutex<Option<ActiveWatch>> = Mutex::new(None);

    pub(super) fn start() -> WatchStart {
        stop();
        let major = plx_os::tv::device::info().major;
        let Some((uri, payload, parser)) = watch_target(major) else {
            return WatchStart::Unavailable;
        };
        let started = Instant::now();
        let started_sub = Subscription::start(
            uri,
            payload,
            FIRST_REPLY_BUDGET,
            #[cfg(feature = "devtriggers")]
            Some("soundwatch-drop"),
        );
        match started_sub {
            Ok((sub, first_raw)) => {
                let ms = started.elapsed().as_millis();
                if let Some(name) = parser(&first_raw) {
                    plx_base::eventlog::log(&format!(
                        "sound watch: active output {name} ({ms}ms)"
                    ));
                    let mut guard = WATCH.lock().unwrap_or_else(|p| p.into_inner());
                    *guard = Some(ActiveWatch {
                        sub,
                        parser,
                        last_output: name.clone(),
                    });
                    WatchStart::Active(name)
                } else if reply_refused(&first_raw) {
                    plx_base::eventlog::log(&format!(
                        "sound watch: subscription refused ({ms}ms)"
                    ));
                    drop(sub);
                    WatchStart::Refused
                } else {
                    plx_base::eventlog::log(&format!(
                        "sound watch: initial reply unreadable ({ms}ms)"
                    ));
                    drop(sub);
                    WatchStart::Unavailable
                }
            }
            Err(SubFail::Setup) => {
                plx_base::eventlog::log("sound watch: LS2 setup refused");
                WatchStart::Refused
            }
            Err(SubFail::Disconnected) => {
                plx_base::eventlog::log("sound watch: worker disconnected before initial reply");
                WatchStart::Disconnected
            }
            Err(SubFail::Timeout) => {
                plx_base::eventlog::log(&format!(
                    "sound watch: timed out after {}ms",
                    started.elapsed().as_millis()
                ));
                WatchStart::Unavailable
            }
        }
    }

    pub(super) fn stop() {
        let prev = {
            let mut guard = WATCH.lock().unwrap_or_else(|p| p.into_inner());
            guard.take()
        };
        drop(prev);
    }

    pub(super) fn poll() -> WatchStatus {
        let mut dropped = None;
        let status = {
            let mut guard = WATCH.lock().unwrap_or_else(|p| p.into_inner());
            let Some(active) = guard.as_mut() else {
                return WatchStatus::Disconnected;
            };
            match active.sub.poll() {
                Poll::Idle => WatchStatus::Unchanged,
                Poll::Closed => {
                    dropped = guard.take();
                    WatchStatus::Disconnected
                }
                Poll::Message(raw) => match (active.parser)(&raw) {
                    Some(name) => {
                        if name == active.last_output {
                            WatchStatus::Unchanged
                        } else {
                            plx_base::eventlog::log(&format!(
                                "sound watch: output changed {} -> {name}",
                                active.last_output
                            ));
                            active.last_output = name.clone();
                            WatchStatus::Active(name)
                        }
                    }
                    None => {
                        plx_base::eventlog::log(if reply_refused(&raw) {
                            "sound watch: subscription revoked"
                        } else {
                            "sound watch: notification unreadable — failing closed"
                        });
                        dropped = guard.take();
                        WatchStatus::Refused
                    }
                },
            }
        };
        drop(dropped);
        status
    }

    fn watch_target(major: u32) -> Option<(&'static str, &'static str, fn(&str) -> Option<String>)> {
        if major >= 5 {
            Some((
                "luna://com.webos.service.audio/getSoundOutput",
                r#"{"subscribe":true}"#,
                parse_active_output,
            ))
        } else {
            #[cfg(feature = "devtriggers")]
            {
                Some((
                    "luna://com.webos.settingsservice/getSystemSettings",
                    r#"{"category":"sound","keys":["soundOutput"],"subscribe":true}"#,
                    plx_os::tv::sound::parse_output,
                ))
            }
            #[cfg(not(feature = "devtriggers"))]
            {
                None
            }
        }
    }
}

#[cfg(not(test))]
pub fn start() -> WatchStart {
    live::start()
}

#[cfg(test)]
pub fn start() -> WatchStart {
    WatchStart::Unavailable
}

#[cfg(not(test))]
pub fn stop() {
    live::stop();
}

#[cfg(test)]
pub fn stop() {}

#[cfg(not(test))]
pub fn poll() -> WatchStatus {
    live::poll()
}

#[cfg(test)]
pub fn poll() -> WatchStatus {
    WatchStatus::Disconnected
}
