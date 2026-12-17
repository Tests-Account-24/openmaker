//! The windowing system the app's windows open on, on Linux. winit 0.30
//! takes Wayland whenever `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` is set and
//! does not try X11 when that connection fails, so a `WAYLAND_DISPLAY` left
//! from a compositor that went would end the app where an X server answers.
//! Before the event loop is built (`om_gui::native_options`) the app asks
//! whether the session's Wayland display answers ([`session_answers`]) and
//! whether an X server does that winit's X11 backend can use
//! ([`x11_answers`]), and chooses the backend from them
//! (`docs/re/layout-model.md` 9.6). Both builds make the same checks; the
//! `web-viewer` feature only changes when the windows belong on Wayland.

use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

/// How long a display has to answer each startup check. One that works
/// answers within milliseconds. One that takes the connection and then says
/// nothing would otherwise hold the app before its first window: x11rb
/// waits for the X server's setup reply, and a Unix socket's connect for
/// room in its listener's queue, without a limit.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// How the app's event loop is built: on winit's X11 backend when the
/// windows do not belong on Wayland and an X server answers, otherwise as
/// winit chooses (Wayland whenever the environment names a Wayland display,
/// which fails when that display does not answer). Without the `web-viewer`
/// feature the windows belong on Wayland when the session's Wayland display
/// answers. With it they belong there only when the pages are painted (the
/// Wayland backend, `web_viewer::composited`): the X11 backend's views are
/// X11 child windows, so its windows go to X11, through XWayland on a
/// Wayland session. With no Wayland display named, nothing is asked: winit
/// takes X11 then.
///
/// An error, why no display can be used, when a `WAYLAND_SOCKET` names a
/// descriptor that is not open and X11 cannot be used: winit would take
/// that number for its Wayland connection, which fails, and in a debug
/// build aborts the program on closing a descriptor that is not open. No
/// event loop may be built then: a connection the X check leaves behind
/// when it times out may still be made, and get that number.
pub(crate) fn event_loop_hook() -> Result<Option<eframe::EventLoopBuilderHook>, String> {
    if !wayland_named() {
        return Ok(None);
    }
    let wayland = if cfg!(feature = "web-viewer") {
        crate::web_viewer::composited()
    } else {
        session_answers()
    };
    if wayland {
        return Ok(None);
    }
    // A connection the X check makes, and leaves behind when it times out,
    // must not have the number `WAYLAND_SOCKET` names: winit would take it
    // for its Wayland connection and talk Wayland to the X server.
    let held = hold_wayland_socket_number();
    if x11_answers() {
        return Ok(Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11 as _;
            builder.with_x11();
        })));
    }
    match held {
        Some((number, _)) => Err(format!(
            "no display to open the windows on: WAYLAND_SOCKET names descriptor {number}, \
             which is not open, and no X server answers that winit's X11 backend can use"
        )),
        None => Ok(None),
    }
}

/// The descriptor number a `WAYLAND_SOCKET` names, as wayland-client reads
/// it, with that number held open on `/dev/null` when it was not: `None`
/// when the value is not a number, the number is open, or it cannot be held
/// (no descriptor left under the process's limit, for one). A new
/// descriptor gets the lowest number not open, so a check that connects
/// while the number is held gets another.
fn hold_wayland_socket_number() -> Option<(i32, std::os::fd::OwnedFd)> {
    use std::os::fd::{AsRawFd as _, OwnedFd};
    let number = std::env::var("WAYLAND_SOCKET")
        .ok()?
        .parse::<i32>()
        .ok()
        .filter(|number| *number >= 0)?;
    let null = OwnedFd::from(std::fs::File::open("/dev/null").ok()?);
    if null.as_raw_fd() == number {
        return Some((number, null));
    }
    // The lowest number not open from `number` up: `number` itself when it
    // is not open.
    let copy = rustix::io::fcntl_dupfd_cloexec(&null, number).ok()?;
    (copy.as_raw_fd() == number).then_some((number, copy))
}

/// Whether the environment names a Wayland display as winit 0.30 reads it:
/// `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` with a nonempty Unicode value.
fn wayland_named() -> bool {
    ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .into_iter()
        .any(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()))
}

/// Whether an X server answers (`DISPLAY`) and the libraries winit's X11
/// backend opens are there: without either the windows stay where winit
/// puts them.
fn x11_answers() -> bool {
    x11_libraries() && x_server_answers(None)
}

/// Whether the X server `display` names (`DISPLAY` when `None`) takes a
/// connection and completes its setup within [`ANSWER_TIMEOUT`].
fn x_server_answers(display: Option<String>) -> bool {
    within_timeout(move || x11rb::connect(display.as_deref()).is_ok()) == Some(true)
}

/// What `check` returns within [`ANSWER_TIMEOUT`], or `None` when it has
/// not returned by then or cannot be run. It runs on a thread of its own,
/// joined when it returns in time and otherwise left blocked, with its
/// connection, until the peer answers or closes or the process ends.
fn within_timeout<T: Send + 'static>(check: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("display check".into())
        .spawn(move || {
            let _ = sender.send(check());
        })
        .ok()?;
    let answer = receiver.recv_timeout(ANSWER_TIMEOUT).ok()?;
    let _ = thread.join();
    Some(answer)
}

/// Whether the libraries winit's X11 backend opens at run time are there,
/// looked for with the loaders and names it uses. Without libxkbcommon-x11
/// it panics, and without the others its event loop fails to start, on a
/// Wayland session where the Wayland backend would have worked. The package
/// depends on all of them (`tools/package/build.sh`); a build from source
/// may lack them.
fn x11_libraries() -> bool {
    use x11_dl::{xcursor::Xcursor, xinput2::XInput2, xlib::Xlib, xlib_xcb::Xlib_xcb};
    Xlib::open().is_ok()
        && Xcursor::open().is_ok()
        && Xlib_xcb::open().is_ok()
        && XInput2::open().is_ok()
        && xkbcommon_dl::x11::xkbcommon_x11_option().is_some()
}

/// Whether the session's Wayland display answers, where winit would open
/// the windows: a `WAYLAND_DISPLAY` left from a compositor that went must
/// not turn the windows from an X server that answers to none. A
/// `WAYLAND_SOCKET` is a connection made for the program, which only winit
/// may take: it counts as answering when it names a connected Unix stream
/// socket (looked at, not taken), and as not answering otherwise, also when
/// empty, since winit, and any client, tries it before `WAYLAND_DISPLAY`.
/// A `WAYLAND_DISPLAY` answers when its socket takes a connection within
/// [`ANSWER_TIMEOUT`] and the Wayland client library winit uses can be
/// loaded. Either way the check establishes a connection only: no Wayland
/// message is exchanged, so a peer that does not speak Wayland counts as
/// answering. On a `WAYLAND_SOCKET` nothing more can be asked: in safe
/// Rust, talking on an inherited descriptor means owning it, and closing it
/// after would leave winit nothing to connect with.
pub(crate) fn session_answers() -> bool {
    if let Some(socket) = std::env::var_os("WAYLAND_SOCKET") {
        return names_a_socket(&socket);
    }
    let Some(path) = wayland_display_path() else {
        return false;
    };
    // Only the connect runs on the checking thread, which may be left
    // blocked in it: libwayland reads the environment, which
    // `web_viewer::prepare_environment` changes once this check is done.
    within_timeout(move || UnixStream::connect(path).ok())
        .flatten()
        .is_some_and(|stream| wayland_client::Connection::from_socket(stream).is_ok())
}

/// The socket a nonempty `WAYLAND_DISPLAY` names, where wayland-client
/// looks for it: the value itself when it is an absolute path, otherwise in
/// `XDG_RUNTIME_DIR`, which must be one.
fn wayland_display_path() -> Option<PathBuf> {
    let name = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty())?);
    if name.is_absolute() {
        return Some(name);
    }
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    runtime.is_absolute().then(|| runtime.join(name))
}

/// Whether `value` (a `WAYLAND_SOCKET`) is the number of a descriptor this
/// process has open on a connected Unix stream socket: not a listening
/// one, a datagram one, a socket of another family, or a file. The kernel
/// says through `/proc`: the descriptor's socket inode, and that socket's
/// type, state and flags in `/proc/net/unix`.
fn names_a_socket(value: &std::ffi::OsStr) -> bool {
    let Some(inode) = value
        .to_str()
        .and_then(|s| s.parse::<u32>().ok())
        .and_then(|fd| std::fs::read_link(format!("/proc/self/fd/{fd}")).ok())
        .and_then(|target| {
            let target = target.to_string_lossy().into_owned();
            target
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse::<u64>()
                .ok()
        })
    else {
        return false;
    };
    std::fs::File::open("/proc/net/unix")
        .is_ok_and(|table| lists_connected_stream(BufReader::new(table), inode))
}

/// The longest row of `/proc/net/unix` looked at. The kernel's rows are
/// under 200 bytes: the numeric columns, then a path of at most 108 bytes
/// (`sun_path`).
const MAX_SOCKET_ROW: u64 = 1024;
/// The most of `/proc/net/unix` read looking for one socket: hundreds of
/// thousands of rows.
const MAX_SOCKET_TABLE: u64 = 64 * 1024 * 1024;

/// Whether the `/proc/net/unix` read from `table` lists socket `inode` as a
/// connected stream socket that is not listening. The table is read a row
/// at a time, never whole: a row longer than any the kernel writes is
/// passed over, and a table longer than [`MAX_SOCKET_TABLE`] is read only
/// that far: a socket listed within it is still found, and one listed only
/// past it counts as not found. A path is a socket's
/// name in whatever bytes it was bound with, so one that is not UTF-8, in
/// any row, leaves the other rows readable. The header row has no number
/// in its `Inode` column, so it is never taken for a socket's.
fn lists_connected_stream(table: impl std::io::BufRead, inode: u64) -> bool {
    let mut table = table.take(MAX_SOCKET_TABLE);
    let mut row = Vec::new();
    loop {
        row.clear();
        match (&mut table)
            .take(MAX_SOCKET_ROW + 1)
            .read_until(b'\n', &mut row)
        {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        if row.last() != Some(&b'\n') {
            if row.len() as u64 > MAX_SOCKET_ROW {
                // Too long to be a row: the rest of it is read past, not kept.
                if table.skip_until(b'\n').is_err() {
                    return false;
                }
                continue;
            }
            // A row cut off by the table's cap could end in another inode's
            // digits; only the table's own last row may end unterminated.
            if table.limit() == 0 {
                return false;
            }
        }
        if connected_stream(&row, inode) {
            return true;
        }
    }
}

/// Whether `row`, of `/proc/net/unix`, is socket `inode`'s as a connected
/// stream socket that is not listening (`Flags`, `Type` and `St` in hex:
/// `__SO_ACCEPTCON` 0x10000, `SOCK_STREAM` 1, `SS_CONNECTED` 3). Only the
/// numeric columns before the path are read.
fn connected_stream(row: &[u8], inode: u64) -> bool {
    // `Num`, `RefCount`, `Protocol`, `Flags`, `Type`, `St`, `Inode`.
    let mut fields = [""; 7];
    let mut columns = row.split(u8::is_ascii_whitespace).filter(|c| !c.is_empty());
    for field in &mut fields {
        match columns.next().map(std::str::from_utf8) {
            Some(Ok(column)) => *field = column,
            _ => return false,
        }
    }
    let [_, _, _, flags, kind, state, number] = fields;
    let hex = |field: &str| u32::from_str_radix(field, 16).ok();
    number.parse::<u64>().ok() == Some(inode)
        && hex(flags).is_some_and(|flags| flags & 0x1_0000 == 0)
        && hex(kind) == Some(1)
        && hex(state) == Some(3)
}

#[cfg(test)]
mod tests {
    /// An X server that takes the connection and never sends its setup
    /// reply does not answer once the check's time is up: the check must
    /// not hold the app before its first window (x11rb waits for that reply
    /// without a limit). The server is a TCP listener that never accepts,
    /// as display `127.0.0.1:<port - 6000>`: x11rb 0.13 takes a display
    /// naming a socket's path to mean `/tmp/.X11-unix/X0`, which may be a
    /// real X server. The test waits for the check on a thread of its own,
    /// with a deadline of its own, so a check that waits without end fails
    /// it, and the listener is closed.
    #[test]
    fn a_silent_x_server_does_not_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listening socket");
        let port = listener.local_addr().expect("its address").port();
        let display = port.checked_sub(6000).expect("a port from 6000 up");
        let display = format!("127.0.0.1:{display}");
        let started = std::time::Instant::now();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(super::x_server_answers(Some(display)));
        });
        let answered = receiver
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the check returns within its time");
        assert!(!answered);
        assert!(started.elapsed() >= super::ANSWER_TIMEOUT, "it was asked");
    }

    /// A `WAYLAND_SOCKET` counts only when it names a connected stream
    /// socket of this process: with anything else (a listening socket, a
    /// datagram one, a file, a malformed value) winit fails before opening
    /// a window, so the X11 backend is kept.
    #[test]
    fn a_wayland_socket_counts_only_when_it_names_an_open_socket() {
        use std::os::fd::AsRawFd as _;
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let file = tempfile::tempfile().expect("a file");
        let directory = tempfile::tempdir().expect("a directory");
        let listening = std::os::unix::net::UnixListener::bind(directory.path().join("socket"))
            .expect("a listening socket");
        let (datagram, _other) = std::os::unix::net::UnixDatagram::pair().expect("a datagram pair");
        let named = |fd: i32| super::names_a_socket(std::ffi::OsStr::new(&fd.to_string()));
        assert!(named(socket.as_raw_fd()));
        assert!(
            !named(listening.as_raw_fd()),
            "a listening socket is not a connection"
        );
        assert!(!named(datagram.as_raw_fd()));
        assert!(!named(file.as_raw_fd()));
        assert!(!super::names_a_socket(std::ffi::OsStr::new("invalid")));
        assert!(!super::names_a_socket(std::ffi::OsStr::new("999999")));
    }

    /// The socket table is read as bytes, a row at a time: a path that is
    /// not UTF-8 in another socket's row, and a row longer than the
    /// kernel's (passed over, not believed), leave the rows after them
    /// readable.
    #[test]
    fn the_socket_table_is_read_past_rows_it_cannot_use() {
        let mut table = b"Num       RefCount Protocol Flags    Type St Inode Path\n".to_vec();
        table.extend_from_slice(
            b"0000000000000000: 00000002 00000000 00010000 0001 01 4100 /tmp/\xff\xfe\n",
        );
        let path = "x".repeat(2 * super::MAX_SOCKET_ROW as usize);
        table.extend_from_slice(
            format!("0000000000000000: 00000003 00000000 00000000 0001 03 4200 /{path}\n")
                .as_bytes(),
        );
        table.extend_from_slice(b"0000000000000000: 00000003 00000000 00000000 0001 03 4300\n");
        let found = |inode| super::lists_connected_stream(&table[..], inode);
        assert!(found(4300));
        assert!(!found(4100), "a listening socket is not a connection");
        assert!(!found(4200), "a row longer than the kernel's is not one");
        assert!(!found(4400));
    }
}
