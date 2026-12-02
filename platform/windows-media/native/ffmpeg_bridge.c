// SPDX-License-Identifier: MIT
// New implementation against FFmpeg's public API and the Windows SDK.
// The RustDesk-derived configuration, LUID selection and packet mapping remain
// in the Rust adapter. This does not copy the unlicensed hwcodec implementation.
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <errno.h>
#include <limits.h>

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/buffer.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/imgutils.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>

#include "ffmpeg_bridge.h"

typedef struct MioEncoder {
    AVCodecContext *codec;
    AVBufferRef *device;
    AVBufferRef *frames;
    ID3D11VideoDevice *video_device;
    ID3D11VideoContext *video_context;
    ID3D11VideoProcessorEnumerator *processor_enum;
    ID3D11VideoProcessor *processor;
    uint32_t input_width;
    uint32_t input_height;
    uint64_t submitted;
    MioSessionInfo info;
} MioEncoder;

typedef struct MioDecoder {
    AVCodecContext *codec;
    AVBufferRef *device;
    struct SwsContext *scaler;
    MioSessionInfo info;
} MioDecoder;

typedef struct MioPacketIdentity {
    uint64_t seq;
    int64_t pts_ms;
} MioPacketIdentity;

static int fail(char *error, size_t size, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(error, size, format, arguments);
    va_end(arguments);
    return -1;
}

static int fail_av(char *error, size_t size, const char *operation, int code)
{
    char description[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(code, description, sizeof(description));
    return fail(error, size, "%s: %s (%d)", operation, description, code);
}

static int fail_hr(char *error, size_t size, const char *operation, HRESULT hr)
{
    return fail(error, size, "%s: HRESULT 0x%08lx", operation, (unsigned long)hr);
}

static enum AVCodecID codec_id(int codec)
{
    switch (codec) {
    case 0: return AV_CODEC_ID_H264;
    case 1: return AV_CODEC_ID_HEVC;
    case 2: return AV_CODEC_ID_AV1;
    default: return AV_CODEC_ID_NONE;
    }
}

static const char *encoder_name(int codec)
{
    switch (codec) {
    case 0: return "h264_amf";
    case 1: return "hevc_amf";
    case 2: return "av1_amf";
    default: return NULL;
    }
}

static const char *decoder_name(int codec)
{
    switch (codec) {
    case 0: return "h264";
    case 1: return "hevc";
    case 2: return "av1";
    default: return NULL;
    }
}

uint32_t mio_ffmpeg_bridge_abi(void) { return 1; }
const char *mio_ffmpeg_configuration(void) { return avcodec_configuration(); }
const char *mio_ffmpeg_license(void) { return avcodec_license(); }
void mio_buffer_free(void *data) { av_free(data); }

int mio_ffmpeg_validate(char *error, size_t size)
{
    if ((avcodec_version() >> 16) != LIBAVCODEC_VERSION_MAJOR ||
        (avutil_version() >> 16) != LIBAVUTIL_VERSION_MAJOR ||
        (swscale_version() >> 16) != LIBSWSCALE_VERSION_MAJOR)
        return fail(error, size, "FFmpeg DLL ABI does not match the bridge headers");
    if (strncmp(avcodec_license(), "LGPL", 4) ||
        strncmp(avutil_license(), "LGPL", 4) ||
        strncmp(swscale_license(), "LGPL", 4))
        return fail(error, size, "this experiment requires the fixed LGPL shared FFmpeg build");
    return 0;
}

static int describe_device(ID3D11Device *device, MioSessionInfo *info,
                           char *error, size_t size)
{
    IDXGIDevice *dxgi_device = NULL;
    IDXGIAdapter *adapter = NULL;
    IDXGIAdapter1 *adapter1 = NULL;
    DXGI_ADAPTER_DESC1 desc;
    HRESULT hr = ID3D11Device_QueryInterface(device, &IID_IDXGIDevice, (void **)&dxgi_device);
    if (FAILED(hr)) return fail_hr(error, size, "D3D11 QueryInterface IDXGIDevice", hr);
    hr = IDXGIDevice_GetAdapter(dxgi_device, &adapter);
    IDXGIDevice_Release(dxgi_device);
    if (FAILED(hr)) return fail_hr(error, size, "DXGI GetAdapter", hr);
    hr = IDXGIAdapter_QueryInterface(adapter, &IID_IDXGIAdapter1, (void **)&adapter1);
    IDXGIAdapter_Release(adapter);
    if (FAILED(hr)) return fail_hr(error, size, "DXGI QueryInterface IDXGIAdapter1", hr);
    hr = IDXGIAdapter1_GetDesc1(adapter1, &desc);
    IDXGIAdapter1_Release(adapter1);
    if (FAILED(hr)) return fail_hr(error, size, "DXGI GetDesc1", hr);
    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)
        return fail(error, size, "a software D3D11 adapter is forbidden");
    info->adapter_luid = ((int64_t)desc.AdapterLuid.HighPart << 32) | desc.AdapterLuid.LowPart;
    info->vendor_id = desc.VendorId;
    info->device_id = desc.DeviceId;
    WideCharToMultiByte(CP_UTF8, 0, desc.Description, -1, info->adapter_name,
                        sizeof(info->adapter_name), NULL, NULL);
    snprintf(info->ffmpeg_version, sizeof(info->ffmpeg_version), "%s", av_version_info());
    return 0;
}

static AVBufferRef *wrap_device(ID3D11Device *device, char *error, size_t size)
{
    AVBufferRef *reference = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!reference) { fail(error, size, "allocate D3D11VA device context"); return NULL; }
    AVHWDeviceContext *context = (AVHWDeviceContext *)reference->data;
    AVD3D11VADeviceContext *d3d = context->hwctx;
    ID3D11Device_AddRef(device);
    d3d->device = device;
    int result = av_hwdevice_ctx_init(reference);
    if (result < 0) {
        fail_av(error, size, "initialize D3D11VA device context", result);
        av_buffer_unref(&reference);
        return NULL;
    }
    return reference;
}

static AVD3D11VADeviceContext *device_context(AVBufferRef *reference)
{
    AVHWDeviceContext *context = (AVHWDeviceContext *)reference->data;
    return context->hwctx;
}

static int create_processor(MioEncoder *encoder, uint32_t fps, char *error, size_t size)
{
    AVD3D11VADeviceContext *d3d = device_context(encoder->device);
    HRESULT hr = ID3D11Device_QueryInterface(d3d->device, &IID_ID3D11VideoDevice,
                                           (void **)&encoder->video_device);
    if (FAILED(hr)) return fail_hr(error, size, "D3D11 video device", hr);
    hr = ID3D11DeviceContext_QueryInterface(d3d->device_context, &IID_ID3D11VideoContext,
                                          (void **)&encoder->video_context);
    if (FAILED(hr)) return fail_hr(error, size, "D3D11 video context", hr);
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc = {0};
    desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
    desc.InputFrameRate.Numerator = fps;
    desc.InputFrameRate.Denominator = 1;
    desc.InputWidth = encoder->input_width;
    desc.InputHeight = encoder->input_height;
    desc.OutputFrameRate = desc.InputFrameRate;
    desc.OutputWidth = encoder->info.visible_width;
    desc.OutputHeight = encoder->info.visible_height;
    desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
    hr = ID3D11VideoDevice_CreateVideoProcessorEnumerator(encoder->video_device, &desc,
                                                        &encoder->processor_enum);
    if (FAILED(hr)) return fail_hr(error, size, "create GPU color/scale enumerator", hr);
    UINT support = 0;
    hr = ID3D11VideoProcessorEnumerator_CheckVideoProcessorFormat(encoder->processor_enum,
                DXGI_FORMAT_B8G8R8A8_UNORM, &support);
    if (FAILED(hr) || !(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT))
        return fail(error, size, "D3D11 video processor does not accept desktop BGRA8");
    hr = ID3D11VideoProcessorEnumerator_CheckVideoProcessorFormat(encoder->processor_enum,
                DXGI_FORMAT_NV12, &support);
    if (FAILED(hr) || !(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT))
        return fail(error, size, "D3D11 video processor does not produce NV12");
    hr = ID3D11VideoDevice_CreateVideoProcessor(encoder->video_device, encoder->processor_enum,
                                               0, &encoder->processor);
    if (FAILED(hr)) return fail_hr(error, size, "create GPU video processor", hr);
    RECT source = {0, 0, encoder->input_width, encoder->input_height};
    RECT destination = {0, 0, encoder->info.visible_width, encoder->info.visible_height};
    ID3D11VideoContext_VideoProcessorSetStreamSourceRect(encoder->video_context,
        encoder->processor, 0, TRUE, &source);
    ID3D11VideoContext_VideoProcessorSetStreamDestRect(encoder->video_context,
        encoder->processor, 0, TRUE, &destination);
    ID3D11VideoContext_VideoProcessorSetOutputTargetRect(encoder->video_context,
        encoder->processor, TRUE, &destination);
    ID3D11VideoContext_VideoProcessorSetStreamFrameFormat(encoder->video_context,
        encoder->processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
    ID3D11VideoContext_VideoProcessorSetStreamAutoProcessingMode(encoder->video_context,
        encoder->processor, 0, FALSE);
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE input = {0}, output = {0};
    input.RGB_Range = 0;
    input.YCbCr_Matrix = 1;
    input.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
    output.YCbCr_Matrix = 1;
    output.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
    ID3D11VideoContext_VideoProcessorSetStreamColorSpace(encoder->video_context,
        encoder->processor, 0, &input);
    ID3D11VideoContext_VideoProcessorSetOutputColorSpace(encoder->video_context,
        encoder->processor, &output);
    return 0;
}

static int convert_texture(MioEncoder *encoder, ID3D11Texture2D *source,
                           AVFrame *frame, char *error, size_t size)
{
    AVD3D11VADeviceContext *d3d = device_context(encoder->device);
    ID3D11Device *actual = NULL;
    ID3D11Texture2D_GetDevice(source, &actual);
    int same_device = actual == d3d->device;
    if (actual) ID3D11Device_Release(actual);
    if (!same_device) return fail(error, size, "capture texture belongs to another D3D11 device");
    D3D11_TEXTURE2D_DESC source_desc;
    ID3D11Texture2D_GetDesc(source, &source_desc);
    if (source_desc.Width != encoder->input_width || source_desc.Height != encoder->input_height ||
        source_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM)
        return fail(error, size, "capture texture geometry or format changed; reopen encoder");
    int result = av_hwframe_get_buffer(encoder->frames, frame, 0);
    if (result < 0) return fail_av(error, size, "allocate encoder-owned D3D11 NV12 frame", result);
    ID3D11VideoProcessorInputView *input_view = NULL;
    ID3D11VideoProcessorOutputView *output_view = NULL;
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC input = {0};
    input.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
    HRESULT hr = ID3D11VideoDevice_CreateVideoProcessorInputView(encoder->video_device,
        (ID3D11Resource *)source, encoder->processor_enum, &input, &input_view);
    if (FAILED(hr)) return fail_hr(error, size, "create desktop GPU input view", hr);
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC output = {0};
    output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
    hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(encoder->video_device,
        (ID3D11Resource *)frame->data[0], encoder->processor_enum, &output, &output_view);
    if (FAILED(hr)) {
        ID3D11VideoProcessorInputView_Release(input_view);
        return fail_hr(error, size, "create NV12 GPU output view", hr);
    }
    D3D11_VIDEO_PROCESSOR_STREAM stream = {0};
    stream.Enable = TRUE;
    stream.pInputSurface = input_view;
    d3d->lock(d3d->lock_ctx);
    hr = ID3D11VideoContext_VideoProcessorBlt(encoder->video_context,
        encoder->processor, output_view, 0, 1, &stream);
    d3d->unlock(d3d->lock_ctx);
    ID3D11VideoProcessorOutputView_Release(output_view);
    ID3D11VideoProcessorInputView_Release(input_view);
    if (FAILED(hr)) return fail_hr(error, size, "GPU BGRA-to-NV12 video processor", hr);
    return 0;
}

void *mio_encoder_open(void *device, int codec, uint32_t input_width, uint32_t input_height,
    uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_kbps, int32_t gop,
    MioSessionInfo *info, char *error, size_t size)
{
    MioEncoder *encoder = av_mallocz(sizeof(*encoder));
    AVDictionary *options = NULL;
    if (!encoder) { fail(error, size, "allocate encoder"); return NULL; }
    encoder->info.codec = codec;
    encoder->input_width = input_width;
    encoder->input_height = input_height;
    encoder->info.visible_width = width;
    encoder->info.visible_height = height;
    encoder->info.coded_width = width;
    encoder->info.coded_height = height + (codec == 2 && width == 1920 && height == 1080 ? 2 : 0);
    if (describe_device(device, &encoder->info, error, size) < 0) goto failed;
    if (encoder->info.vendor_id != 0x1002) {
        fail(error, size, "the selected AMF backend requires the physical AMD capture adapter");
        goto failed;
    }
    const AVCodec *implementation = avcodec_find_encoder_by_name(encoder_name(codec));
    if (!implementation || implementation->id != codec_id(codec)) {
        fail(error, size, "fixed FFmpeg build has no requested AMF encoder"); goto failed;
    }
    encoder->device = wrap_device(device, error, size);
    if (!encoder->device) goto failed;
    encoder->frames = av_hwframe_ctx_alloc(encoder->device);
    if (!encoder->frames) { fail(error, size, "allocate hardware frame context"); goto failed; }
    AVHWFramesContext *frames = (AVHWFramesContext *)encoder->frames->data;
    frames->format = AV_PIX_FMT_D3D11;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = width;
    frames->height = height;
    frames->initial_pool_size = 0;
    ((AVD3D11VAFramesContext *)frames->hwctx)->BindFlags = D3D11_BIND_RENDER_TARGET;
    int result = av_hwframe_ctx_init(encoder->frames);
    if (result < 0) { fail_av(error, size, "initialize D3D11 NV12 frame context", result); goto failed; }
    if (create_processor(encoder, fps, error, size) < 0) goto failed;
    encoder->codec = avcodec_alloc_context3(implementation);
    if (!encoder->codec) { fail(error, size, "allocate AMF codec context"); goto failed; }
    AVCodecContext *context = encoder->codec;
    context->width = width;
    context->height = height;
    context->time_base = (AVRational){1, 1000};
    context->framerate = (AVRational){fps, 1};
    context->bit_rate = (int64_t)bitrate_kbps * 1000;
    context->rc_max_rate = context->bit_rate;
    context->gop_size = gop;
    context->max_b_frames = 0;
    context->pix_fmt = AV_PIX_FMT_D3D11;
    context->hw_frames_ctx = av_buffer_ref(encoder->frames);
    context->hw_device_ctx = av_buffer_ref(encoder->device);
    context->flags |= AV_CODEC_FLAG_LOW_DELAY;
    context->color_range = AVCOL_RANGE_MPEG;
    context->colorspace = AVCOL_SPC_BT709;
    context->color_primaries = AVCOL_PRI_BT709;
    context->color_trc = AVCOL_TRC_BT709;
    av_dict_set(&options, "usage", "ultralowlatency", 0);
    av_dict_set(&options, "rc", "cbr", 0);
    av_dict_set(&options, "async_depth", "1", 0);
    av_dict_set(&options, "bf", "0", 0);
    av_dict_set(&options, "forced_idr", "1", 0);
    if (codec == 2) {
        av_dict_set(&options, "align", "1080p", 0);
        av_dict_set(&options, "header_insertion_mode", "frame", 0);
        snprintf(encoder->info.alignment, sizeof(encoder->info.alignment), "1080p");
    } else if (codec == 1) {
        av_dict_set(&options, "header_insertion_mode", "idr", 0);
    }
    result = avcodec_open2(context, implementation, &options);
    if (result < 0) { fail_av(error, size, "open hardware AMF encoder", result); goto failed; }
    if (av_dict_count(options)) {
        fail(error, size, "FFmpeg left a required AMF option unconsumed"); goto failed;
    }
    av_dict_free(&options);
    snprintf(encoder->info.implementation, sizeof(encoder->info.implementation), "%s", implementation->name);
    snprintf(encoder->info.hardware_format, sizeof(encoder->info.hardware_format), "d3d11/nv12");
    *info = encoder->info;
    return encoder;
failed:
    av_dict_free(&options);
    mio_encoder_close(encoder);
    return NULL;
}

int mio_encoder_send(void *opaque, void *texture, int64_t pts_ms,
                     int force_keyframe, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    AVFrame *frame = av_frame_alloc();
    if (!frame) return fail(error, size, "allocate encoder frame");
    if (convert_texture(encoder, texture, frame, error, size) < 0) {
        av_frame_free(&frame); return -1;
    }
    frame->pts = pts_ms;
    frame->time_base = (AVRational){1, 1000};
    frame->color_range = AVCOL_RANGE_MPEG;
    frame->colorspace = AVCOL_SPC_BT709;
    frame->color_primaries = AVCOL_PRI_BT709;
    frame->color_trc = AVCOL_TRC_BT709;
    if (force_keyframe || encoder->submitted % encoder->codec->gop_size == 0)
        frame->pict_type = AV_PICTURE_TYPE_I;
    int result = avcodec_send_frame(encoder->codec, frame);
    av_frame_free(&frame);
    if (result == AVERROR(EAGAIN)) return 1;
    if (result < 0) return fail_av(error, size, "submit D3D11 hardware frame", result);
    encoder->submitted++;
    return 0;
}

int mio_encoder_receive(void *opaque, MioPacket *output, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    AVPacket *packet = av_packet_alloc();
    if (!packet) return fail(error, size, "allocate encoded packet");
    int result = avcodec_receive_packet(encoder->codec, packet);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_packet_free(&packet); return 1;
    }
    if (result < 0) { av_packet_free(&packet); return fail_av(error, size, "receive hardware packet", result); }
    output->data = av_memdup(packet->data, packet->size);
    output->size = packet->size;
    output->pts_ms = packet->pts;
    output->key = !!(packet->flags & AV_PKT_FLAG_KEY);
    av_packet_free(&packet);
    if (!output->data) return fail(error, size, "copy encoded packet");
    return 0;
}

void mio_encoder_close(void *opaque)
{
    MioEncoder *encoder = opaque;
    if (!encoder) return;
    avcodec_free_context(&encoder->codec);
    if (encoder->processor) ID3D11VideoProcessor_Release(encoder->processor);
    if (encoder->processor_enum) ID3D11VideoProcessorEnumerator_Release(encoder->processor_enum);
    if (encoder->video_context) ID3D11VideoContext_Release(encoder->video_context);
    if (encoder->video_device) ID3D11VideoDevice_Release(encoder->video_device);
    av_buffer_unref(&encoder->frames);
    av_buffer_unref(&encoder->device);
    av_free(encoder);
}

static enum AVPixelFormat hardware_only_format(AVCodecContext *context,
                                               const enum AVPixelFormat *formats)
{
    (void)context;
    for (const enum AVPixelFormat *format = formats; *format != AV_PIX_FMT_NONE; format++)
        if (*format == AV_PIX_FMT_D3D11) return *format;
    return AV_PIX_FMT_NONE;
}

static ID3D11Device *local_hardware_device(char *error, size_t size)
{
    IDXGIFactory1 *factory = NULL;
    HRESULT hr = CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory);
    if (FAILED(hr)) { fail_hr(error, size, "create decoder DXGI factory", hr); return NULL; }
    ID3D11Device *device = NULL;
    for (UINT index = 0; ; index++) {
        IDXGIAdapter1 *adapter = NULL;
        hr = IDXGIFactory1_EnumAdapters1(factory, index, &adapter);
        if (hr == DXGI_ERROR_NOT_FOUND) break;
        if (FAILED(hr)) { fail_hr(error, size, "enumerate local decoder adapter", hr); break; }
        DXGI_ADAPTER_DESC1 desc;
        hr = IDXGIAdapter1_GetDesc1(adapter, &desc);
        if (FAILED(hr)) { IDXGIAdapter1_Release(adapter); fail_hr(error, size, "describe decoder adapter", hr); break; }
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) { IDXGIAdapter1_Release(adapter); continue; }
        hr = D3D11CreateDevice((IDXGIAdapter *)adapter, D3D_DRIVER_TYPE_UNKNOWN, NULL,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            NULL, 0, D3D11_SDK_VERSION, &device, NULL, NULL);
        IDXGIAdapter1_Release(adapter);
        if (FAILED(hr)) fail_hr(error, size, "create physical decoder D3D11 device", hr);
        break;
    }
    IDXGIFactory1_Release(factory);
    if (!device && !error[0]) fail(error, size, "no physical decoder adapter");
    return device;
}

void *mio_decoder_open(int codec, MioSessionInfo *info, char *error, size_t size)
{
    MioDecoder *decoder = av_mallocz(sizeof(*decoder));
    if (!decoder) { fail(error, size, "allocate decoder"); return NULL; }
    decoder->info.codec = codec;
    const AVCodec *implementation = avcodec_find_decoder_by_name(decoder_name(codec));
    if (!implementation || implementation->id != codec_id(codec)) {
        fail(error, size, "fixed FFmpeg build has no requested native decoder"); goto failed;
    }
    int supports_d3d11 = 0;
    for (int index = 0; ; index++) {
        const AVCodecHWConfig *config = avcodec_get_hw_config(implementation, index);
        if (!config) break;
        if (config->device_type == AV_HWDEVICE_TYPE_D3D11VA &&
            config->pix_fmt == AV_PIX_FMT_D3D11 &&
            (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) supports_d3d11 = 1;
    }
    if (!supports_d3d11) { fail(error, size, "decoder has no D3D11 hardware configuration"); goto failed; }
    ID3D11Device *device = local_hardware_device(error, size);
    if (!device) goto failed;
    int result = describe_device(device, &decoder->info, error, size);
    if (result == 0) decoder->device = wrap_device(device, error, size);
    ID3D11Device_Release(device);
    if (result < 0 || !decoder->device) goto failed;
    decoder->codec = avcodec_alloc_context3(implementation);
    if (!decoder->codec) { fail(error, size, "allocate D3D11 decoder context"); goto failed; }
    decoder->codec->hw_device_ctx = av_buffer_ref(decoder->device);
    decoder->codec->get_format = hardware_only_format;
    decoder->codec->thread_count = 1;
    decoder->codec->flags |= AV_CODEC_FLAG_LOW_DELAY | AV_CODEC_FLAG_COPY_OPAQUE;
    decoder->codec->pkt_timebase = (AVRational){1, 1000};
    result = avcodec_open2(decoder->codec, implementation, NULL);
    if (result < 0) { fail_av(error, size, "open hardware-only D3D11 decoder", result); goto failed; }
    snprintf(decoder->info.implementation, sizeof(decoder->info.implementation), "%s/d3d11va", implementation->name);
    snprintf(decoder->info.hardware_format, sizeof(decoder->info.hardware_format), "d3d11");
    *info = decoder->info;
    return decoder;
failed:
    mio_decoder_close(decoder);
    return NULL;
}

int mio_decoder_send(void *opaque, const uint8_t *data, size_t data_size,
                     uint64_t seq, int64_t pts_ms, char *error, size_t size)
{
    MioDecoder *decoder = opaque;
    if (data_size > INT_MAX) return fail(error, size, "encoded access unit exceeds FFmpeg packet range");
    AVPacket *packet = av_packet_alloc();
    if (!packet) return fail(error, size, "allocate decoder packet");
    int result = av_new_packet(packet, (int)data_size);
    if (result < 0) { av_packet_free(&packet); return fail_av(error, size, "allocate decoder packet bytes", result); }
    memcpy(packet->data, data, data_size);
    packet->pts = packet->dts = pts_ms;
    packet->time_base = (AVRational){1, 1000};
    packet->opaque_ref = av_buffer_alloc(sizeof(MioPacketIdentity));
    if (!packet->opaque_ref) { av_packet_free(&packet); return fail(error, size, "allocate decoded-frame identity"); }
    MioPacketIdentity identity = {seq, pts_ms};
    memcpy(packet->opaque_ref->data, &identity, sizeof(identity));
    result = avcodec_send_packet(decoder->codec, packet);
    av_packet_free(&packet);
    if (result == AVERROR(EAGAIN)) return 1;
    if (result < 0) return fail_av(error, size, "submit compressed access unit", result);
    return 0;
}

int mio_decoder_receive(void *opaque, MioDecodedFrame *output,
                        MioSessionInfo *info, char *error, size_t size)
{
    MioDecoder *decoder = opaque;
    AVFrame *hardware = av_frame_alloc();
    AVFrame *cpu = av_frame_alloc();
    if (!hardware || !cpu) {
        av_frame_free(&hardware); av_frame_free(&cpu); return fail(error, size, "allocate decoder frames");
    }
    int result = avcodec_receive_frame(decoder->codec, hardware);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_frame_free(&hardware); av_frame_free(&cpu); return 1;
    }
    if (result < 0) { fail_av(error, size, "receive hardware decoded frame", result); goto failed; }
    if (hardware->format != AV_PIX_FMT_D3D11 || !hardware->hw_frames_ctx || !hardware->data[0]) {
        fail(error, size, "decoder returned a software or non-D3D11 frame; forbidden"); goto failed;
    }
    if (!hardware->opaque_ref || hardware->opaque_ref->size != sizeof(MioPacketIdentity)) {
        fail(error, size, "decoder did not preserve the access-unit sequence identity"); goto failed;
    }
    MioPacketIdentity identity;
    memcpy(&identity, hardware->opaque_ref->data, sizeof(identity));
    ID3D11Texture2D *texture = (ID3D11Texture2D *)hardware->data[0];
    D3D11_TEXTURE2D_DESC desc;
    ID3D11Texture2D_GetDesc(texture, &desc);
    ID3D11Device *actual = NULL;
    ID3D11Texture2D_GetDevice(texture, &actual);
    int same_device = actual == device_context(decoder->device)->device;
    if (actual) ID3D11Device_Release(actual);
    if (!same_device) { fail(error, size, "decoded D3D11 texture belongs to another device"); goto failed; }
    output->hardware.adapter_luid = decoder->info.adapter_luid;
    output->hardware.texture_width = desc.Width;
    output->hardware.texture_height = desc.Height;
    output->hardware.visible_width = hardware->width;
    output->hardware.visible_height = hardware->height;
    AVHWFramesContext *frame_context = (AVHWFramesContext *)hardware->hw_frames_ctx->data;
    snprintf(output->hardware.format, sizeof(output->hardware.format), "d3d11/%s",
             av_get_pix_fmt_name(frame_context->sw_format));
    // This is readback of an already-proven hardware frame, not software decoding.
    result = av_hwframe_transfer_data(cpu, hardware, 0);
    if (result < 0) { fail_av(error, size, "read back hardware decoded frame", result); goto failed; }
    output->width = hardware->width;
    output->height = hardware->height;
    output->stride = output->width * 4;
    output->size = (size_t)output->stride * output->height;
    output->data = av_malloc(output->size);
    if (!output->data) { fail(error, size, "allocate owned decoded BGRA pixels"); goto failed; }
    decoder->scaler = sws_getCachedContext(decoder->scaler, output->width, output->height,
        cpu->format, output->width, output->height, AV_PIX_FMT_BGRA, SWS_BILINEAR,
        NULL, NULL, NULL);
    if (!decoder->scaler) { fail(error, size, "create NV12-to-BGRA readback converter"); goto failed; }
    const int *coefficients = sws_getCoefficients(SWS_CS_ITU709);
    sws_setColorspaceDetails(decoder->scaler, coefficients, hardware->color_range == AVCOL_RANGE_JPEG,
                            coefficients, 1, 0, 1 << 16, 1 << 16);
    uint8_t *destination[4] = {output->data, NULL, NULL, NULL};
    int strides[4] = {output->stride, 0, 0, 0};
    result = sws_scale(decoder->scaler, (const uint8_t *const *)cpu->data,
        cpu->linesize, 0, output->height, destination, strides);
    if (result != (int)output->height) { fail(error, size, "incomplete decoded BGRA readback"); goto failed; }
    output->seq = identity.seq;
    output->pts_ms = identity.pts_ms;
    decoder->info.visible_width = output->width;
    decoder->info.visible_height = output->height;
    decoder->info.coded_width = decoder->codec->coded_width;
    decoder->info.coded_height = decoder->codec->coded_height;
    snprintf(decoder->info.hardware_format, sizeof(decoder->info.hardware_format), "%s", output->hardware.format);
    *info = decoder->info;
    av_frame_free(&hardware);
    av_frame_free(&cpu);
    return 0;
failed:
    av_freep(&output->data);
    av_frame_free(&hardware);
    av_frame_free(&cpu);
    return -1;
}

void mio_decoder_close(void *opaque)
{
    MioDecoder *decoder = opaque;
    if (!decoder) return;
    avcodec_free_context(&decoder->codec);
    av_buffer_unref(&decoder->device);
    sws_freeContext(decoder->scaler);
    av_free(decoder);
}
