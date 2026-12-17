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

/// How the app's event loop is built: on winit's X11 backend when the
/// windows do not belong on Wayland and an X server answers, otherwise as
/// winit chooses (Wayland whenever the environment names a Wayland display,
/// which fails when that display does not answer). Without the `web-viewer`
/// feature the windows belong on Wayland when the session's Wayland display
/// answers. With it they belong there only when the pages are painted (the
/// Wayland backend, `web_viewer::composited`): the X11 backend's views are
/// X11 child windows, so its windows go to X11, through XWayland on a
/// Wayland session.
pub(crate) fn event_loop_hook() -> Option<eframe::EventLoopBuilderHook> {
    let wayland = if cfg!(feature = "web-viewer") {
        crate::web_viewer::composited()
    } else {
        session_answers()
    };
    if wayland || !x11_answers() {
        return None;
    }
    Some(Box::new(|builder| {
        use winit::platform::x11::EventLoopBuilderExtX11 as _;
        builder.with_x11();
    }))
}

/// Whether an X server answers (`DISPLAY`) and the libraries winit's X11
/// backend opens are there: without either the windows stay where winit
/// puts them.
fn x11_answers() -> bool {
    x11_libraries() && x11rb::connect(None).is_ok()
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
/// socket (looked at, not taken), and as not answering otherwise, since
/// winit, and any client, tries it before `WAYLAND_DISPLAY`. Whether the
/// peer speaks Wayland is not asked: in safe Rust, talking on an inherited
/// descriptor means owning it, and closing it after would leave winit
/// nothing to connect with.
pub(crate) fn session_answers() -> bool {
    if let Some(socket) = std::env::var_os("WAYLAND_SOCKET").filter(|s| !s.is_empty()) {
        return names_a_socket(&socket);
    }
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|d| !d.is_empty())
        && wayland_client::Connection::connect_to_env().is_ok()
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
