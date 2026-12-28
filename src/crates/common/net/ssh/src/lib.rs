#![no_std]
#![forbid(unsafe_code)]

//! An SSH server: the protocol, and nothing of the machine it runs on.
//!
//! What the machine gives -- the TCP connection, the random pool, the
//! clock, the shell, which keys may log in, and the ChaCha20 and Poly1305
//! the cipher is made of -- comes in through three traits, `Link`, `Shell`
//! and `Primitives`, and the sshd module (src/crates/modules/net/sshd) is
//! what implements them. What is here is RFC 4253, 4252 and 4254 cut down to one
//! algorithm of each kind, the ones every OpenSSH of the last ten years
//! offers first or nearly:
//!
//! - key exchange: curve25519-sha256 (RFC 8731), and OpenSSH's strict key
//!   exchange, the fix for the Terrapin prefix truncation;
//! - host key and user keys: ssh-ed25519 (RFC 8709);
//! - cipher: chacha20-poly1305@openssh.com, an AEAD -- so no MAC;
//! - no compression.
//!
//! A connection runs from end to end in one call to `serve`, on the caller's
//! task: the version exchange, the key exchange, public key authentication,
//! then one session channel -- a shell behind a line editor, a single
//! command, or a subsystem the shell has (`Subsystem`: SFTP, the sftp
//! crate's) -- until either side closes it. Rekeying is the client's to
//! start, and is followed wherever it comes, command output included.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;

mod cipher;
mod connection;
pub mod keys;
/// Public for the net fuzzer, which holds the editor to a model of its own
pub mod terminal;
mod transport;
pub mod wire;

use core::fmt;

pub use cipher::Primitives;
pub use connection::serve;
pub use keys::{AuthorizedKey, HostKey, PublicKey};

/// What a receive got.
pub enum Recv {
    /// This many bytes, at the front of the buffer.
    Data(usize),
    /// Nothing, before the wait ran out.
    Timeout,
    /// The connection is closed, or gone.
    Closed,
}

/// The connection underneath a session, and what else the session needs of
/// the machine.
pub trait Link {
    /// Bytes that have arrived, into `buf`, waiting `timeout_ms` at most for
    /// the first of them.
    fn recv(&mut self, buf: &mut [u8], timeout_ms: u64) -> Recv;
    /// Sends the whole of `data`: false once the connection is gone -- or
    /// the server is stopping while the peer takes nothing.
    fn send(&mut self, data: &[u8]) -> bool;
    /// Milliseconds on a clock that only goes forward.
    fn now_ms(&self) -> u64;
    /// Whether the server is stopping: the session ends at its next wait.
    fn stopping(&self) -> bool;
    /// Fills `buf` from the machine's random pool; false when there is
    /// nothing to be had from it.
    fn random(&mut self, buf: &mut [u8]) -> bool;
    /// The session is to carry files -- its channel given over to a
    /// subsystem, SFTP -- and its connection may be given what that runs at
    /// and a session typing at a shell, or a stranger knocking on the port,
    /// is not: bigger buffers. Called once, as the subsystem starts; the
    /// default gives nothing.
    fn bulk(&mut self) {}
}

/// Who may log in, and what a session does once someone has.
pub trait Shell {
    /// Whether `key` may log in as `user`.
    fn authorized(&mut self, user: &str, key: &PublicKey) -> bool;
    /// `user` has logged in, with `key`.
    fn logged_in(&mut self, _user: &str, _key: &PublicKey) {}
    /// Runs one command line, what it prints going to `io` as it prints it,
    /// and what the client types while it runs there for it to read. `exit`
    /// and `logout` never get here: the session ends on those.
    fn run(&mut self, line: &str, io: &mut dyn Io);
    /// The subsystem called `name` -- "sftp" -- for the session's channel
    /// to be given over to; None for one the server does not have, which
    /// the client is told it is refused. The default has none.
    fn subsystem(&mut self, _name: &str) -> Option<Box<dyn Subsystem>> {
        None
    }
}

/// A subsystem a session's channel is given over to (RFC 4254 6.5): what
/// the client sends goes to it as it comes, and what it answers goes back,
/// bytes the session does not look into -- no line editor, no CR LF. It runs
/// on the session's task, a message at a time, its answer out on the channel
/// before the next is looked at.
pub trait Subsystem {
    /// Takes the first whole message at the front of `input`, its answer
    /// appended to `out`: how many bytes of `input` it took -- 0 while what
    /// is there is no whole message yet. Err ends the connection, the
    /// client told it broke the subsystem's protocol and how: a stream that
    /// cannot be read on from.
    fn input(&mut self, input: &[u8], out: &mut Vec<u8>) -> core::result::Result<usize, &'static str>;
    /// What the client may send that the session has not taken in yet --
    /// the channel's window from the subsystem's start -- as the most the
    /// subsystem would have, and the least it works with: the session gives
    /// the most it has room for, held in one allocation, halving it down to
    /// the least. The least is at least twice the longest message the
    /// subsystem takes, and a packet more, so that a whole one always has
    /// room beside what is waiting.
    fn window(&self) -> (u32, u32);
}

/// What a command a session runs has of the session, for as long as it runs.
pub trait Io {
    /// Display a candidate host fingerprint without logging in.
    fn probe(&mut self, _link: &mut dyn Link) -> Result<alloc::string::String> {
        Err(Error::Protocol("host key probe unavailable"))
    }

    /// Run one command over a second SSH connection. Only the session
    /// that received an agent request can authenticate it.
    fn exec(&mut self, _link: &mut dyn Link, _pin: &str, _user: &str, _command: &str) -> Result<(u32, Vec<u8>)> {
        Err(Error::Protocol("connect with ssh -A first"))
    }
    fn forwarded(&self) -> bool {
        false
    }
    /// Report failure to the caller of an exec channel.
    fn set_status(&mut self, _status: u32) {}

    /// Output, on the channel as it comes -- line ends made CR LF for a
    /// terminal.
    fn write(&mut self, data: &[u8]);
    /// Diagnostics use SSH extended data on a channel without a PTY.
    fn write_error(&mut self, data: &[u8]) { self.write(data); }
    /// What the client has typed since the command began, or since the last
    /// read, up to `buf.len()` bytes -- waiting up to `timeout_ms` for some
    /// when there is none yet. Raw: with a terminal, the keys as they were
    /// pressed; and what a command does not read is the line editor's once
    /// it returns. `Some(0)` when the time passed with nothing; `None` when
    /// nothing more will come: the channel's EOF or close, or the session
    /// failing -- which the session then ends on.
    fn read(&mut self, buf: &mut [u8], timeout_ms: u64) -> Option<usize>;
    /// Tends the session for up to `timeout_ms`, for a command that runs on
    /// with nothing to write or read meanwhile: what the client sends is
    /// handled as it comes -- a keepalive answered, a window taken, typing
    /// kept for the command's next read or the line editor after it -- and
    /// a client gone quiet is asked whether it is still there, as between
    /// commands. A client asks too (`ServerAliveInterval`), and hangs up on
    /// a server that does not answer. False once the session is over: the
    /// channel closed, the client gone, the session failing -- which it
    /// then ends on.
    fn idle(&mut self, timeout_ms: u64) -> bool;
    /// The client's terminal, for a command that draws on it: `None` when
    /// the session asked for none (`ssh host cmd`, without `-t`). Its size
    /// is what the client said last -- in its pty-req, then each
    /// window-change, as it is taken in by `read` and `idle` -- 0 where it
    /// said nothing.
    fn terminal(&self) -> Option<Terminal> {
        None
    }
}

/// A client's terminal, as it last said.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Terminal {
    pub cols: u32,
    pub rows: u32,
    /// How many times it has said its size changed: a terminal made smaller
    /// and then as large again between two looks has lost what was on its
    /// screen, which the size alone does not show.
    pub changes: u32,
}

/// How a server behaves: the same for all its sessions.
pub struct Config<'a> {
    /// The software part of the version line, what follows "SSH-2.0-".
    pub software: &'a str,
    /// What a shell session is greeted with, before its first prompt.
    pub banner: &'a str,
    /// The shell's prompt.
    pub prompt: &'a str,
    /// From the connection to a login, at most: past this it is dropped.
    pub login_grace_ms: u64,
    /// Failed authentication attempts a connection gets.
    pub max_auth_tries: u32,
    /// Quiet this long, and the client is asked whether it is still there;
    pub keepalive_ms: u64,
    /// this many questions unanswered, and it is dropped.
    pub keepalive_max: u32,
    /// ChaCha20 and Poly1305, as the machine has them.
    pub primitives: &'a dyn Primitives,
}

/// Why a session ended, other than by its channel closing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The connection closed, or failed, under the session.
    Closed,
    /// The client said it was leaving (SSH_MSG_DISCONNECT).
    Disconnected,
    /// The server is stopping.
    Stopped,
    /// A wait that ran out: what for.
    Timeout(&'static str),
    /// A packet whose tag did not check out.
    Mac,
    /// Nothing the client offered, of this kind, is something the server
    /// does.
    NoAlgorithm(&'static str),
    /// The client broke the protocol: how.
    Protocol(&'static str),
    /// Too many failed authentication attempts.
    AuthFailed,
    /// The random pool gave nothing.
    NoRandom,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Closed => f.write_str("the connection closed"),
            Error::Disconnected => f.write_str("the client disconnected"),
            Error::Stopped => f.write_str("the server is stopping"),
            Error::Timeout(what) => write!(f, "timed out waiting for {}", what),
            Error::Mac => f.write_str("a packet failed its integrity check"),
            Error::NoAlgorithm(what) => write!(f, "no {} in common with the client", what),
            Error::Protocol(what) => write!(f, "protocol error: {}", what),
            Error::AuthFailed => f.write_str("too many failed authentication attempts"),
            Error::NoRandom => f.write_str("nothing from the random pool"),
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;
