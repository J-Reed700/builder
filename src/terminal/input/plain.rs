//! Lines of the plain interface, read so that Ctrl+C ends the wait for one.
//!
//! Once anything in the process listens for Ctrl+C the system no longer ends
//! the process on it, and a blocked read of stdin goes on. So stdin is read on
//! a thread of its own, and whoever waits for a line waits for the signal too.
use std::{
    io,
    sync::{
        Mutex, OnceLock, PoisonError,
        mpsc::{Receiver, Sender, channel},
    },
};

/// What came of waiting for a line.
#[derive(Debug, PartialEq, Eq)]
pub enum PlainLine {
    /// The line, with its line break.
    Text(String),
    /// The end of the input.
    End,
    /// Ctrl+C. The read goes on: the next line typed is for the next caller.
    Interrupted,
}

enum Event {
    Read(io::Result<PlainLine>),
    Interrupted,
}

struct Reader {
    requests: Sender<()>,
    events: Receiver<Event>,
    /// A read that an interrupt left unanswered.
    reading: bool,
}

static READER: OnceLock<Mutex<Reader>> = OnceLock::new();

/// Wait for a line on stdin or for Ctrl+C, whichever comes first.
pub fn read_line() -> io::Result<PlainLine> {
    READER
        .get_or_init(|| Mutex::new(Reader::start()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .line()
}

impl Reader {
    fn start() -> Self {
        let (requests, requested) = channel();
        let (sender, events) = channel();
        let interrupts = sender.clone();
        std::thread::spawn(move || {
            while requested.recv().is_ok() {
                let mut text = String::new();
                let read = io::stdin().read_line(&mut text).map(|read| match read {
                    0 => PlainLine::End,
                    _ => PlainLine::Text(text),
                });
                if sender.send(Event::Read(read)).is_err() {
                    return;
                }
            }
        });
        // A runtime of its own: the caller may be blocking the program's.
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else { return };
            runtime.block_on(async {
                while tokio::signal::ctrl_c().await.is_ok() {
                    if interrupts.send(Event::Interrupted).is_err() {
                        return;
                    }
                }
            });
        });
        Self {
            requests,
            events,
            reading: false,
        }
    }

    fn line(&mut self) -> io::Result<PlainLine> {
        let closed = || io::Error::other("The reader of the terminal stopped");
        // A Ctrl+C from before this wait was for what ran then. A line from
        // before it was typed ahead and is kept.
        while let Ok(event) = self.events.try_recv() {
            if let Event::Read(line) = event {
                self.reading = false;
                return line;
            }
        }
        if !self.reading {
            self.requests.send(()).map_err(|_| closed())?;
            self.reading = true;
        }
        match self.events.recv().map_err(|_| closed())? {
            Event::Read(line) => {
                self.reading = false;
                line
            }
            Event::Interrupted => Ok(PlainLine::Interrupted),
        }
    }
}
