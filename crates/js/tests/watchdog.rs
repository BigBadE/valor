//! The runaway-script watchdog must abort an infinite JS loop via V8 execution
//! termination, bounding total JS time so a page can never hang the engine.

use rewrite_js::JsEngine;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[test]
fn watchdog_terminates_infinite_loop() {
    let mut engine = JsEngine::new().expect("engine");
    let handle = engine.isolate_handle();
    let finished = Arc::new(AtomicBool::new(false));
    let watchdog = {
        let finished = finished.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !finished.load(Ordering::Relaxed) {
                if Instant::now() >= deadline {
                    handle.terminate_execution();
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        })
    };

    let start = Instant::now();
    let _ = engine.eval("var x = 0; while (true) { x++; }");
    let elapsed = start.elapsed();

    finished.store(true, Ordering::Relaxed);
    watchdog.join().expect("join");
    engine.cancel_terminate();

    assert!(
        elapsed < Duration::from_secs(8),
        "watchdog should have terminated the loop near the 2s deadline; took {elapsed:?}"
    );

    // The isolate must be reusable after cancel_terminate.
    let ok = engine.eval("1 + 1").expect("post-terminate eval");
    assert_eq!(ok, "2", "isolate runs JS again after cancel_terminate");
}
