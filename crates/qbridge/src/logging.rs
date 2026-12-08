use crate::config::{LogFileConfig, LogLevel, LogRotation, LoggingConfig};
use serde::Serialize;
use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{self, IsTerminal, Write},
    sync::{Arc, Mutex},
};
use tracing::Dispatch;
use tracing_appender::{
    non_blocking::{NonBlocking, NonBlockingBuilder, WorkerGuard},
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    EnvFilter, Registry,
    fmt::{format::Writer, time::FormatTime},
    layer::SubscriberExt,
    reload,
};

const RECENT_LINES: usize = 500;

#[derive(Clone)]
pub struct Logging {
    output: Arc<Mutex<Output>>,
    settings: Arc<Mutex<Settings>>,
    filter: reload::Handle<EnvFilter, Registry>,
}

#[derive(Default)]
struct Output {
    recent: VecDeque<String>,
    file: Option<NonBlocking>,
}

#[derive(Default)]
struct Settings {
    level: LogLevel,
    file: Option<(LogFileConfig, WorkerGuard)>,
}

#[derive(Serialize)]
pub(crate) struct RecentLogs {
    level: LogLevel,
    lines: Vec<String>,
}

impl Logging {
    pub fn new() -> (Self, Dispatch) {
        let (layer, filter) = reload::Layer::new(level_filter(LogLevel::default()));
        let output = Arc::new(Mutex::new(Output::default()));
        let terminal = io::stdout().is_terminal();
        let console = terminal.then(|| {
            tracing_subscriber::fmt::layer()
                .with_timer(LocalTimestamp)
                .with_ansi(true)
                .with_writer(|| ConsoleWriter)
        });
        let writer = LogWriter {
            output: output.clone(),
            write_stdout: !terminal,
        };
        let subscriber = tracing_subscriber::registry()
            .with(layer)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_timer(LocalTimestamp)
                    .with_ansi(false)
                    .with_writer(move || writer.clone()),
            )
            .with(console);
        let logging = Self {
            output,
            settings: Arc::new(Mutex::new(Settings::default())),
            filter,
        };
        (logging, Dispatch::new(subscriber))
    }

    pub fn configure(&self, config: &LoggingConfig) -> io::Result<()> {
        self.set_level(config.level)?;
        let mut settings = self.settings.lock().unwrap();
        let file_config = config.file.enabled.then_some(&config.file);
        if settings.file.as_ref().map(|(config, _)| config) == file_config {
            return Ok(());
        }
        let (writer, file) = if let Some(config) = file_config {
            let rotation = match config.rotation {
                LogRotation::Hourly => Rotation::HOURLY,
                LogRotation::Daily => Rotation::DAILY,
            };
            let appender = RollingFileAppender::builder()
                .rotation(rotation)
                .filename_prefix("qbridge")
                .filename_suffix("log")
                .max_log_files(config.max_files.get())
                .build(&config.directory)
                .map_err(io::Error::other)?;
            let (writer, guard) = NonBlockingBuilder::default()
                .thread_name("qbridge-log-writer")
                .buffered_lines_limit(4096)
                .finish(appender);
            (Some(writer), Some((config.clone(), guard)))
        } else {
            (None, None)
        };
        self.output.lock().unwrap().file = writer;
        settings.file = file;
        Ok(())
    }

    pub(crate) fn set_level(&self, level: LogLevel) -> io::Result<()> {
        let mut settings = self.settings.lock().unwrap();
        if settings.level == level {
            return Ok(());
        }
        self.filter
            .reload(level_filter(level))
            .map_err(io::Error::other)?;
        settings.level = level;
        Ok(())
    }

    pub(crate) fn recent(&self) -> RecentLogs {
        let level = self.settings.lock().unwrap().level;
        let lines = self.output.lock().unwrap().recent.iter().cloned().collect();
        RecentLogs { level, lines }
    }
}

fn level_filter(level: LogLevel) -> EnvFilter {
    let fallback = match level {
        LogLevel::Off | LogLevel::Error => level.as_str(),
        _ => "warn",
    };
    let level = level.as_str();
    EnvFilter::new(format!("{fallback},qbridge={level},qbridge_qq={level}"))
}

struct LocalTimestamp;

impl FormatTime for LocalTimestamp {
    fn format_time(&self, writer: &mut Writer<'_>) -> std::fmt::Result {
        write!(
            writer,
            "{}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        )
    }
}

#[derive(Clone, Copy)]
struct ConsoleWriter;

impl Write for ConsoleWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let line = String::from_utf8_lossy(bytes);
        let redacted = qbridge_qq::redact::text_cow(&line);
        let out_bytes = match &redacted {
            Cow::Borrowed(_) => bytes,
            Cow::Owned(text) => text.as_bytes(),
        };
        io::stdout().lock().write_all(out_bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stdout().lock().flush()
    }
}

#[derive(Clone)]
struct LogWriter {
    output: Arc<Mutex<Output>>,
    write_stdout: bool,
}

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let line = String::from_utf8_lossy(bytes);
        let redacted = qbridge_qq::redact::text_cow(&line);
        let out_bytes = match &redacted {
            Cow::Borrowed(_) => bytes,
            Cow::Owned(text) => text.as_bytes(),
        };
        {
            let mut output = self.output.lock().unwrap();
            if output.recent.len() == RECENT_LINES {
                output.recent.pop_front();
            }
            output
                .recent
                .push_back(redacted.trim_end_matches('\n').into());
            if let Some(file) = &mut output.file {
                file.write_all(out_bytes)?;
            }
        }
        if self.write_stdout {
            io::stdout().lock().write_all(out_bytes)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.write_stdout {
            io::stdout().lock().flush()?;
        }
        Ok(())
    }
}
