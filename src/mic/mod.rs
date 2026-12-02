//! AirPods AAC-ELD virtual microphone source while A2DP stereo keeps playing.
//!
//! Ported from `superninjv/airpods-helper` (`daemon/src/mic/mod.rs`),
//! Copyright (c) 2026 Jack Hernandez, licensed under the MIT License
//! (see `THIRD_PARTY_LICENSES.md`).
//! Protocol constants originally derived from LibrePods PR #655
//! (`librepods-org/librepods`, GPL-3.0).

mod fdk;
pub mod protocol;
mod source;

use crate::bluetooth::aacp::{AACPEvent, AACPManager, ControlCommandIdentifiers, MicSourceStatus};
use crate::config::{MicIdleAction, run_template_cmd};
use bluer::Address;
use log::{debug, info, warn};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub use protocol::{MAX_SDU_LEN, is_audio};
pub use source::cleanup_stale;

/// Node name of the virtual PipeWire/PulseAudio source.
pub const SOURCE_NAME: &str = "airpods_mic";
pub const SOURCE_DESCRIPTION: &str = "AirPods Microphone";

/// Playout sample rate for decoded AAC-ELD PCM (64 kHz matches AirPods pacing).
pub const DEFAULT_SAMPLE_RATE: u32 = 64_000;

const TICK: Duration = Duration::from_millis(250);
const START_TIMEOUT: Duration = Duration::from_secs(3);
const STALL_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESTARTS: u32 = 2;
const IDLE_GRACE: Duration = Duration::from_secs(3);
const SETUP_RETRY: Duration = Duration::from_secs(5);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

pub struct MicHandle {
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl MicHandle {
    /// Stop streaming (sending STOP to the buds if still connected) and remove the virtual source.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut self.task)
            .await
            .is_err()
        {
            warn!("AAC-ELD microphone cleanup timed out");
            self.task.abort();
        }
    }
}

/// Spawn a per-session AAC-ELD microphone supervisor bound to `aacp_manager`.
pub fn spawn(
    aacp_manager: AACPManager,
    mac_address: Address,
    audio_rx: mpsc::Receiver<Vec<u8>>,
    sample_rate: u32,
    idle_action: MicIdleAction,
    notify_command: Vec<String>,
) -> MicHandle {
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let supervisor = Supervisor {
        aacp: aacp_manager,
        mac_address,
        audio_rx,
        shutdown: shutdown_rx,
        sample_rate,
        idle_action,
        notify_command,
    };
    MicHandle {
        shutdown: Some(shutdown_tx),
        task: tokio::spawn(supervisor.run()),
    }
}

enum End {
    SessionClosed,
    Failed(String),
    Shutdown,
}

struct Supervisor {
    aacp: AACPManager,
    mac_address: Address,
    audio_rx: mpsc::Receiver<Vec<u8>>,
    shutdown: oneshot::Receiver<()>,
    sample_rate: u32,
    idle_action: MicIdleAction,
    notify_command: Vec<String>,
}

struct Stream {
    decoder: fdk::Decoder,
    started: Instant,
    last_audio: Option<Instant>,
    restarts: u32,
    restore_ca: bool,
    decode_errors: u64,
    frames: u64,
}

/// Briefly disconnect and reconnect the AirPods over Bluetooth so AirPods Pro 2
/// firmware exits AAC-ELD mode cleanly with both buds playing A2DP stereo.
fn spawn_bluetooth_reconnect(mac: Address) {
    let mac_str = mac.to_string();
    tokio::spawn(async move {
        info!("Reconnecting {mac_str} over Bluetooth to restore stereo A2DP after AAC-ELD mic");
        let _ = Command::new("bluetoothctl")
            .args(["disconnect", &mac_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let _ = Command::new("bluetoothctl")
            .args(["connect", &mac_str])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    });
}

impl Supervisor {
    async fn publish_status(&self, status: MicSourceStatus) {
        self.aacp.emit_event(AACPEvent::MicStatus(status)).await;
    }

    fn notify(&self, message: &str) {
        if self.notify_command.is_empty() {
            return;
        }
        let cmd = self.notify_command.clone();
        let msg = message.to_string();
        tokio::spawn(async move {
            run_template_cmd(&cmd, &msg).await;
        });
    }

    async fn send_raw(&self, bytes: &[u8]) {
        if let Err(e) = self.aacp.send_raw_packet(bytes).await {
            debug!("couldn't send AAC-ELD microphone packet: {e}");
        }
    }

    async fn is_ca_enabled(&self) -> bool {
        let state = self.aacp.state.lock().await;
        state
            .control_command_status_list
            .iter()
            .find(|s| s.identifier == ControlCommandIdentifiers::ConversationDetectConfig)
            .and_then(|s| s.value.first().copied())
            == Some(0x01)
    }

    async fn set_ca(&self, on: bool) {
        let byte = if on { 0x01 } else { 0x02 };
        if let Err(e) = self
            .aacp
            .send_control_command(ControlCommandIdentifiers::ConversationDetectConfig, &[byte])
            .await
        {
            debug!("failed to set Conversation Awareness to {on}: {e}");
        }
    }

    async fn run(mut self) {
        source::cleanup_stale(SOURCE_NAME).await;

        let lib = match fdk::Library::load() {
            Ok(lib) => lib,
            Err(e) => {
                warn!("AAC-ELD microphone unavailable: {e}");
                self.publish_status(MicSourceStatus::Unavailable).await;
                return;
            }
        };

        if let Err(e) = source::detect().await {
            warn!("AAC-ELD microphone unavailable: {e}");
            self.publish_status(MicSourceStatus::Unavailable).await;
            return;
        }

        loop {
            let pipe =
                match source::PipeSource::create(SOURCE_NAME, SOURCE_DESCRIPTION, self.sample_rate)
                    .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        warn!("AAC-ELD microphone source error: {e}");
                        self.publish_status(MicSourceStatus::Error).await;
                        if self.pause(SETUP_RETRY).await {
                            return;
                        }
                        continue;
                    }
                };
            info!(
                "AAC-ELD microphone source '{}' ready ({} Hz)",
                SOURCE_NAME, self.sample_rate
            );
            self.publish_status(MicSourceStatus::Ready).await;
            let end = self.serve(lib, pipe).await;
            match end {
                End::Shutdown | End::SessionClosed => {
                    self.publish_status(MicSourceStatus::Off).await;
                    return;
                }
                End::Failed(e) => {
                    warn!("AAC-ELD microphone source failed: {e}");
                    self.publish_status(MicSourceStatus::Error).await;
                    if self.pause(SETUP_RETRY).await {
                        return;
                    }
                }
            }
        }
    }

    async fn pause(&mut self, d: Duration) -> bool {
        tokio::select! {
            _ = &mut self.shutdown => true,
            _ = tokio::time::sleep(d) => false,
        }
    }

    async fn serve(&mut self, lib: fdk::Library, mut pipe: source::PipeSource) -> End {
        let end = self.serve_inner(lib, &mut pipe).await;
        if pipe.dropped_writes > 0 {
            info!(
                "AAC-ELD microphone: {} PCM writes dropped (audio server not draining)",
                pipe.dropped_writes
            );
        }
        pipe.remove().await;
        end
    }

    async fn serve_inner(&mut self, lib: fdk::Library, pipe: &mut source::PipeSource) -> End {
        let (_watcher, mut changes) = match source::watch_recording_changes() {
            Ok(w) => w,
            Err(e) => return End::Failed(format!("pactl subscribe: {e}")),
        };
        let mut consumers = match pipe.consumers().await {
            Ok(n) => n,
            Err(e) => return End::Failed(e),
        };
        let mut stream: Option<Stream> = None;
        let mut gave_up = false;
        let mut idle_since: Option<Instant> = None;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = &mut self.shutdown => {
                    self.stop(&mut stream).await;
                    return End::Shutdown;
                }
                tick_msg = changes.recv() => {
                    if tick_msg.is_none() {
                        self.stop(&mut stream).await;
                        return End::Failed("lost the audio server's event stream".into());
                    }
                    match pipe.consumers().await {
                        Ok(n) => {
                            if n != consumers {
                                debug!("AAC-ELD microphone recorders: {consumers} -> {n}");
                            }
                            consumers = n;
                        }
                        Err(e) => {
                            self.stop(&mut stream).await;
                            return End::Failed(e);
                        }
                    }
                }
                maybe_sdu = self.audio_rx.recv() => {
                    let Some(sdu) = maybe_sdu else {
                        if let Some(s) = stream.take() {
                            info!("AAC-ELD microphone stream ended with AACP session ({} frames)", s.frames);
                        }
                        return End::SessionClosed;
                    };
                    if let Some(s) = stream.as_mut() {
                        s.last_audio = Some(Instant::now());
                        s.restarts = 0;
                        // In `Keep` mode with no active recorders, discard
                        // incoming SDUs without decoding to save CPU.
                        if consumers == 0 && self.idle_action == MicIdleAction::Keep {
                            continue;
                        }
                        for au in protocol::access_units(&sdu) {
                            match s.decoder.decode(au) {
                                Ok(pcm) => {
                                    s.frames += 1;
                                    let samples = pcm.len();
                                    if consumers > 0 {
                                        pipe.write(pcm);
                                    }
                                    if s.frames == 1 {
                                        info!(
                                            "AAC-ELD microphone streaming ({samples} samples/frame, decoder reports {} Hz, playing at {} Hz)",
                                            s.decoder.sample_rate().unwrap_or(0),
                                            self.sample_rate
                                        );
                                        self.publish_status(MicSourceStatus::Live).await;
                                        self.notify("HD Microphone active (AAC-ELD) — stereo audio kept");
                                    }
                                }
                                Err(e) => {
                                    s.decode_errors += 1;
                                    if s.decode_errors.is_power_of_two() {
                                        debug!("AAC-ELD decode error #{}: {e}", s.decode_errors);
                                    }
                                }
                            }
                        }
                    }
                }
                _ = tick.tick() => {
                    if consumers == 0 && gave_up {
                        gave_up = false;
                    }
                    let wanted = consumers > 0 && !gave_up;
                    match (&mut stream, wanted) {
                        (None, true) => {
                            idle_since = None;
                            match lib.decoder(&protocol::ELD_ASC) {
                                Ok(decoder) => stream = Some(self.start(decoder).await),
                                Err(e) => {
                                    gave_up = true;
                                    warn!("AAC-ELD microphone decoder: {e}");
                                }
                            }
                        }
                        (Some(_), false) => {
                            let since = *idle_since.get_or_insert_with(Instant::now);
                            if gave_up || since.elapsed() >= IDLE_GRACE {
                                match self.idle_action {
                                    MicIdleAction::Keep if !gave_up => {
                                        // Keep the AAC-ELD session alive on the buds so
                                        // both buds stay in stereo; frames are discarded
                                        // while consumers == 0.
                                        self.publish_status(MicSourceStatus::Ready).await;
                                    }
                                    MicIdleAction::Reconnect if !gave_up => {
                                        let streamed = stream.as_ref().is_some_and(|s| s.frames > 0);
                                        self.stop(&mut stream).await;
                                        if streamed {
                                            self.publish_status(MicSourceStatus::Reconnecting).await;
                                            self.notify("Microphone closed — reconnecting AirPods (~3s) to restore stereo");
                                            spawn_bluetooth_reconnect(self.mac_address);
                                        } else {
                                            self.publish_status(MicSourceStatus::Ready).await;
                                        }
                                    }
                                    _ => {
                                        self.stop(&mut stream).await;
                                        self.publish_status(MicSourceStatus::Ready).await;
                                    }
                                }
                                idle_since = None;
                            }
                        }
                        (Some(s), true) => {
                            idle_since = None;
                            let (waited, limit) = match s.last_audio {
                                Some(t) => (t.elapsed(), STALL_TIMEOUT),
                                None => (s.started.elapsed(), START_TIMEOUT),
                            };
                            if waited >= limit {
                                if s.restarts < MAX_RESTARTS {
                                    s.restarts += 1;
                                    warn!(
                                        "no AAC-ELD mic audio for {:.1}s; restarting ({}/{MAX_RESTARTS})",
                                        waited.as_secs_f32(),
                                        s.restarts
                                    );
                                    self.send_raw(&protocol::STOP).await;
                                    self.send_raw(&protocol::START).await;
                                    s.started = Instant::now();
                                    s.last_audio = None;
                                } else {
                                    warn!("AAC-ELD microphone did not respond or stalled; giving up until next recording");
                                    gave_up = true;
                                    self.stop(&mut stream).await;
                                }
                            }
                        }
                        (None, false) => {
                            idle_since = None;
                        }
                    }
                }
            }
        }
    }

    async fn start(&self, decoder: fdk::Decoder) -> Stream {
        let restore_ca = self.is_ca_enabled().await;
        if restore_ca {
            debug!("temporarily turning Conversation Awareness off while AAC-ELD mic streams");
            self.set_ca(false).await;
        }
        info!("recording started; requesting AAC-ELD microphone stream from AirPods");
        self.send_raw(&protocol::START).await;
        Stream {
            decoder,
            started: Instant::now(),
            last_audio: None,
            restarts: 0,
            restore_ca,
            decode_errors: 0,
            frames: 0,
        }
    }

    async fn stop(&self, stream: &mut Option<Stream>) {
        let Some(s) = stream.take() else { return };
        self.send_raw(&protocol::STOP).await;
        if s.restore_ca {
            self.set_ca(true).await;
        }
        info!(
            "AAC-ELD microphone stream stopped ({} frames, {} decode errors)",
            s.frames, s.decode_errors
        );
    }
}
