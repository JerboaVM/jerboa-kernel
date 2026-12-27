//! Pure computation, timed: milliseconds of a round (the median of seven,
//! after a warm-up) and the result, which must be the same everywhere.

use std::time::Instant;

use cpubench::KERNELS;

fn main() {
    let only = std::env::args().nth(1);
    for (i, (name, ..)) in KERNELS.iter().enumerate() {
        if only.as_deref().is_some_and(|o| o != i.to_string()) {
            continue;
        }
        let started = Instant::now();
        let result = cpubench::run(i as u32);
        let first = started.elapsed().as_secs_f64() * 1e3;
        let mut times: Vec<f64> = (0..7)
            .map(|_| {
                let started = Instant::now();
                assert_eq!(cpubench::run(i as u32), result);
                started.elapsed().as_secs_f64() * 1e3
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!(
            "cpu: {name:24} {:9.2} ms  (first {first:.2})  {result:016x}",
            times[3]
        );
    }
}
