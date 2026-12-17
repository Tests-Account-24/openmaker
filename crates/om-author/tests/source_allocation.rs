//! A `get_source` page refuses an object whose summary it cannot hold
//! without copying the names the summary would hold: a page of 1,000
//! bytes stays within a quarter of the summary of a layout object whose
//! conditional formats each name a long occurrence.
//!
//! The capped allocator is this binary's, and this is its only test. Past
//! the cap an allocation fails, which aborts the binary.

mod common;

use std::alloc::System;

use cap::Cap;
use common::*;
use om_author::api::{SourceKind, SourceParams};
use om_author::{Command, Service};
use om_hbam::serial;
use om_hbam::slot::uint_segment;

#[global_allocator]
static ALLOCATOR: Cap<System> = Cap::new(System, usize::MAX);

#[test]
fn a_summary_past_the_page_is_refused_without_copying_its_names() {
    const LONG: u64 = 0xd0_0010;
    const FORMATS: u16 = 1_500;
    let name = "N".repeat(32 << 10);
    let mut root = form_tree();
    fixture::add_occurrence(&mut root, LONG, &name, fixture::TABLE);
    let names = fixture::names();
    let compiled = om_formula::compile("1", &om_formula::Context::new(&names)).unwrap();
    let format = om_scripts::Calculation {
        context: Some(om_formula::Key::from_id(LONG).0),
        formatted: Some(om_formula::formatted::encode(&compiled.tokens)),
        polish: Some(om_formula::polish::encode(&compiled.expr)),
    }
    .encode(&[]);
    // The Name field's conditional formats (138, n, 5), each in the long
    // occurrence's context.
    let (layout, object) = (uint_segment(fixture::LAYOUT), serial::encode(NAME_FIELD));
    for n in 1..=FORMATS {
        let at: [&[u8]; 8] = [
            &[4],
            &[5],
            &layout,
            &[5],
            &object,
            &[0x8a],
            &n.to_be_bytes(),
            &[5],
        ];
        root.put(&at, format.clone());
    }
    let file = TempFile::from_tree("author-bulk-allocation", &root);
    // A debug build's checking reads restart a store copy of the file
    // inside the request (om-server's `engine::copies`), which allocates
    // past the cap with the copy's simulated disk: not the page's own.
    let host = host_configured(&file, "OpenMaker Server test", |server| {
        #[cfg(debug_assertions)]
        let server = server.keeping_store_copies();
        server
    });
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));

    let summary = usize::from(FORMATS) * name.len();
    ALLOCATOR
        .set_limit(ALLOCATOR.allocated() + summary / 4)
        .unwrap();
    let page = service.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::Layouts]),
        max_bytes: Some(1_000),
        ..SourceParams::default()
    }));
    ALLOCATOR.set_limit(usize::MAX).unwrap();
    assert!(error(page)["details"]["needs"].as_u64().unwrap() > summary as u64);
}
