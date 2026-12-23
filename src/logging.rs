//! Writes the log on its own thread, so a terminal or pipe which nobody reads from can't hold up the bot. If it's gone
//! or can't keep up, lines are lost instead.

use std::io::{self, IsTerminal, Write};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use tracing_subscriber::EnvFilter;

const MAX_WAITING: usize = 1024;
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

enum Message {
    Line(Vec<u8>),
    /// Replies once everything before it was written
    Flush(SyncSender<()>),
}

#[derive(Clone)]
struct Writer(SyncSender<Message>);

impl Write for Writer {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let _ = self.0.try_send(Message::Line(line.to_vec()));
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Waits for the log to be written when dropped, but not for long.
pub struct Guard(SyncSender<Message>);

impl Drop for Guard {
    fn drop(&mut self) {
        let deadline = Instant::now() + FLUSH_TIMEOUT;
        let (sender, flushed) = sync_channel(1);
        while let Err(TrySendError::Full(_)) = self.0.try_send(Message::Flush(sender.clone())) {
            if Instant::now() >= deadline {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = flushed.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

pub fn init() -> Guard {
    let (sender, receiver) = sync_channel(MAX_WAITING);
    thread::spawn(move || write(io::stderr(), &receiver));
    let writer = Writer(sender.clone());
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_ansi(io::stderr().is_terminal())
        .with_writer(move || writer.clone())
        .init();
    Guard(sender)
}

fn write(mut output: impl Write, messages: &Receiver<Message>) {
    for message in messages {
        match message {
            // There's nowhere to report errors to
            Message::Line(line) => _ = output.write_all(&line),
            Message::Flush(done) => _ = done.try_send(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_output_neither_blocks_nor_fails() {
        let (reader, output) = io::pipe().unwrap();
        let (sender, receiver) = sync_channel(MAX_WAITING);
        let thread = thread::spawn(move || write(output, &receiver));
        let start = Instant::now();
        let mut writer = Writer(sender.clone());
        for _ in 0..MAX_WAITING * 2 {
            writer.write_all(&[b'x'; 1000]).unwrap();
        }
        drop(Guard(sender));
        assert!(start.elapsed() < FLUSH_TIMEOUT * 2);

        // Neither does one which is gone
        drop(reader);
        writer.write_all(b"x").unwrap();
        drop(writer);
        thread.join().unwrap();
    }
}
