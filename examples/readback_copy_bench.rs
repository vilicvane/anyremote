//! Isolate CPU allocation/row-copy cost. This does not exercise GPU Map or WGC.
use std::{hint::black_box, time::Instant};

#[inline(never)]
fn copy(source: &[u8], row: usize, zero_first: bool) -> Vec<u8> {
    let mut target: Vec<u8> = Vec::new();
    target.try_reserve_exact(source.len()).unwrap();
    if zero_first {
        target.resize(source.len(), 0);
    }
    for y in 0..source.len() / row {
        unsafe {
            std::ptr::copy_nonoverlapping(
                source.as_ptr().add(y * row),
                target.as_mut_ptr().add(y * row),
                row,
            );
        }
    }
    // The complete reserved allocation has been initialized by row copies.
    unsafe { target.set_len(source.len()) };
    target
}

fn main() {
    let mut results = vec![];
    for (width, height) in [(1600, 1000), (3840, 2064)] {
        let source = vec![127; width * height * 4];
        for zero_first in [true, false] {
            let mut durations = vec![];
            for n in 0..24 {
                let start = Instant::now();
                let target = black_box(copy(black_box(&source), width * 4, zero_first));
                let us = start.elapsed().as_micros();
                assert_eq!(target, source);
                if n >= 4 {
                    durations.push(us);
                }
            }
            durations.sort_unstable();
            results.push(serde_json::json!({"width":width,"height":height,"zero_first":zero_first,"samples":durations.len(),"p50_us":durations[durations.len()/2],"p95_us":durations[durations.len()*95/100]}));
        }
    }
    println!(
        "{}",
        serde_json::json!({"debug_assertions":cfg!(debug_assertions),"scope":"CPU allocation and row copies only, synthetic bytes, no capture or GPU", "results":results})
    );
}
