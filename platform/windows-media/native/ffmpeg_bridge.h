// SPDX-License-Identifier: MIT
// MioCube's public-FFmpeg bridge. No rustdesk-org/hwcodec implementation is used.
#ifndef MIOCUBE_FFMPEG_BRIDGE_H
#define MIOCUBE_FFMPEG_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef _WIN32
#define MIO_EXPORT __declspec(dllexport)
#else
#define MIO_EXPORT
#endif

#define MIO_CODEC_H264 0
#define MIO_CODEC_HEVC 1
#define MIO_CODEC_AV1 2

typedef struct MioSessionInfo {
    int32_t codec;
    int64_t adapter_luid;
    uint32_t vendor_id;
    uint32_t device_id;
    uint32_t visible_width;
    uint32_t visible_height;
    uint32_t coded_width;
    uint32_t coded_height;
    char adapter_name[256];
    char implementation[64];
    char ffmpeg_version[128];
    char hardware_format[32];
    char alignment[32];
} MioSessionInfo;

/* Video/Opus receive outputs borrow the session's AVPacket or PCM frame
 * until the next receive/reset/close. Never pass them to mio_buffer_free;
 * only diagnostic MioDecodedFrame.data transfers ownership. */
typedef struct MioPacket {
    const uint8_t *data;
    size_t size;
    int64_t pts_ms;
    int32_t key;
} MioPacket;

typedef struct MioFrameEvidence {
    int64_t adapter_luid;
    uint32_t texture_width;
    uint32_t texture_height;
    uint32_t visible_width;
    uint32_t visible_height;
    char format[32];
} MioFrameEvidence;

typedef struct MioDecodedFrame {
    uint8_t *data;
    size_t size;
    uint64_t seq;
    int64_t pts_ms;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    MioFrameEvidence hardware;
} MioDecodedFrame;

typedef struct MioPresenterInfo {
    int64_t adapter_luid;
    uint32_t vendor_id;
    uint32_t device_id;
    uint32_t allow_tearing;
    uint32_t width;
    uint32_t height;
    char adapter_name[256];
    char ffmpeg_version[128];
} MioPresenterInfo;

typedef struct MioPresentResult {
    uint64_t seq;
    int64_t pts_ms;
    uint32_t visible_width;
    uint32_t visible_height;
    uint32_t coded_width;
    uint32_t coded_height;
    uint32_t presented;
    uint32_t present_us;
    MioFrameEvidence hardware;
} MioPresentResult;

#define MIO_FFMPEG_BRIDGE_ABI 8u

/* Video opens return MIO_OK and an owned handle, or a negative status and
 * a NULL handle. Runtime calls use the same faults; positive results remain
 * operation-specific (e.g. send/receive needs more input or output).
 * The optional diagnostic buffer never determines the status. */
#define MIO_OK                0
#define MIO_ERR_INTERNAL     (-1)
#define MIO_ERR_DEVICE_LOST  (-2)
#define MIO_ERR_UNSUPPORTED  (-3)
#define MIO_ERR_INVALID_ARG  (-4)

typedef struct MioAudioPacket {
    const uint8_t *data;
    size_t size;
    int64_t pts_samples;
} MioAudioPacket;

typedef struct MioAudioPcm {
    float *samples;
    size_t samples_per_ch;
    uint32_t channels;
    uint32_t sample_rate;
} MioAudioPcm;

MIO_EXPORT uint32_t mio_ffmpeg_bridge_abi(void);
MIO_EXPORT const char *mio_ffmpeg_configuration(void);
MIO_EXPORT const char *mio_ffmpeg_license(void);
MIO_EXPORT int mio_ffmpeg_validate(char *error, size_t error_size);
MIO_EXPORT void mio_buffer_free(void *data);

MIO_EXPORT int mio_encoder_open(void *device, int codec,
    uint32_t input_width, uint32_t input_height, uint32_t width, uint32_t height,
    uint32_t fps, uint32_t bitrate_kbps, uint32_t vbv_buffer_bits, int32_t gop,
    uint32_t min_qp, int same_adapter_only, MioSessionInfo *info, void **out, char *error, size_t error_size);
MIO_EXPORT int mio_encoder_set_bitrate(void *encoder,
    uint32_t bitrate_kbps, uint32_t vbv_buffer_bits,
    char *error, size_t error_size);
/* One transfer at a time. nonblocking=1 returns 2 for a pending GPU copy;
 * poll with NULL texture. After 1 drain packets and retry with NULL texture.
 * PTS and force_keyframe are latched at submission. */
MIO_EXPORT int mio_encoder_send(void *encoder, void *texture, int64_t pts_ms,
    int force_keyframe, int nonblocking, char *error, size_t error_size);
MIO_EXPORT int mio_encoder_receive(void *encoder, MioPacket *packet,
    char *error, size_t error_size);
MIO_EXPORT void mio_encoder_close(void *encoder);

MIO_EXPORT int mio_decoder_open(int codec, MioSessionInfo *info,
    void **out, char *error, size_t error_size);
MIO_EXPORT int mio_decoder_send(void *decoder, const uint8_t *data, size_t size,
    uint64_t seq, int64_t pts_ms, char *error, size_t error_size);
/* Owned send consumes the padded payload even on failure. release(owner, data)
 * runs exactly once, possibly on an FFmpeg thread, after the last reference. */
#define MIO_PACKET_PADDING 64u
typedef void (*MioReleasePacket)(void *owner, uint8_t *data);
MIO_EXPORT int mio_decoder_send_owned(void *decoder, uint8_t *data, size_t size,
    uint64_t seq, int64_t pts_ms, MioReleasePacket release, void *owner,
    char *error, size_t error_size);
/* send == 1: drain and retry the retained packet, not a second copy. */
MIO_EXPORT int mio_decoder_retry(void *decoder, char *error, size_t error_size);
MIO_EXPORT int mio_decoder_flush(void *decoder, void *presenter, char *error, size_t error_size);
MIO_EXPORT int mio_decoder_receive(void *decoder, MioDecodedFrame *frame,
    MioSessionInfo *info, char *error, size_t error_size);
MIO_EXPORT void mio_decoder_close(void *decoder);

MIO_EXPORT int mio_presenter_open(void *hwnd, uint32_t width, uint32_t height,
    MioPresenterInfo *info, void **out, char *error, size_t error_size);
MIO_EXPORT int mio_presenter_resize(void *presenter, uint32_t width, uint32_t height,
    char *error, size_t error_size);
MIO_EXPORT int mio_presenter_set_expected_size(void *presenter, uint32_t width, uint32_t height,
    char *error, size_t error_size);
MIO_EXPORT void mio_presenter_retire_candidate(void *presenter);
MIO_EXPORT int mio_presenter_present_candidate(void *presenter, int vsync,
    MioPresentResult *result, char *error, size_t error_size);
MIO_EXPORT int mio_presenter_repaint(void *presenter, int vsync,
    char *error, size_t error_size);
MIO_EXPORT int mio_presenter_clear(void *presenter, int vsync,
    char *error, size_t error_size);
MIO_EXPORT int mio_presenter_recover(void *presenter, uint32_t width, uint32_t height,
    MioPresenterInfo *info, char *error, size_t error_size);
MIO_EXPORT void mio_presenter_close(void *presenter);

MIO_EXPORT int mio_decoder_open_with_presenter(void *presenter, int codec,
    MioSessionInfo *info, void **out, char *error, size_t error_size);
MIO_EXPORT int mio_decoder_receive_present(void *decoder, void *presenter,
    int vsync, MioPresentResult *result, MioSessionInfo *info,
    char *error, size_t error_size);
MIO_EXPORT int mio_decoder_receive_only(void *decoder, void *presenter,
    MioPresentResult *result, MioSessionInfo *info,
    char *error, size_t error_size);

MIO_EXPORT void *mio_opus_encoder_open(uint32_t sample_rate, uint32_t channels,
    uint32_t bitrate_bps, uint32_t *out_frame_samples,
    char *error, size_t error_size);
MIO_EXPORT int mio_opus_encoder_send(void *encoder, const float *interleaved_pcm,
    size_t samples_per_ch, int64_t pts_samples, char *error, size_t error_size);
MIO_EXPORT int mio_opus_encoder_receive(void *encoder, MioAudioPacket *packet,
    char *error, size_t error_size);
MIO_EXPORT void mio_opus_encoder_close(void *encoder);

MIO_EXPORT void *mio_opus_decoder_open(uint32_t sample_rate, uint32_t channels,
    char *error, size_t error_size);
MIO_EXPORT int mio_opus_decoder_send(void *decoder, const uint8_t *data, size_t size,
    char *error, size_t error_size);
MIO_EXPORT int mio_opus_decoder_receive(void *decoder, MioAudioPcm *pcm,
    char *error, size_t error_size);
MIO_EXPORT void mio_opus_decoder_reset(void *decoder);
MIO_EXPORT void mio_opus_decoder_close(void *decoder);

MIO_EXPORT void *mio_audio_resampler_open(uint32_t sample_rate, uint32_t channels,
    char *error, size_t error_size);
MIO_EXPORT int mio_audio_resampler_set_compensation(void *resampler,
    int32_t sample_delta, int32_t compensation_distance,
    char *error, size_t error_size);
/* Caller supplies stereo samples and capacity per channel in output_pcm.
 * Returns 1 with required capacity (input not consumed), or 0 with actual count. */
MIO_EXPORT int mio_audio_resampler_process(void *resampler,
    const float *input_pcm, size_t input_samples_per_ch,
    MioAudioPcm *output_pcm, char *error, size_t error_size);
MIO_EXPORT int64_t mio_audio_resampler_delay(void *resampler);
MIO_EXPORT void mio_audio_resampler_close(void *resampler);

#endif
