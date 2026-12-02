//! A real desktop readback probe. Run in an interactive Windows login.

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use miocube_windows_media::DesktopCapture;
    use std::{
        io,
        time::{Duration, Instant},
    };

    let output = std::env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::other("usage: capture_probe <desktop.bmp>"))?;
    let mut capture = DesktopCapture::primary()?;
    eprintln!("capture_backend=DXGI/D3D11 display={:?}", capture.info());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(mut frame) = capture.next_frame(Duration::from_millis(100))? {
            let qpc = frame.last_present_qpc;
            let bgra = frame.copy_bgra()?;
            frame.finish()?;
            write_bmp(std::path::Path::new(&output), &bgra)?;
            eprintln!(
                "captured={}x{} stride={} last_present_qpc={} file={:?}",
                bgra.width, bgra.height, bgra.stride, qpc, output
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no changed desktop frame in five seconds",
            ));
        }
    }
}

#[cfg(windows)]
fn write_bmp(
    path: &std::path::Path,
    frame: &miocube_windows_media::BgraFrame,
) -> std::io::Result<()> {
    use std::io::Write;
    // BITMAPINFOHEADER with a negative height stores the desktop top-down.
    let image_bytes = u32::try_from(frame.data.len())
        .map_err(|_| std::io::Error::other("desktop exceeds BMP size"))?;
    let mut file = std::fs::File::create(path)?;
    file.write_all(b"BM")?;
    file.write_all(&(54 + image_bytes).to_le_bytes())?;
    file.write_all(&[0; 4])?;
    file.write_all(&54u32.to_le_bytes())?;
    file.write_all(&40u32.to_le_bytes())?;
    file.write_all(&(frame.width as i32).to_le_bytes())?;
    file.write_all(&(-(frame.height as i32)).to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&32u16.to_le_bytes())?;
    file.write_all(&0u32.to_le_bytes())?;
    file.write_all(&image_bytes.to_le_bytes())?;
    file.write_all(&[0; 16])?;
    file.write_all(&frame.data)?;
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("capture_probe requires an interactive Windows desktop");
    std::process::exit(1);
}
