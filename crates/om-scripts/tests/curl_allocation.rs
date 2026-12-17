//! Insert from URL (step 160) measures the text its data's variables add
//! where it is stored (`runtime::curl::data_sizes`), so a request refused
//! for its size copies none of it: the refusal allocates nothing near the
//! text it refuses.
//!
//! The counting allocator is this binary's, and this is its only test.

use std::alloc::System;

use om_calc::eval::CalcHost;
use om_calc::Value;
use om_scripts::runtime::*;
use om_scripts::{flag, Calculation, Script, ScriptStep};
use stats_alloc::{Region, StatsAlloc, INSTRUMENTED_SYSTEM};

#[global_allocator]
static GLOBAL: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

const MIB: usize = 1 << 20;

fn calc(host: &MemoryScriptHost, text: &str) -> Calculation {
    let ctx = om_formula::Context::new(host.names());
    let compiled = om_formula::compile(text, &ctx).unwrap();
    Calculation::new(
        Some(om_formula::formatted::encode(&compiled.tokens)),
        om_formula::polish::encode(&compiled.expr),
    )
}

#[test]
fn a_request_refused_for_its_size_copies_no_text() {
    let mut h = MemoryScriptHost::en_us();
    // 257 uses of 1 MiB pass the 256 MiB limit.
    let mut insert = ScriptStep::new(160);
    insert.set_flag(flag::SELECT_ALL | flag::NO_INTERACT, true);
    insert.set_variable_target(0, "$r");
    insert.set_calculation(0, Some(&calc(&h, "\"http://example.org\"")));
    let options = format!("\"{}\"", "-d @$$s ".repeat(257));
    insert.set_calculation(1, Some(&calc(&h, &options)));
    let mut error = ScriptStep::new(141);
    error.set_text(0, Some("$$error"));
    error.set_calculation(1, Some(&calc(&h, "Get ( LastError )")));
    let mut script = Script {
        id: 1,
        name: "URL".into(),
        ..Default::default()
    };
    script.insert_steps(0, vec![insert, error]).unwrap();
    h.add_script(0, script);
    let mut rt = Runtime::default();
    rt.globals(0).set("$$s", 1, Value::text("x".repeat(MIB)));

    let mut run = || {
        rt.perform_script(&mut h, ScriptCall::new(0, 1)).unwrap();
        rt.run(&mut h);
    };
    // The first run loads what the runtime loads once.
    run();
    let region = Region::new(GLOBAL);
    run();
    let allocated = region.change().bytes_allocated;

    let error = match rt.globals(0).get("$$error", 1) {
        Some(Value::Number(n)) => n.to_i64(),
        _ => None,
    };
    assert_eq!(error, Some(3));
    assert!(h.urls.is_empty());
    assert!(
        allocated < MIB / 4,
        "{allocated} bytes allocated to refuse 257 uses of 1 MiB"
    );
}
