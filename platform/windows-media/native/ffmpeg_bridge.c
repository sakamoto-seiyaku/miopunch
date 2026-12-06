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

typedef struct MioPacketIdentity {
    uint64_t seq;
    int64_t pts_ms;
} MioPacketIdentity;

typedef struct PhysicalAdapterEntry {
    IDXGIAdapter1 *adapter;
    DXGI_ADAPTER_DESC1 desc;
} PhysicalAdapterEntry;

static int fail(char *error, size_t size, const char *format, ...)
{
    va_list arguments;
    va_start(arguments, format);
    vsnprintf(error, size, format, arguments);
    va_end(arguments);
    return -1;
}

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

static int fail_hr(char *error, size_t size, const char *operation, HRESULT hr)
{
    return fail(error, size, "%s: HRESULT 0x%08lx", operation, (unsigned long)hr);
}

static int64_t luid_to_i64(LUID luid)
{
    return ((int64_t)luid.HighPart << 32) | (int64_t)(uint32_t)luid.LowPart;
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

uint32_t mio_ffmpeg_bridge_abi(void) { return 2; }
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
    if (inspect_device_desc(device, &desc, error, size) < 0) return -1;
    if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)
        return fail(error, size, "a software D3D11 adapter is forbidden");
    fill_adapter_info(info, &desc);
    return 0;
}

static AVBufferRef *wrap_device(ID3D11Device *device, char *error, size_t size)
{
    AVBufferRef *reference = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!reference) { fail(error, size, "allocate D3D11VA device context"); return NULL; }
    AVHWDeviceContext *context = (AVHWDeviceContext *)reference->data;
    AVD3D11VADeviceContext *d3d = context->hwctx;
    enable_d3d11_multithread(device);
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

static ID3D11Device *create_hardware_d3d11_device(IDXGIAdapter1 *adapter, char *error, size_t size)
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
    if (FAILED(hr)) {
        hr = D3D11CreateDevice((IDXGIAdapter *)adapter, D3D_DRIVER_TYPE_UNKNOWN, NULL,
            flags, levels_11_0, 1, D3D11_SDK_VERSION, &device, NULL, NULL);
    }
    if (FAILED(hr) || !device) {
        fail_hr(error, size, "create physical hardware D3D11 device", hr);
        return NULL;
    }
    return device;
}

static size_t collect_physical_hw_adapters(PhysicalAdapterEntry *entries, size_t max_entries,
                                           int skip_luid_valid, int64_t skip_luid,
                                           int require_encoder_vendor)
{
    IDXGIFactory1 *factory = NULL;
    if (FAILED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory)) || !factory)
        return 0;

    size_t count = 0;
    for (UINT index = 0; count < max_entries; index++) {
        IDXGIAdapter1 *adapter = NULL;
        HRESULT hr = IDXGIFactory1_EnumAdapters1(factory, index, &adapter);
        if (hr == DXGI_ERROR_NOT_FOUND || FAILED(hr) || !adapter) break;
        DXGI_ADAPTER_DESC1 desc;
        memset(&desc, 0, sizeof(desc));
        if (FAILED(IDXGIAdapter1_GetDesc1(adapter, &desc))) {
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
        upload_desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;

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
        if (ensure_cross_adapter_surfaces(encoder, actual, d3d->device, error, size) < 0) {
            ID3D11Device_Release(actual);
            return -1;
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

        d3d->lock(d3d->lock_ctx);
        ID3D11DeviceContext_UpdateSubresource(
            d3d->device_context,
            (ID3D11Resource *)encoder->upload_texture,
            0,
            NULL,
            mapped.pData,
            mapped.RowPitch,
            0);
        d3d->unlock(d3d->lock_ctx);

        ID3D11DeviceContext_Unmap(
            encoder->capture_context, (ID3D11Resource *)encoder->capture_staging, 0);
        vp_source = encoder->upload_texture;
    }
    if (actual) ID3D11Device_Release(actual);

    int result = av_hwframe_get_buffer(encoder->frames, frame, 0);
    if (result < 0) return fail_av(error, size, "allocate encoder-owned D3D11 NV12 frame", result);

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
    if (dst_desc.ArraySize > 1) {
        output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2DARRAY;
        output.Texture2DArray.MipSlice = 0;
        output.Texture2DArray.FirstArraySlice = (UINT)(intptr_t)frame->data[1];
        output.Texture2DArray.ArraySize = 1;
    } else {
        output.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        output.Texture2D.MipSlice = 0;
    }
    hr = ID3D11VideoDevice_CreateVideoProcessorOutputView(encoder->video_device,
        (ID3D11Resource *)dst_texture, encoder->processor_enum, &output, &output_view);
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

static MioEncoder *open_encoder_on_device(ID3D11Device *device, const DXGI_ADAPTER_DESC1 *desc,
    int cross_adapter, int codec, uint32_t input_width, uint32_t input_height,
    uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_kbps,
    uint32_t vbv_buffer_bits, int32_t gop, uint32_t min_qp,
    MioSessionInfo *info, char *error, size_t size)
{
    MioHwVendor vendor = vendor_from_id(desc->VendorId);
    const char *impl_name = encoder_name(vendor, codec);
    if (!impl_name) {
        fail(error, size, "unsupported hardware encoder vendor 0x%04x for %s",
             desc->VendorId, codec_label(codec));
        return NULL;
    }
    const AVCodec *implementation = avcodec_find_encoder_by_name(impl_name);
    if (!implementation || implementation->id != codec_id(codec)) {
        fail(error, size, "fixed FFmpeg build has no requested hardware encoder %s", impl_name);
        return NULL;
    }

    MioEncoder *encoder = av_mallocz(sizeof(*encoder));
    AVDictionary *options = NULL;
    if (!encoder) { fail(error, size, "allocate encoder"); return NULL; }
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

    encoder->device = wrap_device(device, error, size);
    if (!encoder->device) goto failed;
    encoder->frames = av_hwframe_ctx_alloc(encoder->device);
    if (!encoder->frames) { fail(error, size, "allocate hardware frame context"); goto failed; }
    AVHWFramesContext *frames = (AVHWFramesContext *)encoder->frames->data;
    frames->format = AV_PIX_FMT_D3D11;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = width;
    frames->height = height;
    frames->initial_pool_size = (vendor == MIO_HW_VENDOR_INTEL) ? MIO_QSV_POOL_SIZE : 0;
    ((AVD3D11VAFramesContext *)frames->hwctx)->BindFlags = D3D11_BIND_RENDER_TARGET;
    int result = av_hwframe_ctx_init(encoder->frames);
    if (result < 0) { fail_av(error, size, "initialize D3D11 NV12 frame context", result); goto failed; }

    if (create_processor(encoder, fps, error, size) < 0) goto failed;

    if (vendor == MIO_HW_VENDOR_INTEL) {
        result = av_hwdevice_ctx_create_derived(
            &encoder->qsv_device, AV_HWDEVICE_TYPE_QSV, encoder->device, 0);
        if (result < 0) {
            fail_av(error, size, "derive Intel QSV hardware device from D3D11", result);
            goto failed;
        }
        result = av_hwframe_ctx_create_derived(
            &encoder->qsv_frames, AV_PIX_FMT_QSV, encoder->qsv_device, encoder->frames, 0);
        if (result < 0) {
            fail_av(error, size, "derive Intel QSV hardware frame context from D3D11", result);
            goto failed;
        }
    }

    encoder->codec = avcodec_alloc_context3(implementation);
    if (!encoder->codec) { fail(error, size, "allocate hardware encoder codec context"); goto failed; }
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
        fail(error, size, "reference hardware encoder contexts");
        goto failed;
    }

    configure_encoder_options(vendor, codec, width, height, &encoder->info, &options);
    result = avcodec_open2(context, implementation, &options);
    if (result < 0) {
        fail_av(error, size, impl_name, result);
        goto failed;
    }
    if (av_dict_count(options)) {
        const AVDictionaryEntry *entry = av_dict_get(options, "", NULL, AV_DICT_IGNORE_SUFFIX);
        fail(error, size, "FFmpeg left a required %s option unconsumed: %s",
             impl_name, entry ? entry->key : "?");
        goto failed;
    }
    av_dict_free(&options);
    snprintf(encoder->info.implementation, sizeof(encoder->info.implementation), "%s", implementation->name);
    snprintf(encoder->info.hardware_format, sizeof(encoder->info.hardware_format), "%s", hw_format);
    *info = encoder->info;
    return encoder;
failed:
    av_dict_free(&options);
    mio_encoder_close(encoder);
    return NULL;
}

void *mio_encoder_open(void *device, int codec, uint32_t input_width, uint32_t input_height,
    uint32_t width, uint32_t height, uint32_t fps, uint32_t bitrate_kbps,
    uint32_t vbv_buffer_bits, int32_t gop, uint32_t min_qp,
    MioSessionInfo *info, char *error, size_t size)
{
    if (!device) { fail(error, size, "missing capture D3D11 device"); return NULL; }
    if (codec_id(codec) == AV_CODEC_ID_NONE) { fail(error, size, "unsupported codec %d", codec); return NULL; }
    if (input_width == 0 || input_height == 0 || width == 0 || height == 0 || fps == 0 || bitrate_kbps == 0) {
        fail(error, size, "invalid encoder dimensions, fps, or bitrate");
        return NULL;
    }

    ID3D11Device *capture_dev = (ID3D11Device *)device;
    DXGI_ADAPTER_DESC1 cap_desc;
    if (inspect_device_desc(capture_dev, &cap_desc, error, size) < 0)
        return NULL;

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
        MioEncoder *encoder = open_encoder_on_device(
            capture_dev, &cap_desc, 0, codec, input_width, input_height,
            width, height, fps, bitrate_kbps, vbv_buffer_bits, gop, min_qp,
            info, local_err, sizeof(local_err));
        if (encoder) return encoder;
        append_note(attempts, sizeof(attempts), "%s (0x%04x, %s): %s",
                    cap_name, cap_desc.VendorId,
                    encoder_name(vendor_from_id(cap_desc.VendorId), codec), local_err);
    }

    // Cross-adapter path: capture runs on a virtual/non-encoder adapter (e.g.
    // Parsec/Zako/Microsoft Basic) or an adapter lacking the requested HW codec.
    // Never fall back to software encoding.
    PhysicalAdapterEntry candidates[MIO_MAX_ADAPTERS];
    size_t count = collect_physical_hw_adapters(
        candidates, MIO_MAX_ADAPTERS, tried_capture, capture_luid, 1);
    for (size_t i = 0; i < count; i++) {
        char cand_name[128] = {0};
        WideCharToMultiByte(CP_UTF8, 0, candidates[i].desc.Description, -1,
                            cand_name, sizeof(cand_name), NULL, NULL);
        char local_err[256] = {0};
        ID3D11Device *cand_dev = create_hardware_d3d11_device(
            candidates[i].adapter, local_err, sizeof(local_err));
        if (!cand_dev) {
            append_note(attempts, sizeof(attempts), "%s (0x%04x): %s",
                        cand_name, candidates[i].desc.VendorId, local_err);
            continue;
        }
        MioEncoder *encoder = open_encoder_on_device(
            cand_dev, &candidates[i].desc, 1, codec, input_width, input_height,
            width, height, fps, bitrate_kbps, vbv_buffer_bits, gop, min_qp,
            info, local_err, sizeof(local_err));
        ID3D11Device_Release(cand_dev);
        if (encoder) {
            release_physical_hw_adapters(candidates, count);
            return encoder;
        }
        append_note(attempts, sizeof(attempts), "%s (0x%04x, %s): %s",
                    cand_name, candidates[i].desc.VendorId,
                    encoder_name(vendor_from_id(candidates[i].desc.VendorId), codec), local_err);
    }
    release_physical_hw_adapters(candidates, count);

    if (attempts[0] != '\0') {
        fail(error, size, "no supported hardware encoder for %s (software encoding is disabled): %s",
             codec_label(codec), attempts);
    } else {
        fail(error, size,
             "no physical hardware GPU encoder adapter (NVIDIA/AMD/Intel) found for %s "
             "(capture adapter: %s, vendor 0x%04x); software encoding is disabled",
             codec_label(codec), cap_name, cap_desc.VendorId);
    }
    return NULL;
}

int mio_encoder_set_bitrate(void *opaque, uint32_t bitrate_kbps,
                            uint32_t vbv_buffer_bits, char *error, size_t size)
{
    MioEncoder *encoder = opaque;
    if (!encoder || !encoder->codec) {
        return fail(error, size, "invalid encoder handle for bitrate update");
    }
    if (bitrate_kbps == 0) {
        return fail(error, size, "bitrate must be non-zero");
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
    AVFrame *frame = av_frame_alloc();
    if (!frame) return fail(error, size, "allocate encoder frame");
    if (convert_texture(encoder, texture, frame, error, size) < 0) {
        av_frame_free(&frame); return -1;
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
            return fail_av(error, size, "map D3D11 frame to Intel QSV surface", result);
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
    if (result < 0) return fail_av(error, size, "submit hardware frame to encoder", result);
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

static ID3D11Device *local_hardware_device(char *error, size_t size)
{
    PhysicalAdapterEntry candidates[MIO_MAX_ADAPTERS];
    size_t count = collect_physical_hw_adapters(candidates, MIO_MAX_ADAPTERS, 0, 0, 0);
    ID3D11Device *device = NULL;
    char last_err[256] = {0};
    for (size_t i = 0; i < count; i++) {
        device = create_hardware_d3d11_device(candidates[i].adapter, last_err, sizeof(last_err));
        if (device) break;
    }
    release_physical_hw_adapters(candidates, count);
    if (!device) {
        if (last_err[0] != '\0')
            fail(error, size, "%s", last_err);
        else
            fail(error, size, "no physical decoder adapter");
    }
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
