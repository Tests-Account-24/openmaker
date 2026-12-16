//! Perform Script on Server (script-runtime.md 11): OpenMaker Server's
//! script engine.
//!
//! An op30 request runs the named script with `om_scripts::runtime` as a
//! server client (steps a server does not support are skipped with error
//! 3, errors are captured and logged) in a server-side session of its own
//! with the requesting account and its privileges ([`ServerHost`], 9, 11.3,
//! 11.5). A request that waits gets the script's final `Get ( LastError )`
//! and Exit Script result in its reply; one that does not is answered at
//! once and, for Perform Script on Server with Callback, the result goes
//! back to the client as an op105 on its back-channel when the script
//! finishes (11.4). A schedule (`crate::schedules`) runs a script it names
//! by name the same way ([`Slot::take`], [`run`]).
//!
//! Every executing script is registered with an abort flag. At most
//! [`ScriptLimits::concurrent`] execute at a time (more are refused with
//! 812); each is aborted when it runs past its step or time limit, or when
//! the administrator, a file close or the server's shutdown aborts it
//! ([`crate::ServerHandle`]). An aborted script stops before its next step
//! as an administrator's disconnect stops it on FileMaker Server (error 1,
//! 2.3, 6.1): its open transaction and uncommitted record are reverted and
//! its locks released.

mod find;
mod host;
mod values;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use log::{info, warn};
use om_calc::eval::CalcHost;
use om_calc::{Ctx, Value};
use om_data::host::security::SetAccess;
use om_protocol::script::{
    self, PerformScript, PerformScriptReply, PsosResult, RESULT_TOO_LONG, TEXT_LIMIT,
};
use om_scripts::runtime::{ErrorCode, Options, RunState, Runtime, ScriptCall, ScriptHost, Stop};
use om_scripts::Client;

use crate::config::{Privileges, ScriptLimits, SCRIPT_CALC_LIMITS};
use crate::connection::Shared;
use crate::eventlog::Event;
use crate::hosting::Hosted;
pub(crate) use host::ServerHost;
use om_calc::eval::CalcLimits;

/// How many scripts may execute at once unless configured otherwise
/// (`sLimitOfScriptsExecuting`; OpenMaker's default, FileMaker Server's
/// own is an Admin Console setting).
pub const DEFAULT_SCRIPT_LIMIT: usize = ScriptLimits::DEFAULT.concurrent;

/// FileMaker errors of op30 itself (script-runtime.md 11.3).
const FILE_MISSING: u16 = 100;
const SCRIPT_MISSING: u16 = 104;
const WINDOW_MISSING: u16 = 112;
/// "Unable to open file": the session could not read the file's schema.
const UNREADABLE: u16 = 802;
const HOST_CAPACITY: u16 = 812;
/// "File is being closed": a request while the server shuts down.
const CLOSING: u16 = 820;

/// Why a script was aborted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum AbortReason {
    /// An administrator aborted it.
    Admin = 1,
    /// Its file is being closed.
    FileClosed = 2,
    /// The server is shutting down.
    Shutdown = 3,
    /// It executed [`ScriptLimits::steps`] steps.
    StepLimit = 4,
    /// It ran for [`ScriptLimits::duration`].
    TimeLimit = 5,
}

impl AbortReason {
    fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => AbortReason::Admin,
            2 => AbortReason::FileClosed,
            3 => AbortReason::Shutdown,
            4 => AbortReason::StepLimit,
            5 => AbortReason::TimeLimit,
            _ => return None,
        })
    }
}

/// A script's abort flag and time limit, which its session checks before
/// every step (`IsServerAbort`, script-runtime.md 2.3) and while it pauses.
#[derive(Clone, Debug)]
pub(crate) struct Control {
    abort: Arc<AtomicU8>,
    deadline: Option<Instant>,
}

impl Control {
    /// A control nothing aborts (tests, sessions outside the engine).
    pub fn unlimited() -> Self {
        Control {
            abort: Arc::new(AtomicU8::new(0)),
            deadline: None,
        }
    }

    /// Abort the script, keeping the first reason given.
    pub fn abort(&self, reason: AbortReason) {
        let _ = self
            .abort
            .compare_exchange(0, reason as u8, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Why the script was aborted, if it was; a script past its time
    /// limit is aborted here.
    pub fn aborted(&self) -> Option<AbortReason> {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.abort(AbortReason::TimeLimit);
        }
        AbortReason::from_u8(self.abort.load(Ordering::Acquire))
    }
}

/// An executing script, as the administrator sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningScript {
    /// The engine's id for the script, for [`crate::ServerHandle::abort_script`].
    pub id: u64,
    /// The hosted file.
    pub file: String,
    /// The script's name (`#` and its id while its session starts).
    pub script: String,
    /// The account it runs as.
    pub account: String,
    /// How long it has run.
    pub running_for: Duration,
}

/// A registered script.
#[derive(Debug)]
struct Running {
    file: String,
    script: String,
    account: String,
    started: Instant,
    control: Control,
}

/// The script engine's shared state.
#[derive(Debug)]
pub(crate) struct ScriptEngine {
    /// Only ever copied in or out while locked: nothing panics holding
    /// it, so it is never poisoned.
    limits: Mutex<ScriptLimits>,
    /// What one calculation of a script may build, copied in and out as
    /// `limits` is, so never poisoned either.
    calc_limits: Mutex<CalcLimits>,
    running: Mutex<HashMap<u64, Running>>,
    /// Signaled when a script ends.
    ended: Condvar,
    next_id: AtomicU64,
    /// The server is shutting down: no new scripts.
    closing: AtomicBool,
    /// op105 transactions waiting for each connection's back-channel.
    calls: Mutex<HashMap<u32, Vec<Vec<u8>>>>,
    next_transaction: AtomicU32,
    /// The stack size of the threads of scripts that do not wait, if not
    /// the default (0).
    stack_size: AtomicUsize,
}

impl ScriptEngine {
    pub fn new(limits: ScriptLimits) -> Self {
        ScriptEngine {
            limits: Mutex::new(limits),
            calc_limits: Mutex::new(SCRIPT_CALC_LIMITS),
            running: Mutex::new(HashMap::new()),
            ended: Condvar::new(),
            next_id: AtomicU64::new(1),
            closing: AtomicBool::new(false),
            calls: Mutex::new(HashMap::new()),
            next_transaction: AtomicU32::new(1),
            stack_size: AtomicUsize::new(0),
        }
    }

    /// Give the threads of scripts that do not wait a stack of `bytes`.
    pub fn set_stack_size(&self, bytes: usize) {
        self.stack_size.store(bytes, Ordering::Relaxed);
    }

    /// Change how many scripts may execute at once.
    pub fn set_limit(&self, limit: usize) {
        self.limits.lock().expect("script limits lock").concurrent = limit;
    }

    /// Change every limit.
    pub fn set_limits(&self, limits: ScriptLimits) {
        *self.limits.lock().expect("script limits lock") = limits;
    }

    pub fn limits(&self) -> ScriptLimits {
        *self.limits.lock().expect("script limits lock")
    }

    /// Change what one calculation of a script may build.
    pub fn set_calc_limits(&self, limits: CalcLimits) {
        *self.calc_limits.lock().expect("calc limits lock") = limits;
    }

    /// The scripts executing now.
    pub fn running(&self) -> Vec<RunningScript> {
        let running = self.registry();
        let mut scripts: Vec<RunningScript> = running
            .iter()
            .map(|(id, r)| RunningScript {
                id: *id,
                file: r.file.clone(),
                script: r.script.clone(),
                account: r.account.clone(),
                running_for: r.started.elapsed(),
            })
            .collect();
        scripts.sort_by_key(|s| s.id);
        scripts
    }

    /// Abort the scripts `select` picks; returns how many.
    pub fn abort(&self, reason: AbortReason, select: impl Fn(u64, &str) -> bool) -> usize {
        let running = self.registry();
        let mut count = 0;
        for (id, script) in running.iter().filter(|(id, r)| select(**id, &r.file)) {
            info!(
                "{:?}: aborting script {:?} ({id}) of {:?}: {reason:?}",
                script.file, script.script, script.account
            );
            script.control.abort(reason);
            count += 1;
        }
        count
    }

    /// The registry of executing scripts. A thread that panicked while it
    /// held the lock left the map whole (every change is one insert or
    /// remove), so a poisoned lock is used as it is: shutdown must still
    /// see and wait for the others.
    fn registry(&self) -> MutexGuard<'_, HashMap<u64, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Refuse new scripts from now on. Set under the registry's lock, which
    /// [`Slot::take`] checks it under: a script either was registered
    /// before (and a following [`ScriptEngine::abort`] sees it) or is
    /// refused.
    pub fn close(&self) {
        let _running = self.registry();
        self.closing.store(true, Ordering::Release);
    }

    /// Wait until no script executes, at most `timeout`; returns whether
    /// none does. Those still executing then are logged.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let running = self.registry();
        let (running, _) = self
            .ended
            .wait_timeout_while(running, timeout, |r| !r.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        for (id, script) in running.iter() {
            warn!(
                "{:?}: script {:?} ({id}) of {:?} still executes after {timeout:?}",
                script.file, script.script, script.account
            );
        }
        running.is_empty()
    }

    /// The back-channel calls waiting for each connection, also after a
    /// thread panicked holding them: each change is one push or remove,
    /// which leaves them whole, and a session's end must still drop its
    /// own.
    pub(crate) fn queued_calls(&self) -> MutexGuard<'_, HashMap<u32, Vec<Vec<u8>>>> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The back-channel calls (op105 transactions) waiting for
    /// `connection`, oldest first.
    pub fn take_calls(&self, connection: u32) -> Vec<Vec<u8>> {
        self.queued_calls().remove(&connection).unwrap_or_default()
    }

    /// Forget a connection that ended (FileMaker keeps a callback result
    /// ten minutes for a reconnect, 11.4; OpenMaker Server has no
    /// Reconnect). Its scripts that do not wait go on: FileMaker runs them
    /// to the end without the client; their limits still apply.
    pub fn forget(&self, connection: u32) {
        let lost = self.queued_calls().remove(&connection);
        if let Some(lost) = lost {
            info!(
                "dropping {} script callback(s) for closed connection 0x{connection:08x}",
                lost.len()
            );
        }
    }

    fn post(&self, connection: u32, transaction: Vec<u8>) {
        self.queued_calls()
            .entry(connection)
            .or_default()
            .push(transaction);
    }
}

/// One executing script, registered and counted against the limit until
/// dropped.
pub(crate) struct Slot {
    shared: Arc<Shared>,
    id: u64,
    control: Control,
    limits: ScriptLimits,
    calc_limits: CalcLimits,
}

impl Slot {
    /// A slot for a script of `file` run as `account` (`script` names it
    /// until its session has read its name), aborted after the server's
    /// time limit or `time_limit` if that is shorter; or the error that
    /// refuses the script: 812 at the limit
    /// (`SASEPerformScriptOnHost::StartScript`), 820 while the server shuts
    /// down.
    pub(crate) fn take(
        shared: &Arc<Shared>,
        file: &str,
        script: String,
        account: &str,
        time_limit: Option<Duration>,
    ) -> Result<Slot, u16> {
        let engine = &shared.scripts;
        let limits = engine.limits();
        let mut running = engine.registry();
        if engine.closing.load(Ordering::Acquire) {
            return Err(CLOSING);
        }
        if running.len() >= limits.concurrent {
            info!(
                "{file:?}: refusing a script: {} already executing",
                running.len()
            );
            return Err(HOST_CAPACITY);
        }
        let id = engine.next_id.fetch_add(1, Ordering::Relaxed);
        let duration = time_limit.map_or(limits.duration, |t| t.min(limits.duration));
        let control = Control {
            abort: Arc::new(AtomicU8::new(0)),
            deadline: Instant::now().checked_add(duration),
        };
        running.insert(
            id,
            Running {
                file: file.to_string(),
                script,
                account: account.to_string(),
                started: Instant::now(),
                control: control.clone(),
            },
        );
        Ok(Slot {
            shared: shared.clone(),
            id,
            control,
            limits,
            calc_limits: *engine.calc_limits.lock().expect("calc limits lock"),
        })
    }

    /// Why the script was aborted, if it was.
    pub(crate) fn aborted(&self) -> Option<AbortReason> {
        self.control.aborted()
    }

    /// The script's name, or its id until its definition was read.
    fn script_name(&self) -> String {
        self.shared
            .scripts
            .registry()
            .get(&self.id)
            .map(|entry| entry.script.clone())
            .unwrap_or_default()
    }

    /// Name the script in the registry once its definition is known.
    fn name(&self, name: &str) {
        if let Some(entry) = self.shared.scripts.registry().get_mut(&self.id) {
            entry.script = name.to_string();
        }
    }
}

/// Unregisters the script, also when its thread unwinds from a panic, so
/// that the limit and shutdown's wait never count a script that is gone.
impl Drop for Slot {
    fn drop(&mut self) {
        let engine = &self.shared.scripts;
        engine.registry().remove(&self.id);
        engine.ended.notify_all();
    }
}

/// An op30 request with what the requesting session knows.
pub(crate) struct Request {
    pub hosted: Arc<Hosted>,
    /// The account the client logged in with; the script session uses it.
    pub account: String,
    /// That account's record key under `[23, 1, 5]`, which identifies it
    /// however it is renamed later.
    pub account_key: Vec<u8>,
    /// What the account may do.
    pub privileges: Privileges,
    /// The account's privilege set as its login verified it.
    pub access: Option<SetAccess>,
    /// The requesting connection, which gets the op105.
    pub requester: u32,
    pub script: PerformScript,
}

/// How a server script ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// The runtime's `Get ( LastError )` at the end of the script.
    pub error: u16,
    /// The top script's Exit Script result as text.
    pub result: String,
}

impl Outcome {
    fn failed(error: u16) -> Self {
        Outcome {
            error,
            result: String::new(),
        }
    }
}

/// The op30 reply when the file is not open in the requesting session.
pub(crate) fn not_open() -> PerformScriptReply {
    PerformScriptReply {
        error: FILE_MISSING,
        ..PerformScriptReply::default()
    }
}

/// Answer an op30 request: run the script and reply with its outcome, or
/// start it on its own thread and reply at once (11.3); 812, as past the
/// script limit, when no thread can be started for it.
pub(crate) fn perform(shared: &Arc<Shared>, request: Request) -> PerformScriptReply {
    // The id until the session has read the script's name.
    let label = om_protocol::script::script_id(&request.script.script)
        .map_or_else(String::new, |id| format!("#{id}"));
    let slot = match Slot::take(shared, &request.hosted.name, label, &request.account, None) {
        Ok(slot) => slot,
        Err(error) => {
            return PerformScriptReply {
                error,
                ..PerformScriptReply::default()
            }
        }
    };
    if request.script.waits() {
        let outcome = run_request(shared, &request, &slot);
        drop(slot);
        return PerformScriptReply {
            error: outcome.error,
            result: outcome.result,
            extended_error: String::new(),
        };
    }
    let file = request.hosted.name.clone();
    let mut thread = std::thread::Builder::new();
    let stack_size = shared.scripts.stack_size.load(Ordering::Relaxed);
    if stack_size > 0 {
        thread = thread.stack_size(stack_size);
    }
    let shared = shared.clone();
    let started = thread.spawn(move || {
        // Locals, dropped in reverse order (a closure's captures are dropped
        // in no set order), also as a panic unwinds: the request, and the
        // file it holds, go before the server's state, for which alone
        // closing a local file waits (`LocalHost::close`).
        let shared = shared;
        let request = request;
        let slot = slot;
        let outcome = run_request(&shared, &request, &slot);
        drop(slot);
        if let Some(ids) = request.script.callback.filter(|ids| ids.wants_callback()) {
            callback(&shared, &request, ids.client, outcome);
        }
    });
    if let Err(e) = started {
        // The request and its slot went with the closure: the slot is
        // free again, and a callback request gets no op105, as past the
        // limit. The host has no capacity for the script: 812.
        warn!("{file:?}: refusing a script: no thread to run it: {e}");
        return PerformScriptReply {
            error: HOST_CAPACITY,
            ..PerformScriptReply::default()
        };
    }
    PerformScriptReply::default()
}

/// Queue the op105 that tells the requester its callback script's result
/// (11.4).
fn callback(shared: &Shared, request: &Request, client: u32, outcome: Outcome) {
    let (error, result) = if outcome.result.chars().count() > TEXT_LIMIT {
        (RESULT_TOO_LONG, String::new())
    } else {
        (outcome.error, outcome.result)
    };
    let transaction = script::build_psos_result(
        shared
            .scripts
            .next_transaction
            .fetch_add(1, Ordering::Relaxed),
        request.hosted.id,
        &PsosResult {
            callback: client,
            error,
            result,
            extended_error: String::new(),
        },
    );
    if !shared.connection_alive(request.requester) {
        warn!(
            "{:?}: the client that asked for script callback {client} is gone",
            request.hosted.name
        );
        return;
    }
    shared.scripts.post(request.requester, transaction);
}

/// The script a session runs.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ScriptRef<'a> {
    /// By its catalog key, as op30 names it.
    Key(&'a [u8]),
    /// By its name, as a schedule names it: matched without case, the
    /// first in catalog order (script oracle s36).
    Name(&'a str),
}

impl std::fmt::Display for ScriptRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptRef::Key(key) => write!(f, "{key:02x?}"),
            ScriptRef::Name(name) => write!(f, "{name:?}"),
        }
    }
}

/// Run one request's script in a session of its own; an abort is recorded
/// in the event log.
fn run_request(shared: &Arc<Shared>, request: &Request, slot: &Slot) -> Outcome {
    let outcome = run(
        shared,
        &request.hosted,
        &request.account,
        &request.account_key,
        request.privileges,
        request.access.clone(),
        ScriptRef::Key(&request.script.script),
        &request.script.parameter,
        slot,
    );
    if let Some(reason) = slot.aborted() {
        shared.events.record(Event::script_aborted(
            &request.hosted.name,
            &slot.script_name(),
            &request.account,
            reason,
            outcome.error,
        ));
    }
    outcome
}

/// Run `script` of `hosted` with `parameter` in a session of its own, as
/// `account` (record key `account_key`) with `privileges` and its set
/// `access`, under `slot`'s abort flag and limits.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    shared: &Arc<Shared>,
    hosted: &Arc<Hosted>,
    account: &str,
    account_key: &[u8],
    privileges: Privileges,
    access: Option<SetAccess>,
    script: ScriptRef<'_>,
    parameter: &str,
    slot: &Slot,
) -> Outcome {
    let session = SessionId(shared, shared.new_connection_id());
    let mut host = ServerHost::new(
        shared.clone(),
        hosted.clone(),
        session.1,
        account,
        privileges,
    );
    host.set_control(slot.control.clone());
    host.set_calc_limits(slot.calc_limits);
    host.set_account_key(account_key);
    host.set_access(access);
    let mut outcome = execute(&mut host, script, parameter, slot);
    // A save at the script's end that failed is the script's error: what
    // it left unsaved is not on disk (docs/server-storage.md 5). A read
    // that failed, also one the close made, ends the run with 802 and no
    // result (section 5, "A read that fails ends the run").
    if let Some(error) = host.close() {
        outcome.error = error;
        if error == UNREADABLE {
            outcome.result.clear();
        }
    }
    // (The session's locks go with it, before another can get its id.)
    drop(host);
    drop(session);
    match slot.control.aborted() {
        Some(reason) => warn!(
            "{:?}: script {script} for {account:?} was aborted ({reason:?}) with error {}",
            hosted.name, outcome.error
        ),
        None => info!(
            "{:?}: script {script} for {account:?} ended with error {}",
            hosted.name, outcome.error
        ),
    }
    outcome
}

/// A script session's connection id, released when it is dropped: also
/// when the script's thread unwinds from a panic, after the session's
/// [`ServerHost`] (declared after it, so dropped first) has released the
/// session's locks.
struct SessionId<'a>(&'a Shared, u32);

impl Drop for SessionId<'_> {
    fn drop(&mut self) {
        self.0.release_connection_id(self.1);
    }
}

/// `SMScriptRuntime::ExecuteScript` (11.3): 112 without a window, 104 for a
/// missing script, else the script run to completion or until it is
/// aborted. A session that could not read the file's schema runs nothing
/// and ends with 802 (docs/server-storage.md 5, "A script session's
/// reads").
fn execute(host: &mut ServerHost, script: ScriptRef<'_>, parameter: &str, slot: &Slot) -> Outcome {
    if host.unread() {
        return Outcome::failed(UNREADABLE);
    }
    if !host.has_window() {
        return Outcome::failed(WINDOW_MISSING);
    }
    let id = match script {
        ScriptRef::Key(key) => om_protocol::script::script_id(key),
        ScriptRef::Name(name) => host.script_named(0, name),
    };
    let Some(id) = id else {
        return Outcome::failed(SCRIPT_MISSING);
    };
    let Some(script) = host.script(0, id) else {
        return Outcome::failed(SCRIPT_MISSING);
    };
    slot.name(&script.name);
    let mut options = Options::new(Client::Server);
    options.step_budget = Some(slot.limits.steps);
    let mut runtime = Runtime::new(options);
    let call = ScriptCall {
        parameter: Some(Value::text(parameter)),
        ..ScriptCall::new(0, id)
    };
    if let Err(code) = runtime.perform_script(host, call) {
        return Outcome::failed(error_code(code));
    }
    loop {
        match runtime.run(host) {
            RunState::Idle => break,
            RunState::Stopped(Stop::Budget(_)) => {
                // The runtime halted (reverting the transaction); the rest
                // is an abort's.
                slot.control.abort(AbortReason::StepLimit);
                break;
            }
            RunState::Stopped(_) => break,
            // The server host waits out pauses itself and never leaves a
            // step pending; neither state should come back.
            RunState::Paused { .. } => runtime.resume(),
            RunState::Waiting => runtime.complete_step(ErrorCode::UNAVAILABLE),
            RunState::Yielded => {}
            // The server has no Script Debugger; a runtime that had one
            // open runs on without it.
            RunState::Debugger(_) => runtime.stop_debugging(),
        }
    }
    let cx = Ctx::new(host.locale(), host.today());
    // `Get ( LastError )`, or 4 when an unknown step aborted the script
    // (script-runtime.md 13.7).
    let mut error = runtime.final_error();
    if host.closed_last_window() {
        // The script stopped when it closed its last window, and FileMaker
        // Server's run ends with 0 (s35-windows "close last": the step
        // returned 13, the script's LastError and result were 0 and empty).
        error = ErrorCode::NONE;
    }
    if slot.control.aborted().is_some() && !error.is_error() {
        // An abort is error 1, which never hides an earlier error
        // (script-runtime.md 4.2).
        error = ErrorCode::CANCELED;
    }
    Outcome {
        error: error_code(error),
        result: runtime
            .final_result()
            .map(|v| v.to_text(&cx).into_string())
            .unwrap_or_default(),
    }
}

/// A runtime error as op30's u16 (custom codes 5000-5499 included).
fn error_code(code: ErrorCode) -> u16 {
    code.0 as u16
}

#[cfg(test)]
#[path = "../../tests/fixtures/tasks.rs"]
pub(crate) mod fixture;
#[cfg(test)]
mod oracle_tests;

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, Instant};

    use om_calc::eval::CalcHost;
    use om_calc::{Ctx, Value, ValueType};
    use om_hbam::slot::uint_segment;
    use om_hbam::{serial, RidList};
    use om_protocol::script::{script_key, CallbackIds, PerformScript, ASYNC};
    use om_protocol::write::attention;
    use om_scripts::runtime::{
        FieldRef, Fields, FindKind, FoundSets, HostError, Mode, Navigation, Records, Stop,
    };
    use ring::rand::SystemRandom;

    use super::fixture::{self, TempFile};
    use super::*;
    use crate::config::{HostedFile, ServerIdentity};
    use crate::hosting::{Hosting, Registration};
    use crate::locks::LockUser;

    const CLIENT: u32 = 0x77;

    pub(crate) fn shared(file: &TempFile) -> Arc<Shared> {
        let engine = crate::engine::Engine::default();
        // Every read answered through both views (`engine::copies`) and
        // every write checked (`engine::checking`), in debug builds only.
        #[cfg(debug_assertions)]
        {
            engine.check_reads();
            engine.check_writes();
        }
        let hosting = Hosting::load(
            &[HostedFile {
                name: fixture::FILE.into(),
                path: file.0.clone(),
            }],
            false,
            &Default::default(),
            &engine,
        )
        .unwrap();
        let shared = Arc::new(Shared {
            identity: ServerIdentity {
                name: "openmaker-test".into(),
                version_string: "OpenMaker Server test".into(),
                server_id: "0123456789abcdef0123456789abcdef".into(),
                web_service_settings: String::new(),
            },
            hosting,
            local: false,
            login_limits: Default::default(),
            custom_sets: Default::default(),
            rng: SystemRandom::new(),
            connection_ids: Default::default(),
            joins: Default::default(),
            recordings: None,
            mailboxes: Default::default(),
            engine: std::sync::Arc::new(engine),
            scripts: ScriptEngine::new(ScriptLimits::DEFAULT),
            refused_downloads: Default::default(),
            omitted_list_paths: Default::default(),
            download_overrides: Default::default(),
            shutdown: Default::default(),
            late_index_builds: Default::default(),
            unterminated_query_replies: Default::default(),
            started: std::time::SystemTime::now(),
            block_new_users: Default::default(),
            clients: Default::default(),
            events: Default::default(),
            open_delays: Default::default(),
            sockets: Default::default(),
            listed: Default::default(),
            file_list_override: Default::default(),
            no_file_list: Default::default(),
            no_get_file_list: Default::default(),
            no_authoring: Default::default(),
            upload_memory: crate::uploads::UploadMemory::new(usize::MAX),
            download_memory: crate::transfer::DownloadMemory::new(usize::MAX),
            #[cfg(debug_assertions)]
            test_panic: Default::default(),
            #[cfg(debug_assertions)]
            test_refusal: Default::default(),
            #[cfg(debug_assertions)]
            script_gate: Default::default(),
            #[cfg(debug_assertions)]
            failing_timestamps: Default::default(),
            #[cfg(debug_assertions)]
            read_only_before_write: Default::default(),
            #[cfg(debug_assertions)]
            join_lookup_delay: Default::default(),
        });
        // A client registered for the file's notifications.
        shared.connection_ids.lock().unwrap().insert(CLIENT);
        hosted(&shared)
            .registrations
            .lock()
            .unwrap()
            .push(Registration {
                connection: CLIENT,
                address: 1,
                mask: u32::MAX,
                client_file: -4,
            });
        shared
    }

    pub(crate) fn hosted(shared: &Shared) -> Arc<Hosted> {
        shared.hosting.by_name(fixture::FILE).unwrap().clone()
    }

    fn request(shared: &Shared, script: u64, parameter: &str, flags: u16) -> Request {
        Request {
            hosted: hosted(shared),
            account: fixture::ACCOUNT.into(),
            account_key: vec![2],
            privileges: Privileges::FullAccess,
            access: None,
            requester: CLIENT,
            script: PerformScript {
                flags,
                script: script_key(script).unwrap(),
                parameter: parameter.into(),
                callback: Some(CallbackIds::default()),
            },
        }
    }

    /// A stored cell of a record as text.
    fn stored(shared: &Shared, record: u64, field: u64) -> Option<String> {
        let hosted = hosted(shared);
        let store = hosted.read_store();
        let (t, r, f) = (
            uint_segment(fixture::TABLE),
            serial::encode(record),
            uint_segment(field),
        );
        store.node(&[&t, &[5], &r, &f]).and_then(values::cell_text)
    }

    fn record_ids(shared: &Shared) -> Vec<u64> {
        let hosted = hosted(shared);
        let store = hosted.read_store();
        let t = uint_segment(fixture::TABLE);
        RidList::from_owned(store.node(&[&t, &[0x0d]]).unwrap())
            .unwrap()
            .iter()
            .collect()
    }

    /// The review's P7: when Manage Database deletes the window's layout
    /// while a script runs, the window moves to another layout (OpenMaker's
    /// choice: the first of its table, else the file's first, with that
    /// table's records), instead of keeping an index into the new list that
    /// names another layout or none.
    #[test]
    fn the_window_leaves_a_layout_that_was_deleted() {
        let file = TempFile::new("deleted-layout", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        let get = |host: &mut ServerHost, selector: u8| {
            let value = CalcHost::get(host, selector, &om_calc::eval::Context::new()).unwrap();
            value
                .to_text(&Ctx::new(host.locale(), host.today()))
                .into_string()
        };
        host.go_to_layout(&om_scripts::runtime::LayoutTarget::Key(2), None)
            .unwrap();
        assert_eq!(get(&mut host, 10), "Notes");
        // Manage Database replaces the layout catalog without layout 2.
        {
            let hosted = hosted(&shared);
            let mut store = hosted.write_store(&crate::engine::Writer::for_tests());
            let mut layouts = store.node(&[&[4], &[5]]).unwrap().clone();
            layouts.remove(&[&[2]]);
            store.put_subtree(&[vec![4], vec![5]], layouts);
        }
        host.refresh_schema();
        // Layout name, number, table, found count.
        let shown: Vec<String> = [10, 11, 61, 7].iter().map(|s| get(&mut host, *s)).collect();
        assert_eq!(shown, ["Tasks", "1", "Tasks", "2"]);
        host.close();
    }

    /// The review's P8: a request that panics holding the store does not
    /// take the file down for every later request (its lock is poisoned,
    /// and every `expect` on it panicked), and a commit that panics puts
    /// back what it had written first.
    #[test]
    fn a_panic_holding_the_store_leaves_it_usable_and_unchanged() {
        let file = TempFile::new("poisoned-store", &[], true);
        let shared = shared(&file);
        let hosted = hosted(&shared);
        let t = uint_segment(fixture::TABLE);
        let panicked = {
            let hosted = hosted.clone();
            let t = t.clone();
            std::thread::spawn(move || {
                let mut store = hosted.write_store(&crate::engine::Writer::for_tests());
                let mut journal = store.begin_commit();
                store.guarded(&mut journal, |store, journal| {
                    let record = vec![t.clone(), vec![5], om_hbam::serial::encode(1)];
                    let how = crate::store::Writing::default();
                    store.write_in(journal, &record, None, how).unwrap();
                    panic!("a bug in the middle of a commit");
                });
            })
            .join()
        };
        assert!(panicked.is_err() && hosted.store_is_poisoned());
        {
            let store = hosted.read_store();
            assert!(store.has_record(&t, 1));
            let ids = store.node(&[&t, &[0x0d]]).unwrap();
            assert!(RidList::from_owned(ids).unwrap().contains(1));
        }
        // Later requests still read and write the file.
        let mut host = session(&shared);
        host.go_to_record(om_scripts::runtime::RecordMove::First, false)
            .unwrap();
        host.set_field(field(fixture::NAME), Value::text("After the panic"))
            .unwrap();
        host.commit_records(Default::default()).unwrap();
        host.close();
        let store = hosted.read_store();
        let name = store
            .node(&[&t, &[5], &serial::encode(1), &uint_segment(fixture::NAME)])
            .and_then(|n| om_hbam::Cell::from_owned(n).text())
            .and_then(Result::ok);
        assert_eq!(name.as_deref(), Some("After the panic"));
    }

    pub(super) fn session(shared: &Arc<Shared>) -> ServerHost {
        ServerHost::new(
            shared.clone(),
            hosted(shared),
            0x55,
            fixture::ACCOUNT,
            Privileges::FullAccess,
        )
    }

    fn field(id: u64) -> FieldRef {
        FieldRef {
            occurrence: fixture::OCCURRENCE,
            field: id,
            repetition: 1,
        }
    }

    fn text(host: &ServerHost, value: &Value) -> String {
        value
            .to_text(&Ctx::new(host.locale(), host.today()))
            .into_string()
    }

    #[test]
    fn a_waiting_request_edits_records_and_returns_the_result() {
        let file = TempFile::new("edits", &[fixture::server_work()], true);
        let shared = shared(&file);
        let reply = perform(&shared, request(&shared, 1, "unit", 0));
        assert_eq!(reply.error, 0, "{reply:?}");
        let parts: Vec<&str> = reply.result.split('|').collect();
        assert_eq!(parts[..4], ["3", "3", "From unit", "Admin"]);
        assert!(parts[4].starts_with("Server "), "{reply:?}");

        // The file: record 1 changed, record 3 created with its values.
        assert_eq!(stored(&shared, 1, fixture::COUNT).as_deref(), Some("13"));
        assert_eq!(
            stored(&shared, 3, fixture::NAME).as_deref(),
            Some("From unit")
        );
        assert_eq!(
            stored(&shared, 3, fixture::DUE).as_deref(),
            Some("10/28/2026")
        );
        assert_eq!(record_ids(&shared), [1, 2, 3]);
        // Written back to disk, as every commit is.
        let reopened = om_hbam::HbamFile::open(&file.0).unwrap();
        assert_eq!(reopened.records(fixture::TABLE).unwrap().len(), 3);

        // The registered client is told of both commits, as for a client's.
        let codes: Vec<u32> = shared
            .mailboxes
            .take(CLIENT, usize::MAX)
            .iter()
            .map(|n| n.code)
            .collect();
        assert_eq!(
            codes,
            [
                attention::MODIFY | attention::RECORD,
                attention::ADD | attention::RECORD
            ]
        );
        // Every lock of the session is released, and its id with it.
        assert!(!hosted(&shared).lock_table().held_by_other(
            &[uint_segment(fixture::TABLE), vec![5], serial::encode(1)],
            LockUser {
                connection: CLIENT,
                txn: 1
            }
        ));
        assert_eq!(shared.connection_ids.lock().unwrap().len(), 1);
    }

    /// FileMaker Pro 26.0.3 names the script by a counted key, a length
    /// byte before its serial key (`01 0a` for script 10; #828 of
    /// github.com/OpenMaker-Dev/openmaker), OpenMaker's client by the serial
    /// key alone: both run it (the other keys are `script_id`'s tests).
    #[test]
    fn a_counted_script_key_runs_its_script() {
        let ten = fixture::script(10, "PM Navigate", vec![fixture::exit_with("\"ten\"")]);
        let file = TempFile::new("counted-keys", &[ten], true);
        let shared = shared(&file);
        for key in [&[0x01, 0x0a][..], &[0x0a]] {
            let mut request = request(&shared, 10, "", 0);
            request.script.script = key.to_vec();
            let reply = perform(&shared, request);
            assert_eq!(
                (reply.error, reply.result.as_str()),
                (0, "ten"),
                "{key:02x?}"
            );
        }
    }

    #[test]
    fn request_errors_are_filemakers() {
        let file = TempFile::new(
            "errors",
            &[fixture::server_work(), fixture::failing()],
            true,
        );
        let shared = shared(&file);
        // 104: no such script.
        assert_eq!(perform(&shared, request(&shared, 9, "", 0)).error, 104);
        // The script's own last error comes back with its result.
        let failed = perform(&shared, request(&shared, 2, "", 0));
        assert_eq!((failed.error, failed.result.as_str()), (201, "failed"));
        // 100: not open in the session.
        assert_eq!(not_open().error, 100);
        // 812: at the limit nothing runs.
        shared.scripts.set_limit(0);
        assert_eq!(perform(&shared, request(&shared, 1, "", 0)).error, 812);
        assert_eq!(perform(&shared, request(&shared, 1, "", ASYNC)).error, 812);
        assert_eq!(stored(&shared, 1, fixture::COUNT).as_deref(), Some("3"));

        // 112: a file without a layout gives the session no window.
        let bare = TempFile::new("bare", &[fixture::server_work()], false);
        let shared = super::tests::shared(&bare);
        assert_eq!(perform(&shared, request(&shared, 1, "", 0)).error, 112);
    }

    #[test]
    fn the_limit_counts_executing_scripts() {
        let file = TempFile::new("limit", &[fixture::slow(1.5), fixture::server_work()], true);
        let shared = shared(&file);
        shared.scripts.set_limit(1);
        let mut slow = request(&shared, 3, "", ASYNC);
        slow.script.callback = Some(CallbackIds {
            file_user: 0x1234,
            client: 9,
        });
        // Not waiting: answered at once, while the script runs.
        let started = Instant::now();
        assert_eq!(perform(&shared, slow), PerformScriptReply::default());
        // (The script pauses 1.5 s.)
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(perform(&shared, request(&shared, 1, "", 0)).error, 812);
        // The callback result arrives on the requester's back-channel.
        let deadline = Instant::now() + Duration::from_secs(10);
        let call = loop {
            if let Some(call) = shared.scripts.take_calls(CLIENT).pop() {
                break call;
            }
            assert!(Instant::now() < deadline, "no callback");
            std::thread::sleep(Duration::from_millis(20));
        };
        let result = script::parse_psos_result(&call).unwrap();
        assert_eq!(
            (result.callback, result.error, result.result.as_str()),
            (9, 0, "slow done")
        );
        assert_eq!(call[0], 105);
        // The slot is free again.
        assert_eq!(perform(&shared, request(&shared, 1, "", 0)).error, 0);
    }

    #[test]
    fn stored_values_decode_per_field_type() {
        let file = TempFile::new("values", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        let value = |host: &ServerHost, record, id| {
            host.field_value(fixture::OCCURRENCE, record, id, 1)
                .unwrap()
        };
        let name = value(&host, 1, fixture::NAME);
        assert_eq!(name.value_type(), ValueType::Text);
        assert_eq!(text(&host, &name), "Write tests");
        let count = value(&host, 1, fixture::COUNT);
        assert_eq!(count.value_type(), ValueType::Number);
        let cx = Ctx::new(host.locale(), host.today());
        assert_eq!(count.to_number(&cx).to_i64(), Some(3));
        let due = value(&host, 1, fixture::DUE);
        assert_eq!(
            due.to_date(&cx).unwrap(),
            Some(om_calc::Date::from_ymd(2026, 10, 1).unwrap())
        );
        // Not stored: the type's empty value.
        let empty = value(&host, 2, fixture::DUE);
        assert!(empty.is_empty() && empty.value_type() == ValueType::Date);
        assert!(host.field(fixture::OCCURRENCE, 99).is_none());

        // A global field is the session's own, set without a record lock.
        host.set_field(field(fixture::SETTING), Value::text("on"))
            .unwrap();
        assert_eq!(text(&host, &value(&host, 2, fixture::SETTING)), "on");
        assert_eq!(stored(&shared, 1, fixture::SETTING), None);
        // A calculation cannot be set; a repetition must exist.
        let calc = host.set_field(field(fixture::DOUBLED), Value::number(1));
        assert_eq!(calc, Err(HostError::Error(ErrorCode(201))));
        let rep = host.set_field(
            FieldRef {
                repetition: 2,
                ..field(fixture::NAME)
            },
            Value::number(1),
        );
        assert_eq!(rep, Err(HostError::Error(ErrorCode(111))));
        host.close();
    }

    /// Set Field on a file hosted read-only is refused (6) before a
    /// container's data is held for the edit: the refused step leaves
    /// nothing in the session.
    #[test]
    fn a_refused_set_field_holds_no_container_data() {
        let mut root = fixture::tree(&[], true);
        fixture::add_photo(&mut root);
        let file = TempFile::from_tree("refused-container", &root);
        let shared = shared(&file);
        crate::engine::Engine::as_ref(&shared.engine)
            .hold_read_only(&hosted(&shared), crate::store::ReadOnlyCause::DeferredWork);
        let mut host = session(&shared);
        host.go_to_record(om_scripts::runtime::RecordMove::First, false)
            .unwrap();
        let data = Value::Container(om_calc::Container::file("a.txt", b"hello".to_vec()));
        assert_eq!(
            host.set_field(field(fixture::PHOTO), data),
            Err(HostError::Error(ErrorCode::FILE_READ_ONLY))
        );
        assert_eq!(host.pending_data(), 0);
        host.close();
    }

    #[test]
    fn get_selectors_describe_the_session_and_the_server() {
        let file = TempFile::new("selectors", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        let context = host.calc_context_for_test();
        let mut get = |selector| {
            let value = CalcHost::get(&mut host, selector, &context).unwrap();
            value
                .to_text(&Ctx::new(
                    &om_calc::Locale::en_us(),
                    om_calc::Date::from_ymd(2026, 1, 1).unwrap(),
                ))
                .into_string()
        };
        assert_eq!(get(7), "2"); // FoundCount
        assert_eq!(get(19), "2"); // TotalRecordCount
        assert_eq!(get(20), "1"); // RecordNumber
        assert_eq!(get(37), "1"); // RecordID
        assert_eq!(get(10), "Tasks"); // LayoutName
        assert_eq!(get(11), "1"); // LayoutNumber
        assert_eq!(get(61), "Tasks"); // LayoutTableName
        assert_eq!(get(5), "Tasks"); // FileName
        assert_eq!(get(32), "Admin"); // AccountName
        assert_eq!(get(31), "Admin"); // UserName: the account on the server
        assert_eq!(get(8), "openmaker-test"); // HostName
        assert_eq!(get(13), "0"); // WindowMode: Browse
        assert_eq!(get(79), "0"); // RecordOpenState
        assert!(get(1).starts_with("Server ")); // ApplicationVersion
        assert!(get(40).starts_with("file:/")); // FilePath
        let uuid = get(101);
        assert_eq!((uuid.len(), &uuid[14..15]), (36, "4"));
        // WindowName: the file's name, as FileMaker Server's engine answers.
        assert_eq!(get(48), "Tasks");
    }

    #[test]
    fn finds_run_through_the_query_engine() {
        let file = TempFile::new("finds", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        let find = |host: &mut ServerHost, criteria: &[(u64, &str)], kind| {
            host.enter_mode(Mode::Find, false, None).unwrap();
            for (id, text) in criteria {
                host.set_field(field(*id), Value::text(*text)).unwrap();
            }
            let outcome = host.perform_find(kind, None);
            let found: Vec<u64> = (0..)
                .map_while(|i| host.found_record(fixture::OCCURRENCE, i).unwrap())
                .collect();
            (outcome, found)
        };
        assert_eq!(
            find(&mut host, &[(fixture::NAME, "shi")], FindKind::Replace),
            (Ok(()), vec![2])
        );
        assert_eq!(
            find(
                &mut host,
                &[(fixture::NAME, "==write tests")],
                FindKind::Replace
            ),
            (Ok(()), vec![1])
        );
        assert_eq!(
            find(&mut host, &[(fixture::COUNT, ">4")], FindKind::Replace),
            (Ok(()), vec![2])
        );
        assert_eq!(
            find(&mut host, &[(fixture::COUNT, "1...3")], FindKind::Replace),
            (Ok(()), vec![1])
        );
        assert_eq!(
            find(&mut host, &[(fixture::DUE, "=")], FindKind::Replace),
            (Ok(()), vec![2])
        );
        // Extend adds to the found set of the last find, {2}.
        assert_eq!(
            find(&mut host, &[(fixture::COUNT, "3")], FindKind::Extend),
            (Ok(()), vec![1, 2])
        );
        assert_eq!(
            find(&mut host, &[(fixture::NAME, "write")], FindKind::Constrain),
            (Ok(()), vec![1])
        );
        // No match: 401 and an empty found set; no criteria: 400.
        let none = find(&mut host, &[(fixture::NAME, "nothing")], FindKind::Replace);
        assert_eq!(none, (Err(HostError::Error(ErrorCode(401))), vec![]));
        assert_eq!(
            find(&mut host, &[], FindKind::Replace).0,
            Err(HostError::Error(ErrorCode(400)))
        );
        host.show_all_records().unwrap();
        assert_eq!(host.found_record(fixture::OCCURRENCE, 1).unwrap(), Some(2));
        host.close();
    }

    #[test]
    fn a_runaway_script_keeps_a_bounded_error_log_and_reverts() {
        let file = TempFile::new("log", &[fixture::runaway(4)], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        let mut options = Options::new(Client::Server);
        options.step_budget = Some(3_000);
        let mut runtime = Runtime::new(options);
        runtime
            .perform_script(&mut host, ScriptCall::new(0, 4))
            .unwrap();
        assert_eq!(
            runtime.run(&mut host),
            RunState::Stopped(Stop::Budget(3_000))
        );
        // About one failing Set Field in three steps: all counted, the
        // last 64 kept.
        assert!(host.log.total() > 900, "{}", host.log.total());
        assert_eq!(host.log.entries().count(), 64);
        assert!(host.log.entries().all(|e| e.code == ErrorCode(201)));
        host.close();
        // The halt reverted the transaction and released record 1.
        assert_eq!(
            stored(&shared, 1, fixture::NAME).as_deref(),
            Some("Write tests")
        );
        assert!(!hosted(&shared).lock_table().held_by_other(
            &[uint_segment(fixture::TABLE), vec![5], serial::encode(1)],
            LockUser {
                connection: CLIENT,
                txn: 1
            }
        ));
    }

    #[test]
    fn unique_values_count_the_transactions_records() {
        // Code: unique, validated Always, with an English value index.
        let mut tree = fixture::tree(&[], true);
        fixture::set_field_options(&mut tree, fixture::TABLE, fixture::CODE, 0x8000_0000);
        fixture::set_field_validation(&mut tree, fixture::TABLE, fixture::CODE, 0x410);
        let file = TempFile::from_tree("unique", &tree);
        let shared = shared(&file);
        let mut host = session(&shared);
        let first = om_scripts::runtime::RecordMove::First;
        let last = om_scripts::runtime::RecordMove::Last;
        host.set_field(field(fixture::CODE), Value::text("A"))
            .unwrap();
        host.commit_records(Default::default()).unwrap();
        host.go_to_record(last, false).unwrap();
        host.set_field(field(fixture::CODE), Value::text("a"))
            .unwrap();
        // 504: record 1 holds it (keys compare without case).
        let refused = host.commit_records(Default::default());
        assert_eq!(refused, Err(HostError::Error(ErrorCode(504))));
        host.revert_record(false).unwrap();

        // In a transaction: record 1 takes "B" and record 2 frees "A"; the
        // file's index alone would say otherwise for both.
        host.begin_transaction(Default::default()).unwrap();
        host.go_to_record(first, false).unwrap();
        host.set_field(field(fixture::CODE), Value::text("B"))
            .unwrap();
        host.go_to_record(last, false).unwrap();
        host.set_field(field(fixture::CODE), Value::text("A"))
            .unwrap();
        host.commit_transaction(false).unwrap();
        assert_eq!(stored(&shared, 1, fixture::CODE).as_deref(), Some("B"));
        assert_eq!(stored(&shared, 2, fixture::CODE).as_deref(), Some("A"));
        host.begin_transaction(Default::default()).unwrap();
        host.set_field(field(fixture::CODE), Value::text("C"))
            .unwrap();
        host.go_to_record(first, false).unwrap();
        host.set_field(field(fixture::CODE), Value::text("C"))
            .unwrap();
        assert_eq!(
            host.commit_transaction(false),
            Err(HostError::Error(ErrorCode(504)))
        );
        // Nothing of the failed transaction was written.
        assert_eq!(stored(&shared, 1, fixture::CODE).as_deref(), Some("B"));
        assert_eq!(stored(&shared, 2, fixture::CODE).as_deref(), Some("A"));
        host.close();
    }

    #[test]
    fn indexes_key_text_in_their_fields_language() {
        // Code indexed in Unicode raw (2), unique and validated Always, as
        // PrimaryKey is in FileMaker Pro 26's blank file (#725); then in 0,
        // the file's own language, English here (query-program.md 7.2).
        use om_scripts::runtime::RecordMove::{First, Last};
        for (language, keys) in [
            (2, vec![vec![1, 0, b'A'], vec![1, 0, b'a']]),
            (0, vec![om_collate::text_index_key("a")]),
        ] {
            let mut tree = fixture::tree(&[], true);
            let (table, code) = (fixture::TABLE, fixture::CODE);
            fixture::set_field_options(&mut tree, table, code, 0x8000_0000);
            fixture::set_field_language(&mut tree, table, code, language);
            if language == 2 {
                fixture::set_field_validation(&mut tree, table, code, 0x410);
            }
            let (t, f) = (uint_segment(table), uint_segment(code));
            let index: [&[u8]; 4] = [&t, &[1], &f, &[0]];
            tree.put(&index, om_hbam::OwnedNode::list(vec![0], Vec::new()));
            let file = TempFile::from_tree(&format!("keys-{language}"), &tree);
            let shared = shared(&file);
            let mut host = session(&shared);
            for (record, text) in [(First, "A"), (Last, "a")] {
                host.go_to_record(record, false).unwrap();
                host.set_field(field(code), Value::text(text)).unwrap();
                host.commit_records(Default::default()).unwrap();
            }
            let held: Vec<Vec<u8>> = hosted(&shared)
                .read_store()
                .node(&index)
                .map(|n| n.children.iter().map(|k| k.segment.clone()).collect())
                .unwrap_or_default();
            assert_eq!(held, keys, "language {language}");
            if language == 2 {
                // Raw keys keep case: "a" was another value, "A" is not.
                host.set_field(field(code), Value::text("A")).unwrap();
                let refused = host.commit_records(Default::default());
                assert_eq!(refused, Err(HostError::Error(ErrorCode(504))));
            }
            host.close();
        }
    }

    #[test]
    fn unknown_privileges_fail_closed_unless_elevated() {
        let file = TempFile::new("privileges", &[], true);
        let shared = shared(&file);
        let mut host = ServerHost::new(
            shared.clone(),
            hosted(&shared),
            0x56,
            fixture::CLERK,
            Privileges::Unknown,
        );
        let denied = Err(HostError::Error(ErrorCode::INSUFFICIENT_PRIVILEGES));
        assert_eq!(
            host.set_field(field(fixture::NAME), Value::text("x")),
            denied
        );
        assert_eq!(host.new_record(), denied);
        assert_eq!(host.delete_record(false), denied);
        assert_eq!(host.truncate_table(None, false), denied);
        assert_eq!(
            host.set_field(field(fixture::SETTING), Value::text("x")),
            denied
        );
        let read = CalcHost::field_value(&host, fixture::OCCURRENCE, 1, fixture::NAME, 1);
        assert_eq!(read.unwrap_err().code(), 9);
        let query = om_calc::eval::evaluate_text(
            "ExecuteSQL ( \"SELECT Name FROM Tasks\" ; \"\" ; \"\" )",
            &mut host,
            &om_calc::eval::Context::new(),
        );
        assert_eq!(query.code(), 9, "{:?}", query.value);
        host.enter_mode(Mode::Find, false, None).unwrap();
        host.set_field(field(fixture::NAME), Value::text("Ship"))
            .unwrap();
        assert_eq!(host.perform_find(FindKind::Replace, None), denied);
        host.enter_mode(Mode::Browse, false, None).unwrap();
        // Scripts: only those run with full access privileges.
        assert_eq!(
            host.script_access(0, 1),
            om_scripts::runtime::ScriptAccess {
                executable: false,
                full_access: false
            }
        );
        // A full-access script's step may write.
        host.set_full_access(0, true);
        host.set_field(field(fixture::NAME), Value::text("Elevated"))
            .unwrap();
        host.commit_records(Default::default()).unwrap();
        host.set_full_access(0, false);
        assert_eq!(
            stored(&shared, 1, fixture::NAME).as_deref(),
            Some("Elevated")
        );
        host.close();
    }

    #[test]
    fn transactions_revert_and_locks_refuse() {
        let file = TempFile::new("transactions", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        host.begin_transaction(Default::default()).unwrap();
        host.set_field(field(fixture::NAME), Value::text("Changed"))
            .unwrap();
        host.new_record().unwrap();
        host.set_field(field(fixture::NAME), Value::text("New"))
            .unwrap();
        host.go_to_record(om_scripts::runtime::RecordMove::First, false)
            .unwrap();
        host.revert_transaction().unwrap();
        assert_eq!(
            stored(&shared, 1, fixture::NAME).as_deref(),
            Some("Write tests")
        );
        assert_eq!(record_ids(&shared), [1, 2]);
        assert!(shared.mailboxes.take(CLIENT, usize::MAX).is_empty());
        // A record deleted in a reverted transaction is still there.
        host.begin_transaction(Default::default()).unwrap();
        host.go_to_record(om_scripts::runtime::RecordMove::Last, false)
            .unwrap();
        host.delete_record(false).unwrap();
        assert_eq!(host.found_record(fixture::OCCURRENCE, 1).unwrap(), None);
        host.revert_transaction().unwrap();
        assert_eq!(record_ids(&shared), [1, 2]);
        assert_eq!(host.found_record(fixture::OCCURRENCE, 1).unwrap(), Some(2));

        // A record another client is editing is refused with 301.
        let other = LockUser {
            connection: CLIENT,
            txn: 5,
        };
        hosted(&shared)
            .locks(&crate::engine::Writer::for_tests())
            .lock()
            .unwrap()
            .lock(
                &[uint_segment(fixture::TABLE), vec![5], serial::encode(1)],
                other,
                9,
                "client (Admin)",
            )
            .unwrap();
        host.go_to_record(om_scripts::runtime::RecordMove::First, false)
            .unwrap();
        let refused = host.set_field(field(fixture::NAME), Value::text("Mine"));
        assert_eq!(refused, Err(HostError::Error(ErrorCode(301))));
        // Deleting record 2 is fine and notifies.
        host.go_to_record(om_scripts::runtime::RecordMove::Last, false)
            .unwrap();
        host.delete_record(false).unwrap();
        assert_eq!(record_ids(&shared), [1]);
        let codes: Vec<u32> = shared
            .mailboxes
            .take(CLIENT, usize::MAX)
            .iter()
            .map(|n| n.code)
            .collect();
        assert_eq!(codes, [attention::DELETE | attention::RECORD]);
        host.close();
    }

    /// A script's account step tells each client registered on the file
    /// that the account catalog changed, once, when its edit wrote: the
    /// catalog `[23, 1]` and its index `[23, 1, 1]`, after its lock on the
    /// catalog is released (the release carries them,
    /// `engine::ReleaseScriptLock`), as before the engine interface. An
    /// edit that was refused, or changed nothing, tells no one, and the
    /// catalog's lock is released either way.
    #[test]
    fn a_scripts_account_edit_tells_of_the_catalog_once_and_only_when_it_wrote() {
        use om_scripts::runtime::Accounts as _;
        let mut root = fixture::tree(&[], true);
        // The account catalog's index, which a stamped edit stamps.
        root.put(
            &[&[23], &[1], &[1], &[4]],
            om_hbam::OwnedNode::leaf(Vec::new(), 2u32.to_be_bytes().to_vec()),
        );
        let file = TempFile::from_tree("script-account-notices", &root);
        let shared = shared(&file);
        let mut host = session(&shared);
        let told = |shared: &Shared| -> Vec<u32> {
            let taken = shared.mailboxes.take(CLIENT, usize::MAX);
            taken.iter().map(|n| n.code).collect()
        };
        host.reset_account_password(fixture::CLERK, "fresh", false)
            .unwrap();
        assert_eq!(told(&shared), [2, 2], "the catalog and its index");
        assert!(host
            .reset_account_password("Nobody", "fresh", false)
            .is_err());
        assert!(told(&shared).is_empty(), "a refused edit tells no one");
        host.enable_account(fixture::CLERK, true).unwrap();
        assert!(told(&shared).is_empty(), "an edit that changed nothing");
        host.enable_account(fixture::CLERK, false).unwrap();
        assert_eq!(told(&shared), [2, 2]);
        let catalog = [vec![23], vec![1]];
        assert_eq!(hosted(&shared).lock_table().held_by(0x55), 0);
        assert!(!hosted(&shared).lock_table().held_by_other(
            &catalog,
            LockUser {
                connection: CLIENT,
                txn: 1
            }
        ));
        host.close();
    }

    /// The finders of `criterion` on `field` of Tasks, a field of `data_type`.
    fn finders(field: u64, data_type: om_hbam::DataType, criterion: &str) -> Vec<Vec<u8>> {
        om_query::find::finders(
            fixture::TABLE,
            field,
            data_type,
            criterion,
            om_collate::DateOrder::default(),
        )
        .unwrap_or_else(|e| panic!("{criterion}: {e:?}"))
        .into_iter()
        .map(|finder| finder.bytes)
        .collect()
    }

    /// docs/server-storage.md 5, "The overlay view": a find inside a
    /// script's transaction answers as it did before the overlay. The
    /// transaction changes record 1, deletes record 2 and adds a record;
    /// finds on Name, whose value index a find stored before the
    /// transaction, and on Count, whose index each find builds, by word,
    /// by value, by range, for any value and for duplicates, answer through
    /// the overlay of the version as through the store that held the
    /// transaction's records alone (`Store::scratch`, kept for this test as
    /// the reference: `ServerHost::query_by_scratch`).
    #[test]
    fn a_find_in_a_transaction_answers_as_the_scratch_store_did() {
        use om_hbam::DataType::{Number, Text};
        use om_scripts::runtime::RecordMove::{First, Next};
        let mut tree = fixture::tree(&[], true);
        fixture::add_tasks(&mut tree, 1..=6);
        let file = TempFile::from_tree("overlay-find", &tree);
        let shared = shared(&file);
        let mut host = session(&shared);
        let table = uint_segment(fixture::TABLE);
        let name = uint_segment(fixture::NAME);
        // A find outside the transaction builds Name's index, which is
        // stored.
        let all = host
            .find_for_tests(fixture::TABLE, &finders(fixture::NAME, Text, "Task"))
            .unwrap();
        assert_eq!(all.iter().collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6]);
        let index = hosted(&shared)
            .read_store()
            .node(&[&table, &[1], &name])
            .is_some();
        assert!(index, "Name's index is stored");
        host.begin_transaction(Default::default()).unwrap();
        host.go_to_record(First, false).unwrap();
        host.set_field(field(fixture::NAME), Value::text("Changed one"))
            .unwrap();
        host.set_field(field(fixture::COUNT), Value::text("4"))
            .unwrap();
        host.go_to_record(Next, false).unwrap();
        host.delete_record(false).unwrap();
        host.new_record().unwrap();
        host.set_field(field(fixture::NAME), Value::text("Added task"))
            .unwrap();
        host.set_field(field(fixture::COUNT), Value::text("3"))
            .unwrap();
        host.commit_records(Default::default()).unwrap();
        let cases = [
            (fixture::NAME, Text, "Task"),
            (fixture::NAME, Text, "Changed"),
            (fixture::NAME, Text, "added"),
            (fixture::NAME, Text, "one"),
            (fixture::NAME, Text, "==Task 3"),
            (fixture::NAME, Text, "*"),
            (fixture::COUNT, Number, "3"),
            (fixture::COUNT, Number, "2...4"),
            (fixture::COUNT, Number, "!"),
        ];
        for (field, data_type, criterion) in cases {
            let finders = finders(field, data_type, criterion);
            assert_eq!(
                host.find_for_tests(fixture::TABLE, &finders),
                host.query_by_scratch(fixture::TABLE, &finders),
                "{criterion}"
            );
        }
        // What they found: the changed record by its new name, the added
        // one, and never the deleted record 2.
        let found = |field, data_type, criterion| {
            let finders = finders(field, data_type, criterion);
            let found = host.find_for_tests(fixture::TABLE, &finders).unwrap();
            found.iter().collect::<Vec<_>>()
        };
        assert_eq!(found(fixture::NAME, Text, "Changed"), [1]);
        assert_eq!(found(fixture::NAME, Text, "Task"), [3, 4, 5, 6, 7]);
        assert_eq!(found(fixture::COUNT, Number, "4"), [1, 4]);
        host.revert_transaction().unwrap();
        host.close();
    }

    /// A session reads the file through a reading of its own taken for each
    /// read, never across its own writes (docs/server-storage.md 5, "A
    /// script session's reads"): a record it commits, a serial value it
    /// sets and a record it deletes are what it reads next, through the
    /// file, not through what it held.
    #[test]
    fn a_session_reads_what_it_committed() {
        use om_hbam::DataType::Text;
        use om_scripts::runtime::RecordMove::First;
        let file = TempFile::new("reads-own-commit", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        // A find before the commit reads the version before it.
        let fresh = finders(fixture::NAME, Text, "Fresh");
        assert!(host
            .find_for_tests(fixture::TABLE, &fresh)
            .unwrap()
            .is_empty());
        host.new_record().unwrap();
        host.set_field(field(fixture::NAME), Value::text("Fresh"))
            .unwrap();
        host.commit_records(Default::default()).unwrap();
        let found = host.find_for_tests(fixture::TABLE, &fresh).unwrap();
        assert_eq!(found.iter().collect::<Vec<_>>(), [3]);
        // A field a calculation reads of the committed record.
        let context = host.calc_context_for_test();
        let count = CalcHost::get(&mut host, 19, &context).unwrap();
        assert_eq!(text(&host, &count), "3", "TotalRecordCount");
        host.go_to_record(First, false).unwrap();
        host.set_field(field(fixture::NAME), Value::text("Renamed"))
            .unwrap();
        host.commit_records(Default::default()).unwrap();
        let renamed = finders(fixture::NAME, Text, "Renamed");
        let found = host.find_for_tests(fixture::TABLE, &renamed).unwrap();
        assert_eq!(found.iter().collect::<Vec<_>>(), [1]);
        host.delete_record(false).unwrap();
        let found = host.find_for_tests(fixture::TABLE, &renamed).unwrap();
        assert!(found.is_empty(), "the deleted record is gone");
        let context = host.calc_context_for_test();
        let count = CalcHost::get(&mut host, 19, &context).unwrap();
        assert_eq!(text(&host, &count), "2", "TotalRecordCount");
        host.close();
    }

    /// The Design functions read one version of the file
    /// (docs/server-storage.md 5, "A script session's reads"): a field
    /// another client adds after the step's schema was read is one
    /// FieldType answers for, its definition and the catalog that lists it
    /// read through the same reading.
    #[test]
    fn the_design_functions_read_one_version() {
        let file = TempFile::new("design-one-version", &[], true);
        let shared = shared(&file);
        let mut host = session(&shared);
        om_scripts::runtime::ScriptHost::before_step(&mut host);
        let field_type = |host: &mut ServerHost| {
            let context = host.calc_context_for_test();
            let field_type = om_calc::eval::evaluate_text(
                "FieldType ( Get ( FileName ) ; \"Tasks::Added\" )",
                host,
                &context,
            );
            assert_eq!(field_type.code(), 0, "{:?}", field_type.value);
            text(host, &field_type.value)
        };
        assert_eq!(field_type(&mut host), "", "no such field yet");
        let mut fields = om_hbam::OwnedNode::default();
        fixture::add_field(&mut fields, fixture::TABLE, 40, "Added", 1, 1, 0, 0, 0);
        let (t, f) = (uint_segment(fixture::TABLE), uint_segment(40));
        let upload = crate::engine::UploadToCatalog {
            path: vec![t.clone(), vec![3], vec![5], f.clone()],
            node: fields.at(&[&t, &[3], &[5], &f]).unwrap().clone(),
        };
        let uploaded = shared.engine.submit(
            &hosted(&shared),
            crate::engine::Operation::UploadToCatalog(upload),
        );
        assert_eq!(
            uploaded.reply,
            crate::engine::Reply::UploadToCatalog(Ok(true))
        );
        assert!(
            field_type(&mut host).contains("Text"),
            "the added field, in the step that read the schema before it"
        );
        host.close();
    }

    /// After a failed read, no step has an effect outside the session and
    /// the file engine (docs/server-storage.md 5, "A read that fails ends
    /// the run"). In a session whose read of a global failed, each host
    /// method that writes a file, sends mail or makes a request is called
    /// with arguments that would otherwise have its effect (the host's
    /// moment after a step's argument read failed): each is refused with
    /// 802 and the run ends with 802; no file is made or changed, also where
    /// the destination exists; nothing reaches the loopback mail and web
    /// servers. Create Data File and Delete File read nothing of the file
    /// for their arguments, so only a direct call reaches them so.
    // The test view (`engine::copies`) is in debug builds only.
    #[cfg(debug_assertions)]
    #[test]
    fn a_failed_read_stops_every_effect_outside_the_file() {
        use om_scripts::runtime::{
            Encoding, ErrorCode, Files as _, HostResult, Mail, MailVia, Network as _,
            ScriptHost as _, SmtpOptions, TransferCall, UrlRequest,
        };
        use om_transfer::spec::ExportField;
        use std::fs;
        let tag = format!("{}-{:?}", std::process::id(), std::thread::current().id())
            .replace(['(', ')'], "");
        let root = std::env::temp_dir().join(format!("om-effects-{tag}"));
        let _ = fs::remove_dir_all(&root);
        let documents = root.join("Documents");
        fs::create_dir_all(&documents).unwrap();
        let mut tree = fixture::tree(&[], true);
        fixture::add_photo(&mut tree);
        let file = TempFile(root.join(fixture::FILE));
        fixture::write_tree(&file.0, &tree);
        let shared = shared(&file);
        let mut host = session(&shared);
        // Files the steps would change, which exist.
        let existing = [
            "export.tab",
            "created.txt",
            "written.txt",
            "deleted.txt",
            "renamed.txt",
        ];
        for name in existing {
            fs::write(documents.join(name), "old").unwrap();
        }
        let path = |name: &str| vec![format!("file:{}", documents.join(name).display())];
        let id = host.open_data_file(&path("written.txt")).unwrap();
        let listener = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            listener
        };
        let (mail_server, web_server) = (listener(), listener());
        // A read of the global fails.
        shared
            .engine
            .fail_reads(fixture::FILE, vec![uint_segment(fixture::TABLE), vec![8]]);
        let context = host.calc_context_for_test();
        let _ = om_calc::eval::evaluate_text("Tasks::Setting", &mut host, &context);
        let unreadable = Some(ErrorCode(i32::from(UNREADABLE)));
        assert_eq!(host.take_step_error(), unreadable, "the read failed");
        let options = om_transfer::ExportOptions {
            fields: vec![ExportField {
                field: om_transfer::FieldSpec::new(fixture::OCCURRENCE, fixture::NAME),
                sum_by: om_transfer::FieldSpec::none(),
            }],
            group_by: Vec::new(),
            formatting: false,
            charset: om_transfer::ExportCharset::Utf8,
            use_name_alias: Some(1),
            field_names: None,
        };
        let step = om_scripts::ScriptStep::new(36);
        let export = TransferCall {
            id: 36,
            step: &step,
            paths: path("export.tab"),
            with_dialog: false,
            restore: true,
            create_folders: false,
            open_automatically: false,
            create_email: false,
            verify_ssl: false,
            source_kind: 0,
            import_order: None,
            export_order: Some(options.encode()),
            profile: Some(om_transfer::Profile::new(om_transfer::FileType::TabSeparated).encode()),
            profile_ex: None,
            field_flags: None,
            slots: Vec::new(),
        };
        let port = |server: &std::net::TcpListener| server.local_addr().unwrap().port();
        let request = UrlRequest {
            url: format!("http://127.0.0.1:{}/", port(&web_server)),
            curl_options: None,
            verify_ssl: false,
            with_dialog: false,
            encode_url: false,
            variables: Vec::new(),
            locale: om_calc::Locale::en_us(),
            target: None,
        };
        let mail = Mail {
            via: MailVia::Smtp,
            to: "kim@example.org".into(),
            cc: String::new(),
            bcc: String::new(),
            subject: "Weekly report".into(),
            message: String::new(),
            collect: [false; 3],
            one_per_record: false,
            attachments: String::new(),
            with_dialog: false,
            smtp: Some(SmtpOptions {
                name: "Pat".into(),
                email: "pat@example.org".into(),
                reply_to: String::new(),
                server: "127.0.0.1".into(),
                port: port(&mail_server).to_string(),
                encryption: 0,
                authentication: 1,
                user: String::new(),
                password: String::new(),
            }),
        };
        let refused = Err(HostError::Error(ErrorCode(i32::from(UNREADABLE))));
        let mut steps: Vec<(&str, HostResult)> = vec![
            ("Export Records", host.export_records(&export)),
            (
                "Export Field Contents",
                host.export_field_contents(Some(field(fixture::PHOTO)), &path("photo.png"), false),
            ),
            (
                "Create Data File",
                host.create_data_file(&path("created.txt"), false),
            ),
            (
                "Create Data File, new",
                host.create_data_file(&path("new.txt"), false),
            ),
            (
                "Write to Data File",
                host.write_data_file(id, &Value::text("new"), Encoding::Utf8, false),
            ),
            ("Delete File", host.delete_file(&path("deleted.txt"))),
            (
                "Rename File",
                host.rename_file(&path("renamed.txt"), "moved.txt"),
            ),
        ];
        // A request that is made ends within seconds: the loopback servers
        // never answer.
        let soon = || Control {
            abort: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            deadline: Some(Instant::now() + Duration::from_secs(2)),
        };
        host.set_control(soon());
        steps.push(("Insert from URL", host.fetch_url(&request).map(|_| ())));
        host.set_control(soon());
        steps.push(("Send Mail", host.send_mail(&mail)));
        let mut failures: Vec<String> = steps
            .into_iter()
            .filter(|(_, result)| *result != refused)
            .map(|(step, result)| format!("{step}: {result:?}"))
            .collect();
        assert_eq!(host.take_step_error(), unreadable, "the run ends with 802");
        let mut names: Vec<String> = fs::read_dir(&documents)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let mut expected: Vec<String> = existing.iter().map(|name| name.to_string()).collect();
        expected.sort();
        if names != expected {
            failures.push(format!("files made, deleted or renamed: {names:?}"));
        }
        for name in existing {
            let now = fs::read_to_string(documents.join(name)).unwrap_or_default();
            if now != "old" {
                failures.push(format!("{name} changed: {now:?}"));
            }
        }
        for (server, what) in [(&mail_server, "mail"), (&web_server, "web")] {
            let accepted = server.accept().map(|_| ());
            if !accepted.is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) {
                failures.push(format!("a connection reached the {what} server"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        host.close();
        drop(file);
        let _ = fs::remove_dir_all(&root);
    }

    /// The reads kept to one version (docs/server-storage.md 5, "A script
    /// session's reads"), each through one reading, counted by the test
    /// hook that counts the readings a session takes: a Design function's
    /// schema parts and the account facts of its session information, and
    /// a committed row with its containers' file names.
    #[test]
    fn the_reads_kept_to_one_version_take_one_reading() {
        use std::sync::atomic::Ordering::Relaxed;
        let mut tree = fixture::tree(&[], true);
        fixture::add_photo(&mut tree);
        let file = TempFile::from_tree("one-version-reads", &tree);
        let shared = shared(&file);
        let mut host = session(&shared);
        let fault = &hosted(&shared).read_fault;
        fault.fail(0, false);
        let context = host.calc_context_for_test();
        let field_type = om_calc::eval::evaluate_text(
            "FieldType ( Get ( FileName ) ; \"Tasks::Name\" )",
            &mut host,
            &context,
        );
        assert_eq!(field_type.code(), 0, "{:?}", field_type.value);
        assert_eq!(fault.reads.load(Relaxed), 1, "a Design function");
        fault.fail(0, false);
        let row = host.sql_row_for_tests(fixture::TABLE, 1).expect("record 1");
        assert_eq!(
            fault.reads.load(Relaxed),
            1,
            "a row and its containers' names"
        );
        let photo = row.get(fixture::PHOTO, 1).expect("a photo");
        assert_eq!(text(&host, photo), "photo2.png", "the member's file name");
        host.close();
    }

    /// docs/server-storage.md 5, "A script session's reads": a read of the
    /// file that fails ends the run with 802, "Unable to open file", for
    /// each kind of read, and the session changes nothing in the file from
    /// then on; accounts the engine could not decode answer as before (3).
    /// Each case fails one path in the test view (`FileEngine::fail_reads`)
    /// and runs a script, or a step, that reads it.
    // The test view (`engine::copies`) is in debug builds only.
    #[cfg(debug_assertions)]
    #[test]
    fn each_kind_of_read_that_fails_is_802() {
        use om_scripts::runtime::Accounts as _;
        const UNREADABLE: u16 = 802;
        let t = uint_segment(fixture::TABLE);
        let notes = uint_segment(fixture::NOTES);
        // A script of one step reading `text`, run with `path` failing:
        // its error.
        use om_hbam::OwnedNode;
        let run_step = |tag: &str,
                        prepare: &dyn Fn(&mut OwnedNode),
                        path: Vec<Vec<u8>>,
                        step: om_scripts::ScriptStep| {
            let script = fixture::script(1, "Read", vec![step]);
            let mut tree = fixture::tree(std::slice::from_ref(&script), true);
            prepare(&mut tree);
            let file = TempFile::from_tree(tag, &tree);
            let shared = shared(&file);
            shared.engine.fail_reads(fixture::FILE, path);
            perform(&shared, request(&shared, 1, "", 0)).error
        };
        let run_reading =
            |tag: &str, prepare: &dyn Fn(&mut OwnedNode), path: Vec<Vec<u8>>, text: &str| {
                run_step(tag, prepare, path, fixture::set_variable("$x", text))
            };
        let nothing = |_: &mut OwnedNode| {};
        let cases: Vec<(&str, u16)> = vec![
            // The session's schema: its script catalog.
            (
                "schema",
                run_reading("fail-schema", &nothing, vec![vec![17]], "1"),
            ),
            // A table's record-id list, which the session's window lists.
            (
                "a record-id list",
                run_reading("fail-ids", &nothing, vec![t.clone(), vec![0x0d]], "1"),
            ),
            // A record a calculation reads.
            (
                "a record",
                run_reading(
                    "fail-record",
                    &nothing,
                    vec![t.clone(), vec![5], serial::encode(1)],
                    "Tasks::Name",
                ),
            ),
            // A record a step opens to change, which it reads whole.
            (
                "a record opened",
                run_step(
                    "fail-open",
                    &nothing,
                    vec![t.clone(), vec![5], serial::encode(1)],
                    fixture::set_field(fixture::NAME, "\"Changed\""),
                ),
            ),
            // A global value.
            (
                "a global",
                run_reading(
                    "fail-global",
                    &nothing,
                    vec![t.clone(), vec![8]],
                    "Tasks::Setting",
                ),
            ),
            // The catalogs the Design functions read.
            (
                "the Design catalogs",
                run_reading(
                    "fail-design",
                    &nothing,
                    vec![vec![4]],
                    "LayoutNames ( Get ( FileName ) )",
                ),
            ),
            // The session's privilege set.
            (
                "the privilege set",
                run_reading(
                    "fail-privileges",
                    &nothing,
                    vec![vec![23], vec![1], vec![5]],
                    "Get ( AccountPrivilegeSetName )",
                ),
            ),
            // A container's data.
            (
                "a container",
                run_reading(
                    "fail-container",
                    &|tree| fixture::add_photo(tree),
                    vec![t.clone(), vec![0x1f], vec![5]],
                    "Base64Encode ( GetField ( \"Tasks::Photo\" ) )",
                ),
            ),
            // A related-record lookup through an index.
            (
                "an index lookup",
                run_reading(
                    "fail-lookup",
                    &|tree| {
                        fixture::add_relationship(
                            tree,
                            1,
                            (fixture::OCCURRENCE, fixture::NAME),
                            0,
                            (fixture::NOTES_OCCURRENCE, fixture::BODY),
                        )
                    },
                    vec![notes.clone(), vec![1]],
                    "Count ( Notes::Body )",
                ),
            ),
        ];
        for (what, error) in cases {
            assert_eq!(error, UNREADABLE, "{what}");
        }

        // A find.
        let file = TempFile::new("fail-find", &[], true);
        let finding = shared(&file);
        let host = session(&finding);
        finding
            .engine
            .fail_reads(fixture::FILE, vec![t.clone(), vec![1]]);
        let finders = finders(fixture::NAME, om_hbam::DataType::Text, "Task");
        assert_eq!(
            host.find_for_tests(fixture::TABLE, &finders),
            Err(find::FindError::Query(UNREADABLE)),
            "a find"
        );

        // A unique field's check, which refuses the commit.
        let mut tree = fixture::tree(&[], true);
        fixture::set_field_options(&mut tree, fixture::TABLE, fixture::CODE, 0x8000_0000);
        fixture::set_field_validation(&mut tree, fixture::TABLE, fixture::CODE, 0x410);
        let file = TempFile::from_tree("fail-unique", &tree);
        let checking = shared(&file);
        let mut host = session(&checking);
        host.set_field(field(fixture::CODE), Value::text("A"))
            .unwrap();
        checking
            .engine
            .fail_reads(fixture::FILE, vec![t.clone(), vec![1]]);
        assert_eq!(
            host.commit_records(Default::default()),
            Err(HostError::Error(ErrorCode(i32::from(UNREADABLE)))),
            "a unique value's check"
        );
        assert_eq!(stored(&checking, 1, fixture::CODE), None, "nothing written");
        host.close();

        // The schema read again before a step, after another client
        // changed it (an upload of a custom function's catalog): the step
        // fails, and changes nothing.
        let file = TempFile::new("fail-refresh", &[], true);
        let refreshing = shared(&file);
        let mut host = session(&refreshing);
        let name = stored(&refreshing, 1, fixture::NAME);
        let upload = crate::engine::UploadToCatalog {
            path: vec![vec![16], vec![5], vec![1]],
            node: om_scripts::text_node(&[16], "Uploaded"),
        };
        let uploaded = refreshing.engine.submit(
            &hosted(&refreshing),
            crate::engine::Operation::UploadToCatalog(upload),
        );
        assert_eq!(
            uploaded.reply,
            crate::engine::Reply::UploadToCatalog(Ok(true))
        );
        refreshing.engine.fail_reads(fixture::FILE, vec![vec![17]]);
        om_scripts::runtime::ScriptHost::before_step(&mut host);
        // Within the step, nothing is changed: a commit is refused.
        assert_eq!(
            host.set_field(field(fixture::NAME), Value::text("Unwritten"))
                .and_then(|()| host.commit_records(Default::default())),
            Err(HostError::Error(ErrorCode(i32::from(UNREADABLE)))),
            "nothing is changed while a read failed"
        );
        assert_eq!(
            om_scripts::runtime::ScriptHost::take_step_error(&mut host),
            Some(ErrorCode(i32::from(UNREADABLE))),
            "the schema read again"
        );
        assert_eq!(
            stored(&refreshing, 1, fixture::NAME),
            name,
            "nothing written"
        );
        host.close();

        // The accounts Change Password checks, which the reading's derived
        // state gives: a security catalog that could not be read is a read
        // that failed. The step is refused as before (3), the run ends with
        // 802, and a serial write after it does not happen.
        let file = TempFile::new("fail-accounts", &[], true);
        let changing = shared(&file);
        let mut host = session(&changing);
        host.set_account_key(&[2]);
        changing
            .engine
            .fail_reads(fixture::FILE, vec![vec![23], vec![1], vec![5]]);
        assert_eq!(
            host.change_password(fixture::PASSWORD, "another", false),
            Err(HostError::Unsupported),
            "the accounts"
        );
        assert_eq!(
            om_scripts::runtime::ScriptHost::take_step_error(&mut host),
            Some(ErrorCode(i32::from(UNREADABLE))),
            "the accounts' read failed"
        );
        let before = hosted(&changing).read_store().node(&[]).cloned();
        assert_eq!(
            host.set_next_serial_value(field(fixture::COUNT), Value::text("100")),
            Err(HostError::Error(ErrorCode(i32::from(UNREADABLE)))),
            "a serial write after it"
        );
        let after = hosted(&changing).read_store().node(&[]).cloned();
        assert!(before == after, "the serial write did not happen");
        host.close();

        // The same fault through the account facts of ExecuteSQL's session
        // and through a Design call's: each is a read that failed.
        for (what, text) in [
            (
                "ExecuteSQL's account facts",
                "ExecuteSQL ( \"SELECT Name FROM Tasks\" ; \"\" ; \"\" )",
            ),
            (
                "a Design call's account facts",
                "FieldType ( Get ( FileName ) ; \"Tasks::Name\" )",
            ),
        ] {
            let file = TempFile::new("fail-accounts-calc", &[], true);
            let calculating = shared(&file);
            let mut host = session(&calculating);
            calculating
                .engine
                .fail_reads(fixture::FILE, vec![vec![23], vec![1], vec![5]]);
            let context = host.calc_context_for_test();
            let _ = om_calc::eval::evaluate_text(text, &mut host, &context);
            assert_eq!(
                om_scripts::runtime::ScriptHost::take_step_error(&mut host),
                Some(ErrorCode(i32::from(UNREADABLE))),
                "{what}"
            );
            host.close();
        }
    }

    /// The scripts of [`a_failed_read_ends_the_run_and_writes_nothing`]:
    /// between them, every kind of step that reads the file.
    #[cfg(debug_assertions)]
    fn read_fault_corpus() -> Vec<om_scripts::Script> {
        use om_scripts::{FieldSpec, ScriptStep, StoredKey};
        let replace = |text: &str| {
            let mut step = ScriptStep::new(91);
            step.set_field_spec(
                0,
                Some(FieldSpec::new(
                    StoredKey::from_id(fixture::OCCURRENCE).unwrap(),
                    StoredKey::from_id(fixture::COUNT).unwrap(),
                    1,
                )),
            );
            step.set_number(1, Some(3));
            step.set_calculation(0, Some(&fixture::calc(text)));
            step
        };
        let reset = |account: &str| {
            let mut step = ScriptStep::new(136);
            step.set_calculation(0, Some(&fixture::calc(account)));
            step.set_calculation(1, Some(&fixture::calc("\"a new secret\"")));
            step
        };
        let report = || fixture::exit_with("Get ( LastError )");
        let change_password = || {
            let mut step = ScriptStep::new(83);
            step.set_calculation(
                0,
                Some(&fixture::calc(&format!("\"{}\"", fixture::PASSWORD))),
            );
            step.set_calculation(1, Some(&fixture::calc("\"another secret\"")));
            step
        };
        let next_serial = |text: &str| {
            let mut step = ScriptStep::new(116);
            step.set_field_spec(
                0,
                Some(FieldSpec::new(
                    StoredKey::from_id(fixture::OCCURRENCE).unwrap(),
                    StoredKey::from_id(fixture::COUNT).unwrap(),
                    1,
                )),
            );
            step.set_calculation(0, Some(&fixture::calc(text)));
            step
        };
        let scripts: Vec<(&str, Vec<ScriptStep>)> = vec![
            (
                "Set Field from a field",
                vec![
                    fixture::go_to_record(1),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 1"),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "Set Field from a global",
                vec![
                    fixture::set_field(fixture::NAME, "Tasks::Setting"),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "Set Field from a related value",
                vec![
                    fixture::set_field(fixture::NAME, "Notes::Body & \"!\""),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "If on a global, then Delete",
                vec![
                    fixture::with_calc(68, "IsEmpty ( Tasks::Setting )"),
                    ScriptStep::new(9),
                    ScriptStep::new(70),
                    report(),
                ],
            ),
            (
                "Loop over the records",
                vec![
                    fixture::go_to_record(1),
                    ScriptStep::new(71),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 1"),
                    fixture::with_calc(72, "Get ( RecordNumber ) >= Get ( FoundCount )"),
                    fixture::go_to_record(4),
                    ScriptStep::new(73),
                    report(),
                ],
            ),
            (
                "Find",
                vec![
                    ScriptStep::new(22),
                    fixture::set_field(fixture::NAME, "\"Task\""),
                    ScriptStep::new(28),
                    fixture::set_field(fixture::COUNT, "Tasks::Count * 2"),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "Find inside a transaction",
                vec![
                    ScriptStep::new(205),
                    fixture::go_to_record(1),
                    fixture::set_field(fixture::NAME, "\"Changed\""),
                    ScriptStep::new(75),
                    ScriptStep::new(22),
                    fixture::set_field(fixture::NAME, "\"Changed\""),
                    ScriptStep::new(28),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 5"),
                    ScriptStep::new(206),
                    report(),
                ],
            ),
            (
                "Go to Record, Revert and Commit",
                vec![
                    fixture::go_to_record(2),
                    fixture::set_field(fixture::NAME, "Tasks::Name & \" reverted\""),
                    ScriptStep::new(51),
                    fixture::go_to_record(1),
                    fixture::set_field(fixture::NAME, "Tasks::Name & \" kept\""),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "A transaction reverted on error",
                vec![
                    fixture::on(223, true),
                    ScriptStep::new(205),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 1"),
                    ScriptStep::new(7),
                    fixture::set_field(fixture::NAME, "Tasks::Setting"),
                    ScriptStep::new(206),
                    report(),
                ],
            ),
            (
                "A transaction not reverted on error",
                vec![
                    fixture::on(223, false),
                    ScriptStep::new(205),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 1"),
                    fixture::go_to_record(2),
                    fixture::set_field(fixture::NAME, "Tasks::Name & Tasks::Setting"),
                    ScriptStep::new(206),
                    report(),
                ],
            ),
            (
                "Delete",
                vec![fixture::go_to_record(2), ScriptStep::new(9), report()],
            ),
            (
                "Replace Field Contents",
                vec![replace("Tasks::Count + Length ( Tasks::Name )"), report()],
            ),
            (
                "ExecuteSQL",
                vec![
                    fixture::set_field(
                        fixture::NAME,
                        "ExecuteSQL ( \"SELECT Name FROM Tasks\" ; \"\" ; \"\" )",
                    ),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "The Design functions",
                vec![
                    fixture::set_field(
                        fixture::NAME,
                        "FieldNames ( Get ( FileName ) ; \"Tasks\" ) & \
                         GetNextSerialValue ( Get ( FileName ) ; \"Tasks::Count\" )",
                    ),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            ("An account step", vec![reset("Tasks::Name"), report()]),
            (
                "An edit held across an account edit",
                vec![
                    fixture::go_to_record(1),
                    fixture::set_field(fixture::NAME, "Tasks::Name & \" held\""),
                    reset("\"Clerk\""),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 1"),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            (
                "A subscript",
                vec![
                    fixture::perform_script(1),
                    fixture::set_field(fixture::COUNT, "Tasks::Count + 10"),
                    ScriptStep::new(75),
                    report(),
                ],
            ),
            // Script 18.
            (
                "Exit Script with a global",
                vec![fixture::exit_with("\"prefix:\" & Tasks::Setting")],
            ),
            (
                "A subscript's result",
                vec![
                    fixture::perform_script(18),
                    fixture::exit_with("Get ( ScriptResult ) & \"/\" & Get ( LastError )"),
                ],
            ),
            (
                "Change Password, then Set Next Serial Value",
                vec![change_password(), next_serial("100"), report()],
            ),
        ];
        scripts
            .into_iter()
            .zip(1u64..)
            .map(|((name, mut steps), id)| {
                steps.insert(0, fixture::on(86, true));
                fixture::script(id, name, steps)
            })
            .collect()
    }

    /// The file the corpus runs on: Tasks with records 1 to 3 and a stored
    /// global, Notes with records related to Tasks by name, the local
    /// accounts.
    #[cfg(debug_assertions)]
    fn read_fault_tree(scripts: &[om_scripts::Script]) -> om_hbam::OwnedNode {
        let mut tree = fixture::tree(scripts, true);
        fixture::add_tasks(&mut tree, 1..=3);
        fixture::add_local_accounts(&mut tree);
        // The account catalog's index, which every FileMaker file has.
        tree.put(
            &[&[23], &[1], &[1], &[4]],
            om_hbam::OwnedNode::leaf(Vec::new(), vec![2]),
        );
        fixture::add_relationship(
            &mut tree,
            1,
            (fixture::OCCURRENCE, fixture::NAME),
            0,
            (fixture::NOTES_OCCURRENCE, fixture::BODY),
        );
        let t = uint_segment(fixture::TABLE);
        tree.put(
            &[&t, &[8], &uint_segment(fixture::SETTING)],
            om_scripts::text_node(&[], "a setting"),
        );
        let notes = uint_segment(fixture::NOTES);
        for (id, body) in [(1u64, "Task 1"), (2, "Task 2")] {
            let path = [
                &notes[..],
                &[5],
                &serial::encode(id),
                &uint_segment(fixture::BODY),
            ];
            tree.put(&path, om_scripts::text_node(&[], body));
        }
        tree
    }

    /// Run script `script` of a fresh file holding `tree` with read `fail`
    /// of the run failing (0: none): the run's error, the reads the run
    /// made, and the file's tree when the session ended and when the read
    /// failed.
    #[cfg(debug_assertions)]
    fn run_with_failed_read(
        tree: &om_hbam::OwnedNode,
        script: u64,
        fail: u64,
        after: bool,
    ) -> FaultRun {
        use std::sync::atomic::Ordering::Relaxed;
        let file = TempFile::from_tree(&format!("read-fault-{script}-{fail}"), tree);
        let shared = shared(&file);
        // A run that does not end after its failed read stops at a step
        // budget the corpus's scripts are far within, rather than hang.
        shared.scripts.set_limits(ScriptLimits {
            steps: 1_000,
            ..ScriptLimits::DEFAULT
        });
        let hosted = hosted(&shared);
        hosted.read_fault.fail(fail, after);
        let reply = perform(&shared, request(&shared, script, "", 0));
        let fault = &hosted.read_fault;
        let (ended, waiting_ended) = {
            let store = hosted.read_store();
            (store.node(&[]).cloned(), store.waiting_for_tests())
        };
        let waiting_at_failure = fault.waiting_at_failure.lock().unwrap().clone();
        let since = fault.since.lock().unwrap().clone();
        FaultRun {
            reply,
            reads: fault.reads.load(Relaxed),
            failed: fault.failed.load(Relaxed),
            ended,
            at_failure: fault.tree_at_failure(),
            waiting_ended,
            waiting_at_failure,
            since,
        }
    }

    /// What [`run_with_failed_read`] found.
    #[cfg(debug_assertions)]
    struct FaultRun {
        reply: PerformScriptReply,
        /// The reads the run made.
        reads: u64,
        /// Whether a read failed.
        failed: bool,
        /// The file's tree when the session ended, and when the read
        /// failed.
        ended: Option<om_hbam::OwnedNode>,
        at_failure: Option<om_hbam::OwnedNode>,
        /// The file's waiting set when the session ended, and when the read
        /// failed.
        waiting_ended: crate::hosting::WaitingSnapshot,
        waiting_at_failure: Option<crate::hosting::WaitingSnapshot>,
        /// What the session did after the read failed
        /// (`hosting::ReadFault::since`).
        since: Vec<String>,
    }

    /// docs/server-storage.md 5, "A read that fails ends the run": from the
    /// failed read on, the session has no effect outside itself but
    /// releasing what it holds, and the run ends with 802 and no result.
    /// For each script of a corpus that between them make every kind of
    /// read (`read_fault_corpus`), the k-th read of the run fails, for every
    /// k up to the run's number of reads, and with `after` every read after
    /// it too. Recorded from the failure on (`hosting::ReadFault`), each run
    /// must show: no step entered after the one the read failed in; nothing
    /// submitted but releases, so no lock taken; the file's waiting set and
    /// its whole tree, when the session has ended, as they were at the
    /// failure; error 802; and no result. Returns the runs made.
    #[cfg(debug_assertions)]
    fn every_failed_read_ends_the_run(after: bool) -> usize {
        let scripts = read_fault_corpus();
        let tree = read_fault_tree(&scripts);
        let mut runs = 0;
        let mut failures = Vec::new();
        for script in &scripts {
            let whole = run_with_failed_read(&tree, script.id, 0, false);
            let reads = whole.reads;
            assert_ne!(
                whole.reply.error, 802,
                "{}: without a failed read",
                script.name
            );
            assert!(reads > 1, "{}: {reads} reads", script.name);
            for fail in 1..=reads {
                let run = run_with_failed_read(&tree, script.id, fail, after);
                let what = format!("{}: read {fail} of {reads} failing", script.name);
                runs += 1;
                if !run.failed {
                    failures.push(format!("{what}: no read failed"));
                    continue;
                }
                let steps = run.since.iter().filter(|s| *s == "step").count();
                if steps > 0 {
                    failures.push(format!("{what}: {steps} steps entered after it"));
                }
                let locks: Vec<&String> = run
                    .since
                    .iter()
                    .filter(|s| ["TakeScriptLock", "TakeLock", "UpgradeLock"].contains(&s.as_str()))
                    .collect();
                if !locks.is_empty() {
                    failures.push(format!("{what}: locks taken after it: {locks:?}"));
                }
                let submitted: Vec<&String> = run
                    .since
                    .iter()
                    .filter(|s| *s != "step" && !s.starts_with("Release") && !locks.contains(s))
                    .collect();
                if !submitted.is_empty() {
                    failures.push(format!("{what}: submitted after it: {submitted:?}"));
                }
                if run.reply.error != 802 {
                    failures.push(format!("{what}: the run ended with {}", run.reply.error));
                }
                if !run.reply.result.is_empty() {
                    failures.push(format!("{what}: a result, {:?}", run.reply.result));
                }
                if run.ended != run.at_failure {
                    failures.push(format!("{what}: the file changed after the read failed"));
                }
                if Some(&run.waiting_ended) != run.waiting_at_failure.as_ref() {
                    failures.push(format!(
                        "{what}: the waiting set changed after it: {:?} at the failure, {:?} at the end",
                        run.waiting_at_failure, run.waiting_ended
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        runs
    }

    /// [`every_failed_read_ends_the_run`] with one read failing: about
    /// 400 runs, a few seconds.
    // The store's record of what a read left waiting
    // (`Store::waiting_for_tests`) is in debug builds only.
    #[cfg(debug_assertions)]
    #[test]
    fn a_failed_read_ends_the_run_and_writes_nothing() {
        let runs = every_failed_read_ends_the_run(false);
        eprintln!("{runs} runs with a failed read");
    }

    /// [`every_failed_read_ends_the_run`] with every read failing from the
    /// k-th on, storage that stays broken, after the default run.
    #[cfg(debug_assertions)]
    #[test]
    #[ignore = "runs the corpus twice, the second time with every read failing from the k-th on"]
    fn a_failed_read_ends_the_run_and_writes_nothing_when_reads_keep_failing() {
        let once = every_failed_read_ends_the_run(false);
        let after = every_failed_read_ends_the_run(true);
        eprintln!("{once} runs with a failed read, {after} with reads failing from it on");
    }
}
