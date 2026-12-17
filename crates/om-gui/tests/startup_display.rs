//! The `om-gui` program's choice of display at startup (`windowing`), run
//! as a program of its own: which descriptors it has open then, and what it
//! sends on them, are the program's.
#![cfg(target_os = "linux")]

use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A `WAYLAND_SOCKET` naming a descriptor that is not open, and an X server
/// that takes the connection and never answers: the program ends by itself
/// once the X check's time is up, and the X server gets the connection's
/// setup request and nothing else. The X check's connection, left behind
/// when the check timed out, once had the named number, and winit took it
/// for its Wayland connection: the program sent Wayland requests to the X
/// server and waited for their answer without end. The error is
/// `om_gui::native_options`', which the program returns before building
/// its event loop.
#[test]
fn a_closed_wayland_socket_and_a_silent_x_server_end_the_program() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listening socket");
    let port = listener.local_addr().expect("its address").port();
    let display = port.checked_sub(6000).expect("a port from 6000 up");
    let home = tempfile::tempdir().expect("a home directory");
    // The shell closes descriptor 3 in case this process passes it on; with
    // 0 to 2 open, 3 is the number the program's next descriptor gets.
    let mut program = Command::new("/bin/sh")
        .args([
            "-c",
            r#"exec 3>&- && exec "$0""#,
            env!("CARGO_BIN_EXE_om-gui"),
        ])
        .env_clear()
        .env("WAYLAND_SOCKET", "3")
        .env("DISPLAY", format!("127.0.0.1:{display}"))
        .env("OPENMAKER_PROVIDER", "mock")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", home.path())
        // The `web-viewer` build's DRI3 check would wait for the X server
        // first, without end (#2480).
        .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("om-gui starts");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = program.try_wait().expect("its status") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = program.kill();
            let _ = program.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut errors = String::new();
    if let Some(mut stderr) = program.stderr.take() {
        let _ = stderr.read_to_string(&mut errors);
    }
    // The program is gone, and its connection with it: what it sent is read
    // up to the end.
    listener
        .set_nonblocking(true)
        .expect("a nonblocking listener");
    let sent = listener.accept().ok().map(|(mut connection, _)| {
        connection
            .set_nonblocking(false)
            .expect("a blocking connection");
        let _ = connection.set_read_timeout(Some(Duration::from_secs(5)));
        let mut sent = Vec::new();
        let _ = connection.read_to_end(&mut sent);
        sent
    });
    let status = status.unwrap_or_else(|| {
        panic!(
            "om-gui still ran after 30 s, having sent the X server {sent:?}; its errors: {errors}"
        )
    });
    // The X server is asked before the program gives up: this needs the
    // libraries winit's X11 backend opens, as the GUI tests do.
    let sent = sent.unwrap_or_else(|| panic!("om-gui did not connect to the X server: {errors}"));
    assert!(
        sent.len() >= 12,
        "the X server gets a whole setup request: {sent:?}"
    );
    assert_eq!(
        sent.len(),
        setup_request_length(&sent),
        "the X server gets the setup request only, no Wayland message: {sent:?}"
    );
    assert_eq!(status.code(), Some(1), "{errors}");
    assert!(
        errors.contains("WAYLAND_SOCKET names descriptor 3, which is not open"),
        "{errors}"
    );
}

/// The length of the X connection setup request `bytes` starts with: 12
/// bytes, then the authorization's name and data, each padded to 4 bytes,
/// their lengths in the byte order the first byte names (X11 protocol,
/// "Connection Setup"). `bytes` has at least the first 12.
fn setup_request_length(bytes: &[u8]) -> usize {
    let length = |at: usize| {
        let pair = [bytes[at], bytes[at + 1]];
        usize::from(if bytes[0] == b'l' {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        })
    };
    12 + length(6).div_ceil(4) * 4 + length(8).div_ceil(4) * 4
}
