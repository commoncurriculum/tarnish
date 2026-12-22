//! The base of a Rustler NIF on tarnish, shared by tarnish's own (`tarnish_elixir`) and an
//! application's:
//!
//! - tarnish's ProseMirror functions, which `Tarnish` calls;
//! - [`convert`]: `Tarnish.Bridge`'s `convert/1` and `convert_light/1`, which answer its requests
//!   with the conversions an application's NIF serves;
//! - terms read as the JSON values Jason encodes them as, and values and nodes made into the
//!   terms Jason decodes from their JSON;
//! - calls on the caller's own scheduler, which answer `:dirty` when they have more work than
//!   that takes on;
//! - mimalloc as the NIF's allocator, unless the `mimalloc` feature is off;
//! - `parity`, with the `parity` feature: the tools that hold an application's NIF to its Node
//!   worker, for its examples.
//!
//! A crate that depends on this one has its `rustler::init!` register those functions with its
//! own, so the module that loads its NIF declares them (`use Tarnish.NIF`), and its load hook
//! calls [`load`].

#![forbid(unsafe_code)]

mod articulated;
mod budget;
pub mod convert;
mod doc;
mod etf;
mod html;
#[cfg(feature = "parity")]
pub mod parity;
mod prosemirror;
mod share;
mod term;
mod view;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use rustler::{Encoder, Env, Term};

use convert::Conversions;

mod atoms {
    rustler::atoms! {
        dirty,
    }
}

/// Bounded worker pool shared by batch NIFs so parallel work obeys the thread count passed to
/// [`load`] instead of oversubscribing Rayon's global pool. `None` when parallelism <= 1 (runs
/// inline on the dirty CPU scheduler without spawning an idle thread).
static BATCH_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

pub(crate) fn batch_pool() -> Option<&'static rayon::ThreadPool> {
    BATCH_POOL
        .get_or_init(|| {
            let fallback = std::thread::available_parallelism()
                .map(|n| (n.get() / 2).clamp(1, 4))
                .unwrap_or(1);
            if fallback <= 1 {
                None
            } else {
                try_build_batch_pool(fallback).ok()
            }
        })
        .as_ref()
}

fn try_build_batch_pool(threads: usize) -> Result<rayon::ThreadPool, rayon::ThreadPoolBuildError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|index| format!("tarnish-batch-{index}"))
        .build()
}

/// What a call may take on: its terms' weight, as [`term::Reader`] weighs them, and its time,
/// for work that checks the time as it goes.
#[derive(Clone, Copy)]
pub(crate) struct Budget {
    pub(crate) weight: usize,
    pub(crate) time: Option<Duration>,
}

/// A light call's: about half a millisecond, well within the millisecond a process's timeslice
/// is.
pub(crate) const LIGHT: Budget = Budget {
    weight: 8_192,
    time: Some(Duration::from_micros(500)),
};

pub(crate) const UNLIMITED: Budget = Budget {
    weight: usize::MAX,
    time: None,
};

/// Runs a call on the caller's own scheduler. Handing the process to a dirty scheduler and back
/// takes about as long as a light call. The time the call takes counts against the process's
/// timeslice, which the VM balances its schedulers' load by.
pub(crate) fn light<'a, T>(env: Env<'a>, call: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let answer = call();
    // A timeslice is about a millisecond.
    let used = started.elapsed().as_micros() / 10;
    rustler::schedule::consume_timeslice(env, used.clamp(1, 100) as i32);
    answer
}

/// A light call's answer when it has more work than it takes on, for the caller to make the call
/// again on a dirty scheduler.
pub(crate) fn dirty(env: Env) -> Term {
    atoms::dirty().encode(env)
}

/// A NIF's `load`: `use Tarnish.NIF` gives as the load info the count of threads a batch of
/// conversions runs on, a hashmap and the key of the first entry `Map.to_list` gives of it, and
/// an application's NIF serves its conversions, which `convert/1` and `convert_light/1` answer
/// with.
///
/// Load info of the count alone, as `use Tarnish.NIF` gave it before, leaves a large map read in
/// OTP 25's order.
pub fn load(_env: Env, info: Term, conversions: Option<&'static dyn Conversions>) -> bool {
    let threads = match info.decode::<(usize, Term, Term)>() {
        Ok((threads, probe, first)) if term::learn_map_order(probe, first) => threads,
        Ok(_) => return false,
        Err(_) => match info.decode::<usize>() {
            Ok(threads) => threads,
            Err(_) => return false,
        },
    };
    if BATCH_POOL.get().is_none() {
        let batch_threads = (threads / 2).clamp(1, 4);
        let pool = if batch_threads <= 1 {
            None
        } else {
            try_build_batch_pool(batch_threads).ok()
        };
        let _ = BATCH_POOL.set(pool);
    }
    if let Some(conversions) = conversions {
        convert::serve(conversions, threads);
    }
    true
}

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
