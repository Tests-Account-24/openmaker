//! The authoring service end to end against an OpenMaker Server on
//! loopback hosting a synthetic file: inspect, get a script, edit its
//! text, validate, plan, apply, read it back after the server restarts
//! and run it; and the edits the host and service refuse, which leave the
//! file as it was.

mod common;

use common::*;
use om_author::api::{ApplyParams, EditParams, InspectParams, ScriptParams};
use om_author::{Command, Service};
use om_data::runtime::ServerScriptCall;
use om_data::DataProvider;
use om_hbam::serial;
use om_protocol::authoring::{self, content_revision, status, Reply, Request};
use om_scripts::Script;
use serde_json::Value;

const GREETING_REF: &str = "script:5@Tasks.fmp12";

fn get(service: &mut Service, script: &str) -> Value {
    ok(service.handle(&Command::GetScript(ScriptParams {
        script: Some(script.into()),
        script_name: None,
    })))
}

fn edit(source: &str, expected: Option<&str>) -> EditParams {
    EditParams {
        script: Some(GREETING_REF.into()),
        script_name: None,
        source: source.into(),
        expected_revision: expected.map(str::to_owned),
    }
}

fn apply(source: &str, expected: &str) -> Command {
    Command::Apply(ApplyParams {
        script: Some(GREETING_REF.into()),
        script_name: None,
        source: source.into(),
        expected_revision: expected.into(),
        expected_after_revision: None,
    })
}

/// The edit the tests make: a comment first, and a new result.
fn edited(source: &str) -> String {
    assert!(source.contains("\"hello\""), "{source}");
    format!(
        "# greet the caller\n{}",
        source.replace("\"hello\"", "\"hello, \" & $who")
    )
}

#[test]
fn a_script_edit_is_planned_applied_read_back_and_run() {
    let file = TempFile::new("author-edit", &scripts(), true);
    let host = host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));

    let capabilities = ok(service.handle(&Command::Capabilities));
    assert_eq!(capabilities["host"]["product"], "OpenMaker Server test");
    assert_eq!(
        capabilities["operations"]["apply_script_steps"]["available"],
        true
    );
    assert_eq!(
        capabilities["operations"]["create_script"]["available"],
        false
    );

    // Metadata only, with file-qualified references.
    let inspect = ok(service.handle(&Command::Inspect(InspectParams::default())));
    let scripts = inspect["scripts"].as_array().unwrap();
    let listed = scripts
        .iter()
        .find(|s| s["ref"] == GREETING_REF)
        .expect("Greeting listed");
    assert_eq!(listed["name"], "Greeting");
    assert_eq!(listed["in_menu"], false);
    assert_eq!(listed["full_access"], true);
    assert!(inspect["tables"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["ref"] == "table:32769@Tasks.fmp12" && t["name"] == "Tasks"));
    assert!(inspect["layouts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["name"] == "Tasks" && l["occurrence"] == "occurrence:13631489@Tasks.fmp12"));
    let listed = inspect.to_string();
    for record_value in ["Write tests", "Ship", "Hi"] {
        assert!(!listed.contains(record_value), "{record_value} read");
    }

    let got = get(&mut service, GREETING_REF);
    let source = text(&got["source"]).to_owned();
    let revision = text(&got["revision"]).to_owned();
    assert_eq!(got["source_format"], "openmaker.steps-text/v1");
    assert_eq!(got["steps"].as_array().unwrap().len(), 2);
    assert_eq!(got["opaque"]["unreferenced_step_data"], 1);
    assert_eq!(got["apply"]["available"], true);

    let new_source = edited(&source);
    let validated = ok(service.handle(&Command::Validate(edit(&new_source, None))));
    assert_eq!(validated["valid"], true, "{validated:#}");
    assert_eq!(validated["steps"]["kept"], 1);
    assert_eq!(validated["steps"]["new"], 2);
    assert_eq!(validated["steps"]["deleted"], 1);

    let plan = ok(service.handle(&Command::Plan(edit(&new_source, Some(&revision)))));
    assert_eq!(plan["changed"], true);
    assert_eq!(plan["base_revision"], revision.as_str());
    let after = text(&plan["after_revision"]).to_owned();
    let diff = text(&plan["diff"]);
    assert!(diff.contains("+# greet the caller"), "{diff}");
    assert!(
        diff.contains("\"hello\"") && diff.contains("& $who"),
        "{diff}"
    );
    // A plan writes nothing.
    assert_eq!(
        get(&mut service, GREETING_REF)["revision"],
        revision.as_str()
    );

    let applied = ok(service.handle(&Command::Apply(ApplyParams {
        script: Some(GREETING_REF.into()),
        script_name: None,
        source: new_source.clone(),
        expected_revision: revision.clone(),
        expected_after_revision: Some(after.clone()),
    })));
    assert_eq!(applied["status"], "applied", "{applied:#}");
    assert_eq!(applied["revision"], after.as_str());
    assert_eq!(applied["verified"]["fresh_connection"], true);
    assert_eq!(applied["verified"]["revision"], after.as_str());

    // The same edit again, from the old revision: already there, so
    // nothing is written (an answer lost in transit is safe to check).
    let again = ok(service.handle(&apply(&new_source, &revision)));
    assert_eq!(again["status"], "already_applied");

    // The saved file, opened by a new server.
    host.stop();
    let reopened = common::host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&reopened, ACCOUNT, PASSWORD));
    let read_back = get(&mut service, GREETING_REF);
    assert_eq!(read_back["revision"], after.as_str());
    assert_eq!(read_back["source"], plan["after_source"]);
    assert_eq!(read_back["script"]["in_menu"], false);
    assert_eq!(read_back["script"]["full_access"], true);

    // Byte for byte: only the step list, step data and stamp changed; the
    // kept step is as stored, item UUID and all.
    let mut provider = provider(&reopened);
    let stored = provider.script_definitions().unwrap();
    let definition = &stored.definitions[&GREETING];
    let original = greeting().encode();
    for child in &original.children {
        if !matches!(child.segment.as_slice(), [4] | [5]) && !authoring::is_stamp(&child.segment) {
            assert_eq!(definition.child(&child.segment), Some(child));
        }
    }
    assert_eq!(content_revision(definition), {
        let mut expected = [0; 32];
        let hex = after.strip_prefix("sha256:").unwrap();
        for (i, b) in expected.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
        }
        expected
    });
    let script: &Script = stored.catalog.script(GREETING).unwrap();
    assert_eq!(script.steps[1], greeting().steps[0]);
    assert_eq!(script.unreferenced_data, greeting().unreferenced_data);
    assert_eq!(
        definition
            .child(authoring::MOD_COUNT)
            .unwrap()
            .value
            .as_deref(),
        Some(&[1, 1][..])
    );
    assert_eq!(
        definition
            .child(authoring::MOD_ACCOUNT)
            .map(|n| om_scripts::node_text(n).unwrap()),
        Some(ACCOUNT.to_owned())
    );

    // And it runs: on the server, as the desktop client asks it to.
    let result = provider
        .perform_script_on_server(&ServerScriptCall {
            file: 0,
            script: GREETING,
            parameter: None,
            wait: true,
        })
        .unwrap();
    assert!(!result.error.is_error(), "{result:?}");
    let value = result.result.expect("a waited-for result");
    let locale = om_data::calc::Locale::en_us();
    let ctx = om_data::calc::Ctx::new(&locale, om_data::calc::Date::from_ymd(2026, 11, 2).unwrap());
    assert_eq!(value.to_text(&ctx).into_string(), "hello, world");
    provider.close();
    reopened.stop();
}

#[test]
fn refused_edits_leave_the_file_as_it_was() {
    let file = TempFile::new("author-refusals", &scripts(), true);
    let host = host(&file, "OpenMaker Server test");
    let on_disk = std::fs::read(&file.0).unwrap();
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));
    let got = get(&mut service, GREETING_REF);
    let source = text(&got["source"]).to_owned();
    let revision = text(&got["revision"]).to_owned();
    let new_source = edited(&source);

    // A revision the script is not at.
    let stale = format!("sha256:{}", "00".repeat(32));
    let conflict = error(service.handle(&apply(&new_source, &stale)));
    assert_eq!(conflict["kind"], "conflict");
    assert_eq!(conflict["details"]["current_revision"], revision.as_str());

    // Text that does not read, with the line it is on.
    let unreadable = format!("{new_source}Frobnicate [ 1 ]\n");
    let invalid = error(service.handle(&apply(&unreadable, &revision)));
    assert_eq!(invalid["kind"], "invalid_source");
    let diagnostic = &invalid["details"]["diagnostics"][0];
    assert_eq!(diagnostic["line"], 4, "{invalid:#}");
    assert_eq!(diagnostic["text"], "Frobnicate [ 1 ]");

    // Steps that do not nest.
    let unbalanced = format!("If [ 1 ]\n{new_source}");
    let invalid = error(service.handle(&apply(&unbalanced, &revision)));
    assert_eq!(invalid["kind"], "invalid_source");
    assert!(text(&invalid["details"]["diagnostics"][0]["message"]).contains("If"));

    // References: another file's id is never taken as this file's, and a
    // shared name is not resolved to either script.
    let wrong = error(service.handle(&Command::GetScript(ScriptParams {
        script: Some("script:5@Other.fmp12".into()),
        script_name: None,
    })));
    assert_eq!(wrong["kind"], "wrong_file");
    let twins = error(service.handle(&Command::GetScript(ScriptParams {
        script: None,
        script_name: Some("Twin".into()),
    })));
    assert_eq!(twins["kind"], "ambiguous_reference");
    assert_eq!(twins["details"]["candidates"].as_array().unwrap().len(), 2);

    // A file the host has none open of: its Open is refused with
    // `kFileNotFound`, which is not_found, not a connection error.
    let mut unhosted = target(&host, ACCOUNT, PASSWORD);
    unhosted.file = "Missing.fmp12".into();
    let missing = error(Service::new(unhosted).handle(&Command::Inspect(InspectParams::default())));
    assert_eq!(missing["kind"], "not_found", "{missing:#}");
    assert!(text(&missing["message"]).contains("has no open file of that name"));
    assert_eq!(missing["details"]["status"], 0x4fb5);
    // The provider forgets that refusal when its next open sends no Open,
    // as one with no file name does.
    {
        let mut provider = om_provider::NativeProvider::new(tls(&host));
        let mut connection = om_data::Connection {
            host: "127.0.0.1".into(),
            port: host.port,
            file: "Missing.fmp12".into(),
            account: ACCOUNT.into(),
            password: PASSWORD.into(),
        };
        assert!(provider.open_metadata(&connection).is_err());
        assert_eq!(provider.refused_open(), Some(0x4fb5));
        connection.file.clear();
        assert!(provider.open_metadata(&connection).is_err());
        assert_eq!(provider.refused_open(), None);
    }

    // Another user has the script open, as FileMaker Pro's Script
    // Workspace holds it.
    let (mut other, _) = session(&host, "Other desk", ACCOUNT, PASSWORD);
    let key = serial::encode(GREETING);
    let lock = other.lock(&[&[17], &[5], &key], 77, true).unwrap();
    assert!(matches!(
        lock,
        om_protocol::write::LockReply::Granted { .. }
    ));
    let locked = error(service.handle(&apply(&new_source, &revision)));
    assert_eq!(locked["kind"], "locked", "{locked:#}");
    assert!(text(&locked["message"]).contains("Other desk"));
    other.kill_all_locks(77).unwrap();

    // An account the server does not know to have [Full Access]: refused
    // by the service, and by the host when a client skips the check.
    let mut clerk = Service::new(target(&host, CLERK, CLERK_PASSWORD));
    let capabilities = ok(clerk.handle(&Command::Capabilities));
    let apply_steps = &capabilities["operations"]["apply_script_steps"];
    assert_eq!(apply_steps["available"], false);
    assert_eq!(apply_steps["kind"], "permission_denied");
    let denied = error(clerk.handle(&apply(&new_source, &revision)));
    assert_eq!(denied["kind"], "permission_denied");
    let (mut session, file_id) = session(&host, "Clerk desk", CLERK, CLERK_PASSWORD);
    let request = Request::ReplaceScriptSteps(authoring::ReplaceScriptSteps {
        script: GREETING,
        expected: [0; 32],
        definition: greeting().encode(),
    });
    let reply = session
        .perform(&authoring::build_request(9, file_id, &request).unwrap())
        .unwrap();
    assert!(matches!(
        authoring::parse_reply(&request, &reply).unwrap(),
        Reply::Refused {
            status: status::PERMISSION_DENIED,
            ..
        }
    ));

    // Nothing reached the file, on disk or as served.
    assert_eq!(std::fs::read(&file.0).unwrap(), on_disk);
    assert_eq!(
        get(&mut service, GREETING_REF)["revision"],
        revision.as_str()
    );
    host.stop();
}

/// A host that does not claim the authoring extension (`_is_a`), as
/// FileMaker Server does not, is only read: nothing is sent to change it.
#[test]
fn hosts_without_the_authoring_extension_are_read_only() {
    let file = TempFile::new("author-foreign", &scripts(), true);
    let host = host_configured(
        &file,
        "OpenMaker Server test",
        om_server::Server::without_authoring,
    );
    let on_disk = std::fs::read(&file.0).unwrap();
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));
    let capabilities = ok(service.handle(&Command::Capabilities));
    let apply_steps = &capabilities["operations"]["apply_script_steps"];
    assert_eq!(apply_steps["available"], false);
    assert_eq!(apply_steps["kind"], "unsupported");
    // Reading works; writing is not attempted.
    let got = get(&mut service, GREETING_REF);
    let revision = text(&got["revision"]).to_owned();
    let new_source = edited(text(&got["source"]));
    let refused = error(service.handle(&apply(&new_source, &revision)));
    assert_eq!(refused["kind"], "unsupported");
    assert_eq!(std::fs::read(&file.0).unwrap(), on_disk);
    host.stop();
}

/// Exercise the native wire path with the extension disabled. Holding the
/// index simulates another Script Workspace saving a different script.
#[test]
fn native_script_save_checks_both_locks_and_preserves_the_catalog() {
    let mut root = fixture::tree(&scripts(), true);
    fixture::index_scripts(&mut root);
    let file = TempFile::from_tree("native-script-save", &root);
    let host = host_configured(&file, "Server 26.0.3", om_server::Server::without_authoring);
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));
    let got = get(&mut service, GREETING_REF);
    assert_eq!(got["apply"]["available"], true);
    let new_source = edited(text(&got["source"]));
    let revision = text(&got["revision"]);

    let (mut other, _) = session(&host, "Other desk", ACCOUNT, PASSWORD);
    assert!(matches!(
        other.lock(&[&[17], &[1]], 77, true).unwrap(),
        om_protocol::write::LockReply::Granted { .. }
    ));
    let refused = error(service.handle(&apply(&new_source, revision)));
    assert_eq!(refused["kind"], "locked", "{refused:#}");
    assert_eq!(get(&mut service, GREETING_REF)["revision"], revision);
    other.kill_all_locks(77).unwrap();

    let applied = ok(service.handle(&apply(&new_source, revision)));
    assert_eq!(applied["verified"]["fresh_connection"], true, "{applied:#}");
    let mut provider = provider(&host);
    let catalog = provider.script_definitions().unwrap();
    let index = catalog.index.unwrap();
    assert_eq!(
        content_revision(&index),
        content_revision(root.at(&[&[17], &[1]]).unwrap())
    );
    assert_eq!(
        index.child(authoring::MOD_COUNT).unwrap().value.as_deref(),
        Some(&[1, 1][..])
    );
    let script = catalog.catalog.script(GREETING).unwrap();
    assert_eq!(script.steps[1], greeting().steps[0]);
    assert_eq!(script.unreferenced_data, greeting().unreferenced_data);

    let mut clerk = Service::new(target(&host, CLERK, CLERK_PASSWORD));
    let denied = error(clerk.handle(&apply(
        &format!("# another edit\n{new_source}"),
        text(&applied["revision"]),
    )));
    assert_eq!(denied["kind"], "permission_denied", "{denied:#}");
    host.stop();
}

#[cfg(debug_assertions)]
#[test]
fn native_script_retry_leaves_a_member_only_save_unconfirmed() {
    let mut root = fixture::tree(&scripts(), true);
    fixture::index_scripts(&mut root);
    let file = TempFile::from_tree("native-script-partial", &root);
    let host = host_configured(&file, "Server 26.0.3", |server| {
        // Answer the member upload and lose the connection on the index upload.
        server
            .without_authoring()
            .panicking_on_after(om_protocol::Opcode::UploadToHost as u8, 1)
    });
    let target = target(&host, ACCOUNT, PASSWORD);
    let mut service = Service::new(target.clone());
    let mut reader = provider(&host);
    let original_index = reader.script_definitions().unwrap().index.unwrap();
    let got = get(&mut service, GREETING_REF);
    let revision = text(&got["revision"]);
    let new_source = edited(text(&got["source"]));
    let request = apply(&new_source, revision);

    let failed = error(service.handle(&request));
    assert_eq!(failed["kind"], "outcome_unknown", "{failed:#}");
    assert!(text(&failed["message"]).contains("The script member was read back as uploaded."));
    let partial = reader.script_definitions().unwrap();
    assert_eq!(partial.index.as_ref(), Some(&original_index));
    let after = &failed["details"]["after_revision"];
    assert_ne!(after, &got["revision"]);

    // A new caller can see the edited steps but cannot confirm the index save.
    let mut retry = Service::new(target);
    assert_eq!(&get(&mut retry, GREETING_REF)["revision"], after);
    let plan = ok(retry.handle(&Command::Plan(edit(&new_source, Some(revision)))));
    assert_eq!(plan["already_applied"], false);
    assert_eq!(plan["native_save_unconfirmed"], true);
    let failed = error(retry.handle(&request));
    assert_eq!(failed["kind"], "outcome_unknown", "{failed:#}");
    assert_eq!(failed["details"]["member_content_matches"], true);
    assert_eq!(failed["details"]["index_verified"], false);

    let after_retry = reader.script_definitions().unwrap();
    assert_eq!(after_retry.index, partial.index);
    assert_eq!(after_retry.definitions, partial.definitions);
    reader.close();
    host.stop();
}

/// A save the host cannot write leaves the script as it was, in the file
/// and as served: the edit is taken back and reported, not kept in memory.
#[cfg(unix)]
#[test]
fn an_edit_the_host_cannot_save_is_taken_back() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("om-author-readonly-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = TempFile(dir.join(FILE));
    fixture::write(&file.0, &scripts(), true);
    let host = host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));
    let got = get(&mut service, GREETING_REF);
    let revision = text(&got["revision"]).to_owned();
    let new_source = edited(text(&got["source"]));
    let on_disk = std::fs::read(&file.0).unwrap();
    // The save writes a new file beside the old one, which a read-only
    // directory refuses (unless the tests run as root, which may write).
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let writable = std::fs::write(dir.join("probe"), b"").is_ok();
    let response = service.handle(&apply(&new_source, &revision));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    if writable {
        eprintln!("skipped: the directory stays writable for this user");
    } else {
        let failed = error(response);
        assert_eq!(failed["kind"], "save_failed", "{failed:#}");
        assert_eq!(std::fs::read(&file.0).unwrap(), on_disk);
        assert_eq!(
            get(&mut service, GREETING_REF)["revision"],
            revision.as_str()
        );
    }
    host.stop();
    drop(file);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn normalized_source_retries_keep_the_accepted_revision() {
    let file = TempFile::new("author-normalized-retry", &scripts(), true);
    let host = host(&file, "OpenMaker retry test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));
    let got = get(&mut service, GREETING_REF);
    let revision = text(&got["revision"]).to_owned();
    let source = "# retry   \n";
    let plan = ok(service.handle(&Command::Plan(edit(source, Some(&revision)))));
    assert_eq!(plan["normalized"], true);
    let request = Command::Apply(ApplyParams {
        script: Some(GREETING_REF.into()),
        script_name: None,
        source: source.into(),
        expected_revision: revision,
        expected_after_revision: Some(text(&plan["after_revision"]).into()),
    });
    let applied = ok(service.handle(&request));
    assert_eq!(applied["status"], "applied");
    let disk = std::fs::read(&file.0).unwrap();
    let retry = ok(service.handle(&request));
    assert_eq!(retry["status"], "already_applied");
    assert_eq!(retry["revision"], applied["revision"]);
    assert_eq!(std::fs::read(&file.0).unwrap(), disk);
    host.stop();
}

#[test]
fn authoring_does_not_require_desktop_layouts_or_tables() {
    for tableless in [false, true] {
        let mut root = fixture::tree(&scripts(), false);
        if tableless {
            root.children.retain(|node| node.segment != [3]);
        }
        let file = TempFile::from_tree(
            if tableless {
                "author-tableless"
            } else {
                "author-layoutless"
            },
            &root,
        );
        let host = host(&file, "OpenMaker metadata test");
        let mut desktop = om_provider::NativeProvider::new(tls(&host));
        let target = target(&host, ACCOUNT, PASSWORD);
        let connection = om_data::Connection {
            host: "127.0.0.1".into(),
            port: host.port,
            file: FILE.into(),
            account: ACCOUNT.into(),
            password: PASSWORD.into(),
        };
        assert!(desktop.open(&connection).is_err());
        let mut service = Service::new(target);
        let caps = ok(service.handle(&Command::Capabilities));
        assert_eq!(caps["operations"]["apply_script_steps"]["available"], true);
        let inspected = ok(service.handle(&Command::Inspect(InspectParams::default())));
        assert!(inspected["layouts"].as_array().unwrap().is_empty());
        if tableless {
            assert!(inspected["tables"].as_array().unwrap().is_empty());
        }
        let got = get(&mut service, GREETING_REF);
        let source = "# works without Browse\n";
        let revision = text(&got["revision"]);
        assert_eq!(
            ok(service.handle(&Command::Plan(edit(source, Some(revision)))))["changed"],
            true
        );
        assert_eq!(
            ok(service.handle(&apply(source, revision)))["status"],
            "applied"
        );
        host.stop();
        let restarted = common::host(&file, "OpenMaker metadata restart");
        let mut service = Service::new(common::target(&restarted, ACCOUNT, PASSWORD));
        assert_eq!(get(&mut service, GREETING_REF)["source"], source);
        restarted.stop();
    }
}

/// A catalog upload (op13) from an account without [Full Access] is
/// refused for its privileges, whatever catalog node it names, and stores
/// nothing: the file's bytes and the script's steps are as they were, also
/// after a restart. The server fails the request with a system exception
/// (its reply carries no status, so answering it as done would read as
/// stored), and that failure is the privilege check's: the same four
/// uploads from the [Full Access] account are done, on a copy of the file
/// hosted for them alone.
#[test]
fn native_catalog_uploads_cannot_bypass_authoring_permissions() {
    use om_protocol::{write, Resume};
    let destinations = || {
        [
            vec![vec![17]],
            vec![vec![17], vec![5]],
            vec![vec![17], vec![5], serial::encode(GREETING)],
            vec![vec![17], vec![5], serial::encode(GREETING), vec![4]],
        ]
    };
    let upload_to = |dest: Vec<Vec<u8>>| write::Upload {
        payload: Vec::new(),
        resume: Resume::start(),
        terminal: Vec::new(),
        flags: write::UPLOAD_VALUE,
        dest,
    };

    // With [Full Access] each upload is done: nothing else about these
    // requests makes the server fail them.
    let allowed = TempFile::new("author-native-allowed", &scripts(), true);
    let allowing = host(&allowed, "OpenMaker upload control");
    let (mut admin, admin_file) = session(&allowing, "Admin", ACCOUNT, PASSWORD);
    for dest in destinations() {
        let upload = upload_to(dest);
        let answer = admin.perform(&write::build_upload_to_host(9901, admin_file, &upload));
        assert!(answer.is_ok(), "{:02x?}: {answer:02x?}", upload.dest);
    }
    admin.disconnect().unwrap();
    allowing.stop();

    let file = TempFile::new("author-native-denial", &scripts(), true);
    let host = host(&file, "OpenMaker upload test");
    let original = std::fs::read(&file.0).unwrap();
    let (mut clerk, file_id) = session(&host, "Clerk", CLERK, CLERK_PASSWORD);
    for dest in destinations() {
        let upload = upload_to(dest);
        let answer = clerk.perform(&write::build_upload_to_host(9902, file_id, &upload));
        assert!(
            matches!(&answer, Err(error) if error.to_string().contains("SystemException")),
            "{:02x?}: {answer:02x?}",
            upload.dest
        );
        assert_eq!(std::fs::read(&file.0).unwrap(), original);
    }
    clerk.disconnect().unwrap();
    let mut fresh = provider(&host);
    assert_eq!(
        fresh
            .script_definitions()
            .unwrap()
            .catalog
            .script(GREETING)
            .unwrap()
            .steps
            .len(),
        2
    );
    fresh.close();
    host.stop();
    let restarted = common::host(&file, "OpenMaker upload restart");
    let mut fresh = provider(&restarted);
    assert_eq!(
        fresh
            .script_definitions()
            .unwrap()
            .catalog
            .script(GREETING)
            .unwrap()
            .steps
            .len(),
        2
    );
    fresh.close();
    restarted.stop();
    assert_eq!(std::fs::read(&file.0).unwrap(), original);
}

/// The file's security through the command the CLI and MCP run (#228):
/// Admin, the file's own account in its built-in [Full Access] set, reads
/// the accounts, privilege sets and extended privileges as the host decodes
/// them, and nothing on the wire holds an account's password verifier or
/// its record member `04`; Clerk, in [Data Entry Only], is refused.
#[test]
fn security_is_read_without_credentials_by_the_files_full_access_account() {
    let mut root = indexed_tree();
    fixture::add_local_accounts(&mut root);
    // Clerk's [Data Entry Only] whole again, so that the server admits it.
    fixture::put_data_entry_only(&mut root);
    // Admin's record member `04`, which no reply may carry.
    let member_04 = [0xa5; 16];
    root.put(
        &[&[23], &[1], &[5], &[2], &[4]],
        om_hbam::OwnedNode::leaf(Vec::new(), member_04.to_vec()),
    );
    // An extended privilege both sets have.
    root.put(
        &[&[23], &[3], &[5], &[1], &[16]],
        om_scripts::text_node(&[], "fmapp"),
    );
    for set in [1u8, 2] {
        root.put(
            &[&[23], &[3], &[5], &[1], &[5], &[set]],
            om_hbam::OwnedNode::leaf(Vec::new(), Vec::new()),
        );
    }
    let file = TempFile::from_tree("author-security", &root);
    let host = host(&file, "OpenMaker Server test");

    let mut admin = Service::new(target(&host, ACCOUNT, PASSWORD));
    let security = ok(admin.handle(&Command::GetSecurity));
    let names: Vec<&str> = security["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [ACCOUNT, CLERK, "Former", "Newcomer"]);
    let former = &security["accounts"][2];
    assert_eq!(former["active"], false);
    assert_eq!(former["privilege_set_name"], "[Full Access]");
    assert_eq!(security["accounts"][3]["must_change_password"], true);
    assert_eq!(
        security["accounts"][1]["privilege_set_name"],
        "[Data Entry Only]"
    );
    let full_access = &security["privilege_sets"][0];
    assert_eq!(full_access["name"], "[Full Access]");
    assert_eq!(full_access["record_flags"], "5503");
    assert_eq!(full_access["password_days"], 0);
    assert_eq!(full_access["extended_privileges"][0], "fmapp");
    assert_eq!(security["extended_privileges"][0]["keyword"], "fmapp");
    assert_eq!(
        security["extended_privileges"][0]["privilege_sets"][1]["name"],
        "[Data Entry Only]"
    );
    assert_eq!(security["editable"], false);

    // The reply itself, as any client receives it: no verifier, no `04`.
    let (mut session, file_id) = session(&host, "Admin desk", ACCOUNT, PASSWORD);
    let reply = session
        .perform(&authoring::build_request(9, file_id, &Request::DescribeSecurity).unwrap())
        .unwrap();
    assert!(matches!(
        authoring::parse_reply(&Request::DescribeSecurity, &reply).unwrap(),
        Reply::Security(_)
    ));
    for record in [2u8, 3, 4, 5] {
        let stored = root
            .at(&[&[23], &[1], &[5], &[record], &[6]])
            .and_then(|node| node.value.clone())
            .unwrap();
        // Its salt and its hash, each anywhere in the reply.
        for secret in [&stored[1..11], &stored[11..31]] {
            assert!(!reply.windows(secret.len()).any(|w| w == secret));
        }
    }
    assert!(!reply.windows(16).any(|w| w == member_04));

    let mut clerk = Service::new(target(&host, CLERK, CLERK_PASSWORD));
    let denied = error(clerk.handle(&Command::GetSecurity));
    assert_eq!(denied["kind"], "permission_denied", "{denied:#}");
    host.stop();
}

/// Re-Login (step 138) with the account "Admin" and `password`, both
/// stored as calculations (slots 0 and 1).
fn signing_in(password: &str) -> Script {
    let mut step = om_scripts::ScriptStep::new(138);
    step.set_calculation(0, Some(&fixture::calc("\"Admin\"")));
    step.set_calculation(1, Some(&fixture::calc(&format!("\"{password}\""))));
    fixture::script(8, "Sign in", vec![step])
}

/// A script of 40 steps: its step list, 1,120 bytes, is stored split into
/// a header and pieces (file-format.md 3.6).
fn long_script() -> Script {
    let steps = (0..40)
        .map(|n| fixture::exit_with(&n.to_string()))
        .collect();
    fixture::script(9, "Long", steps)
}

/// Script `id`'s member as the hosted file stores it.
fn stored_script(file: &TempFile, id: u64) -> om_hbam::OwnedNode {
    let file = om_hbam::HbamFile::open(&file.0).unwrap();
    let tree = file.key_tree().unwrap().root.to_owned_node();
    tree.at(&[&[17], &[5], &serial::encode(id)])
        .cloned()
        .expect("the script")
}

/// The edit token guards an edit over the whole member, stored passwords
/// included (docs/authoring.md, "Revisions"): an edit that changes only a
/// password is applied, and a client holding the token from before another
/// client's password change is refused. A token as an older client computes
/// it, which hashed a split value as its pieces, is accepted and answered
/// in that form; any other stale token is not.
#[test]
fn password_edits_and_older_clients_tokens_are_guarded_by_the_whole_member() {
    let mut all = scripts();
    all.extend([signing_in("first"), long_script()]);
    let file = TempFile::new("author-edit-tokens", &all, true);
    let host = host(&file, "OpenMaker Server test");
    let (mut session, file_id) = session(&host, "Desk", ACCOUNT, PASSWORD);
    let mut replace = |script: u64, expected: [u8; 32], definition: om_hbam::OwnedNode| {
        let request = Request::ReplaceScriptSteps(authoring::ReplaceScriptSteps {
            script,
            expected,
            definition,
        });
        let reply = session
            .perform(&authoring::build_request(9, file_id, &request).unwrap())
            .unwrap();
        authoring::parse_reply(&request, &reply).unwrap()
    };
    // The stored script with another password: its step data from the
    // same steps encoded with it.
    let stored = stored_script(&file, 8);
    let with_password = |password: &str| {
        let mut definition = stored.clone();
        let data = signing_in(password).encode().child(&[5]).cloned().unwrap();
        definition.set_child(data);
        definition
    };
    let before = content_revision(&stored);

    let changed = match replace(8, before, with_password("second")) {
        Reply::Replaced(replaced) => replaced,
        other => panic!("{other:?}"),
    };
    assert!(changed.changed, "a password-only edit is applied");
    assert_ne!(changed.revision, before);
    match replace(8, before, with_password("third")) {
        Reply::Refused {
            status: status::CONFLICT,
            current,
            ..
        } => assert_eq!(current, Some(changed.revision)),
        other => panic!("{other:?}"),
    }

    let long = stored_script(&file, 9);
    let legacy = authoring::legacy_content_revision(&long);
    assert_ne!(legacy, content_revision(&long), "the step list is split");
    // One step fewer, the step list still split into a header and pieces,
    // as an older client sends what it read.
    let mut shorter = long.clone();
    let steps = shorter
        .child(&[4])
        .unwrap()
        .assembled()
        .unwrap()
        .into_owned();
    let steps = &steps[..steps.len() - 28];
    let mut split = om_hbam::OwnedNode::list(
        vec![4],
        vec![om_hbam::OwnedNode::leaf(
            vec![0],
            (steps.len() as u32).to_be_bytes().to_vec(),
        )],
    );
    for (n, piece) in steps.chunks(1000).enumerate() {
        split.children.push(om_hbam::OwnedNode::leaf(
            serial::encode(n as u64 + 1),
            piece.to_vec(),
        ));
    }
    shorter.set_child(split);
    match replace(9, [7; 32], shorter.clone()) {
        Reply::Refused {
            status: status::CONFLICT,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    let answered = match replace(9, legacy, shorter.clone()) {
        Reply::Replaced(replaced) => {
            assert!(replaced.changed);
            replaced.revision
        }
        other => panic!("{other:?}"),
    };
    // Answered in the form it was asked in: what the older computation
    // gives for the member as saved.
    let saved = stored_script(&file, 9);
    assert_eq!(answered, authoring::legacy_content_revision(&saved));
    assert_ne!(answered, content_revision(&saved));
    host.stop();
}

/// The security catalog is read through a reading of the file
/// (docs/server-storage.md 5). With the test view failing the extended
/// privileges `[23, 3, 5]`, as a damaged page would, Describe Security is
/// refused with 802, "Unable to open file", never answered with a catalog
/// that lacks them.
#[cfg(debug_assertions)]
#[test]
fn security_that_cannot_be_read_is_refused() {
    let file = TempFile::from_tree("author-security-unreadable", &indexed_tree());
    let host = host(&file, "OpenMaker Server test");
    // Logged in first: a login reads the accounts, not this.
    let (mut session, file_id) = session(&host, "Admin desk", ACCOUNT, PASSWORD);
    host.handle.failing_reads(FILE, &[&[23], &[3], &[5]]);
    let reply = session
        .perform(&authoring::build_request(9, file_id, &Request::DescribeSecurity).unwrap())
        .unwrap();
    match authoring::parse_reply(&Request::DescribeSecurity, &reply).unwrap() {
        Reply::Refused { status, .. } => assert_eq!(status, authoring::status::UNREADABLE),
        other => panic!("{other:?}"),
    }
    host.stop();
}

/// A reused reading connection on `Service` still reflects concurrent host
/// changes: edits made through another client (a new field and a script edit)
/// invalidate the reused reader via host notifications so `get_script`,
/// `validate` and `complete_calculation` immediately see the host's current
/// state (#1255).
#[test]
fn reused_reader_sees_concurrent_script_and_field_changes() {
    use om_author::api::{CompletionParams, CreateFieldParams, FieldType};

    let file = TempFile::from_tree("author-reused-freshness", &indexed_tree());
    let host = host(&file, "OpenMaker Server test");
    let mut reader_svc = Service::new(target(&host, ACCOUNT, PASSWORD));
    let mut writer_svc = Service::new(target(&host, ACCOUNT, PASSWORD));

    // Warm reader_svc's reusable reading connection.
    let initial = get(&mut reader_svc, GREETING_REF);
    let initial_source = text(&initial["source"]).to_owned();
    let initial_rev = text(&initial["revision"]).to_owned();
    let before_comp = ok(
        reader_svc.handle(&Command::CompleteCalculation(CompletionParams {
            text: "Tasks::Prio".into(),
            cursor: None,
            occurrence: None,
            occurrence_name: Some("Tasks".into()),
            limit: Some(10),
        })),
    );
    assert!(before_comp["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["name"] != "Priority"));

    // Through a second client, add a field `Priority` and edit `Greeting`.
    let inspected = ok(writer_svc.handle(&Command::Inspect(InspectParams::default())));
    let tasks = inspected["tables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "Tasks")
        .unwrap();
    let fields_rev = text(&tasks["fields_revision"]).to_owned();
    ok(writer_svc.handle(&Command::CreateField(CreateFieldParams {
        table: None,
        table_name: Some("Tasks".into()),
        name: "Priority".into(),
        field_type: FieldType::Text,
        comment: None,
        expected_revision: fields_rev,
    })));
    let updated_source = format!("{initial_source}# edited by peer\n");
    ok(writer_svc.handle(&apply(&updated_source, &initial_rev)));

    // The first service's reused reader must see both the peer's script edit
    // and the newly created `Tasks::Priority` field.
    let reread = get(&mut reader_svc, GREETING_REF);
    assert!(
        text(&reread["source"]).contains("# edited by peer"),
        "reused reader missed peer script edit: {}",
        reread["source"]
    );
    let with_new_field = format!(
        "{}Set Variable [ $p ; Value: Tasks::Priority ]\n",
        text(&reread["source"])
    );
    let validated = ok(reader_svc.handle(&Command::Validate(edit(
        &with_new_field,
        Some(text(&reread["revision"])),
    ))));
    assert_eq!(
        validated["valid"], true,
        "reused reader missed peer field in validate: {validated:#}"
    );
    let after_comp = ok(
        reader_svc.handle(&Command::CompleteCalculation(CompletionParams {
            text: "Tasks::Prio".into(),
            cursor: None,
            occurrence: None,
            occurrence_name: Some("Tasks".into()),
            limit: Some(10),
        })),
    );
    assert!(
        after_comp["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "Priority"),
        "reused reader missed peer field in complete_calculation: {after_comp:#}"
    );

    host.stop();
}

/// External data sources open on demand in `om-author` (#1255): a local script
/// opens no related file, while a script or edit referencing an external
/// occurrence opens only that occurrence's file and resolves its field names.
/// `inspect`'s `related_file_warnings` say what the file's own data sources
/// say, the same on a cold and on a reused connection, whatever the reads
/// before it opened or failed to open, and after another client changed
/// the occurrences
/// ([#1813](https://github.com/OpenMaker-Dev/openmaker/issues/1813)).
/// Another file's script is named, and edited by name, as that file's
/// scripts name it ([#1937](https://github.com/OpenMaker-Dev/openmaker/issues/1937)).
#[test]
fn scripts_resolve_only_referenced_external_occurrences_on_demand() {
    use om_author::api::{SourceKind, SourceParams};
    use om_author::Target;
    use om_hbam::slot::uint_segment;
    use om_hbam::OwnedNode;
    use om_scripts::{Calculation, ScriptStep};
    use om_server::{HostedFile, Identity, Server, ServerConfig, ServerIdentity};
    use zeroize::Zeroizing;

    fn encode_ascii_counted(s: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(1 + s.len());
        out.push(s.len() as u8);
        out.extend(s.bytes().map(|b| b ^ 0x5a));
        out
    }

    fn key_bytes(id: u64) -> Vec<u8> {
        let seg = uint_segment(id);
        let mut out = vec![seg.len() as u8 + 1, seg.len() as u8];
        out.extend(seg);
        out
    }

    fn add_ds(root: &mut OwnedNode, source: u64, name: &str, occ: u64, occ_name: &str) {
        add_ds_at(root, source, name, ["file", "", name], occ, occ_name);
    }

    // A data source whose one path is `path` (scheme, location, name).
    fn add_ds_at(
        root: &mut OwnedNode,
        source: u64,
        name: &str,
        path: [&str; 3],
        occ: u64,
        occ_name: &str,
    ) {
        add_source(root, source, name, path);
        fixture::add_occurrence(root, occ, occ_name, fixture::TABLE);
        root.put(
            &[&[3], &[17], &[5], &uint_segment(occ), &[2]],
            OwnedNode::leaf(
                Vec::new(),
                [key_bytes(source), key_bytes(fixture::TABLE)].concat(),
            ),
        );
    }

    // A data source alone, which no occurrence uses.
    fn add_source(root: &mut OwnedNode, source: u64, name: &str, path: [&str; 3]) {
        let mut paths = 1u32.to_be_bytes().to_vec();
        for part in path {
            paths.extend(encode_ascii_counted(part));
        }
        let sk = uint_segment(source);
        root.put(
            &[&[32], &[5], &sk, &[0x10]],
            om_scripts::text_node(&[], name),
        );
        root.put(
            &[&[32], &[5], &sk, &[0x82]],
            OwnedNode::leaf(Vec::new(), paths),
        );
    }

    // The server's recordings of its connections, removed when dropped.
    struct Records(std::path::PathBuf);

    impl Drop for Records {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // How many Opens of `file` the clients have sent, on any connection.
    fn opens_of(records: &Records, file: &str) -> usize {
        let mut opens = 0;
        for connection in std::fs::read_dir(&records.0).unwrap() {
            let Ok(bytes) = std::fs::read(connection.unwrap().path().join("c2s.bin")) else {
                continue;
            };
            let mut rest = bytes.as_slice();
            while let Ok((_, length)) = om_giop::parse_header(rest) {
                let Some((message, after)) = rest.split_at_checked(length) else {
                    break;
                };
                rest = after;
                let Ok(request) = om_giop::Request::parse(message) else {
                    continue;
                };
                let Some(perform) = (request.operation == b"Perform")
                    .then(|| om_protocol::parse_perform_request(request.body))
                    .flatten()
                else {
                    continue;
                };
                let transaction = perform.transaction;
                if transaction.first() == Some(&(om_protocol::Opcode::OpenFile as u8))
                    && om_protocol::parse_open_request(transaction)
                        .unwrap()
                        .filename
                        == file
                {
                    opens += 1;
                }
            }
        }
        opens
    }

    // How many times the clients downloaded the script catalog index
    // `[17, 1]` of the file the host numbers `file` (its place among the
    // hosted files, from 1), on any connection.
    fn index_downloads(records: &Records, file: u32) -> usize {
        let mut downloads = 0;
        for connection in std::fs::read_dir(&records.0).unwrap() {
            let Ok(bytes) = std::fs::read(connection.unwrap().path().join("c2s.bin")) else {
                continue;
            };
            let mut rest = bytes.as_slice();
            while let Ok((_, length)) = om_giop::parse_header(rest) {
                let Some((message, after)) = rest.split_at_checked(length) else {
                    break;
                };
                rest = after;
                let Ok(request) = om_giop::Request::parse(message) else {
                    continue;
                };
                let Some(perform) = (request.operation == b"Perform")
                    .then(|| om_protocol::parse_perform_request(request.body))
                    .flatten()
                else {
                    continue;
                };
                let transaction = perform.transaction;
                let download = [
                    om_protocol::Opcode::DownloadWithLock as u8,
                    om_protocol::Opcode::DownloadFromHost as u8,
                ];
                if transaction.first().is_some_and(|op| download.contains(op))
                    && transaction.get(12..16) == Some(&file.to_be_bytes()[..])
                    && om_protocol::parse_download_request(transaction)
                        .is_ok_and(|d| d.key_path == [vec![17], vec![1]])
                {
                    downloads += 1;
                }
            }
        }
        downloads
    }

    // A custom value list `[21, 5, id]` with no values.
    fn add_value_list(tree: &mut OwnedNode, id: u64, name: &str) {
        tree.put(
            &[&[0x21], &[5], &uint_segment(id), &[0x10]],
            om_scripts::text_node(&[], name),
        );
    }

    const OCC1: u64 = 0xd1_0001;
    const OCC2: u64 = 0xd1_0002;
    const OCC_MISSING: u64 = 0xd1_0003;
    const OCC_ARCHIVE: u64 = 0xd1_0004;
    const MISSING: &str = "MissingThree.fmp12";

    let mut names = fixture::names();
    names.add_occurrence(OCC1, "RelOneTasks", fixture::TABLE);
    names.add_occurrence(OCC2, "RelTwoTasks", fixture::TABLE);
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(fixture::OCCURRENCE);
    ctx.support_self = true;
    let ext_compiled = om_formula::compile("RelOneTasks::Name", &ctx).unwrap();
    let mut ext_step = ScriptStep::new(141);
    ext_step.set_text(0, Some("$ext"));
    ext_step.set_calculation(
        1,
        Some(&Calculation::new(
            Some(om_formula::formatted::encode(&ext_compiled.tokens)),
            om_formula::polish::encode(&ext_compiled.expr),
        )),
    );

    // Script 10 of MissingThree, whose file is not hosted: this file's
    // script 10 is LocalOnly.
    let mut calls_step = ScriptStep::new(1);
    calls_step.set_script_key(om_scripts::StoredKey::from_serial_id(10));
    calls_step.set_data_leaf(
        om_scripts::StepData::FILE_REFERENCES,
        Some(OwnedNode::leaf(vec![0x20], vec![1, 3])),
    );

    // A step performing script `script` of the file data source `source`
    // (its serial id, as steps store it) names.
    let other_call = |source: u64, script: u64| {
        let mut step = ScriptStep::new(1);
        step.set_script_key(om_scripts::StoredKey::from_serial_id(script));
        let segment = serial::encode(source);
        step.set_data_leaf(
            om_scripts::StepData::FILE_REFERENCES,
            Some(OwnedNode::leaf(
                vec![0x20],
                [&[segment.len() as u8][..], &segment].concat(),
            )),
        );
        step
    };
    // Tools' data source is 128, keyed `80 00`, whose big-endian reading
    // is the serial id 32768 another source has: MissingFour's, keyed
    // `c0 3f 80`, a file the host does not have. ToolsAgain names Tools
    // too.
    const TOOLS: &str = "Tools.fmp12";
    const TOOLS_SOURCE: u64 = 128;
    const FOUR_SOURCE: u64 = 32768;
    const TOOLS_AGAIN: u64 = 6;
    let raw = |id: u64| serial::raw_of_id(id).unwrap();
    // Script 11, Run, of Tools, a file whose data sources no occurrence
    // uses: this file's script 11 is ReadsRelOne. Tools' 13 has a name
    // longer than step text takes.
    let mut tools_step = other_call(TOOLS_SOURCE, 11);
    tools_step.set_calculation(0, Some(&fixture::calc("1")));

    let root_scripts = vec![
        fixture::script(
            10,
            "LocalOnly",
            vec![fixture::set_variable("$x", "Tasks::Name")],
        ),
        fixture::script(11, "ReadsRelOne", vec![ext_step]),
        fixture::script(12, "CallsMissingThree", vec![calls_step]),
        fixture::script(13, "CallsTools", vec![tools_step]),
        fixture::script(14, "CallsMissingFour", vec![other_call(FOUR_SOURCE, 11)]),
        fixture::script(15, "CallsToolsAgain", vec![other_call(TOOLS_AGAIN, 11)]),
        fixture::script(16, "CallsLongName", vec![other_call(TOOLS_SOURCE, 13)]),
    ];
    let mut root = fixture::tree(&root_scripts, true);
    // A path on a Windows volume: a form OpenMaker does not follow.
    add_ds_at(
        &mut root,
        4,
        "Archive",
        ["filewin", "/C:/Data/", "Archive"],
        OCC_ARCHIVE,
        "ArchiveTasks",
    );
    add_ds(&mut root, 1, "RelOne", OCC1, "RelOneTasks");
    add_ds(&mut root, 2, "RelTwo", OCC2, "RelTwoTasks");
    add_ds(
        &mut root,
        3,
        "MissingThree",
        OCC_MISSING,
        "MissingThreeTasks",
    );
    add_source(&mut root, raw(TOOLS_SOURCE), "Tools", ["file", "", "Tools"]);
    add_source(
        &mut root,
        raw(FOUR_SOURCE),
        "MissingFour",
        ["file", "", "MissingFour"],
    );
    add_source(&mut root, TOOLS_AGAIN, "ToolsAgain", ["file", "", "Tools"]);
    add_value_list(&mut root, 1, "Priorities");
    fixture::index_layouts(&mut root);
    fixture::index_layout_definitions(&mut root);
    fixture::index_scripts(&mut root);
    // The occurrence catalog's member count, which a peer's deletion below
    // lowers (schema-path.md 5.1).
    let occurrences = root
        .at(&[&[3], &[17], &[5]])
        .map_or(0, |members| members.children.len() as u32);
    root.put(
        &[&[3], &[17], &[1], &[4]],
        OwnedNode::leaf(Vec::new(), occurrences.to_be_bytes().to_vec()),
    );

    let mut rel_tree = fixture::tree(&[], true);
    add_value_list(&mut rel_tree, 1, "Statuses");
    let root_file = TempFile::from_tree("author-ext-root", &root);
    let rel1_file = TempFile::from_tree("author-ext-rel1", &rel_tree);
    let rel2_file = TempFile::from_tree("author-ext-rel2", &rel_tree);
    // Tools' 12 is a separator, which its catalog's index lists as a
    // script.
    let separator = om_scripts::Script {
        id: 12,
        name: "-".into(),
        kind: om_scripts::ScriptKind::Separator,
        ..Default::default()
    };
    let mut tools_tree = fixture::tree(
        &[
            fixture::script(10, "Setup", Vec::new()),
            fixture::script(11, "Run", Vec::new()),
            separator,
            fixture::script(13, "Long", Vec::new()),
        ],
        true,
    );
    fixture::index_scripts(&mut tools_tree);
    let long = "x".repeat(om_data::meta::MAX_SCRIPT_NAME_BYTES + 1);
    tools_tree.put(
        &[&[17], &[1], &[7], &[13], &[0x10]],
        om_scripts::text_node(&[0x10], &long),
    );
    let tools_file = TempFile::from_tree("author-ext-tools", &tools_tree);
    let records = Records(std::env::temp_dir().join(format!(
        "om-author-ext-records-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let _ = std::fs::remove_dir_all(&records.0);

    let generated = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let ca_pem = generated.cert.pem().into_bytes();
    let identity =
        Identity::from_pem(&ca_pem, generated.signing_key.serialize_pem().as_bytes()).unwrap();
    let config = ServerConfig {
        identity: ServerIdentity {
            name: "openmaker-test".into(),
            version_string: "OpenMaker Server test".into(),
            server_id: "0123456789abcdef0123456789abcdef".into(),
            web_service_settings: String::new(),
        },
        files: vec![
            HostedFile {
                name: "RootExt.fmp12".into(),
                path: root_file.0.clone(),
            },
            HostedFile {
                name: "RelOne.fmp12".into(),
                path: rel1_file.0.clone(),
            },
            HostedFile {
                name: "RelTwo.fmp12".into(),
                path: rel2_file.0.clone(),
            },
            HostedFile {
                name: TOOLS.into(),
                path: tools_file.0.clone(),
            },
        ],
        insecure_files: false,
        record_dir: Some(records.0.clone()),
    };
    let server = Server::bind("127.0.0.1:0", config, identity).unwrap();
    let port = server.local_addr().unwrap().port();
    let handle = server.handle().unwrap();
    std::thread::spawn(move || server.serve());

    let client = rcgen::generate_simple_self_signed(vec!["OpenMaker".into()]).unwrap();
    let tls = om_provider::NativeConfig {
        client_cert_pem: client.cert.pem().into_bytes(),
        client_key_pem: client.signing_key.serialize_pem().into_bytes(),
        additional_ca_pem: ca_pem,
        callback_host: "127.0.0.1".into(),
        machine: om_protocol::MachineInfo::default(),
    };
    let mut svc = Service::new(Target::new(
        "127.0.0.1",
        port,
        "RootExt.fmp12",
        ACCOUNT,
        Zeroizing::new(PASSWORD.into()),
        tls.clone(),
    ));

    // A cold inspect gives the warning Archive's definition gives. That the
    // host does not have MissingThree only an Open would tell, which
    // inspect does not send.
    let cold = ok(svc.handle(&Command::Inspect(InspectParams::default())));
    let warnings = cold["related_file_warnings"]
        .as_array()
        .unwrap_or_else(|| panic!("no related_file_warnings: {cold:#}"));
    assert_eq!(warnings.len(), 1, "{cold:#}");
    assert!(
        text(&warnings[0]).starts_with("Data source “Archive” of “RootExt” names no file"),
        "{cold:#}"
    );

    // Local script resolves cleanly without opening MissingThree.
    let local = ok(svc.handle(&Command::GetScript(ScriptParams {
        script: None,
        script_name: Some("LocalOnly".into()),
    })));
    assert!(text(&local["source"]).contains("Tasks::Name"));

    // Script referencing RelOneTasks::Name opens RelOne on demand and resolves
    // its field name without failing on MissingThree.
    let ext = ok(svc.handle(&Command::GetScript(ScriptParams {
        script: None,
        script_name: Some("ReadsRelOne".into()),
    })));
    assert!(
        text(&ext["source"]).contains("RelOneTasks::Name"),
        "expected external field name: {}",
        ext["source"]
    );

    // Editing LocalOnly to reference RelTwoTasks::Name opens RelTwo on demand.
    let edited = format!(
        "{}Set Variable [ $two ; Value: RelTwoTasks::Name ]\n",
        text(&local["source"])
    );
    let plan = ok(svc.handle(&Command::Plan(EditParams {
        script: None,
        script_name: Some("LocalOnly".into()),
        source: edited,
        expected_revision: Some(text(&local["revision"]).to_owned()),
    })));
    assert_eq!(plan["changed"], true);
    assert!(
        text(&plan["after_source"]).contains("RelTwoTasks::Name"),
        "expected RelTwoTasks::Name in plan: {plan:#}"
    );

    // A field of MissingThreeTasks makes this connection try MissingThree,
    // which the host does not have. Validate answers either way, so the
    // connection is kept for the next read.
    let three = format!(
        "{}Set Variable [ $three ; Value: MissingThreeTasks::Name ]\n",
        text(&local["source"])
    );
    ok(svc.handle(&Command::Validate(EditParams {
        script: None,
        script_name: Some("LocalOnly".into()),
        source: three,
        expected_revision: None,
    })));
    assert_eq!(opens_of(&records, MISSING), 1);

    // On that connection, inspect still gives what the file's data sources
    // say, not what the reads before it met opening related files, and
    // opens none of them.
    let inspected = ok(svc.handle(&Command::Inspect(InspectParams::default())));
    assert_eq!(
        inspected.get("related_file_warnings"),
        cold.get("related_file_warnings"),
        "{inspected:#}"
    );
    assert_eq!(opens_of(&records, MISSING), 1);

    // Another client deletes ArchiveTasks, the one occurrence using
    // Archive. The first inspect after it that reads the data sources but
    // not the occurrences no longer warns about Archive either.
    let mut peer = om_provider::NativeProvider::new(tls).with_related_on_demand(true);
    peer.open(&om_data::Connection {
        host: "127.0.0.1".into(),
        port,
        file: "RootExt.fmp12".into(),
        account: ACCOUNT.into(),
        password: PASSWORD.into(),
    })
    .unwrap();
    peer.begin_schema_edit().unwrap();
    peer.apply_schema_change(om_data::SchemaChange::DeleteOccurrence {
        occurrence_id: OCC_ARCHIVE,
    })
    .unwrap();
    peer.commit_schema_changes().unwrap();
    peer.close();
    let sources = ok(svc.handle(&Command::Inspect(InspectParams {
        include: Some(vec![om_author::api::Part::DataSources]),
    })));
    assert!(
        sources.get("related_file_warnings").is_none(),
        "{sources:#}"
    );
    // RootExt's occurrences of the files the reads above opened still name
    // their data sources.
    let occurrences = inspected["occurrences"].as_array().unwrap();
    for (name, source) in [
        ("RelOneTasks", "RelOne"),
        ("RelTwoTasks", "RelTwo"),
        ("MissingThreeTasks", "MissingThree"),
    ] {
        let occurrence = occurrences.iter().find(|o| o["name"] == name).unwrap();
        assert_eq!(occurrence["data_source"], source, "{occurrence:#}");
    }
    // Its value lists are RootExt's own, under the id RootExt stores: not
    // the lists of RelOne and RelTwo, which the reads above brought into
    // the calculation schema under client-only ids.
    assert_eq!(
        inspected["value_lists"],
        serde_json::json!([{
            "ref": "value_list:1@RootExt.fmp12",
            "id": 1,
            "name": "Priorities",
        }])
    );

    // Another file's script is named by that file's scripts, read from
    // Tools, which no occurrence uses: its script 11, not this file's
    // (#1937). A changed parameter, and a step typed with Tools' Setup,
    // are written with the ids those names give, as the text read back
    // from a fresh connection shows.
    let apply = |svc: &mut Service, name: &str, source: &str, revision: &Value| {
        let applied = ok(svc.handle(&Command::Apply(ApplyParams {
            script: None,
            script_name: Some(name.into()),
            source: source.into(),
            expected_revision: text(revision).into(),
            expected_after_revision: None,
        })));
        assert_eq!(applied["status"], "applied", "{applied:#}");
    };
    let get = |svc: &mut Service, name: &str| {
        ok(svc.handle(&Command::GetScript(ScriptParams {
            script: None,
            script_name: Some(name.into()),
        })))
    };
    // Text that must not apply: its first diagnostic's message.
    let refused = |svc: &mut Service, name: &str, source: &str, revision: &Value| {
        let invalid = error(svc.handle(&Command::Apply(ApplyParams {
            script: None,
            script_name: Some(name.into()),
            source: source.into(),
            expected_revision: text(revision).into(),
            expected_after_revision: None,
        })));
        assert_eq!(invalid["kind"], "invalid_source", "{invalid:#}");
        text(&invalid["details"]["diagnostics"][0]["message"]).to_owned()
    };
    assert_eq!(opens_of(&records, TOOLS), 0);
    let tools = get(&mut svc, "CallsTools");
    let source = text(&tools["source"]);
    // The key's filler, which the name does not give, is carried.
    assert!(
        source.starts_with(
            "Perform Script [ Specified: From list ; “Run” from file: “Tools” ; Parameter: 1 ; \
             Stored reference: "
        ),
        "{source}"
    );
    assert_eq!(opens_of(&records, TOOLS), 1);

    // Stored flags that would make the step perform this file's script 11
    // are not taken from text that names Tools' Run, and Install OnTimer
    // Script, which schedules this file's scripts only, takes no other
    // file's (#1937).
    let line = source.lines().next().unwrap();
    let local = format!(
        "{source}{}\n",
        line.replace(" ]", " ; Stored flags: 0x40 ]")
    );
    let reason = refused(&mut svc, "CallsTools", &local, &tools["revision"]);
    assert!(reason.contains("another script than"), "{reason}");
    let timer =
        format!("{source}Install OnTimer Script [ “Run” from file: “Tools” ; Interval: 5 ]\n");
    let reason = refused(&mut svc, "CallsTools", &timer, &tools["revision"]);
    assert!(reason.contains("a script of this file only"), "{reason}");
    // A separator, which the index lists as a script, is not one to
    // perform.
    let separator = format!(
        "{source}Perform Script [ Specified: From list ; “-” from file: “Tools” ; Parameter: ]\n"
    );
    let reason = refused(&mut svc, "CallsTools", &separator, &tools["revision"]);
    assert!(reason.contains("“-” is not among the scripts"), "{reason}");
    // Nor does a whole stored step stand for a name Tools does not give:
    // its id would be taken unchecked. The step stores Tools' file
    // reference and its script key `01 id`, `id` the low six bits of the
    // twelfth base64 digit (`K` 10, `L` 11, `M` 12).
    let stored = |id: char| format!("AAAAAAAAAgE{id}AL6-AAAAAAAAAAAAAQAAAAAAUIAgAIAGIAMCgABAQA==");
    for (name, id, expected) in [
        ("-", 'K', "“-” is not among the scripts"), // Setup (10)
        ("-", 'M', "“-” is not among the scripts"), // the separator (12)
        ("Missing", 'L', "“Missing” is not among the scripts"), // Run (11)
    ] {
        let whole = format!(
            "{source}Perform Script [ Specified: From list ; “{name}” from file: “Tools” ; \
             Parameter: ; Stored step: {} ]\n",
            stored(id)
        );
        let reason = refused(&mut svc, "CallsTools", &whole, &tools["revision"]);
        assert!(reason.contains(expected), "{whole}: {reason}");
    }

    let edited = format!(
        "{}Perform Script [ Specified: From list ; “Setup” from file: “Tools” ; Parameter: ]\n",
        source.replace("Parameter: 1", "Parameter: 2")
    );
    apply(&mut svc, "CallsTools", &edited, &tools["revision"]);
    assert_eq!(text(&get(&mut svc, "CallsTools")["source"]), edited);

    // MissingFour's key reads as Tools' serial id, but names a file the
    // host does not have: its script is not Tools' Run, and Tools' Setup
    // is not typed into it.
    let four = get(&mut svc, "CallsMissingFour");
    let source = text(&four["source"]);
    assert!(
        source.starts_with(
            "Perform Script [ Specified: From list ; <unknown> from file: “MissingFour” ;"
        ),
        "{source}"
    );
    let typed = format!(
        "{source}Perform Script [ Specified: From list ; “Setup” from file: “MissingFour” ; \
         Parameter: ]\n"
    );
    refused(&mut svc, "CallsMissingFour", &typed, &four["revision"]);

    // A name longer than step text takes is not read: the script stays
    // `<unknown>`.
    let long = get(&mut svc, "CallsLongName");
    assert!(
        text(&long["source"])
            .starts_with("Perform Script [ Specified: From list ; <unknown> from file: “Tools” ;"),
        "{long:#}"
    );

    // One command reads Tools' scripts once, whatever number of scripts
    // it renders perform them and through whichever data source.
    const TOOLS_FILE: u32 = 4;
    let before = index_downloads(&records, TOOLS_FILE);
    let listed = ok(svc.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::Scripts]),
        ..Default::default()
    })));
    let listing = listed.to_string();
    assert!(
        listing.contains("“Setup” from file: “Tools”")
            && listing.contains("“Run” from file: “ToolsAgain”"),
        "{listed:#}"
    );
    assert_eq!(index_downloads(&records, TOOLS_FILE), before + 1);

    // A file the host does not have leaves its script `<unknown>`, which
    // the step's stored id stands for, with the file reference stored
    // beside it: a changed parameter keeps both. Naming Tools instead
    // keeps neither: MissingThree's script 10 is not Tools' Setup.
    let calls = get(&mut svc, "CallsMissingThree");
    let source = text(&calls["source"]);
    let unnamed = "Perform Script [ Specified: From list ; <unknown> from file: “MissingThree” ; \
                   Parameter: ; Stored key 20: ";
    assert!(source.starts_with(unnamed), "{source}");
    assert!(source.contains(" ; Stored reference: "), "{source}");
    let moved = source.replacen("“MissingThree”", "“Tools”", 1);
    refused(&mut svc, "CallsMissingThree", &moved, &calls["revision"]);
    let edited = source.replacen("Parameter: ;", "Parameter: 3 ;", 1);
    apply(&mut svc, "CallsMissingThree", &edited, &calls["revision"]);
    assert_eq!(text(&get(&mut svc, "CallsMissingThree")["source"]), edited);

    handle.shutdown(std::time::Duration::from_secs(2));
}

/// The custom function `Initial ( text )`, id `id`: `Left ( text ; 1 )`.
fn initial_function(id: u64) -> om_hbam::OwnedNode {
    use om_hbam::slot::uint_segment;
    use om_hbam::OwnedNode;

    let parameters = ["text".to_owned()];
    let names = fixture::names();
    let body = om_formula::compile(
        "Left ( text ; 1 )",
        &om_formula::Context {
            parameters: &parameters,
            ..om_formula::Context::new(&names)
        },
    )
    .unwrap();
    OwnedNode::list(
        uint_segment(id),
        vec![
            om_scripts::text_node(&[0x10], "Initial"),
            OwnedNode::leaf(vec![0x20], vec![2, 0, 1]),
            om_scripts::text_node(&[0x21], "text"),
            OwnedNode::list(
                vec![0x23],
                vec![
                    OwnedNode::leaf(vec![5], om_formula::formatted::encode(&body.tokens)),
                    OwnedNode::leaf(vec![6], om_formula::polish::encode(&body.expr)),
                ],
            ),
            OwnedNode::leaf(vec![0x24], vec![1]),
        ],
    )
}

/// `get_source` and `search_source` read every script, field formula and
/// custom function over one connection: each script as `get_script` gives
/// it, each formula as Manage Database shows it, in pages that walk the
/// whole file once, and matches placed by line, column and step.
#[test]
fn bulk_source_is_listed_in_pages_and_searched() {
    use om_author::api::{SearchSourceParams, SourceKind, SourceParams};
    use om_hbam::OwnedNode;
    use serde_json::json;

    // An auto-entered calculation, and a custom function `Initial ( text )`.
    const STAMP: u64 = 0x40;
    let mut root = indexed_tree();
    let tasks = (fixture::TABLE, fixture::OCCURRENCE);
    fixture::add_field(&mut root, fixture::TABLE, STAMP, "Stamp", 1, 1, 0, 0x8, 0);
    fixture::add_formula(
        &mut root,
        &fixture::names(),
        tasks,
        STAMP,
        5,
        "Upper ( Name )",
    );
    root.put(
        &[&[16], &[5]],
        OwnedNode::list(vec![5], vec![initial_function(1)]),
    );
    let file = TempFile::from_tree("author-bulk-source", &root);
    let host = host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));

    let all = ok(service.handle(&Command::GetSource(SourceParams::default())));
    assert_eq!(all["truncated"], false, "{all:#}");
    assert_eq!(all["next_cursor"], Value::Null);
    let items = all["items"].as_array().unwrap();
    let refs: Vec<&str> = items.iter().map(|i| text(&i["ref"])).collect();
    assert_eq!(
        refs,
        [
            "script:1@Tasks.fmp12",
            "script:5@Tasks.fmp12",
            "script:6@Tasks.fmp12",
            "script:7@Tasks.fmp12",
            "field:32769.5@Tasks.fmp12",
            "field:32769.7@Tasks.fmp12",
            "field:32769.64@Tasks.fmp12",
            "field:32770.1@Tasks.fmp12",
            "custom_function:1@Tasks.fmp12",
        ]
    );
    assert_eq!(
        all["totals"],
        json!({"scripts": 4, "fields": 4, "custom_functions": 1, "layouts": 0,
               "layout_objects": 0, "table_view_objects": 0, "value_lists": 0,
               "custom_menus": 0})
    );
    for item in &items[..4] {
        let one = get(&mut service, text(&item["ref"]));
        assert_eq!(item["source"], one["source"]);
        assert_eq!(item["revision"], one["revision"]);
    }
    let tasks_context = json!({"ref": "occurrence:13631489@Tasks.fmp12", "name": "Tasks"});
    assert_eq!(
        items[4]["formulas"],
        json!([{"part": "calculation", "context": tasks_context, "text": "Count * 2"}])
    );
    assert_eq!(items[5]["formulas"][0]["part"], "validation");
    assert_eq!(items[5]["formulas"][0]["text"], "Length ( Self ) <= 3");
    assert_eq!(
        items[6]["formulas"],
        json!([{"part": "auto_enter", "context": tasks_context, "text": "Upper ( Name )"}])
    );
    assert_eq!(items[8]["parameters"], json!(["text"]));
    assert_eq!(items[8]["body"], "Left ( text ; 1 )");

    // Pages of one object, or of 1,000 bytes, walk the same list once.
    for (limit, max_bytes) in [(Some(1), None), (None, Some(1_000))] {
        let mut cursor = None;
        let mut paged = Vec::new();
        loop {
            let page = ok(service.handle(&Command::GetSource(SourceParams {
                limit,
                max_bytes,
                cursor,
                ..SourceParams::default()
            })));
            assert!(page["bytes"].as_u64().unwrap() <= 1_000 || limit.is_some());
            for item in page["items"].as_array().unwrap() {
                paged.push(text(&item["ref"]).to_owned());
            }
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(paged, refs);
    }

    // Letters match in either case unless asked; each match is placed.
    let search = |service: &mut Service, needle: &str, case_sensitive: bool, cursor| {
        ok(service.handle(&Command::SearchSource(SearchSourceParams {
            text: needle.into(),
            case_sensitive,
            limit: Some(1),
            cursor,
            ..SearchSourceParams::default()
        })))
    };
    let mut cursor = None;
    let mut found = Vec::new();
    loop {
        let page = search(&mut service, "LENGTH (", false, cursor);
        assert_eq!(page["total"], 2);
        found.extend(page["matches"].as_array().unwrap().iter().cloned());
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        found,
        [
            json!({"ref": "field:32769.7@Tasks.fmp12", "kind": "field", "name": "Code",
                   "table": "Tasks", "part": "validation", "line": 1, "column": 1,
                   "line_text": "Length ( Self ) <= 3"}),
            json!({"ref": "field:32770.1@Tasks.fmp12", "kind": "field", "name": "Body",
                   "table": "Notes", "part": "validation", "line": 1, "column": 1,
                   "line_text": "Length ( Self ) <= 10"}),
        ]
    );
    assert_eq!(search(&mut service, "LENGTH (", true, None)["total"], 0);
    let who = search(&mut service, "$who", true, None);
    let source = text(&items[1]["source"]);
    let line = source.lines().next().unwrap();
    assert_eq!(
        who["matches"][0],
        json!({"ref": GREETING_REF, "kind": "script", "name": "Greeting", "part": "source",
               "line": 1, "column": line.find("$who").unwrap() + 1, "step": 1,
               "line_text": line})
    );
    let only = ok(service.handle(&Command::SearchSource(SearchSourceParams {
        text: "left".into(),
        include: Some(vec![SourceKind::CustomFunctions]),
        ..SearchSourceParams::default()
    })));
    assert_eq!(only["objects_searched"], 1);
    assert_eq!(only["matches"][0]["part"], "body");
}

/// Bulk source pages on a file built to strain them: every page, as
/// compact JSON, fits `max_bytes` and says its size, even one listing a
/// script of 1,000 nested loops (its text cut, never rendered whole) or a
/// match on a line of wide characters (its line cut around the match). A
/// field formula that calls a custom function reads in a file without a
/// calculation field; a custom function whose parameter names are missing
/// says so, and texts not searched are named only in the room the matches
/// leave. A search cursor goes on past a formula added before it, and
/// refuses a text changed under it. Custom functions read alone, which the
/// connection holds from before, are not given once the host is gone.
#[test]
fn bulk_source_pages_fit_max_bytes_and_cursors_hold() {
    use om_author::api::{SearchSourceParams, SourceKind, SourceParams};
    use om_hbam::slot::uint_segment;
    use om_hbam::OwnedNode;
    use serde_json::json;

    const STAMP: u64 = 0x40;
    const WIDE: u64 = 0x41;
    const NESTED: &str = "script:9@Tasks.fmp12";
    // Loop (71) a thousand times, then End Loop (73).
    let loops = (0..2_000)
        .map(|n| om_scripts::ScriptStep::new(if n < 1_000 { 71 } else { 73 }))
        .collect();
    let mut all = scripts();
    all.push(fixture::script(9, "Nested", loops));
    let mut root = fixture::tree(&all, true);
    let table = uint_segment(fixture::TABLE);
    root.remove(&[&table, &[3], &[5], &uint_segment(fixture::DOUBLED)]);
    let tasks = (fixture::TABLE, fixture::OCCURRENCE);
    let mut names = fixture::names();
    names.add_custom_function(1, "Initial", 1);
    fixture::add_field(&mut root, fixture::TABLE, STAMP, "Stamp", 1, 1, 0, 0x8, 0);
    fixture::add_formula(&mut root, &names, tasks, STAMP, 5, "Initial ( Name )");
    fixture::add_field(&mut root, fixture::TABLE, WIDE, "Wide", 1, 1, 0, 0x8, 0);
    let wide = format!("\"xyz{}\"", "界".repeat(500));
    fixture::add_formula(&mut root, &names, tasks, WIDE, 5, &wide);
    // Six functions without their parameter names or body, between two
    // whose bodies match `Left`.
    let mut functions = vec![initial_function(1)];
    for id in 2..=7 {
        functions.push(OwnedNode::list(
            uint_segment(id),
            vec![
                om_scripts::text_node(&[0x10], "Broken"),
                OwnedNode::leaf(vec![0x20], vec![2, 0, 1]),
            ],
        ));
    }
    functions.push(initial_function(8));
    root.put(&[&[16], &[5]], OwnedNode::list(vec![5], functions));
    let file = TempFile::from_tree("author-bulk-bounds", &root);
    let host = host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));
    let fits = |page: &Value| {
        let size = serde_json::to_vec(page).unwrap().len();
        assert!(size <= 1_000 && page["bytes"] == size, "{size}: {page:#}");
    };

    let mut cursor = None;
    let mut cut = None;
    loop {
        let page = ok(service.handle(&Command::GetSource(SourceParams {
            include: Some(vec![SourceKind::Scripts]),
            max_bytes: Some(1_000),
            cursor,
            ..SourceParams::default()
        })));
        fits(&page);
        if page["items"][0]["ref"] == NESTED {
            cut = Some(page.clone());
        }
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    let cut = cut.expect("the nested script listed");
    let whole = get(&mut service, NESTED);
    let whole = text(&whole["source"]);
    let kept = text(&cut["items"][0]["source"]);
    assert_eq!(cut["items"][0]["cut"], true);
    assert_eq!(cut["cut"][0]["bytes"], whole.len());
    assert_eq!(cut["cut"][0]["kept_bytes"], kept.len());
    assert!(whole.starts_with(kept) && !kept.is_empty());

    let search = |service: &mut Service, needle: &str, limit, max_bytes, cursor| {
        service.handle(&Command::SearchSource(SearchSourceParams {
            text: needle.into(),
            limit,
            max_bytes,
            cursor,
            ..SearchSourceParams::default()
        }))
    };
    let found = ok(search(&mut service, "xyz", None, Some(1_000), None));
    fits(&found);
    let hit = &found["matches"][0];
    assert_eq!(hit["ref"], "field:32769.65@Tasks.fmp12");
    assert_eq!(
        (&hit["column"], &hit["line_text_column"]),
        (&json!(2), &json!(1))
    );
    assert!(text(&hit["line_text"]).starts_with("\"xyz界"));
    fits(&ok(search(&mut service, "loop", None, Some(1_000), None)));

    let found = ok(search(&mut service, "initial", None, None, None));
    assert_eq!(found["total"], 1);
    assert_eq!(found["matches"][0]["part"], "auto_enter");
    assert_eq!(found["matches"][0]["line_text"], "Initial ( Name )");

    let functions = ok(service.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::CustomFunctions]),
        ..SourceParams::default()
    })));
    let broken = &functions["items"][1];
    assert_eq!(broken["parameters"], Value::Null);
    assert_eq!(
        broken["parameters_unreadable"],
        "the parameter names are not stored"
    );
    assert_eq!(broken["body"], Value::Null);

    // Each match is listed, however many texts before it were not
    // searched: those are named in the room the matches leave.
    let mut cursor = None;
    let mut found = Vec::new();
    loop {
        let page = ok(service.handle(&Command::SearchSource(SearchSourceParams {
            text: "Left".into(),
            include: Some(vec![SourceKind::CustomFunctions]),
            max_bytes: Some(1_000),
            cursor,
            ..SearchSourceParams::default()
        })));
        fits(&page);
        assert_eq!(page["not_searched"]["total"], 6, "{page:#}");
        for hit in page["matches"].as_array().unwrap() {
            found.push(text(&hit["ref"]).to_owned());
        }
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(
        found,
        [
            "custom_function:1@Tasks.fmp12",
            "custom_function:8@Tasks.fmp12"
        ]
    );

    // A cursor from the file as it was, read against a copy with an
    // auto-entered calculation added to Code before its validation, then
    // against one with that validation changed.
    let first = ok(search(&mut service, "Length (", Some(1), None, None));
    assert_eq!(first["matches"][0]["ref"], "field:32769.7@Tasks.fmp12");
    let cursor = text(&first["next_cursor"]).to_owned();
    let mut added = root.clone();
    fixture::set_field_options(&mut added, fixture::TABLE, fixture::CODE, 0x8);
    fixture::add_formula(
        &mut added,
        &names,
        tasks,
        fixture::CODE,
        5,
        "Upper ( Name )",
    );
    let mut changed = root.clone();
    let code = "Length ( Self ) <= 4";
    fixture::add_formula(&mut changed, &names, tasks, fixture::CODE, 0x19, code);
    for (tag, tree) in [("added", added), ("changed", changed)] {
        let file = TempFile::from_tree(&format!("author-bulk-{tag}"), &tree);
        let copy = common::host(&file, "OpenMaker Server test");
        let mut service = Service::new(target(&copy, ACCOUNT, PASSWORD));
        let next = search(
            &mut service,
            "Length (",
            Some(1),
            None,
            Some(cursor.clone()),
        );
        if tag == "added" {
            let next = ok(next);
            assert_eq!(next["matches"][0]["ref"], "field:32770.1@Tasks.fmp12");
            assert_eq!(next["next_cursor"], Value::Null);
        } else {
            assert_eq!(error(next)["kind"], "conflict");
        }
    }

    // A first match that does not fit beside the page's own fields at
    // their largest, all kinds searched, is sized once they are known, and
    // listed alone: a label named with 75 wide characters, hidden when
    // "Ping" & "Ping".
    let mut labeled = form_tree();
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(fixture::OCCURRENCE);
    let pings = "\"Ping\" & \"Ping\"";
    let compiled = om_formula::compile(pings, &ctx).unwrap();
    let hide = om_scripts::Calculation {
        context: Some(om_formula::Key::from_id(fixture::OCCURRENCE).0),
        formatted: Some(om_formula::formatted::encode(&compiled.tokens)),
        polish: Some(om_formula::polish::encode(&compiled.expr)),
    };
    let label = [
        &[4][..],
        &[5],
        &uint_segment(fixture::LAYOUT),
        &[5],
        &serial::encode(NAME_LABEL),
    ];
    labeled.put(&[&label[..], &[&[0x8d]]].concat(), hide.encode(&[]));
    let wide = "界".repeat(75);
    labeled.put(
        &[&label[..], &[&[0x10]]].concat(),
        om_scripts::text_node(&[], &wide),
    );
    let file = TempFile::from_tree("author-bulk-label", &labeled);
    let copy = common::host(&file, "OpenMaker Server test");
    let mut copied = Service::new(target(&copy, ACCOUNT, PASSWORD));
    let mut cursor = None;
    let mut columns = Vec::new();
    loop {
        let page = ok(search(&mut copied, "Ping", None, Some(1_000), cursor));
        fits(&page);
        assert_eq!((&page["total"], &page["listed"]), (&json!(2), &json!(1)));
        let hit = &page["matches"][0];
        assert_eq!(
            (text(&hit["name"]), text(&hit["line_text"])),
            (&*wide, pings)
        );
        columns.push(hit["column"].clone());
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(columns, [2, 11]);

    // Custom functions alone are read from what the connection holds only
    // once the host answers: with the host stopped and its connections
    // closed, neither command gives the copy.
    let alone = Some(vec![SourceKind::CustomFunctions]);
    let get = |service: &mut Service| {
        service.handle(&Command::GetSource(SourceParams {
            include: alone.clone(),
            ..SourceParams::default()
        }))
    };
    ok(get(&mut service));
    host.stop();
    assert!(host.handle.close_connections() > 0);
    assert_eq!(error(get(&mut service))["kind"], "connection");
    let found = service.handle(&Command::SearchSource(SearchSourceParams {
        text: "Left".into(),
        include: alone.clone(),
        ..SearchSourceParams::default()
    }));
    assert_eq!(error(found)["kind"], "connection");
}

/// A layout object's formulas are source: `search_source` finds a field's
/// name in the Name field's hide condition and conditional format, each
/// placed by the object's reference, its part and the format's index, and
/// in a button's calculated icon (`KButtonIconSvgCalc`, key `0x91`), and
/// `get_source` lists them with their context. So are the other stored
/// formulas that name it (calc-encoding.md 8): a table view object's
/// trigger parameter, keyed apart from the layout's objects and named by
/// its own attributes; a container field's external storage path and
/// display names; a calculated value list's calculation, but not one kept
/// by a list of field values, nor a storage path kept by a field stored in
/// the file; and a custom menu item's name and install-when formulas,
/// which have no context. A field stored externally with no path lists
/// the path as unreadable.
#[test]
fn bulk_source_reads_layout_formulas() {
    use om_author::api::{SearchSourceParams, SourceKind, SourceParams};
    use om_hbam::slot::uint_segment;
    use om_hbam::OwnedNode;
    use om_layout::encode;
    use serde_json::json;

    const OBJECT: &str = "layout_object:1.2@Tasks.fmp12";
    const ICON_BUTTON: u64 = 4;
    const BUTTON: &str = "layout_object:1.4@Tasks.fmp12";
    const COLUMN: &str = "table_view_object:1.2@Tasks.fmp12";
    const ATTACHMENT: u64 = 50;
    const ATTACHED: &str = "field:32769.50@Tasks.fmp12";
    const SCAN: u64 = 51;
    const LIST: &str = "value_list:6@Tasks.fmp12";
    const MENU: &str = "custom_menu:1@Tasks.fmp12";
    let mut root = form_tree();
    let names = fixture::names();
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(fixture::OCCURRENCE);
    let formula = |text: &str| {
        let compiled = om_formula::compile(text, &ctx).unwrap();
        om_scripts::Calculation {
            context: Some(om_formula::Key::from_id(fixture::OCCURRENCE).0),
            formatted: Some(om_formula::formatted::encode(&compiled.tokens)),
            polish: Some(om_formula::polish::encode(&compiled.expr)),
        }
        .encode(&[])
    };
    let (layout, object) = (uint_segment(fixture::LAYOUT), serial::encode(NAME_FIELD));
    let attributes: [&[u8]; 5] = [&[4], &[5], &layout, &[5], &object];
    // Hide object when (141), and conditional format 1 (138, 00 01, 5).
    root.put(
        &[&attributes[..], &[&[0x8d]]].concat(),
        formula("IsEmpty ( Tasks::Name )"),
    );
    root.put(
        &[&attributes[..], &[&[0x8a], &[0, 1], &[5]]].concat(),
        formula("Length ( Tasks::Name ) > 20"),
    );
    // A button with the "Calculated icon" flag 0x4 (layout-model.md
    // 5.3.4), its icon formula at 0x91.
    let store_path: [&[u8]; 4] = [&[4], &[5], &layout, &[7]];
    let store = root.at(&store_path).and_then(|n| n.value.clone()).unwrap();
    let mut flags = Vec::new();
    encode::uint(1, 0x4, &mut flags);
    let mut button = Vec::new();
    encode::uint(1, u64::from(encode::BUTTON), &mut button);
    encode::uint(2, ICON_BUTTON, &mut button);
    encode::bytes(16, &flags, &mut button);
    let store = encode::append_to_store(&store, &[ICON_BUTTON], &[button]);
    root.put(&store_path, om_hbam::OwnedNode::leaf(Vec::new(), store));
    root.put(
        &[
            &[4],
            &[5],
            &layout,
            &[5],
            &serial::encode(ICON_BUTTON),
            &[0x91],
        ],
        formula("\"<svg/>\" & Tasks::Name"),
    );
    // The table view's column 2 (layout-model.md 10.14), its OnObjectExit
    // parameter naming the field.
    let column = encode::field_object(
        NAME_FIELD,
        &om_layout::Rect::default(),
        serial::decode(&uint_segment(fixture::OCCURRENCE)).unwrap(),
        fixture::NAME,
    );
    let view: [&[u8]; 4] = [&[4], &[5], &layout, &[0x0d]];
    let columns = encode::append_to_store(&[], &[NAME_FIELD], &[column]);
    root.put(
        &[&view[..], &[&[7]]].concat(),
        om_scripts::bytes_node(&[], &columns),
    );
    let trigger: [&[u8]; 6] = [&[5], &object, &[0x30], &[5], &[0, 2], &[0x31]];
    root.put(&[&view[..], &trigger].concat(), formula("Tasks::Name"));
    root.put(
        &[&view[..], &[&[5], &object, &[0x10]]].concat(),
        om_scripts::text_node(&[], "Name column"),
    );
    // Attachment, stored externally, with its path and display names; a
    // path kept on Name, stored in the file.
    let in_tasks = (fixture::TABLE, fixture::OCCURRENCE);
    fixture::add_field(
        &mut root,
        fixture::TABLE,
        ATTACHMENT,
        "Attachment",
        1,
        6,
        0,
        0x3000,
        0,
    );
    // Scan, stored externally with no path stored.
    fixture::add_field(&mut root, fixture::TABLE, SCAN, "Scan", 1, 6, 0, 0x3000, 0);
    for (field, key, text) in [
        (ATTACHMENT, 0x27, "\"Tasks/\" & Tasks::Name"),
        (ATTACHMENT, 0x31, "Upper ( Tasks::Name )"),
        (fixture::NAME, 0x27, "Tasks::Name"),
    ] {
        fixture::add_formula(&mut root, &names, in_tasks, field, key, text);
    }
    // Value list 6 calculated (type 3, no fields, the separator " " as
    // `fixture::code_in_list_of` spells it; file-metadata.md 6.2), and
    // list 5 of Name's values keeping one.
    fixture::code_in_names_list(&mut root);
    root.put(&[&[0x21], &[5], &[5], &[5]], formula("Tasks::Name"));
    let calculated = vec![3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, b' '];
    let list: [&[u8]; 3] = [&[0x21], &[5], &[6]];
    root.put(
        &[&list[..], &[&[0x10]]].concat(),
        om_scripts::text_node(&[], "Task Names"),
    );
    root.put(
        &[&list[..], &[&[2]]].concat(),
        OwnedNode::leaf(Vec::new(), calculated),
    );
    root.put(
        &[&list[..], &[&[5]]].concat(),
        formula("List ( Tasks::Name )"),
    );
    // Custom menu 1's item 1: its name and install-when formulas
    // (calc-encoding.md 8.1), with no context as FileMaker stores them.
    let menu: [&[u8]; 3] = [&[0x41], &[5], &[1]];
    root.put(
        &[&menu[..], &[&[0x10]]].concat(),
        om_scripts::text_node(&[], "Tasks"),
    );
    for (key, text) in [
        (0x10, "\"Rename \" & Tasks::Name"),
        (0x25, "not IsEmpty ( Tasks::Name )"),
    ] {
        let mut node = formula(text);
        node.set_child(OwnedNode::leaf(
            vec![4],
            om_scripts::Calculation::NO_CONTEXT.to_vec(),
        ));
        root.put(&[&menu[..], &[&[5], &[1], &[key]]].concat(), node);
    }
    let file = TempFile::from_tree("author-bulk-layouts", &root);
    let host = host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));

    // A page a match: the cursor goes on within the object, part by part.
    let mut cursor = None;
    let mut found = Vec::new();
    loop {
        let page = ok(service.handle(&Command::SearchSource(SearchSourceParams {
            text: "Tasks::Name".into(),
            limit: Some(1),
            cursor,
            ..SearchSourceParams::default()
        })));
        found.extend(page["matches"].as_array().unwrap().iter().cloned());
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    let on_layout: Vec<&Value> = found.iter().filter(|m| m["ref"] == OBJECT).collect();
    assert!(found.iter().any(|m| m["kind"] == "script"), "{found:#?}");
    assert_eq!(
        on_layout,
        [
            &json!({"ref": OBJECT, "kind": "layout_object", "name": null, "layout": "Tasks",
                    "part": "conditional_format", "index": 1, "line": 1, "column": 10,
                    "line_text": "Length ( Tasks::Name ) > 20"}),
            &json!({"ref": OBJECT, "kind": "layout_object", "name": null, "layout": "Tasks",
                    "part": "hide_condition", "line": 1, "column": 11,
                    "line_text": "IsEmpty ( Tasks::Name )"}),
        ]
    );
    // The other stored formulas, in listing order; none kept on Name.
    let stored: Vec<&Value> = found
        .iter()
        .filter(|m| [ATTACHED, COLUMN, LIST, MENU].contains(&text(&m["ref"])))
        .collect();
    assert_eq!(
        stored,
        [
            &json!({"ref": ATTACHED, "kind": "field", "name": "Attachment", "table": "Tasks",
                    "part": "storage_path", "line": 1, "column": 12,
                    "line_text": "\"Tasks/\" & Tasks::Name"}),
            &json!({"ref": ATTACHED, "kind": "field", "name": "Attachment", "table": "Tasks",
                    "part": "display_names", "line": 1, "column": 9,
                    "line_text": "Upper ( Tasks::Name )"}),
            &json!({"ref": COLUMN, "kind": "table_view_object", "name": "Name column",
                    "layout": "Tasks", "part": "script_trigger", "index": 2, "event": "OnObjectExit", "line": 1,
                    "column": 1, "line_text": "Tasks::Name"}),
            &json!({"ref": LIST, "kind": "value_list", "name": "Task Names",
                    "part": "calculation", "line": 1, "column": 8,
                    "line_text": "List ( Tasks::Name )"}),
            &json!({"ref": MENU, "kind": "custom_menu", "name": "Tasks", "part": "item_name",
                    "index": 1, "line": 1, "column": 13,
                    "line_text": "\"Rename \" & Tasks::Name"}),
            &json!({"ref": MENU, "kind": "custom_menu", "name": "Tasks",
                    "part": "item_install_when", "index": 1, "line": 1, "column": 15,
                    "line_text": "not IsEmpty ( Tasks::Name )"}),
        ]
    );
    let name_field = "field:32769.1@Tasks.fmp12";
    assert!(!found.iter().any(|m| m["ref"] == name_field), "{found:#?}");
    let on_button: Vec<&Value> = found.iter().filter(|m| m["ref"] == BUTTON).collect();
    assert_eq!(
        on_button,
        [
            &json!({"ref": BUTTON, "kind": "layout_object", "name": null, "layout": "Tasks",
                 "part": "calculated_icon", "line": 1, "column": 12,
                 "line_text": "\"<svg/>\" & Tasks::Name"})
        ]
    );

    let listed = ok(service.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::Layouts]),
        ..SourceParams::default()
    })));
    let tasks = json!({"ref": "occurrence:13631489@Tasks.fmp12", "name": "Tasks"});
    assert_eq!(listed["totals"]["layout_objects"], 2);
    assert_eq!(listed["totals"]["table_view_objects"], 1);
    let layout = json!({"ref": "layout:1@Tasks.fmp12", "name": "Tasks"});
    assert_eq!(
        listed["items"],
        json!([{
            "kind": "layout_object", "ref": OBJECT, "key": NAME_FIELD, "name": null,
            "object_kind": "field", "layout": layout,
            "formulas": [
                {"part": "conditional_format", "index": 1, "context": tasks,
                 "text": "Length ( Tasks::Name ) > 20"},
                {"part": "hide_condition", "context": tasks, "text": "IsEmpty ( Tasks::Name )"},
            ],
        }, {
            "kind": "layout_object", "ref": BUTTON, "key": ICON_BUTTON, "name": null,
            "object_kind": "button", "layout": layout,
            "formulas": [
                {"part": "calculated_icon", "context": tasks,
                 "text": "\"<svg/>\" & Tasks::Name"},
            ],
        }, {
            "kind": "table_view_object", "ref": COLUMN, "key": NAME_FIELD, "name": "Name column",
            "object_kind": "field", "layout": layout,
            "formulas": [
                {"part": "script_trigger", "index": 2, "event": "OnObjectExit",
                 "context": tasks, "text": "Tasks::Name"},
            ],
        }])
    );
    let listed = ok(service.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::CustomMenus, SourceKind::ValueLists]),
        ..SourceParams::default()
    })));
    assert_eq!(
        listed["items"],
        json!([{
            "kind": "value_list", "ref": LIST, "id": 6, "name": "Task Names",
            "formulas": [{"part": "calculation", "context": tasks,
                          "text": "List ( Tasks::Name )"}],
        }, {
            "kind": "custom_menu", "ref": MENU, "id": 1, "name": "Tasks",
            "formulas": [
                {"part": "item_name", "index": 1, "context": null,
                 "text": "\"Rename \" & Tasks::Name"},
                {"part": "item_install_when", "index": 1, "context": null,
                 "text": "not IsEmpty ( Tasks::Name )"},
            ],
        }])
    );

    // Pages of one object walk every kind once, by their cursors.
    let all = ok(service.handle(&Command::GetSource(SourceParams::default())));
    let items = all["items"].as_array().unwrap();
    let refs: Vec<&str> = items.iter().map(|i| text(&i["ref"])).collect();
    assert!(refs.ends_with(&[BUTTON, COLUMN, LIST, MENU]), "{refs:?}");
    let attached = items.iter().find(|i| i["ref"] == ATTACHED).unwrap();
    assert_eq!(
        attached["formulas"],
        json!([
            {"part": "storage_path", "context": tasks, "text": "\"Tasks/\" & Tasks::Name"},
            {"part": "display_names", "context": tasks, "text": "Upper ( Tasks::Name )"},
        ])
    );
    let scan = items.iter().find(|i| i["id"] == SCAN).unwrap();
    assert_eq!(
        scan["formulas"],
        json!([{"part": "storage_path", "context": null, "text": null,
                "unreadable": "the field is stored externally but stores no path formula"}])
    );
    let mut cursor = None;
    let mut paged = Vec::new();
    loop {
        let page = ok(service.handle(&Command::GetSource(SourceParams {
            limit: Some(1),
            cursor,
            ..SourceParams::default()
        })));
        paged.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["ref"].clone()),
        );
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(paged.iter().map(text).collect::<Vec<_>>(), refs);
}

/// What a bulk read of layouts bounds: a formula stored without its
/// formatted text whose names print it past 16 MiB is not searched, one
/// past 16 MiB only as JSON is; a trigger whose event is not keyed by two
/// bytes is listed with no index and not searched, so it takes no other
/// trigger's place; a layout of more than 100,000 objects, its store
/// keyed `00 07`, is counted, not decoded, and said so, as is a layout
/// whose objects, or whose table view's objects, repeat an id; a custom
/// menu item's formula whose stored text passes 1 MiB is not decoded, so
/// not searched.
#[test]
fn bulk_source_bounds_layout_formulas() {
    use om_author::api::{SearchSourceParams, SourceKind, SourceParams};
    use om_hbam::slot::uint_segment;
    use om_layout::encode;
    use serde_json::json;

    const TASKS: &str = "layout:1@Tasks.fmp12";
    const LABEL: &str = "layout_object:1.1@Tasks.fmp12";
    const RECTANGLE: &str = "layout_object:1.3@Tasks.fmp12";
    const NOTES: &str = "layout:2@Tasks.fmp12";
    const COPIES: &str = "layout:3@Tasks.fmp12";
    const LENGTHY: u64 = 40;
    const SLASHED: u64 = 41;
    let mut root = form_tree();
    let mut names = fixture::names();
    // Compiled with a short name, read with its stored one.
    names.add_field(fixture::TABLE, LENGTHY, "Lengthy");
    names.add_field(fixture::TABLE, SLASHED, "Slashed");
    let mut ctx = om_formula::Context::new(&names);
    ctx.occurrence = Some(fixture::OCCURRENCE);
    let context = Some(om_formula::Key::from_id(fixture::OCCURRENCE).0);
    let formula = |text: &str| {
        let compiled = om_formula::compile(text, &ctx).unwrap();
        om_scripts::Calculation {
            context: context.clone(),
            formatted: Some(om_formula::formatted::encode(&compiled.tokens)),
            polish: Some(om_formula::polish::encode(&compiled.expr)),
        }
        .encode(&[])
    };
    let tasks = uint_segment(fixture::LAYOUT);
    let notes = uint_segment(fixture::NOTES_LAYOUT);

    // The rectangle hides when a field of 20,000 characters, named 900
    // times, is empty: 18,000,000 bytes as text, from a formula stored
    // without its formatted text.
    let lengthy = format!("Lengthy{}", "x".repeat(19_993));
    fixture::add_field(&mut root, fixture::TABLE, LENGTHY, &lengthy, 1, 1, 0, 0, 0);
    let group = format!("( {} )", vec!["Lengthy"; 30].join(" & "));
    let compiled = om_formula::compile(&vec![group; 30].join(" & "), &ctx).unwrap();
    let compiled_only = om_scripts::Calculation {
        context: context.clone(),
        formatted: None,
        polish: Some(om_formula::polish::encode(&compiled.expr)),
    };
    root.put(
        &[
            &[4],
            &[5],
            &tasks,
            &[5],
            &serial::encode(FOOT_RECTANGLE),
            &[0x8d],
        ],
        compiled_only.encode(&[]),
    );
    // The label hides by "Ping" and a field of 10,000 characters, most of
    // them backslashes, named 900 times: about 9,000,000 bytes as text,
    // twice that as JSON.
    let slashed = format!("Slashed{}", "\\".repeat(9_993));
    fixture::add_field(&mut root, fixture::TABLE, SLASHED, &slashed, 1, 1, 0, 0, 0);
    let group = format!("( {} )", vec!["Slashed"; 30].join(" & "));
    let text = format!("\"Ping\" & {}", vec![group; 30].join(" & "));
    let compiled = om_formula::compile(&text, &ctx).unwrap();
    let compiled_only = om_scripts::Calculation {
        context: context.clone(),
        formatted: None,
        polish: Some(om_formula::polish::encode(&compiled.expr)),
    };
    root.put(
        &[
            &[4],
            &[5],
            &tasks,
            &[5],
            &serial::encode(NAME_LABEL),
            &[0x8d],
        ],
        compiled_only.encode(&[]),
    );
    // The Tasks layout's OnLayoutEnter (`00 65`) and an event keyed by one
    // byte (`65`), each with the parameter "Ping".
    for event in [&[0, 0x65][..], &[0x65]] {
        root.put(
            &[&[4], &[5], &tasks, &[0x30], &[5], event, &[0x31]],
            formula("\"Ping\""),
        );
    }
    // The Notes layout with 100,001 rectangles, about 800 KB, its store
    // keyed `00 07`, the number 7 as decoding reads it, the first
    // rectangle hidden by a formula that holds "Ping"; and a Copies
    // layout of three rectangles that each have the id 1, hidden by it.
    let rectangles = |keys: &mut dyn Iterator<Item = u64>| {
        let mut store = Vec::new();
        for key in keys {
            let mut object = Vec::new();
            encode::uint(1, 5, &mut object);
            encode::uint(2, key, &mut object);
            encode::bytes(2, &object, &mut store);
        }
        om_scripts::bytes_node(&[], &store)
    };
    let copies = uint_segment(3);
    root.put(
        &[&[4], &[5], &copies, &[16]],
        om_scripts::text_node(&[], "Copies"),
    );
    for (layout, store, objects) in [
        (&notes, &[0, 7][..], rectangles(&mut (1..=100_001))),
        (&copies, &[7], rectangles(&mut [1, 1, 1].into_iter())),
    ] {
        root.put(&[&[4], &[5], layout, store], objects);
        root.put(
            &[&[4], &[5], layout, &[5], &serial::encode(1), &[0x8d]],
            formula("\"Ping\" = \"\""),
        );
    }
    // Copies' table view repeats an id too.
    let view = rectangles(&mut [1, 1].into_iter());
    root.put(&[&[4], &[5], &copies, &[0x0d], &[7]], view);
    // Custom menu 1's item 1 is named by a formula holding "Ping" whose
    // stored text passes 1 MiB.
    let long = format!("\"Ping\" & \"{}\"", "x".repeat(1 << 20));
    root.put(&[&[0x41], &[5], &[1], &[5], &[1], &[0x10]], formula(&long));
    let file = TempFile::from_tree("author-bulk-layout-bounds", &root);
    let host = host(&file, "OpenMaker Server test");
    let mut service = Service::new(target(&host, ACCOUNT, PASSWORD));

    let page = ok(service.handle(&Command::SearchSource(SearchSourceParams {
        text: "Ping".into(),
        include: Some(vec![SourceKind::Layouts, SourceKind::CustomMenus]),
        ..SearchSourceParams::default()
    })));
    assert_eq!(
        page["matches"][0],
        json!({"ref": TASKS, "kind": "layout", "name": "Tasks", "part": "script_trigger",
               "index": 101, "event": "OnLayoutEnter", "line": 1, "column": 2,
               "line_text": "\"Ping\""})
    );
    let label = &page["matches"][1];
    assert_eq!(
        (&label["ref"], &label["part"], &label["column"]),
        (&json!(LABEL), &json!("hide_condition"), &json!(2))
    );
    assert_eq!(page["total"], 2);
    let malformed = "the trigger's event is not keyed by two bytes, so its parameter was not read";
    let many = "the layout has more than 100,000 objects, so their formulas were not read";
    let repeated = "the layout's objects repeat an id, so their formulas were not read";
    let view = "the table view's objects repeat an id, so their formulas were not read";
    assert_eq!(
        page["not_searched"],
        json!({"total": 6, "texts": [
            {"ref": TASKS, "part": "script_trigger", "reason": malformed},
            {"ref": RECTANGLE, "part": "hide_condition",
             "reason": "the text is too long to search (16 MiB)"},
            {"ref": NOTES, "part": "objects", "reason": many},
            {"ref": COPIES, "part": "objects", "reason": repeated},
            {"ref": COPIES, "part": "table_view", "reason": view},
            {"ref": "custom_menu:1@Tasks.fmp12", "part": "item_name", "index": 1,
             "reason": "the formula's stored text passes 1 MiB, so it was not read"},
        ]})
    );

    let first = ok(service.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::Layouts]),
        limit: Some(1),
        ..SourceParams::default()
    })));
    let tasks_context = json!({"ref": "occurrence:13631489@Tasks.fmp12", "name": "Tasks"});
    assert_eq!(
        first["items"][0]["formulas"],
        json!([
            {"part": "script_trigger", "context": null, "text": null, "unreadable": malformed},
            {"part": "script_trigger", "index": 101, "event": "OnLayoutEnter",
             "context": tasks_context, "text": "\"Ping\""},
        ])
    );
    let notes_page = ok(service.handle(&Command::GetSource(SourceParams {
        include: Some(vec![SourceKind::Layouts]),
        cursor: Some(RECTANGLE.into()),
        ..SourceParams::default()
    })));
    assert_eq!(
        notes_page["items"],
        json!([{"kind": "layout", "ref": NOTES, "id": 2, "name": "Notes",
                "formulas": [{"part": "objects", "context": null, "text": null,
                              "unreadable": many}]},
               {"kind": "layout", "ref": COPIES, "id": 3, "name": "Copies",
                "formulas": [{"part": "objects", "context": null, "text": null,
                              "unreadable": repeated},
                             {"part": "table_view", "context": null, "text": null,
                              "unreadable": view}]}])
    );
}
