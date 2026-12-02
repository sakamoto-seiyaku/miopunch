//! Windows desktop streaming experiment. This is not a recoverable byte channel.
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const VERSION: u8 = 1;
const MAX_FRAME: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Codec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
}

/// A session carries one requested codec without substitution. H.264 and HEVC
/// use Annex B access units; AV1 uses low-overhead OBUs grouped by temporal unit.
/// Random access units include their codec's initialization headers.
pub(crate) async fn write_request(
    out: &mut (impl AsyncWrite + Unpin),
    codec: Codec,
) -> io::Result<()> {
    out.write_all(&[VERSION, codec as u8]).await
}

pub(crate) async fn read_request(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Codec> {
    let mut request = [0; 2];
    input.read_exact(&mut request).await?;
    match request {
        [VERSION, 1] => Ok(Codec::H264),
        [VERSION, 2] => Ok(Codec::Hevc),
        [VERSION, 3] => Ok(Codec::Av1),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown desktop stream version or codec",
        )),
    }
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
            write_request(&mut wire, codec).await.unwrap();
            write_frame(&mut wire, &frame).await.unwrap();
            write_keep_alive(&mut wire).await.unwrap();
            write_frame(&mut wire, &frame).await.unwrap();
            let mut received = wire.as_slice();
            assert_eq!(read_request(&mut received).await.unwrap(), codec);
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
        let mut unknown_codec = [VERSION, 4].as_slice();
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
