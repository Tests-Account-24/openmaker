//! OpenMaker Server hosting files from the store engine (`--engine store`,
//! docs/server-storage.md 5, 11): each file imported into the store folder
//! at startup and served read-only from its tree. Every read of the other
//! test servers is also answered through a store copy and compared
//! (`engine::copies`); these tests check what the store engine alone does:
//! a client's writes refused as on a file the server hosts read-only, what
//! it cannot do yet answering "unavailable" (error 3), a file the import
//! refuses left out, and a file the administrator opens again imported
//! again once it changed. With them, how an Open of a file the session has
//! open is answered: FileMaker Pro's second Open of a file hosted read
//! only, before its Login, gets the first reply again, and every other one
//! starts the file anew.

#[path = "fixtures/tasks.rs"]
mod fixture;
#[path = "fixtures/server.rs"]
mod server;

use std::time::{Duration, Instant};

use fixture::{TempFile, ACCOUNT, FILE, INTERNAL_CREATION, NAME, PASSWORD, TABLE};
use om_hbam::slot::uint_segment;
use om_hbam::{serial, OwnedNode};
use om_protocol::{authoring, container, schema, write, LoginEnvironment, Resume};
use om_scripts::{Script, ScriptStep};
use om_server::{FileStatus, Notice};
use om_session::Session;
use server::{records_of, start_hosting, start_on_store};

/// A store folder for one test, removed when dropped.
struct StoreDir(std::path::PathBuf);

impl StoreDir {
    fn new(tag: &str) -> StoreDir {
        let path = std::env::temp_dir().join(format!(
            "om-store-engine-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        StoreDir(path)
    }
}

impl Drop for StoreDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_file_hosted_from_the_store_reads_as_from_the_file_engine() {
    let file = TempFile::new("store-engine-reads", &[], true);
    let before = std::fs::read(&file.0).unwrap();
    let store = StoreDir::new("reads");
    let (port, _) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
    let (mut client, _) = server::logged_in(port, "store");
    let stored = records_of(&mut client, TABLE);
    // Its store copy restarts to replay its log, as the first copy read
    // twice does on the servers of one test in eight.
    #[cfg(debug_assertions)]
    let (port, handle) = start_hosting(&[(FILE, &file)], |s| s.replaying_store_copies());
    #[cfg(not(debug_assertions))]
    let (port, handle) = start_hosting(&[(FILE, &file)], |s| s);
    let (mut client, _) = server::logged_in(port, "file");
    let loaded = records_of(&mut client, TABLE);
    assert!(!stored.is_empty());
    assert_eq!(stored, loaded);
    assert_eq!(std::fs::read(&file.0).unwrap(), before);
    // The file engine's server also answered each read through a store
    // copy (`engine::copies`): this test claims that comparison for every
    // read it counts (each call through the test switch), so it fails when
    // nothing was compared, the copy could not be made, or a read was of
    // any other kind (a later version, told to fail, run once).
    #[cfg(debug_assertions)]
    {
        let compared = handle.store_comparisons().expect("a server checking reads");
        assert!(compared.compared > 0, "{compared:?}");
        // Some were read after the copy's store was stopped and opened
        // again, replaying its log, and some after a clean stop's
        // compaction, the open replaying nothing (`Held::next` asserts it).
        assert!(compared.replayed > 0, "{compared:?}");
        assert!(compared.checkpointed > 0, "{compared:?}");
        assert_eq!(
            (
                compared.no_copy,
                compared.changed,
                compared.failing,
                compared.single_run
            ),
            (0, 0, 0, 0),
            "{compared:?}"
        );
    }
}

/// A store-engine server stopped as an administrator stops it (its event
/// log closed, `ServerHandle::close_event_log`, after which the store is
/// compacted) leaves nothing for the next start on its store folder to
/// replay (review of #1872, P1-2: with the server's stop taking no
/// checkpoint, nothing failed). The first start imports the file after its
/// open's compaction, so only the stop's leaves nothing.
#[test]
fn a_server_stopped_cleanly_leaves_nothing_for_the_next_start_to_replay() {
    let file = TempFile::new("store-engine-stop", &[], true);
    let store = StoreDir::new("stop");
    let (_, handle) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
    assert!(handle.shutdown(Duration::from_secs(10)));
    handle.close_connections();
    assert!(handle.close_event_log(Duration::from_secs(10)));
    drop(handle);
    // Its serving thread lets go of the store folder's lock as it ends;
    // until then the folder is refused as one another process holds.
    let deadline = Instant::now() + Duration::from_secs(10);
    let again = loop {
        match server::try_start_on_store(&[(FILE, &file)], &store.0) {
            Ok((_, again)) => break again,
            Err(why) if why.contains("in use by another process") && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(why) => panic!("the second start: {why}"),
        }
    };
    assert_eq!(again.store_replayed(), Some(0));
}

/// The Tasks file with field work deferred for a field whose definition is
/// gone, which no server can do: the file engine hosts it read-only
/// (`ReadOnlyCause::DeferredWork`), and so the store engine's answers can
/// be compared with a read-only file's. Its field catalog comes back too.
fn read_only_tasks(tag: &str, scripts: &[Script]) -> (TempFile, OwnedNode) {
    let mut root = fixture::tree(scripts, true);
    let catalog = fixture::defer_undoable_work(&mut root);
    (TempFile::from_tree(tag, &root), catalog)
}

/// network-protocol.md 5.6.4: FileMaker Server answers the Open of a file
/// it hosts read only with the reply's read-only bool set, and FileMaker
/// Pro then refuses every change itself. Each engine sets it for a file it
/// holds read only, whatever the cause (field work no server can do on the
/// file engine; every file on the store engine). FileMaker Pro's own
/// sequence on such a file goes through on both: Open, at once Open again
/// with the first reply's session value under transaction id 2, answered
/// with the first reply byte for byte, Login with that reply's nonce, and a
/// read. Once the Login is accepted, an Open with that session value is no
/// longer that pair: it ends the session's Login on the file and answers
/// anew, as any other Open of an open file does.
#[test]
fn a_file_hosted_read_only_is_opened_as_filemaker_pro_opens_it() {
    let (file, _) = read_only_tasks("store-engine-open", &[]);
    let store = StoreDir::new("open");
    let (by_file, _) = start_hosting(&[(FILE, &file)], |s| s);
    let (by_store, _) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
    for port in [by_file, by_store] {
        opened_as_filemaker_pro(port);
    }
}

/// Open [`FILE`] on `port`, hosted read only, as FileMaker Pro opened it
/// (spec 5.6.4), log in and read its records; then open it again after
/// the Login.
fn opened_as_filemaker_pro(port: u16) {
    let mut session = server::connected(port, "opened twice");
    let first = session.open_file("127.0.0.1", FILE).unwrap();
    assert!(first.read_only, "{first:?}");
    let again = session.perform(&open_again(first.session_value)).unwrap();
    // The Login derives its key from the first reply's nonce: a server that
    // answered the second Open with another refuses it.
    log_in(&mut session);
    assert_eq!(again, first.to_result(), "the second Open's reply");
    assert!(!records_of(&mut session, TABLE).is_empty());
    assert!(
        matches!(
            lock_record_1(&mut session),
            write::LockReply::Granted { .. }
        ),
        "logged in"
    );
    let third = reopened(&mut session, first.session_value);
    assert!(logged_out(&mut session), "the Open after the Login");
    assert_ne!(
        (third.file_nonce, third.session_value),
        (first.file_nonce, first.session_value),
        "the Open after the Login"
    );
    assert!(third.read_only);
}

#[test]
fn a_third_open_with_the_original_read_only_handle_starts_a_new_incarnation() {
    let (file, _) = read_only_tasks("store-engine-third-open", &[]);
    let mut session = server::connected(server::start(&file), "three opens");
    let first = session.open_file("127.0.0.1", FILE).unwrap();
    assert!(first.read_only);
    let second = session.perform(&open_again(first.session_value)).unwrap();
    assert_eq!(second, first.to_result());

    let third_request = om_protocol::open_transaction("127.0.0.1", FILE, first.session_value, 3);
    let third = om_protocol::parse_open_reply(&session.perform(&third_request).unwrap()).unwrap();
    assert!(third.read_only);
    assert_eq!(third.file_id, first.file_id);
    assert_ne!(third.session_value, first.session_value);
}

/// An Open of a writable file the session has open, with the session value
/// its reply gave, is not FileMaker Pro's pair: it is answered anew, before
/// a Login as after one (what FileMaker Server does then is unmeasured;
/// OpenMaker Server answers as it always did).
#[test]
fn an_open_of_an_open_writable_file_is_answered_anew() {
    let file = TempFile::from_tree("store-engine-open-writable", &fixture::tree(&[], true));
    let mut session = server::connected(server::start(&file), "writable");
    let first = session.open_file("127.0.0.1", FILE).unwrap();
    assert!(!first.read_only, "{first:?}");
    let again = reopened(&mut session, first.session_value);
    assert!(!again.read_only, "{again:?}");
    assert_ne!(
        (again.file_nonce, again.session_value),
        (first.file_nonce, first.session_value)
    );
}

/// After a Login, an Open of the same file with the session value its reply
/// gave ends what the session held in the file, as an Open always did:
/// its Login (a lock is refused with 200 until it logs in again), its
/// record lock (another session takes it) and its staged edit (its commit
/// stores nothing). Before the fix the Open answered the first reply again
/// and the old Login committed the edit.
#[test]
fn an_open_after_a_login_ends_what_the_session_held_in_the_file() {
    let file = TempFile::from_tree("store-engine-open-after-login", &fixture::tree(&[], true));
    let port = server::start(&file);
    let mut session = server::connected(port, "edits, then opens");
    let first = session.open_file("127.0.0.1", FILE).unwrap();
    log_in(&mut session);
    assert!(matches!(
        lock_record_1(&mut session),
        write::LockReply::Granted { .. }
    ));
    let t = uint_segment(TABLE);
    let staged = OwnedNode::list(
        serial::encode(1),
        vec![OwnedNode::leaf(
            uint_segment(NAME),
            om_scsu::encode_scsu("Staged"),
        )],
    );
    session.upload_records(&t, vec![staged]).unwrap();
    let again = reopened(&mut session, first.session_value);
    let changed = OwnedNode::list(
        serial::encode(1),
        vec![OwnedNode::leaf(uint_segment(NAME), Vec::new())],
    );
    assert!(
        session.commit_records(&t, vec![changed], 0x31).is_err(),
        "the staged edit was committed after the Open"
    );
    let (mut other, _) = server::logged_in(port, "other");
    assert!(
        matches!(lock_record_1(&mut other), write::LockReply::Granted { .. }),
        "the record stayed locked"
    );
    assert_eq!(
        server::cell(&records_of(&mut other, TABLE), 1, NAME),
        Some("Write tests")
    );
    assert!(logged_out(&mut session), "the Login outlived the Open");
    assert_ne!(
        (again.file_nonce, again.session_value),
        (first.file_nonce, first.session_value)
    );
}

/// A writable file that becomes read-only after the session opened it (the
/// engine holds it so for deferred work) is not FileMaker Pro's pair: the
/// first reply said writable, so the Open is answered anew and says what
/// the file is now. A repeat is never the old nonce with a new bit.
#[cfg(debug_assertions)]
#[test]
fn a_file_read_only_since_its_open_is_answered_anew() {
    let file = TempFile::from_tree("store-engine-open-turned", &fixture::tree(&[], true));
    let (port, handle) = server::start_with_handle(&file, om_server::ScriptLimits::DEFAULT);
    let mut session = server::connected(port, "turned");
    let first = session.open_file("127.0.0.1", FILE).unwrap();
    assert!(!first.read_only, "{first:?}");
    assert!(handle.hold_read_only(first.file_id));
    let again = reopened(&mut session, first.session_value);
    assert_ne!(
        (again.file_nonce, again.session_value),
        (first.file_nonce, first.session_value),
        "{again:?}"
    );
    assert!(again.read_only, "{again:?}");
}

/// FileMaker Pro's second Open of [`FILE`]: the first reply's session value
/// as the handle, transaction id 2 (spec 5.6.4).
fn open_again(session_value: u64) -> Vec<u8> {
    om_protocol::open_transaction("127.0.0.1", FILE, session_value, 2)
}

/// [`open_again`] sent, its reply parsed.
fn reopened(session: &mut Session, session_value: u64) -> om_protocol::OpenReply {
    let reply = session.perform(&open_again(session_value)).unwrap();
    om_protocol::parse_open_reply(&reply).unwrap()
}

/// Log in as Admin with the session's first Open reply, as FileMaker Pro.
fn log_in(session: &mut Session) {
    let environment = LoginEnvironment::for_remote_file("127.0.0.1", FILE);
    let login = session
        .login(ACCOUNT, PASSWORD, INTERNAL_CREATION, &environment)
        .unwrap();
    assert!(login.is_success(), "{login:?}");
}

/// Lock record 1 for writing (op60), as an edit's first key does.
fn lock_record_1(session: &mut Session) -> write::LockReply {
    let (t, record) = (uint_segment(TABLE), serial::encode(1));
    let path: [&[u8]; 3] = [&t, &[5], &record];
    session.lock(&path, 0x31, true).unwrap()
}

/// Whether the session has no Login on the file: op60 refused with 200.
fn logged_out(session: &mut Session) -> bool {
    matches!(
        lock_record_1(session),
        write::LockReply::Refused { status: 200, .. }
    )
}

/// One file hosted by both engines, a session logged in to each: the file
/// engine's first, the store engine's second.
struct Both {
    file: TempFile,
    before: Vec<u8>,
    _store: StoreDir,
    sessions: Vec<(Session, u32)>,
}

impl Both {
    fn host(tag: &str, file: TempFile) -> Both {
        let before = std::fs::read(&file.0).unwrap();
        let store = StoreDir::new(tag);
        let (port, _) = start_hosting(&[(FILE, &file)], |s| s);
        let by_file = server::logged_in(port, "file engine");
        let (port, _) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
        let by_store = server::logged_in(port, "store engine");
        Both {
            file,
            before,
            _store: store,
            sessions: vec![by_file, by_store],
        }
    }

    /// Send what `request` builds for the file's id to both servers and
    /// check that they answer the same, byte for byte (an exception by its
    /// text): the store engine's answer.
    fn same(&mut self, what: &str, request: impl Fn(u32) -> Vec<u8>) -> Result<Vec<u8>, String> {
        let [by_file, by_store] = [0, 1].map(|i| {
            let (session, id) = &mut self.sessions[i];
            session.perform(&request(*id)).map_err(|e| e.to_string())
        });
        assert_eq!(
            by_store, by_file,
            "{what}: the store engine answers otherwise"
        );
        by_store
    }

    /// Both read the same records, and the file on disk is as it was.
    fn unchanged(mut self) {
        let [by_file, by_store] = [0, 1].map(|i| records_of(&mut self.sessions[i].0, TABLE));
        assert!(!by_store.is_empty());
        assert_eq!(by_store, by_file);
        assert_eq!(std::fs::read(&self.file.0).unwrap(), self.before);
    }
}

/// A request to send both engines: what it is, and its bytes for a file id.
type Row<'a> = (&'a str, Box<dyn Fn(u32) -> Vec<u8> + 'a>);

/// docs/server-storage.md 11: each write request a client sends a file the
/// store engine hosts is refused as the file engine refuses it for a file
/// it hosts read-only, byte for byte, before it changes anything: op71 and
/// op72 (status 200); op14 into the temporary area, op70, op13 into the
/// file and op73 (a system exception, #737 and #800); op88 and op87
/// (containers); and op86 programs that change the schema. A lock (op60)
/// is still granted, with the record's modification count read from the
/// store.
#[test]
fn a_clients_writes_are_refused_as_on_a_file_hosted_read_only() {
    let (file, catalog) = read_only_tasks("store-engine-writes", &[]);
    let mut both = Both::host("writes", file);
    let t = uint_segment(TABLE);
    let tables = vec![t.clone()];
    let record = serial::encode(1);
    let rows: [Row<'_>; 9] = [
        (
            "op71 create a record",
            Box::new(|id| {
                write::build_create_record(
                    1001,
                    id,
                    &write::CreateRecord {
                        table: tables.clone(),
                        count: 1,
                        txn: 0x31,
                    },
                )
            }),
        ),
        (
            "op72 advance a serial",
            Box::new(|id| {
                write::build_get_serial(
                    1002,
                    id,
                    &write::GetSerial {
                        table: tables.clone(),
                        field: vec![uint_segment(fixture::CODE)],
                        value: String::new(),
                        increment: 1,
                        flags: write::SERIAL_INCREMENT,
                    },
                )
            }),
        ),
        (
            "op14 stage a record",
            Box::new(|id| {
                let records = OwnedNode::list(
                    Vec::new(),
                    vec![OwnedNode::list(
                        record.clone(),
                        vec![OwnedNode::leaf(uint_segment(NAME), b"Staged".to_vec())],
                    )],
                );
                write::build_upload(
                    1003,
                    id,
                    &write::Upload {
                        payload: records.to_wire().unwrap(),
                        resume: Resume::start(),
                        terminal: Vec::new(),
                        flags: write::UPLOAD_FLAGS,
                        dest: vec![t.clone(), vec![5]],
                    },
                )
            }),
        ),
        (
            "op70 commit",
            Box::new(|id| {
                let list = OwnedNode::list(
                    Vec::new(),
                    vec![OwnedNode::list(
                        t.clone(),
                        vec![OwnedNode::list(
                            record.clone(),
                            vec![OwnedNode::leaf(uint_segment(NAME), Vec::new())],
                        )],
                    )],
                );
                write::build_commit(
                    1004,
                    id,
                    &write::Commit {
                        list: list.to_wire().unwrap(),
                        resume: Resume::start(),
                        flags: write::COMMIT_COMPLETE_BEFORE_RETURNING,
                        txn: 0x31,
                    },
                )
            }),
        ),
        (
            "op13 upload into the file",
            Box::new(|id| {
                write::build_upload_to_host(
                    1005,
                    id,
                    &write::Upload {
                        payload: catalog.to_wire().unwrap(),
                        resume: Resume::start(),
                        terminal: Vec::new(),
                        flags: write::UPLOAD_NODE,
                        dest: vec![t.clone(), vec![3]],
                    },
                )
            }),
        ),
        (
            "op73 update a table",
            Box::new(|id| schema::build_update_table(1006, id, &tables)),
        ),
        (
            "op88 upload container data",
            Box::new(|id| {
                container::build_upload_binary(
                    1007,
                    id,
                    &container::UploadBinary {
                        payload: b"not stored".to_vec(),
                        resume: Resume::start(),
                        table: tables.clone(),
                        field: vec![uint_segment(NAME)],
                        solved_path: String::new(),
                        reserved: [0; 16],
                    },
                )
            }),
        ),
        (
            "op87 adjust a reference count",
            Box::new(|id| {
                container::build_adjust_reference_count(
                    1008,
                    id,
                    &container::AdjustReferenceCount {
                        path: vec![t.clone(), vec![0x1f], vec![5], vec![1]],
                        delta: 1,
                    },
                )
            }),
        ),
        (
            "op60 lock a record, with its modification count",
            Box::new(|id| {
                write::build_lock(
                    1009,
                    id,
                    &write::Lock {
                        waiter: 0,
                        timeout: 0,
                        want_mod_count: true,
                        path: vec![t.clone(), vec![5], record.clone()],
                        argument: id as i32,
                        host_file: id as i32,
                        txn: 0x32,
                        lock_type: write::LOCK_WRITE,
                    },
                )
            }),
        ),
    ];
    for (what, request) in &rows {
        let _ = both.same(what, request);
    }
    // A program that deletes the table (op86), with the key the session's
    // connection gives it.
    use om_query::program::{leaf, opcode};
    for (i, (session, id)) in both.sessions.iter_mut().enumerate() {
        let mut program = OwnedNode::list(Vec::new(), Vec::new());
        for (key, value) in [
            (leaf::OPCODE, vec![opcode::DELETE_TABLE]),
            (leaf::SRC, [vec![t.len() as u8], t.clone()].concat()),
            (leaf::FILE_ID, id.to_be_bytes().to_vec()),
            (
                leaf::ACCESS_KEY,
                om_crypto::query_access_key(1, session.connection_key(), *id).to_vec(),
            ),
        ] {
            program.put(&[&[1], &[1], &[key]], OwnedNode::leaf(Vec::new(), value));
        }
        let reply = session.query(&program.to_wire().unwrap()).unwrap();
        assert!(
            reply.slots.windows(3).any(|s| s == [2, 0, 200]),
            "op86 on engine {i}: {:02x?}",
            reply.slots
        );
    }
    both.unchanged();
}

/// docs/server-storage.md 11: on a file hosted read-only, on either
/// engine alike, a server script opens no record for editing and creates
/// none: Set Field and New Record fail with 6, "File is read-only", where
/// the script sees it, and a script that sets a field and ends with the
/// record open reports 6 too, never 0 with its edit dropped at the
/// session's end. Set Next Serial Value fails with 6 before anything is
/// written. FileMaker Server's own script (script-runtime.md 13.28): Set
/// Field, Commit Records, New Record and Delete Record answer 6, 0, 6 and
/// 6, and the run's error is 0, as each error was kept in a variable. A
/// global, the session's own value, is set and read in the next step.
/// Nothing changes.
#[test]
fn server_scripts_that_would_write_fail_alike_on_both_engines() {
    let edit = fixture::script(
        4,
        "Edit",
        vec![
            fixture::on(86, true),
            fixture::go_to_record(1),
            fixture::set_field(fixture::COUNT, "99"),
            fixture::exit_with("Get ( LastError )"),
        ],
    );
    let add = fixture::script(
        5,
        "Add",
        vec![
            fixture::on(86, true),
            ScriptStep::new(7),
            fixture::exit_with("Get ( LastError )"),
        ],
    );
    let left_open = fixture::script(
        6,
        "Left open",
        vec![
            fixture::go_to_record(1),
            fixture::set_field(fixture::COUNT, "99"),
        ],
    );
    let mut serial = fixture::with_calc(116, "40");
    serial.set_field_spec(
        0,
        Some(om_scripts::FieldSpec::new(
            om_scripts::StoredKey::from_id(fixture::OCCURRENCE).unwrap(),
            om_scripts::StoredKey::from_id(fixture::COUNT).unwrap(),
            0,
        )),
    );
    let serial = fixture::script(
        7,
        "Serial",
        vec![
            fixture::on(86, true),
            serial,
            fixture::exit_with("Get ( LastError )"),
        ],
    );
    let global = fixture::script(
        8,
        "Global",
        vec![
            fixture::on(86, true),
            fixture::set_field(fixture::SETTING, "\"kept\""),
            fixture::exit_with("Get ( LastError ) & \"|\" & Tasks::Setting"),
        ],
    );
    let error = |name: &str| fixture::set_variable(name, "Get ( LastError )");
    let four = fixture::script(
        9,
        "Four steps",
        vec![
            fixture::on(86, true),
            fixture::go_to_record(1),
            fixture::set_field(fixture::COUNT, "99"),
            error("$set"),
            ScriptStep::new(75),
            error("$commit"),
            ScriptStep::new(7),
            error("$new"),
            ScriptStep::new(9),
            error("$delete"),
            fixture::exit_with("$set & \"|\" & $commit & \"|\" & $new & \"|\" & $delete"),
        ],
    );
    let (file, _) = read_only_tasks(
        "store-engine-scripts",
        &[edit, add, left_open, serial, global, four],
    );
    let mut both = Both::host("scripts", file);
    let [by_file, by_store] = [0, 1].map(|i| {
        let reply = both.sessions[i]
            .0
            .perform_script_on_server(8, "", true)
            .unwrap();
        (reply.error, reply.result)
    });
    assert_eq!(by_store, by_file, "the global");
    assert_eq!(by_store, (0, "0|kept".to_owned()));
    for script in [4, 5, 6, 7] {
        let [by_file, by_store] = [0, 1].map(|i| {
            let reply = both.sessions[i]
                .0
                .perform_script_on_server(script, "", true)
                .unwrap();
            (reply.error, reply.result)
        });
        assert_eq!(by_store, by_file, "script {script}");
        assert_eq!(by_store.0, 6, "script {script}: {by_store:?}");
    }
    let [by_file, by_store] = [0, 1].map(|i| {
        let reply = both.sessions[i]
            .0
            .perform_script_on_server(9, "", true)
            .unwrap();
        (reply.error, reply.result)
    });
    assert_eq!(by_store, by_file, "the four steps");
    assert_eq!(by_store, (0, "6|0|6|6".to_owned()));
    both.unchanged();
}

/// docs/server-storage.md 11: an authoring edit is refused with status 3
/// and changes nothing; a Save is answered as on a file hosted read-only,
/// byte for byte.
#[test]
fn authoring_edits_answer_unavailable() {
    let (file, catalog) = read_only_tasks("store-engine-authoring", &[]);
    let mut both = Both::host("authoring", file);
    let save = authoring::Request::Save;
    let saved = both.same("op240 Save", |id| {
        authoring::build_request(9, id, &save).unwrap()
    });
    assert!(
        matches!(
            authoring::parse_reply(&save, &saved.unwrap()).unwrap(),
            authoring::Reply::Refused {
                status: authoring::status::UNSUPPORTED,
                ..
            }
        ),
        "op240 Save"
    );
    let create = authoring::Request::CreateField(authoring::CreateField {
        table: TABLE,
        expected: authoring::catalog_revision(&catalog),
        data_type: 1,
        name: "Priority".into(),
        comment: String::new(),
    });
    let [by_file, by_store] = [0, 1].map(|i| {
        let (session, id) = &mut both.sessions[i];
        let reply = session
            .perform(&authoring::build_request(9, *id, &create).unwrap())
            .unwrap();
        authoring::parse_reply(&create, &reply).unwrap()
    });
    assert!(
        matches!(by_file, authoring::Reply::Refused { .. }),
        "{by_file:?}"
    );
    assert!(
        matches!(
            by_store,
            authoring::Reply::Refused {
                status: authoring::status::UNSUPPORTED,
                ..
            }
        ),
        "{by_store:?}"
    );
    both.unchanged();
}

/// docs/server-storage.md 11: a file whose tree's root no longer opens
/// (here a test's) stays listed and open, and every request on it fails as
/// a read of it does, also those the state derived when it was hosted could
/// answer: a login is answered "unable to open", and a download of a
/// session logged in before fails.
#[cfg(debug_assertions)]
#[test]
fn a_file_whose_root_does_not_open_fails_its_logins_too() {
    use om_protocol::{LoginEnvironment, MachineInfo};
    let file = TempFile::new("store-engine-broken-root", &[], true);
    let store = StoreDir::new("broken-root");
    let (port, handle) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
    let (mut before, _) = server::logged_in(port, "before");
    handle.failing_reads(FILE, &[]);
    let table = uint_segment(TABLE);
    assert!(before.download(&[&table, &[5]]).is_err());
    let client = rcgen::generate_simple_self_signed(vec!["client".to_string()]).unwrap();
    let mut session = om_session::Session::connect(
        "127.0.0.1",
        port,
        client.cert.pem().as_bytes(),
        client.signing_key.serialize_pem().as_bytes(),
        "127.0.0.1",
        &MachineInfo::default(),
    )
    .unwrap();
    session.open_file("127.0.0.1", FILE).unwrap();
    let environment = LoginEnvironment::for_remote_file("127.0.0.1", FILE);
    let login = session
        .login(
            fixture::ACCOUNT,
            fixture::PASSWORD,
            fixture::INTERNAL_CREATION,
            &environment,
        )
        .unwrap();
    assert_eq!(login.error_code, om_server::LOGIN_UNREADABLE_FILE);
    assert_eq!(handle.files()[0].status, FileStatus::Open);
}

/// docs/server-storage.md 11: a file the import refuses is not hosted, the
/// others are, and the refused file is left as it was.
#[test]
fn a_file_the_import_refuses_is_not_hosted() {
    let good = TempFile::new("store-engine-good", &[], true);
    let bad = TempFile(good.0.with_extension("bad.fmp12"));
    std::fs::write(&bad.0, b"not a FileMaker file").unwrap();
    let store = StoreDir::new("refused");
    let (port, handle) = start_on_store(&[(FILE, &good), ("Bad.fmp12", &bad)], &store.0, |s| s);
    let files = handle.files();
    assert_eq!(
        files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
        [FILE]
    );
    let (mut client, _) = server::logged_in(port, "store");
    assert!(!records_of(&mut client, TABLE).is_empty());
    assert_eq!(std::fs::read(&bad.0).unwrap(), b"not a FileMaker file");
}

/// docs/server-storage.md 11: the Admin Console's close and open work on
/// the store engine. A file opened again unchanged is served from what the
/// store holds; one replaced while it was closed is imported again, and
/// clients read the new file.
#[test]
fn a_file_opened_again_is_imported_again_once_it_changed() {
    let file = TempFile::new("store-engine-reopen", &[], true);
    let store = StoreDir::new("reopen");
    let (port, handle) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
    let read = |name: &str| {
        let (mut client, _) = server::logged_in(port, name);
        let records = records_of(&mut client, TABLE);
        client.disconnect().unwrap();
        records
    };
    let first = read("first");
    let reopen = || {
        let notice = Notice {
            message: String::new(),
            grace: Duration::ZERO,
        };
        handle.close_file(1, &notice).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while handle.files()[0].status != FileStatus::Closed {
            assert!(Instant::now() < deadline, "the file did not close");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    reopen();
    handle.open_file(1).unwrap();
    assert_eq!(read("again"), first);
    reopen();
    let mut root = fixture::tree(&[], true);
    let path = [
        &uint_segment(TABLE)[..],
        &[5],
        &serial::encode(1),
        &uint_segment(NAME),
    ];
    root.put(&path, om_scripts::text_node(&[], "Replaced"));
    let replaced = TempFile::from_tree("store-engine-reopen-new", &root);
    std::fs::rename(&replaced.0, &file.0).unwrap();
    handle.open_file(1).unwrap();
    let after = read("replaced");
    assert_ne!(after, first);
    assert_eq!(server::cell(&after, 1, NAME), Some("Replaced"));
}

/// docs/server-storage.md 11: every check of the store folder runs before
/// the server makes anything else, so a refused start leaves the folders
/// it was given as they were: no state folder, TLS identity or database
/// folder is made for a store folder its group can reach or one holding
/// another program's files. With the default store folder, whose parent is
/// the state folder, the state folder alone is made.
#[cfg(unix)]
#[test]
fn a_refused_start_makes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let base = std::env::temp_dir().join(format!(
        "om-store-refused-start-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    // Every path below `base`, with its kind.
    fn listing(dir: &std::path::Path, into: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            let dir = path.is_dir() && !path.is_symlink();
            into.push(format!("{}{}", path.display(), if dir { "/" } else { "" }));
            if dir {
                listing(&path, into);
            }
        }
    }
    let list = || {
        let mut all = Vec::new();
        listing(&base, &mut all);
        all
    };
    let start = |args: &[&std::ffi::OsStr]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_om-server"))
            .args(["--engine", "store", "--bind", "127.0.0.1:0"])
            .args(args)
            .output()
            .unwrap()
    };
    let open = base.join("S");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    let foreign = base.join("F");
    std::fs::create_dir(&foreign).unwrap();
    std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(foreign.join("notes.txt"), b"another program's").unwrap();
    let state = base.join("state");
    std::fs::create_dir(&state).unwrap();
    for (store, state) in [(&open, base.join("st")), (&foreign, state.clone())] {
        let before = list();
        let refused = start(&[
            "--state-dir".as_ref(),
            state.as_os_str(),
            "--store-dir".as_ref(),
            store.as_os_str(),
        ]);
        assert!(!refused.status.success(), "{store:?}: {refused:?}");
        assert_eq!(
            list(),
            before,
            "{store:?}: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }
    // The default store folder in a new state folder that is also the
    // database folder: refused, and the state folder alone is made.
    let new_state = base.join("ns");
    let before = list();
    let refused = start(&[
        "--state-dir".as_ref(),
        new_state.as_os_str(),
        "--database-folder".as_ref(),
        new_state.as_os_str(),
    ]);
    assert!(!refused.status.success(), "{refused:?}");
    let mut expected = before;
    expected.push(format!("{}/", new_state.display()));
    expected.sort();
    assert_eq!(list(), expected);
    let _ = std::fs::remove_dir_all(&base);
}

/// The store engine never writes its source (#842 of
/// github.com/OpenMaker-Dev/openmaker): a source the server's user may not
/// write (mode 444) is no reason to hold the file read-only for that, so it
/// raises no alert and the file keeps the store engine's own cause, which
/// the administrator's list of files gives (read without the store's lock,
/// `Hosted::read_only_cause`). Where the mode does not bind (root, or a user
/// with its override), the permission check would find nothing to report
/// whether it ran or not, so the test says so on standard error and checks
/// nothing.
#[cfg(unix)]
#[test]
fn a_source_the_server_may_not_write_keeps_the_store_engines_cause() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt;
    let file = TempFile::new("store-engine-mode-444", &[], true);
    let mode = |mode: u32| {
        std::fs::set_permissions(&file.0, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o444);
    if std::fs::OpenOptions::new()
        .write(true)
        .open(&file.0)
        .is_ok()
    {
        mode(0o644);
        let _ = writeln!(
            std::io::stderr(),
            "a_source_the_server_may_not_write_keeps_the_store_engines_cause: skipped: this \
             user writes a file of mode 444 (root?)"
        );
        return;
    }
    let store = StoreDir::new("mode-444");
    let (_port, handle) = start_on_store(&[(FILE, &file)], &store.0, |s| s);
    let alerts: Vec<String> = handle.alerts().into_iter().map(|a| a.message).collect();
    mode(0o644);
    assert!(alerts.is_empty(), "{alerts:?}");
    let listed = handle.files().into_iter().find(|f| f.name == FILE).unwrap();
    assert_eq!(
        listed.read_only,
        Some("the store engine hosts it, which takes no changes yet")
    );
}
