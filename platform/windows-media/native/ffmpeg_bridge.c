// SPDX-License-Identifier: MIT
// New implementation against FFmpeg's public API and the Windows SDK.
// The RustDesk-derived configuration, LUID selection and packet mapping remain
// in the Rust adapter. This does not copy the unlicensed hwcodec implementation.
#define COBJMACROS
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <d3d10.h>
#include <d3d11.h>
#include <dxgi1_2.h>
#include <dxgi1_3.h>
#include <dxgi1_5.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <limits.h>

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/buffer.h>
#include <libavutil/channel_layout.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/imgutils.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/pixdesc.h>
#include <libavutil/samplefmt.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

#include "ffmpeg_bridge.h"

#define MIO_VENDOR_AMD    0x1002u
#define MIO_VENDOR_NVIDIA 0x10DEu
#define MIO_VENDOR_INTEL  0x8086u
#define MIO_MAX_ADAPTERS  16
#define MIO_QSV_POOL_SIZE 16

typedef enum {
    MIO_HW_VENDOR_NONE = 0,
    MIO_HW_VENDOR_AMD = 1,
    MIO_HW_VENDOR_NVIDIA = 2,
    MIO_HW_VENDOR_INTEL = 3,
} MioHwVendor;

/* Diagnostic builds only. Count new views, not cached lookups; exclude
 * frame pacing, lock contention and Present from critical-section time. */
#ifdef MIO_TRACE_PROCESSOR_VIEWS
typedef struct MioViewTrace {
    unsigned samples, inputs, outputs;
    LONGLONG locked_ticks;
} MioViewTrace;

static void trace_views(MioViewTrace *trace, const char *role, LARGE_INTEGER start)
{
    LARGE_INTEGER end;
    QueryPerformanceCounter(&end);
    trace->locked_ticks += end.QuadPart - start.QuadPart;
    if (++trace->samples == 120) {
        LARGE_INTEGER frequency;
        QueryPerformanceFrequency(&frequency);
        fprintf(stderr, "MioCube %s: 120 blits, views input=%u output=%u, mean lock=%.2f us\n",
                role, trace->inputs, trace->outputs,
                1e6 * trace->locked_ticks / frequency.QuadPart / trace->samples);
        *trace = (MioViewTrace){0};
    }
}
#define VIEW_CREATED(owner, field) (++(owner)->trace.field)
#else
#define VIEW_CREATED(owner, field) ((void)0)
#endif

typedef struct MioProcessor {
#ifdef MIO_TRACE_PROCESSOR_VIEWS
    MioViewTrace trace;
#endif
    ID3D11VideoDevice *video_device;
    ID3D11VideoContext *video_context;
    ID3D11VideoProcessorEnumerator *processor_enum;
    ID3D11VideoProcessor *processor;
    ID3D11Texture2D *vp_nv12_target;
    ID3D11VideoProcessorOutputView *nv12_view;
    ID3D11VideoProcessorInputView *upload_view;
} MioProcessor;

typedef struct MioEncoder {
    AVPacket *packet;
    AVCodecContext *codec;
    AVBufferRef *device;
    AVBufferRef *frames;
    AVBufferRef *qsv_device;
    AVBufferRef *qsv_frames;
    MioProcessor conversion;
    MioProcessor source_conversion;
    int staged;
    int64_t staged_pts;
    int staged_key;
    AVFrame *staged_frame;
    AVFrame *retry_frame;
    ID3D11Device *capture_device;
    ID3D11DeviceContext *capture_context;
    ID3D11Texture2D *capture_staging;
    ID3D11Texture2D *upload_texture;
    int cross_adapter;
    MioHwVendor vendor;
    uint32_t input_width;
    uint32_t input_height;
    uint64_t submitted;
    MioSessionInfo info;
} MioEncoder;

typedef struct MioDecoder {
    AVPacket *packet;
    int pending;
    uint64_t generation;
    AVCodecContext *codec;
    AVBufferRef *device;
    struct SwsContext *scaler;
    MioSessionInfo info;
} MioDecoder;

typedef struct MioPicture {
    AVFrame *frame;
    uint32_t expected_width;
    uint32_t expected_height;
    MioPresentResult receipt;
} MioPicture;

typedef struct MioPresenter {
#ifdef MIO_TRACE_PROCESSOR_VIEWS
    MioViewTrace trace;
#endif
    HWND hwnd;
    AVBufferRef *device;
    IDXGISwapChain1 *swap_chain;
    IDXGISwapChain2 *swap_chain2;
    HANDLE frame_latency_waitable;
    ID3D11VideoProcessorEnumerator *processor_enum;
    ID3D11VideoProcessor *processor;
    /* Views own the referenced resources. Cache only the current array
       texture and swap-chain buffer; never hold AVFrame pool slots here. */
    ID3D11Texture2D *input_array;
    ID3D11VideoProcessorInputView *slice_views[32];
    ID3D11Texture2D *backbuffer;
    ID3D11VideoProcessorOutputView *backbuffer_view;
    uint32_t vp_in_width;
    uint32_t vp_in_height;
    uint32_t vp_out_width;
    uint32_t vp_out_height;
    uint32_t width;
    uint32_t height;
    uint32_t expected_width;
    uint32_t expected_height;
    MioPicture candidate;
    MioPicture committed;
    UINT swap_chain_flags;
    int allow_tearing;
    MioPresenterInfo info;
    LARGE_INTEGER qpc_freq;
} MioPresenter;

typedef struct MioPacketIdentity {
    uint64_t generation;
    uint64_t seq;
    int64_t pts_ms;
} MioPacketIdentity;

typedef struct PhysicalAdapterEntry {
    IDXGIAdapter1 *adapter;
    DXGI_ADAPTER_DESC1 desc;
} PhysicalAdapterEntry;

static int fail_status(int status, char *error, size_t size, const char *format, ...)
{
    if (!error || size == 0) return status;
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(error, size, format, arguments);
    va_end(arguments);
    return status;
}

#define fail(...) fail_status(MIO_ERR_INTERNAL, __VA_ARGS__)

static void append_note(char *buffer, size_t size, const char *format, ...)
{
    if (!buffer || size == 0) return;
    size_t used = strlen(buffer);
    if (used + 1 >= size) return;
    if (used > 0) {
        int sep = snprintf(buffer + used, size - used, "; ");
        if (sep < 0) return;
        used += (size_t)sep;
        if (used + 1 >= size) return;
    }
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(buffer + used, size - used, format, arguments);
    va_end(arguments);
    buffer[size - 1] = '\0';
}

static int fail_av(char *error, size_t size, const char *operation, int code)
{
    char description[AV_ERROR_MAX_STRING_SIZE];
    av_strerror(code, description, sizeof(description));
    return fail(error, size, "%s: %s (%d)", operation, description, code);
}

static int is_device_lost_hr(HRESULT hr)
{
    return hr == DXGI_ERROR_DEVICE_REMOVED ||
           hr == DXGI_ERROR_DEVICE_RESET ||
           hr == DXGI_ERROR_DEVICE_HUNG ||
           hr == DXGI_ERROR_DRIVER_INTERNAL_ERROR ||
           hr == DXGI_ERROR_ACCESS_LOST ||
           hr == DXGI_ERROR_SESSION_DISCONNECTED;
}

static int fail_hr(char *error, size_t size, const char *operation, HRESULT hr)
{
    int status = MIO_ERR_INTERNAL;
    if (is_device_lost_hr(hr)) status = MIO_ERR_DEVICE_LOST;
    else if (hr == DXGI_ERROR_UNSUPPORTED || hr == E_NOINTERFACE) status = MIO_ERR_UNSUPPORTED;
    else if (hr == E_INVALIDARG) status = MIO_ERR_INVALID_ARG;
    return fail_status(status, error, size, "%s: HRESULT 0x%08lx", operation, (unsigned long)hr);
}

static void lock_d3d11(AVD3D11VADeviceContext *d3d)
{
    if (d3d && d3d->lock) d3d->lock(d3d->lock_ctx);
}

static void unlock_d3d11(AVD3D11VADeviceContext *d3d)
{
    if (d3d && d3d->unlock) d3d->unlock(d3d->lock_ctx);
}

static int64_t luid_to_i64(LUID luid)
{
    return (int64_t)(((uint64_t)(uint32_t)luid.HighPart << 32) | (uint64_t)luid.LowPart);
}

static MioHwVendor vendor_from_id(uint32_t vendor_id)
{
    switch (vendor_id) {
    case MIO_VENDOR_AMD: return MIO_HW_VENDOR_AMD;
    case MIO_VENDOR_NVIDIA: return MIO_HW_VENDOR_NVIDIA;
    case MIO_VENDOR_INTEL: return MIO_HW_VENDOR_INTEL;
    default: return MIO_HW_VENDOR_NONE;
    }
}

static const char *codec_label(int codec)
{
    switch (codec) {
    case 0: return "H.264";
    case 1: return "HEVC";
    case 2: return "AV1";
    default: return "unknown";
    }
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

static const char *encoder_name(MioHwVendor vendor, int codec)
{
    switch (vendor) {
    case MIO_HW_VENDOR_AMD:
        switch (codec) {
        case 0: return "h264_amf";
        case 1: return "hevc_amf";
        case 2: return "av1_amf";
        default: return NULL;
        }
    case MIO_HW_VENDOR_NVIDIA:
        switch (codec) {
        case 0: return "h264_nvenc";
        case 1: return "hevc_nvenc";
        case 2: return "av1_nvenc";
        default: return NULL;
        }
    case MIO_HW_VENDOR_INTEL:
        switch (codec) {
        case 0: return "h264_qsv";
        case 1: return "hevc_qsv";
        case 2: return "av1_qsv";
        default: return NULL;
        }
    case MIO_HW_VENDOR_NONE:
    default:
        return NULL;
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

uint32_t mio_ffmpeg_bridge_abi(void) { return MIO_FFMPEG_BRIDGE_ABI; }
const char *mio_ffmpeg_configuration(void) { return avcodec_configuration(); }
const char *mio_ffmpeg_license(void) { return avcodec_license(); }
void mio_buffer_free(void *data) { av_free(data); }

int mio_ffmpeg_validate(char *error, size_t size)
{
    if ((avcodec_version() >> 16) != LIBAVCODEC_VERSION_MAJOR ||
        (avutil_version() >> 16) != LIBAVUTIL_VERSION_MAJOR ||
        (swscale_version() >> 16) != LIBSWSCALE_VERSION_MAJOR ||
        (swresample_version() >> 16) != LIBSWRESAMPLE_VERSION_MAJOR)
        return fail(error, size, "FFmpeg DLL ABI does not match the bridge headers");
    if (strncmp(avcodec_license(), "LGPL", 4) ||
        strncmp(avutil_license(), "LGPL", 4) ||
        strncmp(swscale_license(), "LGPL", 4) ||
        strncmp(swresample_license(), "LGPL", 4))
        return fail(error, size, "this experiment requires the fixed LGPL shared FFmpeg build");
    /* Validate the codec baseline required on every Windows machine (D3D11VA2
       hardware decode configs for H.264/HEVC/AV1 plus Opus audio). Vendor
       hardware encoders (NVENC/AMF/QSV) are enforced by the SDK build gate and
       probed per GPU adapter in mio_encoder_open. */
    static const char *const required_decoders[] = { "h264", "hevc", "av1" };
    for (size_t i = 0; i < sizeof(required_decoders) / sizeof(required_decoders[0]); i++) {
        const AVCodec *codec = avcodec_find_decoder_by_name(required_decoders[i]);
        if (!codec) {
            return fail(error, size, "fixed FFmpeg build is missing required native video decoder: %s", required_decoders[i]);
        }
        int supports_d3d11 = 0;
        for (int index = 0; ; index++) {
            const AVCodecHWConfig *config = avcodec_get_hw_config(codec, index);
            if (!config) break;
            if (config->device_type == AV_HWDEVICE_TYPE_D3D11VA &&
                config->pix_fmt == AV_PIX_FMT_D3D11 &&
                (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) {
                supports_d3d11 = 1;
                break;
            }
        }
        if (!supports_d3d11) {
            return fail(error, size, "fixed FFmpeg build is missing D3D11VA2 hardware decode config for %s", required_decoders[i]);
        }
    }
    if (!avcodec_find_encoder_by_name("libopus")) {
        return fail(error, size, "fixed FFmpeg build is missing libopus encoder");
    }
    if (!avcodec_find_decoder_by_name("libopus")) {
        return fail(error, size, "fixed FFmpeg build is missing libopus decoder");
    }
    return 0;
}

static void enable_d3d11_multithread(ID3D11Device *device)
{
    ID3D10Multithread *multithread = NULL;
    if (SUCCEEDED(ID3D11Device_QueryInterface(device, &IID_ID3D10Multithread, (void **)&multithread)) &&
        multithread) {
        multithread->lpVtbl->SetMultithreadProtected(multithread, TRUE);
        multithread->lpVtbl->Release(multithread);
    }
}

static int inspect_device_desc(ID3D11Device *device, DXGI_ADAPTER_DESC1 *desc,
                               char *error, size_t size)
{
    IDXGIDevice *dxgi_device = NULL;
    IDXGIAdapter *adapter = NULL;
    IDXGIAdapter1 *adapter1 = NULL;
    HRESULT hr = ID3D11Device_QueryInterface(device, &IID_IDXGIDevice, (void **)&dxgi_device);
    if (FAILED(hr)) return fail_hr(error, size, "D3D11 QueryInterface IDXGIDevice", hr);
    hr = IDXGIDevice_GetAdapter(dxgi_device, &adapter);
    IDXGIDevice_Release(dxgi_device);
    if (FAILED(hr)) return fail_hr(error, size, "DXGI GetAdapter", hr);
    hr = IDXGIAdapter_QueryInterface(adapter, &IID_IDXGIAdapter1, (void **)&adapter1);
    IDXGIAdapter_Release(adapter);
    if (FAILED(hr)) return fail_hr(error, size, "DXGI QueryInterface IDXGIAdapter1", hr);
    memset(desc, 0, sizeof(*desc));
    hr = IDXGIAdapter1_GetDesc1(adapter1, desc);
    IDXGIAdapter1_Release(adapter1);
    if (FAILED(hr)) return fail_hr(error, size, "DXGI GetDesc1", hr);
    return 0;
}

static void fill_adapter_info(MioSessionInfo *info, const DXGI_ADAPTER_DESC1 *desc)
{
    info->adapter_luid = luid_to_i64(desc->AdapterLuid);
    info->vendor_id = desc->VendorId;
    info->device_id = desc->DeviceId;
    WideCharToMultiByte(CP_UTF8, 0, desc->Description, -1, info->adapter_name,
                        sizeof(info->adapter_name), NULL, NULL);
    snprintf(info->ffmpeg_version, sizeof(info->ffmpeg_version), "%s", av_version_info());
}

static int describe_device(ID3D11Device *device, MioSessionInfo *info,
                           char *error, size_t size)
{
    DXGI_ADAPTER_DESC1 desc;
    int status = inspect_device_desc(device, &desc, error, size);
    if (status < 0) return status;
    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)
        return fail_status(MIO_ERR_UNSUPPORTED, error, size, "a software D3D11 adapter is forbidden");
    fill_adapter_info(info, &desc);
    return 0;
}

/* FFmpeg can obscure the underlying DXGI error. Check the live device
 * before releasing it, using the same classification as direct D3D calls. */
static int fail_device_av(ID3D11Device *device, char *error, size_t size,
                          const char *operation, int result)
{
    HRESULT reason = ID3D11Device_GetDeviceRemovedReason(device);
    if (FAILED(reason)) return fail_hr(error, size, operation, reason);
    fail_av(error, size, operation, result);
    if (result == AVERROR(ENOSYS) || result == AVERROR_DECODER_NOT_FOUND ||
        result == AVERROR_ENCODER_NOT_FOUND) return MIO_ERR_UNSUPPORTED;
    if (result == AVERROR(EINVAL)) return MIO_ERR_INVALID_ARG;
    return MIO_ERR_INTERNAL;
}

static int wrap_device(ID3D11Device *device, AVBufferRef **out, char *error, size_t size)
{
    AVBufferRef *reference = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!reference) return fail(error, size, "allocate D3D11VA device context");
    AVHWDeviceContext *context = (AVHWDeviceContext *)reference->data;
    AVD3D11VADeviceContext *d3d = context->hwctx;
    enable_d3d11_multithread(device);
    ID3D11Device_AddRef(device);
    d3d->device = device;
    int result = av_hwdevice_ctx_init(reference);
    if (result < 0) {
        int status = fail_device_av(device, error, size, "initialize D3D11VA device context", result);
        av_buffer_unref(&reference);
        return status;
    }
    *out = reference;
    return MIO_OK;
}

static AVD3D11VADeviceContext *device_context(AVBufferRef *reference)
{
    AVHWDeviceContext *context = (AVHWDeviceContext *)reference->data;
    return context->hwctx;
}

static int fail_encoder_av(MioEncoder *encoder, char *error, size_t size,
                           const char *operation, int result)
{
    if (encoder->capture_device) {
        HRESULT reason = ID3D11Device_GetDeviceRemovedReason(encoder->capture_device);
        if (is_device_lost_hr(reason)) return fail_hr(error, size, operation, reason);
    }
    return fail_device_av(device_context(encoder->device)->device, error, size, operation, result);
}

static int create_hardware_d3d11_device(IDXGIAdapter1 *adapter, ID3D11Device **out,
                                        char *error, size_t size)
{
    static const D3D_FEATURE_LEVEL levels_11_1[] = {
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
    };
    static const D3D_FEATURE_LEVEL levels_11_0[] = {
        D3D_FEATURE_LEVEL_11_0,
    };
    UINT flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    ID3D11Device *device = NULL;
    HRESULT hr = D3D11CreateDevice((IDXGIAdapter *)adapter, D3D_DRIVER_TYPE_UNKNOWN, NULL,
        flags, levels_11_1, 2, D3D11_SDK_VERSION, &device, NULL, NULL);
    if (FAILED(hr) && !is_device_lost_hr(hr)) {
        hr = D3D11CreateDevice((IDXGIAdapter *)adapter, D3D_DRIVER_TYPE_UNKNOWN, NULL,
            flags, levels_11_0, 1, D3D11_SDK_VERSION, &device, NULL, NULL);
    }
    if (FAILED(hr) || !device) {
        return fail_hr(error, size, "create physical hardware D3D11 device", hr);
    }
    *out = device;
    return MIO_OK;
}

static size_t collect_physical_hw_adapters(PhysicalAdapterEntry *entries, size_t max_entries,
                                           int skip_luid_valid, int64_t skip_luid,
                                           int require_encoder_vendor, HRESULT *failure)
{
    IDXGIFactory1 *factory = NULL;
    *failure = CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory);
    if (FAILED(*failure) || !factory) return 0;

    size_t count = 0;
    for (UINT index = 0; count < max_entries; index++) {
        IDXGIAdapter1 *adapter = NULL;
        HRESULT hr = IDXGIFactory1_EnumAdapters1(factory, index, &adapter);
        if (hr == DXGI_ERROR_NOT_FOUND) break;
        if (FAILED(hr) || !adapter) {
            if (!is_device_lost_hr(*failure)) *failure = hr;
            break;
        }
        DXGI_ADAPTER_DESC1 desc;
        memset(&desc, 0, sizeof(desc));
        hr = IDXGIAdapter1_GetDesc1(adapter, &desc);
        if (FAILED(hr)) {
            if (!is_device_lost_hr(*failure)) *failure = hr;
            IDXGIAdapter1_Release(adapter);
            continue;
        }
        int64_t luid = luid_to_i64(desc.AdapterLuid);
        int known_vendor = vendor_from_id(desc.VendorId) != MIO_HW_VENDOR_NONE;
        if ((desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) ||
            (require_encoder_vendor && !known_vendor) ||
            (!require_encoder_vendor && !known_vendor && desc.DedicatedVideoMemory == 0) ||
            (skip_luid_valid && luid == skip_luid)) {
            IDXGIAdapter1_Release(adapter);
            continue;
        }
        entries[count].adapter = adapter;
        entries[count].desc = desc;
        count++;
    }
    IDXGIFactory1_Release(factory);

    // Prefer discrete GPUs (larger dedicated VRAM) first when routing cross-adapter.
    for (size_t i = 0; i < count; i++) {
        for (size_t j = i + 1; j < count; j++) {
            if (entries[j].desc.DedicatedVideoMemory > entries[i].desc.DedicatedVideoMemory) {
                PhysicalAdapterEntry tmp = entries[i];
                entries[i] = entries[j];
                entries[j] = tmp;
            }
        }
    }
    return count;
}

static void release_physical_hw_adapters(PhysicalAdapterEntry *entries, size_t count)
{
    for (size_t i = 0; i < count; i++) {
        if (entries[i].adapter) {
            IDXGIAdapter1_Release(entries[i].adapter);
            entries[i].adapter = NULL;
        }
    }
}

static void release_processor(MioProcessor *vp)
{
    if (vp->upload_view) ID3D11VideoProcessorInputView_Release(vp->upload_view);
    if (vp->nv12_view) ID3D11VideoProcessorOutputView_Release(vp->nv12_view);
    if (vp->processor) ID3D11VideoProcessor_Release(vp->processor);
    if (vp->processor_enum) ID3D11VideoProcessorEnumerator_Release(vp->processor_enum);
    if (vp->video_context) ID3D11VideoContext_Release(vp->video_context);
    if (vp->video_device) ID3D11VideoDevice_Release(vp->video_device);
    if (vp->vp_nv12_target) ID3D11Texture2D_Release(vp->vp_nv12_target);
    *vp = (MioProcessor){0};
}

static int create_processor(MioEncoder *encoder, MioProcessor *vp,
                            ID3D11Device *device, ID3D11DeviceContext *context,
                            uint32_t fps, char *error, size_t size)
{
    HRESULT hr = ID3D11Device_QueryInterface(device, &IID_ID3D11VideoDevice,
                                           (void **)&vp->video_device);
    if (FAILED(hr)) return fail_hr(error, size, "D3D11 video device", hr);
    hr = ID3D11DeviceContext_QueryInterface(context, &IID_ID3D11VideoContext,
                                          (void **)&vp->video_context);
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
    hr = ID3D11VideoDevice_CreateVideoProcessorEnumerator(vp->video_device, &desc,
                                                        &vp->processor_enum);
    if (FAILED(hr)) return fail_hr(error, size, "create GPU color/scale enumerator", hr);
    UINT support = 0;
    hr = ID3D11VideoProcessorEnumerator_CheckVideoProcessorFormat(vp->processor_enum,
                DXGI_FORMAT_B8G8R8A8_UNORM, &support);
    if (FAILED(hr)) return fail_hr(error, size, "check BGRA8 video processor support", hr);
    if (!(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT))
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "D3D11 video processor does not accept desktop BGRA8");
    hr = ID3D11VideoProcessorEnumerator_CheckVideoProcessorFormat(vp->processor_enum,
                DXGI_FORMAT_NV12, &support);
    if (FAILED(hr)) return fail_hr(error, size, "check NV12 video processor support", hr);
    if (!(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT))
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "D3D11 video processor does not produce NV12");
    hr = ID3D11VideoDevice_CreateVideoProcessor(vp->video_device, vp->processor_enum,
                                               0, &vp->processor);
    if (FAILED(hr)) return fail_hr(error, size, "create GPU video processor", hr);
    RECT source = {0, 0, encoder->input_width, encoder->input_height};
    RECT destination = {0, 0, encoder->info.visible_width, encoder->info.visible_height};
    ID3D11VideoContext_VideoProcessorSetStreamSourceRect(vp->video_context,
        vp->processor, 0, TRUE, &source);
    ID3D11VideoContext_VideoProcessorSetStreamDestRect(vp->video_context,
        vp->processor, 0, TRUE, &destination);
    ID3D11VideoContext_VideoProcessorSetOutputTargetRect(vp->video_context,
        vp->processor, TRUE, &destination);
    ID3D11VideoContext_VideoProcessorSetStreamFrameFormat(vp->video_context,
        vp->processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
    ID3D11VideoContext_VideoProcessorSetStreamAutoProcessingMode(vp->video_context,
        vp->processor, 0, FALSE);
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE input = {0}, output = {0};
    input.RGB_Range = 0;
    input.YCbCr_Matrix = 1;
    input.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
    output.YCbCr_Matrix = 1;
    output.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
    ID3D11VideoContext_VideoProcessorSetStreamColorSpace(vp->video_context,
        vp->processor, 0, &input);
    ID3D11VideoContext_VideoProcessorSetOutputColorSpace(vp->video_context,
        vp->processor, &output);
    return 0;
}

static int blit_nv12(MioProcessor *vp, AVD3D11VADeviceContext *d3d,
                     ID3D11Texture2D *vp_source, int cache_input,
                     ID3D11Texture2D *dst_texture, UINT array_size, UINT slice,
                     char *error, size_t size)
{
    /* Only the upload texture and persistent NV12 targets are stable.
       In particular, never retain a desktop duplication texture via a view. */
    ID3D11VideoProcessorInputView *input_view = cache_input ? vp->upload_view : NULL;
    HRESULT hr;
    if (!input_view) {
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC input = {0};
        input.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        hr = ID3D11VideoDevice_CreateVideoProcessorInputView(vp->video_device,
            (ID3D11Resource *)vp_source, vp->processor_enum, &input, &input_view);
        if (FAILED(hr)) return fail_hr(error, size, "create desktop GPU input view", hr);
        VIEW_CREATED(vp, inputs);
        if (cache_input) vp->upload_view = input_view;
    }

    ID3D11VideoProcessorOutputView *output_view = vp->nv12_view;
    if (!output_view) {
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC output = {0};
        ID3D11Texture2D *vp_target = vp->vp_nv12_target ? vp->vp_nv12_target : dst_texture;
        if (!vp->vp_nv12_target && array_size > 1) {
            output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
            output.Texture2DArray.FirstArraySlice = slice;
            output.Texture2DArray.ArraySize = 1;
        } else {
            output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        }
        hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(vp->video_device,
            (ID3D11Resource *)vp_target, vp->processor_enum, &output, &output_view);
        if (FAILED(hr)) {
            if (!cache_input) ID3D11VideoProcessorInputView_Release(input_view);
            return fail_hr(error, size, "create NV12 GPU output view", hr);
        }
        VIEW_CREATED(vp, outputs);
        if (vp->vp_nv12_target) vp->nv12_view = output_view;
    }

    D3D11_VIDEO_PROCESSOR_STREAM stream = {0};
    stream.Enable = TRUE;
    stream.pInputSurface = input_view;
    lock_d3d11(d3d);
#ifdef MIO_TRACE_PROCESSOR_VIEWS
    LARGE_INTEGER locked;
    QueryPerformanceCounter(&locked);
#endif
    hr = ID3D11VideoContext_VideoProcessorBlt(vp->video_context,
        vp->processor, output_view, 0, 1, &stream);
    if (SUCCEEDED(hr) && vp->vp_nv12_target && dst_texture) {
        ID3D11DeviceContext_CopySubresourceRegion(
            d3d->device_context,
            (ID3D11Resource *)dst_texture,
            slice,
            0,
            0,
            0,
            (ID3D11Resource *)vp->vp_nv12_target,
            0,
            NULL);
    }
    unlock_d3d11(d3d);
#ifdef MIO_TRACE_PROCESSOR_VIEWS
    trace_views(&vp->trace, d3d ? "encoder" : "source (thread-confined blit)", locked);
#endif
    if (!vp->nv12_view) ID3D11VideoProcessorOutputView_Release(output_view);
    if (!cache_input) ID3D11VideoProcessorInputView_Release(input_view);
    if (FAILED(hr)) return fail_hr(error, size, "GPU BGRA-to-NV12 video processor", hr);
    return 0;
}

/* Optional source-side conversion. Virtual adapters may expose only BGRA
 * duplication, so probe the entire NV12 path before selecting it. */
static int prepare_source_nv12(MioEncoder *encoder, char *error, size_t size)
{
    MioProcessor *vp = &encoder->source_conversion;
    int status = create_processor(encoder, vp, encoder->capture_device,
                                  encoder->capture_context, encoder->codec->framerate.num,
                                  error, size);
    if (status < 0) return status;
    D3D11_TEXTURE2D_DESC desc = {0};
    desc.Width = encoder->info.visible_width;
    desc.Height = encoder->info.visible_height;
    desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
    desc.Format = DXGI_FORMAT_NV12;
    desc.BindFlags = D3D11_BIND_RENDER_TARGET;
    HRESULT hr = ID3D11Device_CreateTexture2D(encoder->capture_device, &desc, NULL, &vp->vp_nv12_target);
    if (FAILED(hr)) return fail_hr(error, size, "create source NV12 target", hr);
    desc.BindFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    hr = ID3D11Device_CreateTexture2D(encoder->capture_device, &desc, NULL, &encoder->capture_staging);
    if (FAILED(hr)) return fail_hr(error, size, "create NV12 staging texture", hr);
    return MIO_OK;
}

static int queue_cross_adapter(MioEncoder *encoder, ID3D11Device *actual, ID3D11Texture2D *source,
                               int nonblocking, char *error, size_t size)
{
    if (encoder->capture_device != actual) {
        release_processor(&encoder->source_conversion);
        if (encoder->capture_staging) ID3D11Texture2D_Release(encoder->capture_staging);
        if (encoder->capture_context) ID3D11DeviceContext_Release(encoder->capture_context);
        if (encoder->capture_device) ID3D11Device_Release(encoder->capture_device);
        encoder->capture_staging = NULL;
        ID3D11Device_AddRef(actual);
        encoder->capture_device = actual;
        ID3D11Device_GetImmediateContext(actual, &encoder->capture_context);
    }

    MioProcessor *vp = &encoder->source_conversion;
    if (!encoder->capture_staging && nonblocking) {
        int status = prepare_source_nv12(encoder, error, size);
        if (status < 0) {
            release_processor(vp);
            if (status == MIO_ERR_DEVICE_LOST) return status;
        }
    }
    if (vp->vp_nv12_target) {
        /* Capture context is confined to the duplication thread. */
        int status = blit_nv12(vp, NULL, source, 0, NULL, 0, 0, error, size);
        if (status == MIO_OK) {
            source = vp->vp_nv12_target;
        } else {
            if (status == MIO_ERR_DEVICE_LOST) return status;
            release_processor(vp);
            ID3D11Texture2D_Release(encoder->capture_staging);
            encoder->capture_staging = NULL;
        }
    }
    if (!encoder->capture_staging) {
        D3D11_TEXTURE2D_DESC desc = {0};
        desc.Width = encoder->input_width;
        desc.Height = encoder->input_height;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        HRESULT hr = ID3D11Device_CreateTexture2D(actual, &desc, NULL, &encoder->capture_staging);
        if (FAILED(hr)) return fail_hr(error, size, "create BGRA staging texture", hr);
    }
    ID3D11DeviceContext_CopyResource(encoder->capture_context,
        (ID3D11Resource *)encoder->capture_staging, (ID3D11Resource *)source);
    /* Submit even on a static desktop: no subsequent acquire is required. */
    if (nonblocking) ID3D11DeviceContext_Flush(encoder->capture_context);
    encoder->staged = 1;
    return MIO_OK;
}

static int convert_texture(MioEncoder *encoder, ID3D11Texture2D *source, int nonblocking,
                           AVFrame *frame, char *error, size_t size)
{
    AVD3D11VADeviceContext *d3d = device_context(encoder->device);
    if (source) {
        D3D11_TEXTURE2D_DESC desc;
        ID3D11Texture2D_GetDesc(source, &desc);
        if (desc.Width != encoder->input_width || desc.Height != encoder->input_height ||
            desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM)
            return fail(error, size, "capture texture geometry or format changed; reopen encoder");

        ID3D11Device *actual = NULL;
        ID3D11Texture2D_GetDevice(source, &actual);
        if (!actual) return fail(error, size, "capture texture has no owning D3D11 device");
        int status = MIO_OK;
        if (actual != d3d->device) {
            status = encoder->cross_adapter
                ? queue_cross_adapter(encoder, actual, source, nonblocking, error, size)
                : fail(error, size, "capture texture belongs to another D3D11 device");
        }
        ID3D11Device_Release(actual);
        if (status < 0) return status;
        if (encoder->staged && nonblocking) return 2;
    }

    int result = frame->data[0] ? 0 : av_hwframe_get_buffer(encoder->frames, frame, 0);
    if (result < 0)
        return fail_encoder_av(encoder, error, size, "allocate encoder-owned D3D11 NV12 frame", result);
    ID3D11Texture2D *dst = (ID3D11Texture2D *)frame->data[0];
    UINT slice = (UINT)(intptr_t)frame->data[1];
    D3D11_TEXTURE2D_DESC dst_desc;
    ID3D11Texture2D_GetDesc(dst, &dst_desc);
    if (encoder->staged) {
        int nv12 = encoder->source_conversion.vp_nv12_target != NULL;
        if (nv12 && (dst_desc.Width != encoder->info.visible_width ||
                     dst_desc.Height != encoder->info.visible_height ||
                     dst_desc.Format != DXGI_FORMAT_NV12 || slice >= dst_desc.ArraySize))
            return fail(error, size, "unexpected NV12 upload geometry");
        if (!nv12 && !encoder->upload_texture) {
            D3D11_TEXTURE2D_DESC desc = {0};
            desc.Width = encoder->input_width;
            desc.Height = encoder->input_height;
            desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
            desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
            desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
            HRESULT hr = ID3D11Device_CreateTexture2D(d3d->device, &desc, NULL, &encoder->upload_texture);
            if (FAILED(hr)) return fail_hr(error, size, "create encoder upload texture", hr);
        }

        ID3D11Resource *staging = (ID3D11Resource *)encoder->capture_staging;
        D3D11_MAPPED_SUBRESOURCE mapped = {0};
        HRESULT hr = ID3D11DeviceContext_Map(encoder->capture_context, staging, 0, D3D11_MAP_READ,
            nonblocking ? D3D11_MAP_FLAG_DO_NOT_WAIT : 0, &mapped);
        if (nonblocking && hr == DXGI_ERROR_WAS_STILL_DRAWING) return 2;
        if (FAILED(hr)) return fail_hr(error, size, "map cross-adapter staging texture", hr);
        size_t row_bytes = nv12 ? encoder->info.visible_width : (size_t)encoder->input_width * 4u;
        if (!mapped.pData || mapped.RowPitch < row_bytes) {
            ID3D11DeviceContext_Unmap(encoder->capture_context, staging, 0);
            return fail(error, size, "invalid staging row pitch (%u < %zu)", mapped.RowPitch, row_bytes);
        }
        /* NV12 planes share one pitch. Upload to the actual encoder array
           slice; BGRA-only sources still need destination-side conversion. */
        ID3D11Texture2D *upload = nv12 ? dst : encoder->upload_texture;
        lock_d3d11(d3d);
        ID3D11DeviceContext_UpdateSubresource(d3d->device_context, (ID3D11Resource *)upload,
            nv12 ? slice : 0, NULL, mapped.pData, mapped.RowPitch, 0);
        unlock_d3d11(d3d);
        ID3D11DeviceContext_Unmap(encoder->capture_context, staging, 0);
        encoder->staged = 0;
        if (nv12) return MIO_OK;
        source = encoder->upload_texture;
    }
    return blit_nv12(&encoder->conversion, d3d, source, source == encoder->upload_texture,
                     dst, dst_desc.ArraySize, slice, error, size);
}

static void configure_encoder_options(MioHwVendor vendor, int codec,
                                      uint32_t width, uint32_t height,
                                      MioSessionInfo *info, AVDictionary **options)
{
    switch (vendor) {
    case MIO_HW_VENDOR_AMD:
        // Verified on AMD RDNA3 VCN4 (780M) with bundled FFmpeg 8.1 (avcodec-62.dll):
        // - usage=ultralowlatency is required for 5.5-8.5ms 3072x1920@120fps encoding
        //   (usage=lowlatency took 17-19ms and capped capture at ~45 fps).
        // - rc=vbr_latency + enforce_hrd=1 avoids ultralowlatency's 20M Peak/Target
        //   ordering clamp (which broke vbr_peak > 20M) AND enforces max_au_size / VBV
        //   (preventing 1.15 MB IDRs and 1.55 MB / 92 Mbps scene-change bursts seen
        //   with enforce_hrd=0), while AMD qmin>=18 + filler_data=0 + qmax=51 +
        //   gop_size=0 + max_au_size <= 3/4 * VBV keep static 120fps repeats ultra-light.
        // Note the FFmpeg 8.1 option name split for disabling RC frame skipping:
        // h264_amf uses "frame_skipping", while hevc_amf / av1_amf use "skip_frame".
        av_dict_set(options, "usage", "ultralowlatency", 0);
        av_dict_set(options, "quality", "speed", 0);
        av_dict_set(options, "rc", "vbr_latency", 0);
        av_dict_set(options, "enforce_hrd", "1", 0);
        av_dict_set(options, "filler_data", "0", 0);
        if (codec == MIO_CODEC_H264) {
            av_dict_set(options, "frame_skipping", "0", 0);
        } else if (codec == MIO_CODEC_HEVC || codec == MIO_CODEC_AV1) {
            av_dict_set(options, "skip_frame", "0", 0);
        }
        av_dict_set(options, "async_depth", "1", 0);
        av_dict_set(options, "bf", "0", 0);
        av_dict_set(options, "forced_idr", "1", 0);
        if (codec == MIO_CODEC_AV1) {
            if (width == 1920 && height == 1080) {
                av_dict_set(options, "align", "1080p", 0);
                snprintf(info->alignment, sizeof(info->alignment), "1080p");
            } else {
                av_dict_set(options, "align", "64x16", 0);
                snprintf(info->alignment, sizeof(info->alignment), "64x16");
            }
            av_dict_set(options, "header_insertion_mode", "frame", 0);
        } else if (codec == MIO_CODEC_HEVC) {
            av_dict_set(options, "header_insertion_mode", "idr", 0);
        }
        break;
    case MIO_HW_VENDOR_NVIDIA:
        // Verified against FFmpeg 8.1 (avcodec-62.dll) for h264_nvenc, hevc_nvenc,
        // and av1_nvenc. rc=vbr with rc_max_rate = 1.2x bit_rate and qmin=5 matches
        // Parsec's peak-constrained VBR and supports in-place reconfig_encoder()
        // updates for averageBitRate, maxBitRate, and vbvBufferSize. Leaving
        // AV_CODEC_FLAG_GLOBAL_HEADER unset emits inline parameter sets / seq OBUs.
        av_dict_set(options, "preset", "p1", 0);
        av_dict_set(options, "tune", "ull", 0);
        av_dict_set(options, "rc", "vbr", 0);
        av_dict_set(options, "multipass", "disabled", 0);
        av_dict_set(options, "zerolatency", "1", 0);
        av_dict_set(options, "delay", "0", 0);
        av_dict_set(options, "rc-lookahead", "0", 0);
        av_dict_set(options, "bf", "0", 0);
        av_dict_set(options, "forced-idr", "1", 0);
        break;
    case MIO_HW_VENDOR_INTEL:
        // Verified against FFmpeg 8.1 (avcodec-62.dll) for h264_qsv, hevc_qsv,
        // and av1_qsv. Setting rc_max_rate > bit_rate (1.2x) automatically selects
        // MFX_RATECONTROL_VBR and supports live TargetKbps/MaxKbps/BufferSizeInKB
        // resets. Unset AV_CODEC_FLAG_GLOBAL_HEADER keeps headers inline.
        av_dict_set(options, "preset", "veryfast", 0);
        av_dict_set(options, "async_depth", "1", 0);
        av_dict_set(options, "bf", "0", 0);
        av_dict_set(options, "forced_idr", "1", 0);
        if (codec == MIO_CODEC_H264 || codec == MIO_CODEC_HEVC) {
            av_dict_set(options, "idr_interval", "0", 0);
        }
        if (codec == MIO_CODEC_H264) {
            av_dict_set(options, "repeat_pps", "1", 0);
        }
        break;
    case MIO_HW_VENDOR_NONE:
    default:
        break;
    }
}

static int64_t peak_bitrate_bps(uint32_t bitrate_kbps)
{
    return (int64_t)bitrate_kbps * 1200; // 1.2x target bitrate in bps
}

static uint32_t clamp_vbv_bits(uint32_t bitrate_kbps, uint32_t requested_vbv_bits)
{
    const uint64_t min_vbv = 256000u;
    const uint64_t default_floor = 2000000u;
    const uint64_t max_vbv = 64u * 1024u * 1024u;
    uint64_t vbv = requested_vbv_bits;
    if (vbv == 0) {
        // 125ms VBV window with 2 Mbits floor: gives ~15x single-frame burst
        // headroom at 120 FPS while keeping startup IDRs Wi-Fi friendly (~500 KB
        // at 50 Mbps instead of >1.1 MB).
        uint64_t window_bits = (uint64_t)bitrate_kbps * 125u;
        vbv = window_bits > default_floor ? window_bits : default_floor;
    }
    if (vbv < min_vbv) vbv = min_vbv;
    if (vbv > max_vbv) vbv = max_vbv;
    return (uint32_t)vbv;
}

static int open_encoder_on_device(ID3D11Device *device, const DXGI_ADAPTER_DESC1 *desc,
    int cross_adapter, int codec, uint32_t input_width, uint32_t input_height,
    uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_kbps,
    uint32_t vbv_buffer_bits, int32_t gop, uint32_t min_qp,
    MioSessionInfo *info, void **out, char *error, size_t size)
{
    MioHwVendor vendor = vendor_from_id(desc->VendorId);
    const char *impl_name = encoder_name(vendor, codec);
    if (!impl_name) {
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "unsupported hardware encoder vendor 0x%04x for %s",
                           desc->VendorId, codec_label(codec));
    }
    const AVCodec *implementation = avcodec_find_encoder_by_name(impl_name);
    if (!implementation || implementation->id != codec_id(codec)) {
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "fixed FFmpeg build has no requested hardware encoder %s", impl_name);
    }

    MioEncoder *encoder = av_mallocz(sizeof(*encoder));
    AVDictionary *options = NULL;
    if (!encoder) return fail(error, size, "allocate encoder");
    encoder->cross_adapter = cross_adapter;
    encoder->vendor = vendor;
    encoder->info.codec = codec;
    encoder->input_width = input_width;
    encoder->input_height = input_height;
    encoder->info.visible_width = width;
    encoder->info.visible_height = height;
    if (vendor == MIO_HW_VENDOR_AMD && codec == MIO_CODEC_AV1) {
        if (width == 1920 && height == 1080) {
            encoder->info.coded_width = width;
            encoder->info.coded_height = height + 2;
        } else {
            encoder->info.coded_width = (width + 63u) & ~63u;
            encoder->info.coded_height = (height + 15u) & ~15u;
        }
    } else {
        encoder->info.coded_width = width;
        encoder->info.coded_height = height;
    }
    fill_adapter_info(&encoder->info, desc);

    int status = wrap_device(device, &encoder->device, error, size);
    if (status < 0) goto failed;
    encoder->frames = av_hwframe_ctx_alloc(encoder->device);
    if (!encoder->frames) { status = fail(error, size, "allocate hardware frame context"); goto failed; }
    AVHWFramesContext *frames = (AVHWFramesContext *)encoder->frames->data;
    frames->format = AV_PIX_FMT_D3D11;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = width;
    frames->height = height;
    frames->initial_pool_size = (vendor == MIO_HW_VENDOR_INTEL) ? MIO_QSV_POOL_SIZE : 0;
    /* Intel Iris Xe / Arc D3D11 rejects D3D11_BIND_RENDER_TARGET on arrayed NV12 pools
     * (E_INVALIDARG / 0x80070057); QSV surface derivation requires decoder/encoder bind flags. */
    ((AVD3D11VAFramesContext *)frames->hwctx)->BindFlags =
        (vendor == MIO_HW_VENDOR_INTEL)
            ? (D3D11_BIND_DECODER | D3D11_BIND_VIDEO_ENCODER)
            : D3D11_BIND_RENDER_TARGET;
    int result = av_hwframe_ctx_init(encoder->frames);
    if (result < 0) {
        status = fail_device_av(device, error, size, "initialize D3D11 NV12 frame context", result);
        goto failed;
    }

    status = create_processor(encoder, &encoder->conversion, device,
                              device_context(encoder->device)->device_context, fps, error, size);
    if (status < 0) goto failed;

    if (vendor == MIO_HW_VENDOR_INTEL) {
        /* Intel Iris Xe / Arc allows D3D11_BIND_RENDER_TARGET on single-slice NV12 for
         * VideoProcessorBlt output, then GPU-to-GPU CopySubresourceRegion feeds the arrayed
         * D3D11_BIND_DECODER | D3D11_BIND_VIDEO_ENCODER QSV frame pool without CPU copies. */
        D3D11_TEXTURE2D_DESC vp_desc = {0};
        vp_desc.Width = width;
        vp_desc.Height = height;
        vp_desc.MipLevels = 1;
        vp_desc.ArraySize = 1;
        vp_desc.Format = DXGI_FORMAT_NV12;
        vp_desc.SampleDesc.Count = 1;
        vp_desc.Usage = D3D11_USAGE_DEFAULT;
        vp_desc.BindFlags = D3D11_BIND_RENDER_TARGET;
        HRESULT vp_hr = ID3D11Device_CreateTexture2D(
            device, &vp_desc, NULL, &encoder->conversion.vp_nv12_target);
        if (FAILED(vp_hr)) {
            status = fail_hr(error, size, "create Intel NV12 video processor output texture", vp_hr);
            goto failed;
        }
        result = av_hwdevice_ctx_create_derived(
            &encoder->qsv_device, AV_HWDEVICE_TYPE_QSV, encoder->device, 0);
        if (result < 0) {
            status = fail_device_av(device, error, size, "derive Intel QSV hardware device from D3D11", result);
            goto failed;
        }
        result = av_hwframe_ctx_create_derived(
            &encoder->qsv_frames, AV_PIX_FMT_QSV, encoder->qsv_device, encoder->frames, 0);
        if (result < 0) {
            status = fail_device_av(device, error, size, "derive Intel QSV hardware frame context from D3D11", result);
            goto failed;
        }
    }

    encoder->codec = avcodec_alloc_context3(implementation);
    if (!encoder->codec) { status = fail(error, size, "allocate hardware encoder codec context"); goto failed; }
    AVCodecContext *context = encoder->codec;
    context->width = width;
    context->height = height;
    context->time_base = (AVRational){1, 1000};
    context->framerate = (AVRational){fps, 1};
    uint32_t effective_vbv = clamp_vbv_bits(bitrate_kbps, vbv_buffer_bits);
    uint32_t effective_min_qp = min_qp;
    context->bit_rate = (int64_t)bitrate_kbps * 1000;
    context->rc_max_rate = peak_bitrate_bps(bitrate_kbps);
    if (vendor == MIO_HW_VENDOR_AMD) {
        // Scale AMD AMF VBV strictly with ACTIVE target bitrate (40ms window,
        // floored at >= 2 frames for <= 30 fps so max_au_size = 3/4 * VBV stays
        // >= 1.5 average frames under enforce_hrd=1, clamped to [256 Kbits,
        // 12 Mbits]) rather than user ceiling: AMD VCN4 uses VBV directly as its
        // IDR and scene-change burst budget, so weak links stay tightly bounded
        // while 50-200 Mbps LAN IDRs and fast-scroll frames avoid VBV clipping.
        // Because amd_vbv <= 12 Mbits, max_au = (amd_vbv * 3) / 4 is bounded to
        // <= 9 Mbits (1.125 MB) and avoids HRD contradictions. Enforce
        // codec-scaled qmin floors specifically for AMD AMF (18 on 0..51 for
        // H.264/HEVC, 72 on 0..255 for AV1) so static desktop repeats stay
        // ultra-light without raising global DEFAULT_MIN_QP=5 for NVENC/QSV.
        uint64_t two_frame_vbv = (fps > 0) ? (((uint64_t)bitrate_kbps * 2000u) / (uint64_t)fps) : 0u;
        uint64_t amd_vbv = (uint64_t)bitrate_kbps * 40u;
        if (two_frame_vbv > amd_vbv) amd_vbv = two_frame_vbv;
        if (amd_vbv < 256000u) amd_vbv = 256000u;
        if (amd_vbv > 12000000u) amd_vbv = 12000000u;
        effective_vbv = (uint32_t)amd_vbv;
        context->rc_max_rate = context->bit_rate;
        context->qmax = (codec == MIO_CODEC_AV1) ? 255 : 51;
        uint32_t amd_min_qp_floor = (codec == MIO_CODEC_AV1) ? 72u : 18u;
        if (effective_min_qp < amd_min_qp_floor) effective_min_qp = amd_min_qp_floor;
        if (codec == MIO_CODEC_H264 || codec == MIO_CODEC_HEVC) {
            uint64_t max_au = (amd_vbv * 3u) / 4u;
            char max_au_buf[32];
            snprintf(max_au_buf, sizeof(max_au_buf), "%llu", (unsigned long long)max_au);
            av_dict_set(&options, "max_au_size", max_au_buf, 0);
        }
    }
    context->rc_buffer_size = (int)effective_vbv;
    context->rc_initial_buffer_occupancy = (int)(((uint64_t)effective_vbv * 3u) / 4u);
    // AMD AMF HEVC_GOP_SIZE valid range is 0..1000 (0 = infinite); passing
    // long_gop_frames (1800..3600) silently fails SetProperty back to 300 (~4.5s IDRs).
    context->gop_size = (vendor == MIO_HW_VENDOR_AMD) ? 0 : gop;
    context->max_b_frames = 0;
    if (effective_min_qp > 0 && effective_min_qp <= (uint32_t)INT_MAX &&
        (context->qmax <= 0 || (int)effective_min_qp <= context->qmax)) {
        context->qmin = (int)effective_min_qp;
    }
    context->flags |= AV_CODEC_FLAG_LOW_DELAY;
    context->color_range = AVCOL_RANGE_MPEG;
    context->colorspace = AVCOL_SPC_BT709;
    context->color_primaries = AVCOL_PRI_BT709;
    context->color_trc = AVCOL_TRC_BT709;

    const char *hw_format = "d3d11/nv12";
    if (vendor == MIO_HW_VENDOR_INTEL) {
        context->pix_fmt = AV_PIX_FMT_QSV;
        context->hw_frames_ctx = av_buffer_ref(encoder->qsv_frames);
        context->hw_device_ctx = av_buffer_ref(encoder->qsv_device);
        hw_format = "qsv/nv12";
    } else {
        context->pix_fmt = AV_PIX_FMT_D3D11;
        context->hw_frames_ctx = av_buffer_ref(encoder->frames);
        context->hw_device_ctx = av_buffer_ref(encoder->device);
    }
    if (!context->hw_frames_ctx || !context->hw_device_ctx) {
        status = fail(error, size, "reference hardware encoder contexts");
        goto failed;
    }

    configure_encoder_options(vendor, codec, width, height, &encoder->info, &options);
    result = avcodec_open2(context, implementation, &options);
    if (result < 0) {
        status = fail_device_av(device, error, size, impl_name, result);
        goto failed;
    }
    if (av_dict_count(options)) {
        const AVDictionaryEntry *entry = av_dict_get(options, "", NULL, AV_DICT_IGNORE_SUFFIX);
        status = fail(error, size, "FFmpeg left a required %s option unconsumed: %s",
                      impl_name, entry ? entry->key : "?");
        goto failed;
    }
    av_dict_free(&options);
    snprintf(encoder->info.implementation, sizeof(encoder->info.implementation), "%s", implementation->name);
    snprintf(encoder->info.hardware_format, sizeof(encoder->info.hardware_format), "%s", hw_format);
    *info = encoder->info;
    *out = encoder;
    return MIO_OK;
failed:
    av_dict_free(&options);
    mio_encoder_close(encoder);
    return status;
}

/* Try the other physical adapters, but don't lose a recoverable fault
 * behind a later unsupported candidate if none of them work. */
static int adapter_failure(int previous, int current)
{
    if (previous == MIO_ERR_DEVICE_LOST || current == MIO_ERR_DEVICE_LOST)
        return MIO_ERR_DEVICE_LOST;
    return current == MIO_ERR_UNSUPPORTED ? previous : current;
}

int mio_encoder_open(void *device, int codec, uint32_t input_width, uint32_t input_height,
    uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_kbps,
    uint32_t vbv_buffer_bits, int32_t gop, uint32_t min_qp,
    int same_adapter_only, MioSessionInfo *info, void **out, char *error, size_t size)
{
    if (!out) return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing encoder output");
    *out = NULL;
    if (!device || !info)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing capture device or session info");
    if (codec_id(codec) == AV_CODEC_ID_NONE)
        return fail_status(MIO_ERR_UNSUPPORTED, error, size, "unsupported codec %d", codec);
    if (!input_width || !input_height || !width || !height || !fps || !bitrate_kbps ||
        bitrate_kbps > 500000u)
        return fail_status(MIO_ERR_INVALID_ARG, error, size,
                           "invalid encoder dimensions, fps, or bitrate");

    ID3D11Device *capture_dev = (ID3D11Device *)device;
    HRESULT removed_reason = ID3D11Device_GetDeviceRemovedReason(capture_dev);
    if (FAILED(removed_reason))
        return fail_hr(error, size, "capture D3D11 device removed before encoder open", removed_reason);
    DXGI_ADAPTER_DESC1 cap_desc;
    int status = inspect_device_desc(capture_dev, &cap_desc, error, size);
    if (status < 0) return status;
    int failure = MIO_ERR_UNSUPPORTED;

    char cap_name[128] = {0};
    WideCharToMultiByte(CP_UTF8, 0, cap_desc.Description, -1, cap_name, sizeof(cap_name), NULL, NULL);

    char attempts[768] = {0};
    int tried_capture = 0;
    int64_t capture_luid = luid_to_i64(cap_desc.AdapterLuid);

    // Preferred path: capture adapter itself is a physical AMD/NVIDIA/Intel GPU (zero-copy).
    if (!(cap_desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
        vendor_from_id(cap_desc.VendorId) != MIO_HW_VENDOR_NONE) {
        tried_capture = 1;
        char local_err[256] = {0};
        status = open_encoder_on_device(
            capture_dev, &cap_desc, 0, codec, input_width, input_height,
            width, height, fps, bitrate_kbps, vbv_buffer_bits, gop, min_qp,
            info, out, local_err, sizeof(local_err));
        if (status == MIO_OK) return MIO_OK;
        failure = status;
        append_note(attempts, sizeof(attempts), "%s (0x%04x, %s): %s",
                    cap_name, cap_desc.VendorId,
                    encoder_name(vendor_from_id(cap_desc.VendorId), codec), local_err);
    }

    if (same_adapter_only)
        return fail_status(failure, error, size, "no local hardware encoder on %s: %s",
                           cap_name, tried_capture ? attempts : "unsupported capture adapter");

    // Cross-adapter path: capture runs on a virtual/non-encoder adapter (e.g.
    // Parsec/Zako/Microsoft Basic) or an adapter lacking the requested HW codec.
    // Never fall back to software encoding.
    PhysicalAdapterEntry candidates[MIO_MAX_ADAPTERS];
    HRESULT enumeration;
    size_t count = collect_physical_hw_adapters(
        candidates, MIO_MAX_ADAPTERS, tried_capture, capture_luid, 1, &enumeration);
    if (FAILED(enumeration)) {
        char note[128];
        status = fail_hr(note, sizeof(note), "enumerate encoder adapters", enumeration);
        failure = adapter_failure(failure, status);
        append_note(attempts, sizeof(attempts), "%s", note);
    }
    for (size_t i = 0; i < count; i++) {
        char cand_name[128] = {0};
        WideCharToMultiByte(CP_UTF8, 0, candidates[i].desc.Description, -1,
                            cand_name, sizeof(cand_name), NULL, NULL);
        char local_err[256] = {0};
        ID3D11Device *cand_dev = NULL;
        status = create_hardware_d3d11_device(
            candidates[i].adapter, &cand_dev, local_err, sizeof(local_err));
        if (status < 0) {
            failure = adapter_failure(failure, status);
            append_note(attempts, sizeof(attempts), "%s (0x%04x): %s",
                        cand_name, candidates[i].desc.VendorId, local_err);
            continue;
        }
        status = open_encoder_on_device(
            cand_dev, &candidates[i].desc, 1, codec, input_width, input_height,
            width, height, fps, bitrate_kbps, vbv_buffer_bits, gop, min_qp,
            info, out, local_err, sizeof(local_err));
        ID3D11Device_Release(cand_dev);
        if (status == MIO_OK) {
            release_physical_hw_adapters(candidates, count);
            return MIO_OK;
        }
        failure = adapter_failure(failure, status);
        append_note(attempts, sizeof(attempts), "%s (0x%04x, %s): %s",
                    cand_name, candidates[i].desc.VendorId,
                    encoder_name(vendor_from_id(candidates[i].desc.VendorId), codec), local_err);
    }
    release_physical_hw_adapters(candidates, count);

    if (tried_capture || count || FAILED(enumeration)) {
        return fail_status(failure, error, size,
                           "no supported hardware encoder for %s (software encoding is disabled): %s",
                           codec_label(codec), attempts);
    }
    return fail_status(failure, error, size,
                       "no physical hardware GPU encoder adapter (NVIDIA/AMD/Intel) found for %s "
                       "(capture adapter: %s, vendor 0x%04x); software encoding is disabled",
                       codec_label(codec), cap_name, cap_desc.VendorId);
}

int mio_encoder_set_bitrate(void *opaque, uint32_t bitrate_kbps,
                            uint32_t vbv_buffer_bits, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    if (!encoder || !encoder->codec) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size,
                           "invalid encoder handle for bitrate update");
    }
    if (bitrate_kbps == 0) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "bitrate must be non-zero");
    }
    if (bitrate_kbps > 500000u) {
        bitrate_kbps = 500000u;
    }
    if (encoder->vendor == MIO_HW_VENDOR_AMD) {
        return 0;
    }
    if (encoder->vendor != MIO_HW_VENDOR_NVIDIA && encoder->vendor != MIO_HW_VENDOR_INTEL) {
        return 0;
    }
    uint32_t effective_vbv = clamp_vbv_bits(bitrate_kbps, vbv_buffer_bits);
    encoder->codec->bit_rate = (int64_t)bitrate_kbps * 1000;
    encoder->codec->rc_max_rate = peak_bitrate_bps(bitrate_kbps);
    encoder->codec->rc_buffer_size = (int)effective_vbv;
    encoder->codec->rc_initial_buffer_occupancy = (int)(((uint64_t)effective_vbv * 3u) / 4u);
    return 1;
}

static int submit_encoder_frame(MioEncoder *encoder, AVFrame *frame, char *error, size_t size)
{
    int result = avcodec_send_frame(encoder->codec, frame);
    if (result == AVERROR(EAGAIN)) {
        encoder->retry_frame = frame;
        return 1;
    }
    av_frame_free(&frame);
    if (result < 0) return fail_encoder_av(encoder, error, size, "submit hardware frame to encoder", result);
    encoder->submitted++;
    return MIO_OK;
}

int mio_encoder_send(void *opaque, void *texture, int64_t pts_ms,
                     int force_keyframe, int nonblocking, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    if (!encoder || !encoder->codec)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "encoder is NULL");
    if (texture && (encoder->staged || encoder->retry_frame))
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "previous encode is still pending");
    if (encoder->retry_frame) {
        AVFrame *retry = encoder->retry_frame;
        encoder->retry_frame = NULL;
        return submit_encoder_frame(encoder, retry, error, size);
    }
    if (!texture && !encoder->staged)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "no pending capture transfer");

    AVFrame *frame = encoder->staged_frame;
    encoder->staged_frame = NULL;
    if (encoder->staged) {
        pts_ms = encoder->staged_pts;
        force_keyframe = encoder->staged_key;
    } else {
        frame = av_frame_alloc();
        if (!frame) return fail(error, size, "allocate encoder frame");
    }
    int conv_status = convert_texture(encoder, texture, nonblocking, frame, error, size);
    if (conv_status == 2) {
        encoder->staged_frame = frame;
        encoder->staged_pts = pts_ms;
        encoder->staged_key = force_keyframe;
        return 2;
    }
    if (conv_status < 0) {
        encoder->staged = 0;
        av_frame_free(&frame);
        return conv_status;
    }
    int is_key = force_keyframe || encoder->submitted == 0 ||
        (encoder->codec->gop_size > 0 &&
         encoder->submitted % (uint64_t)encoder->codec->gop_size == 0);

    frame->pts = pts_ms;
    frame->time_base = (AVRational){1, 1000};
    frame->color_range = AVCOL_RANGE_MPEG;
    frame->colorspace = AVCOL_SPC_BT709;
    frame->color_primaries = AVCOL_PRI_BT709;
    frame->color_trc = AVCOL_TRC_BT709;
    if (is_key) {
        frame->pict_type = AV_PICTURE_TYPE_I;
        frame->flags |= AV_FRAME_FLAG_KEY;
    }

    int result;
    if (encoder->qsv_frames) {
        AVFrame *qsv_frame = av_frame_alloc();
        if (!qsv_frame) {
            av_frame_free(&frame);
            return fail(error, size, "allocate QSV encoder frame");
        }
        qsv_frame->format = AV_PIX_FMT_QSV;
        qsv_frame->hw_frames_ctx = av_buffer_ref(encoder->qsv_frames);
        if (!qsv_frame->hw_frames_ctx) {
            av_frame_free(&qsv_frame);
            av_frame_free(&frame);
            return fail(error, size, "reference QSV hardware frame context");
        }
        result = av_hwframe_map(qsv_frame, frame, AV_HWFRAME_MAP_READ);
        if (result < 0) {
            av_frame_free(&qsv_frame);
            av_frame_free(&frame);
            return fail_encoder_av(encoder, error, size, "map D3D11 frame to Intel QSV surface", result);
        }
        qsv_frame->pts = pts_ms;
        qsv_frame->time_base = (AVRational){1, 1000};
        qsv_frame->color_range = AVCOL_RANGE_MPEG;
        qsv_frame->colorspace = AVCOL_SPC_BT709;
        qsv_frame->color_primaries = AVCOL_PRI_BT709;
        qsv_frame->color_trc = AVCOL_TRC_BT709;
        if (is_key) {
            qsv_frame->pict_type = AV_PICTURE_TYPE_I;
            qsv_frame->flags |= AV_FRAME_FLAG_KEY;
        }
        av_frame_free(&frame);
        frame = qsv_frame;
    }
    return submit_encoder_frame(encoder, frame, error, size);
}

int mio_encoder_receive(void *opaque, MioPacket *output, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    if (!encoder || !encoder->codec || !output) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "encoder or output packet is NULL");
    }
    memset(output, 0, sizeof(*output));
    if (!encoder->packet) encoder->packet = av_packet_alloc();
    AVPacket *packet = encoder->packet;
    if (!packet) return fail(error, size, "allocate encoded packet");
    int result = avcodec_receive_packet(encoder->codec, packet);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) return 1;
    if (result < 0)
        return fail_encoder_av(encoder, error, size, "receive hardware packet", result);
    if (!packet->data || packet->size <= 0)
        return fail(error, size, "hardware encoder returned empty packet");
    output->data = packet->data;
    output->size = (size_t)packet->size;
    output->pts_ms = packet->pts;
    output->key = !!(packet->flags & AV_PKT_FLAG_KEY);
    return 0;
}

void mio_encoder_close(void *opaque)
{
    MioEncoder *encoder = opaque;
    if (!encoder) return;
    av_frame_free(&encoder->staged_frame);
    av_frame_free(&encoder->retry_frame);
    av_packet_free(&encoder->packet);
    avcodec_free_context(&encoder->codec);
    release_processor(&encoder->conversion);
    release_processor(&encoder->source_conversion);
    if (encoder->upload_texture) ID3D11Texture2D_Release(encoder->upload_texture);
    if (encoder->capture_staging) ID3D11Texture2D_Release(encoder->capture_staging);
    if (encoder->capture_context) ID3D11DeviceContext_Release(encoder->capture_context);
    if (encoder->capture_device) ID3D11Device_Release(encoder->capture_device);
    av_buffer_unref(&encoder->qsv_frames);
    av_buffer_unref(&encoder->qsv_device);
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

static int local_hardware_device(ID3D11Device **out, char *error, size_t size)
{
    PhysicalAdapterEntry candidates[MIO_MAX_ADAPTERS];
    HRESULT enumeration;
    size_t count = collect_physical_hw_adapters(candidates, MIO_MAX_ADAPTERS, 0, 0, 0, &enumeration);
    int failure = MIO_ERR_UNSUPPORTED;
    if (FAILED(enumeration))
        failure = fail_hr(error, size, "enumerate decoder adapters", enumeration);
    else if (!count)
        return fail_status(MIO_ERR_UNSUPPORTED, error, size, "no physical decoder adapter");

    for (size_t i = 0; i < count; i++) {
        char note[256] = {0};
        int status = create_hardware_d3d11_device(candidates[i].adapter, out, note, sizeof(note));
        if (status == MIO_OK) {
            failure = MIO_OK;
            break;
        }
        failure = adapter_failure(failure, status);
        if (failure == status) fail(error, size, "%s", note);
    }
    release_physical_hw_adapters(candidates, count);
    return failure;
}

static int fail_decoder_av(MioDecoder *decoder, char *error, size_t size,
                           const char *operation, int result)
{
    return fail_device_av(device_context(decoder->device)->device, error, size, operation, result);
}

static int open_decoder_internal(AVBufferRef *shared_device, int codec,
                                 MioSessionInfo *info, void **out, char *error, size_t size)
{
    if (!out) return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing decoder output");
    *out = NULL;
    const char *name = decoder_name(codec);
    const AVCodec *implementation = name ? avcodec_find_decoder_by_name(name) : NULL;
    if (!implementation || implementation->id != codec_id(codec))
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "fixed FFmpeg build has no requested native decoder");
    int supports_d3d11 = 0;
    for (int index = 0; ; index++) {
        const AVCodecHWConfig *config = avcodec_get_hw_config(implementation, index);
        if (!config) break;
        if (config->device_type == AV_HWDEVICE_TYPE_D3D11VA &&
            config->pix_fmt == AV_PIX_FMT_D3D11 &&
            (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) supports_d3d11 = 1;
    }
    if (!supports_d3d11)
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "decoder has no D3D11 hardware configuration");

    MioDecoder *decoder = av_mallocz(sizeof(*decoder));
    if (!decoder) return fail(error, size, "allocate decoder");
    decoder->info.codec = codec;
    int status;
    if (shared_device) {
        AVD3D11VADeviceContext *d3d = device_context(shared_device);
        if (!d3d || !d3d->device) {
            status = fail_status(MIO_ERR_INVALID_ARG, error, size,
                                 "invalid shared D3D11VA device context");
            goto failed;
        }
        HRESULT reason = ID3D11Device_GetDeviceRemovedReason(d3d->device);
        if (FAILED(reason)) {
            status = fail_hr(error, size, "shared D3D11 device before decoder open", reason);
            goto failed;
        }
        status = describe_device(d3d->device, &decoder->info, error, size);
        if (status < 0) goto failed;
        decoder->device = av_buffer_ref(shared_device);
        if (!decoder->device) {
            status = fail(error, size, "reference shared D3D11VA device context");
            goto failed;
        }
    } else {
        ID3D11Device *device = NULL;
        status = local_hardware_device(&device, error, size);
        if (status < 0) goto failed;
        status = describe_device(device, &decoder->info, error, size);
        if (status == MIO_OK) status = wrap_device(device, &decoder->device, error, size);
        ID3D11Device_Release(device);
        if (status < 0) goto failed;
    }
    decoder->codec = avcodec_alloc_context3(implementation);
    if (!decoder->codec) {
        status = fail(error, size, "allocate D3D11 decoder context");
        goto failed;
    }
    decoder->codec->hw_device_ctx = av_buffer_ref(decoder->device);
    if (!decoder->codec->hw_device_ctx) {
        status = fail(error, size, "attach shared D3D11VA device context to decoder");
        goto failed;
    }
    decoder->codec->get_format = hardware_only_format;
    decoder->codec->thread_count = 1;
    decoder->codec->flags |= AV_CODEC_FLAG_LOW_DELAY | AV_CODEC_FLAG_COPY_OPAQUE;
    if (shared_device) {
        /* Reserve spare pool slots so caching the last presented frame for resize re-blit
           never starves H.264/HEVC/AV1 DPB allocation. */
        decoder->codec->extra_hw_frames = 2;
    }
    decoder->codec->pkt_timebase = (AVRational){1, 1000};
    int result = avcodec_open2(decoder->codec, implementation, NULL);
    if (result < 0) {
        status = fail_decoder_av(decoder, error, size, "open hardware-only D3D11 decoder", result);
        goto failed;
    }
    snprintf(decoder->info.implementation, sizeof(decoder->info.implementation), "%s/d3d11va", implementation->name);
    snprintf(decoder->info.hardware_format, sizeof(decoder->info.hardware_format), "d3d11");
    if (info) *info = decoder->info;
    *out = decoder;
    return MIO_OK;
failed:
    mio_decoder_close(decoder);
    return status;
}

int mio_decoder_open(int codec, MioSessionInfo *info, void **out, char *error, size_t size)
{
    return open_decoder_internal(NULL, codec, info, out, error, size);
}

static int send_access_unit(void *opaque, const uint8_t *data, size_t data_size,
                            AVBufferRef **owned, uint64_t seq, int64_t pts_ms,
                            char *error, size_t size)
{
    MioDecoder *decoder = opaque;
    if (!decoder || !decoder->codec) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "decoder is not initialized");
    }
    /* Never forward NULL or 0-byte packets to avcodec_send_packet (triggers irreversible EOF drain). */
    if (!data || data_size == 0u || data_size > (size_t)INT_MAX) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size,
                           "encoded access unit must be non-empty and within INT_MAX");
    }
    if (decoder->pending)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "retry pending decoder packet first");
    if (!decoder->packet) decoder->packet = av_packet_alloc();
    AVPacket *packet = decoder->packet;
    if (!packet) return fail(error, size, "allocate decoder packet");

    /* FFmpeg can retain the backing allocation after send succeeds. Never
       overwrite a shared payload, even when the next AU is smaller. */
    size_t capacity = data_size + AV_INPUT_BUFFER_PADDING_SIZE;
    if (owned) {
        av_buffer_unref(&packet->buf);
        packet->buf = *owned;
        *owned = NULL;
    } else {
        if (!packet->buf || packet->buf->size < capacity || !av_buffer_is_writable(packet->buf)) {
            av_buffer_unref(&packet->buf);
            packet->data = NULL;
            packet->buf = av_buffer_alloc(capacity);
            if (!packet->buf) return fail(error, size, "allocate decoder packet bytes");
        }
        memcpy(packet->buf->data, data, data_size);
        memset(packet->buf->data + data_size, 0, AV_INPUT_BUFFER_PADDING_SIZE);
    }
    packet->data = packet->buf->data;
    packet->size = (int)data_size;
    packet->pts = packet->dts = pts_ms;
    packet->time_base = (AVRational){1, 1000};
    av_buffer_unref(&packet->opaque_ref);
    packet->opaque_ref = av_buffer_alloc(sizeof(MioPacketIdentity));
    if (!packet->opaque_ref) {
        av_packet_unref(packet);
        return fail(error, size, "allocate decoded-frame identity");
    }
    MioPacketIdentity identity = {decoder->generation, seq, pts_ms};
    memcpy(packet->opaque_ref->data, &identity, sizeof(identity));
    decoder->pending = 1;
    return mio_decoder_retry(decoder, error, size);
}

int mio_decoder_send(void *opaque, const uint8_t *data, size_t data_size,
                     uint64_t seq, int64_t pts_ms, char *error, size_t size)
{
    return send_access_unit(opaque, data, data_size, NULL, seq, pts_ms, error, size);
}

_Static_assert(MIO_PACKET_PADDING >= AV_INPUT_BUFFER_PADDING_SIZE, "insufficient input padding");

int mio_decoder_send_owned(void *opaque, uint8_t *data, size_t data_size,
                           uint64_t seq, int64_t pts_ms, MioReleasePacket release, void *owner,
                           char *error, size_t size)
{
    if (!release) return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing packet release");
    if (!data || !data_size || data_size > (size_t)INT_MAX - MIO_PACKET_PADDING) {
        release(owner, data);
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "invalid owned access unit");
    }
    AVBufferRef *owned = av_buffer_create(data, data_size + MIO_PACKET_PADDING,
                                          release, owner, AV_BUFFER_FLAG_READONLY);
    if (!owned) {
        release(owner, data);
        return fail(error, size, "wrap owned access unit");
    }
    int result = send_access_unit(opaque, data, data_size, &owned, seq, pts_ms, error, size);
    av_buffer_unref(&owned);
    return result;
}

int mio_decoder_retry(void *opaque, char *error, size_t size)
{
    MioDecoder *decoder = opaque;
    if (!decoder || !decoder->pending)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "no pending decoder packet");
    int result = avcodec_send_packet(decoder->codec, decoder->packet);
    if (result == AVERROR(EAGAIN)) return 1;
    decoder->pending = 0;
    av_buffer_unref(&decoder->packet->opaque_ref);
    if (!av_buffer_is_writable(decoder->packet->buf)) av_packet_unref(decoder->packet);
    if (result < 0) return fail_decoder_av(decoder, error, size, "submit compressed access unit", result);
    return 0;
}

int mio_decoder_flush(void *opaque, void *presenter_opaque, char *error, size_t size)
{
    MioDecoder *decoder = opaque;
    MioPresenter *presenter = presenter_opaque;
    if (!decoder || !decoder->codec || !presenter || !presenter->device ||
        decoder->device->data != presenter->device->data)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "decoder/presenter device changed");
    mio_presenter_retire_candidate(presenter);
    HRESULT hr = ID3D11Device_GetDeviceRemovedReason(device_context(decoder->device)->device);
    if (FAILED(hr)) return fail_hr(error, size, "flush removed decoder device", hr);
    decoder->generation++;
    decoder->pending = 0;
    if (decoder->packet) av_packet_unref(decoder->packet);
    avcodec_flush_buffers(decoder->codec);
    return MIO_OK;
}

int mio_decoder_receive(void *opaque, MioDecodedFrame *output,
                        MioSessionInfo *info, char *error, size_t size)
{
    MioDecoder *decoder = opaque;
    if (!decoder || !decoder->codec || !output) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "decoder or output frame is NULL");
    }
    memset(output, 0, sizeof(*output));
    AVFrame *hardware = av_frame_alloc();
    AVFrame *cpu = av_frame_alloc();
    int status = MIO_ERR_INTERNAL;
    if (!hardware || !cpu) {
        av_frame_free(&hardware); av_frame_free(&cpu); return fail(error, size, "allocate decoder frames");
    }
    int result = avcodec_receive_frame(decoder->codec, hardware);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_frame_free(&hardware); av_frame_free(&cpu); return 1;
    }
    if (result < 0) {
        status = fail_decoder_av(decoder, error, size, "receive hardware decoded frame", result);
        goto failed;
    }
    if (hardware->format != AV_PIX_FMT_D3D11 || !hardware->hw_frames_ctx || !hardware->data[0]) {
        status = fail_status(MIO_ERR_UNSUPPORTED, error, size,
                             "decoder returned a software or non-D3D11 frame; forbidden");
        goto failed;
    }
    if (hardware->width <= 0 || hardware->height <= 0) {
        fail(error, size, "decoder returned invalid frame dimensions"); goto failed;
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
    output->hardware.visible_width = (uint32_t)hardware->width;
    output->hardware.visible_height = (uint32_t)hardware->height;
    AVHWFramesContext *frame_context = (AVHWFramesContext *)hardware->hw_frames_ctx->data;
    const char *sw_fmt = av_get_pix_fmt_name(frame_context->sw_format);
    snprintf(output->hardware.format, sizeof(output->hardware.format), "d3d11/%s",
             sw_fmt ? sw_fmt : "unknown");
    // This is readback of an already-proven hardware frame, not software decoding.
    result = av_hwframe_transfer_data(cpu, hardware, 0);
    if (result < 0) {
        status = fail_decoder_av(decoder, error, size, "read back hardware decoded frame", result);
        goto failed;
    }
    uint32_t out_w = (uint32_t)hardware->width;
    uint32_t out_h = (uint32_t)hardware->height;
    if (out_w > (uint32_t)(INT_MAX / 4) ||
        (size_t)out_h > SIZE_MAX / ((size_t)out_w * 4u)) {
        fail(error, size, "decoded BGRA buffer dimensions overflow"); goto failed;
    }
    output->width = out_w;
    output->height = out_h;
    output->stride = out_w * 4u;
    output->size = (size_t)output->stride * (size_t)out_h;
    output->data = av_malloc(output->size);
    if (!output->data) { fail(error, size, "allocate owned decoded BGRA pixels"); goto failed; }
    decoder->scaler = sws_getCachedContext(decoder->scaler, output->width, output->height,
        cpu->format, output->width, output->height, AV_PIX_FMT_BGRA, SWS_BILINEAR,
        NULL, NULL, NULL);
    if (!decoder->scaler) { fail(error, size, "create NV12-to-BGRA readback converter"); goto failed; }
    const int *coefficients = sws_getCoefficients(SWS_CS_ITU709);
    if (sws_setColorspaceDetails(decoder->scaler, coefficients,
            hardware->color_range == AVCOL_RANGE_JPEG, coefficients, 1, 0,
            1 << 16, 1 << 16) < 0) {
        fail(error, size, "configure BT.709 colorspace for decoded BGRA readback");
        goto failed;
    }
    uint8_t *destination[4] = {output->data, NULL, NULL, NULL};
    int strides[4] = {(int)output->stride, 0, 0, 0};
    result = sws_scale(decoder->scaler, (const uint8_t *const *)cpu->data,
        cpu->linesize, 0, (int)output->height, destination, strides);
    if (result != (int)output->height) { fail(error, size, "incomplete decoded BGRA readback"); goto failed; }
    output->seq = identity.seq;
    output->pts_ms = identity.pts_ms;
    decoder->info.visible_width = output->width;
    decoder->info.visible_height = output->height;
    decoder->info.coded_width = (uint32_t)decoder->codec->coded_width;
    decoder->info.coded_height = (uint32_t)decoder->codec->coded_height;
    snprintf(decoder->info.hardware_format, sizeof(decoder->info.hardware_format), "%s", output->hardware.format);
    if (info) *info = decoder->info;
    av_frame_free(&hardware);
    av_frame_free(&cpu);
    return 0;
failed:
    av_freep(&output->data);
    output->size = 0;
    av_frame_free(&hardware);
    av_frame_free(&cpu);
    return status;
}

void mio_decoder_close(void *opaque)
{
    MioDecoder *decoder = opaque;
    if (!decoder) return;
    av_packet_free(&decoder->packet);
    avcodec_free_context(&decoder->codec);
    av_buffer_unref(&decoder->device);
    sws_freeContext(decoder->scaler);
    av_free(decoder);
}

static uint32_t qpc_elapsed_us(LARGE_INTEGER start, LARGE_INTEGER end, LARGE_INTEGER freq)
{
    if (freq.QuadPart <= 0 || end.QuadPart <= start.QuadPart) return 0;
    uint64_t ticks = (uint64_t)(end.QuadPart - start.QuadPart);
    uint64_t us = (ticks * 1000000ULL) / (uint64_t)freq.QuadPart;
    return us > UINT32_MAX ? UINT32_MAX : (uint32_t)us;
}

static RECT compute_letterbox_rect(uint32_t client_w, uint32_t client_h,
                                   uint32_t visible_w, uint32_t visible_h)
{
    RECT rect = {0, 0, (LONG)client_w, (LONG)client_h};
    if (client_w == 0 || client_h == 0 || visible_w == 0 || visible_h == 0) {
        return rect;
    }
    uint32_t out_w = client_w;
    uint32_t out_h = client_h;
    if ((uint64_t)client_w * (uint64_t)visible_h >= (uint64_t)client_h * (uint64_t)visible_w) {
        out_h = client_h;
        out_w = (uint32_t)(((uint64_t)client_h * (uint64_t)visible_w) / (uint64_t)visible_h);
        if (out_w < 1) out_w = 1;
        if (out_w > client_w) out_w = client_w;
    } else {
        out_w = client_w;
        out_h = (uint32_t)(((uint64_t)client_w * (uint64_t)visible_h) / (uint64_t)visible_w);
        if (out_h < 1) out_h = 1;
        if (out_h > client_h) out_h = client_h;
    }
    rect.left = (LONG)((client_w - out_w) / 2);
    rect.top = (LONG)((client_h - out_h) / 2);
    rect.right = rect.left + (LONG)out_w;
    rect.bottom = rect.top + (LONG)out_h;
    return rect;
}

static void presenter_release_inputs(MioPresenter *presenter)
{
    for (size_t i = 0; i < ARRAYSIZE(presenter->slice_views); ++i) {
        if (presenter->slice_views[i]) {
            ID3D11VideoProcessorInputView_Release(presenter->slice_views[i]);
            presenter->slice_views[i] = NULL;
        }
    }
    presenter->input_array = NULL;
}

static void presenter_release_video_processor(MioPresenter *presenter)
{
    presenter_release_inputs(presenter);
    if (presenter->backbuffer_view) {
        ID3D11VideoProcessorOutputView_Release(presenter->backbuffer_view);
        presenter->backbuffer_view = NULL;
        presenter->backbuffer = NULL;
    }
    if (presenter->processor) {
        ID3D11VideoProcessor_Release(presenter->processor);
        presenter->processor = NULL;
    }
    if (presenter->processor_enum) {
        ID3D11VideoProcessorEnumerator_Release(presenter->processor_enum);
        presenter->processor_enum = NULL;
    }
    presenter->vp_in_width = 0;
    presenter->vp_in_height = 0;
    presenter->vp_out_width = 0;
    presenter->vp_out_height = 0;
}

static void presenter_release_resources(MioPresenter *presenter)
{
    mio_presenter_retire_candidate(presenter);
    av_frame_free(&presenter->committed.frame);
    presenter->committed = (MioPicture){0};
    presenter_release_video_processor(presenter);
    if (presenter->frame_latency_waitable) {
        CloseHandle(presenter->frame_latency_waitable);
        presenter->frame_latency_waitable = NULL;
    }
    if (presenter->swap_chain2) {
        IDXGISwapChain2_Release(presenter->swap_chain2);
        presenter->swap_chain2 = NULL;
    }
    if (presenter->swap_chain) {
        IDXGISwapChain1_Release(presenter->swap_chain);
        presenter->swap_chain = NULL;
    }
    av_buffer_unref(&presenter->device);
}

static int presenter_init_device_and_swapchain(MioPresenter *presenter,
                                               uint32_t width, uint32_t height,
                                               char *error, size_t size)
{
    ID3D11Device *device = NULL;
    int status = local_hardware_device(&device, error, size);
    if (status < 0) return status;

    DXGI_ADAPTER_DESC1 desc;
    status = inspect_device_desc(device, &desc, error, size);
    if (status < 0) {
        ID3D11Device_Release(device);
        return status;
    }
    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) {
        ID3D11Device_Release(device);
        return fail_status(MIO_ERR_UNSUPPORTED, error, size, "a software D3D11 adapter is forbidden");
    }

    status = wrap_device(device, &presenter->device, error, size);
    ID3D11Device_Release(device);
    if (status < 0) return status;

    AVD3D11VADeviceContext *d3d = device_context(presenter->device);
    if (!d3d || !d3d->device || !d3d->device_context || !d3d->video_device ||
        !d3d->video_context || !d3d->lock || !d3d->unlock) {
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "D3D11VA device context lacks required video or lock interfaces");
    }

    IDXGIDevice *dxgi_device = NULL;
    IDXGIAdapter *adapter = NULL;
    IDXGIFactory2 *factory2 = NULL;
    IDXGIFactory5 *factory5 = NULL;
    HRESULT hr = ID3D11Device_QueryInterface(d3d->device, &IID_IDXGIDevice, (void **)&dxgi_device);
    if (FAILED(hr) || !dxgi_device) {
        return fail_hr(error, size, "presenter QueryInterface IDXGIDevice", hr);
    }
    hr = IDXGIDevice_GetAdapter(dxgi_device, &adapter);
    IDXGIDevice_Release(dxgi_device);
    if (FAILED(hr) || !adapter) {
        return fail_hr(error, size, "presenter DXGI GetAdapter", hr);
    }
    hr = IDXGIAdapter_GetParent(adapter, &IID_IDXGIFactory2, (void **)&factory2);
    IDXGIAdapter_Release(adapter);
    if (FAILED(hr) || !factory2) {
        return fail_hr(error, size, "presenter DXGI GetParent IDXGIFactory2", hr);
    }

    int allow_tearing = 0;
    if (SUCCEEDED(IDXGIFactory2_QueryInterface(factory2, &IID_IDXGIFactory5, (void **)&factory5)) &&
        factory5) {
        BOOL supported = FALSE;
        if (SUCCEEDED(IDXGIFactory5_CheckFeatureSupport(
                factory5, DXGI_FEATURE_PRESENT_ALLOW_TEARING, &supported, sizeof(supported))) &&
            supported) {
            allow_tearing = 1;
        }
        IDXGIFactory5_Release(factory5);
    }

    uint32_t sc_w = width > 0 ? width : 1;
    uint32_t sc_h = height > 0 ? height : 1;

    DXGI_SWAP_CHAIN_DESC1 sc_desc;
    memset(&sc_desc, 0, sizeof(sc_desc));
    sc_desc.Width = sc_w;
    sc_desc.Height = sc_h;
    sc_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
    sc_desc.Stereo = FALSE;
    sc_desc.SampleDesc.Count = 1;
    sc_desc.SampleDesc.Quality = 0;
    sc_desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
    sc_desc.BufferCount = 3;
    sc_desc.Scaling = DXGI_SCALING_STRETCH;
    sc_desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
    sc_desc.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
    sc_desc.Flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT |
                    (allow_tearing ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0u);

    hr = IDXGIFactory2_CreateSwapChainForHwnd(
        factory2, (IUnknown *)d3d->device, presenter->hwnd, &sc_desc, NULL, NULL,
        &presenter->swap_chain);
    if (FAILED(hr) && allow_tearing && !is_device_lost_hr(hr)) {
        allow_tearing = 0;
        sc_desc.Flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
        hr = IDXGIFactory2_CreateSwapChainForHwnd(
            factory2, (IUnknown *)d3d->device, presenter->hwnd, &sc_desc, NULL, NULL,
            &presenter->swap_chain);
    }
    if (SUCCEEDED(hr) && presenter->swap_chain) {
        IDXGIFactory2_MakeWindowAssociation(
            factory2, presenter->hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
    }
    IDXGIFactory2_Release(factory2);
    if (FAILED(hr) || !presenter->swap_chain) {
        return fail_hr(error, size, "DXGI CreateSwapChainForHwnd", hr);
    }

    presenter->swap_chain_flags = sc_desc.Flags;
    presenter->allow_tearing = allow_tearing;
    presenter->width = width;
    presenter->height = height;

    hr = IDXGISwapChain1_QueryInterface(
        presenter->swap_chain, &IID_IDXGISwapChain2, (void **)&presenter->swap_chain2);
    if (SUCCEEDED(hr) && presenter->swap_chain2) {
        (void)IDXGISwapChain2_SetMaximumFrameLatency(presenter->swap_chain2, 1);
        presenter->frame_latency_waitable =
            IDXGISwapChain2_GetFrameLatencyWaitableObject(presenter->swap_chain2);
    }

    memset(&presenter->info, 0, sizeof(presenter->info));
    presenter->info.adapter_luid = luid_to_i64(desc.AdapterLuid);
    presenter->info.vendor_id = desc.VendorId;
    presenter->info.device_id = desc.DeviceId;
    presenter->info.allow_tearing = (uint32_t)allow_tearing;
    presenter->info.width = width;
    presenter->info.height = height;
    WideCharToMultiByte(CP_UTF8, 0, desc.Description, -1, presenter->info.adapter_name,
                        sizeof(presenter->info.adapter_name), NULL, NULL);
    snprintf(presenter->info.ffmpeg_version, sizeof(presenter->info.ffmpeg_version),
             "%s", av_version_info());
    return 0;
}

static int presenter_ensure_video_processor(MioPresenter *presenter,
                                            AVD3D11VADeviceContext *d3d,
                                            uint32_t in_w, uint32_t in_h,
                                            uint32_t out_w, uint32_t out_h,
                                            char *error, size_t size)
{
    if (presenter->processor && presenter->processor_enum &&
        presenter->vp_in_width == in_w && presenter->vp_in_height == in_h &&
        presenter->vp_out_width == out_w && presenter->vp_out_height == out_h) {
        return 0;
    }
    presenter_release_video_processor(presenter);

    D3D11_VIDEO_PROCESSOR_CONTENT_DESC content_desc;
    memset(&content_desc, 0, sizeof(content_desc));
    content_desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
    content_desc.InputFrameRate.Numerator = 60;
    content_desc.InputFrameRate.Denominator = 1;
    content_desc.InputWidth = in_w;
    content_desc.InputHeight = in_h;
    content_desc.OutputFrameRate.Numerator = 60;
    content_desc.OutputFrameRate.Denominator = 1;
    content_desc.OutputWidth = out_w;
    content_desc.OutputHeight = out_h;
    content_desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;

    HRESULT hr = ID3D11VideoDevice_CreateVideoProcessorEnumerator(
        d3d->video_device, &content_desc, &presenter->processor_enum);
    if (FAILED(hr) || !presenter->processor_enum) {
        return fail_hr(error, size, "presenter CreateVideoProcessorEnumerator", hr);
    }
    hr = ID3D11VideoDevice_CreateVideoProcessor(
        d3d->video_device, presenter->processor_enum, 0, &presenter->processor);
    if (FAILED(hr) || !presenter->processor) {
        presenter_release_video_processor(presenter);
        return fail_hr(error, size, "presenter CreateVideoProcessor", hr);
    }
    presenter->vp_in_width = in_w;
    presenter->vp_in_height = in_h;
    presenter->vp_out_width = out_w;
    presenter->vp_out_height = out_h;
    return 0;
}

static int presenter_do_present(MioPresenter *presenter, int vsync, uint32_t *presented,
                                char *error, size_t size)
{
    /* Wait on frame-latency waitable object OUTSIDE the D3D11VA device lock and
       only right before calling Present(), so an early blit/GetBuffer error can
       never consume a semaphore token before Present() is reached (which would
       lock all future frames into the 50ms timeout). Pass bAlertable=FALSE since
       this thread does not service APCs (avoids unhandled WAIT_IO_COMPLETION
       wakeups). When tearing is active and vsync is off, perform a 0ms
       non-blocking drain so signaled DXGI tokens do not accumulate and drift if
       vsync is toggled on later, with zero latency stall. */
    if (presenter->frame_latency_waitable) {
        if (vsync || !presenter->allow_tearing) {
            WaitForSingleObjectEx(presenter->frame_latency_waitable, 50, FALSE);
        } else {
            WaitForSingleObjectEx(presenter->frame_latency_waitable, 0, FALSE);
        }
    }
    UINT sync_interval = vsync ? 1u : 0u;
    UINT flags = (!vsync && presenter->allow_tearing) ? DXGI_PRESENT_ALLOW_TEARING : 0u;
    HRESULT hr = IDXGISwapChain1_Present(presenter->swap_chain, sync_interval, flags);
    if (hr == DXGI_ERROR_INVALID_CALL && flags == DXGI_PRESENT_ALLOW_TEARING) {
        hr = IDXGISwapChain1_Present(presenter->swap_chain, 0u, 0u);
    }
    if (FAILED(hr)) {
        return fail_hr(error, size, "DXGI Present", hr);
    }
    /* DXGI_STATUS_OCCLUDED is successful but did not display this picture. */
    if (presented) *presented = hr == S_OK;
    return 0;
}

static int presenter_blit_and_present_frame(MioPresenter *presenter, AVFrame *frame,
                                            uint32_t expected_w, uint32_t expected_h,
                                            int vsync, uint32_t *out_presented,
                                            uint32_t *out_present_us,
                                            char *error, size_t size)
{
    if (out_presented) *out_presented = 0;
    if (out_present_us) *out_present_us = 0;
    if (!presenter || !presenter->swap_chain || !presenter->device) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "presenter is not initialized");
    }
    if (presenter->width == 0 || presenter->height == 0) {
        /* Window is minimized or zero-sized; skip present cleanly. */
        return 0;
    }

    AVD3D11VADeviceContext *d3d = device_context(presenter->device);
    ID3D11Texture2D *src_texture = (ID3D11Texture2D *)frame->data[0];
    UINT array_slice = (UINT)(intptr_t)frame->data[1];

    D3D11_TEXTURE2D_DESC src_desc;
    ID3D11Texture2D_GetDesc(src_texture, &src_desc);
    uint32_t coded_w = src_desc.Width;
    uint32_t coded_h = src_desc.Height;
    uint32_t vis_w = (frame->width > 0 && (uint32_t)frame->width <= coded_w)
                         ? (uint32_t)frame->width
                         : coded_w;
    uint32_t vis_h = (frame->height > 0 && (uint32_t)frame->height <= coded_h)
                         ? (uint32_t)frame->height
                         : coded_h;

    uint32_t crop_l = (frame->crop_left < vis_w) ? (uint32_t)frame->crop_left : 0u;
    uint32_t crop_t = (frame->crop_top < vis_h) ? (uint32_t)frame->crop_top : 0u;
    uint32_t crop_r = (frame->crop_right < vis_w && vis_w - (uint32_t)frame->crop_right > crop_l)
                          ? (vis_w - (uint32_t)frame->crop_right)
                          : vis_w;
    uint32_t crop_b = (frame->crop_bottom < vis_h && vis_h - (uint32_t)frame->crop_bottom > crop_t)
                          ? (vis_h - (uint32_t)frame->crop_bottom)
                          : vis_h;

    /* Crop hardware encoder alignment padding (e.g. AMD AMF AV1 1920x1082 -> 1920x1080
       or 64x16 alignment) to the negotiated visible desktop rectangle so the rendered
       aspect ratio matches viewer pointer letterboxing pixel-for-pixel. */
    uint32_t eff_w = crop_r - crop_l;
    uint32_t eff_h = crop_b - crop_t;
    if (expected_w > 0 && expected_h > 0 &&
        expected_w <= eff_w && expected_h <= eff_h &&
        (eff_w - expected_w) < 64u && (eff_h - expected_h) < 64u) {
        crop_r = crop_l + expected_w;
        crop_b = crop_t + expected_h;
    }

    RECT src_rect = {(LONG)crop_l, (LONG)crop_t, (LONG)crop_r, (LONG)crop_b};
    RECT dst_rect = compute_letterbox_rect(
        presenter->width, presenter->height, crop_r - crop_l, crop_b - crop_t);
    RECT target_rect = {0, 0, (LONG)presenter->width, (LONG)presenter->height};

    LARGE_INTEGER t0 = {0}, t1 = {0};
    QueryPerformanceCounter(&t0);

    ID3D11Texture2D *backbuffer = NULL;
    int cache_slice = src_desc.ArraySize > 1 && array_slice < ARRAYSIZE(presenter->slice_views);
    ID3D11VideoProcessorInputView *in_view = NULL;
    ID3D11VideoProcessorOutputView *out_view = NULL;
    int status = 0;

    lock_d3d11(d3d);
#ifdef MIO_TRACE_PROCESSOR_VIEWS
    LARGE_INTEGER locked;
    QueryPerformanceCounter(&locked);
#endif

    HRESULT hr = IDXGISwapChain1_GetBuffer(
        presenter->swap_chain, 0, &IID_ID3D11Texture2D, (void **)&backbuffer);
    if (FAILED(hr) || !backbuffer) {
        status = fail_hr(error, size, "DXGI GetBuffer(0)", hr);
        goto unlock_cleanup;
    }

    status = presenter_ensure_video_processor(
        presenter, d3d, coded_w, coded_h, presenter->width, presenter->height, error, size);
    if (status < 0) goto unlock_cleanup;

    if (presenter->input_array && presenter->input_array != src_texture)
        presenter_release_inputs(presenter);
    if (cache_slice) in_view = presenter->slice_views[array_slice];
    if (!in_view) {
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC iv_desc = {0};
        iv_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        iv_desc.Texture2D.ArraySlice = array_slice;
        hr = ID3D11VideoDevice_CreateVideoProcessorInputView(
            d3d->video_device, (ID3D11Resource *)src_texture, presenter->processor_enum,
            &iv_desc, &in_view);
        if (FAILED(hr) || !in_view) {
            status = fail_hr(error, size, "presenter CreateVideoProcessorInputView", hr);
            goto unlock_cleanup;
        }
        VIEW_CREATED(presenter, inputs);
        if (cache_slice) {
            presenter->input_array = src_texture;
            presenter->slice_views[array_slice] = in_view;
        }
    }

    if (presenter->backbuffer != backbuffer) {
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov_desc = {0};
        ov_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(
            d3d->video_device, (ID3D11Resource *)backbuffer, presenter->processor_enum,
            &ov_desc, &out_view);
        if (FAILED(hr) || !out_view) {
            status = fail_hr(error, size, "presenter CreateVideoProcessorOutputView", hr);
            goto unlock_cleanup;
        }
        VIEW_CREATED(presenter, outputs);
        if (presenter->backbuffer_view)
            ID3D11VideoProcessorOutputView_Release(presenter->backbuffer_view);
        presenter->backbuffer_view = out_view;
        presenter->backbuffer = backbuffer;
    }
    out_view = presenter->backbuffer_view;

    ID3D11VideoContext_VideoProcessorSetStreamFrameFormat(
        d3d->video_context, presenter->processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
    ID3D11VideoContext_VideoProcessorSetStreamAutoProcessingMode(
        d3d->video_context, presenter->processor, 0, FALSE);

    D3D11_VIDEO_PROCESSOR_COLOR_SPACE in_cs;
    memset(&in_cs, 0, sizeof(in_cs));
    in_cs.Usage = 0;
    in_cs.RGB_Range = 0;
    in_cs.YCbCr_Matrix = 1; /* BT.709 */
    in_cs.YCbCr_xvYCC = 0;
    in_cs.Nominal_Range = (frame->color_range == AVCOL_RANGE_JPEG)
                              ? D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255
                              : D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
    ID3D11VideoContext_VideoProcessorSetStreamColorSpace(
        d3d->video_context, presenter->processor, 0, &in_cs);

    D3D11_VIDEO_PROCESSOR_COLOR_SPACE out_cs;
    memset(&out_cs, 0, sizeof(out_cs));
    out_cs.Usage = 0;
    out_cs.RGB_Range = 0; /* Full range RGB 0-255 */
    out_cs.YCbCr_Matrix = 1;
    out_cs.YCbCr_xvYCC = 0;
    out_cs.Nominal_Range = D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
    ID3D11VideoContext_VideoProcessorSetOutputColorSpace(
        d3d->video_context, presenter->processor, &out_cs);

    D3D11_VIDEO_COLOR bg_black;
    memset(&bg_black, 0, sizeof(bg_black));
    bg_black.RGBA.R = 0.0f;
    bg_black.RGBA.G = 0.0f;
    bg_black.RGBA.B = 0.0f;
    bg_black.RGBA.A = 1.0f;
    ID3D11VideoContext_VideoProcessorSetOutputBackgroundColor(
        d3d->video_context, presenter->processor, FALSE, &bg_black);
    ID3D11VideoContext_VideoProcessorSetOutputAlphaFillMode(
        d3d->video_context, presenter->processor,
        D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE, 0);

    ID3D11VideoContext_VideoProcessorSetStreamSourceRect(
        d3d->video_context, presenter->processor, 0, TRUE, &src_rect);
    ID3D11VideoContext_VideoProcessorSetStreamDestRect(
        d3d->video_context, presenter->processor, 0, TRUE, &dst_rect);
    ID3D11VideoContext_VideoProcessorSetOutputTargetRect(
        d3d->video_context, presenter->processor, TRUE, &target_rect);

    D3D11_VIDEO_PROCESSOR_STREAM stream;
    memset(&stream, 0, sizeof(stream));
    stream.Enable = TRUE;
    stream.OutputIndex = 0;
    stream.InputFrameOrField = 0;
    stream.pInputSurface = in_view;

    hr = ID3D11VideoContext_VideoProcessorBlt(
        d3d->video_context, presenter->processor, out_view, 0, 1, &stream);
    if (FAILED(hr)) {
        status = fail_hr(error, size, "presenter VideoProcessorBlt", hr);
    }

unlock_cleanup:
    if (in_view && (!cache_slice || presenter->slice_views[array_slice] != in_view))
        ID3D11VideoProcessorInputView_Release(in_view);
    if (out_view && out_view != presenter->backbuffer_view)
        ID3D11VideoProcessorOutputView_Release(out_view);
    if (backbuffer) ID3D11Texture2D_Release(backbuffer);
    unlock_d3d11(d3d);

    if (status < 0) return status;
#ifdef MIO_TRACE_PROCESSOR_VIEWS
    trace_views(&presenter->trace, "presenter", locked);
#endif

    status = presenter_do_present(presenter, vsync, out_presented, error, size);
    if (status < 0) return status;

    QueryPerformanceCounter(&t1);
    if (out_present_us) *out_present_us = qpc_elapsed_us(t0, t1, presenter->qpc_freq);
    return 0;
}

int mio_presenter_open(void *hwnd, uint32_t width, uint32_t height,
                       MioPresenterInfo *info, void **out, char *error, size_t size)
{
    if (!out) return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing presenter output");
    *out = NULL;
    if (!hwnd)
        return fail_status(MIO_ERR_INVALID_ARG, error, size,
                           "presenter requires a valid top-level HWND");
    MioPresenter *presenter = av_mallocz(sizeof(*presenter));
    if (!presenter) return fail(error, size, "allocate D3D11 presenter");
    presenter->hwnd = (HWND)hwnd;
    QueryPerformanceFrequency(&presenter->qpc_freq);
    int status = presenter_init_device_and_swapchain(presenter, width, height, error, size);
    if (status < 0) {
        mio_presenter_close(presenter);
        return status;
    }
    if (info) *info = presenter->info;
    *out = presenter;
    return MIO_OK;
}

int mio_presenter_resize(void *opaque, uint32_t width, uint32_t height,
                         char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter || !presenter->swap_chain || !presenter->device) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "presenter is not initialized");
    }
    if (width == 0 || height == 0) {
        presenter->width = 0;
        presenter->height = 0;
        presenter->info.width = 0;
        presenter->info.height = 0;
        return 0;
    }
    if (presenter->width == width && presenter->height == height) {
        return 0;
    }

    AVD3D11VADeviceContext *d3d = device_context(presenter->device);
    lock_d3d11(d3d);
    presenter_release_video_processor(presenter);
    HRESULT hr = IDXGISwapChain1_ResizeBuffers(
        presenter->swap_chain, 0, width, height, DXGI_FORMAT_UNKNOWN,
        presenter->swap_chain_flags);
    unlock_d3d11(d3d);
    if (FAILED(hr)) {
        return fail_hr(error, size, "DXGI ResizeBuffers", hr);
    }
    presenter->width = width;
    presenter->height = height;
    presenter->info.width = width;
    presenter->info.height = height;
    return 0;
}

int mio_presenter_clear(void *opaque, int vsync, char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter || !presenter->swap_chain || !presenter->device) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "presenter is not initialized");
    }
    if (presenter->width == 0 || presenter->height == 0) {
        return 0;
    }

    AVD3D11VADeviceContext *d3d = device_context(presenter->device);

    ID3D11Texture2D *backbuffer = NULL;
    ID3D11RenderTargetView *rtv = NULL;
    int status = 0;

    lock_d3d11(d3d);
    HRESULT hr = IDXGISwapChain1_GetBuffer(
        presenter->swap_chain, 0, &IID_ID3D11Texture2D, (void **)&backbuffer);
    if (FAILED(hr) || !backbuffer) {
        status = fail_hr(error, size, "presenter clear GetBuffer(0)", hr);
        goto unlock_clear;
    }
    hr = ID3D11Device_CreateRenderTargetView(
        d3d->device, (ID3D11Resource *)backbuffer, NULL, &rtv);
    if (FAILED(hr) || !rtv) {
        status = fail_hr(error, size, "presenter clear CreateRenderTargetView", hr);
        goto unlock_clear;
    }
    static const FLOAT black[4] = {0.0f, 0.0f, 0.0f, 1.0f};
    ID3D11DeviceContext_ClearRenderTargetView(d3d->device_context, rtv, black);

unlock_clear:
    if (rtv) ID3D11RenderTargetView_Release(rtv);
    if (backbuffer) ID3D11Texture2D_Release(backbuffer);
    unlock_d3d11(d3d);

    if (status < 0) return status;
    return presenter_do_present(presenter, vsync, NULL, error, size);
}

int mio_presenter_set_expected_size(void *opaque, uint32_t width, uint32_t height,
                                    char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "presenter is not initialized");
    }
    presenter->expected_width = width;
    presenter->expected_height = height;
    return 0;
}

void mio_presenter_retire_candidate(void *opaque)
{
    MioPresenter *presenter = opaque;
    if (!presenter) return;
    av_frame_free(&presenter->candidate.frame);
    presenter->candidate = (MioPicture){0};
}

int mio_presenter_present_candidate(void *opaque, int vsync, MioPresentResult *result,
                                    char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter || !result) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing presenter or receipt");
    }
    MioPicture *picture = &presenter->candidate;
    *result = picture->receipt;
    if (!picture->frame) return MIO_OK;
    int status = presenter_blit_and_present_frame(
        presenter, picture->frame, picture->expected_width, picture->expected_height,
        vsync, &result->presented, &result->present_us, error, size);
    if (status == MIO_OK && result->presented) {
        av_frame_free(&presenter->committed.frame);
        presenter->committed = *picture;
        *picture = (MioPicture){0};
    }
    return status;
}

int mio_presenter_repaint(void *opaque, int vsync, char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter || !presenter->committed.frame) {
        return mio_presenter_clear(opaque, vsync, error, size);
    }
    const MioPicture *picture = &presenter->committed;
    return presenter_blit_and_present_frame(
        presenter, picture->frame, picture->expected_width, picture->expected_height,
        vsync, NULL, NULL, error, size);
}

int mio_presenter_recover(void *opaque, uint32_t width, uint32_t height,
                          MioPresenterInfo *info, char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter || !presenter->hwnd) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "presenter cannot recover without an HWND");
    }
    presenter_release_resources(presenter);
    int status = presenter_init_device_and_swapchain(presenter, width, height, error, size);
    if (status < 0) {
        presenter_release_resources(presenter);
        return status;
    }
    if (info) *info = presenter->info;
    return 0;
}

void mio_presenter_close(void *opaque)
{
    MioPresenter *presenter = opaque;
    if (!presenter) return;
    presenter_release_resources(presenter);
    av_free(presenter);
}

int mio_decoder_open_with_presenter(void *presenter_opaque, int codec,
                                    MioSessionInfo *info, void **out, char *error, size_t size)
{
    MioPresenter *presenter = presenter_opaque;
    if (!presenter || !presenter->device) {
        if (out) *out = NULL;
        return fail_status(MIO_ERR_INVALID_ARG, error, size,
                           "presenter has no initialized shared D3D11VA device context");
    }
    int status = open_decoder_internal(presenter->device, codec, info, out, error, size);
    if (status == MIO_OK) presenter_release_inputs(presenter);
    return status;
}

static int decoder_receive_zero_copy(void *decoder_opaque, void *presenter_opaque,
                                     int do_present, int vsync,
                                     MioPresentResult *output,
                                     MioSessionInfo *info, char *error, size_t size)
{
    MioDecoder *decoder = decoder_opaque;
    MioPresenter *presenter = presenter_opaque;
    if (!decoder || !decoder->codec || !presenter || !presenter->device || !output) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "decoder or presenter is not initialized");
    }
    memset(output, 0, sizeof(*output));

    AVFrame *hardware = av_frame_alloc();
    if (!hardware) {
        return fail(error, size, "allocate hardware decoded frame");
    }
    int result = avcodec_receive_frame(decoder->codec, hardware);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_frame_free(&hardware);
        return 1;
    }
    if (result < 0) {
        av_frame_free(&hardware);
        return fail_decoder_av(decoder, error, size, "receive hardware decoded frame", result);
    }
    if (hardware->format != AV_PIX_FMT_D3D11 || !hardware->hw_frames_ctx || !hardware->data[0]) {
        av_frame_free(&hardware);
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "decoder returned a software or non-D3D11 frame; forbidden");
    }
    if (!hardware->opaque_ref || hardware->opaque_ref->size != sizeof(MioPacketIdentity)) {
        av_frame_free(&hardware);
        return fail(error, size, "decoder did not preserve the access-unit sequence identity");
    }

    MioPacketIdentity identity;
    memcpy(&identity, hardware->opaque_ref->data, sizeof(identity));
    if (identity.generation != decoder->generation) {
        av_frame_free(&hardware);
        return fail(error, size, "stale decoder generation after flush");
    }
    ID3D11Texture2D *texture = (ID3D11Texture2D *)hardware->data[0];
    D3D11_TEXTURE2D_DESC desc;
    ID3D11Texture2D_GetDesc(texture, &desc);

    ID3D11Device *actual = NULL;
    ID3D11Texture2D_GetDevice(texture, &actual);
    ID3D11Device *expected_device = device_context(presenter->device)->device;
    int same_device = (actual == expected_device);
    if (actual) ID3D11Device_Release(actual);
    if (!same_device) {
        av_frame_free(&hardware);
        return fail(error, size, "decoded D3D11 texture does not match presenter shared device");
    }

    AVHWFramesContext *frame_context = (AVHWFramesContext *)hardware->hw_frames_ctx->data;
    output->seq = identity.seq;
    output->pts_ms = identity.pts_ms;
    output->visible_width = hardware->width > 0 ? (uint32_t)hardware->width : desc.Width;
    output->visible_height = hardware->height > 0 ? (uint32_t)hardware->height : desc.Height;
    output->coded_width = desc.Width;
    output->coded_height = desc.Height;
    output->hardware.adapter_luid = decoder->info.adapter_luid;
    output->hardware.texture_width = desc.Width;
    output->hardware.texture_height = desc.Height;
    output->hardware.visible_width = output->visible_width;
    output->hardware.visible_height = output->visible_height;
    const char *sw_fmt = av_get_pix_fmt_name(frame_context->sw_format);
    snprintf(output->hardware.format, sizeof(output->hardware.format), "d3d11/%s",
             sw_fmt ? sw_fmt : "unknown");

    mio_presenter_retire_candidate(presenter);
    presenter->candidate = (MioPicture){
        hardware, presenter->expected_width, presenter->expected_height, *output
    };
    if (do_present) {
        int status = mio_presenter_present_candidate(presenter, vsync, output, error, size);
        if (status != MIO_OK) return status;
    }
    decoder->info.visible_width = output->visible_width;
    decoder->info.visible_height = output->visible_height;
    decoder->info.coded_width = (uint32_t)decoder->codec->coded_width;
    decoder->info.coded_height = (uint32_t)decoder->codec->coded_height;
    snprintf(decoder->info.hardware_format, sizeof(decoder->info.hardware_format), "%s",
             output->hardware.format);
    if (info) *info = decoder->info;
    return 0;
}

int mio_decoder_receive_present(void *decoder_opaque, void *presenter_opaque,
                                int vsync, MioPresentResult *output,
                                MioSessionInfo *info, char *error, size_t size)
{
    return decoder_receive_zero_copy(
        decoder_opaque, presenter_opaque, 1, vsync, output, info, error, size);
}

int mio_decoder_receive_only(void *decoder_opaque, void *presenter_opaque,
                             MioPresentResult *output,
                             MioSessionInfo *info, char *error, size_t size)
{
    return decoder_receive_zero_copy(
        decoder_opaque, presenter_opaque, 0, 0, output, info, error, size);
}

/* ======================== Audio: Opus + Swr (ABI v5) ======================== */

#define MIO_AUDIO_SAMPLE_RATE 48000u
#define MIO_AUDIO_CHANNELS 2u
#define MIO_AUDIO_FRAME_SAMPLES 960u
#define MIO_AUDIO_DEFAULT_BITRATE_BPS 128000u
#define MIO_AUDIO_MIN_BITRATE_BPS 6000u
#define MIO_AUDIO_MAX_BITRATE_BPS 510000u

typedef struct MioOpusEncoder {
    AVFrame *frame;
    AVPacket *packet;
    AVCodecContext *codec;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t frame_samples;
} MioOpusEncoder;

typedef struct MioOpusDecoder {
    AVFrame *frame;
    float *scratch;
    size_t scratch_capacity;
    AVCodecContext *codec;
    struct SwrContext *swr;
    enum AVSampleFormat swr_in_fmt;
    int swr_in_rate;
    AVChannelLayout swr_in_ch_layout;
    uint32_t sample_rate;
    uint32_t channels;
} MioOpusDecoder;

typedef struct MioAudioResampler {
    struct SwrContext *swr;
    uint32_t sample_rate;
    uint32_t channels;
} MioAudioResampler;

void *mio_opus_encoder_open(uint32_t sample_rate, uint32_t channels,
                            uint32_t bitrate_bps, uint32_t *out_frame_samples,
                            char *error, size_t error_size)
{
    if (sample_rate == 0u) sample_rate = MIO_AUDIO_SAMPLE_RATE;
    if (channels == 0u) channels = MIO_AUDIO_CHANNELS;
    if (bitrate_bps == 0u) bitrate_bps = MIO_AUDIO_DEFAULT_BITRATE_BPS;

    if (sample_rate != MIO_AUDIO_SAMPLE_RATE) {
        fail(error, error_size, "Opus encoder requires 48000 Hz sample rate (got %u)", sample_rate);
        return NULL;
    }
    if (channels != MIO_AUDIO_CHANNELS) {
        fail(error, error_size, "Opus encoder requires 2 stereo channels (got %u)", channels);
        return NULL;
    }
    if (bitrate_bps < MIO_AUDIO_MIN_BITRATE_BPS || bitrate_bps > MIO_AUDIO_MAX_BITRATE_BPS) {
        fail(error, error_size, "Opus encoder bitrate out of range [%u, %u] (got %u)",
             MIO_AUDIO_MIN_BITRATE_BPS, MIO_AUDIO_MAX_BITRATE_BPS, bitrate_bps);
        return NULL;
    }

    const AVCodec *codec = avcodec_find_encoder_by_name("libopus");
    if (!codec) {
        fail(error, error_size, "fixed FFmpeg build lacks libopus encoder");
        return NULL;
    }

    MioOpusEncoder *encoder = av_mallocz(sizeof(*encoder));
    if (!encoder) {
        fail(error, error_size, "allocate Opus encoder");
        return NULL;
    }
    encoder->sample_rate = sample_rate;
    encoder->channels = channels;

    encoder->codec = avcodec_alloc_context3(codec);
    if (!encoder->codec) {
        fail(error, error_size, "allocate libopus encoder context");
        mio_opus_encoder_close(encoder);
        return NULL;
    }

    const AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO;
    int result = av_channel_layout_copy(&encoder->codec->ch_layout, &stereo);
    if (result < 0) {
        fail_av(error, error_size, "configure libopus encoder stereo layout", result);
        mio_opus_encoder_close(encoder);
        return NULL;
    }

    encoder->codec->sample_rate = (int)sample_rate;
    encoder->codec->sample_fmt = AV_SAMPLE_FMT_FLT;
    encoder->codec->bit_rate = (int64_t)bitrate_bps;
    encoder->codec->time_base = (AVRational){1, (int)sample_rate};

    result = av_opt_set(encoder->codec->priv_data, "application", "lowdelay", 0);
    if (result < 0) {
        fail_av(error, error_size, "set libopus application=lowdelay", result);
        mio_opus_encoder_close(encoder);
        return NULL;
    }
    result = av_opt_set(encoder->codec->priv_data, "frame_duration", "20", 0);
    if (result < 0) {
        fail_av(error, error_size, "set libopus frame_duration=20", result);
        mio_opus_encoder_close(encoder);
        return NULL;
    }
    result = av_opt_set(encoder->codec->priv_data, "vbr", "constrained", 0);
    if (result < 0) {
        fail_av(error, error_size, "set libopus vbr=constrained", result);
        mio_opus_encoder_close(encoder);
        return NULL;
    }

    result = avcodec_open2(encoder->codec, codec, NULL);
    if (result < 0) {
        fail_av(error, error_size, "open libopus encoder", result);
        mio_opus_encoder_close(encoder);
        return NULL;
    }

    if (encoder->codec->frame_size != (int)MIO_AUDIO_FRAME_SAMPLES) {
        fail(error, error_size, "unexpected libopus frame_size %d (expected %u)",
             encoder->codec->frame_size, MIO_AUDIO_FRAME_SAMPLES);
        mio_opus_encoder_close(encoder);
        return NULL;
    }
    encoder->frame_samples = (uint32_t)encoder->codec->frame_size;
    if (out_frame_samples) {
        *out_frame_samples = encoder->frame_samples;
    }
    return encoder;
}

int mio_opus_encoder_send(void *opaque, const float *interleaved_pcm,
                          size_t samples_per_ch, int64_t pts_samples,
                          char *error, size_t error_size)
{
    MioOpusEncoder *encoder = opaque;
    if (!encoder || !encoder->codec) {
        return fail(error, error_size, "Opus encoder is not initialized");
    }
    if (!interleaved_pcm) {
        return fail(error, error_size, "Opus encoder input PCM buffer is NULL");
    }
    if (samples_per_ch != (size_t)encoder->frame_samples) {
        return fail(error, error_size, "Opus encoder requires %u samples/ch (got %zu)",
                    encoder->frame_samples, samples_per_ch);
    }
    if (pts_samples != AV_NOPTS_VALUE) {
        int64_t padding = encoder->codec->initial_padding > 0
                              ? (int64_t)encoder->codec->initial_padding
                              : 0;
        int64_t frame_span = (int64_t)encoder->frame_samples;
        int64_t headroom = padding + frame_span;
        if (pts_samples <= INT64_MIN + headroom || pts_samples > INT64_MAX - headroom) {
            return fail(error, error_size,
                        "Opus encoder pts_samples %lld lacks safe overflow headroom",
                        (long long)pts_samples);
        }
    }

    int result;
    if (!encoder->frame) {
        AVFrame *input = av_frame_alloc();
        if (!input) return fail(error, error_size, "allocate Opus input AVFrame");
        input->format = AV_SAMPLE_FMT_FLT;
        input->sample_rate = (int)encoder->sample_rate;
        input->nb_samples = (int)samples_per_ch;
        result = av_channel_layout_copy(&input->ch_layout, &encoder->codec->ch_layout);
        if (result >= 0) result = av_frame_get_buffer(input, 0);
        if (result < 0) {
            av_frame_free(&input);
            return fail_av(error, error_size, "initialize Opus input frame", result);
        }
        encoder->frame = input;
    }
    AVFrame *frame = encoder->frame;
    result = av_frame_make_writable(frame);
    if (result < 0) return fail_av(error, error_size, "reuse Opus input frame", result);
    frame->pts = pts_samples;
    size_t byte_len = samples_per_ch * (size_t)encoder->channels * sizeof(float);
    memcpy(frame->data[0], interleaved_pcm, byte_len);

    result = avcodec_send_frame(encoder->codec, frame);
    if (result == AVERROR(EAGAIN)) {
        return 1;
    }
    if (result < 0) {
        return fail_av(error, error_size, "send PCM frame to libopus encoder", result);
    }
    return 0;
}

int mio_opus_encoder_receive(void *opaque, MioAudioPacket *out,
                             char *error, size_t error_size)
{
    MioOpusEncoder *encoder = opaque;
    if (!encoder || !encoder->codec || !out) {
        return fail(error, error_size, "Opus encoder or output packet is NULL");
    }
    memset(out, 0, sizeof(*out));

    if (!encoder->packet) encoder->packet = av_packet_alloc();
    AVPacket *packet = encoder->packet;
    if (!packet) return fail(error, error_size, "allocate Opus AVPacket");
    int result = avcodec_receive_packet(encoder->codec, packet);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) return 1;
    if (result < 0) return fail_av(error, error_size, "receive encoded Opus packet", result);
    out->data = packet->data;
    out->size = packet->size > 0 ? (size_t)packet->size : 0u;
    out->pts_samples = packet->pts;
    return 0;
}

void mio_opus_encoder_close(void *opaque)
{
    MioOpusEncoder *encoder = opaque;
    if (!encoder) return;
    av_frame_free(&encoder->frame);
    av_packet_free(&encoder->packet);
    avcodec_free_context(&encoder->codec);
    av_free(encoder);
}

static void decoder_release_fallback_swr(MioOpusDecoder *decoder)
{
    swr_free(&decoder->swr);
    av_channel_layout_uninit(&decoder->swr_in_ch_layout);
    decoder->swr_in_fmt = AV_SAMPLE_FMT_NONE;
    decoder->swr_in_rate = 0;
}

void *mio_opus_decoder_open(uint32_t sample_rate, uint32_t channels,
                            char *error, size_t error_size)
{
    if (sample_rate == 0u) sample_rate = MIO_AUDIO_SAMPLE_RATE;
    if (channels == 0u) channels = MIO_AUDIO_CHANNELS;

    if (sample_rate != MIO_AUDIO_SAMPLE_RATE) {
        fail(error, error_size, "Opus decoder requires 48000 Hz sample rate (got %u)", sample_rate);
        return NULL;
    }
    if (channels != MIO_AUDIO_CHANNELS) {
        fail(error, error_size, "Opus decoder requires 2 stereo channels (got %u)", channels);
        return NULL;
    }

    const AVCodec *codec = avcodec_find_decoder_by_name("libopus");
    if (!codec) {
        fail(error, error_size, "fixed FFmpeg build lacks libopus decoder");
        return NULL;
    }

    MioOpusDecoder *decoder = av_mallocz(sizeof(*decoder));
    if (!decoder) {
        fail(error, error_size, "allocate Opus decoder");
        return NULL;
    }
    decoder->sample_rate = sample_rate;
    decoder->channels = channels;
    decoder->swr_in_fmt = AV_SAMPLE_FMT_NONE;

    decoder->codec = avcodec_alloc_context3(codec);
    if (!decoder->codec) {
        fail(error, error_size, "allocate libopus decoder context");
        mio_opus_decoder_close(decoder);
        return NULL;
    }

    const AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO;
    int result = av_channel_layout_copy(&decoder->codec->ch_layout, &stereo);
    if (result < 0) {
        fail_av(error, error_size, "configure libopus decoder stereo layout", result);
        mio_opus_decoder_close(decoder);
        return NULL;
    }
    decoder->codec->sample_rate = (int)sample_rate;
    decoder->codec->request_sample_fmt = AV_SAMPLE_FMT_FLT;

    result = avcodec_open2(decoder->codec, codec, NULL);
    if (result < 0) {
        fail_av(error, error_size, "open libopus decoder", result);
        mio_opus_decoder_close(decoder);
        return NULL;
    }
    return decoder;
}

int mio_opus_decoder_send(void *opaque, const uint8_t *data, size_t size,
                          char *error, size_t error_size)
{
    MioOpusDecoder *decoder = opaque;
    if (!decoder || !decoder->codec) {
        return fail(error, error_size, "Opus decoder is not initialized");
    }
    /* Never forward NULL or 0-byte packets to avcodec_send_packet (triggers irreversible EOF drain). */
    if (!data || size == 0u || size > (size_t)INT_MAX) {
        return fail(error, error_size, "Opus decoder packet must be non-empty and within INT_MAX");
    }

    AVPacket *packet = av_packet_alloc();
    if (!packet) {
        return fail(error, error_size, "allocate Opus decode AVPacket");
    }
    int result = av_new_packet(packet, (int)size);
    if (result < 0) {
        av_packet_free(&packet);
        return fail_av(error, error_size, "allocate Opus packet payload", result);
    }
    memcpy(packet->data, data, size);

    result = avcodec_send_packet(decoder->codec, packet);
    av_packet_free(&packet);
    if (result == AVERROR(EAGAIN)) {
        return 1;
    }
    if (result < 0) {
        return fail_av(error, error_size, "send packet to libopus decoder", result);
    }
    return 0;
}

static int decoder_ensure_fallback_swr(MioOpusDecoder *decoder, const AVFrame *frame,
                                       char *error, size_t error_size)
{
    enum AVSampleFormat in_fmt = (enum AVSampleFormat)frame->format;
    int in_rate = frame->sample_rate > 0 ? frame->sample_rate : (int)decoder->sample_rate;
    if (decoder->swr &&
        decoder->swr_in_fmt == in_fmt &&
        decoder->swr_in_rate == in_rate &&
        av_channel_layout_compare(&decoder->swr_in_ch_layout, &frame->ch_layout) == 0) {
        return 0;
    }

    decoder_release_fallback_swr(decoder);
    const AVChannelLayout out_layout = AV_CHANNEL_LAYOUT_STEREO;
    int result = swr_alloc_set_opts2(
        &decoder->swr,
        &out_layout,
        AV_SAMPLE_FMT_FLT,
        (int)decoder->sample_rate,
        &frame->ch_layout,
        in_fmt,
        in_rate,
        0,
        NULL);
    if (result < 0 || !decoder->swr) {
        decoder_release_fallback_swr(decoder);
        return fail_av(error, error_size, "configure Opus decoder fallback SwrContext", result);
    }
    result = swr_init(decoder->swr);
    if (result < 0) {
        decoder_release_fallback_swr(decoder);
        return fail_av(error, error_size, "initialize Opus decoder fallback SwrContext", result);
    }
    result = av_channel_layout_copy(&decoder->swr_in_ch_layout, &frame->ch_layout);
    if (result < 0) {
        decoder_release_fallback_swr(decoder);
        return fail_av(error, error_size, "cache Opus decoder fallback input layout", result);
    }
    decoder->swr_in_fmt = in_fmt;
    decoder->swr_in_rate = in_rate;
    return 0;
}

int mio_opus_decoder_receive(void *opaque, MioAudioPcm *pcm,
                             char *error, size_t error_size)
{
    MioOpusDecoder *decoder = opaque;
    if (!decoder || !decoder->codec || !pcm) {
        return fail(error, error_size, "Opus decoder or output PCM struct is NULL");
    }
    memset(pcm, 0, sizeof(*pcm));

    if (!decoder->frame) decoder->frame = av_frame_alloc();
    AVFrame *frame = decoder->frame;
    if (!frame) return fail(error, error_size, "allocate Opus decoded AVFrame");
    int result = avcodec_receive_frame(decoder->codec, frame);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) return 1;
    if (result < 0) return fail_av(error, error_size, "receive decoded Opus frame", result);

    pcm->channels = decoder->channels;
    pcm->sample_rate = decoder->sample_rate;
    if (frame->nb_samples <= 0) return 0;
    if ((size_t)frame->nb_samples > SIZE_MAX / (decoder->channels * sizeof(float)))
        return fail(error, error_size, "decoded Opus PCM buffer size overflow");
    if (frame->format == AV_SAMPLE_FMT_FLT &&
        frame->sample_rate == (int)decoder->sample_rate &&
        frame->ch_layout.nb_channels == (int)decoder->channels) {
        pcm->samples = (float *)frame->data[0];
        pcm->samples_per_ch = (size_t)frame->nb_samples;
        return 0;
    }

    if (decoder_ensure_fallback_swr(decoder, frame, error, error_size) < 0) return -1;
    int max_out = swr_get_out_samples(decoder->swr, frame->nb_samples);
    if (max_out < 0)
        return fail_av(error, error_size, "query Opus fallback SwrContext output bound", max_out);
    size_t out_cap = (size_t)max_out + 32u;
    if (out_cap > (size_t)INT_MAX ||
        out_cap > SIZE_MAX / ((size_t)decoder->channels * sizeof(float)))
        return fail(error, error_size, "Opus fallback SwrContext output size overflow");
    if (out_cap > decoder->scratch_capacity) {
        float *next = av_malloc(out_cap * decoder->channels * sizeof(float));
        if (!next) return fail(error, error_size, "allocate Opus fallback PCM buffer");
        av_free(decoder->scratch);
        decoder->scratch = next;
        decoder->scratch_capacity = out_cap;
    }
    float *out = decoder->scratch;
    uint8_t *out_planes[1] = {(uint8_t *)out};
    int converted = swr_convert(
        decoder->swr,
        out_planes,
        (int)out_cap,
        (const uint8_t *const *)frame->extended_data,
        frame->nb_samples);
    if (converted < 0)
        return fail_av(error, error_size, "convert Opus decoded frame to interleaved FLT", converted);
    pcm->samples = out;
    pcm->samples_per_ch = (size_t)converted;
    return 0;
}

void mio_opus_decoder_reset(void *opaque)
{
    MioOpusDecoder *decoder = opaque;
    if (!decoder) return;
    if (decoder->frame) av_frame_unref(decoder->frame);
    if (decoder->codec) {
        avcodec_flush_buffers(decoder->codec);
    }
    decoder_release_fallback_swr(decoder);
}

void mio_opus_decoder_close(void *opaque)
{
    MioOpusDecoder *decoder = opaque;
    if (!decoder) return;
    decoder_release_fallback_swr(decoder);
    av_frame_free(&decoder->frame);
    av_free(decoder->scratch);
    avcodec_free_context(&decoder->codec);
    av_free(decoder);
}

void *mio_audio_resampler_open(uint32_t sample_rate, uint32_t channels,
                               char *error, size_t error_size)
{
    if (sample_rate == 0u) sample_rate = MIO_AUDIO_SAMPLE_RATE;
    if (channels == 0u) channels = MIO_AUDIO_CHANNELS;

    if (sample_rate != MIO_AUDIO_SAMPLE_RATE) {
        fail(error, error_size, "audio resampler requires 48000 Hz sample rate (got %u)", sample_rate);
        return NULL;
    }
    if (channels != MIO_AUDIO_CHANNELS) {
        fail(error, error_size, "audio resampler requires 2 stereo channels (got %u)", channels);
        return NULL;
    }

    MioAudioResampler *resampler = av_mallocz(sizeof(*resampler));
    if (!resampler) {
        fail(error, error_size, "allocate audio drift resampler");
        return NULL;
    }
    resampler->sample_rate = sample_rate;
    resampler->channels = channels;

    const AVChannelLayout stereo = AV_CHANNEL_LAYOUT_STEREO;
    int result = swr_alloc_set_opts2(
        &resampler->swr,
        &stereo,
        AV_SAMPLE_FMT_FLT,
        (int)sample_rate,
        &stereo,
        AV_SAMPLE_FMT_FLT,
        (int)sample_rate,
        0,
        NULL);
    if (result < 0 || !resampler->swr) {
        fail_av(error, error_size, "allocate drift-compensation SwrContext", result);
        mio_audio_resampler_close(resampler);
        return NULL;
    }
    result = av_opt_set_int(resampler->swr, "swr_flags", SWR_FLAG_RESAMPLE, 0);
    if (result < 0) {
        fail_av(error, error_size, "enable SWR_FLAG_RESAMPLE on SwrContext", result);
        mio_audio_resampler_close(resampler);
        return NULL;
    }
    result = swr_init(resampler->swr);
    if (result < 0) {
        fail_av(error, error_size, "initialize drift-compensation SwrContext", result);
        mio_audio_resampler_close(resampler);
        return NULL;
    }
    return resampler;
}

int mio_audio_resampler_set_compensation(void *opaque,
                                         int32_t sample_delta,
                                         int32_t compensation_distance,
                                         char *error, size_t error_size)
{
    MioAudioResampler *resampler = opaque;
    if (!resampler || !resampler->swr) {
        return fail(error, error_size, "audio resampler is not initialized");
    }
    if (!(sample_delta == 0 && compensation_distance == 0) &&
        !(compensation_distance > 0 &&
          llabs((long long)sample_delta) * 1000LL <= (long long)compensation_distance * 3LL)) {
        return fail(error, error_size,
                    "invalid swr compensation (delta=%d, distance=%d; expected (0,0) or distance>0 with |delta|<=0.3%%*distance)",
                    sample_delta, compensation_distance);
    }
    int result = swr_set_compensation(
        resampler->swr, (int)sample_delta, (int)compensation_distance);
    if (result < 0) {
        return fail_av(error, error_size, "swr_set_compensation", result);
    }
    return 0;
}

int mio_audio_resampler_process(void *opaque,
                                const float *input_pcm, size_t input_samples_per_ch,
                                MioAudioPcm *output_pcm,
                                char *error, size_t error_size)
{
    MioAudioResampler *resampler = opaque;
    if (!resampler || !resampler->swr || !output_pcm) {
        return fail(error, error_size, "audio resampler or output PCM struct is NULL");
    }
    size_t capacity = output_pcm->samples_per_ch;
    output_pcm->samples_per_ch = 0;
    output_pcm->channels = resampler->channels;
    output_pcm->sample_rate = resampler->sample_rate;

    if (input_samples_per_ch == 0u) {
        return 0;
    }
    if (!input_pcm || input_samples_per_ch > (size_t)INT_MAX) {
        return fail(error, error_size, "invalid audio resampler input PCM slice");
    }

    int max_out = swr_get_out_samples(resampler->swr, (int)input_samples_per_ch);
    if (max_out < 0) {
        return fail_av(error, error_size, "swr_get_out_samples", max_out);
    }
    size_t out_cap = (size_t)max_out + 32u;
    if (out_cap > (size_t)INT_MAX ||
        out_cap > SIZE_MAX / ((size_t)resampler->channels * sizeof(float))) {
        return fail(error, error_size, "audio resampler output allocation overflow");
    }

    if (capacity < out_cap) {
        output_pcm->samples_per_ch = out_cap;
        return 1;
    }
    if (!output_pcm->samples) return fail(error, error_size, "missing resampler output buffer");
    uint8_t *out_planes[1] = {(uint8_t *)output_pcm->samples};
    const uint8_t *in_planes[1] = {(const uint8_t *)input_pcm};
    int converted = swr_convert(
        resampler->swr,
        out_planes,
        (int)out_cap,
        in_planes,
        (int)input_samples_per_ch);
    if (converted < 0)
        return fail_av(error, error_size, "swr_convert drift compensation", converted);
    output_pcm->samples_per_ch = (size_t)converted;
    return 0;
}

int64_t mio_audio_resampler_delay(void *opaque)
{
    MioAudioResampler *resampler = opaque;
    if (!resampler || !resampler->swr) {
        return 0;
    }
    return swr_get_delay(resampler->swr, (int64_t)resampler->sample_rate);
}

void mio_audio_resampler_close(void *opaque)
{
    MioAudioResampler *resampler = opaque;
    if (!resampler) return;
    swr_free(&resampler->swr);
    av_free(resampler);
}
