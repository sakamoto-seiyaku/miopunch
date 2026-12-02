//! Near-backend acceptance on the real, exclusively held WPF test desktop.
//! This is not a transport or a replacement for the member-session experiment.

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use miocube_windows_media::{
        Codec, DesktopCapture, EncoderConfig, HwBackend, map_encoded_video,
    };
    use std::{
        collections::HashMap,
        fs::File,
        io::{self, Write},
        path::PathBuf,
        time::{Duration, Instant},
    };

    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() != 3 {
        return Err(io::Error::other(
            "usage: desktop_codec_probe <runtime-dir> <new-output-dir> <av1|h264|hevc>",
        ));
    }
    let codec_name = arguments[2].to_str().unwrap_or("");
    let codec = match codec_name {
        "av1" => Codec::Av1,
        "h264" => Codec::H264,
        "hevc" => Codec::Hevc,
        _ => return Err(io::Error::other("codec must be av1, h264 or hevc")),
    };
    require_test_scene()?;
    let output = PathBuf::from(&arguments[1]);
    std::fs::create_dir(&output)?;
    let mut log = File::create(output.join("backend.log"))?;
    let backend = HwBackend::load(std::path::Path::new(&arguments[0]))?;
    writeln!(log, "ffmpeg_license={}", backend.license())?;
    writeln!(log, "ffmpeg_configuration={}", backend.configuration())?;
    let mut capture = DesktopCapture::primary()?;
    writeln!(log, "capture={:?}", capture.info())?;
    let settings = EncoderConfig::desktop(codec, 1920, 1080).parameters()?;
    writeln!(log, "settings={settings:?}")?;
    let mut encoder = backend.open_encoder(&capture, settings)?;
    let mut decoder = backend.open_decoder(codec)?;
    writeln!(log, "encoder={:?}", encoder.info())?;
    writeln!(log, "decoder_open={:?}", decoder.info())?;
    let start = Instant::now();
    let mut elementary = File::create(output.join("received.es"))?;
    let mut packet_lengths = Vec::new();
    let mut identities = HashMap::new();
    let mut captures = 0u64;
    let mut decoded = 0u64;
    while decoded < 60 {
        require_test_scene()?;
        if start.elapsed() > Duration::from_secs(15) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "test desktop did not produce 60 hardware-decoded frames in 15 seconds",
            ));
        }
        let Some(mut frame) = capture.next_frame(Duration::from_millis(100))? else {
            continue;
        };
        require_test_scene()?;
        if captures == 0 {
            let source = frame.copy_bgra()?;
            write_bmp(
                &output.join("source.bmp"),
                source.width,
                source.height,
                &source.data,
            )?;
        }
        let pts = start.elapsed().as_millis() as i64;
        let encoding = Instant::now();
        let packets = encoder.encode(&frame, pts, captures % 60 == 0)?;
        let encode_us = encoding.elapsed().as_micros();
        frame.finish()?;
        captures += 1;
        if packets.is_empty() {
            continue;
        }
        let video = map_encoded_video(codec, packets)?;
        for packet in video.frames {
            let seq = packet_lengths.len() as u64;
            elementary.write_all(&packet.data)?;
            packet_lengths.push(packet.data.len());
            identities.insert(seq, packet.pts_ms);
            let decoding = Instant::now();
            let frames = decoder.decode(&packet.data, seq, packet.pts_ms)?;
            let decode_us = decoding.elapsed().as_micros();
            writeln!(
                log,
                "packet seq={seq} pts_ms={} random_access={} bytes={} encode_us={encode_us} decode_us={decode_us}",
                packet.pts_ms,
                packet.random_access,
                packet.data.len()
            )?;
            for frame in frames {
                if identities.remove(&frame.seq) != Some(frame.pts_ms) {
                    return Err(io::Error::other(
                        "decoded frame lost or duplicated its original sequence/PTS",
                    ));
                }
                writeln!(
                    log,
                    "decoded seq={} pts_ms={} dimensions={}x{} stride={} hardware={:?}",
                    frame.seq,
                    frame.pts_ms,
                    frame.width,
                    frame.height,
                    frame.stride,
                    frame.hardware
                )?;
                if decoded == 0 {
                    write_bmp(
                        &output.join("decoded.bmp"),
                        frame.width,
                        frame.height,
                        &frame.bgra,
                    )?;
                }
                decoded += 1;
            }
        }
    }
    writeln!(log, "decoder_actual={:?}", decoder.info())?;
    writeln!(
        log,
        "completed captures={captures} packets={} hardware_decoded={decoded} elapsed_ms={}",
        packet_lengths.len(),
        start.elapsed().as_millis()
    )?;
    let lengths = packet_lengths
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(
        output.join("sample.json"),
        format!("{{\"version\":1,\"codec\":\"{codec_name}\",\"packet_lengths\":[{lengths}]}}\n"),
    )?;
    eprintln!(
        "codec={codec_name} captures={captures} packets={} hardware_decoded={decoded} output={}",
        packet_lengths.len(),
        output.display()
    );
    Ok(())
}

#[cfg(windows)]
fn require_test_scene() -> std::io::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    let mut title = [0u16; 256];
    let length = unsafe { GetWindowTextW(GetForegroundWindow(), &mut title) };
    if String::from_utf16_lossy(&title[..length as usize]) != "MioCube stream test" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the exclusive MioCube stream test scene must be in the foreground",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn write_bmp(path: &std::path::Path, width: u32, height: u32, bgra: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let image_bytes =
        u32::try_from(bgra.len()).map_err(|_| std::io::Error::other("image exceeds BMP range"))?;
    let mut file = std::fs::File::create(path)?;
    file.write_all(b"BM")?;
    file.write_all(&(54 + image_bytes).to_le_bytes())?;
    file.write_all(&[0; 4])?;
    file.write_all(&54u32.to_le_bytes())?;
    file.write_all(&40u32.to_le_bytes())?;
    file.write_all(&(width as i32).to_le_bytes())?;
    file.write_all(&(-(height as i32)).to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&32u16.to_le_bytes())?;
    file.write_all(&0u32.to_le_bytes())?;
    file.write_all(&image_bytes.to_le_bytes())?;
    file.write_all(&[0; 16])?;
    file.write_all(bgra)?;
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("desktop_codec_probe requires an interactive Windows test desktop");
    std::process::exit(1);
}
