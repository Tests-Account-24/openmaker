//! Synthetic loopback benchmark for issue #1255: `om-author` script commands
//! (`get_script`, `validate`, `plan`, `inspect`), and for #1256 reading every
//! script one `get_script` at a time against `get_source` and
//! `search_source`, on a hosted file with 500
//! scripts, 40 layouts, 2 themes, and 45 external data sources (30 hosted on
//! the same server and 15 unhosted/missing).
//!
//! Runs an ephemeral in-process `om-server` on verified loopback TLS, with an
//! optional symmetric TCP latency proxy (`--one-way-ms <N>`), and measures:
//! - wall-clock time (ms),
//! - TCP bytes sent/received through the proxy,
//! - session requests sent (`om_session::take_record_requests_sent`).
//!
//! Usage:
//!   cargo run --release --locked -p om-author --example script_perf
//!   cargo run --release --locked -p om-author --example script_perf -- --one-way-ms 10

#[path = "../../om-server/tests/fixtures/tasks.rs"]
mod fixture;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use om_author::api::{
    Command, EditParams, InspectParams, Part, ScriptParams, SearchSourceParams, SourceKind,
    SourceParams,
};
use om_author::{Service, Target};
use om_hbam::slot::uint_segment;
use om_hbam::OwnedNode;
use om_protocol::MachineInfo;
use om_provider::NativeConfig;
use om_scripts::{Calculation, Script, ScriptStep};
use om_server::{HostedFile, Identity, Server, ServerConfig, ServerHandle, ServerIdentity};
use serde_json::Value;
use zeroize::Zeroizing;

use fixture::{ACCOUNT, NAME, OCCURRENCE, PASSWORD, TABLE};

const ROOT_FILE: &str = "Perf1255.fmp12";
const HOSTED_RELATED: usize = 30;
const MISSING_RELATED: usize = 15;
const TOTAL_SOURCES: usize = HOSTED_RELATED + MISSING_RELATED;
const TOTAL_SCRIPTS: u64 = 500;
const EXTRA_LAYOUTS: u64 = 40;

const LOCAL_SCRIPT_ID: u64 = 10;
const EXTERNAL_SCRIPT_ID: u64 = 11;

fn related_name(i: usize) -> String {
    if i <= HOSTED_RELATED {
        format!("Related{i:02}")
    } else {
        format!("Unhosted{i:02}")
    }
}

fn external_occ(i: usize) -> u64 {
    0xd1_0000 + i as u64
}

fn encode_ascii_counted(text: &str) -> Vec<u8> {
    assert!(text.is_ascii() && text.len() < 128);
    let mut out = Vec::with_capacity(1 + text.len());
    out.push(text.len() as u8);
    out.extend(text.bytes().map(|b| b ^ 0x5a));
    out
}

fn encode_reference(paths: &[(&str, &str, &str)]) -> Vec<u8> {
    let mut value = (paths.len() as u32).to_be_bytes().to_vec();
    for (scheme, location, file) in paths {
        for text in [scheme, location, file] {
            value.extend(encode_ascii_counted(text));
        }
    }
    value
}

fn key_bytes(id: u64) -> Vec<u8> {
    let seg = uint_segment(id);
    let mut out = vec![seg.len() as u8 + 1, seg.len() as u8];
    out.extend(seg);
    out
}

fn add_data_source(root: &mut OwnedNode, source: u64, name: &str, occ_id: u64, occ_name: &str) {
    let source_key = uint_segment(source);
    root.put(
        &[&[32], &[5], &source_key, &[0x10]],
        om_scripts::text_node(&[], name),
    );
    root.put(
        &[&[32], &[5], &source_key, &[0x82]],
        OwnedNode::leaf(Vec::new(), encode_reference(&[("file", "", name)])),
    );
    fixture::add_occurrence(root, occ_id, occ_name, TABLE);
    root.put(
        &[&[3], &[17], &[5], &uint_segment(occ_id), &[2]],
        OwnedNode::leaf(Vec::new(), [key_bytes(source), key_bytes(TABLE)].concat()),
    );
}

fn build_scripts() -> Vec<Script> {
    let mut names = fixture::names();
    for i in 1..=TOTAL_SOURCES {
        names.add_occurrence(external_occ(i), &format!("{}Tasks", related_name(i)), TABLE);
    }

    let mut scripts = Vec::with_capacity(TOTAL_SCRIPTS as usize);

    // Local script referencing only root fields.
    scripts.push(fixture::script(
        LOCAL_SCRIPT_ID,
        "LocalWork",
        vec![
            fixture::set_variable("$step", "Tasks::Name"),
            fixture::set_variable("$count", "1 + 2"),
            fixture::exit_with("$step"),
        ],
    ));

    // Script referencing 1 external occurrence's field (`Related01Tasks::Name`).
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(OCCURRENCE);
    ctx.support_self = true;
    let ext_compiled =
        om_formula::compile("Related01Tasks::Name", &ctx).expect("compile external formula");
    let ext_calc = Calculation::new(
        Some(om_formula::formatted::encode(&ext_compiled.tokens)),
        om_formula::polish::encode(&ext_compiled.expr),
    );
    let mut ext_set = ScriptStep::new(141);
    ext_set.set_text(0, Some("$ext"));
    ext_set.set_calculation(1, Some(&ext_calc));
    scripts.push(fixture::script(
        EXTERNAL_SCRIPT_ID,
        "ExternalWork",
        vec![ext_set, fixture::exit_with("$ext")],
    ));

    // Fill out to 500 realistic multi-step scripts (~2.5 MB script catalog).
    let payload = format!("\"{}\"", "x".repeat(200));
    for n in 2..TOTAL_SCRIPTS {
        let id = LOCAL_SCRIPT_ID + n;
        let steps = (0..10)
            .map(|k| fixture::set_variable(&format!("$v{k}"), &payload))
            .collect();
        scripts.push(fixture::script(id, &format!("Script {n:03}"), steps));
    }
    scripts
}

fn build_root_tree() -> OwnedNode {
    let scripts = build_scripts();
    let mut root = fixture::tree(&scripts, true);

    // Add 40 extra fields to Tasks so the root schema is realistic.
    for k in 0..40u64 {
        fixture::add_field(
            &mut root,
            TABLE,
            0x100 + k,
            &format!("Field {k:02}"),
            1,
            1,
            0,
            0,
            0,
        );
    }

    // Add 45 external data sources (30 hosted + 15 unhosted).
    for i in 1..=TOTAL_SOURCES {
        let name = related_name(i);
        let occ_name = format!("{name}Tasks");
        add_data_source(&mut root, i as u64, &name, external_occ(i), &occ_name);
        fixture::add_relationship(
            &mut root,
            u8::try_from(i).expect("<= 255"),
            (OCCURRENCE, NAME),
            0,
            (external_occ(i), NAME),
        );
    }

    // Add 40 layouts and 2 themes + layout/script indexes.
    let base_layout = root
        .at(&[&[4], &[5], &uint_segment(fixture::LAYOUT)])
        .cloned()
        .expect("base layout");
    for n in 0..EXTRA_LAYOUTS {
        let id = 10 + n;
        let mut member = base_layout.clone();
        member.segment = uint_segment(id);
        member.set_child(om_scripts::text_node(&[0x10], &format!("Layout {n:02}")));
        root.put(&[&[4], &[5], &uint_segment(id)], member);
    }
    fixture::index_layouts(&mut root);
    fixture::index_layout_definitions(&mut root);
    fixture::add_themes(&mut root, &[1, 2]);
    fixture::index_scripts(&mut root);
    root
}

fn build_related_tree() -> OwnedNode {
    let mut root = fixture::tree(&[], true);
    for k in 0..10u64 {
        fixture::add_field(
            &mut root,
            TABLE,
            0x100 + k,
            &format!("RelField {k:02}"),
            1,
            1,
            0,
            0,
            0,
        );
    }
    fixture::index_layouts(&mut root);
    fixture::index_layout_definitions(&mut root);
    fixture::index_scripts(&mut root);
    root
}

struct LatencyProxy {
    port: u16,
    stop: Arc<AtomicBool>,
    bytes_in: Arc<AtomicU64>,
    bytes_out: Arc<AtomicU64>,
}

impl LatencyProxy {
    fn start(target_port: u16, one_way: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
        let port = listener.local_addr().expect("proxy addr").port();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_accept = Arc::clone(&stop);
        let bytes_in = Arc::new(AtomicU64::new(0));
        let bytes_out = Arc::new(AtomicU64::new(0));
        let in_counter = Arc::clone(&bytes_in);
        let out_counter = Arc::clone(&bytes_out);

        std::thread::spawn(move || {
            while !stop_accept.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let Ok(server) = TcpStream::connect(("127.0.0.1", target_port)) else {
                            continue;
                        };
                        let _ = client.set_nodelay(true);
                        let _ = server.set_nodelay(true);
                        let (Ok(c2), Ok(s2)) = (client.try_clone(), server.try_clone()) else {
                            continue;
                        };
                        let c_out = Arc::clone(&out_counter);
                        let c_in = Arc::clone(&in_counter);
                        std::thread::spawn(move || pump(client, server, one_way, c_out));
                        std::thread::spawn(move || pump(s2, c2, one_way, c_in));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            bytes_in,
            bytes_out,
        }
    }

    fn reset_bytes(&self) -> (u64, u64) {
        (
            self.bytes_out.swap(0, Ordering::Relaxed),
            self.bytes_in.swap(0, Ordering::Relaxed),
        )
    }
}

impl Drop for LatencyProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn pump(mut src: TcpStream, mut dst: TcpStream, delay: Duration, counter: Arc<AtomicU64>) {
    let mut buf = [0u8; 65536];
    while let Ok(n) = src.read(&mut buf) {
        if n == 0 {
            break;
        }
        counter.fetch_add(n as u64, Ordering::Relaxed);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if dst.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = dst.shutdown(Shutdown::Write);
}

fn start_server() -> (ServerHandle, u16, Vec<u8>, Vec<PathBuf>) {
    let mut temp_paths = Vec::new();
    let dir = std::env::temp_dir().join(format!(
        "om-script-perf-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    temp_paths.push(dir.clone());

    let mut hosted = Vec::with_capacity(1 + HOSTED_RELATED);

    let root_path = dir.join(ROOT_FILE);
    fixture::write_tree(&root_path, &build_root_tree());
    hosted.push(HostedFile {
        name: ROOT_FILE.into(),
        path: root_path,
    });

    let rel_template = dir.join("_related_template.fmp12");
    fixture::write_tree(&rel_template, &build_related_tree());
    let rel_bytes = std::fs::read(&rel_template).expect("read related template");
    let _ = std::fs::remove_file(&rel_template);
    for i in 1..=HOSTED_RELATED {
        let file_name = format!("{}.fmp12", related_name(i));
        let path = dir.join(&file_name);
        std::fs::write(&path, &rel_bytes).expect("write related");
        hosted.push(HostedFile {
            name: file_name,
            path,
        });
    }

    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).expect("cert");
    let ca_pem = generated.cert.pem().into_bytes();
    let identity = Identity::from_pem(&ca_pem, generated.signing_key.serialize_pem().as_bytes())
        .expect("identity");
    let config = ServerConfig {
        identity: ServerIdentity {
            name: "openmaker-perf".into(),
            version_string: "OpenMaker Server perf".into(),
            server_id: "0123456789abcdef0123456789abcdef".into(),
            web_service_settings: String::new(),
        },
        files: hosted,
        insecure_files: false,
        record_dir: None,
    };
    let server = Server::bind("127.0.0.1:0", config, identity).expect("bind server");
    let port = server.local_addr().expect("addr").port();
    let handle = server.handle().expect("handle");
    std::thread::spawn(move || server.serve());
    (handle, port, ca_pem, temp_paths)
}

fn target(port: u16, ca_pem: &[u8]) -> Target {
    let client = rcgen::generate_simple_self_signed(vec!["OpenMaker".into()]).expect("client cert");
    let tls = NativeConfig {
        client_cert_pem: client.cert.pem().into_bytes(),
        client_key_pem: client.signing_key.serialize_pem().into_bytes(),
        additional_ca_pem: ca_pem.to_vec(),
        callback_host: "127.0.0.1".into(),
        machine: MachineInfo::default(),
    };
    Target::new(
        "127.0.0.1",
        port,
        ROOT_FILE,
        ACCOUNT,
        Zeroizing::new(PASSWORD.into()),
        tls,
    )
}

fn ok_result(v: Value) -> Value {
    assert_eq!(v["ok"], Value::Bool(true), "command failed: {v:#}");
    v["result"].clone()
}

fn measure<F: FnOnce()>(label: &str, proxy: &LatencyProxy, f: F) {
    let _ = proxy.reset_bytes();
    let t0 = Instant::now();
    f();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let (sent, recv) = proxy.reset_bytes();
    println!(
        "{label:<46} | {elapsed_ms:>9.2} ms | sent {:>7.1} KiB | recv {:>8.1} KiB",
        sent as f64 / 1024.0,
        recv as f64 / 1024.0,
    );
}

fn main() {
    let mut one_way_ms: u64 = 0;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--one-way-ms" {
            one_way_ms = args
                .next()
                .expect("--one-way-ms requires a number")
                .parse()
                .expect("valid integer");
        }
    }

    let (handle, server_port, ca_pem, temp_paths) = start_server();
    let proxy = LatencyProxy::start(server_port, Duration::from_millis(one_way_ms));
    let port = proxy.port;

    println!(
        "Fixture: {TOTAL_SCRIPTS} scripts, {EXTRA_LAYOUTS} layouts, {HOSTED_RELATED} hosted + {MISSING_RELATED} missing data sources | one-way delay: {one_way_ms} ms ({} ms RTT)",
        one_way_ms * 2
    );
    println!("{:-<92}", "");

    // 1. Cold get_script (local script, CLI shape).
    measure("1. Cold get_script (local)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let res = ok_result(svc.handle(&Command::GetScript(ScriptParams {
            script: None,
            script_name: Some("LocalWork".into()),
        })));
        let src = res["source"].as_str().unwrap();
        assert!(src.contains("Tasks::Name"), "missing local field: {src}");
    });

    // 2. Cold get_script (script referencing 1 external occurrence, CLI shape).
    measure("2. Cold get_script (1 external occ)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let res = ok_result(svc.handle(&Command::GetScript(ScriptParams {
            script: None,
            script_name: Some("ExternalWork".into()),
        })));
        let src = res["source"].as_str().unwrap();
        assert!(
            src.contains("Related01Tasks::Name"),
            "missing external field name: {src}"
        );
    });

    // 3. 20 sequential get_script calls on one Service (MCP session shape).
    measure("3. 20x get_script on 1 Service (MCP)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        for i in 0..20u64 {
            let name = match i {
                0 => "LocalWork".to_string(),
                1 => "ExternalWork".to_string(),
                n => format!("Script {n:03}"),
            };
            let res = ok_result(svc.handle(&Command::GetScript(ScriptParams {
                script: None,
                script_name: Some(name),
            })));
            if i == 1 {
                assert!(res["source"]
                    .as_str()
                    .unwrap()
                    .contains("Related01Tasks::Name"));
            }
        }
    });

    // 4. Cold validate + plan on local script.
    measure("4. Cold validate + plan (local)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let got = ok_result(svc.handle(&Command::GetScript(ScriptParams {
            script: None,
            script_name: Some("LocalWork".into()),
        })));
        let rev = got["revision"].as_str().unwrap().to_owned();
        let mut edited = got["source"].as_str().unwrap().to_owned();
        edited.push_str("Set Variable [ $extra ; Value: Tasks::Name ]\n");

        let mut svc_v = Service::new(target(port, &ca_pem));
        let v = ok_result(svc_v.handle(&Command::Validate(EditParams {
            script: None,
            script_name: Some("LocalWork".into()),
            source: edited.clone(),
            expected_revision: Some(rev.clone()),
        })));
        assert_eq!(v["valid"], Value::Bool(true), "{v:#}");

        let mut svc_p = Service::new(target(port, &ca_pem));
        let p = ok_result(svc_p.handle(&Command::Plan(EditParams {
            script: None,
            script_name: Some("LocalWork".into()),
            source: edited,
            expected_revision: Some(rev),
        })));
        assert_eq!(p["changed"], Value::Bool(true), "{p:#}");
    });

    // 5. Warm validate + plan adding a new external occurrence reference on 1 Service.
    measure("5. Warm get + validate + plan (+ext)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let got = ok_result(svc.handle(&Command::GetScript(ScriptParams {
            script: None,
            script_name: Some("LocalWork".into()),
        })));
        let rev = got["revision"].as_str().unwrap().to_owned();
        let mut edited = got["source"].as_str().unwrap().to_owned();
        edited.push_str("Set Variable [ $ext2 ; Value: Related02Tasks::Name ]\n");

        let v = ok_result(svc.handle(&Command::Validate(EditParams {
            script: None,
            script_name: Some("LocalWork".into()),
            source: edited.clone(),
            expected_revision: Some(rev.clone()),
        })));
        assert_eq!(v["valid"], Value::Bool(true), "{v:#}");

        let p = ok_result(svc.handle(&Command::Plan(EditParams {
            script: None,
            script_name: Some("LocalWork".into()),
            source: edited,
            expected_revision: Some(rev),
        })));
        assert_eq!(p["changed"], Value::Bool(true), "{p:#}");
        assert!(p["after_source"]
            .as_str()
            .unwrap()
            .contains("Related02Tasks::Name"));
    });

    // 6. Cold inspect (all metadata parts).
    measure("6. Cold inspect (all parts)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let res = ok_result(svc.handle(&Command::Inspect(InspectParams {
            include: Some(vec![
                Part::Scripts,
                Part::Tables,
                Part::Occurrences,
                Part::Layouts,
                Part::ValueLists,
                Part::DataSources,
            ]),
        })));
        assert_eq!(
            res["scripts"].as_array().unwrap().len(),
            TOTAL_SCRIPTS as usize
        );
        assert_eq!(res["data_sources"].as_array().unwrap().len(), TOTAL_SOURCES);
    });

    // 7. Every script, one get_script each on one Service (MCP session
    // shape), against 8. one get_source page holding them all and 9. pages
    // of get_source's default size (#1256). Each gives the same texts.
    let mut one_by_one = Vec::new();
    let mut one_by_one_json = 0;
    measure("7. 500x get_script on 1 Service (MCP)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let listed = ok_result(svc.handle(&Command::Inspect(InspectParams {
            include: Some(vec![Part::Scripts]),
        })));
        for script in listed["scripts"].as_array().unwrap() {
            let response = svc.handle(&Command::GetScript(ScriptParams {
                script: Some(script["ref"].as_str().unwrap().into()),
                script_name: None,
            }));
            one_by_one_json += response.to_string().len();
            let res = ok_result(response);
            one_by_one.push(res["source"].as_str().unwrap().to_owned());
        }
    });
    let scripts_only = SourceParams {
        include: Some(vec![SourceKind::Scripts]),
        ..SourceParams::default()
    };
    let mut bulk = Vec::new();
    let mut bulk_json = 0;
    measure("8. 1x get_source (all scripts, one page)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let response = svc.handle(&Command::GetSource(SourceParams {
            limit: Some(100_000),
            max_bytes: Some(50_000_000),
            ..scripts_only.clone()
        }));
        bulk_json = response.to_string().len();
        let res = ok_result(response);
        assert_eq!(res["truncated"], Value::Bool(false));
        for item in res["items"].as_array().unwrap() {
            bulk.push(item["source"].as_str().unwrap().to_owned());
        }
    });
    assert_eq!(bulk, one_by_one, "get_source and get_script disagree");
    let mut pages = 0;
    measure("9. get_source in default pages (1 Service)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let mut cursor = None;
        let mut listed = 0;
        loop {
            let res = ok_result(svc.handle(&Command::GetSource(SourceParams {
                cursor,
                ..scripts_only.clone()
            })));
            pages += 1;
            listed += res["listed"].as_u64().unwrap();
            cursor = res["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(listed, TOTAL_SCRIPTS);
    });
    measure("10. 1x search_source (all kinds)", &proxy, || {
        let mut svc = Service::new(target(port, &ca_pem));
        let res = ok_result(svc.handle(&Command::SearchSource(SearchSourceParams {
            text: "Related01Tasks::Name".into(),
            ..SearchSourceParams::default()
        })));
        assert_eq!(res["total"], 1, "{res:#}");
        assert_eq!(res["matches"][0]["step"], 1);
    });
    println!(
        "JSON out: 7. {:.1} KiB in {} responses | 8. {:.1} KiB in 1 | 9. {pages} pages",
        one_by_one_json as f64 / 1024.0,
        one_by_one.len(),
        bulk_json as f64 / 1024.0,
    );

    drop(proxy);
    handle.shutdown(Duration::from_secs(2));
    for p in temp_paths {
        let _ = std::fs::remove_dir_all(p);
    }
}
