//! The idle limit (`ConnectionLimits::idle`, network-protocol.md 6.2) on a
//! clock the test moves. The connection serves a client played from a
//! script: each Tickle arrives at its time on that clock, a read that finds
//! nothing takes one read poll, as on the server's sockets, and the server
//! may take a while to answer or to look at the clock again. Nothing waits
//! for real time, so the outcome does not depend on how promptly threads
//! run: end to end, through `om-session`'s keepalive, the same checks
//! failed on a busy machine whenever a Tickle went out late.
//!
//! The client never sends Connect: without a session the limit is the
//! shorter of `idle` and `idle_without_session`, here `idle`, and the
//! silence is counted as with one.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use om_protocol::build_tickle;

use super::*;
use crate::scripts::fixture;

/// The read poll of the server's sockets (`server::CALL_POLL`).
const POLL: Duration = READ_POLL;

/// The connection's idle limit, between two polls' ends, so that a close
/// one poll late shows.
const LIMIT: Duration = Duration::from_millis(650);

/// One Tickle of the client's.
#[derive(Clone, Copy, Default)]
struct Tickle {
    /// When it arrives: this long after the server's last reply (or after
    /// the connection starts).
    after: Duration,
    /// How long the server takes to answer it.
    answering: Duration,
    /// How long the server's thread waits to run again after the first
    /// read that finds nothing while this Tickle is still to come.
    stall: Duration,
}

/// The client's side of the connection, on the test's clock.
struct Client {
    clock: Rc<Cell<Instant>>,
    /// Its Tickles still to come, in order.
    tickles: VecDeque<Tickle>,
    /// It closes its side this long after the server's last reply, unless
    /// the server closes first.
    leaves: Duration,
    /// When the server last replied.
    replied: Instant,
    /// What is left of the message being read.
    unread: Vec<u8>,
    /// How long answering the message just read takes.
    answering: Duration,
    next_request_id: u32,
    start: Instant,
    /// What the server wrote, each message's type with when it was
    /// written, from the start.
    written: Vec<(Duration, MsgType)>,
}

impl Client {
    fn new(tickles: &[Tickle], leaves: Duration) -> Client {
        let start = Instant::now();
        Client {
            clock: Rc::new(Cell::new(start)),
            tickles: tickles.iter().copied().collect(),
            leaves,
            replied: start,
            unread: Vec::new(),
            answering: Duration::ZERO,
            next_request_id: 2,
            start,
            written: Vec::new(),
        }
    }

    /// Serve the client until either side closes; what the server wrote.
    fn served(mut self) -> Vec<(Duration, MsgType)> {
        let file = fixture::TempFile::new("idle-limit", &[], true);
        let shared = crate::scripts::tests::shared(&file);
        let connection = Connection::new(shared, ([127, 0, 0, 1], 1).into(), Arc::default());
        let limits = ConnectionLimits {
            idle: Some(LIMIT),
            ..ConnectionLimits::DEFAULT
        };
        let clock = Rc::clone(&self.clock);
        connection.serve_timed(&mut self, &limits, move || clock.get());
        self.written
    }
}

impl Read for Client {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.unread.is_empty() {
            let now = self.clock.get();
            let next = self.tickles.front().map_or(self.leaves, |t| t.after);
            let due = self.replied + next;
            if due > now + POLL {
                // Nothing comes while the read waits: it gives up after the
                // poll, and the thread may wait to run again.
                let stall = self
                    .tickles
                    .front_mut()
                    .map_or(Duration::ZERO, |t| std::mem::take(&mut t.stall));
                self.clock.set(now + POLL + stall);
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.clock.set(now.max(due));
            let Some(tickle) = self.tickles.pop_front() else {
                return Ok(0);
            };
            self.answering = tickle.answering;
            self.unread = build_tickle(self.next_request_id, 1, b"", &[]);
            self.next_request_id += 2;
        }
        let n = buf.len().min(self.unread.len());
        buf[..n].copy_from_slice(&self.unread[..n]);
        self.unread.drain(..n);
        Ok(n)
    }
}

impl Write for Client {
    /// Each write is one whole message (`write_all` of it).
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let now = self.clock.get() + std::mem::take(&mut self.answering);
        self.clock.set(now);
        let (header, _) = parse_header(buf).unwrap();
        if header.msg_type == MsgType::Reply {
            self.replied = now;
        }
        self.written.push((now - self.start, header.msg_type));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn each_tickle_starts_the_allowance_again() {
    // Ten Tickles, each half the limit after the last reply, then silence.
    let tickle = Tickle {
        after: LIMIT / 2,
        ..Tickle::default()
    };
    let written = Client::new(&[tickle; 10], Duration::from_secs(60)).served();
    let mut kinds = vec![MsgType::Reply; 10];
    kinds.push(MsgType::CloseConnection);
    let written_kinds: Vec<_> = written.iter().map(|(_, kind)| *kind).collect();
    assert_eq!(written_kinds, kinds, "{written:?}");
    // Closed once the limit has passed since the last reply: at the end of
    // the first read that ends after that.
    let silent = written[10].0 - written[9].0;
    assert!(silent >= LIMIT && silent < LIMIT + POLL, "{silent:?}");
}

#[test]
fn the_time_spent_answering_is_not_silence() {
    // The first Tickle takes three times the limit to answer; the next
    // comes most of the limit after that reply.
    let tickles = [
        Tickle {
            after: POLL,
            answering: LIMIT * 3,
            ..Tickle::default()
        },
        Tickle {
            after: LIMIT * 9 / 10,
            ..Tickle::default()
        },
    ];
    let written = Client::new(&tickles, LIMIT / 2).served();
    assert_eq!(
        written,
        [
            (POLL + LIMIT * 3, MsgType::Reply),
            (POLL + LIMIT * 3 + LIMIT * 9 / 10, MsgType::Reply),
        ]
    );
}

#[test]
fn a_tickle_that_arrives_while_the_server_is_slow_to_look_is_read() {
    // The Tickle arrives half the limit in, while the thread whose read
    // gave up waits twice the limit to run again.
    let tickle = Tickle {
        after: LIMIT / 2,
        stall: LIMIT * 2,
        ..Tickle::default()
    };
    let written = Client::new(&[tickle], LIMIT / 2).served();
    assert_eq!(written, [(POLL + LIMIT * 2, MsgType::Reply)]);
}
