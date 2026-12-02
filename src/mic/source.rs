//! Virtual "AirPods Microphone" PipeWire/PulseAudio source backed by `module-pipe-source`.
//!
//! Ported from `superninjv/airpods-helper` (`daemon/src/mic/source.rs`),
//! Copyright (c) 2026 Jack Hernandez, licensed under the MIT License
//! (see `THIRD_PARTY_LICENSES.md`).

use log::{debug, warn};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

const MODULE: &str = "module-pipe-source";

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("airpods-tui")
}

async fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("{program} exited with {}", out.status)
        } else {
            stderr
        })
    }
}

/// Ask Linux to send SIGTERM to the child if our daemon dies unexpectedly.
fn die_with_parent(cmd: &mut Command) -> &mut Command {
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        })
    }
}

pub async fn detect() -> Result<(), String> {
    run_cmd("pactl", &["info"])
        .await
        .map(|_| ())
        .map_err(|e| format!("no PulseAudio-compatible audio server (pactl info: {e})"))
}

pub async fn cleanup_stale(name: &str) {
    let Ok(modules) = run_cmd("pactl", &["list", "short", "modules"]).await else {
        return;
    };
    let marker = format!("source_name={name} ");
    for line in modules.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() >= 3 && cols[1] == MODULE && format!("{} ", cols[2]).contains(&marker) {
            debug!("unloading stale mic source module {}", cols[0]);
            let _ = run_cmd("pactl", &["unload-module", cols[0]]).await;
        }
    }
}

pub struct PipeSource {
    name: String,
    module_id: String,
    fifo: PathBuf,
    writer: File,
    pub dropped_writes: u64,
}

impl PipeSource {
    pub async fn create(name: &str, description: &str, rate: u32) -> Result<Self, String> {
        let dir = runtime_dir();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let fifo = dir.join(format!("{name}.fifo"));
        let _ = std::fs::remove_file(&fifo);
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes())
            .map_err(|_| "FIFO path contains a NUL byte".to_string())?;
        if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
            return Err(format!(
                "mkfifo {}: {}",
                fifo.display(),
                io::Error::last_os_error()
            ));
        }

        let args = [
            "load-module".to_string(),
            MODULE.to_string(),
            format!("source_name={name}"),
            format!("file={}", fifo.display()),
            "format=s16le".to_string(),
            format!("rate={rate}"),
            "channels=1".to_string(),
            format!(
                "source_properties='device.description=\"{description}\" device.icon_name=audio-headset'"
            ),
        ];
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let module_id = match run_cmd("pactl", &args).await {
            Ok(out) => out.trim().to_string(),
            Err(e) => {
                let _ = std::fs::remove_file(&fifo);
                return Err(format!("couldn't create the microphone source: {e}"));
            }
        };

        let writer = match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
        {
            Ok(f) => f,
            Err(e) => {
                let _ = run_cmd("pactl", &["unload-module", &module_id]).await;
                let _ = std::fs::remove_file(&fifo);
                return Err(format!("couldn't open {}: {e}", fifo.display()));
            }
        };
        Ok(Self {
            name: name.to_string(),
            module_id,
            fifo,
            writer,
            dropped_writes: 0,
        })
    }

    pub fn write(&mut self, pcm: &[i16]) {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        match self.writer.write(&bytes) {
            Ok(n) if n == bytes.len() => {}
            Ok(_) => self.dropped_writes += 1,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => self.dropped_writes += 1,
            Err(e) => {
                self.dropped_writes += 1;
                debug!("mic FIFO write failed: {e}");
            }
        }
    }

    pub async fn consumers(&self) -> Result<usize, String> {
        let sources = run_cmd("pactl", &["list", "short", "sources"])
            .await
            .map_err(|e| e.to_string())?;
        let Some((index, state)) = sources
            .lines()
            .map(|l| l.split('\t').collect::<Vec<_>>())
            .find(|c| c.len() >= 2 && c[1] == self.name)
            .and_then(|c| {
                let idx = c[0].parse::<u64>().ok()?;
                let st = c.get(4).copied().unwrap_or("");
                Some((idx, st))
            })
        else {
            return Err("the microphone source disappeared".into());
        };

        if let Ok(json) = run_cmd("pactl", &["-f", "json", "list", "source-outputs"]).await
            && let Ok(outputs) = serde_json::from_str::<Vec<SourceOutput>>(&json)
        {
            let direct = outputs
                .iter()
                .filter(|o| o.source == index && o.is_recorder())
                .count();
            if direct > 0 {
                return Ok(direct);
            }
            // Support PipeWire filter chains / EasyEffects: apps attach to a
            // virtual source (e.g. `easyeffects_source`) which links directly to
            // `airpods_mic` in PipeWire, flipping our source state to RUNNING.
            if state == "RUNNING" && outputs.iter().any(|o| o.is_recorder()) {
                return Ok(1);
            }
            return Ok(0);
        }

        let outputs = run_cmd("pactl", &["list", "short", "source-outputs"])
            .await
            .map_err(|e| e.to_string())?;
        let index = index.to_string();
        let direct = outputs
            .lines()
            .filter(|l| l.split('\t').nth(1) == Some(index.as_str()))
            .count();
        if direct > 0 {
            Ok(direct)
        } else if state == "RUNNING" && !outputs.trim().is_empty() {
            Ok(1)
        } else {
            Ok(0)
        }
    }

    pub async fn remove(self) {
        if let Err(e) = run_cmd("pactl", &["unload-module", &self.module_id]).await {
            warn!("failed to unload the microphone source: {e}");
        }
        let _ = std::fs::remove_file(&self.fifo);
    }
}

const PEAK_METER_MAX_RATE: u32 = 1000;

#[derive(serde::Deserialize)]
struct SourceOutput {
    source: u64,
    #[serde(default)]
    corked: bool,
    #[serde(default)]
    sample_specification: String,
    #[serde(default)]
    properties: std::collections::HashMap<String, serde_json::Value>,
}

impl SourceOutput {
    fn is_recorder(&self) -> bool {
        if self.corked {
            return false;
        }
        if self
            .properties
            .get("stream.monitor")
            .and_then(|v| v.as_str())
            == Some("true")
        {
            return false;
        }
        let rate = self
            .sample_specification
            .split_whitespace()
            .find_map(|part| part.strip_suffix("Hz")?.parse::<u32>().ok());
        !matches!(rate, Some(rate) if rate < PEAK_METER_MAX_RATE)
    }
}

pub fn watch_recording_changes() -> io::Result<(Child, mpsc::Receiver<()>)> {
    let mut cmd = Command::new("pactl");
    cmd.arg("subscribe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = die_with_parent(&mut cmd).spawn()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.contains(" on source-output ") || line.contains(" on source ") {
                let _ = tx.try_send(());
            }
        }
    });
    Ok((child, rx))
}
