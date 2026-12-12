// Copyright (C) 2026 Jörg Schröder
// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent debug logging — every trace line goes to stderr AND
//! to `~/.local/state/odin/odin.log`, so a crash or a
//! timeout-kill can never eat the last diagnostics. Debugging is a
//! first-class contract: errors must be localizable without guessing.
//!
//! The compositor's event loop is a single thread that must never
//! wait on a disk. Every record is therefore formatted on the
//! calling thread, handed to a dedicated writer thread through a
//! bounded queue, and written + `fdatasync`ed there in batches.
//! A full queue drops the record (and counts it) instead of
//! blocking: losing a log line is always better than freezing the
//! desktop behind a filesystem journal commit. Durability is kept
//! where it matters — the writer thread syncs independently of the
//! main thread, so a main thread wedged in a hanging ioctl still
//! has its last markers pushed to the platter.

use std::fs::{self, File};
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::OnceLock;
use std::time::Duration;
use tracing_subscriber::fmt::MakeWriter;

/// Queue depth in records — generous enough to ride out a
/// multi-second journal stall at normal log rates.
const QUEUE_DEPTH: usize = 16_384;
/// Upper bound on records coalesced into one write + sync.
const MAX_BATCH: usize = 4_096;
/// How long `flush` waits for the writer before giving up.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

/// Writer-thread inbox message.
enum Msg {
    /// One fully formatted log record.
    Record(Vec<u8>),
    /// Everything queued before this message is on disk when the
    /// ack fires.
    Flush(SyncSender<()>),
}

/// Producer end of the queue, set once by `init`.
static TX: OnceLock<SyncSender<Msg>> = OnceLock::new();
/// Records discarded because the queue was full.
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// One record under construction — collects the formatter's
/// writes and enqueues the whole record when dropped.
struct Record {
    buf: Vec<u8>,
}
impl Write for Record {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Drop for Record {
    fn drop(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let Some(tx) = TX.get() else {
            // Before init (cannot happen in practice) — stderr only.
            let _ = io::stderr().write_all(&self.buf);
            return;
        };
        match tx.try_send(Msg::Record(std::mem::take(&mut self.buf))) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// `MakeWriter` producing one `Record` per event.
struct MakeRecord;
impl<'a> MakeWriter<'a> for MakeRecord {
    type Writer = Record;
    fn make_writer(&'a self) -> Self::Writer {
        Record { buf: Vec::new() }
    }
}

/// Writer thread body: drain the queue in batches, write each batch
/// to stderr and the log file, then sync the file once per batch.
fn writer_loop(rx: Receiver<Msg>, mut file: File) {
    let mut stderr = io::stderr();
    let mut out: Vec<u8> = Vec::new();
    let mut acks: Vec<SyncSender<()>> = Vec::new();
    while let Ok(first) = rx.recv() {
        out.clear();
        acks.clear();
        let take = |m: Msg, out: &mut Vec<u8>, acks: &mut Vec<SyncSender<()>>| match m {
            Msg::Record(r) => out.extend_from_slice(&r),
            Msg::Flush(ack) => acks.push(ack),
        };
        take(first, &mut out, &mut acks);
        for _ in 0..MAX_BATCH {
            match rx.try_recv() {
                Ok(m) => take(m, &mut out, &mut acks),
                Err(_) => break,
            }
        }
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let _ = writeln!(out, "log: {dropped} records dropped — writer fell behind");
        }
        if !out.is_empty() {
            let _ = stderr.write_all(&out);
            let _ = file.write_all(&out);
            // A GPU wedge + hard reset eats dirty page-cache lines —
            // every marker written before a hanging ioctl must hit
            // the platter. The sync happens here, off the event loop.
            let _ = file.sync_data();
        }
        for ack in &acks {
            let _ = ack.send(());
        }
    }
}

/// Block until every record queued so far is written and synced,
/// bounded by `FLUSH_TIMEOUT`. Call before `process::exit` and at
/// the end of `main` — the writer thread dies with the process.
pub fn flush() {
    let Some(tx) = TX.get() else { return };
    let (ack_tx, ack_rx) = sync_channel(1);
    let deadline = std::time::Instant::now() + FLUSH_TIMEOUT;
    let mut msg = Msg::Flush(ack_tx);
    loop {
        match tx.try_send(msg) {
            Ok(()) => break,
            Err(TrySendError::Full(m)) if std::time::Instant::now() < deadline => {
                msg = m;
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return,
        }
    }
    let _ = ack_rx.recv_timeout(FLUSH_TIMEOUT);
}

/// Install the global subscriber. Returns the log path so the
/// caller can print it at startup.
pub fn init() -> std::path::PathBuf {
    let dir = dirs_state();
    fs::create_dir_all(&dir).ok();
    let path = dir.join("odin.log");
    let file = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .expect("cannot open odin.log");
    let (tx, rx) = sync_channel(QUEUE_DEPTH);
    std::thread::Builder::new()
        .name("odin-log".into())
        .spawn(move || writer_loop(rx, file))
        .expect("cannot spawn log writer");
    let _ = TX.set(tx);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "odin=info".into()),
        )
        .with_writer(MakeRecord)
        .init();
    path
}

/// XDG state dir for the compositor — matches the old project's
/// layout so tools know where to look.
fn dirs_state() -> std::path::PathBuf {
    // Empty-but-set vars are as bad as unset — filter both.
    let xdg = std::env::var("XDG_STATE_HOME").unwrap_or_default();
    let base = if !xdg.is_empty() {
        std::path::PathBuf::from(xdg)
    } else {
        std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".local/state")
    };
    base.join("odin")
}
