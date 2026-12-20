//! Archipelago Cog Swap (`acs`): host-to-client P2P sync for Archipelago `.apworld`s & patch files,
//! plus host-supervised `MultiServer` lifecycle and `/cog-swap` mid-seed rebalancing.
pub mod ap_env;
pub mod config;
pub mod deploy;
pub mod desktop;
pub mod engine;
pub mod files;
pub mod hash;
pub mod host;
pub mod managed;
pub mod pack;
pub mod peer;
pub mod play;
pub mod server;
pub mod session;
pub mod store;
pub mod sync;
pub mod uploads;

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};

pub type Result<T> = std::result::Result<T, Error>;

/// Structured error with stable machine code and human-readable message.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Error {
    pub code: String,
    pub message: String,
}

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::new(
            if e.raw_os_error() == Some(28) {
                "disk_full"
            } else {
                "io_error"
            },
            e.to_string(),
        )
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::new("invalid_json", e.to_string())
    }
}

pub static CANCELLED: AtomicBool = AtomicBool::new(false);

pub fn check_cancel() -> Result<()> {
    if CANCELLED.load(Ordering::Relaxed) {
        return Err(Error::new(
            "cancelled",
            "Cancelled; finished downloads are kept.",
        ));
    }
    Ok(())
}

/// `--json`: emit progress as JSON lines on stderr and final result on stdout.
pub static JSON: AtomicBool = AtomicBool::new(false);

type Sink = Box<dyn Fn(&str) + Send + Sync>;
static SINK: std::sync::OnceLock<Sink> = std::sync::OnceLock::new();

pub fn set_event_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

fn line(text: &str) {
    match SINK.get() {
        Some(sink) => sink(text),
        None => eprintln!("{text}"),
    }
}

pub fn say(state: &str, message: &str, detail: serde_json::Value) {
    if JSON.load(Ordering::Relaxed) {
        eprintln!("{}", serde_json::json!({"state": state, "detail": detail}));
    } else {
        line(message);
    }
}

pub fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.0} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

type ProgressSink = Box<dyn Fn(&str, f32) + Send + Sync>;
static PROGRESS: std::sync::OnceLock<ProgressSink> = std::sync::OnceLock::new();

pub fn set_progress_sink(sink: impl Fn(&str, f32) + Send + Sync + 'static) {
    let _ = PROGRESS.set(Box::new(sink));
}

/// Shared download bandwidth throttle (0 = unlimited).
pub mod throttle {
    use std::sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    };
    use std::time::{Duration, Instant};

    #[derive(Default)]
    pub struct Throttle {
        rate: AtomicU64,
        paid: Mutex<Option<Instant>>,
    }

    const SAVED: Duration = Duration::from_millis(500);

    impl Throttle {
        pub fn set(&self, bytes_per_second: u64) {
            if self.rate.swap(bytes_per_second, Ordering::Relaxed) != bytes_per_second {
                *self.paid.lock().unwrap() = None;
            }
        }
        pub fn rate(&self) -> u64 {
            self.rate.load(Ordering::Relaxed)
        }
        pub fn chunk(&self, max: usize) -> usize {
            match self.rate() {
                0 => max,
                rate => ((rate / 10) as usize).clamp(4096, max.max(4096)).min(max),
            }
        }
        pub fn delay(&self, bytes: usize) -> Duration {
            let rate = self.rate();
            if rate == 0 {
                return Duration::ZERO;
            }
            let now = Instant::now();
            let mut paid = self.paid.lock().unwrap();
            let from = paid.map_or(now, |p| p.max(now.checked_sub(SAVED).unwrap_or(now)));
            let until = from + Duration::from_secs_f64(bytes as f64 / rate as f64);
            *paid = Some(until);
            until.saturating_duration_since(now)
        }
    }

    static GLOBAL: std::sync::OnceLock<std::sync::Arc<Throttle>> = std::sync::OnceLock::new();
    pub fn global() -> std::sync::Arc<Throttle> {
        GLOBAL.get_or_init(Default::default).clone()
    }
    pub fn set(bytes_per_second: u64) {
        global().set(bytes_per_second);
    }
    pub fn chunk(max: usize) -> usize {
        global().chunk(max)
    }
    pub fn delay(bytes: usize) -> Duration {
        global().delay(bytes)
    }
}

/// Progress meter for concurrent transfers.
pub struct Meter {
    label: String,
    total: u64,
    done: std::sync::atomic::AtomicU64,
    start: std::time::Instant,
    last: std::sync::Mutex<std::time::Instant>,
}

impl Meter {
    pub fn new(label: &str, total: u64) -> Self {
        let now = std::time::Instant::now();
        let m = Self {
            label: label.into(),
            total,
            done: 0.into(),
            start: now,
            last: std::sync::Mutex::new(now),
        };
        if let Some(sink) = PROGRESS.get() {
            sink(&m.label, 0.0);
        }
        m
    }
    pub fn add(&self, n: u64) {
        let done = self.done.fetch_add(n, Ordering::Relaxed) + n;
        let every = if PROGRESS.get().is_some() { 200 } else { 3000 };
        let mut last = self.last.lock().unwrap();
        if last.elapsed().as_millis() >= every {
            *last = std::time::Instant::now();
            drop(last);
            self.report(done);
        }
    }
    pub fn finish(&self) {
        if let Some(sink) = PROGRESS.get() {
            sink(&self.label, 1.0);
        }
        let secs = self.start.elapsed().as_secs_f64().max(0.001);
        say(
            "progress",
            &format!(
                "{}: {} done in {:.1}s ({}/s)",
                self.label,
                size(self.total),
                secs,
                size((self.total as f64 / secs) as u64)
            ),
            serde_json::json!({"stage": self.label, "done": self.total}),
        );
    }
    fn report(&self, done: u64) {
        let done = done.min(self.total);
        let part = if self.total == 0 {
            1.0
        } else {
            done as f32 / self.total as f32
        };
        let text = format!(
            "{}: {} of {} ({:.0}%)",
            self.label,
            size(done),
            size(self.total),
            part * 100.0
        );
        if let Some(sink) = PROGRESS.get() {
            sink(&text, part);
            return;
        }
        say(
            "progress",
            &text,
            serde_json::json!({"stage": self.label, "done": done, "total": self.total}),
        );
    }
}
