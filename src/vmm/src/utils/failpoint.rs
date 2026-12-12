// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Named failure points for the in-place reset lifecycle (test builds only:
//! outside `cfg(test)` only the macro exists, and it expands to nothing).
//!
//! `failpoint!("name", error)` at a fallible step makes the step fail with
//! `error` when the test armed it to. The macro expands to nothing outside
//! `cfg(test)`, so release code is unchanged. A test calls [`arm`]`(n)`: the
//! `n`-th point passed from then on (on this thread) fails, once. [`hits`]
//! counts the points passed since the last [`arm`] or [`disarm`], and
//! [`injected`] names the point that failed. Running an operation with
//! `n = 1, 2, ...` until it passes every point without a failure visits every
//! step at which it can fail (`reset::tests::test_failure_at_every_step`).
//!
//! The state is thread-local: points on other threads (a vCPU thread
//! handling a request) never fire, so a failing vCPU is modelled where its
//! reply is read by the fan-out.

#[cfg(test)]
use std::cell::Cell;

#[cfg(test)]
thread_local! {
    static COUNTDOWN: Cell<u32> = const { Cell::new(0) };
    static HITS: Cell<u32> = const { Cell::new(0) };
    static INJECTED: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// Make the `n`-th point passed from now on fail (`n >= 1`) and count points from zero.
#[cfg(test)]
pub(crate) fn arm(n: u32) {
    COUNTDOWN.with(|c| c.set(n));
    HITS.with(|h| h.set(0));
    INJECTED.with(|i| i.set(None));
}

/// Stop injecting; keep counting from zero.
#[cfg(test)]
pub(crate) fn disarm() {
    arm(0);
}

/// Points passed since [`arm`] or [`disarm`].
#[cfg(test)]
pub(crate) fn hits() -> u32 {
    HITS.with(Cell::get)
}

/// The point that failed since [`arm`], if any.
#[cfg(test)]
pub(crate) fn injected() -> Option<&'static str> {
    INJECTED.with(Cell::get)
}

/// Pass point `name`: true if it is the one to fail.
#[cfg(test)]
pub(crate) fn hit(name: &'static str) -> bool {
    HITS.with(|h| h.set(h.get() + 1));
    let fail = COUNTDOWN.with(|c| {
        let n = c.get();
        c.set(n.saturating_sub(1));
        n == 1
    });
    if fail {
        INJECTED.with(|i| i.set(Some(name)));
    }
    fail
}

/// Fail the enclosing function or closure with `$err` (an `Err` value of its
/// return type) if the test armed this point. Nothing outside `cfg(test)`.
#[allow(unused_macros)]
macro_rules! failpoint {
    ($name:expr, $err:expr) => {
        #[cfg(test)]
        if $crate::utils::failpoint::hit($name) {
            return Err($err);
        }
    };
}
#[allow(unused_imports)]
pub(crate) use failpoint;
