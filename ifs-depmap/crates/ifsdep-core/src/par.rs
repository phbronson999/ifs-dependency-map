//! Runs independent work on every core, keeping the results in input order so the index
//! comes out the same as a single-threaded run.

use std::sync::atomic::{AtomicUsize, Ordering};

/// `f(i, &items[i])` for every item, spread over all cores; results in input order. `go` is
/// asked before each item: once it says false, the remaining items are skipped (`None`).
pub fn map<T: Sync, R: Send>(items: &[T], go: &(dyn Fn() -> bool + Sync), f: &(dyn Fn(usize, &T) -> R + Sync)) -> Vec<Option<R>> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let mut out: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    while go() {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        mine.push((i, f(i, item)));
                    }
                    mine
                })
            })
            .collect();
        for w in workers {
            for (i, r) in w.join().expect("a worker thread panicked") {
                out[i] = Some(r);
            }
        }
    });
    out
}
