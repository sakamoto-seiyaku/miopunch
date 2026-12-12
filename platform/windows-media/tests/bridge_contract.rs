// SPDX-License-Identifier: MIT
//! Check the private DLL contract without requiring an installed runtime or a GPU.

const HEADER: &str = include_str!("../native/ffmpeg_bridge.h");

#[test]
fn every_native_export_including_visible_crop_is_required() {
    // The Windows loader is not compiled on Linux. Check its complete binding
    // inventory against the C declarations here; the loader unit test also
    // exercises the missing-export failure with an injected lookup.
    let adapter = include_str!("../src/backend.rs")
        .split_whitespace()
        .collect::<String>();
    let exports: Vec<_> = HEADER
        .lines()
        .filter_map(|line| line.strip_prefix("MIO_EXPORT "))
        .map(|line| {
            let (declaration, _) = line.split_once('(').unwrap();
            &declaration[declaration.find("mio_").unwrap()..]
        })
        .collect();
    assert!(exports.contains(&"mio_presenter_set_expected_size"));
    for name in exports {
        let binding = format!("symbol(lookup,c\"{name}\"");
        let (_, tail) = adapter
            .split_once(binding.as_str())
            .unwrap_or_else(|| panic!("missing {name}"));
        assert!(
            tail.trim_start_matches(',').starts_with(")?"),
            "{name} must be required"
        );
    }
}

#[cfg(windows)]
mod windows {
    use super::HEADER;
    use miocube_windows_media::{BRIDGE_ABI_VERSION, HwBackend, is_device_lost};
    use std::io::ErrorKind;

    fn native_value(name: &str) -> i32 {
        HEADER
            .lines()
            .find_map(|line| {
                let mut fields = line.split_whitespace();
                if fields.next()? != "#define" || fields.next()? != name {
                    return None;
                }
                fields.next()?.trim_matches(['(', ')', 'u']).parse().ok()
            })
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    #[test]
    fn diagnostic_changes_cannot_add_or_remove_device_loss() {
        assert_eq!(
            native_value("MIO_FFMPEG_BRIDGE_ABI"),
            BRIDGE_ABI_VERSION as i32
        );
        let lost = native_value("MIO_ERR_DEVICE_LOST");
        let unsupported = native_value("MIO_ERR_UNSUPPORTED");
        let invalid = native_value("MIO_ERR_INVALID_ARG");
        let internal = native_value("MIO_ERR_INTERNAL");
        for diagnostic in ["", "device unavailable", "historical HRESULT 0x887A0005"] {
            for (status, kind, recoverable) in [
                (lost, ErrorKind::Other, true),
                (unsupported, ErrorKind::Unsupported, false),
                (invalid, ErrorKind::InvalidInput, false),
                (internal, ErrorKind::Other, false),
                (-99, ErrorKind::Other, false),
            ] {
                let error = HwBackend::error_from_status(status, diagnostic.to_owned());
                assert_eq!(error.kind(), kind);
                assert_eq!(is_device_lost(&error), recoverable);
                assert_eq!(error.to_string(), diagnostic);
            }
        }
    }
}
