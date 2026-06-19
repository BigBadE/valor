//! V8 engine smoke test: prove the embedded engine compiles, links, and runs JS.

use rewrite_js::JsEngine;

#[test]
fn eval_arithmetic() {
    let mut engine = JsEngine::new().expect("engine");
    let out = engine.eval("1 + 2 * 3").expect("eval");
    assert_eq!(out, "7");
}

#[test]
fn eval_string_ops() {
    let mut engine = JsEngine::new().expect("engine");
    let out = engine
        .eval("['a','b','c'].map(s => s.toUpperCase()).join('-')")
        .expect("eval");
    assert_eq!(out, "A-B-C");
}
