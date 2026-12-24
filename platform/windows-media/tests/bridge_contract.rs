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
    assert!(HEADER.contains("#define MIO_FFMPEG_BRIDGE_ABI 8u"));
    assert!(adapter.contains("BRIDGE_ABI_VERSION:u32=8;"));
    let presenter: Vec<_> = exports
        .iter()
        .copied()
        .filter(|name| name.starts_with("mio_presenter_"))
        .collect();
    assert_eq!(
        presenter,
        [
            "mio_presenter_open",
            "mio_presenter_resize",
            "mio_presenter_set_expected_size",
            "mio_presenter_retire_candidate",
            "mio_presenter_present_candidate",
            "mio_presenter_repaint",
            "mio_presenter_clear",
            "mio_presenter_recover",
            "mio_presenter_close",
        ]
    );
    assert!(!adapter.contains("mio_presenter_present_last"));
    assert!(HEADER.split_whitespace().collect::<String>().contains("intmio_presenter_present_candidate(void*presenter,intvsync,MioPresentResult*result,char*error,size_terror_size);"));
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

const NATIVE: &str = include_str!("../native/ffmpeg_bridge.c");
const ADAPTER: &str = include_str!("../src/backend.rs");

fn function(name: &str) -> &'static str {
    let start = ["int", "static int", "static void"]
        .into_iter()
        .find_map(|prefix| NATIVE.find(&format!("\n{prefix} {name}(")))
        .unwrap_or_else(|| panic!("missing {name}"));
    NATIVE[start..].split_once("\n}").unwrap().0
}

#[test]
fn same_adapter_probe_precedes_crossing_and_staging_polls_without_recopy() {
    let open = function("mio_encoder_open");
    assert!(
        open.find("if (same_adapter_only)").unwrap()
            < open.find("collect_physical_hw_adapters").unwrap()
    );
    let queue = function("queue_cross_adapter");
    assert!(queue.find("blit_nv12").unwrap() < queue.find("CopyResource").unwrap());
    assert!(queue.contains("ID3D11DeviceContext_Flush"));
    let convert = function("convert_texture");
    assert!(convert.contains("nonblocking ? D3D11_MAP_FLAG_DO_NOT_WAIT : 0"));
    assert!(convert.contains("hr == DXGI_ERROR_WAS_STILL_DRAWING) return 2;"));
    let send = function("mio_encoder_send");
    assert!(send.contains("texture && (encoder->staged || encoder->retry_frame)"));
    assert!(send.contains("pts_ms = encoder->staged_pts"));
    assert!(send.contains("force_keyframe = encoder->staged_key"));
}

#[test]
fn borrowed_outputs_and_retained_padded_input_have_distinct_owners() {
    assert!(HEADER.contains("#define MIO_PACKET_PADDING 64u"));
    assert!(ADAPTER.contains("pub const INPUT_PADDING: usize = 64;"));
    assert!(!NATIVE.contains("av_memdup("));
    assert!(function("mio_encoder_receive").contains("output->data = packet->data;"));
    assert!(!ADAPTER.contains("buffer_free)(packet.data"));
    assert!(function("mio_decoder_send_owned").contains("AV_BUFFER_FLAG_READONLY"));
    let send = function("send_access_unit");
    assert!(send.contains("!av_buffer_is_writable(packet->buf)"));
    assert!(
        send.contains("memset(packet->buf->data + data_size, 0, AV_INPUT_BUFFER_PADDING_SIZE)")
    );
    let retry = function("mio_decoder_retry");
    assert!(!retry.contains("memcpy"));
    assert!(retry.find("AVERROR(EAGAIN)").unwrap() < retry.find("decoder->pending = 0").unwrap());
    assert_eq!(ADAPTER.matches(".decoder_retry)(").count(), 2);
}

#[test]
fn transport_flush_retires_only_the_candidate_and_fences_old_receipts() {
    let flush = function("mio_decoder_flush");
    assert!(flush.contains("decoder->device->data != presenter->device->data"));
    assert!(flush.contains("mio_presenter_retire_candidate(presenter)"));
    assert!(!flush.contains("committed"));
    assert!(flush.contains("decoder->generation++"));
    assert!(flush.contains("avcodec_flush_buffers(decoder->codec)"));
    assert!(function("send_access_unit").contains("{decoder->generation, seq, pts_ms}"));
    let receive = function("decoder_receive_zero_copy");
    assert!(
        receive
            .find("identity.generation != decoder->generation")
            .unwrap()
            < receive.find("output->seq").unwrap()
    );
}

#[test]
fn processor_views_are_bounded_and_retired_before_resize() {
    let convert = function("convert_texture");
    assert!(convert.contains("source == encoder->upload_texture"));
    assert!(function("blit_nv12").contains("if (vp->vp_nv12_target) vp->nv12_view = output_view"));
    let present = function("presenter_blit_and_present_frame");
    assert!(present.contains("array_slice < ARRAYSIZE(presenter->slice_views)"));
    assert!(present.contains("presenter->input_array != src_texture"));
    assert!(present.contains("presenter->backbuffer != backbuffer"));
    let release = function("presenter_release_video_processor");
    assert!(release.contains("presenter_release_inputs(presenter)"));
    assert!(release.contains("ID3D11VideoProcessorOutputView_Release(presenter->backbuffer_view)"));
    let resize = function("mio_presenter_resize");
    assert!(
        resize.find("presenter_release_video_processor").unwrap()
            < resize.find("ResizeBuffers").unwrap()
    );
}

#[test]
fn audio_frames_are_borrowed_and_capacity_is_checked_before_conversion() {
    assert!(function("mio_opus_encoder_send").contains("av_frame_make_writable"));
    assert!(function("mio_opus_encoder_receive").contains("out->data = packet->data"));
    assert!(
        function("mio_opus_decoder_receive").contains("pcm->samples = (float *)frame->data[0]")
    );
    assert!(!ADAPTER.contains("buffer_free)(pcm.samples"));
    let process = function("mio_audio_resampler_process");
    assert!(!process.contains("av_malloc"));
    assert!(process.find("capacity < out_cap").unwrap() < process.find("swr_convert(").unwrap());
    assert!(process.contains("output_pcm->samples_per_ch = (size_t)converted"));
}

#[test]
fn ffmpeg_validate_checks_d3d11va2_decoders_and_libopus() {
    let validate = function("mio_ffmpeg_validate");
    for required in [
        "\"h264\"",
        "\"hevc\"",
        "\"av1\"",
        "avcodec_find_decoder_by_name",
        "avcodec_get_hw_config",
        "AV_HWDEVICE_TYPE_D3D11VA",
        "AV_PIX_FMT_D3D11",
        "AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX",
        "avcodec_find_encoder_by_name(\"libopus\")",
        "avcodec_find_decoder_by_name(\"libopus\")",
    ] {
        assert!(
            validate.contains(required),
            "mio_ffmpeg_validate must enforce {required}"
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
    #[ignore = "requires MIOCUBE_TEST_MEDIA_RUNTIME pointing to the packaged Windows DLLs"]
    fn reusable_audio_buffers_preserve_sample_counts_and_compensation() {
        let path = std::env::var_os("MIOCUBE_TEST_MEDIA_RUNTIME").unwrap();
        let backend = HwBackend::load(std::path::Path::new(&path)).unwrap();
        let mut encoder = backend.open_opus_encoder(128_000).unwrap();
        let mut decoder = backend.open_opus_decoder().unwrap();
        let mut resampler = backend.open_audio_resampler().unwrap();
        let mut reference = backend.open_audio_resampler().unwrap();
        let mut decoded = Vec::with_capacity(1920);
        let mut output = Vec::new();
        let ptr = decoded.as_ptr();
        let mut packets = 0;
        for i in 0..8 {
            let input = vec![0.01 * i as f32; 1920];
            for packet in encoder.encode(&input, i * 960).unwrap() {
                decoder.decode_into(&packet.data, &mut decoded).unwrap();
                assert_eq!(decoded.len(), 1920);
                assert_eq!(ptr, decoded.as_ptr());
                if packets == 2 {
                    resampler.set_compensation(3, 48000).unwrap();
                    reference.set_compensation(3, 48000).unwrap();
                }
                resampler.process_into(&decoded, &mut output).unwrap();
                assert_eq!(output, reference.process(&decoded).unwrap());
                assert_eq!(resampler.delay_samples(), reference.delay_samples());
                packets += 1;
            }
        }
        assert!(packets >= 7);
        resampler.process_into(&[], &mut output).unwrap();
        assert!(output.is_empty());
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

#[test]
fn parsec_vbr_peak_and_vbv_encoder_contract_is_preserved_in_ffmpeg_bridge() {
    assert_eq!(miocube_windows_media::DEFAULT_MIN_QP, 5);
    for required in [
        "av_dict_set(options, \"usage\", \"ultralowlatency\", 0);",
        "av_dict_set(options, \"quality\", \"speed\", 0);",
        "av_dict_set(options, \"rc\", \"vbr_latency\", 0);",
        "av_dict_set(options, \"enforce_hrd\", \"1\", 0);",
        "av_dict_set(options, \"filler_data\", \"0\", 0);",
        "av_dict_set(options, \"frame_skipping\", \"0\", 0);",
        "av_dict_set(options, \"skip_frame\", \"0\", 0);",
        "uint32_t effective_min_qp = min_qp;",
        "uint64_t two_frame_vbv = (fps > 0) ? (((uint64_t)bitrate_kbps * 2000u) / (uint64_t)fps) : 0u;",
        "uint64_t amd_vbv = (uint64_t)bitrate_kbps * 40u;",
        "if (two_frame_vbv > amd_vbv) amd_vbv = two_frame_vbv;",
        "if (amd_vbv < 256000u) amd_vbv = 256000u;",
        "if (amd_vbv > 12000000u) amd_vbv = 12000000u;",
        "effective_vbv = (uint32_t)amd_vbv;",
        "context->rc_max_rate = context->bit_rate;",
        "context->qmax = (codec == MIO_CODEC_AV1) ? 255 : 51;",
        "uint32_t amd_min_qp_floor = (codec == MIO_CODEC_AV1) ? 72u : 18u;",
        "if (effective_min_qp < amd_min_qp_floor) effective_min_qp = amd_min_qp_floor;",
        "uint64_t max_au = (amd_vbv * 3u) / 4u;",
        "av_dict_set(&options, \"max_au_size\", max_au_buf, 0);",
        "context->rc_buffer_size = (int)effective_vbv;",
        "context->rc_initial_buffer_occupancy = (int)(((uint64_t)effective_vbv * 3u) / 4u);",
        "context->gop_size = (vendor == MIO_HW_VENDOR_AMD) ? 0 : gop;",
        "context->qmin = (int)effective_min_qp;",
        "av_dict_set(options, \"rc\", \"vbr\", 0);",
        "av_dict_set(options, \"tune\", \"ull\", 0);",
        "static int64_t peak_bitrate_bps(uint32_t bitrate_kbps)",
        "return (int64_t)bitrate_kbps * 1200;",
        "(uint64_t)bitrate_kbps * 125u",
        "context->rc_max_rate = peak_bitrate_bps(bitrate_kbps);",
        "encoder->codec->rc_max_rate = peak_bitrate_bps(bitrate_kbps);",
        "const uint64_t default_floor = 2000000u;",
        "const uint64_t max_vbv = 64u * 1024u * 1024u;",
        "sc_desc.BufferCount = 3;",
    ] {
        assert!(
            NATIVE.contains(required),
            "missing Parsec VBR/VBV contract line in ffmpeg_bridge.c: {required}"
        );
    }
    let open = function("open_encoder_on_device");
    assert!(
        open.find("context->rc_max_rate = peak_bitrate_bps(bitrate_kbps);")
            .unwrap()
            < open.find("if (vendor == MIO_HW_VENDOR_AMD) {").unwrap()
    );
    assert!(
        open.find("if (vendor == MIO_HW_VENDOR_AMD) {").unwrap()
            < open.find("context->rc_max_rate = context->bit_rate;").unwrap()
    );
    assert!(
        open.find("if (two_frame_vbv > amd_vbv) amd_vbv = two_frame_vbv;")
            .unwrap()
            < open.find("if (amd_vbv < 256000u) amd_vbv = 256000u;").unwrap()
    );
    assert!(
        open.find("if (vendor == MIO_HW_VENDOR_AMD) {").unwrap()
            < open
                .find("if (effective_min_qp < amd_min_qp_floor) effective_min_qp = amd_min_qp_floor;")
                .unwrap()
    );
    assert!(
        open.find("if (effective_min_qp < amd_min_qp_floor) effective_min_qp = amd_min_qp_floor;")
            .unwrap()
            < open.find("context->qmin = (int)effective_min_qp;").unwrap()
    );
    assert!(
        !open.contains("if (max_au > 9000000u)"),
        "max_au is already bounded to <= 9 Mbits by amd_vbv <= 12000000u"
    );
    let set_bitrate = function("mio_encoder_set_bitrate");
    assert!(
        set_bitrate
            .find("if (encoder->vendor == MIO_HW_VENDOR_AMD)")
            .unwrap()
            < set_bitrate
                .find("encoder->codec->rc_max_rate = peak_bitrate_bps(bitrate_kbps);")
                .unwrap()
    );
    assert!(
        !NATIVE.contains("av_dict_set(options, \"rc\", \"cbr\", 0);"),
        "strict CBR must not be configured on hardware encoders"
    );
}

#[test]
fn waitable_swapchain_drains_nonblocking_when_tearing_without_vsync() {
    let present = function("presenter_do_present");
    assert!(present.contains("if (presenter->frame_latency_waitable)"));
    assert!(present.contains("if (vsync || !presenter->allow_tearing)"));
    assert!(
        present.contains("WaitForSingleObjectEx(presenter->frame_latency_waitable, 50, FALSE);")
    );
    assert!(
        present.contains("WaitForSingleObjectEx(presenter->frame_latency_waitable, 0, FALSE);")
    );
    assert!(
        present
            .find("WaitForSingleObjectEx(presenter->frame_latency_waitable, 0, FALSE);")
            .unwrap()
            < present
                .find("IDXGISwapChain1_Present(presenter->swap_chain, sync_interval, flags)")
                .unwrap()
    );
}
