// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::EnvFilter;

pub fn log_directory() -> PathBuf {
    let base = if cfg!(target_os = "windows") {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("AppData")
                    .join("Local")
            })
            .join("dremioai")
            .join("logs")
    } else if cfg!(target_os = "macos") {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library")
            .join("Logs")
            .join("dremioai")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".local")
                    .join("share")
            })
            .join("dremioai")
            .join("logs")
    };
    let _ = std::fs::create_dir_all(&base);
    base
}

pub fn log_file_path() -> PathBuf {
    log_directory().join("dremioai.log")
}

#[derive(Clone)]
struct FileWriter(Arc<Mutex<File>>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for FileWriter {
    type Writer = FileWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Write for FileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.flush()
    }
}

pub fn normalize_level(level: &str) -> String {
    match level.trim().to_ascii_uppercase().as_str() {
        "WARNING" => "WARN".to_string(),
        "FATAL" | "CRITICAL" => "ERROR".to_string(),
        "NOTSET" => "INFO".to_string(),
        other => {
            if other.is_empty() {
                "INFO".to_string()
            } else {
                other.to_string()
            }
        }
    }
}

/// Configure the global tracing subscriber. When `to_file` is true logs go to
/// `<local app data>/dremioai/logs/dremioai.log`; otherwise to stderr. Stdout
/// is never used so the stdio MCP transport stays clean.
pub fn setup(enable_json: bool, to_file: bool, level: &str) {
    let filter = EnvFilter::try_new(normalize_level(level)).unwrap_or_else(|_| EnvFilter::new("info"));
    let writer: BoxMakeWriter = if to_file {
        let path = log_file_path();
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => BoxMakeWriter::new(FileWriter(Arc::new(Mutex::new(file)))),
            Err(_) => BoxMakeWriter::new(io::stderr),
        }
    } else {
        BoxMakeWriter::new(io::stderr)
    };
    if enable_json {
        let _ = tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .with_writer(writer)
            .with_ansi(false)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(writer)
            .with_ansi(false)
            .try_init();
    }
}
