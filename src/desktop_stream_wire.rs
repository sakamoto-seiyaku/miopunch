//! Desktop media epochs on an admitted member stream, without replay.
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Version {
    Experiment = 1,
    Session = 2,
}
const MAX_FRAME: usize = 4 * 1024 * 1024;
pub(crate) const MAX_STREAM_WIDTH: u32 = 3840;
pub(crate) const MAX_STREAM_HEIGHT: u32 = 2160;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReadySession {
    pub backend: EncoderBackend,
    pub width: u32,
    pub height: u32,
}

/// Choose even hardware-encoder dimensions matching the host display up to 4K,
/// scaling down proportionally only when the physical display exceeds 3840x2160.
#[cfg(any(windows, test))]
pub(crate) fn encode_dimensions(display_width: u32, display_height: u32) -> io::Result<(u32, u32)> {
    if display_width < 2 || display_height < 2 {
        return Err(invalid("desktop display dimensions must be at least 2x2"));
    }
    let (mut width, mut height) = if display_width <= MAX_STREAM_WIDTH
        && display_height <= MAX_STREAM_HEIGHT
    {
        (display_width, display_height)
    } else {
        let scale_w = f64::from(MAX_STREAM_WIDTH) / f64::from(display_width);
        let scale_h = f64::from(MAX_STREAM_HEIGHT) / f64::from(display_height);
        let scale = scale_w.min(scale_h);
        (
            (f64::from(display_width) * scale).floor() as u32,
            (f64::from(display_height) * scale).floor() as u32,
        )
    };
    width &= !1;
    height &= !1;
    if width < 2 || height < 2 || width > MAX_STREAM_WIDTH || height > MAX_STREAM_HEIGHT {
        return Err(invalid("normalized desktop stream dimensions are out of range"));
    }
    Ok((width, height))
}

fn validate_stream_size(width: u32, height: u32) -> io::Result<(u32, u32)> {
    if width < 2
        || height < 2
        || width > MAX_STREAM_WIDTH
        || height > MAX_STREAM_HEIGHT
        || width % 2 != 0
        || height % 2 != 0
    {
        return Err(invalid("desktop stream announced invalid frame dimensions"));
    }
    Ok((width, height))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Codec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum EncoderBackend {
    Amf = 1,
    Nvenc = 2,
    Qsv = 3,
}

impl EncoderBackend {
    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Amf),
            2 => Some(Self::Nvenc),
            3 => Some(Self::Qsv),
            _ => None,
        }
    }

    pub fn implementation_name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (Self::Amf, Codec::H264) => "h264_amf",
            (Self::Amf, Codec::Hevc) => "hevc_amf",
            (Self::Amf, Codec::Av1) => "av1_amf",
            (Self::Nvenc, Codec::H264) => "h264_nvenc",
            (Self::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Self::Nvenc, Codec::Av1) => "av1_nvenc",
            (Self::Qsv, Codec::H264) => "h264_qsv",
            (Self::Qsv, Codec::Hevc) => "hevc_qsv",
            (Self::Qsv, Codec::Av1) => "av1_qsv",
        }
    }
}

impl Codec {
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    pub fn hardware_encoder_name(self) -> &'static str {
        EncoderBackend::Amf.implementation_name(self)
    }

    pub fn hardware_encoder_backend(self, implementation: &str) -> Option<EncoderBackend> {
        [EncoderBackend::Amf, EncoderBackend::Nvenc, EncoderBackend::Qsv]
            .into_iter()
            .find(|backend| backend.implementation_name(self) == implementation)
    }

    pub fn hardware_decoder_name(self) -> &'static str {
        match self {
            Self::H264 => "h264/d3d11va",
            Self::Hevc => "hevc/d3d11va",
            Self::Av1 => "av1/d3d11va",
        }
    }
}

pub(crate) async fn write_request(
    out: &mut (impl AsyncWrite + Unpin),
    version: Version,
    codec: Codec,
) -> io::Result<()> {
    out.write_all(&[version as u8, codec as u8]).await
}

pub(crate) async fn read_request(
    input: &mut (impl AsyncRead + Unpin),
) -> io::Result<(Version, Codec)> {
    let mut request = [0; 2];
    input.read_exact(&mut request).await?;
    let version = match request[0] {
        1 => Version::Experiment,
        2 => Version::Session,
        _ => return Err(invalid("unknown desktop stream version")),
    };
    let codec = match request[1] {
        1 => Codec::H264,
        2 => Codec::Hevc,
        3 => Codec::Av1,
        _ => return Err(invalid("unknown desktop stream codec")),
    };
    Ok((version, codec))
}

// Only registered hardware implementations (AMF, NVENC, QSV) may advertise
// readiness. Software encoders are rejected. A byte stream alone cannot attest
// what hardware a remote peer actually ran.
pub(crate) fn hardware_ready(
    codec: Codec,
    implementation: &str,
    width: u32,
    height: u32,
) -> io::Result<([u8; 7], ReadySession)> {
    let backend = codec.hardware_encoder_backend(implementation).ok_or_else(|| {
        invalid("desktop encoder is not a supported hardware implementation")
    })?;
    let (width, height) = validate_stream_size(width, height)?;
    let [w_hi, w_lo] = (width as u16).to_be_bytes();
    let [h_hi, h_lo] = (height as u16).to_be_bytes();
    Ok((
        [1, codec as u8, backend as u8, w_hi, w_lo, h_hi, h_lo],
        ReadySession {
            backend,
            width,
            height,
        },
    ))
}

pub(crate) fn validate_ready(codec: Codec, header: [u8; 7]) -> io::Result<ReadySession> {
    if header[0] != 1 || header[1] != codec as u8 {
        return Err(invalid(
            "desktop stream announced a different codec or a non-hardware encoder",
        ));
    }
    let backend = EncoderBackend::from_wire(header[2]).ok_or_else(|| {
        invalid("desktop stream announced a different codec or a non-hardware encoder")
    })?;
    let width = u32::from(u16::from_be_bytes([header[3], header[4]]));
    let height = u32::from(u16::from_be_bytes([header[5], header[6]]));
    let (width, height) = validate_stream_size(width, height)?;
    Ok(ReadySession {
        backend,
        width,
        height,
    })
}

#[cfg(any(windows, test))]
pub(crate) fn validate_decoder(
    codec: Codec,
    actual: Codec,
    name: &str,
    surface: &str,
) -> io::Result<()> {
    if actual != codec
        || name != codec.hardware_decoder_name()
        || !(surface == "d3d11" || surface.starts_with("d3d11/"))
    {
        return Err(invalid(
            "desktop decoder is not the requested hardware implementation",
        ));
    }
    Ok(())
}

pub(crate) fn validate_first(codec: Codec, frame: &Frame) -> io::Result<()> {
    if !frame.random_access
        || !match codec {
            Codec::H264 | Codec::Hevc => annex_b_first(codec, &frame.data),
            Codec::Av1 => av1_first(&frame.data),
        }
    {
        return Err(invalid(
            "desktop stream must begin with a keyframe and matching codec initialization headers",
        ));
    }
    Ok(())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn annex_b_first(codec: Codec, mut bytes: &[u8]) -> bool {
    let mut headers = 0;
    while let Some(nal) = bytes
        .strip_prefix(&[0, 0, 0, 1])
        .or_else(|| bytes.strip_prefix(&[0, 0, 1]))
    {
        let next = nal
            .windows(3)
            .position(|prefix| prefix == [0, 0, 1])
            .map_or(nal.len(), |pos| {
                if pos > 0 && nal[pos - 1] == 0 {
                    pos - 1
                } else {
                    pos
                }
            });
        let (unit, remaining) = nal.split_at(next);
        bytes = remaining;
        let Some(&first) = unit.first().filter(|first| **first & 0x80 == 0) else {
            return false;
        };
        match codec {
            Codec::H264 if unit.len() >= 2 => match first & 0x1f {
                7 => headers |= 1,
                8 if headers == 1 => headers |= 2,
                5 => return headers == 3,
                1..=4 => return false,
                _ => {}
            },
            Codec::Hevc if unit.len() >= 3 && unit[1] & 7 != 0 => match (first >> 1) & 0x3f {
                32 => headers |= 1,
                33 if headers == 1 => headers |= 2,
                34 if headers == 3 => headers |= 4,
                16..=21 => return headers == 7,
                0..=31 => return false,
                _ => {}
            },
            _ => return false,
        }
    }
    false
}

fn av1_first(mut bytes: &[u8]) -> bool {
    let mut reduced_header = None;
    while let Some((&header, rest)) = bytes.split_first() {
        // Forbidden and reserved bits are zero; low-overhead OBUs carry sizes.
        if header & 0x83 != 2 {
            return false;
        }
        let Some(rest) = rest.get(usize::from(header & 4 != 0)..) else {
            return false;
        };
        let Some((size, data)) = obu_size(rest) else {
            return false;
        };
        let Some(payload) = data.get(..size) else {
            return false;
        };
        bytes = &data[size..];
        match (header >> 3) & 15 {
            1 => {
                let Some(&sequence) = payload.first() else {
                    return false;
                };
                reduced_header = Some(sequence & 0x08 != 0);
            }
            3 | 6 => {
                if let (Some(reduced), Some(&frame)) = (reduced_header, payload.first()) {
                    // In non-reduced streams the leading bits are show_existing_frame
                    // and frame_type. Do not treat an intra-only/inter frame as a key.
                    return reduced || frame & 0xe0 == 0;
                }
                return false;
            }
            _ => {}
        }
    }
    false
}

fn obu_size(mut bytes: &[u8]) -> Option<(usize, &[u8])> {
    let mut length = 0u64;
    for shift in (0..56).step_by(7) {
        let (&part, rest) = bytes.split_first()?;
        bytes = rest;
        length |= u64::from(part & 0x7f) << shift;
        if part & 0x80 == 0 {
            return Some((usize::try_from(length).ok()?, bytes));
        }
    }
    None
}

#[derive(Debug, Eq, PartialEq)]
pub struct Frame {
    pub sequence: u64,
    /// Sender monotonic capture time, relative to this session's origin.
    pub capture_us: u64,
    pub random_access: bool,
    pub data: Vec<u8>,
}

pub(crate) async fn write_frame(
    out: &mut (impl AsyncWrite + Unpin),
    frame: &Frame,
) -> io::Result<()> {
    if !(1..=MAX_FRAME).contains(&frame.data.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "desktop frame length out of range",
        ));
    }
    let mut header = [0; 21];
    header[..4].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());
    header[4..12].copy_from_slice(&frame.sequence.to_be_bytes());
    header[12..20].copy_from_slice(&frame.capture_us.to_be_bytes());
    header[20] = u8::from(frame.random_access);
    out.write_all(&header).await?;
    out.write_all(&frame.data).await
}

pub(crate) async fn write_keep_alive(out: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
    // A length of zero is a pulse, never an encoded access unit.
    out.write_u32(0).await
}

pub(crate) async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Frame>> {
    let length = input.read_u32().await? as usize;
    if length == 0 {
        return Ok(None);
    }
    if length > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "desktop frame length out of range",
        ));
    }
    let mut header = [0; 17];
    input.read_exact(&mut header).await?;
    if header[16] > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid desktop frame header",
        ));
    }
    let mut data = vec![0; length];
    input.read_exact(&mut data).await?;
    Ok(Some(Frame {
        sequence: u64::from_be_bytes(header[..8].try_into().unwrap()),
        capture_us: u64::from_be_bytes(header[8..16].try_into().unwrap()),
        random_access: header[16] != 0,
        data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_stream_validates_hardware_codec_and_first_random_access_unit() {
        for (codec, name, expected_backend) in [
            (Codec::H264, "h264_amf", EncoderBackend::Amf),
            (Codec::Hevc, "hevc_amf", EncoderBackend::Amf),
            (Codec::Av1, "av1_amf", EncoderBackend::Amf),
            (Codec::H264, "h264_nvenc", EncoderBackend::Nvenc),
            (Codec::Hevc, "hevc_nvenc", EncoderBackend::Nvenc),
            (Codec::Av1, "av1_nvenc", EncoderBackend::Nvenc),
            (Codec::H264, "h264_qsv", EncoderBackend::Qsv),
            (Codec::Hevc, "hevc_qsv", EncoderBackend::Qsv),
            (Codec::Av1, "av1_qsv", EncoderBackend::Qsv),
        ] {
            let (header, ready) = hardware_ready(codec, name, 2560, 1440).unwrap();
            assert_eq!(
                ready,
                ReadySession {
                    backend: expected_backend,
                    width: 2560,
                    height: 1440,
                }
            );
            assert_eq!(validate_ready(codec, header).unwrap(), ready);
            assert_eq!(ready.backend.implementation_name(codec), name);
        }
        assert_eq!(encode_dimensions(1920, 1080).unwrap(), (1920, 1080));
        assert_eq!(encode_dimensions(2560, 1440).unwrap(), (2560, 1440));
        assert_eq!(encode_dimensions(3072, 1920).unwrap(), (3072, 1920));
        assert_eq!(encode_dimensions(3840, 2160).unwrap(), (3840, 2160));
        assert_eq!(encode_dimensions(5120, 2880).unwrap(), (3840, 2160));
        assert_eq!(encode_dimensions(1365, 767).unwrap(), (1364, 766));
        assert!(encode_dimensions(0, 1080).is_err());
        let (header, _) = hardware_ready(Codec::Av1, "av1_amf", 3072, 1920).unwrap();
        assert!(validate_ready(Codec::Hevc, header).is_err());
        assert!(validate_ready(Codec::Av1, [1, Codec::Av1 as u8, 0, 0x07, 0x80, 0x04, 0x38]).is_err());
        assert!(validate_ready(Codec::Av1, [1, Codec::Av1 as u8, 4, 0x07, 0x80, 0x04, 0x38]).is_err());
        assert!(validate_ready(Codec::Av1, [1, Codec::Av1 as u8, 1, 0, 0, 0x04, 0x38]).is_err());
        assert!(validate_ready(Codec::Av1, [1, Codec::Av1 as u8, 1, 0x07, 0x81, 0x04, 0x38]).is_err());
        for rejected in ["libx264", "libx265", "libaom-av1", "libsvtav1", "libopenh264", "hevc_nvenc"] {
            assert!(hardware_ready(Codec::H264, rejected, 1920, 1080).is_err());
        }
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "av1/d3d11va", "d3d11/nv12").is_ok());
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "av1/d3d11va", "yuv420p").is_err());
        assert!(validate_decoder(Codec::Av1, Codec::Av1, "libdav1d", "d3d11").is_err());
        assert!(validate_decoder(Codec::Av1, Codec::H264, "av1/d3d11va", "d3d11").is_err());

        let data = [
            (
                Codec::H264,
                &[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1][..],
                &[0, 0, 1, 0x65, 1][..],
            ),
            (
                Codec::Hevc,
                &[
                    0, 0, 0, 1, 0x40, 1, 1, 0, 0, 1, 0x42, 1, 1, 0, 0, 1, 0x44, 1, 1, 0, 0, 1,
                    0x28, 1, 1,
                ][..],
                &[0, 0, 1, 0x28, 1, 1][..],
            ),
            (
                Codec::Av1,
                &[0x12, 0, 0x0a, 1, 4, 0x32, 1, 0x10][..],
                &[0x32, 1, 0x10][..],
            ),
        ];
        for (codec, valid, no_init) in data {
            let mut frame = Frame {
                sequence: 0,
                capture_us: 0,
                random_access: true,
                data: valid.to_vec(),
            };
            for (requested, ..) in data {
                assert_eq!(
                    validate_first(requested, &frame).is_ok(),
                    requested == codec
                );
            }
            frame.random_access = false;
            assert!(validate_first(codec, &frame).is_err());
            frame.random_access = true;
            frame.data = no_init.to_vec();
            assert!(validate_first(codec, &frame).is_err());
        }
        let false_key_flag = Frame {
            sequence: 0,
            capture_us: 0,
            random_access: true,
            data: vec![0x0a, 1, 0, 0x32, 1, 0x20],
        };
        assert!(validate_first(Codec::Av1, &false_key_flag).is_err());
    }

    #[tokio::test]
    async fn all_codecs_round_trip_a_frame_and_preserve_its_boundaries() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let frame = Frame {
                sequence: 35,
                capture_us: 82913,
                random_access: true,
                data: vec![1, 0, 0, 9],
            };
            let mut wire = Vec::new();
            write_request(&mut wire, Version::Session, codec)
                .await
                .unwrap();
            write_frame(&mut wire, &frame).await.unwrap();
            write_keep_alive(&mut wire).await.unwrap();
            write_frame(&mut wire, &frame).await.unwrap();
            let mut received = wire.as_slice();
            assert_eq!(
                read_request(&mut received).await.unwrap(),
                (Version::Session, codec)
            );
            assert_eq!(
                read_frame(&mut received).await.unwrap().as_ref(),
                Some(&frame)
            );
            assert_eq!(read_frame(&mut received).await.unwrap(), None);
            assert_eq!(read_frame(&mut received).await.unwrap(), Some(frame));
            assert!(received.is_empty());
        }
    }

    #[tokio::test]
    async fn rejects_unknown_codecs_oversized_frames_and_truncation() {
        let mut unknown_codec = [1, 4].as_slice();
        assert_eq!(
            read_request(&mut unknown_codec).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut header = [0; 21];
        header[..4].copy_from_slice(&((MAX_FRAME + 1) as u32).to_be_bytes());
        assert_eq!(
            read_frame(&mut header.as_slice()).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        header[..4].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(
            read_frame(&mut header.as_slice()).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
