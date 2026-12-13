// SPDX-License-Identifier: MIT
// Derived from RustDesk's MIT-declared scrap package, fixed at
// e78e6ab0eeff817f3d429bb238ca72c8975c8210, libs/scrap/src/dxgi/mod.rs.
// Original scrap author: Ram <quadrupleslap@gmail.com>; RustDesk contributors.
// See ../UPSTREAM.md for the retained source and the adaptation boundary.

use std::{
    io,
    marker::PhantomData,
    rc::Rc,
    slice,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, HMODULE},
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
                ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
                },
                CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
                DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_MORE_DATA,
                DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_WAIT_TIMEOUT,
                DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter1,
                IDXGIFactory1, IDXGIOutput1, IDXGIOutput6, IDXGIOutputDuplication,
            },
        },
    },
    core::{Error, Interface},
};

#[derive(Clone, Debug)]
pub struct AdapterInfo {
    pub name: String,
    pub luid: i64,
    pub vendor_id: u32,
    pub device_id: u32,
}

#[derive(Clone, Debug)]
pub struct DisplayInfo {
    /// Stable display id (trailing number of the GDI device name).
    pub id: u32,
    /// GDI device name, as accepted by ChangeDisplaySettingsExW (e.g. DISPLAY2).
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub origin: (i32, i32),
    /// Whether this output holds the desktop origin (primary monitor).
    pub primary: bool,
    pub color_space: i32,
    pub bits_per_color: u32,
    pub adapter: AdapterInfo,
}

/// Diagnostic text used when no active supported display exists.
pub const NO_DISPLAY_MESSAGE: &str = "被控端当前没有可用的活动显示器（仅支持未旋转的 SDR 显示器）";

struct OutputEntry {
    info: DisplayInfo,
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
}

/// Desktop Duplication on a physical D3D11 adapter. Create and use on one thread.
///
/// Every active unrotated SDR display, physical or already-installed virtual
/// (software-flagged adapter), can be enumerated and duplicated. Physical
/// adapters win when the same output appears twice, so the hardware bridge can
/// stage frames onto a physical GPU encoder. There is no GDI, WARP,
/// software-encoding, or HDR fallback; failures are returned to the session
/// owner. An access-loss error requires opening a fresh capture after the
/// desktop returns.
pub struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Option<ID3D11Texture2D>,
    /// GPU-only copy of the last accepted desktop frame, backing both constant
    /// FPS (`next_frame_constant`) and static-desktop IDR recovery
    /// (`next_frame_or_cached_recovery`); never read back to the CPU.
    cached_frame: Option<ID3D11Texture2D>,
    info: DisplayInfo,
    acquired: bool,
    quiet_timeouts: u8,
    pointer: crate::PointerUpdate,
    _thread: PhantomData<Rc<()>>,
}

fn change_wait(motion: Duration, budget: Duration, quiet_timeouts: u8) -> Duration {
    if quiet_timeouts >= 3 {
        budget.min(Duration::from_millis(100))
    } else {
        motion.min(budget)
    }
}

fn current_revision<T>(
    revision: &AtomicU64,
    scan: impl FnOnce() -> io::Result<T>,
) -> io::Result<Option<(u64, T)>> {
    let before = revision.load(Ordering::Acquire);
    // Never hide a desktop access/binding failure behind invalidation.
    let result = scan()?;
    if before != revision.load(Ordering::Acquire) {
        return Ok(None);
    }
    Ok(Some((before, result)))
}

impl DesktopCapture {
    /// Duplicates the primary display (the output holding the desktop origin),
    /// or the lowest-id display when none holds it.
    pub fn primary() -> io::Result<Self> {
        let entries = Self::collect_outputs()?;
        let index = entries
            .iter()
            .position(|entry| entry.info.primary)
            .unwrap_or(0);
        Self::open_entry(entries, index)
    }

    /// Duplicates the display with the given stable id.
    pub fn open_display(id: u32) -> io::Result<Self> {
        let entries = Self::collect_outputs()?;
        match entries.iter().position(|entry| entry.info.id == id) {
            Some(index) => Self::open_entry(entries, index),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("显示器 {id} 已不存在"),
            )),
        }
    }

    /// Lists every active unrotated SDR display ordered by id.
    pub fn enumerate_displays() -> io::Result<Vec<DisplayInfo>> {
        Ok(Self::collect_outputs()?
            .into_iter()
            .map(|entry| entry.info)
            .collect())
    }

    /// Scan on an independently authorized, desktop-bound worker. Increment
    /// revision on display/session notifications. Discard invalidated scans and
    /// compare the returned revision again at publication on the owner thread.
    pub fn enumerate_displays_at_revision(
        revision: &AtomicU64,
    ) -> io::Result<Option<(u64, Vec<DisplayInfo>)>> {
        current_revision(revision, Self::enumerate_displays)
    }

    /// Synchronizes the caller's windowless thread with the active input desktop
    /// and lists every active unrotated SDR display, retrying once after a
    /// forced desktop rebind when DXGI reports an access-loss/access-denied switch.
    pub fn enumerate_displays_with_binder(
        binder: &mut crate::InputDesktopBinder,
    ) -> io::Result<Vec<DisplayInfo>> {
        let _ = binder.sync();
        match Self::enumerate_displays() {
            Ok(displays) => Ok(displays),
            Err(err) if is_desktop_switch_error(&err) => {
                binder.force_rebind().map_err(|rebind_err| {
                    io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("桌面切换重绑失败：{rebind_err}"),
                    )
                })?;
                Self::enumerate_displays()
            }
            Err(err) => Err(err),
        }
    }

    /// Synchronizes the caller's windowless thread with the active input desktop
    /// and duplicates the given display id, retrying once after a forced rebind
    /// on desktop-switch DXGI errors.
    pub fn open_display_with_binder(
        binder: &mut crate::InputDesktopBinder,
        display_id: u32,
    ) -> io::Result<Self> {
        let _ = binder.sync();
        match Self::open_display(display_id) {
            Ok(capture) => Ok(capture),
            Err(err) if is_desktop_switch_error(&err) => {
                binder.force_rebind().map_err(|rebind_err| {
                    io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("桌面切换重绑失败：{rebind_err}"),
                    )
                })?;
                Self::open_display(display_id)
            }
            Err(err) => Err(err),
        }
    }

    /// Synchronizes the caller's windowless thread with the active input desktop
    /// and duplicates the primary display, retrying once after a forced rebind
    /// on desktop-switch DXGI errors.
    pub fn primary_with_binder(binder: &mut crate::InputDesktopBinder) -> io::Result<Self> {
        let _ = binder.sync();
        match Self::primary() {
            Ok(capture) => Ok(capture),
            Err(err) if is_desktop_switch_error(&err) => {
                binder.force_rebind().map_err(|rebind_err| {
                    io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("桌面切换重绑失败：{rebind_err}"),
                    )
                })?;
                Self::primary()
            }
            Err(err) => Err(err),
        }
    }

    fn open_entry(mut entries: Vec<OutputEntry>, index: usize) -> io::Result<Self> {
        if index >= entries.len() {
            return Err(io::Error::new(io::ErrorKind::NotFound, NO_DISPLAY_MESSAGE));
        }
        let entry = entries.swap_remove(index);
        Self::open(entry.adapter, entry.output, entry.info)
    }

    fn collect_outputs() -> io::Result<Vec<OutputEntry>> {
        let mut entries: Vec<OutputEntry> = Vec::new();
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(capture_error)?;
            // Enumerate once, then prefer physical adapters for duplicate names.
            let mut adapters = Vec::new();
            for index in 0.. {
                let adapter = match factory.EnumAdapters1(index) {
                    Ok(adapter) => adapter,
                    Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(err) => return Err(capture_error(err)),
                };
                let desc = adapter.GetDesc1().map_err(capture_error)?;
                adapters.push((adapter, desc));
            }
            adapters.sort_by_key(|(_, desc)| desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32);
            for (adapter, adapter_desc) in adapters {
                let mut output_index = 0;
                loop {
                    let output = match adapter.EnumOutputs(output_index) {
                        Ok(output) => output,
                        Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(err) => return Err(capture_error(err)),
                    };
                    output_index += 1;
                    let desc = output.GetDesc().map_err(capture_error)?;
                    if !desc.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                        && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
                    {
                        continue;
                    }
                    let Ok(color) = output
                        .cast::<IDXGIOutput6>()
                        .and_then(|output| output.GetDesc1())
                    else {
                        continue;
                    };
                    if color.ColorSpace != DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 {
                        continue;
                    }
                    let name = utf16_name(&desc.DeviceName);
                    if entries.iter().any(|entry| entry.info.name == name) {
                        continue;
                    }
                    let rect = desc.DesktopCoordinates;
                    // GDI reports the physical mode and desktop position;
                    // DXGI coordinates can be DPI-virtualised, so only fall
                    // back to them when GDI has no record.
                    let (width, height, refresh_hz, origin) =
                        match crate::display_mode::current_display_mode(&name) {
                            Some(record) => (
                                record.mode.width,
                                record.mode.height,
                                record.mode.refresh_hz,
                                (record.position_x, record.position_y),
                            ),
                            None => (
                                (rect.right - rect.left).max(0) as u32,
                                (rect.bottom - rect.top).max(0) as u32,
                                0,
                                (rect.left, rect.top),
                            ),
                        };
                    let info = DisplayInfo {
                        id: crate::display_mode::display_id_from_device_name(&name),
                        name,
                        width,
                        height,
                        refresh_hz,
                        origin,
                        primary: origin == (0, 0),
                        color_space: color.ColorSpace.0,
                        bits_per_color: color.BitsPerColor,
                        adapter: AdapterInfo {
                            name: utf16_name(&adapter_desc.Description),
                            luid: (((adapter_desc.AdapterLuid.HighPart as u32) as u64) << 32
                                | (adapter_desc.AdapterLuid.LowPart as u64))
                                as i64,
                            vendor_id: adapter_desc.VendorId,
                            device_id: adapter_desc.DeviceId,
                        },
                    };
                    entries.push(OutputEntry {
                        info,
                        adapter: adapter.clone(),
                        output: output.cast().map_err(capture_error)?,
                    });
                }
            }
        }
        entries.sort_by_key(|entry| entry.info.id);
        Ok(entries)
    }

    fn open(
        adapter: IDXGIAdapter1,
        output: IDXGIOutput1,
        mut info: DisplayInfo,
    ) -> io::Result<Self> {
        let mut device = None;
        let mut context = None;
        // RustDesk Capturer::new: use the output's adapter and UNKNOWN driver,
        // never the software rasterizer. Virtual display adapters may not expose
        // D3D11_CREATE_DEVICE_VIDEO_SUPPORT; fall back to BGRA_SUPPORT for capture
        // only when the capture adapter is not a hardware encoder vendor, because
        // encoding will stage onto a physical GPU.
        unsafe {
            let created = D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            );
            if let Err(err) = created {
                if crate::HardwareVendor::from_vendor_id(info.adapter.vendor_id).is_some() {
                    return Err(capture_error(err));
                }
                device = None;
                context = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(capture_error)?;
            }
            let device = device.ok_or_else(|| io::Error::other("D3D11 returned no device"))?;
            let context = context.ok_or_else(|| io::Error::other("D3D11 returned no context"))?;
            if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
                let _ = multithread.SetMultithreadProtected(true);
            }
            let duplication = output.DuplicateOutput(&device).map_err(capture_error)?;
            // DesktopCoordinates can be DPI-virtualized for a console caller.
            // DuplicateOutput's mode describes the real texture pixel dimensions
            // used by both frame validation and the hardware encoder's input.
            let mode = duplication.GetDesc().ModeDesc;
            if mode.Width == 0 || mode.Height == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "desktop duplication returned no valid pixel dimensions",
                ));
            }
            info.width = mode.Width;
            info.height = mode.Height;
            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                cached_frame: None,
                info,
                acquired: false,
                quiet_timeouts: 0,
                pointer: crate::PointerUpdate::default(),
                _thread: PhantomData,
            })
        }
    }

    pub fn info(&self) -> &DisplayInfo {
        &self.info
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// Acquire the next changed desktop image; mouse-only updates and timeouts
    /// return `None`. The borrowed frame must be dropped before acquiring again.
    pub fn next_frame(&mut self, timeout: Duration) -> io::Result<Option<CapturedFrame<'_>>> {
        self.next_frame_with_initial(timeout, false)
    }

    /// Acquire the next desktop image. Every accepted fresh frame updates the
    /// lightweight GPU-only `cached_frame` snapshot (`CopyResource`, zero CPU
    /// readback) so keyframe recovery (`repeat_cached_frame`) and hot-toggling
    /// constant FPS never stall on a static desktop.
    ///
    /// When `accept_unchanged` is `true` (waiting for the initial keyframe of
    /// a session, codec switch, or reset without a snapshot), a successful
    /// DXGI acquisition whose `LastPresentTime` or `AccumulatedFrames` is zero
    /// is still returned so static desktops do not starve recovery.
    pub fn next_frame_with_initial(
        &mut self,
        timeout: Duration,
        accept_unchanged: bool,
    ) -> io::Result<Option<CapturedFrame<'_>>> {
        let acquired = match self.acquire(timeout, accept_unchanged, true) {
            Ok(acquired) => acquired,
            Err(err) => {
                self.cached_frame = None;
                return Err(err);
            }
        };
        Ok(acquired.map(|acquired| self.fresh_frame(acquired)))
    }

    /// Change-driven steady state only. Supply the remaining control/recovery
    /// budget, including the maximum tolerable stop/PLI latency: DXGI cannot
    /// interrupt an outstanding acquire. Pointer activity resets the quiet run.
    pub fn next_frame_change_driven(
        &mut self,
        motion_timeout: Duration,
        control_budget: Duration,
    ) -> io::Result<Option<CapturedFrame<'_>>> {
        let timeout = change_wait(motion_timeout, control_budget, self.quiet_timeouts);
        self.next_frame_with_initial(timeout, false)
    }

    /// Constant-FPS acquisition (`恒定帧率`). Every accepted fresh frame is
    /// GPU-copied into a lazily created `cached_frame` (`CopyResource`, no
    /// CPU readback). The `AcquireNextFrame` wait is bounded by the time left
    /// until `deadline`; when it times out, or only a pointer/unchanged
    /// acquisition arrived, at/after the deadline and a cached frame exists,
    /// the cached image is returned again as a repeated frame so the encoder
    /// keeps its cadence on a static desktop. Pointer-only acquisitions before
    /// the deadline return `None` so the caller can forward the cursor and
    /// call again with the same deadline.
    pub fn next_frame_constant(
        &mut self,
        deadline: Instant,
        fallback_timeout: Duration,
        accept_unchanged: bool,
    ) -> io::Result<Option<CapturedFrame<'_>>> {
        let timeout = crate::constant_fps_acquire_timeout(
            self.cached_frame.is_some(),
            deadline.saturating_duration_since(Instant::now()),
            fallback_timeout,
        );
        let acquired = match self.acquire(timeout, accept_unchanged, true) {
            Ok(acquired) => acquired,
            Err(err) => {
                self.cached_frame = None;
                return Err(err);
            }
        };
        if let Some(acquired) = acquired {
            return Ok(Some(self.fresh_frame(acquired)));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !crate::constant_fps_repeat_due(remaining) {
            return Ok(None);
        }
        Ok(self.repeat_cached_frame())
    }

    /// Re-presents the GPU-cached last desktop snapshot without touching DXGI
    /// duplication or calling `ReleaseFrame`. Used for immediate static-desktop
    /// IDR recovery after `SendBacklog`/`RequestKeyframe` resets and for
    /// constant-FPS cadence repeats.
    pub fn repeat_cached_frame(&mut self) -> Option<CapturedFrame<'_>> {
        self.cached_frame.clone().map(|texture| CapturedFrame {
            capture: self,
            texture,
            captured_at: Instant::now(),
            last_present_qpc: 0,
            accumulated_frames: 0,
            repeated: true,
        })
    }

    /// Keyframe-recovery acquisition: if a GPU-cached snapshot already exists,
    /// polls DXGI briefly (`quick_poll`) for a fresher desktop frame and
    /// immediately falls back to the cached GPU snapshot when the desktop is
    /// static. When no snapshot exists yet, waits up to `fallback_timeout`
    /// with `accept_unchanged = true`.
    pub fn next_frame_or_cached_recovery(
        &mut self,
        quick_poll: Duration,
        fallback_timeout: Duration,
    ) -> io::Result<Option<CapturedFrame<'_>>> {
        let timeout = if self.cached_frame.is_some() {
            quick_poll
        } else {
            fallback_timeout
        };
        let acquired = match self.acquire(timeout, true, true) {
            Ok(acquired) => acquired,
            Err(err) => {
                self.cached_frame = None;
                return Err(err);
            }
        };
        if let Some(acquired) = acquired {
            return Ok(Some(self.fresh_frame(acquired)));
        }
        Ok(self.repeat_cached_frame())
    }

    /// Drops the GPU-only constant-FPS frame cache (constant FPS turned off,
    /// display switch, or capture lost).
    pub fn drop_cached_frame(&mut self) {
        self.cached_frame = None;
    }

    pub fn has_cached_frame(&self) -> bool {
        self.cached_frame.is_some()
    }

    fn fresh_frame(&mut self, acquired: Acquired) -> CapturedFrame<'_> {
        CapturedFrame {
            capture: self,
            texture: acquired.texture,
            captured_at: acquired.captured_at,
            last_present_qpc: acquired.last_present_qpc,
            accumulated_frames: acquired.accumulated_frames,
            repeated: false,
        }
    }

    fn acquire(
        &mut self,
        timeout: Duration,
        accept_unchanged: bool,
        cache: bool,
    ) -> io::Result<Option<Acquired>> {
        self.release_frame()?;
        let timeout_ms = u32::try_from(timeout.as_millis()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "capture timeout exceeds u32 milliseconds",
            )
        })?;
        let mut metadata = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // RustDesk Capturer::get_texture: acquisition is stateful, and a zero
        // LastPresentTime means no desktop pixels changed (for example a pointer).
        unsafe {
            match self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut metadata, &mut resource)
            {
                Ok(()) => {
                    self.acquired = true;
                    self.quiet_timeouts = 0;
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if timeout_ms != 0 {
                        self.quiet_timeouts = self.quiet_timeouts.saturating_add(1);
                    }
                    return Ok(None);
                }
                Err(err) => return Err(capture_error(err)),
            }
            // Pointer visibility and shape ride on every acquisition, including
            // pointer-only ones whose pixels are skipped below, and the shape
            // is only readable until the frame is released.
            self.observe_pointer(&metadata);
            if !crate::should_accept_acquired_frame(
                accept_unchanged,
                metadata.AccumulatedFrames,
                metadata.LastPresentTime,
            ) {
                self.release_frame()?;
                return Ok(None);
            }
            let texture: ID3D11Texture2D = match resource
                .ok_or_else(|| io::Error::other("DXGI returned no desktop resource"))
                .and_then(|resource| resource.cast().map_err(capture_error))
            {
                Ok(texture) => texture,
                Err(err) => {
                    self.release_frame()?;
                    return Err(err);
                }
            };
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                self.release_frame()?;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "desktop texture is not SDR BGRA8",
                ));
            }
            if desc.Width != self.info.width || desc.Height != self.info.height {
                self.release_frame()?;
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "desktop dimensions changed; reopen capture",
                ));
            }
            if cache && let Err(err) = self.update_cached_frame(&texture, desc) {
                self.release_frame()?;
                return Err(err);
            }
            Ok(Some(Acquired {
                texture,
                captured_at: Instant::now(),
                last_present_qpc: metadata.LastPresentTime,
                accumulated_frames: metadata.AccumulatedFrames,
            }))
        }
    }

    /// GPU-copies the freshly acquired desktop texture into the lazily
    /// allocated `DEFAULT`/`RENDER_TARGET | SHADER_RESOURCE` cache (zero CPU
    /// readback). D3D11 `CreateVideoProcessorInputView` rejects textures bound
    /// solely as `SHADER_RESOURCE` with `E_INVALIDARG (0x80070057)`.
    unsafe fn update_cached_frame(
        &mut self,
        source: &ID3D11Texture2D,
        mut desc: D3D11_TEXTURE2D_DESC,
    ) -> io::Result<()> {
        unsafe {
            if self.cached_frame.is_none() {
                desc.MipLevels = 1;
                desc.ArraySize = 1;
                desc.SampleDesc.Count = 1;
                desc.SampleDesc.Quality = 0;
                desc.Usage = D3D11_USAGE_DEFAULT;
                desc.BindFlags = (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32;
                desc.CPUAccessFlags = 0;
                desc.MiscFlags = 0;
                desc.Width = self.info.width;
                desc.Height = self.info.height;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut self.cached_frame))
                    .map_err(capture_error)?;
            }
            let cache = self
                .cached_frame
                .as_ref()
                .ok_or_else(|| io::Error::other("D3D11 returned no cached frame texture"))?;
            self.context.CopyResource(cache, source);
        }
        Ok(())
    }

    /// Take the pointer visibility/shape changes gathered by acquisitions since
    /// the last call, including pointer-only frames that returned `None`.
    pub fn take_pointer_update(&mut self) -> Option<crate::PointerUpdate> {
        let update = std::mem::take(&mut self.pointer);
        (!update.is_empty()).then_some(update)
    }

    fn observe_pointer(&mut self, metadata: &DXGI_OUTDUPL_FRAME_INFO) {
        let observation = crate::observe_pointer(
            metadata.LastMouseUpdateTime,
            metadata.PointerPosition.Visible.as_bool(),
            metadata.PointerShapeBufferSize,
        );
        let mut update = crate::PointerUpdate {
            visible: observation.visible,
            ..crate::PointerUpdate::default()
        };
        if observation.fetch_shape {
            match self.fetch_pointer_shape(metadata.PointerShapeBufferSize) {
                Some(shape) => update.shape = Some(shape),
                None => update.shape_unavailable = true,
            }
        }
        self.pointer.merge(update);
    }

    fn fetch_pointer_shape(&self, buffer_size: u32) -> Option<crate::PointerShape> {
        if buffer_size > crate::MAX_POINTER_SHAPE_BUFFER {
            return None;
        }
        let mut buffer = vec![0u8; buffer_size as usize];
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // The shape may have grown since `PointerShapeBufferSize` was read:
        // DXGI answers `DXGI_ERROR_MORE_DATA` with the size it needs. Retry
        // exactly once, only within the bounded shape budget.
        for attempt in 0..2 {
            let result = unsafe {
                self.duplication.GetFramePointerShape(
                    buffer.len() as u32,
                    buffer.as_mut_ptr().cast(),
                    &mut required,
                    &mut info,
                )
            };
            match result {
                Ok(()) => break,
                Err(error)
                    if attempt == 0
                        && error.code() == DXGI_ERROR_MORE_DATA
                        && required as usize > buffer.len()
                        && required <= crate::MAX_POINTER_SHAPE_BUFFER =>
                {
                    buffer = vec![0u8; required as usize];
                }
                Err(_) => return None,
            }
        }
        buffer.truncate((required as usize).min(buffer.len()));
        crate::PointerShape::from_dxgi(
            info.Type,
            info.Width,
            info.Height,
            info.Pitch,
            info.HotSpot.x,
            info.HotSpot.y,
            buffer,
        )
    }

    fn release_frame(&mut self) -> io::Result<()> {
        // RustDesk FrameState::Acquired -> Idle. Advance even on error so Drop
        // never releases the same acquisition twice.
        if !self.acquired {
            return Ok(());
        }
        self.acquired = false;
        unsafe { self.duplication.ReleaseFrame().map_err(capture_error) }
    }
}

impl Drop for DesktopCapture {
    fn drop(&mut self) {
        let _ = self.release_frame();
    }
}

struct Acquired {
    texture: ID3D11Texture2D,
    captured_at: Instant,
    last_present_qpc: i64,
    accumulated_frames: u32,
}

pub struct CapturedFrame<'a> {
    capture: &'a mut DesktopCapture,
    texture: ID3D11Texture2D,
    pub captured_at: Instant,
    /// Windows QueryPerformanceCounter domain, not a cross-device timestamp.
    pub last_present_qpc: i64,
    pub accumulated_frames: u32,
    /// Constant FPS repeat of the GPU-cached last frame: no DXGI frame is
    /// held, so `finish` never calls `ReleaseFrame` for it.
    repeated: bool,
}

impl CapturedFrame<'_> {
    /// Pointer changes gathered up to and including this acquisition.
    pub fn take_pointer_update(&mut self) -> Option<crate::PointerUpdate> {
        self.capture.take_pointer_update()
    }

    /// `true` when this frame re-presents the GPU-cached last desktop image
    /// (constant FPS on a static desktop) rather than a fresh acquisition.
    pub fn is_repeat(&self) -> bool {
        self.repeated
    }

    /// Borrowed DXGI texture, valid only until this frame is finished or dropped.
    /// Copy it into an encoder-owned texture before retaining it asynchronously.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.capture.device
    }

    pub fn info(&self) -> &DisplayInfo {
        &self.capture.info
    }

    /// Independent CPU readback for diagnostics or a RAM-input encoder. Rows are
    /// tightly packed BGRA8; GPU pitch padding is deliberately not transmitted.
    pub fn copy_bgra(&mut self) -> io::Result<BgraFrame> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            self.texture.GetDesc(&mut desc);
            // RustDesk Capturer::ohgodwhat: STAGING + CPU_READ, zero bind/misc,
            // CopyResource, then map. Reuse staging across unchanged dimensions.
            if self.capture.staging.is_none() {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                self.capture
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut self.capture.staging))
                    .map_err(capture_error)?;
            }
            let staging = self
                .capture
                .staging
                .as_ref()
                .ok_or_else(|| io::Error::other("D3D11 returned no staging texture"))?;
            self.capture.context.CopyResource(staging, &self.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.capture
                .context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(capture_error)?;
            let stride = desc.Width as usize * 4;
            let pitch = mapped.RowPitch as usize;
            let result = if mapped.pData.is_null() || pitch < stride {
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid mapped BGRA row pitch",
                ))
            } else {
                let mut data = vec![0; stride * desc.Height as usize];
                for (row, destination) in data.chunks_exact_mut(stride).enumerate() {
                    let source =
                        slice::from_raw_parts((mapped.pData as *const u8).add(row * pitch), stride);
                    destination.copy_from_slice(source);
                }
                Ok(BgraFrame {
                    width: desc.Width,
                    height: desc.Height,
                    stride,
                    data,
                })
            };
            self.capture.context.Unmap(staging, 0);
            result
        }
    }

    /// Release immediately and surface a DXGI release failure to the owner.
    pub fn finish(self) -> io::Result<()> {
        if self.repeated {
            return Ok(());
        }
        self.capture.release_frame()
    }
}

impl Drop for CapturedFrame<'_> {
    fn drop(&mut self) {
        if !self.repeated {
            let _ = self.capture.release_frame();
        }
    }
}

#[derive(Debug)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Vec<u8>,
}

fn utf16_name(value: &[u16]) -> String {
    let end = value
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(value.len());
    String::from_utf16_lossy(&value[..end])
}

/// Returns `true` when an I/O error returned by DXGI capture indicates a
/// Windows input-desktop switch (`DXGI_ERROR_ACCESS_LOST` / `E_ACCESSDENIED`).
pub fn is_desktop_switch_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::PermissionDenied
    )
}

fn capture_error(error: Error) -> io::Error {
    // Keep the HRESULT, unlike RustDesk's ErrorKind-only mapping, so access-loss
    // and unsupported environments can be independently diagnosed in run logs.
    let kind = match error.code() {
        DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_RESET => {
            io::ErrorKind::ConnectionReset
        }
        DXGI_ERROR_SESSION_DISCONNECTED => io::ErrorKind::ConnectionAborted,
        E_ACCESSDENIED => io::ErrorKind::PermissionDenied,
        DXGI_ERROR_WAIT_TIMEOUT => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(
        kind,
        format!(
            "desktop capture: {error} (HRESULT {:#010x})",
            error.code().0 as u32
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_wait_decouples_from_fps_but_respects_deadlines() {
        let ms = Duration::from_millis;
        for period in [8, 16, 33] {
            assert_eq!(change_wait(ms(period), ms(150), 2), ms(period));
            assert_eq!(change_wait(ms(period), ms(150), 3), ms(100));
            assert_eq!(change_wait(ms(period), ms(3), 255), ms(3));
            assert_eq!(change_wait(ms(period), ms(0), 0), ms(0));
        }
    }

    #[test]
    fn invalidation_discards_a_scan_without_retrying_on_the_frame_thread() {
        let revision = AtomicU64::new(4);
        let result = current_revision(&revision, || {
            revision.fetch_add(1, Ordering::Release);
            Ok("old")
        });
        assert_eq!(result.unwrap(), None);
        let fresh = current_revision(&revision, || Ok("new")).unwrap();
        assert_eq!(fresh, Some((5, "new")));
        let lost = current_revision::<()>(&revision, || {
            revision.fetch_add(1, Ordering::Release);
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(lost.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }
}
