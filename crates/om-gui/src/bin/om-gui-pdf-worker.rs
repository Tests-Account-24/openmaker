//! Reads one PDF request for `om-gui` in a process of its own, its
//! allocations capped (`om_calc::functions::pdf_worker`, #566); with
//! `--svg`, draws one report SVG picture (`om_gui::report::svg_worker`).
//! `om-gui` runs it from beside its own executable.
use std::alloc::System;
use std::process::ExitCode;

use cap::Cap;

#[global_allocator]
static ALLOCATOR: Cap<System> = Cap::new(System, usize::MAX);

fn main() -> ExitCode {
    // The worker refuses input it cannot bound by aborting (the allocator's
    // cap, a stack overflow). A core dump would first copy its memory, up
    // to the budget, to the system's crash handler, which the kernel can
    // wait for before the worker exits (systemd-coredump, at a low
    // priority), and keep the input's data on disk. A worker that is not
    // dumpable ends at once; a debugger can start it, but not attach to it.
    #[cfg(target_os = "linux")]
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let limit = |budget: usize| {
        ALLOCATOR
            .set_limit(ALLOCATOR.allocated().saturating_add(budget))
            .is_ok()
    };
    if std::env::args_os().nth(1).as_deref() == Some(om_gui::report::svg_worker::ARG.as_ref()) {
        return om_gui::report::svg_worker::serve(limit);
    }
    om_data::calc::functions::pdf_worker::serve(limit)
}
