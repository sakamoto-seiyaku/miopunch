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

typedef struct MioEncoder {
    AVCodecContext *codec;
    AVBufferRef *device;
    AVBufferRef *frames;
    AVBufferRef *qsv_device;
    AVBufferRef *qsv_frames;
    ID3D11VideoDevice *video_device;
    ID3D11VideoContext *video_context;
    ID3D11VideoProcessorEnumerator *processor_enum;
    ID3D11VideoProcessor *processor;
    ID3D11Device *capture_device;
    ID3D11DeviceContext *capture_context;
    ID3D11Texture2D *capture_staging;
    ID3D11Texture2D *upload_texture;
    ID3D11Texture2D *vp_nv12_target;
    int cross_adapter;
    MioHwVendor vendor;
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

typedef struct MioPresenter {
    HWND hwnd;
    AVBufferRef *device;
    IDXGISwapChain1 *swap_chain;
    IDXGISwapChain2 *swap_chain2;
    HANDLE frame_latency_waitable;
    ID3D11VideoProcessorEnumerator *processor_enum;
    ID3D11VideoProcessor *processor;
    uint32_t vp_in_width;
    uint32_t vp_in_height;
    uint32_t vp_out_width;
    uint32_t vp_out_height;
    uint32_t width;
    uint32_t height;
    uint32_t expected_width;
    uint32_t expected_height;
    uint32_t last_expected_width;
    uint32_t last_expected_height;
    UINT swap_chain_flags;
    int allow_tearing;
    AVFrame *last_frame;
    MioPresenterInfo info;
    LARGE_INTEGER qpc_freq;
} MioPresenter;

typedef struct MioPacketIdentity {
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
    if (FAILED(hr)) return fail_hr(error, size, "check BGRA8 video processor support", hr);
    if (!(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT))
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "D3D11 video processor does not accept desktop BGRA8");
    hr = ID3D11VideoProcessorEnumerator_CheckVideoProcessorFormat(encoder->processor_enum,
                DXGI_FORMAT_NV12, &support);
    if (FAILED(hr)) return fail_hr(error, size, "check NV12 video processor support", hr);
    if (!(support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT))
        return fail_status(MIO_ERR_UNSUPPORTED, error, size,
                           "D3D11 video processor does not produce NV12");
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

static int ensure_cross_adapter_surfaces(MioEncoder *encoder, ID3D11Device *capture_dev,
                                         ID3D11Device *encoder_dev, char *error, size_t size)
{
    if (encoder->capture_device != capture_dev || !encoder->capture_staging) {
        if (encoder->capture_staging) {
            ID3D11Texture2D_Release(encoder->capture_staging);
            encoder->capture_staging = NULL;
        }
        if (encoder->capture_context) {
            ID3D11DeviceContext_Release(encoder->capture_context);
            encoder->capture_context = NULL;
        }
        if (encoder->capture_device) {
            ID3D11Device_Release(encoder->capture_device);
            encoder->capture_device = NULL;
        }

        D3D11_TEXTURE2D_DESC staging_desc = {0};
        staging_desc.Width = encoder->input_width;
        staging_desc.Height = encoder->input_height;
        staging_desc.MipLevels = 1;
        staging_desc.ArraySize = 1;
        staging_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        staging_desc.SampleDesc.Count = 1;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;

        HRESULT hr = ID3D11Device_CreateTexture2D(
            capture_dev, &staging_desc, NULL, &encoder->capture_staging);
        if (FAILED(hr) || !encoder->capture_staging)
            return fail_hr(error, size, "create cross-adapter capture staging texture", hr);
        ID3D11Device_AddRef(capture_dev);
        encoder->capture_device = capture_dev;
        ID3D11Device_GetImmediateContext(capture_dev, &encoder->capture_context);
    }

    if (!encoder->upload_texture) {
        D3D11_TEXTURE2D_DESC upload_desc = {0};
        upload_desc.Width = encoder->input_width;
        upload_desc.Height = encoder->input_height;
        upload_desc.MipLevels = 1;
        upload_desc.ArraySize = 1;
        upload_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        upload_desc.SampleDesc.Count = 1;
        upload_desc.Usage = D3D11_USAGE_DEFAULT;
        /* CreateVideoProcessorInputView rejects SHADER_RESOURCE-only textures with E_INVALIDARG. */
        upload_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;

        HRESULT hr = ID3D11Device_CreateTexture2D(
            encoder_dev, &upload_desc, NULL, &encoder->upload_texture);
        if (FAILED(hr) || !encoder->upload_texture)
            return fail_hr(error, size, "create cross-adapter encoder upload texture", hr);
    }
    return 0;
}

static int convert_texture(MioEncoder *encoder, ID3D11Texture2D *source,
                           AVFrame *frame, char *error, size_t size)
{
    if (!encoder || !encoder->device || !source || !frame) {
        return fail(error, size, "invalid encoder or capture texture");
    }
    AVD3D11VADeviceContext *d3d = device_context(encoder->device);
    D3D11_TEXTURE2D_DESC source_desc;
    ID3D11Texture2D_GetDesc(source, &source_desc);
    if (source_desc.Width != encoder->input_width || source_desc.Height != encoder->input_height ||
        source_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM)
        return fail(error, size, "capture texture geometry or format changed; reopen encoder");

    ID3D11Device *actual = NULL;
    ID3D11Texture2D_GetDevice(source, &actual);
    int same_device = actual == d3d->device;
    if (!same_device && !encoder->cross_adapter) {
        if (actual) ID3D11Device_Release(actual);
        return fail(error, size, "capture texture belongs to another D3D11 device");
    }

    ID3D11Texture2D *vp_source = source;
    if (!same_device) {
        if (!actual)
            return fail(error, size, "capture texture has no owning D3D11 device");
        int stage_status = ensure_cross_adapter_surfaces(encoder, actual, d3d->device, error, size);
        if (stage_status < 0) {
            ID3D11Device_Release(actual);
            return stage_status;
        }
        ID3D11DeviceContext_CopyResource(
            encoder->capture_context,
            (ID3D11Resource *)encoder->capture_staging,
            (ID3D11Resource *)source);

        D3D11_MAPPED_SUBRESOURCE mapped = {0};
        HRESULT map_hr = ID3D11DeviceContext_Map(
            encoder->capture_context,
            (ID3D11Resource *)encoder->capture_staging,
            0,
            D3D11_MAP_READ,
            0,
            &mapped);
        size_t row_bytes = (size_t)encoder->input_width * 4u;
        if (FAILED(map_hr)) {
            ID3D11Device_Release(actual);
            return fail_hr(error, size, "map cross-adapter capture staging texture", map_hr);
        }
        if (!mapped.pData || (size_t)mapped.RowPitch < row_bytes) {
            ID3D11DeviceContext_Unmap(
                encoder->capture_context, (ID3D11Resource *)encoder->capture_staging, 0);
            ID3D11Device_Release(actual);
            return fail(
                error, size, "invalid staging row pitch (%u < %zu)", mapped.RowPitch, row_bytes);
        }

        lock_d3d11(d3d);
        ID3D11DeviceContext_UpdateSubresource(
            d3d->device_context,
            (ID3D11Resource *)encoder->upload_texture,
            0,
            NULL,
            mapped.pData,
            mapped.RowPitch,
            0);
        unlock_d3d11(d3d);

        ID3D11DeviceContext_Unmap(
            encoder->capture_context, (ID3D11Resource *)encoder->capture_staging, 0);
        vp_source = encoder->upload_texture;
    }
    if (actual) ID3D11Device_Release(actual);

    int result = av_hwframe_get_buffer(encoder->frames, frame, 0);
    if (result < 0) return fail_encoder_av(encoder, error, size, "allocate encoder-owned D3D11 NV12 frame", result);

    ID3D11Texture2D *dst_texture = (ID3D11Texture2D *)frame->data[0];
    D3D11_TEXTURE2D_DESC dst_desc;
    ID3D11Texture2D_GetDesc(dst_texture, &dst_desc);

    ID3D11VideoProcessorInputView *input_view = NULL;
    ID3D11VideoProcessorOutputView *output_view = NULL;
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC input = {0};
    input.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
    HRESULT hr = ID3D11VideoDevice_CreateVideoProcessorInputView(encoder->video_device,
        (ID3D11Resource *)vp_source, encoder->processor_enum, &input, &input_view);
    if (FAILED(hr)) return fail_hr(error, size, "create desktop GPU input view", hr);

    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC output = {0};
    ID3D11Texture2D *vp_target = encoder->vp_nv12_target ? encoder->vp_nv12_target : dst_texture;
    if (!encoder->vp_nv12_target && dst_desc.ArraySize > 1) {
        output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
        output.Texture2DArray.MipSlice = 0;
        output.Texture2DArray.FirstArraySlice = (UINT)(intptr_t)frame->data[1];
        output.Texture2DArray.ArraySize = 1;
    } else {
        output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        output.Texture2D.MipSlice = 0;
    }
    hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(encoder->video_device,
        (ID3D11Resource *)vp_target, encoder->processor_enum, &output, &output_view);
    if (FAILED(hr)) {
        ID3D11VideoProcessorInputView_Release(input_view);
        return fail_hr(error, size, "create NV12 GPU output view", hr);
    }

    D3D11_VIDEO_PROCESSOR_STREAM stream = {0};
    stream.Enable = TRUE;
    stream.pInputSurface = input_view;
    lock_d3d11(d3d);
    hr = ID3D11VideoContext_VideoProcessorBlt(encoder->video_context,
        encoder->processor, output_view, 0, 1, &stream);
    if (SUCCEEDED(hr) && encoder->vp_nv12_target) {
        ID3D11DeviceContext_CopySubresourceRegion(
            d3d->device_context,
            (ID3D11Resource *)dst_texture,
            (UINT)(intptr_t)frame->data[1],
            0,
            0,
            0,
            (ID3D11Resource *)encoder->vp_nv12_target,
            0,
            NULL);
    }
    unlock_d3d11(d3d);
    ID3D11VideoProcessorOutputView_Release(output_view);
    ID3D11VideoProcessorInputView_Release(input_view);
    if (FAILED(hr)) return fail_hr(error, size, "GPU BGRA-to-NV12 video processor", hr);
    return 0;
}

static void configure_encoder_options(MioHwVendor vendor, int codec,
                                      uint32_t width, uint32_t height,
                                      MioSessionInfo *info, AVDictionary **options)
{
    switch (vendor) {
    case MIO_HW_VENDOR_AMD:
        av_dict_set(options, "usage", "ultralowlatency", 0);
        av_dict_set(options, "rc", "cbr", 0);
        av_dict_set(options, "async_depth", "1", 0);
        av_dict_set(options, "bf", "0", 0);
        av_dict_set(options, "forced_idr", "1", 0);
        if (codec == 2) {
            if (width == 1920 && height == 1080) {
                av_dict_set(options, "align", "1080p", 0);
                snprintf(info->alignment, sizeof(info->alignment), "1080p");
            } else {
                av_dict_set(options, "align", "64x16", 0);
                snprintf(info->alignment, sizeof(info->alignment), "64x16");
            }
            av_dict_set(options, "header_insertion_mode", "frame", 0);
        } else if (codec == 1) {
            av_dict_set(options, "header_insertion_mode", "idr", 0);
        }
        break;
    case MIO_HW_VENDOR_NVIDIA:
        // Verified against FFmpeg 8.1 (avcodec-62.dll) for h264_nvenc, hevc_nvenc,
        // and av1_nvenc. Leaving AV_CODEC_FLAG_GLOBAL_HEADER unset emits inline
        // SPS/PPS/VPS (H.264/HEVC) and sequence header OBUs (AV1) on keyframes.
        av_dict_set(options, "preset", "p1", 0);
        av_dict_set(options, "tune", "ull", 0);
        av_dict_set(options, "rc", "cbr", 0);
        av_dict_set(options, "multipass", "disabled", 0);
        av_dict_set(options, "zerolatency", "1", 0);
        av_dict_set(options, "delay", "0", 0);
        av_dict_set(options, "rc-lookahead", "0", 0);
        av_dict_set(options, "bf", "0", 0);
        av_dict_set(options, "forced-idr", "1", 0);
        break;
    case MIO_HW_VENDOR_INTEL:
        // Verified against FFmpeg 8.1 (avcodec-62.dll) for h264_qsv, hevc_qsv,
        // and av1_qsv. bit_rate == rc_max_rate selects CBR; unset
        // AV_CODEC_FLAG_GLOBAL_HEADER keeps parameter sets / sequence headers inline.
        av_dict_set(options, "preset", "veryfast", 0);
        av_dict_set(options, "async_depth", "1", 0);
        av_dict_set(options, "bf", "0", 0);
        av_dict_set(options, "forced_idr", "1", 0);
        if (codec == 0 || codec == 1) {
            av_dict_set(options, "idr_interval", "0", 0);
        }
        if (codec == 0) {
            av_dict_set(options, "repeat_pps", "1", 0);
        }
        break;
    case MIO_HW_VENDOR_NONE:
    default:
        break;
    }
}

static uint32_t clamp_tight_vbv_bits(uint32_t bitrate_kbps, uint32_t fps, uint32_t requested_vbv_bits)
{
    const uint64_t min_vbv = 256000u;
    const uint64_t max_vbv = 16u * 1024u * 1024u;
    uint64_t vbv = requested_vbv_bits;
    if (vbv == 0) {
        uint64_t safe_fps = fps > 0 ? (uint64_t)fps : 60u;
        vbv = ((uint64_t)bitrate_kbps * 1000u * 2u) / safe_fps;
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
    if (vendor == MIO_HW_VENDOR_AMD && codec == 2) {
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

    status = create_processor(encoder, fps, error, size);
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
            device, &vp_desc, NULL, &encoder->vp_nv12_target);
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
    uint32_t effective_vbv = clamp_tight_vbv_bits(bitrate_kbps, fps, vbv_buffer_bits);
    context->bit_rate = (int64_t)bitrate_kbps * 1000;
    context->rc_max_rate = context->bit_rate;
    context->rc_buffer_size = (int)effective_vbv;
    context->rc_initial_buffer_occupancy = (int)(((uint64_t)effective_vbv * 3u) / 4u);
    context->gop_size = gop;
    context->max_b_frames = 0;
    if (min_qp > 0 && min_qp <= (uint32_t)INT_MAX &&
        (context->qmax <= 0 || (int)min_qp <= context->qmax)) {
        context->qmin = (int)min_qp;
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
    MioSessionInfo *info, void **out, char *error, size_t size)
{
    if (!out) return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing encoder output");
    *out = NULL;
    if (!device || !info)
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "missing capture device or session info");
    if (codec_id(codec) == AV_CODEC_ID_NONE)
        return fail_status(MIO_ERR_UNSUPPORTED, error, size, "unsupported codec %d", codec);
    if (!input_width || !input_height || !width || !height || !fps || !bitrate_kbps)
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
    uint32_t fps = 60u;
    if (encoder->codec->framerate.num > 0 && encoder->codec->framerate.den > 0) {
        int64_t computed = (int64_t)encoder->codec->framerate.num / encoder->codec->framerate.den;
        if (computed > 0 && computed <= 1000) {
            fps = (uint32_t)computed;
        }
    }
    uint32_t effective_vbv = clamp_tight_vbv_bits(bitrate_kbps, fps, vbv_buffer_bits);
    encoder->codec->bit_rate = (int64_t)bitrate_kbps * 1000;
    encoder->codec->rc_max_rate = encoder->codec->bit_rate;
    encoder->codec->rc_buffer_size = (int)effective_vbv;
    encoder->codec->rc_initial_buffer_occupancy = (int)(((uint64_t)effective_vbv * 3u) / 4u);
    return 1;
}

int mio_encoder_send(void *opaque, void *texture, int64_t pts_ms,
                     int force_keyframe, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    if (!encoder || !encoder->codec || !texture) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "encoder or capture texture is NULL");
    }
    AVFrame *frame = av_frame_alloc();
    if (!frame) return fail(error, size, "allocate encoder frame");
    int conv_status = convert_texture(encoder, texture, frame, error, size);
    if (conv_status < 0) {
        av_frame_free(&frame); return conv_status;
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
        result = avcodec_send_frame(encoder->codec, qsv_frame);
        av_frame_free(&qsv_frame);
        av_frame_free(&frame);
    } else {
        result = avcodec_send_frame(encoder->codec, frame);
        av_frame_free(&frame);
    }

    if (result == AVERROR(EAGAIN)) return 1;
    if (result < 0) return fail_encoder_av(encoder, error, size, "submit hardware frame to encoder", result);
    encoder->submitted++;
    return 0;
}

int mio_encoder_receive(void *opaque, MioPacket *output, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    if (!encoder || !encoder->codec || !output) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "encoder or output packet is NULL");
    }
    memset(output, 0, sizeof(*output));
    AVPacket *packet = av_packet_alloc();
    if (!packet) return fail(error, size, "allocate encoded packet");
    int result = avcodec_receive_packet(encoder->codec, packet);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_packet_free(&packet); return 1;
    }
    if (result < 0) {
        av_packet_free(&packet);
        return fail_encoder_av(encoder, error, size, "receive hardware packet", result);
    }
    if (!packet->data || packet->size <= 0) {
        av_packet_free(&packet);
        return fail(error, size, "hardware encoder returned empty packet");
    }
    output->data = av_memdup(packet->data, (size_t)packet->size);
    output->size = (size_t)packet->size;
    output->pts_ms = packet->pts;
    output->key = !!(packet->flags & AV_PKT_FLAG_KEY);
    av_packet_free(&packet);
    if (!output->data) {
        output->size = 0;
        return fail(error, size, "copy encoded packet");
    }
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
    if (encoder->vp_nv12_target) ID3D11Texture2D_Release(encoder->vp_nv12_target);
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

int mio_decoder_send(void *opaque, const uint8_t *data, size_t data_size,
                     uint64_t seq, int64_t pts_ms, char *error, size_t size)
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
    if (result < 0) return fail_decoder_av(decoder, error, size, "submit compressed access unit", result);
    return 0;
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
    sws_setColorspaceDetails(decoder->scaler, coefficients, hardware->color_range == AVCOL_RANGE_JPEG,
                            coefficients, 1, 0, 1 << 16, 1 << 16);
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

static void presenter_release_video_processor(MioPresenter *presenter)
{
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
    av_frame_free(&presenter->last_frame);
    presenter->last_expected_width = 0;
    presenter->last_expected_height = 0;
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
    sc_desc.BufferCount = 2;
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

static int presenter_do_present(MioPresenter *presenter, int vsync, char *error, size_t size)
{
    UINT sync_interval = vsync ? 1u : 0u;
    UINT flags = (!vsync && presenter->allow_tearing) ? DXGI_PRESENT_ALLOW_TEARING : 0u;
    HRESULT hr = IDXGISwapChain1_Present(presenter->swap_chain, sync_interval, flags);
    if (hr == DXGI_ERROR_INVALID_CALL && flags == DXGI_PRESENT_ALLOW_TEARING) {
        hr = IDXGISwapChain1_Present(presenter->swap_chain, 0u, 0u);
    }
    if (FAILED(hr)) {
        return fail_hr(error, size, "DXGI Present", hr);
    }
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

    /* Wait on frame-latency waitable object OUTSIDE the D3D11VA device lock. */
    if (presenter->frame_latency_waitable) {
        WaitForSingleObjectEx(presenter->frame_latency_waitable, 50, TRUE);
    }

    ID3D11Texture2D *backbuffer = NULL;
    ID3D11VideoProcessorInputView *in_view = NULL;
    ID3D11VideoProcessorOutputView *out_view = NULL;
    int status = 0;

    lock_d3d11(d3d);

    HRESULT hr = IDXGISwapChain1_GetBuffer(
        presenter->swap_chain, 0, &IID_ID3D11Texture2D, (void **)&backbuffer);
    if (FAILED(hr) || !backbuffer) {
        status = fail_hr(error, size, "DXGI GetBuffer(0)", hr);
        goto unlock_cleanup;
    }

    status = presenter_ensure_video_processor(
        presenter, d3d, coded_w, coded_h, presenter->width, presenter->height, error, size);
    if (status < 0) goto unlock_cleanup;

    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC iv_desc;
    memset(&iv_desc, 0, sizeof(iv_desc));
    iv_desc.FourCC = 0;
    iv_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
    iv_desc.Texture2D.MipSlice = 0;
    iv_desc.Texture2D.ArraySlice = array_slice;
    hr = ID3D11VideoDevice_CreateVideoProcessorInputView(
        d3d->video_device, (ID3D11Resource *)src_texture, presenter->processor_enum,
        &iv_desc, &in_view);
    if (FAILED(hr) || !in_view) {
        status = fail_hr(error, size, "presenter CreateVideoProcessorInputView", hr);
        goto unlock_cleanup;
    }

    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ov_desc;
    memset(&ov_desc, 0, sizeof(ov_desc));
    ov_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
    ov_desc.Texture2D.MipSlice = 0;
    hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(
        d3d->video_device, (ID3D11Resource *)backbuffer, presenter->processor_enum,
        &ov_desc, &out_view);
    if (FAILED(hr) || !out_view) {
        status = fail_hr(error, size, "presenter CreateVideoProcessorOutputView", hr);
        goto unlock_cleanup;
    }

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
    /* Release per-frame views and backbuffer before unlocking and calling Present. */
    if (in_view) ID3D11VideoProcessorInputView_Release(in_view);
    if (out_view) ID3D11VideoProcessorOutputView_Release(out_view);
    if (backbuffer) ID3D11Texture2D_Release(backbuffer);
    unlock_d3d11(d3d);

    if (status < 0) return status;

    status = presenter_do_present(presenter, vsync, error, size);
    if (status < 0) return status;

    QueryPerformanceCounter(&t1);
    if (out_presented) *out_presented = 1;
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
    if (presenter->frame_latency_waitable) {
        WaitForSingleObjectEx(presenter->frame_latency_waitable, 50, TRUE);
    }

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
    return presenter_do_present(presenter, vsync, error, size);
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

int mio_presenter_present_last(void *opaque, int vsync, char *error, size_t size)
{
    MioPresenter *presenter = opaque;
    if (!presenter || !presenter->swap_chain || !presenter->device) {
        return fail_status(MIO_ERR_INVALID_ARG, error, size, "presenter is not initialized");
    }
    if (presenter->width == 0 || presenter->height == 0) {
        return 0;
    }
    if (presenter->last_frame) {
        uint32_t presented = 0;
        uint32_t present_us = 0;
        return presenter_blit_and_present_frame(
            presenter, presenter->last_frame,
            presenter->last_expected_width, presenter->last_expected_height,
            vsync, &presented, &present_us, error, size);
    }
    return mio_presenter_clear(presenter, vsync, error, size);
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
    return open_decoder_internal(presenter->device, codec, info, out, error, size);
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

    uint32_t presented = 0;
    uint32_t present_us = 0;
    if (do_present) {
        int status = presenter_blit_and_present_frame(
            presenter, hardware, presenter->expected_width, presenter->expected_height,
            vsync, &presented, &present_us, error, size);
        if (status < 0) {
            av_frame_free(&hardware);
            return status;
        }
    }

    /* Cache last decoded hardware frame so WM_SIZE or deferred catch-up present re-blits immediately without black flash. */
    av_frame_free(&presenter->last_frame);
    presenter->last_frame = hardware;
    presenter->last_expected_width = presenter->expected_width;
    presenter->last_expected_height = presenter->expected_height;

    output->presented = presented;
    output->present_us = present_us;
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
    AVCodecContext *codec;
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t frame_samples;
} MioOpusEncoder;

typedef struct MioOpusDecoder {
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

    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        return fail(error, error_size, "allocate Opus input AVFrame");
    }
    frame->format = AV_SAMPLE_FMT_FLT;
    frame->sample_rate = (int)encoder->sample_rate;
    frame->nb_samples = (int)samples_per_ch;
    frame->pts = pts_samples;

    int result = av_channel_layout_copy(&frame->ch_layout, &encoder->codec->ch_layout);
    if (result < 0) {
        av_frame_free(&frame);
        return fail_av(error, error_size, "copy Opus frame channel layout", result);
    }
    result = av_frame_get_buffer(frame, 0);
    if (result < 0) {
        av_frame_free(&frame);
        return fail_av(error, error_size, "allocate Opus frame buffer", result);
    }

    size_t byte_len = samples_per_ch * (size_t)encoder->channels * sizeof(float);
    memcpy(frame->data[0], interleaved_pcm, byte_len);

    result = avcodec_send_frame(encoder->codec, frame);
    av_frame_free(&frame);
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

    AVPacket *packet = av_packet_alloc();
    if (!packet) {
        return fail(error, error_size, "allocate Opus AVPacket");
    }
    int result = avcodec_receive_packet(encoder->codec, packet);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_packet_free(&packet);
        return 1;
    }
    if (result < 0) {
        av_packet_free(&packet);
        return fail_av(error, error_size, "receive encoded Opus packet", result);
    }

    size_t packet_size = packet->size > 0 ? (size_t)packet->size : 0u;
    uint8_t *copy = NULL;
    if (packet_size > 0u) {
        copy = av_malloc(packet_size);
        if (!copy) {
            av_packet_free(&packet);
            return fail(error, error_size, "allocate Opus packet output buffer");
        }
        memcpy(copy, packet->data, packet_size);
    }
    out->data = copy;
    out->size = packet_size;
    out->pts_samples = packet->pts;
    av_packet_free(&packet);
    return 0;
}

void mio_opus_encoder_close(void *opaque)
{
    MioOpusEncoder *encoder = opaque;
    if (!encoder) return;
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

    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        return fail(error, error_size, "allocate Opus decoded AVFrame");
    }
    int result = avcodec_receive_frame(decoder->codec, frame);
    if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
        av_frame_free(&frame);
        return 1;
    }
    if (result < 0) {
        av_frame_free(&frame);
        return fail_av(error, error_size, "receive decoded Opus frame", result);
    }

    if (frame->nb_samples <= 0) {
        pcm->channels = decoder->channels;
        pcm->sample_rate = decoder->sample_rate;
        av_frame_free(&frame);
        return 0;
    }

    if (frame->format == AV_SAMPLE_FMT_FLT &&
        frame->sample_rate == (int)decoder->sample_rate &&
        frame->ch_layout.nb_channels == (int)decoder->channels) {
        size_t samples_per_ch = (size_t)frame->nb_samples;
        if (samples_per_ch > SIZE_MAX / ((size_t)decoder->channels * sizeof(float))) {
            av_frame_free(&frame);
            return fail(error, error_size, "decoded Opus PCM buffer size overflow");
        }
        size_t total_floats = samples_per_ch * (size_t)decoder->channels;
        float *out = av_malloc(total_floats * sizeof(float));
        if (!out) {
            av_frame_free(&frame);
            return fail(error, error_size, "allocate decoded Opus PCM buffer");
        }
        memcpy(out, frame->data[0], total_floats * sizeof(float));
        pcm->samples = out;
        pcm->samples_per_ch = samples_per_ch;
        pcm->channels = decoder->channels;
        pcm->sample_rate = decoder->sample_rate;
        av_frame_free(&frame);
        return 0;
    }

    if (decoder_ensure_fallback_swr(decoder, frame, error, error_size) < 0) {
        av_frame_free(&frame);
        return -1;
    }

    int max_out = swr_get_out_samples(decoder->swr, frame->nb_samples);
    if (max_out < 0) {
        av_frame_free(&frame);
        return fail_av(error, error_size, "query Opus fallback SwrContext output bound", max_out);
    }
    size_t out_cap = (size_t)max_out + 32u;
    if (out_cap > (size_t)INT_MAX ||
        out_cap > SIZE_MAX / ((size_t)decoder->channels * sizeof(float))) {
        av_frame_free(&frame);
        return fail(error, error_size, "Opus fallback SwrContext output size overflow");
    }
    float *out = av_malloc(out_cap * (size_t)decoder->channels * sizeof(float));
    if (!out) {
        av_frame_free(&frame);
        return fail(error, error_size, "allocate Opus fallback PCM buffer");
    }

    uint8_t *out_planes[1] = {(uint8_t *)out};
    int converted = swr_convert(
        decoder->swr,
        out_planes,
        (int)out_cap,
        (const uint8_t *const *)frame->extended_data,
        frame->nb_samples);
    av_frame_free(&frame);
    if (converted < 0) {
        av_free(out);
        return fail_av(error, error_size, "convert Opus decoded frame to interleaved FLT", converted);
    }
    if (converted == 0) {
        av_free(out);
        pcm->samples = NULL;
        pcm->samples_per_ch = 0u;
    } else {
        pcm->samples = out;
        pcm->samples_per_ch = (size_t)converted;
    }
    pcm->channels = decoder->channels;
    pcm->sample_rate = decoder->sample_rate;
    return 0;
}

void mio_opus_decoder_reset(void *opaque)
{
    MioOpusDecoder *decoder = opaque;
    if (!decoder) return;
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
    memset(output_pcm, 0, sizeof(*output_pcm));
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

    float *out = av_malloc(out_cap * (size_t)resampler->channels * sizeof(float));
    if (!out) {
        return fail(error, error_size, "allocate audio resampler output buffer");
    }

    uint8_t *out_planes[1] = {(uint8_t *)out};
    const uint8_t *in_planes[1] = {(const uint8_t *)input_pcm};
    int converted = swr_convert(
        resampler->swr,
        out_planes,
        (int)out_cap,
        in_planes,
        (int)input_samples_per_ch);
    if (converted < 0) {
        av_free(out);
        return fail_av(error, error_size, "swr_convert drift compensation", converted);
    }
    if (converted == 0) {
        av_free(out);
        output_pcm->samples = NULL;
        output_pcm->samples_per_ch = 0u;
    } else {
        output_pcm->samples = out;
        output_pcm->samples_per_ch = (size_t)converted;
    }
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
