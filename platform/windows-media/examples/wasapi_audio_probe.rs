//! Real-hardware Windows WASAPI Process Loopback + host mute diagnostic probe.
//!
//! Usage on Windows:
//!   1. External tone generator (launch as an independent sibling process so
//!      `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` does NOT exclude it):
//!        wasapi_audio_probe --play-tone 8000 [--freq 440]
//!   2. Capture + host mute probe (default):
//!        wasapi_audio_probe [--capture-ms 2000] [--external-tone] [--self-tone] [--force-endpoint-loopback]
//!
//! Diagnostic progress is written to stderr; structured `HostAudioProbeReport`
//! JSON is written to stdout.

#[cfg(windows)]
fn main() {
    if let Err(err) = run() {
        eprintln!("wasapi_audio_probe error: {err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Duration;

    use miocube_windows_media::{
        HostAudioProbeReport, WasapiLoopbackCapture, Win32MuteEndpoint, play_test_tone_blocking,
        supports_process_loopback, windows_build_number,
    };

    let cli = parse_args(std::env::args().skip(1))?;
    if cli.show_help {
        print_usage();
        return Ok(());
    }

    if let Some(tone_ms) = cli.play_tone_ms {
        eprintln!(
            "wasapi_audio_probe: playing {} Hz stereo sine tone for {} ms",
            cli.tone_freq_hz, tone_ms
        );
        play_test_tone_blocking(tone_ms, cli.tone_freq_hz)?;
        return Ok(());
    }

    let os_build = windows_build_number();
    let device_id = Win32MuteEndpoint::default_render_device_id()?
        .ok_or("no active default render audio output device found")?;
    let initial_muted = Win32MuteEndpoint::get_mute(&device_id)?;

    eprintln!(
        "wasapi_audio_probe: os_build={os_build} supports_process_loopback={} device_id={device_id} initial_muted={initial_muted}",
        supports_process_loopback(os_build)
    );
    if cli.external_tone {
        eprintln!(
            "wasapi_audio_probe: external tone mode enabled (expecting an independent sibling audio source outside this process tree)"
        );
    }

    // Optional in-process tone generator for verifying `EXCLUDE_TARGET_PROCESS_TREE`
    // self-exclusion (excluded under process_loopback; captured under --force-endpoint-loopback).
    let _self_tone = if cli.self_tone {
        eprintln!(
            "wasapi_audio_probe: starting in-process {} Hz self-tone thread (excluded by process_loopback)",
            cli.tone_freq_hz
        );
        Some(SelfToneGuard::start(cli.tone_freq_hz)?)
    } else {
        None
    };

    // Unconditionally restore initial mute state on early return or panic unwind.
    let mut mute_guard = MuteRestoreGuard::new(device_id.clone(), initial_muted);

    let prefer_process_loopback =
        !cli.force_endpoint_loopback && supports_process_loopback(os_build);
    let mut capture = WasapiLoopbackCapture::open_with_mode_preference(prefer_process_loopback)?;
    let capture_mode = capture.mode();
    eprintln!("wasapi_audio_probe: capture_mode={capture_mode:?}");

    // Phase 1: capture with host output unmuted.
    if initial_muted {
        Win32MuteEndpoint::set_mute(&device_id, false)?;
        std::thread::sleep(Duration::from_millis(80));
        let _ = capture.drain_pending()?;
    }
    let capture_window = Duration::from_millis(cli.capture_ms);
    eprintln!(
        "wasapi_audio_probe: phase 1 (unmuted) capturing for {} ms...",
        cli.capture_ms
    );
    let unmuted = capture_window_stats(&mut capture, capture_window)?;

    // Phase 2: mute host default render endpoint and verify whether loopback
    // still receives non-silent PCM.
    Win32MuteEndpoint::set_mute(&device_id, true)?;
    std::thread::sleep(Duration::from_millis(100));
    let drained = capture.drain_pending()?;
    eprintln!(
        "wasapi_audio_probe: phase 2 (muted, drained {drained} pre-mute packets) capturing for {} ms...",
        cli.capture_ms
    );
    let muted = capture_window_stats(&mut capture, capture_window)?;

    // Restore original mute state and read back to confirm.
    mute_guard.restore_now()?;
    let restored_muted = Win32MuteEndpoint::get_mute(&device_id)?;
    eprintln!(
        "wasapi_audio_probe: summary os_build={os_build} device_id={device_id} capture_mode={capture_mode:?} unmuted_rms={:.4} ({} pkts) muted_rms={:.4} ({} pkts, {} non-silent) restored_muted={restored_muted}",
        unmuted.rms,
        unmuted.packets,
        muted.rms,
        muted.packets,
        muted.non_silent_packets,
    );
    if !cli.external_tone && !cli.self_tone && unmuted.packets == 0 {
        eprintln!(
            "wasapi_audio_probe: note: 0 packets captured because no external process is playing audio; to verify live RMS across mute, start a sibling tone first:\n  Start-Process .\\wasapi_audio_probe.exe -ArgumentList '--play-tone','8000'\n  .\\wasapi_audio_probe.exe --capture-ms {} --external-tone",
            cli.capture_ms
        );
    }

    let report = HostAudioProbeReport {
        os_build,
        device_id: Some(device_id),
        capture_mode,
        initial_muted,
        unmuted_rms: unmuted.rms,
        unmuted_dbfs: unmuted.dbfs,
        unmuted_packets: unmuted.packets,
        muted_rms: muted.rms,
        muted_dbfs: muted.dbfs,
        muted_packets: muted.packets,
        non_silent_muted_packets: muted.non_silent_packets,
        restored_muted,
    };

    println!("{}", serde_json::to_string_pretty(&report)?);

    if report.restored_muted != report.initial_muted {
        return Err(format!(
            "mute restore mismatch: expected restored_muted={}, got {}",
            report.initial_muted, report.restored_muted
        )
        .into());
    }
    if !cli.force_endpoint_loopback {
        if report.capture_mode != miocube_windows_media::AudioCaptureMode::ProcessLoopback {
            return Err(format!(
                "expected ProcessLoopback capture mode, got {:?}",
                report.capture_mode
            )
            .into());
        }
        if report.unmuted_packets == 0 || report.unmuted_rms <= 0.0 {
            return Err(format!(
                "unmuted capture produced no non-silent PCM (packets={}, rms={})",
                report.unmuted_packets, report.unmuted_rms
            )
            .into());
        }
        if report.non_silent_muted_packets == 0 || report.muted_rms <= 0.0 {
            return Err(format!(
                "muted ProcessLoopback capture produced no non-silent PCM (packets={}, non_silent={}, rms={})",
                report.muted_packets, report.non_silent_muted_packets, report.muted_rms
            )
            .into());
        }
    }
    Ok(())
}

#[cfg(windows)]
struct MuteRestoreGuard {
    device_id: String,
    initial_muted: bool,
    restored: bool,
}

#[cfg(windows)]
impl MuteRestoreGuard {
    fn new(device_id: String, initial_muted: bool) -> Self {
        Self {
            device_id,
            initial_muted,
            restored: false,
        }
    }

    fn restore_now(&mut self) -> Result<(), miocube_windows_media::AudioWasapiError> {
        if !self.restored {
            miocube_windows_media::Win32MuteEndpoint::set_mute(
                &self.device_id,
                self.initial_muted,
            )?;
            self.restored = true;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for MuteRestoreGuard {
    fn drop(&mut self) {
        if !self.restored {
            let _ = miocube_windows_media::Win32MuteEndpoint::set_mute(
                &self.device_id,
                self.initial_muted,
            );
            self.restored = true;
        }
    }
}

#[cfg(windows)]
struct SelfToneGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl SelfToneGuard {
    fn start(freq_hz: f32) -> Result<Self, Box<dyn std::error::Error>> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use miocube_windows_media::{
            AUDIO_SAMPLE_RATE, WasapiAudioPlayer, generate_stereo_sine_chunk,
        };

        if !freq_hz.is_finite() || freq_hz <= 0.0 {
            return Err(format!("tone frequency must be finite and > 0 Hz, got {freq_hz}").into());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("wasapi-probe-self-tone".to_owned())
            .spawn(move || {
                let Ok(mut player) = WasapiAudioPlayer::open() else {
                    return;
                };
                let chunk_frames = (AUDIO_SAMPLE_RATE as usize) / 50; // 20 ms
                let mut frame_cursor = 0_u64;
                while !stop_worker.load(Ordering::Relaxed) {
                    let pcm = generate_stereo_sine_chunk(
                        frame_cursor,
                        u64::MAX,
                        chunk_frames,
                        AUDIO_SAMPLE_RATE,
                        freq_hz,
                        0.25,
                    );
                    if player.write_pcm(&pcm).is_err() {
                        break;
                    }
                    frame_cursor = frame_cursor.wrapping_add(chunk_frames as u64);
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

#[cfg(windows)]
impl Drop for SelfToneGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(windows)]
struct CaptureStats {
    rms: f32,
    dbfs: f32,
    packets: u64,
    non_silent_packets: u64,
}

#[cfg(windows)]
fn capture_window_stats(
    capture: &mut miocube_windows_media::WasapiLoopbackCapture,
    window: std::time::Duration,
) -> Result<CaptureStats, miocube_windows_media::AudioWasapiError> {
    use std::time::{Duration, Instant};

    use miocube_windows_media::{RmsAccumulator, compute_rms_dbfs};

    let deadline = Instant::now() + window;
    let mut packets = 0_u64;
    let mut non_silent_packets = 0_u64;
    let mut rms_acc = RmsAccumulator::new();

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = remaining.min(Duration::from_millis(40));
        if let Some(packet) = capture.capture_next(wait)? {
            packets += 1;
            let (pkt_rms, _) = compute_rms_dbfs(&packet.pcm_f32);
            if !packet.silent && pkt_rms > 1e-5_f32 {
                non_silent_packets += 1;
            }
            rms_acc.push_samples(&packet.pcm_f32);
        }
    }

    let (rms, dbfs) = rms_acc.finish();
    Ok(CaptureStats {
        rms,
        dbfs,
        packets,
        non_silent_packets,
    })
}

#[cfg(windows)]
struct CliArgs {
    play_tone_ms: Option<u64>,
    tone_freq_hz: f32,
    capture_ms: u64,
    external_tone: bool,
    self_tone: bool,
    force_endpoint_loopback: bool,
    show_help: bool,
}

#[cfg(windows)]
fn parse_args(
    mut args: impl Iterator<Item = String>,
) -> Result<CliArgs, Box<dyn std::error::Error>> {
    let mut cli = CliArgs {
        play_tone_ms: None,
        tone_freq_hz: 440.0,
        capture_ms: 2000,
        external_tone: false,
        self_tone: false,
        force_endpoint_loopback: false,
        show_help: false,
    };

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                cli.show_help = true;
                return Ok(cli);
            }
            "--play-tone" => {
                let raw = args
                    .next()
                    .ok_or("--play-tone requires a duration in milliseconds")?;
                cli.play_tone_ms = Some(raw.parse::<u64>()?);
            }
            "--freq" => {
                let raw = args.next().ok_or("--freq requires a frequency in Hz")?;
                cli.tone_freq_hz = raw.parse::<f32>()?;
            }
            "--capture-ms" => {
                let raw = args
                    .next()
                    .ok_or("--capture-ms requires a duration in milliseconds")?;
                cli.capture_ms = raw.parse::<u64>()?;
            }
            "--external-tone" => {
                cli.external_tone = true;
            }
            "--self-tone" => {
                cli.self_tone = true;
            }
            "--force-endpoint-loopback" => {
                cli.force_endpoint_loopback = true;
            }
            other => {
                return Err(format!("unknown argument: {other}").into());
            }
        }
    }

    Ok(cli)
}

#[cfg(windows)]
fn print_usage() {
    eprintln!(
        "Usage:\n  wasapi_audio_probe --play-tone <ms> [--freq <hz>]\n  wasapi_audio_probe [--capture-ms <ms>] [--external-tone] [--self-tone] [--force-endpoint-loopback]\n\nNotes:\n  Windows PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE excludes this process\n  and its child processes. To verify non-zero unmuted & muted RMS, launch `--play-tone`\n  as an independent sibling process (e.g. PowerShell Start-Process):\n    Start-Process .\\wasapi_audio_probe.exe -ArgumentList '--play-tone','8000'\n    .\\wasapi_audio_probe.exe --capture-ms 2000 --external-tone\n  Use `--self-tone` to verify own-process exclusion under process_loopback (or capture\n  under `--force-endpoint-loopback`)."
    );
}

#[cfg(not(windows))]
fn main() {
    eprintln!("wasapi_audio_probe requires Windows");
    std::process::exit(1);
}
