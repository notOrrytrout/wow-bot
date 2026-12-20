//! Timings are scoped to one synchronous planner call on a blocking worker.
use serde::Serialize;
use std::{cell::RefCell, time::Instant};

#[derive(Default, Serialize)]
pub struct RouteTimings {
    pub polygon_search_us: u64,
    pub smoothing_us: u64,
    pub collision_validation_us: u64,
    pub surface_projection_us: u64,
    pub corridor_polygons: usize,
    pub total_us: u64,
}
thread_local! {static CURRENT:RefCell<RouteTimings>=RefCell::default();}

pub fn measure_route<T>(plan: impl FnOnce() -> T) -> (T, RouteTimings) {
    let previous = CURRENT.take();
    let start = Instant::now();
    let result = plan();
    let mut metrics = CURRENT.replace(previous);
    metrics.total_us = start.elapsed().as_micros() as u64;
    (result, metrics)
}

pub(crate) fn measure<T>(stage: fn(&mut RouteTimings) -> &mut u64, work: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = work();
    CURRENT.with_borrow_mut(|metrics| *stage(metrics) += start.elapsed().as_micros() as u64);
    result
}

pub(crate) fn corridor(size: usize) {
    CURRENT.with_borrow_mut(|metrics| metrics.corridor_polygons += size);
}
