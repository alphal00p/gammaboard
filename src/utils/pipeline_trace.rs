//! Opt-in benchmark spans. No database writes; bounded, nonblocking file transport.
//! Set GAMMABOARD_PIPELINE_TRACE_DIR before starting the private instance.
use serde::Serialize;
use std::io::{BufWriter, Write};
use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::Duration;

#[derive(Serialize)]
struct Event {
    name: &'static str,
    task: i64,
    id: i64,
    samples: usize,
    start_ns: u64,
    duration_ns: u64,
}
struct Sink {
    sender: mpsc::SyncSender<Event>,
    dropped: &'static AtomicU64,
}
static SINK: OnceLock<Option<Sink>> = OnceLock::new();

fn now() -> u64 {
    // CLOCK_MONOTONIC is shared across processes on this host, unaffected by NTP.
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid writable timespec pointer and supported POSIX clock.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}
fn sink() -> Option<&'static Sink> {
    SINK.get_or_init(|| {
        let directory = std::env::var_os("GAMMABOARD_PIPELINE_TRACE_DIR")?;
        let directory = std::path::PathBuf::from(directory);
        let create = || -> std::io::Result<_> {
            std::fs::create_dir_all(&directory)?;
            std::fs::File::create(directory.join(format!("{}.jsonl", std::process::id())))
        };
        let file = match create() {
            Ok(file) => file,
            Err(error) => {
                eprintln!("pipeline trace unavailable: {error}");
                return None;
            }
        };
        let (sender, receiver) = mpsc::sync_channel::<Event>(8192);
        let dropped: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(0)));
        std::thread::Builder::new()
            .name("pipeline-trace".into())
            .spawn(move || {
                let mut file = BufWriter::with_capacity(256 * 1024, file);
                let mut flushed = std::time::Instant::now();
                loop {
                    match receiver.recv_timeout(Duration::from_millis(100)) {
                        Ok(event) => {
                            if serde_json::to_writer(&mut file, &event).is_err()
                                || file.write_all(b"\n").is_err()
                            {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if flushed.elapsed() >= Duration::from_millis(100) {
                        let lost = dropped.swap(0, Ordering::Relaxed);
                        if lost > 0 {
                            let _ = writeln!(file, "{{\"dropped\":{lost}}}");
                        }
                        if file.flush().is_err() {
                            break;
                        }
                        flushed = std::time::Instant::now();
                    }
                }
                let _ = file.flush();
            })
            .ok()?;
        Some(Sink { sender, dropped })
    })
    .as_ref()
}

pub struct Span(Option<Event>);
impl Span {
    pub fn new(name: &'static str, task: i64, id: i64, samples: usize) -> Self {
        Self(sink().map(|_| Event {
            name,
            task,
            id,
            samples,
            start_ns: now(),
            duration_ns: 0,
        }))
    }
    pub fn samples(&mut self, samples: usize) {
        if let Some(e) = &mut self.0 {
            e.samples = samples;
        }
    }
}
impl Drop for Span {
    fn drop(&mut self) {
        if let Some(mut event) = self.0.take() {
            event.duration_ns = now().saturating_sub(event.start_ns);
            if let Some(sink) = sink()
                && sink.sender.try_send(event).is_err()
            {
                sink.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
pub fn event(name: &'static str, task: i64, id: i64, samples: usize) {
    drop(Span::new(name, task, id, samples));
}
