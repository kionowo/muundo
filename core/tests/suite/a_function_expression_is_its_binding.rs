//! JavaScript: a function expression assigned to a property is the caller of
//! the calls in its body, under the name its entity carries — `app.set =
//! function set(…) {…}` is `app::set` — and `this.m()` in it reaches the `m`
//! the same object holds. express writes its whole application this way.

use muundo_core::models::CallResolution;

#[test]
fn express_s_application_object() {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-fn-expression-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lib")).unwrap();
    std::fs::write(
        dir.join("lib/application.js"),
        "var app = exports = module.exports = {};\n\
         \n\
         app.set = function set(setting, val) {\n\
         \x20 return this;\n\
         };\n\
         \n\
         app.enabled = function enabled(setting) {\n\
         \x20 return Boolean(this.set(setting));\n\
         };\n\
         \n\
         app.handle = function handle(req, res) {\n\
         \x20 [1].forEach(function (x) {\n\
         \x20\x20\x20 this.enabled('x');\n\
         \x20 });\n\
         };\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    let at = |line: u32| {
        report
            .call_edges
            .iter()
            .filter(|e| e.line_number == line)
            .map(|e| (e.caller.clone(), e.callee.clone(), e.resolution))
            .collect::<Vec<_>>()
    };
    assert!(
        at(8).iter().any(
            |(caller, callee, r)| caller == "lib/application.js::app::enabled"
                && callee == "lib/application.js::app::set"
                && *r == Some(CallResolution::InTree)
        ),
        "{:?}",
        at(8)
    );
    // An anonymous callback is a closure of the function around it, and its
    // calls are its own (phase P4 of the closures plan). Its `this` is
    // whoever calls it, not `app`: nothing binds it.
    assert_eq!(
        at(13),
        vec![(
            "lib/application.js::app::handle::<closure#1>".to_string(),
            "this.enabled".to_string(),
            Some(CallResolution::Undetermined)
        )],
    );
}
