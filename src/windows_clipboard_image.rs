use crate::clipboard::{
    ClipboardError, MAX_PNG_BYTES, image_dimensions, png_dimensions, png_length,
};
use std::ptr::null;
use windows::{
    Win32::{
        Foundation::HGLOBAL,
        Graphics::Imaging::{
            CLSID_WICBmpDecoder, CLSID_WICImagingFactory, CLSID_WICPngDecoder,
            GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, IWICBitmapDecoder,
            IWICFormatConverter, IWICImagingFactory, IWICPalette, WICBitmapDitherTypeNone,
            WICBitmapEncoderNoCache, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
        },
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize, STREAM_SEEK_END, STREAM_SEEK_SET,
            StructuredStorage::CreateStreamOnHGlobal,
        },
    },
    core::GUID,
};

const DIB_V5_HEADER: usize = 124;
const BMP_FILE_HEADER: usize = 14;
const BI_RGB: u32 = 0;
const BI_RLE8: u32 = 1;
const BI_RLE4: u32 = 2;
const BI_BITFIELDS: u32 = 3;
const BI_PNG: u32 = 5;
const PROFILE_LINKED: u32 = 0x4c49_4e4b;
const PROFILE_EMBEDDED: u32 = 0x4d42_4544;
pub(super) const MAX_DIB_BYTES: usize = 65 * 1024 * 1024;

pub(super) struct PngAndDib {
    pub png: Vec<u8>,
    pub dib: Vec<u8>,
}

struct Apartment;

impl Apartment {
    fn init() -> Result<Self, ClipboardError> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|_| ClipboardError::Unavailable)?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

pub(super) fn read_png(data: &[u8]) -> Result<Vec<u8>, ClipboardError> {
    // Clipboard HGLOBAL allocations can have padding after IEND.
    let length = png_length(data)?;
    if length > MAX_PNG_BYTES {
        return Err(ClipboardError::RepresentationTooLarge);
    }
    Ok(data[..length].to_vec())
}

pub(super) fn decode(png: Vec<u8>) -> Result<PngAndDib, ClipboardError> {
    let dimensions = png_dimensions(&png)?;
    let _apartment = Apartment::init()?;
    let factory = factory()?;
    let source = bgra_source(&factory, &CLSID_WICPngDecoder, &png, dimensions)?;
    let (width, height) = dimensions;
    let stride = width * 4;
    let size = (stride * height) as usize;
    let mut dib = vec![0; DIB_V5_HEADER + size];
    for (offset, value) in [
        (0, DIB_V5_HEADER as u32),
        (4, width),
        (8, (-(height as i32)) as u32), // top-down rows from WIC
        (12, 1 | (32 << 16)),           // one plane, 32 bits per pixel
        (16, BI_BITFIELDS),
        (20, size as u32),
        (40, 0x00ff_0000), // red
        (44, 0x0000_ff00), // green
        (48, 0x0000_00ff), // blue
        (52, 0xff00_0000), // alpha
        (56, 0x7352_4742), // LCS_sRGB
        (108, 4),          // LCS_GM_IMAGES
    ] {
        dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    unsafe { source.CopyPixels(null(), stride, &mut dib[DIB_V5_HEADER..]) }
        .map_err(|_| ClipboardError::Protocol)?;
    Ok(PngAndDib { png, dib })
}

pub(super) fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, ClipboardError> {
    let layout = DibLayout::read(dib)?;
    if layout.compression == BI_PNG {
        let bytes = &dib[layout.pixels..layout.end];
        if png_dimensions(bytes)? != layout.dimensions {
            return Err(ClipboardError::Protocol);
        }
        return read_png(bytes);
    }

    // WIC's BMP decoder consumes a file header, which packed clipboard DIBs omit.
    let mut bmp = Vec::with_capacity(BMP_FILE_HEADER + layout.end);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&((BMP_FILE_HEADER + layout.end) as u32).to_le_bytes());
    bmp.extend_from_slice(&[0; 4]);
    bmp.extend_from_slice(&((BMP_FILE_HEADER + layout.pixels) as u32).to_le_bytes());
    bmp.extend_from_slice(&dib[..layout.end]);
    let _apartment = Apartment::init()?;
    let factory = factory()?;
    let source = bgra_source(&factory, &CLSID_WICBmpDecoder, &bmp, layout.dimensions)?;
    encode_png(&factory, source, layout.dimensions)
}

struct DibLayout {
    dimensions: (u32, u32),
    pixels: usize,
    end: usize,
    compression: u32,
}

impl DibLayout {
    fn read(data: &[u8]) -> Result<Self, ClipboardError> {
        let base = data.first_chunk::<40>().ok_or(ClipboardError::Protocol)?;
        let header_size = le32(base, 0) as usize;
        if !matches!(header_size, 40 | 52 | 56 | 108 | DIB_V5_HEADER) {
            return Err(ClipboardError::Unsupported);
        }
        let header = data.get(..header_size).ok_or(ClipboardError::Protocol)?;
        let width = i32::from_le_bytes(base[4..8].try_into().unwrap());
        let signed_height = i32::from_le_bytes(base[8..12].try_into().unwrap());
        let height = signed_height.unsigned_abs();
        if width <= 0 || base[12..14] != [1, 0] {
            return Err(ClipboardError::Protocol);
        }
        let width = width as u32;
        image_dimensions(width, height)?;
        let bits = u16::from_le_bytes(base[14..16].try_into().unwrap());
        let compression = le32(base, 16);
        let declared_size = le32(base, 20) as usize;
        let pixel_size = match (compression, bits) {
            (BI_RGB, 1 | 4 | 8 | 16 | 24 | 32) | (BI_BITFIELDS, 16 | 32) => {
                let stride = (width as usize * usize::from(bits)).div_ceil(32) * 4;
                stride * height as usize
            }
            (BI_RLE8, 8) | (BI_RLE4, 4) | (BI_PNG, 0) if signed_height > 0 && declared_size > 0 => {
                declared_size
            }
            _ => return Err(ClipboardError::Unsupported),
        };
        let masks = if header_size == 40 && compression == BI_BITFIELDS {
            12
        } else {
            0
        };
        let mut colors = le32(base, 32) as usize;
        if (1..=8).contains(&bits) {
            let maximum = 1 << bits;
            if colors == 0 {
                colors = maximum;
            } else if colors > maximum {
                return Err(ClipboardError::Protocol);
            }
        }
        let pixels = colors
            .checked_mul(4)
            .and_then(|size| (header_size + masks).checked_add(size))
            .ok_or(ClipboardError::Protocol)?;
        let mut end = pixels
            .checked_add(pixel_size)
            .ok_or(ClipboardError::Protocol)?;
        if header_size == DIB_V5_HEADER {
            match le32(header, 56) {
                PROFILE_LINKED => return Err(ClipboardError::Unsupported),
                PROFILE_EMBEDDED => {
                    let profile = le32(header, 112) as usize;
                    if profile < end {
                        return Err(ClipboardError::Protocol);
                    }
                    end = profile
                        .checked_add(le32(header, 116) as usize)
                        .ok_or(ClipboardError::Protocol)?;
                }
                _ => {}
            }
        }
        if end > MAX_DIB_BYTES {
            return Err(ClipboardError::RepresentationTooLarge);
        }
        if end > data.len() {
            return Err(ClipboardError::Protocol);
        }
        Ok(Self {
            dimensions: (width, height),
            pixels,
            end,
            compression,
        })
    }
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn factory() -> Result<IWICImagingFactory, ClipboardError> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
        .map_err(|_| ClipboardError::Unavailable)
}

fn bgra_source(
    factory: &IWICImagingFactory,
    decoder: &GUID,
    bytes: &[u8],
    dimensions: (u32, u32),
) -> Result<IWICFormatConverter, ClipboardError> {
    unsafe {
        let result = (|| -> windows::core::Result<_> {
            // This stream borrows bytes for the lifetime of the converter's source.
            let stream = factory.CreateStream()?;
            stream.InitializeFromMemory(bytes)?;
            let decoder: IWICBitmapDecoder = CoCreateInstance(decoder, None, CLSCTX_INPROC_SERVER)?;
            decoder.Initialize(&stream, WICDecodeMetadataCacheOnDemand)?;
            let frame = decoder.GetFrame(0)?;
            let (mut width, mut height) = (0, 0);
            frame.GetSize(&mut width, &mut height)?;
            if (width, height) != dimensions {
                return Ok(None);
            }
            let source = factory.CreateFormatConverter()?;
            source.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;
            Ok(Some(source))
        })();
        result.ok().flatten().ok_or(ClipboardError::Protocol)
    }
}

fn encode_png(
    factory: &IWICImagingFactory,
    source: IWICFormatConverter,
    (width, height): (u32, u32),
) -> Result<Vec<u8>, ClipboardError> {
    unsafe {
        let result = (|| -> windows::core::Result<_> {
            let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let (mut frame, mut properties) = (None, None);
            encoder.CreateNewFrame(&mut frame, &mut properties)?;
            let frame = frame.ok_or_else(windows::core::Error::empty)?;
            frame.Initialize(properties.as_ref())?;
            frame.SetSize(width, height)?;
            let mut format = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut format)?;
            if format != GUID_WICPixelFormat32bppBGRA {
                return Ok(Err(ClipboardError::Unsupported));
            }
            frame.WriteSource(&source, null())?;
            frame.Commit()?;
            encoder.Commit()?;
            let mut length = 0;
            stream.Seek(0, STREAM_SEEK_END, Some(&mut length))?;
            if length > MAX_PNG_BYTES as u64 {
                return Ok(Err(ClipboardError::RepresentationTooLarge));
            }
            stream.Seek(0, STREAM_SEEK_SET, None)?;
            let mut bytes = vec![0; length as usize];
            let mut read = 0;
            stream
                .Read(bytes.as_mut_ptr().cast(), length as u32, Some(&mut read))
                .ok()?;
            if u64::from(read) != length {
                return Ok(Err(ClipboardError::Read));
            }
            Ok(Ok(bytes))
        })();
        result.map_err(|_| ClipboardError::Read)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dib(header: usize, bit_depth: u32, compression: u32) -> Vec<u8> {
        let mut dib = vec![0; header];
        for (offset, value) in [
            (0, header as u32),
            (4, 3),
            (8, 2),
            (12, 1 | (bit_depth << 16)),
            (16, compression),
        ] {
            dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        dib
    }

    #[test]
    fn dib_to_png_to_dib_preserves_row_order_color_and_opacity() {
        let mut dib = test_dib(40, 24, BI_RGB);
        dib.extend_from_slice(&[
            255, 0, 0, 50, 60, 70, 0, 255, 255, 1, 2, 3, // bottom row with padding
            0, 0, 255, 10, 20, 30, 0, 255, 0, 7, 8, 9, // top row with padding
        ]);
        let png = dib_to_png(&dib).unwrap();
        assert_eq!(png_dimensions(&png).unwrap(), (3, 2));
        assert_eq!(png_length(&png).unwrap(), png.len());
        assert!(read_png(&png[..png.len() - 1]).is_err());
        let result = decode(png).unwrap();
        assert_eq!(
            &result.dib[DIB_V5_HEADER..],
            &[
                0, 0, 255, 255, 10, 20, 30, 255, 0, 255, 0, 255, 255, 0, 0, 255, 50, 60, 70, 255,
                0, 255, 255, 255,
            ]
        );
        assert_eq!(le32(&result.dib, 8) as i32, -2);

        let mut dib = test_dib(DIB_V5_HEADER, 32, BI_BITFIELDS);
        for (offset, value) in [
            (40, 0x00ff_0000u32),
            (44, 0x0000_ff00),
            (48, 0x0000_00ff),
            (52, 0xff00_0000),
            (56, 0x7352_4742),
        ] {
            dib[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let bottom = [255, 0, 0, 255, 50, 60, 70, 200, 0, 255, 255, 1];
        let top = [0, 0, 255, 255, 10, 20, 30, 128, 0, 255, 0, 0];
        dib.extend_from_slice(&bottom);
        dib.extend_from_slice(&top);
        let png = dib_to_png(&dib).unwrap();
        let result = decode(png).unwrap();
        assert_eq!(&result.dib[DIB_V5_HEADER..], &[top, bottom].concat());
        dib[4..8].copy_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(
            dib_to_png(&dib),
            Err(ClipboardError::RepresentationTooLarge)
        );
    }
}
