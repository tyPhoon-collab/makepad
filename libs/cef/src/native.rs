use crate::{
    ffi, AudioCaptureConfig, AudioCaptureStats, AudioEvent, AudioFormat, AudioPacket, AuthRequest,
    BootstrapResult, CapturedFrame, CaptureTimestamp, ConsoleMessage, ContextMenuItem,
    ContextMenuRequest, CursorType, DownloadRequest, DownloadState,
    DownloadUpdate, DragPayload, Error, Evaluation, FileDialogMode, FileDialogRequest, Frame,
    JsDialogKind, JsDialogRequest, PopupRequest, Result, SitePermissionRequest, StartDragRequest,
    SITE_PERMISSION_CAMERA,
    SITE_PERMISSION_DESKTOP_CAPTURE, SITE_PERMISSION_GEOLOCATION, SITE_PERMISSION_MICROPHONE,
    SITE_PERMISSION_OTHER, TEXT_INPUT_MODE_NONE,
};

/// A diagnostic line on stderr that survives a closed pipe. A browser hosted
/// by the window manager keeps painting for a moment after its host has gone
/// and taken the pipe with it; `eprintln!` panics on that write ("failed
/// printing to stderr"), and the panic took the browser down with a crash
/// report on every quit of the desk.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

use libloading::Library;
#[cfg(target_os = "macos")]
use makepad_objc_sys::declare::ClassDecl;
#[cfg(target_os = "macos")]
use makepad_objc_sys::runtime::{self, Class, ObjcId, Object, Protocol, Sel, BOOL, NO, YES};
#[cfg(target_os = "macos")]
use makepad_objc_sys::{class, msg_send, sel, sel_impl};
use std::env;
use std::ffi::{c_char, c_void, CString};
use std::os::raw::c_int;
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(target_os = "macos")]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::ptr;
use std::slice;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(target_os = "macos")]
extern "C" {
    static NSRunLoopCommonModes: ObjcId;
    static NSAppearanceNameAqua: ObjcId;
    static NSAppearanceNameDarkAqua: ObjcId;
}

#[cfg(target_os = "macos")]
#[link(name = "Metal", kind = "framework")]
extern "C" {
    fn MTLCreateSystemDefaultDevice() -> ObjcId;
}

#[cfg(target_os = "macos")]
#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceLookup(id: u32) -> *mut c_void;
    fn IOSurfaceGetWidth(surface: *mut c_void) -> usize;
    fn IOSurfaceGetHeight(surface: *mut c_void) -> usize;
    fn IOSurfaceGetPixelFormat(surface: *mut c_void) -> u32;
    fn IOSurfaceLock(surface: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(surface: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(surface: *mut c_void) -> *mut c_void;
    fn IOSurfaceGetBytesPerRow(surface: *mut c_void) -> usize;
}

/// `kIOSurfaceLockReadOnly`.
#[cfg(target_os = "macos")]
const IOSURFACE_LOCK_READ_ONLY: u32 = 1;

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

// Metal constants (MTLPixelFormat / MTLTextureType / MTLStorageMode / MTLTextureUsage).
#[cfg(target_os = "macos")]
const MTL_PIXEL_FORMAT_BGRA8_UNORM: u64 = 80;
#[cfg(target_os = "macos")]
const MTL_TEXTURE_TYPE_2D: u64 = 2;
#[cfg(target_os = "macos")]
const MTL_STORAGE_MODE_SHARED: u64 = 0;
#[cfg(target_os = "macos")]
const MTL_STORAGE_MODE_PRIVATE: u64 = 2;
#[cfg(target_os = "macos")]
const MTL_TEXTURE_USAGE_SHADER_READ: u64 = 1;
#[cfg(target_os = "macos")]
const MTL_TEXTURE_USAGE_RENDER_TARGET: u64 = 4;
#[cfg(target_os = "macos")]
const MTL_LOAD_ACTION_LOAD: u64 = 1;
#[cfg(target_os = "macos")]
const MTL_STORE_ACTION_STORE: u64 = 1;
#[cfg(target_os = "macos")]
const MTL_BLEND_OPERATION_ADD: u64 = 0;
#[cfg(target_os = "macos")]
const MTL_BLEND_FACTOR_ONE: u64 = 1;
#[cfg(target_os = "macos")]
const MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA: u64 = 5;
#[cfg(target_os = "macos")]
const MTL_PRIMITIVE_TYPE_TRIANGLE_STRIP: u64 = 4;
#[cfg(target_os = "macos")]
const NS_UTF8_STRING_ENCODING: u64 = 4;

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MTLOrigin {
    x: u64,
    y: u64,
    z: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MTLSize {
    width: u64,
    height: u64,
    depth: u64,
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct MTLViewport {
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
    znear: f64,
    zfar: f64,
}

/// How a browser delivers its frames. `Accelerated` = CEF paints on the GPU
/// into a pooled IOSurface which we blit into a client-owned IOSurface on
/// every `on_accelerated_paint`; `Software` = the classic CPU BGRA buffer of
/// `on_paint`. `None` = nothing arrived yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderMode {
    None,
    Software,
    Accelerated,
}

/// Our own Metal device + command queue for the IOSurface -> IOSurface blit.
/// This is the system default device, i.e. the same GPU Makepad renders with;
/// both sides talk to the same IOSurface memory, so no cross-device transfer
/// is involved.
#[cfg(target_os = "macos")]
struct MetalBlit {
    device: usize,
    queue: usize,
    popup_pipeline: usize,
}

#[cfg(target_os = "macos")]
unsafe impl Send for MetalBlit {}
#[cfg(target_os = "macos")]
unsafe impl Sync for MetalBlit {}

#[cfg(target_os = "macos")]
impl MetalBlit {
    fn device(&self) -> ObjcId {
        self.device as ObjcId
    }

    fn queue(&self) -> ObjcId {
        self.queue as ObjcId
    }

    fn popup_pipeline(&self) -> ObjcId {
        self.popup_pipeline as ObjcId
    }
}

#[cfg(target_os = "macos")]
unsafe fn ns_string_from_str(s: &str) -> ObjcId {
    let alloc: ObjcId = msg_send![class!(NSString), alloc];
    msg_send![
        alloc,
        initWithBytes: s.as_ptr() as *const c_void
        length: s.len()
        encoding: NS_UTF8_STRING_ENCODING
    ]
}

#[cfg(target_os = "macos")]
unsafe fn create_popup_blend_pipeline(device: ObjcId) -> ObjcId {
    const SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct PopupUniforms {
    float4 uv_rect;
};
struct VsOut {
    float4 pos [[position]];
    float2 uv;
};
vertex VsOut popup_vs(uint vid [[vertex_id]], constant PopupUniforms& u [[buffer(0)]]) {
    float2 positions[4] = {
        float2(-1.0,  1.0),
        float2( 1.0,  1.0),
        float2(-1.0, -1.0),
        float2( 1.0, -1.0),
    };
    float2 uvs[4] = {
        float2(u.uv_rect.x, u.uv_rect.y),
        float2(u.uv_rect.z, u.uv_rect.y),
        float2(u.uv_rect.x, u.uv_rect.w),
        float2(u.uv_rect.z, u.uv_rect.w),
    };
    VsOut o;
    o.pos = float4(positions[vid], 0.0, 1.0);
    o.uv = uvs[vid];
    return o;
}
fragment float4 popup_fs(VsOut in [[stage_in]], texture2d<float> tex [[texture(0)]]) {
    constexpr sampler s(mag_filter::nearest, min_filter::nearest, address::clamp_to_edge);
    return tex.sample(s, in.uv);
}
"#;
    let src_str = ns_string_from_str(SOURCE);
    let mut error: ObjcId = ptr::null_mut();
    let library: ObjcId = msg_send![
        device,
        newLibraryWithSource: src_str
        options: ptr::null_mut::<Object>()
        error: &mut error
    ];
    let () = msg_send![src_str, release];
    if library.is_null() {
        say!("[makepad-cef] failed to compile Metal popup blend library");
        return ptr::null_mut();
    }

    let vs_name = ns_string_from_str("popup_vs");
    let fs_name = ns_string_from_str("popup_fs");
    let vs: ObjcId = msg_send![library, newFunctionWithName: vs_name];
    let fs: ObjcId = msg_send![library, newFunctionWithName: fs_name];
    let () = msg_send![vs_name, release];
    let () = msg_send![fs_name, release];
    let () = msg_send![library, release];
    if vs.is_null() || fs.is_null() {
        if !vs.is_null() {
            let () = msg_send![vs, release];
        }
        if !fs.is_null() {
            let () = msg_send![fs, release];
        }
        say!("[makepad-cef] failed to load Metal popup blend functions");
        return ptr::null_mut();
    }

    let desc: ObjcId = msg_send![class!(MTLRenderPipelineDescriptor), new];
    let () = msg_send![desc, setVertexFunction: vs];
    let () = msg_send![desc, setFragmentFunction: fs];
    let attachments: ObjcId = msg_send![desc, colorAttachments];
    let color0: ObjcId = msg_send![attachments, objectAtIndexedSubscript: 0u64];
    let () = msg_send![color0, setPixelFormat: MTL_PIXEL_FORMAT_BGRA8_UNORM];
    let () = msg_send![color0, setBlendingEnabled: YES];
    let () = msg_send![color0, setRgbBlendOperation: MTL_BLEND_OPERATION_ADD];
    let () = msg_send![color0, setAlphaBlendOperation: MTL_BLEND_OPERATION_ADD];
    let () = msg_send![color0, setSourceRGBBlendFactor: MTL_BLEND_FACTOR_ONE];
    let () = msg_send![color0, setSourceAlphaBlendFactor: MTL_BLEND_FACTOR_ONE];
    let () = msg_send![color0, setDestinationRGBBlendFactor: MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA];
    let () = msg_send![color0, setDestinationAlphaBlendFactor: MTL_BLEND_FACTOR_ONE_MINUS_SOURCE_ALPHA];

    let mut pipe_error: ObjcId = ptr::null_mut();
    let pipeline: ObjcId = msg_send![
        device,
        newRenderPipelineStateWithDescriptor: desc
        error: &mut pipe_error
    ];
    let () = msg_send![desc, release];
    let () = msg_send![vs, release];
    let () = msg_send![fs, release];
    if pipeline.is_null() {
        say!("[makepad-cef] failed to create Metal popup blend pipeline");
    }
    pipeline
}

#[cfg(target_os = "macos")]
fn metal_blit() -> Option<&'static MetalBlit> {
    static METAL: OnceLock<Option<MetalBlit>> = OnceLock::new();
    METAL
        .get_or_init(|| unsafe {
            let device = MTLCreateSystemDefaultDevice();
            if device.is_null() {
                return None;
            }
            let queue: ObjcId = msg_send![device, newCommandQueue];
            if queue.is_null() {
                return None;
            }
            let popup_pipeline = create_popup_blend_pipeline(device);
            Some(MetalBlit {
                device: device as usize,
                queue: queue as usize,
                popup_pipeline: popup_pipeline as usize,
            })
        })
        .as_ref()
}

/// Private GPU texture caching either the view or an active OSR popup while
/// a popup widget is visible.
#[cfg(target_os = "macos")]
struct MetalTextureCache {
    texture: usize,
    width: usize,
    height: usize,
}

#[cfg(target_os = "macos")]
unsafe impl Send for MetalTextureCache {}
#[cfg(target_os = "macos")]
unsafe impl Sync for MetalTextureCache {}

#[cfg(target_os = "macos")]
impl MetalTextureCache {
    fn texture(&self) -> ObjcId {
        self.texture as ObjcId
    }
}

#[cfg(target_os = "macos")]
impl Drop for MetalTextureCache {
    fn drop(&mut self) {
        unsafe {
            if self.texture != 0 {
                let () = msg_send![self.texture as ObjcId, release];
            }
        }
    }
}

#[cfg(target_os = "macos")]
unsafe fn create_metal_cache_texture(
    device: ObjcId,
    width: usize,
    height: usize,
) -> Option<MetalTextureCache> {
    let descriptor: ObjcId = msg_send![class!(MTLTextureDescriptor), new];
    if descriptor.is_null() {
        return None;
    }
    let () = msg_send![descriptor, setTextureType: MTL_TEXTURE_TYPE_2D];
    let () = msg_send![descriptor, setPixelFormat: MTL_PIXEL_FORMAT_BGRA8_UNORM];
    let () = msg_send![descriptor, setWidth: width as u64];
    let () = msg_send![descriptor, setHeight: height as u64];
    let () = msg_send![descriptor, setDepth: 1u64];
    let () = msg_send![descriptor, setMipmapLevelCount: 1u64];
    let () = msg_send![descriptor, setStorageMode: MTL_STORAGE_MODE_PRIVATE];
    let () = msg_send![descriptor, setUsage: MTL_TEXTURE_USAGE_SHADER_READ];
    let texture: ObjcId = msg_send![device, newTextureWithDescriptor: descriptor];
    let () = msg_send![descriptor, release];
    if texture.is_null() {
        return None;
    }
    Some(MetalTextureCache {
        texture: texture as usize,
        width,
        height,
    })
}

/// Wrap an IOSurface in a Metal texture on our blit device. Returns a +1
/// retained MTLTexture (caller releases).
#[cfg(target_os = "macos")]
unsafe fn metal_texture_for_iosurface(
    device: ObjcId,
    iosurface: *mut c_void,
    width: usize,
    height: usize,
    pixel_format: u64,
) -> ObjcId {
    let descriptor: ObjcId = msg_send![class!(MTLTextureDescriptor), new];
    if descriptor.is_null() {
        return ptr::null_mut();
    }
    let () = msg_send![descriptor, setTextureType: MTL_TEXTURE_TYPE_2D];
    let () = msg_send![descriptor, setPixelFormat: pixel_format];
    let () = msg_send![descriptor, setWidth: width as u64];
    let () = msg_send![descriptor, setHeight: height as u64];
    let () = msg_send![descriptor, setDepth: 1u64];
    let () = msg_send![descriptor, setMipmapLevelCount: 1u64];
    let () = msg_send![descriptor, setStorageMode: MTL_STORAGE_MODE_SHARED];
    let () = msg_send![
        descriptor,
        setUsage: (MTL_TEXTURE_USAGE_SHADER_READ | MTL_TEXTURE_USAGE_RENDER_TARGET)
    ];
    let texture: ObjcId = msg_send![
        device,
        newTextureWithDescriptor: descriptor
        iosurface: iosurface
        plane: 0u64
    ];
    let () = msg_send![descriptor, release];
    texture
}

/// The client-owned copy destination for accelerated paints: an IOSurface
/// created by the HAL and exported through `TextureShare` that
/// we keep retained, plus a Metal view of it on our blit device.
#[cfg(target_os = "macos")]
struct AccelTarget {
    iosurface: usize,
    texture: usize,
    width: usize,
    height: usize,
}

#[cfg(target_os = "macos")]
unsafe impl Send for AccelTarget {}

#[cfg(target_os = "macos")]
impl Drop for AccelTarget {
    fn drop(&mut self) {
        unsafe {
            if self.texture != 0 {
                let () = msg_send![self.texture as ObjcId, release];
            }
            if self.iosurface != 0 {
                CFRelease(self.iosurface as *const c_void);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct AccelStats {
    frames: u64,
    last_width: usize,
    last_height: usize,
    last_format: c_int,
    last_blit_micros: u64,
    total_blit_micros: u64,
    dropped_no_target: u64,
    /// Blits into the target that is registered *right now*, reset to 0 the
    /// moment a different IOSurface is registered. The embedder needs this to
    /// know when a freshly handed-over surface holds a page frame: until it
    /// does, the surface is blank and must not be shown.
    target_frames: u64,
    /// The region of the target the last blit actually filled — `min(paint,
    /// target)`. A target bigger than the page (the embedder over-allocates so
    /// a resize does not need a new surface every step) only holds pixels in
    /// this sub-rect; everything outside it is stale or never written.
    last_copy_width: usize,
    last_copy_height: usize,
}

/// The API version handed to `cef_api_hash`: the ABI layout the structs in
/// `ffi.rs` were written for (the 138 distribution's last). A newer libcef
/// (144, 151, …) keeps serving this layout when asked for it, so one set of
/// structs works across dists; asking for a dist's own newest version would
/// misalign `cef_browser_settings_t` (144 inserts `databases`).
use crate::subprocess::CEF_API_VERSION;
#[cfg(target_os = "macos")]
const HELPER_APP_SUFFIXES: [(&str, &str); 4] = [
    ("", ""),
    (" (GPU)", ".gpu"),
    (" (Plugin)", ".plugin"),
    (" (Renderer)", ".renderer"),
];
#[cfg(target_os = "macos")]
const PKGINFO_CONTENTS: &str = "APPL????";
#[cfg(target_os = "macos")]
const RTLD_FIRST: c_int = 0x100;
#[cfg(target_os = "macos")]
const EXTERNAL_PUMP_TIMER_PLACEHOLDER: i64 = i32::MAX as i64;
#[cfg(target_os = "macos")]
const EXTERNAL_PUMP_MAX_DELAY_MS: i64 = 1000 / 30;
#[cfg(target_os = "macos")]
const MOCK_KEYCHAIN_SWITCH: &str = "use-mock-keychain";
/// Set by measurement (see `use_angle_backend`): `metal` is the lowest-CPU
/// backend that delivers IOSurfaces; `Some("gl")` was the pre-accelerated
/// choice; `None` = Chromium's own default.
#[cfg(target_os = "macos")]
const DEFAULT_USE_ANGLE: Option<&str> = Some("metal");
/// Chromium's own default (ANGLE over D3D11) on Windows.
#[cfg(windows)]
const DEFAULT_USE_ANGLE: Option<&str> = None;
/// Windowless Linux also runs without an X or Wayland display. ANGLE's GL
/// default requires an X display even with the headless Ozone platform.
#[cfg(target_os = "linux")]
const DEFAULT_USE_ANGLE: Option<&str> = Some("vulkan");
const FAVICON_MAX_SIZE: u32 = 64;

struct CefApi {
    cef_api_hash: unsafe extern "C" fn(version: c_int, entry: c_int) -> *const c_char,
    cef_execute_process: unsafe extern "C" fn(
        args: *const ffi::cef_main_args_t,
        application: *mut ffi::cef_app_t,
        windows_sandbox_info: *mut c_void,
    ) -> c_int,
    cef_initialize: unsafe extern "C" fn(
        args: *const ffi::cef_main_args_t,
        settings: *const ffi::cef_settings_t,
        application: *mut ffi::cef_app_t,
        windows_sandbox_info: *mut c_void,
    ) -> c_int,
    cef_get_exit_code: unsafe extern "C" fn() -> c_int,
    cef_shutdown: unsafe extern "C" fn(),
    cef_do_message_loop_work: unsafe extern "C" fn(),
    cef_cookie_manager_get_global_manager: unsafe extern "C" fn(
        callback: *mut ffi::cef_completion_callback_t,
    ) -> *mut ffi::cef_cookie_manager_t,
    cef_browser_host_create_browser_sync: unsafe extern "C" fn(
        window_info: *const ffi::cef_window_info_t,
        client: *mut ffi::cef_client_t,
        url: *const ffi::cef_string_t,
        settings: *const ffi::cef_browser_settings_t,
        extra_info: *mut ffi::cef_dictionary_value_t,
        request_context: *mut ffi::cef_request_context_t,
    ) -> *mut ffi::cef_browser_t,
    cef_string_utf8_to_utf16: unsafe extern "C" fn(
        src: *const c_char,
        src_len: usize,
        output: *mut ffi::cef_string_t,
    ) -> c_int,
    cef_string_utf16_clear: unsafe extern "C" fn(str_: *mut ffi::cef_string_t),
    cef_string_userfree_free: unsafe extern "C" fn(str_: ffi::cef_string_userfree_t),
    cef_string_list_size: unsafe extern "C" fn(list: ffi::cef_string_list_t) -> usize,
    cef_string_list_value: unsafe extern "C" fn(
        list: ffi::cef_string_list_t,
        index: usize,
        value: *mut ffi::cef_string_t,
    ) -> c_int,
    cef_string_list_alloc: unsafe extern "C" fn() -> ffi::cef_string_list_t,
    cef_string_list_append:
        unsafe extern "C" fn(list: ffi::cef_string_list_t, value: *const ffi::cef_string_t),
    cef_string_list_free: unsafe extern "C" fn(list: ffi::cef_string_list_t),
    cef_dictionary_value_create: unsafe extern "C" fn() -> *mut ffi::cef_dictionary_value_t,
    cef_drag_data_create: unsafe extern "C" fn() -> *mut ffi::cef_drag_data_t,
}

#[cfg(target_os = "macos")]
struct RuntimePaths {
    framework_bin: PathBuf,
    framework_dir: PathBuf,
    _resources_dir: PathBuf,
}

/// The binary distribution as laid out on Windows: `Release/libcef.dll` with
/// its sibling DLLs (the module dir), `Resources/` with the pak files,
/// `icudtl.dat` and `locales/`.
#[cfg(any(windows, target_os = "linux"))]
struct RuntimePaths {
    libcef: PathBuf,
    module_dir: PathBuf,
    resources_dir: PathBuf,
}

struct Runtime {
    _library: Library,
    api: CefApi,
    _paths: RuntimePaths,
    state: Mutex<RuntimeState>,
    /// Browsers created and not yet gone: counted up when one is made and
    /// down when CEF says it has closed, which is what `shutdown` waits for.
    live_browsers: AtomicUsize,
    #[cfg(target_os = "macos")]
    browsers: Mutex<Vec<std::sync::Weak<AtomicUsize>>>,
}

#[derive(Default)]
struct RuntimeState {
    initialized: bool,
    shutting_down: bool,
    app: usize,
    #[cfg(target_os = "macos")]
    main_loop: Option<makepad_hal::MainLoopGuard>,
    #[cfg(target_os = "macos")]
    shutdown_flush: Option<Arc<AtomicBool>>,
}

#[cfg(target_os = "macos")]
struct SyntheticAppBundle {
    bundle_dir: PathBuf,
    framework_dir: PathBuf,
    helper_executable: PathBuf,
    log_file: PathBuf,
}

#[cfg(unix)]
struct MainArgsStorage {
    _args: Vec<CString>,
    _ptrs: Vec<*mut c_char>,
    main_args: ffi::cef_main_args_t,
}

/// Windows CEF takes the module handle and reads `GetCommandLineW` itself;
/// the switches unix passes in argv go in through
/// `app_on_before_command_line_processing`.
#[cfg(windows)]
struct MainArgsStorage {
    main_args: ffi::cef_main_args_t,
}

struct CefString {
    value: ffi::cef_string_t,
    clear: unsafe extern "C" fn(*mut ffi::cef_string_t),
}

struct CaptureClock(Instant);

impl Default for CaptureClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

#[derive(Default)]
struct SharedBrowserState {
    view: Mutex<ViewState>,
    frame: Mutex<Option<CapturedFrame>>,
    capture_clock: CaptureClock,
    navigation_epoch: AtomicU64,
    editable_focus: AtomicBool,
    /// Accelerated paint: the copy destination and the frame statistics.
    #[cfg(target_os = "macos")]
    accel_target: Mutex<Option<Arc<AccelTarget>>>,
    /// An external sink of accelerated frames; it replaces `accel_target`.
    frame_sink: Mutex<Option<Arc<dyn crate::FrameSink>>>,
    /// The sink's slot textures wrapped for the blit, by handle.
    #[cfg(target_os = "macos")]
    sink_targets: Mutex<Vec<(u64, Arc<AccelTarget>)>>,
    accel: Mutex<AccelStats>,
    accel_frames: AtomicU64,
    software_frames: AtomicU64,
    /// Active OSR popup widget state (`<select>`, date/color pickers, etc.).
    popup: Mutex<PopupState>,
    /// Navigation state mirrored from the display/load handlers. `nav_gen`
    /// bumps on every change so the embedder can poll cheaply.
    nav: Mutex<NavState>,
    nav_gen: AtomicU64,
    /// `window.open` / target=_blank / middle-click requests, cancelled as native
    /// popups and handed to the embedder to open as tabs.
    popup_requests: Mutex<Vec<PopupRequest>>,
    /// URLs intercepted for the host OS (such as `mailto:` or `tel:`).
    external_url_requests: Mutex<Vec<String>>,
    /// Live popup browsers created with `window.opener` preserved.
    popup_browsers: Mutex<Vec<Browser>>,
    /// Parent state when this state belongs to a pending OSR popup browser.
    popup_parent: Mutex<Option<(Arc<SharedBrowserState>, bool)>>,
    /// Template for `document_start` script injected into child popups.
    popup_document_script: Mutex<Option<String>>,
    /// Concrete `document_start` script and token assigned to this popup browser.
    popup_token: Mutex<Option<String>>,
    adopted_document_script: Mutex<Option<String>>,
    accelerated: AtomicBool,
    closed: AtomicBool,
    error: Mutex<Option<String>>,
    next_dialog_id: AtomicU64,
    file_dialog_requests: Mutex<Vec<FileDialogRequest>>,
    pending_file_dialogs: Mutex<HashMap<u64, usize>>,
    context_menu_requests: Mutex<Vec<ContextMenuRequest>>,
    pending_context_menus: Mutex<HashMap<u64, PendingContextMenu>>,
    clipboard_writes: Mutex<Vec<String>>,
    download_requests: Mutex<Vec<DownloadRequest>>,
    pending_downloads: Mutex<HashMap<u32, usize>>,
    download_updates: Mutex<Vec<DownloadUpdate>>,
    reported_download_states: Mutex<HashMap<u32, (DownloadState, i32)>>,
    js_dialog_requests: Mutex<Vec<JsDialogRequest>>,
    pending_js_dialogs: Mutex<HashMap<u64, usize>>,
    auth_requests: Mutex<Vec<AuthRequest>>,
    pending_auth_requests: Mutex<HashMap<u64, usize>>,
    permission_requests: Mutex<Vec<SitePermissionRequest>>,
    pending_permissions: Mutex<HashMap<u64, PendingPermission>>,
    /// The latest decoded favicon bitmap (BGRA, premultiplied).
    favicon: Mutex<Option<Frame>>,
    favicon_url: Mutex<String>,
    /// Audio capture, absent until the embedder asks for it: a browser that
    /// never does hands CEF no audio handler at all.
    audio: OnceLock<AudioTap>,
    /// What the page wrote to its console, newest last, until the embedder
    /// takes it; bounded, so a page that logs in a loop costs a few
    /// kilobytes and nothing else.
    console: Mutex<std::collections::VecDeque<ConsoleMessage>>,
    /// Evaluations handed out so far: each one's answer comes back through
    /// the console under its own number.
    evaluations: AtomicU64,
    /// The page's current text selection, as Chromium last reported it
    /// (`OnTextSelectionChanged`): what a copy or cut puts on the
    /// embedder's clipboard. Written and read on the thread that pumps CEF.
    selection: Mutex<String>,
    ime_caret: Mutex<Option<(i32, i32, i32, i32)>>,
    cursor_type: AtomicI32,
    tooltip: Mutex<String>,
    start_drag_requests: Mutex<Vec<StartDragRequest>>,
    drag_cursor_op: AtomicU32,
    source_drag_data: Mutex<Option<CefDragDataPtr>>,
}

struct CefDragDataPtr(*mut ffi::cef_drag_data_t);

unsafe impl Send for CefDragDataPtr {}

impl Drop for CefDragDataPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { release_param(self.0) };
        }
    }
}

static REMOTE_DEBUGGING_PORT: AtomicU16 = AtomicU16::new(0);

pub fn remote_debugging_port() -> Option<u16> {
    let port = REMOTE_DEBUGGING_PORT.load(Ordering::Relaxed);
    (port != 0).then_some(port)
}

/// Packets the queue to the embedder holds before the capture thread drops
/// one: about ten seconds at the default packet size, so a UI thread stalled
/// behind a dialog loses nothing.
const AUDIO_QUEUE_PACKETS: usize = 512;
/// Packet buffers made up front. The embedder hands each one back as it
/// drains, so in a steady state the capture thread never allocates.
const AUDIO_POOL_PACKETS: usize = 64;

/// The half of a browser's audio capture that CEF's threads touch.
///
/// Chromium's capture thread must never wait on the embedder, so nothing here
/// is a lock the embedder can hold: packets and stream changes go out through
/// a bounded `try_send`, buffers come back through a `try_recv`, and the rest
/// is atomics. `capture` is a mutex only to make the type `Sync`; it is taken
/// with `try_lock`, by capture callbacks alone.
struct AudioTap {
    enabled: AtomicBool,
    want_sample_rate: AtomicU32,
    want_channels: AtomicU32,
    want_frames_per_buffer: AtomicU32,
    events: SyncSender<AudioEvent>,
    capture: Mutex<AudioCaptureSide>,
    /// The stream now running, for an embedder that lost a `Started` or a
    /// `Stopped` to a full queue.
    streaming: AtomicBool,
    epoch: AtomicU32,
    navigation_epoch: AtomicU64,
    sample_rate: AtomicU32,
    channels: AtomicU32,
    channel_layout: AtomicU32,
    frames_per_buffer: AtomicU32,
    packets: AtomicU64,
    dropped_packets: AtomicU64,
    dropped_frames: AtomicU64,
    pool_misses: AtomicU64,
}

struct AudioCaptureSide {
    spare: Receiver<Vec<f32>>,
    /// The buffer of a packet the queue refused, kept for the next one.
    held: Option<Vec<f32>>,
}

/// The embedder's half: owned by the [`Browser`], on the thread that pumps.
struct AudioDrain {
    events: Receiver<AudioEvent>,
    recycle: SyncSender<Vec<f32>>,
    /// The stream the embedder has been told about.
    streaming: bool,
    epoch: u32,
    /// Events made up to cover a lost `Started`/`Stopped`, and the packet
    /// that revealed the loss, in the order the embedder must see them.
    pending: VecDeque<AudioEvent>,
}

impl AudioDrain {
    /// A stream the embedder has not heard of: the one before it ends first,
    /// if its `Stopped` never arrived.
    fn begin(&mut self, format: AudioFormat) {
        if self.streaming {
            self.pending.push_back(AudioEvent::Stopped);
        }
        self.streaming = true;
        self.epoch = format.epoch;
        self.pending.push_back(AudioEvent::Started(format));
    }
}

impl AudioTap {
    fn format(&self) -> AudioFormat {
        AudioFormat {
            epoch: self.epoch.load(Ordering::Acquire),
            sample_rate: self.sample_rate.load(Ordering::Acquire),
            channels: self.channels.load(Ordering::Acquire),
            channel_layout: self.channel_layout.load(Ordering::Acquire) as i32,
            frames_per_buffer: self.frames_per_buffer.load(Ordering::Acquire),
        }
    }

    fn set_config(&self, config: AudioCaptureConfig) {
        self.want_sample_rate
            .store(config.sample_rate.clamp(8_000, 192_000), Ordering::Release);
        self.want_channels
            .store(if config.channels == 1 { 1 } else { 2 }, Ordering::Release);
        self.want_frames_per_buffer
            .store(config.frames_per_buffer.clamp(128, 8_192), Ordering::Release);
    }
}

#[derive(Default, Clone, Debug)]
struct NavState {
    title: String,
    url: String,
    loading: bool,
    loading_progress: f64,
    can_go_back: bool,
    can_go_forward: bool,
}

#[derive(Clone, Copy)]
struct ViewState {
    width: usize,
    height: usize,
    scale_factor: f32,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            width: 1,
            height: 1,
            scale_factor: 1.0,
        }
    }
}

#[repr(C)]
struct RenderHandler {
    cef_render_handler: ffi::cef_render_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct ClientHandler {
    cef_client: ffi::cef_client_t,
    ref_count: AtomicUsize,
    render_handler: *mut RenderHandler,
    display_handler: *mut DisplayHandler,
    load_handler: *mut LoadHandler,
    life_span_handler: *mut LifeSpanHandler,
    request_handler: *mut RequestHandler,
    context_menu_handler: *mut ContextMenuHandler,
    dialog_handler: *mut DialogHandler,
    download_handler: *mut DownloadHandler,
    drag_handler: *mut DragHandler,
    jsdialog_handler: *mut JsDialogHandler,
    permission_handler: *mut PermissionHandler,
    audio_handler: *mut AudioHandler,
}

enum PendingPermission {
    Media { callback: usize, requested: u32 },
    Prompt { callback: usize, prompt_id: u64 },
}

#[repr(C)]
struct PermissionHandler {
    cef_permission_handler: ffi::cef_permission_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct JsDialogHandler {
    cef_jsdialog_handler: ffi::cef_jsdialog_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

enum ContextMenuAction {
    OpenUrl(String),
    CopyText(String),
    DownloadUrl(String),
}

struct PendingContextMenu {
    callback: usize,
    actions: HashMap<i32, ContextMenuAction>,
}

#[repr(C)]
struct ContextMenuHandler {
    cef_context_menu_handler: ffi::cef_context_menu_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct DialogHandler {
    cef_dialog_handler: ffi::cef_dialog_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct DownloadHandler {
    cef_download_handler: ffi::cef_download_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct RequestHandler {
    cef_request_handler: ffi::cef_request_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct AudioHandler {
    cef_audio_handler: ffi::cef_audio_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct DisplayHandler {
    cef_display_handler: ffi::cef_display_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct DragHandler {
    cef_drag_handler: ffi::cef_drag_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct LoadHandler {
    cef_load_handler: ffi::cef_load_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
struct LifeSpanHandler {
    cef_life_span_handler: ffi::cef_life_span_handler_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

#[repr(C)]
/// Told once when something CEF was asked to do is done. Holds a flag the
/// asker polls while turning the loop; the object lives as long as CEF
/// holds a reference to it.
#[repr(C)]
struct CompletionCallback {
    cef_callback: ffi::cef_completion_callback_t,
    ref_count: AtomicUsize,
    done: Arc<AtomicBool>,
}

/// `#[repr(C)]` like every handler CEF is handed: CEF gets a pointer to
/// the first field and hands it back as the whole struct.
#[repr(C)]
struct DownloadImageCallback {
    cef_callback: ffi::cef_download_image_callback_t,
    ref_count: AtomicUsize,
    state: Arc<SharedBrowserState>,
}

const TARGET_INFO_MESSAGE_ID: c_int = c_int::MAX;

#[repr(C)]
struct TargetInfoObserver {
    cef_observer: ffi::cef_dev_tools_message_observer_t,
    ref_count: AtomicUsize,
    message_id: c_int,
    reply: SyncSender<Result<String>>,
}

/// A pending page-scoped DevTools request.
pub struct DevToolsTargetRequest {
    reply: Receiver<Result<String>>,
    registration: Arc<AtomicUsize>,
    started: Instant,
}

impl DevToolsTargetRequest {
    pub fn poll(&self) -> Option<Result<String>> {
        match self.reply.try_recv() {
            Ok(reply) => Some(reply),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err(Error::new("CEF DevTools request ended without a response")))
            }
            Err(_) if self.started.elapsed().as_secs() >= 3 => {
                Some(Err(Error::new("CEF DevTools request timed out")))
            }
            Err(_) => None,
        }
    }
}

impl Drop for DevToolsTargetRequest {
    fn drop(&mut self) {
        let registration = self.registration.clone();
        let _ = on_cef_thread(move || unsafe {
            let registration = registration.swap(0, Ordering::AcqRel) as *mut ffi::cef_base_ref_counted_t;
            if !registration.is_null() {
                release_ref_counted(registration);
            }
        });
    }
}

unsafe extern "system" fn target_info_result(
    self_: *mut ffi::cef_dev_tools_message_observer_t,
    browser: *mut ffi::cef_browser_t,
    message_id: c_int,
    success: c_int,
    result: *const c_void,
    result_size: usize,
) {
    release_param(browser);
    let observer = &*self_.cast::<TargetInfoObserver>();
    if message_id != observer.message_id {
        return;
    }
    let result = if result.is_null() {
        Err(Error::new("CEF returned no DevTools response"))
    } else {
        let json = String::from_utf8_lossy(slice::from_raw_parts(result.cast(), result_size));
        if success != 0 {
            Ok(json.into_owned())
        } else {
            Err(Error::new(format!("CEF DevTools request failed: {json}")))
        }
    };
    let _ = observer.reply.try_send(result);
}

/// The `cef_base_ref_counted_t` vtable for a `#[repr(C)]` handler whose first
/// field is the CEF struct. `$drop_hook` runs right before the box is freed.
macro_rules! impl_ref_counted {
    ($ty:ident, $add_ref:ident, $release:ident, $has_one:ident, $has_at_least_one:ident, $drop_hook:expr) => {
        unsafe extern "system" fn $add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
            let this = self_ as *mut $ty;
            (*this).ref_count.fetch_add(1, Ordering::Relaxed);
        }

        unsafe extern "system" fn $release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
            let this = self_ as *mut $ty;
            if (*this).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
                let hook: unsafe fn(*mut $ty) = $drop_hook;
                hook(this);
                drop(Box::from_raw(this));
                1
            } else {
                0
            }
        }

        unsafe extern "system" fn $has_one(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
            let this = self_ as *mut $ty;
            ((*this).ref_count.load(Ordering::Acquire) == 1) as c_int
        }

        unsafe extern "system" fn $has_at_least_one(
            self_: *mut ffi::cef_base_ref_counted_t,
        ) -> c_int {
            let this = self_ as *mut $ty;
            ((*this).ref_count.load(Ordering::Acquire) >= 1) as c_int
        }
    };
}

unsafe fn no_drop_hook<T>(_this: *mut T) {}

impl_ref_counted!(
    CompletionCallback,
    completion_add_ref,
    completion_release,
    completion_has_one_ref,
    completion_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    TargetInfoObserver,
    target_info_add_ref,
    target_info_release,
    target_info_has_one_ref,
    target_info_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    DisplayHandler,
    display_add_ref,
    display_release,
    display_has_one_ref,
    display_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    DragHandler,
    drag_add_ref,
    drag_release,
    drag_has_one_ref,
    drag_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    LoadHandler,
    load_add_ref,
    load_release,
    load_has_one_ref,
    load_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    LifeSpanHandler,
    life_span_add_ref,
    life_span_release,
    life_span_has_one_ref,
    life_span_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    AudioHandler,
    audio_add_ref,
    audio_release,
    audio_has_one_ref,
    audio_has_at_least_one_ref,
    no_drop_hook
);
impl_ref_counted!(
    DownloadImageCallback,
    download_image_add_ref,
    download_image_release,
    download_image_has_one_ref,
    download_image_has_at_least_one_ref,
    no_drop_hook
);

/// Copy a CEF UTF-16 string into a Rust `String`.
unsafe fn cef_string_to_string(value: *const ffi::cef_string_t) -> String {
    if value.is_null() {
        return String::new();
    }
    let value = &*value;
    if value.str_.is_null() || value.length == 0 {
        return String::new();
    }
    String::from_utf16_lossy(slice::from_raw_parts(value.str_, value.length))
}

/// Hand a handler pointer back to CEF with an extra reference, the way every
/// `get_*_handler` accessor must.
unsafe fn add_ref_and_return<T>(handler: *mut T) -> *mut T {
    if handler.is_null() {
        return ptr::null_mut();
    }
    let base = handler as *mut ffi::cef_base_ref_counted_t;
    if let Some(add_ref) = (*base).add_ref {
        add_ref(base);
    }
    handler
}

#[repr(C)]
struct BrowserProcessHandler {
    cef_browser_process_handler: ffi::cef_browser_process_handler_t,
    ref_count: AtomicUsize,
}

#[repr(C)]
struct AppHandler {
    cef_app: ffi::cef_app_t,
    ref_count: AtomicUsize,
    browser_process_handler: *mut BrowserProcessHandler,
}

#[cfg(target_os = "macos")]
struct ExternalPump {
    handler: usize,
    timer: Mutex<usize>,
    is_active: AtomicBool,
    reentrancy_detected: AtomicBool,
}

/// How a browser is made, beyond its address and size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserOptions {
    /// Deliver every frame as a CPU buffer through [`Browser::take_frame`]
    /// even where GPU paint is available: for an embedder that reads the
    /// pixels (records them, delays them, sends them on) rather than
    /// showing the page as it is painted. Off, the browser paints the way
    /// [`accelerated_paint_requested`] says.
    pub software_frames: bool,
}

struct VisualPinch {
    center: [f64; 2],
    axis: usize,
    radius: f64,
    max_radius: f64,
    started: bool,
}

pub struct Browser {
    /// CEF owns this reference on its UI thread; the app only queues work naming it.
    browser: Arc<AtomicUsize>,
    error: Arc<Mutex<Option<String>>>,
    state: Arc<SharedBrowserState>,
    width: usize,
    height: usize,
    scale_factor: f32,
    page_zoom: f64,
    visual_pinch: Option<VisualPinch>,
    accelerated: bool,
    hidden: bool,
    audio: Option<AudioDrain>,
}

impl VisualPinch {
    const RELEASED: ffi::cef_touch_event_type_t = 0;
    const PRESSED: ffi::cef_touch_event_type_t = 1;
    const MOVED: ffi::cef_touch_event_type_t = 2;

    fn events(&self, type_: ffi::cef_touch_event_type_t) -> [ffi::cef_touch_event_t; 2] {
        [-1.0, 1.0].map(|sign| {
            let mut point = self.center;
            point[self.axis] += sign * self.radius;
            ffi::cef_touch_event_t {
                id: i32::from(sign > 0.0),
                x: point[0] as f32,
                y: point[1] as f32,
                pressure: 1.0,
                type_,
                ..Default::default()
            }
        })
    }
}

/// A snapshot of the accelerated-paint statistics for reporting.
#[derive(Clone, Copy, Debug, Default)]
pub struct AcceleratedStats {
    pub frames: u64,
    pub last_width: usize,
    pub last_height: usize,
    /// `1` = BGRA_8888, `0` = RGBA_8888 (cef_color_type_t).
    pub last_format: i32,
    pub last_blit_micros: u64,
    pub total_blit_micros: u64,
    pub dropped_no_target: u64,
    /// Blits into the currently registered target since it was registered.
    /// `0` means the surface handed to `set_accelerated_target` is still
    /// blank — show the previous one until this turns non-zero.
    pub target_frames: u64,
    /// The sub-rect of the target the last blit filled (`min(paint, target)`);
    /// the region outside it holds no page pixels. Sample only this part.
    pub last_copy_width: usize,
    pub last_copy_height: usize,
}

unsafe fn load_symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T> {
    let symbol = library.get::<T>(name).map_err(|err| {
        Error::new(format!(
            "failed to load {}: {err}",
            String::from_utf8_lossy(name)
        ))
    })?;
    Ok(*symbol)
}

#[cfg(target_os = "macos")]
fn framework_dir_for_bundle_executable(executable: &Path) -> Option<PathBuf> {
    let macos_dir = executable.parent()?;
    let contents_dir = macos_dir.parent()?;
    let bundle_dir = contents_dir.parent()?;
    if macos_dir.file_name().and_then(|value| value.to_str()) != Some("MacOS")
        || contents_dir.file_name().and_then(|value| value.to_str()) != Some("Contents")
        || bundle_dir.extension().and_then(|value| value.to_str()) != Some("app")
    {
        return None;
    }

    let bundle_parent = bundle_dir.parent()?;
    if bundle_parent.file_name().and_then(|value| value.to_str()) == Some("Frameworks") {
        Some(bundle_parent.join("Chromium Embedded Framework.framework"))
    } else {
        Some(
            contents_dir
                .join("Frameworks")
                .join("Chromium Embedded Framework.framework"),
        )
    }
}

#[cfg(target_os = "macos")]
fn distribution_runtime_paths() -> Result<RuntimePaths> {
    let framework_dir = match env::var_os("MAKEPAD_CEF_FRAMEWORK_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => crate::distribution::find().map_err(Error::new)?
            .join("Release/Chromium Embedded Framework.framework"),
    };
    let framework_bin = env::var_os("MAKEPAD_CEF_FRAMEWORK_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| framework_dir.join("Chromium Embedded Framework"));
    let resources_dir = env::var_os("MAKEPAD_CEF_RESOURCES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| framework_dir.join("Resources"));
    Ok(RuntimePaths {
        framework_bin,
        framework_dir,
        _resources_dir: resources_dir,
    })
}

#[cfg(target_os = "macos")]
fn runtime_paths() -> Result<RuntimePaths> {
    if let Ok(current_executable) = env::current_exe() {
        if let Some(framework_dir) = framework_dir_for_bundle_executable(&current_executable) {
            let framework_bin = framework_dir.join("Chromium Embedded Framework");
            let resources_dir = framework_dir.join("Resources");
            if framework_bin.exists() && resources_dir.exists() {
                return Ok(RuntimePaths {
                    framework_bin,
                    framework_dir,
                    _resources_dir: resources_dir,
                });
            }
        }
    }

    distribution_runtime_paths()
}

#[cfg(any(windows, target_os = "linux"))]
fn runtime_paths() -> Result<RuntimePaths> {
    let dist_dir = crate::distribution::find().map_err(Error::new)?;
    let module_dir = dist_dir.join("Release");
    Ok(RuntimePaths {
        libcef: module_dir.join(if cfg!(windows) { "libcef.dll" } else { "libcef.so" }),
        resources_dir: dist_dir.join("Resources"),
        module_dir,
    })
}

/// The Windows distribution keeps `Resources/` (icudtl.dat, the pak files,
/// locales/) apart from `Release/` (libcef.dll), but libcef looks for them
/// next to itself — icudtl.dat with no override at all ("Invalid file
/// descriptor to ICU data received" and a breakpoint otherwise). Link the
/// resources into the DLL's directory once, so the untouched download is a
/// working layout.
#[cfg(any(windows, target_os = "linux"))]
fn ensure_flat_layout(paths: &RuntimePaths) -> Result<()> {
    link_tree(&paths.resources_dir, &paths.module_dir)
}

/// Every file under `source` appears under `target` (same relative path):
/// a hard link when the volume allows it, a copy otherwise; files already
/// there are left alone, so a second call is a cheap walk.
#[cfg_attr(not(windows), allow(dead_code))]
fn link_tree(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", target.display())))?;
    let entries = std::fs::read_dir(source)
        .map_err(|err| Error::new(format!("failed to read {}: {err}", source.display())))?;
    for entry in entries {
        let entry = entry
            .map_err(|err| Error::new(format!("failed to read {}: {err}", source.display())))?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        if from.is_dir() {
            link_tree(&from, &to)?;
            continue;
        }
        if to.exists() {
            continue;
        }
        if std::fs::hard_link(&from, &to).is_err() {
            std::fs::copy(&from, &to).map_err(|err| {
                Error::new(format!(
                    "failed to place {} at {}: {err}",
                    from.display(),
                    to.display()
                ))
            })?;
        }
    }
    Ok(())
}

static RUNTIME: OnceLock<Result<Runtime>> = OnceLock::new();

fn runtime() -> Result<&'static Runtime> {
    let runtime_result = RUNTIME.get_or_init(|| {
        let paths = runtime_paths()?;
        #[cfg(any(windows, target_os = "linux"))]
        ensure_flat_layout(&paths)?;
        // the library CEF's subprocesses load: a program running on the makepad loader (Relax)
        // is the loader's process, and the loader runs `cef_execute_process` from this library
        // when CEF starts it with `--type=..` (Linux, Windows; macOS starts its helper bundle)
        #[cfg(any(windows, target_os = "linux"))]
        env::set_var("MAKEPAD_CEF_LIBRARY", &paths.libcef);
        // loading the framework installs Chromium's malloc shim (a library constructor): threads
        // that allocate on their own are parked across it (makepad-alloc-epoch)
        #[cfg(target_os = "macos")]
        makepad_alloc_epoch::before_allocator_swap();
        #[cfg(target_os = "macos")]
        let library = unsafe {
            libloading::os::unix::Library::open(
                Some(&paths.framework_bin),
                libloading::os::unix::RTLD_LAZY | libloading::os::unix::RTLD_LOCAL | RTLD_FIRST,
            )
            .map(Library::from)
        };
        #[cfg(target_os = "macos")]
        makepad_alloc_epoch::after_allocator_swap();
        #[cfg(target_os = "macos")]
        let library = library
        .map_err(|err| {
            Error::new(format!(
                "failed to load {}: {err}",
                paths.framework_bin.display()
            ))
        })?;
        // libcef.dll imports chrome_elf.dll and friends from its own
        // directory, which is not the executable's: search the DLL's
        // directory as well as the defaults.
        #[cfg(windows)]
        let library = unsafe {
            libloading::os::windows::Library::load_with_flags(
                &paths.libcef,
                libloading::os::windows::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                    | libloading::os::windows::LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
            .map(Library::from)
        }
        .map_err(|err| Error::new(format!("failed to load {}: {err}", paths.libcef.display())))?;
        #[cfg(target_os = "linux")]
        let library = unsafe {
            libloading::os::unix::Library::open(
                Some(&paths.libcef), libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_LOCAL,
            ).map(Library::from)
        }.map_err(|err| Error::new(format!("failed to load {}: {err}", paths.libcef.display())))?;
        // libcef's memory dump CHECKs glibc's int-field mallinfo: see malloc_compat.rs
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        crate::malloc_compat::install();
        let api = unsafe {
            CefApi {
                cef_api_hash: load_symbol(&library, b"cef_api_hash\0")?,
                cef_execute_process: load_symbol(&library, b"cef_execute_process\0")?,
                cef_initialize: load_symbol(&library, b"cef_initialize\0")?,
                cef_get_exit_code: load_symbol(&library, b"cef_get_exit_code\0")?,
                cef_shutdown: load_symbol(&library, b"cef_shutdown\0")?,
                cef_do_message_loop_work: load_symbol(&library, b"cef_do_message_loop_work\0")?,
                cef_cookie_manager_get_global_manager: load_symbol(
                    &library,
                    b"cef_cookie_manager_get_global_manager\0",
                )?,
                cef_browser_host_create_browser_sync: load_symbol(
                    &library,
                    b"cef_browser_host_create_browser_sync\0",
                )?,
                cef_string_utf8_to_utf16: load_symbol(&library, b"cef_string_utf8_to_utf16\0")?,
                cef_string_utf16_clear: load_symbol(&library, b"cef_string_utf16_clear\0")?,
                cef_string_userfree_free: load_symbol(&library, b"cef_string_userfree_utf16_free\0")?,
                cef_string_list_size: load_symbol(&library, b"cef_string_list_size\0")?,
                cef_string_list_value: load_symbol(&library, b"cef_string_list_value\0")?,
                cef_string_list_alloc: load_symbol(&library, b"cef_string_list_alloc\0")?,
                cef_string_list_append: load_symbol(&library, b"cef_string_list_append\0")?,
                cef_string_list_free: load_symbol(&library, b"cef_string_list_free\0")?,
                cef_dictionary_value_create: load_symbol(
                    &library,
                    b"cef_dictionary_value_create\0",
                )?,
                cef_drag_data_create: load_symbol(&library, b"cef_drag_data_create\0")?,
            }
        };

        let hash = unsafe { (api.cef_api_hash)(CEF_API_VERSION, 0) };
        if hash.is_null() {
            return Err(Error::new("cef_api_hash returned a null pointer"));
        }

        Ok(Runtime {
            live_browsers: AtomicUsize::new(0),
            #[cfg(target_os = "macos")]
            browsers: Mutex::new(Vec::new()),
            _library: library,
            api,
            _paths: paths,
            state: Mutex::new(RuntimeState::default()),
        })
    });
    runtime_result
        .as_ref()
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
fn objc_bool(value: bool) -> BOOL {
    if value {
        YES
    } else {
        NO
    }
}

#[cfg(target_os = "macos")]
extern "C" fn cef_is_handling_send_event(_this: &Object, _cmd: Sel) -> BOOL {
    objc_bool(CEF_HANDLING_SEND_EVENT.load(Ordering::Acquire))
}

#[cfg(target_os = "macos")]
extern "C" fn cef_set_handling_send_event(_this: &Object, _cmd: Sel, handling: BOOL) {
    CEF_HANDLING_SEND_EVENT.store(handling != NO, Ordering::Release);
}

#[cfg(target_os = "macos")]
extern "C" fn cef_application_send_event(this: &Object, _cmd: Sel, event: ObjcId) {
    let previous = CEF_HANDLING_SEND_EVENT.swap(true, Ordering::AcqRel);
    unsafe {
        let superclass = Class::get("MakepadCefApplication").and_then(|class| class.superclass()).unwrap_or(class!(NSApplication));
        let () = msg_send![super(this, superclass), sendEvent: event];
    };
    CEF_HANDLING_SEND_EVENT.store(previous, Ordering::Release);
}

#[cfg(target_os = "macos")]
fn ensure_cef_application_class() -> Result<&'static Class> {
    static APP_CLASS: OnceLock<Result<&'static Class>> = OnceLock::new();
    APP_CLASS
        .get_or_init(|| unsafe {
            if let Some(existing) = Class::get("MakepadCefApplication") {
                return Ok(existing);
            }

            let app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
            let superclass = &*(runtime::object_getClass(app) as *const Class);
            let mut decl = ClassDecl::new("MakepadCefApplication", superclass)
                .ok_or_else(|| Error::new("failed to allocate MakepadCefApplication"))?;
            if let Some(protocol) = Protocol::get("CefAppProtocol") {
                decl.add_protocol(protocol);
            }
            decl.add_method(
                sel!(isHandlingSendEvent),
                cef_is_handling_send_event as extern "C" fn(&Object, Sel) -> BOOL,
            );
            decl.add_method(
                sel!(setHandlingSendEvent:),
                cef_set_handling_send_event as extern "C" fn(&Object, Sel, BOOL),
            );
            decl.add_method(
                sel!(sendEvent:),
                cef_application_send_event as extern "C" fn(&Object, Sel, ObjcId),
            );
            Ok(decl.register())
        })
        .as_ref()
        .map(|class| *class)
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
fn ensure_cef_application_patch() -> Result<()> {
    static PATCH_RESULT: OnceLock<Result<()>> = OnceLock::new();
    PATCH_RESULT
        .get_or_init(|| unsafe {
            let app_class = ensure_cef_application_class()?;
            let ns_app: ObjcId = msg_send![app_class, sharedApplication];
            if ns_app.is_null() {
                return Err(Error::new(
                    "MakepadCefApplication sharedApplication returned null",
                ));
            }

            let actual_class = runtime::object_getClass(ns_app as *const Object) as *mut Class;
            if actual_class.is_null() {
                return Err(Error::new("object_getClass(NSApp) returned null"));
            }

            let actual_class = &*actual_class;
            if actual_class.name() != app_class.name() {
                extern "C" { fn object_setClass(object: ObjcId, class: *const Class) -> *const Class; }
                object_setClass(ns_app, app_class);
            }
            Ok(())
        })
        .as_ref()
        .map(|_| ())
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
static CEF_HANDLING_SEND_EVENT: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
extern "C" fn external_pump_timer_fired(_this: &Object, _cmd: Sel, _timer: ObjcId) {
    if let Ok(pump) = external_pump() {
        pump.handle_timer_timeout();
    }
}

#[cfg(target_os = "macos")]
fn ensure_external_pump_class() -> Result<&'static Class> {
    static PUMP_CLASS: OnceLock<Result<&'static Class>> = OnceLock::new();
    PUMP_CLASS
        .get_or_init(|| unsafe {
            if let Some(existing) = Class::get("MakepadCefMessagePumpTarget") {
                return Ok(existing);
            }

            let mut decl = ClassDecl::new("MakepadCefMessagePumpTarget", class!(NSObject))
                .ok_or_else(|| Error::new("failed to allocate MakepadCefMessagePumpTarget"))?;
            decl.add_method(
                sel!(timerFired:),
                external_pump_timer_fired as extern "C" fn(&Object, Sel, ObjcId),
            );
            Ok(decl.register())
        })
        .as_ref()
        .map(|class| *class)
        .map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
fn external_pump() -> Result<&'static ExternalPump> {
    static EXTERNAL_PUMP: OnceLock<Result<ExternalPump>> = OnceLock::new();
    let result = EXTERNAL_PUMP.get_or_init(|| unsafe {
        let pump_class = ensure_external_pump_class()?;
        let handler: ObjcId = msg_send![pump_class, new];
        if handler.is_null() {
            return Err(Error::new("MakepadCefMessagePumpTarget new returned null"));
        }
        Ok(ExternalPump {
            handler: handler as usize,
            timer: Mutex::new(0),
            is_active: AtomicBool::new(false),
            reentrancy_detected: AtomicBool::new(false),
        })
    });
    result.as_ref().map_err(|err| Error::new(err.to_string()))
}

#[cfg(target_os = "macos")]
impl ExternalPump {
    fn handler(&self) -> ObjcId {
        self.handler as ObjcId
    }

    fn schedule(&self, delay_ms: i64) {
        schedule_pump_work(delay_ms);
    }
    fn is_timer_pending(&self) -> bool {
        *self.timer.lock().unwrap() != 0
    }

    fn kill_timer(&self) {
        let timer = {
            let mut timer_slot = self.timer.lock().unwrap();
            let timer = *timer_slot as ObjcId;
            *timer_slot = 0;
            timer
        };
        if !timer.is_null() {
            unsafe {
                let _: () = msg_send![timer, invalidate];
            }
        }
    }

    fn set_timer(&self, delay_ms: i64) {
        debug_assert!(delay_ms > 0);
        unsafe {
            let timer: ObjcId = msg_send![
                class!(NSTimer),
                timerWithTimeInterval: (delay_ms as f64 / 1000.0)
                target: self.handler()
                selector: sel!(timerFired:)
                userInfo: ptr::null_mut::<Object>()
                repeats: NO
            ];
            let run_loop: ObjcId = msg_send![class!(NSRunLoop), mainRunLoop];
            let _: () = msg_send![run_loop, addTimer: timer forMode: NSRunLoopCommonModes];
            *self.timer.lock().unwrap() = timer as usize;
        }
    }

    fn handle_schedule_work(&self, mut delay_ms: i64) {
        if delay_ms == EXTERNAL_PUMP_TIMER_PLACEHOLDER && self.is_timer_pending() {
            return;
        }

        self.kill_timer();

        if delay_ms <= 0 {
            self.do_work();
            return;
        }

        if delay_ms > EXTERNAL_PUMP_MAX_DELAY_MS {
            delay_ms = EXTERNAL_PUMP_MAX_DELAY_MS;
        }
        self.set_timer(delay_ms);
    }

    fn handle_timer_timeout(&self) {
        self.kill_timer();
        self.do_work();
    }

    fn do_work(&self) {
        let was_reentrant = self.perform_message_loop_work();
        if !is_initialized() { self.kill_timer(); return; }
        if was_reentrant {
            self.schedule(0);
        } else if !self.is_timer_pending() {
            self.schedule(EXTERNAL_PUMP_TIMER_PLACEHOLDER);
        }
    }

    fn perform_message_loop_work(&self) -> bool {
        if self.is_active.swap(true, Ordering::AcqRel) {
            self.reentrancy_detected.store(true, Ordering::Release);
            return false;
        }

        self.reentrancy_detected.store(false, Ordering::Release);
        do_message_loop_work_impl();
        self.is_active.store(false, Ordering::Release);
        self.reentrancy_detected.load(Ordering::Acquire)
    }
}

#[cfg(unix)]
impl MainArgsStorage {
    fn current_process() -> Result<Self> {
        let args_os = env::args_os().collect::<Vec<_>>();
        let mut filtered_args = Vec::with_capacity(args_os.len());
        if let Some(program) = args_os.first() {
            filtered_args.push(program.clone());
        }

        let mut skip_next = false;
        for arg in args_os.into_iter().skip(1) {
            if skip_next {
                skip_next = false;
                continue;
            }

            let arg_str = arg.to_string_lossy();
            if arg_str == "--stdin-loop" {
                continue;
            }
            if arg_str == "--message-format" {
                skip_next = true;
                continue;
            }
            if arg_str.starts_with("--message-format=") {
                continue;
            }

            filtered_args.push(arg);
        }

        for switch in chromium_switches() {
            let name = switch.split('=').next().unwrap_or(&switch);
            if !filtered_args
                .iter()
                .skip(1)
                .any(|arg| arg.to_string_lossy().starts_with(name))
            {
                filtered_args.push(switch.into());
            }
        }
        for extra in extra_chromium_switches() {
            filtered_args.push(extra.into());
        }

        let mut args = Vec::new();
        for arg in filtered_args {
            let bytes = arg.into_vec();
            args.push(
                CString::new(bytes)
                    .map_err(|_| Error::new("failed to convert process arguments for CEF"))?,
            );
        }
        let mut ptrs = args
            .iter()
            .map(|arg| arg.as_ptr() as *mut c_char)
            .collect::<Vec<_>>();
        let main_args = ffi::cef_main_args_t {
            argc: ptrs.len() as c_int,
            argv: ptrs.as_mut_ptr(),
        };
        Ok(Self {
            _args: args,
            _ptrs: ptrs,
            main_args,
        })
    }
}

#[cfg(windows)]
impl MainArgsStorage {
    fn current_process() -> Result<Self> {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
        }
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        if instance.is_null() {
            return Err(Error::new("GetModuleHandleW(NULL) returned null"));
        }
        Ok(Self {
            main_args: ffi::cef_main_args_t { instance },
        })
    }
}

/// The Chromium switches every browser process gets unless its command line
/// already carries them: the ANGLE backend (see `use_angle_backend`) and no
/// phoning home from an embedded page renderer — Chromium's push / GCM
/// registration, sync and component updates only litter the log
/// ("Registration response error message: PHONE_REGISTRATION_ERROR"). The
/// GCM client still registers with the background-networking switch on; its
/// endpoints are overridable, so they point at an unroutable local address
/// instead of Google. No notifications either: on macOS Chromium registers
/// the app (and its Alerts helper, which the synthetic bundle no longer
/// carries) with the notification centre, and every differently named build
/// is a new app there, so each one raised its own system banner.
fn chromium_switches() -> Vec<String> {
    let mut switches = Vec::new();
    if let Some(backend) = use_angle_backend() {
        switches.push(format!("--use-angle={backend}"));
    }
    // Linux: GPU paint (dmabufs) needs Chromium on a display (the headless
    // platform hands out no native pixmaps); software paint runs headless.
    #[cfg(target_os = "linux")]
    {
        let ozone = if linux_gpu_paint() { linux_ozone() } else { "headless".to_string() };
        switches.push(format!("--ozone-platform={ozone}"));
        // Headless has no scanout images: a playing <video> asked for one
        // (GpuMemoryBuffer video frames) and took the GPU process down
        // ("Could not find SharedImageBackingFactory ... Scanout", a pool node).
        if ozone == "headless" {
            switches.push("--disable-accelerated-video-decode".to_string());
            switches.push("--disable-gpu-memory-buffer-video-frames".to_string());
        }
        if ozone != "headless" && use_angle_backend().as_deref() == Some("vulkan") {
            switches.push("--enable-features=Vulkan,VulkanFromANGLE,DefaultANGLEVulkan".to_string());
        }
    }
    #[cfg(target_os = "macos")]
    {
        switches.push(
            "--enable-features=LocationProviderManager:LocationProviderManagerMode/PlatformOnly"
                .to_string(),
        );
    }
    for switch in [
        "--disable-background-networking",
        "--disable-sync",
        "--disable-component-update",
        "--disable-features=OptimizationHints,InterestFeedContentSuggestions,NativeNotifications,SystemNotifications",
        "--disable-notifications",
        "--gcm-checkin-url=http://127.0.0.1:9/checkin",
        "--gcm-registration-url=http://127.0.0.1:9/register",
        "--gcm-mcs-endpoint=127.0.0.1:9",
    ] {
        switches.push(switch.to_string());
    }
    switches
}

/// The cheap platform setup that must precede the embedder's windows: on
/// macOS NSApp becomes the CEF-aware subclass and the external pump timer
/// exists; Windows needs nothing — the embedder's own pump timer drives
/// `cef_do_message_loop_work`.
#[cfg(target_os = "macos")]
fn platform_prepare() -> Result<()> {
    ensure_cef_application_patch()?;
    external_pump()?;
    env::set_var("MallocNanoZone", "0");
    Ok(())
}

#[cfg(any(windows, target_os = "linux"))]
fn platform_prepare() -> Result<()> {
    Ok(())
}

/// CEF asked for `cef_do_message_loop_work` within `delay_ms`
/// (`on_schedule_message_pump_work`, and our own nudges after init and
/// browser creation).
#[cfg(target_os = "macos")]
fn schedule_pump_work(delay_ms: i64) {
    let _ = on_cef_thread(move || {
        if is_initialized() {
            if let Ok(pump) = external_pump() { pump.handle_schedule_work(delay_ms); }
        }
    });
}
#[cfg(any(windows, target_os = "linux"))]
fn schedule_pump_work(_delay_ms: i64) {}

/// Whether browsers are created with `shared_texture_enabled`: requested and
/// a Metal blit device exists. Windows paints in software (`on_paint`); the
/// D3D11 shared-texture interop is not wired up.
#[cfg(target_os = "macos")]
fn accelerated_paint_available() -> bool {
    accelerated_paint_requested() && metal_blit().is_some()
}

#[cfg(target_os = "linux")]
fn accelerated_paint_available() -> bool {
    linux_gpu_paint()
}

/// Linux browsers paint on the GPU (dmabufs copied into the sink's slots)
/// only when `MAKEPAD_CEF_LINUX_GPU=1` and Chromium has a display to run on;
/// otherwise in software (one upload per frame into the slot). Measured on
/// CEF 144 / NVIDIA 580 (a pool node): every Ozone/ANGLE combination either
/// fails to make the shared images (headless; ANGLE over GL on Wayland or
/// X11) or hands out dmabufs that stay empty (ANGLE over Vulkan on Wayland or
/// X11), so GPU paint is not the default.
#[cfg(target_os = "linux")]
fn linux_gpu_paint() -> bool {
    accelerated_paint_requested() && env_flag("MAKEPAD_CEF_LINUX_GPU").unwrap_or(false) && linux_ozone() != "headless"
}

/// The Ozone platform Chromium runs on: `MAKEPAD_CEF_OZONE`, else the
/// session's (Wayland, X11), else headless.
#[cfg(target_os = "linux")]
fn linux_ozone() -> String {
    let set = |name: &str| env::var_os(name).is_some_and(|v| !v.is_empty());
    match env::var("MAKEPAD_CEF_OZONE") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ if set("WAYLAND_DISPLAY") => "wayland".into(),
        _ if set("DISPLAY") => "x11".into(),
        _ => "headless".into(),
    }
}

/// Windows browsers paint on the GPU (D3D11 shared textures copied into the sink's slots) when
/// asked to; without a sink nothing in this process shows accelerated frames.
#[cfg(windows)]
fn accelerated_paint_available() -> bool {
    accelerated_paint_requested()
}

/// The user's home: `HOME`, or `USERPROFILE` on Windows.
fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Whether detailed CEF tracing is enabled.
fn cef_debug() -> bool {
    makepad_error_log::trace_enabled("cef")
}

fn env_flag(name: &str) -> Option<bool> {
    let value = env::var(name).ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Whether browsers are created with `shared_texture_enabled` (GPU paint into
/// IOSurfaces). Default on; `MAKEPAD_CEF_SOFTWARE=1` forces the CPU
/// `on_paint` path (kept for A/B measurement).
pub fn accelerated_paint_requested() -> bool {
    !env_flag("MAKEPAD_CEF_SOFTWARE").unwrap_or(false)
}

/// `cef_browser_settings_t::background_color` for browsers created from now
/// on. Zero (the default) makes the windowless path composite its first
/// frames on BLACK — a page opens dark and jumps bright once the site paints,
/// and area the page has not laid out yet (mid-resize, before the reflow
/// lands) is black too. An embedder sets its theme colour here once, before
/// creating browsers, and gets a themed fill instead.
static BACKGROUND_COLOR: AtomicU32 = AtomicU32::new(0);

/// Set the opaque ARGB (0xAARRGGBB, alpha 0xFF) CEF fills unpainted page area
/// with. Takes effect for browsers created afterwards.
pub fn set_background_color(argb: u32) {
    BACKGROUND_COLOR.store(argb, Ordering::Release);
}

/// Set the embedder's native appearance before initializing Chromium. On
/// macOS, a windowless browser still inherits AppKit's appearance for its
/// initial renderer and color-scheme client hints. A later media override
/// alone cannot fix server-rendered pages that already chose a palette.
/// Must be called on the application's UI thread after platform preparation.
pub fn set_application_dark_mode(dark: bool) {
    #[cfg(target_os = "macos")]
    let _ = on_cef_thread(move || unsafe {
        static APPEARANCE: AtomicU32 = AtomicU32::new(0);
        let value = if dark { 2 } else { 1 };
        if APPEARANCE.swap(value, Ordering::Relaxed) == value {
            return;
        }
        let name = if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua };
        let appearance: ObjcId = msg_send![class!(NSAppearance), appearanceNamed:name];
        let app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![app,setAppearance:appearance];
    });
    #[cfg(not(target_os = "macos"))]
    let _ = dark;
}

/// The colour `set_background_color` installed (0 = CEF's own default).
pub fn background_color() -> u32 {
    BACKGROUND_COLOR.load(Ordering::Acquire)
}

/// The `--use-angle=` value handed to Chromium, or `None` for Chromium's own
/// default (ANGLE over Metal on macOS).
///
/// Measured on CEF 138 / macOS 26 (Apple silicon) with windowless rendering
/// and shared textures, WebGL aquarium at 2560x1504 for 20 s, `top` samples:
/// `metal`   browser 5.8% / gpu-process 9.1%   (accelerated, 1000+ frames)
/// `gl`      browser 6.8% / gpu-process 15.7%  (accelerated, 1000+ frames)
/// `default` (= Metal on macOS) accelerated as well.
/// The earlier note that Chromium's Metal path crashed this embedding did
/// not reproduce; `metal` is the default, `MAKEPAD_CEF_USE_ANGLE=metal|gl|
/// default` overrides.
fn use_angle_backend() -> Option<String> {
    match env::var("MAKEPAD_CEF_USE_ANGLE") {
        Ok(value) => {
            let value = value.trim().to_string();
            if value.is_empty() || value == "default" || value == "none" {
                None
            } else {
                Some(value)
            }
        }
        Err(_) => DEFAULT_USE_ANGLE.map(|value| value.to_string()),
    }
}

/// Extra Chromium switches for experiments: `MAKEPAD_CEF_SWITCHES="--a --b=c"`.
fn extra_chromium_switches() -> Vec<String> {
    env::var("MAKEPAD_CEF_SWITCHES")
        .ok()
        .map(|value| {
            value
                .split_whitespace()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

impl CefString {
    fn new(api: &CefApi, value: impl AsRef<str>) -> Result<Self> {
        let string = value.as_ref();
        let c_string = CString::new(string)
            .map_err(|_| Error::new(format!("string contains interior null bytes: {string:?}")))?;
        let mut out = ffi::cef_string_t::default();
        let ok = unsafe {
            (api.cef_string_utf8_to_utf16)(c_string.as_ptr(), c_string.as_bytes().len(), &mut out)
        };
        if ok == 0 {
            return Err(Error::new(format!(
                "CEF failed to convert string: {string}"
            )));
        }
        Ok(Self {
            value: out,
            clear: api.cef_string_utf16_clear,
        })
    }

    fn raw(&self) -> ffi::cef_string_t {
        self.value
    }
}

impl Drop for CefString {
    fn drop(&mut self) {
        unsafe {
            (self.clear)(&mut self.value);
        }
    }
}

/// CEF's UI thread is the HAL main thread on macOS. Calls enqueue owned work and never wait
/// for AppKit from the app's Cx thread. On other hosts the caller owns CEF's UI loop.
fn on_cef_thread(f: impl FnOnce() + Send + 'static) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let guard = makepad_hal::keep_main_loop_alive()
            .ok_or_else(|| Error::new("CEF requires run_app and a live HAL main loop"))?;
        if makepad_hal::dispatch_main(move || {
            let _guard = guard;
            f();
        }) {
            Ok(())
        } else {
            Err(Error::new(
                "CEF requires a running HAL main loop (start through run_app)",
            ))
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        f();
        Ok(())
    }
}

static INITIALIZATION_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// An asynchronous initialization failure, if any. Readable on the app thread.
pub fn initialization_error() -> Option<String> {
    INITIALIZATION_ERROR.lock().unwrap().clone()
}

fn ensure_initialized() -> Result<()> {
    let runtime = runtime()?;
    let state = runtime.state.lock().unwrap();
    if state.shutting_down {
        return Err(Error::new("CEF is shutting down"));
    }
    if state.initialized {
        return Ok(());
    }

    drop(state);
    // Windows: Chromium paces windowless frames with timers; at the default 15.6 ms timer
    // resolution a 60 fps page misses about one frame in twenty (Stage's recorder measured
    // 95% of the source's frames). 1 ms resolution for the life of the process.
    #[cfg(windows)]
    unsafe {
        makepad_windows_sys::Win32::Media::timeBeginPeriod(1);
    }
    #[cfg(target_os = "macos")]
    let main_loop = makepad_hal::keep_main_loop_alive()
        .ok_or_else(|| Error::new("CEF requires a live HAL main loop"))?;
    platform_prepare()?;

    let args = MainArgsStorage::current_process()?;
    let current_exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    let current_exe = current_exe.canonicalize().unwrap_or(current_exe);
    // A STABLE on-disk profile by default, so cookies/logins/localStorage
    // survive restarts (the per-pid temp dir made every launch incognito:
    // the Google cookie banner on each start). MAKEPAD_CEF_EPHEMERAL=1
    // restores the throwaway profile; MAKEPAD_CEF_PROFILE_DIR overrides
    // the location. A profile in use by another process is never shared:
    // that instance runs ephemeral (`profile_root_cache_path`).
    let root_cache_path = profile_root_cache_path()?;
    // macOS: Chromium's subprocesses are the helper app inside the synthetic
    // bundle. Windows: this executable is its own subprocess — `bootstrap()`
    // runs `cef_execute_process` before anything else.
    // A dev executable may be inside an app bundle without its own CEF framework.
    // In that case Chromium still needs the synthetic bundle and framework paths.
    #[cfg(target_os = "macos")]
    let (helper_executable, log_file, main_bundle, framework_dir) = {
        let paths = runtime_paths()?;
        let has_bundled_framework =
            framework_dir_for_bundle_executable(&current_exe).as_ref() == Some(&paths.framework_dir);
        if let Some(helper) = has_bundled_framework
            .then(|| bundled_helper_executable(&current_exe, &paths.framework_dir))
            .flatten()
        {
            (
                helper.to_string_lossy().to_string(),
                root_cache_path.join("cef.log").to_string_lossy().to_string(),
                None,
                None,
            )
        } else {
            let synthetic_bundle = ensure_synthetic_app_bundle(&paths, &current_exe)?;
            if let Some(root) = synthetic_bundle.bundle_dir.parent() {
                remove_unused_synthetic_bundles(root);
            }
            (
                synthetic_bundle.helper_executable.to_string_lossy().to_string(),
                synthetic_bundle.log_file.to_string_lossy().to_string(),
                (!has_bundled_framework).then(|| synthetic_bundle.bundle_dir.to_string_lossy().to_string()),
                (!has_bundled_framework).then(|| synthetic_bundle.framework_dir.to_string_lossy().to_string()),
            )
        }
    };
    #[cfg(target_os = "macos")]
    let main_bundle = main_bundle.map(|path| CefString::new(&runtime.api, path)).transpose()?;
    #[cfg(target_os = "macos")]
    let framework_dir = framework_dir.map(|path| CefString::new(&runtime.api, path)).transpose()?;
    #[cfg(target_os = "macos")]
    let (main_bundle_path, framework_dir_path) = (
        main_bundle.as_ref().map_or_else(ffi::cef_string_t::default, |s| s.raw()),
        framework_dir.as_ref().map_or_else(ffi::cef_string_t::default, |s| s.raw()),
    );
    #[cfg(any(windows, target_os = "linux"))]
    let (main_bundle_path, framework_dir_path) = (ffi::cef_string_t::default(), ffi::cef_string_t::default());
    #[cfg(any(windows, target_os = "linux"))]
    let (helper_executable, log_file) = (
        current_exe.to_string_lossy().to_string(),
        root_cache_path.join("cef.log").to_string_lossy().to_string(),
    );
    // The resources sit beside libcef.dll (`ensure_flat_layout`); say so.
    #[cfg(any(windows, target_os = "linux"))]
    let paths = runtime_paths()?;
    #[cfg(any(windows, target_os = "linux"))]
    let resources_dir = CefString::new(&runtime.api, paths.module_dir.to_string_lossy())?;
    #[cfg(any(windows, target_os = "linux"))]
    let locales_dir =
        CefString::new(&runtime.api, paths.module_dir.join("locales").to_string_lossy())?;
    #[cfg(any(windows, target_os = "linux"))]
    let (resources_dir_path, locales_dir_path) = (resources_dir.raw(), locales_dir.raw());
    #[cfg(target_os = "macos")]
    let (resources_dir_path, locales_dir_path) =
        (ffi::cef_string_t::default(), ffi::cef_string_t::default());

    let browser_subprocess_path = CefString::new(&runtime.api, helper_executable)?;
    let log_file = CefString::new(&runtime.api, log_file)?;
    let cache_path = CefString::new(&runtime.api, root_cache_path.to_string_lossy())?;
    let root_cache_path = CefString::new(&runtime.api, root_cache_path.to_string_lossy())?;

    let debug_port: u16 = env::var("MAKEPAD_CEF_REMOTE_DEBUGGING_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p != 0)
        .or_else(|| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .ok()
                .and_then(|l| l.local_addr().ok())
                .map(|a| a.port())
        })
        .unwrap_or(0);
    REMOTE_DEBUGGING_PORT.store(debug_port, Ordering::Relaxed);

    let mut settings = ffi::cef_settings_t {
        size: std::mem::size_of::<ffi::cef_settings_t>(),
        no_sandbox: 1,
        browser_subprocess_path: browser_subprocess_path.raw(),
        framework_dir_path,
        main_bundle_path,
        multi_threaded_message_loop: 0,
        external_message_pump: 1,
        windowless_rendering_enabled: 1,
        command_line_args_disabled: 0,
        // cache_path == root_cache_path: a real persistent profile (an
        // empty cache_path would be incognito regardless of the root).
        cache_path: cache_path.raw(),
        root_cache_path: root_cache_path.raw(),
        persist_session_cookies: 1,
        user_agent: ffi::cef_string_t::default(),
        user_agent_product: ffi::cef_string_t::default(),
        locale: ffi::cef_string_t::default(),
        log_file: log_file.raw(),
        log_severity: ffi::LOGSEVERITY_INFO,
        log_items: ffi::LOG_ITEMS_DEFAULT,
        javascript_flags: ffi::cef_string_t::default(),
        resources_dir_path,
        locales_dir_path,
        remote_debugging_port: debug_port as c_int,
        ..Default::default()
    };

    let app = AppHandler::allocate();

    // CefInitialize reconfigures Chromium's allocator (PartitionAlloc's partitions after the
    // feature list), which also must not race other threads' allocations (makepad-alloc-epoch)
    makepad_alloc_epoch::before_allocator_swap();
    // The browser-process half of CEF bootstrap belongs to the same main thread as init.
    #[cfg(target_os = "macos")]
    {
        // libcef's CToCpp wrapper owns the reference it is handed and releases it when the call
        // ends: pass one of its own, or the first call frees the app that `cef_initialize` takes.
        unsafe { add_ref_and_return(app); }
        let code = unsafe { (runtime.api.cef_execute_process)(&args.main_args, &mut (*app).cef_app, ptr::null_mut()) };
        if code >= 0 {
            makepad_alloc_epoch::after_allocator_swap();
            unsafe { release_ref_counted(&mut (*app).cef_app.base as *mut _); }
            return Err(Error::new(format!("CEF browser process unexpectedly exited with {code}")));
        }
    }
    let initialized = unsafe {
        (runtime.api.cef_initialize)(
            &args.main_args,
            &mut settings,
            &mut (*app).cef_app,
            ptr::null_mut(),
        )
    };
    makepad_alloc_epoch::after_allocator_swap();
    if initialized == 0 {
        let exit_code = unsafe { (runtime.api.cef_get_exit_code)() };
        unsafe {
            release_ref_counted(&mut (*app).cef_app.base as *mut _);
        }
        return Err(Error::new(format!(
            "cef_initialize returned false with exit code {exit_code}"
        )));
    }

    {
        let mut state = runtime.state.lock().unwrap();
        state.app = app as usize;
        state.initialized = true;
        #[cfg(target_os = "macos")]
        { state.main_loop = Some(main_loop); }
    }
    schedule_pump_work(0);
    Ok(())
}

fn temp_root_cache_path() -> Result<PathBuf> {
    let exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    let stem = exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("makepad-cef");
    let path = env::temp_dir()
        .join("makepad-cef")
        .join(stem)
        .join(format!("pid-{}", std::process::id()));
    std::fs::create_dir_all(&path)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", path.display())))?;
    Ok(path)
}

/// The browser profile directory: stable across launches so cookies and
/// logins persist. `MAKEPAD_CEF_PROFILE_DIR` overrides; `MAKEPAD_CEF_
/// EPHEMERAL=1` (or no resolvable home) falls back to the per-pid temp
/// profile. One process per profile: `claim_profile` takes it atomically
/// for this process (a second instance of the same app runs ephemeral), and
/// a profile Chromium's own SingletonLock names a live pid for (a process
/// without that claim) is left alone too. Two processes on one profile
/// meet in Chromium's process singleton: measured on CEF 154, the earlier
/// one dies on a check in its IO thread and the later one hangs inside
/// `cef_initialize`; a relaunch the earlier one does take opens a native
/// Chrome window by default (`browser_process_on_already_running_app_relaunch`).
fn profile_root_cache_path() -> Result<PathBuf> {
    if env::var("MAKEPAD_CEF_EPHEMERAL").is_ok() {
        return temp_root_cache_path();
    }
    if let Ok(dir) = env::var("MAKEPAD_CEF_PROFILE_DIR") {
        let path = PathBuf::from(dir);
        std::fs::create_dir_all(&path)
            .map_err(|err| Error::new(format!("failed to create {}: {err}", path.display())))?;
        if !claim_profile(&path) {
            return temp_root_cache_path();
        }
        return Ok(path);
    }
    // A hidden instance (tests, batch renders, agents) never takes the
    // stable profile: holding it would push the person's own instance of
    // the same app onto a throwaway profile, logged out of every site.
    if env::var_os("MAKEPAD_HIDE_WINDOWS").is_some() {
        return temp_root_cache_path();
    }
    let Some(home) = home_dir() else {
        return temp_root_cache_path();
    };
    let exe = env::current_exe()
        .map_err(|err| Error::new(format!("failed to resolve current executable: {err}")))?;
    let stem = exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("makepad-cef")
        .to_string();
    let path = home.join(".makepad-cef").join(&stem);
    std::fs::create_dir_all(&path)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", path.display())))?;
    // Claim the profile before looking at Chromium's own lock: Chromium
    // takes that only inside `cef_initialize`, so two instances starting
    // together both found it free and both used the profile (see above).
    // This lock is atomic and held until the process ends (the OS drops it
    // on any exit, so it is never stale).
    if !claim_profile(&path) {
        return temp_root_cache_path();
    }
    // Live-lock check: Chromium's SingletonLock is a symlink "host-pid"
    // (unix; Windows: `lockfile`, below).
    #[cfg(unix)]
    let lock = path.join("SingletonLock");
    #[cfg(unix)]
    if let Ok(target) = std::fs::read_link(&lock) {
        let alive = target
            .to_string_lossy()
            .rsplit('-')
            .next()
            .and_then(|pid| pid.parse::<i32>().ok())
            .map(|pid| unsafe { libc_kill_probe(pid) })
            .unwrap_or(false);
        if alive {
            return temp_root_cache_path();
        }
        // Stale lock from a dead process: clear it.
        let _ = std::fs::remove_file(&lock);
    }
    // Windows: Chromium's ProcessSingleton keeps `lockfile` open (delete-on-
    // close, no delete sharing) for the profile's lifetime, so it exists
    // only while a live sibling owns the profile — and cannot be removed
    // while it does. A stale one removes fine.
    #[cfg(windows)]
    {
        let lock = path.join("lockfile");
        if lock.exists() && std::fs::remove_file(&lock).is_err() {
            return temp_root_cache_path();
        }
    }
    Ok(path)
}

/// Take this process's exclusive hold on the profile at `path`, kept for
/// the rest of the process. False when another live process holds it (or
/// the lock file cannot be opened): the caller runs on a throwaway profile.
fn claim_profile(path: &Path) -> bool {
    static HELD: Mutex<Vec<std::fs::File>> = Mutex::new(Vec::new());
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.join("MakepadProfileLock"))
    else {
        return false;
    };
    if file.try_lock().is_err() {
        return false;
    }
    HELD.lock().unwrap().push(file);
    true
}

/// True when `pid` is alive (signal 0 probe).
#[cfg(unix)]
unsafe fn libc_kill_probe(pid: i32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    kill(pid, 0) == 0
}

#[cfg(target_os = "macos")]
fn ensure_symlink(source: &PathBuf, destination: &PathBuf) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    if let (Ok(source_real), Ok(destination_real)) =
        (source.canonicalize(), destination.canonicalize())
    {
        if source_real == destination_real {
            return Ok(());
        }
    }

    if let Ok(existing) = std::fs::read_link(destination) {
        if existing == *source {
            return Ok(());
        }
    }

    match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                std::fs::remove_dir_all(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale directory {}: {err}",
                        destination.display()
                    ))
                })?;
            } else {
                std::fs::remove_file(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale path {}: {err}",
                        destination.display()
                    ))
                })?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::new(format!(
                "failed to inspect {}: {err}",
                destination.display()
            )));
        }
    }

    symlink(source, destination).map_err(|err| {
        Error::new(format!(
            "failed to create symlink {} -> {}: {err}",
            destination.display(),
            source.display()
        ))
    })
}

#[cfg(target_os = "macos")]
fn write_if_changed(path: &PathBuf, content: &str) -> Result<()> {
    match std::fs::read_to_string(path) {
        Ok(existing) if existing == content => return Ok(()),
        Ok(_) | Err(_) => {}
    }
    std::fs::write(path, content)
        .map_err(|err| Error::new(format!("failed to write {}: {err}", path.display())))
}

#[cfg(target_os = "macos")]
fn copy_executable(source: &PathBuf, destination: &PathBuf, hard_link: bool) -> Result<()> {
    if source == destination {
        return Ok(());
    }
    if let (Ok(source_real), Ok(destination_real)) =
        (source.canonicalize(), destination.canonicalize())
    {
        if source_real == destination_real {
            return Ok(());
        }
    }
    // Warm start: the bundle already holds this exact build.
    if let (Ok(src), Ok(dst)) = (std::fs::metadata(source), std::fs::metadata(destination)) {
        if dst.is_file()
            && src.len() == dst.len()
            && src.modified().ok().is_some()
            && src.modified().ok() == dst.modified().ok()
        {
            return Ok(());
        }
    }

    match std::fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
                std::fs::remove_dir_all(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale directory {}: {err}",
                        destination.display()
                    ))
                })?;
            } else {
                std::fs::remove_file(destination).map_err(|err| {
                    Error::new(format!(
                        "failed to remove stale executable {}: {err}",
                        destination.display()
                    ))
                })?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::new(format!(
                "failed to inspect {}: {err}",
                destination.display()
            )));
        }
    }

    if hard_link && std::fs::hard_link(source, destination).is_ok() {
        return Ok(());
    }

    // The main bundle keeps a real copy: exec'ing a hard link to a freshly
    // built binary got the process killed by taskgated ("Code Signature
    // Invalid") on its first launch. Helpers fall back to copying across volumes.
    std::fs::copy(source, destination).map_err(|err| {
        Error::new(format!(
            "failed to copy {} to {}: {err}",
            source.display(),
            destination.display()
        ))
    })?;

    let metadata = std::fs::metadata(source)
        .map_err(|err| Error::new(format!("failed to stat {}: {err}", source.display())))?;
    std::fs::set_permissions(destination, metadata.permissions()).map_err(|err| {
        Error::new(format!(
            "failed to set permissions on {}: {err}",
            destination.display()
        ))
    })?;
    if let Ok(modified) = metadata.modified() {
        let _ = std::fs::File::options()
            .write(true)
            .open(destination)
            .and_then(|file| file.set_modified(modified));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn bundle_id_component(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn main_bundle_info_plist(executable_name: &str, bundle_name: &str, bundle_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>{executable_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>{bundle_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSCameraUsageDescription</key>
    <string>Allow websites to access your camera.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>Allow websites to access your microphone.</string>
    <key>NSLocationWhenInUseUsageDescription</key>
    <string>Allow websites to access your location.</string>
    <key>NSLocationUsageDescription</key>
    <string>Allow websites to access your location.</string>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn helper_bundle_info_plist(executable_name: &str, bundle_name: &str, bundle_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>{executable_name}</string>
    <key>CFBundleExecutable</key>
    <string>{executable_name}</string>
    <key>CFBundleIdentifier</key>
    <string>{bundle_id}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>{bundle_name}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleSignature</key>
    <string>????</string>
    <key>CFBundleShortVersionString</key>
    <string>1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSEnvironment</key>
    <dict>
        <key>MallocNanoZone</key>
        <string>0</string>
    </dict>
    <key>LSFileQuarantineEnabled</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>LSUIElement</key>
    <string>1</string>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
"#
    )
}

#[cfg(target_os = "macos")]
fn ensure_framework_bundle_layout(
    source_framework_dir: &PathBuf,
    framework_dir: &PathBuf,
) -> Result<()> {
    // Already inside a complete app bundle: do not make Versions/A link back
    // to its own framework when reusing the bundle's runtime paths.
    if source_framework_dir.canonicalize().ok().is_some_and(|source| {
        framework_dir.canonicalize().ok().as_ref() == Some(&source)
    }) {
        return Ok(());
    }
    match std::fs::symlink_metadata(framework_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            std::fs::remove_file(framework_dir).map_err(|err| {
                Error::new(format!(
                    "failed to remove stale framework symlink {}: {err}",
                    framework_dir.display()
                ))
            })?;
        }
        Ok(metadata) if !metadata.file_type().is_dir() => {
            std::fs::remove_file(framework_dir).map_err(|err| {
                Error::new(format!(
                    "failed to remove stale framework path {}: {err}",
                    framework_dir.display()
                ))
            })?;
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Error::new(format!(
                "failed to inspect {}: {err}",
                framework_dir.display()
            )));
        }
    }

    std::fs::create_dir_all(framework_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            framework_dir.display()
        ))
    })?;
    let versions_dir = framework_dir.join("Versions");
    std::fs::create_dir_all(&versions_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            versions_dir.display()
        ))
    })?;

    ensure_symlink(source_framework_dir, &versions_dir.join("A"))?;
    ensure_symlink(&PathBuf::from("A"), &versions_dir.join("Current"))?;
    ensure_symlink(
        &PathBuf::from("Versions/Current/Chromium Embedded Framework"),
        &framework_dir.join("Chromium Embedded Framework"),
    )?;
    ensure_symlink(
        &PathBuf::from("Versions/Current/Libraries"),
        &framework_dir.join("Libraries"),
    )?;
    ensure_symlink(
        &PathBuf::from("Versions/Current/Resources"),
        &framework_dir.join("Resources"),
    )?;
    Ok(())
}

/// Returns the main CEF helper executable inside `Contents/Frameworks/` when all helper apps exist.
#[cfg(target_os = "macos")]
fn bundled_helper_executable(main_executable: &Path, framework_dir: &Path) -> Option<PathBuf> {
    let frameworks_dir = framework_dir.parent()?;
    let app_name = main_executable.file_stem()?.to_str()?;
    let mut main_helper = None;
    for (name_suffix, _) in HELPER_APP_SUFFIXES {
        let helper_name = format!("{app_name} Helper{name_suffix}");
        let helper_binary = frameworks_dir
            .join(format!("{helper_name}.app"))
            .join("Contents/MacOS")
            .join(&helper_name);
        if !helper_binary.is_file() {
            return None;
        }
        if main_helper.is_none() {
            main_helper = Some(helper_binary);
        }
    }
    main_helper
}

#[cfg(target_os = "macos")]
fn ensure_synthetic_app_bundle(
    runtime_paths: &RuntimePaths,
    main_executable: &PathBuf,
) -> Result<SyntheticAppBundle> {
    let app_name = main_executable
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("makepad-browser");
    let bundle_id = format!("dev.makepad.{}", bundle_id_component(app_name));

    // One bundle per distinct build of the executable, held in use by this
    // process (see `synthetic_bundle_root`, `hold_synthetic_bundle`). The
    // bundle's executable keeps the app's own name, so everything keyed by
    // that name (the CEF profile, the bundle id) stays as it was.
    let root_dir = synthetic_bundle_root(main_executable, app_name);
    std::fs::create_dir_all(&root_dir)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", root_dir.display())))?;
    hold_synthetic_bundle(&root_dir)?;
    let bundle_dir = root_dir.join(format!("{app_name}.app"));
    let contents_dir = bundle_dir.join("Contents");
    let macos_dir = contents_dir.join("MacOS");
    let resources_dir = contents_dir.join("Resources");
    let frameworks_dir = contents_dir.join("Frameworks");

    std::fs::create_dir_all(&macos_dir)
        .map_err(|err| Error::new(format!("failed to create {}: {err}", macos_dir.display())))?;
    std::fs::create_dir_all(&resources_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            resources_dir.display()
        ))
    })?;
    std::fs::create_dir_all(&frameworks_dir).map_err(|err| {
        Error::new(format!(
            "failed to create {}: {err}",
            frameworks_dir.display()
        ))
    })?;

    let framework_dir = frameworks_dir.join("Chromium Embedded Framework.framework");
    let main_bundle_executable = macos_dir.join(app_name);
    let main_info_plist = contents_dir.join("Info.plist");
    let main_pkginfo = contents_dir.join("PkgInfo");
    let log_file = root_dir.join("cef.log");

    copy_executable(main_executable, &main_bundle_executable, false)?;
    ensure_framework_bundle_layout(&runtime_paths.framework_dir, &framework_dir)?;

    write_if_changed(
        &main_info_plist,
        &main_bundle_info_plist(app_name, app_name, &bundle_id),
    )?;
    write_if_changed(&main_pkginfo, PKGINFO_CONTENTS)?;

    let mut helper_executable = None;
    for (name_suffix, bundle_id_suffix) in HELPER_APP_SUFFIXES {
        let helper_name = format!("{app_name} Helper{name_suffix}");
        let helper_bundle_id = format!("{bundle_id}.helper{bundle_id_suffix}");
        let helper_bundle_dir = frameworks_dir.join(format!("{helper_name}.app"));
        let helper_contents_dir = helper_bundle_dir.join("Contents");
        let helper_macos_dir = helper_contents_dir.join("MacOS");
        let helper_resources_dir = helper_contents_dir.join("Resources");
        let helper_info_plist = helper_contents_dir.join("Info.plist");
        let helper_pkginfo = helper_contents_dir.join("PkgInfo");
        let helper_binary = helper_macos_dir.join(&helper_name);

        std::fs::create_dir_all(&helper_macos_dir).map_err(|err| {
            Error::new(format!(
                "failed to create {}: {err}",
                helper_macos_dir.display()
            ))
        })?;
        std::fs::create_dir_all(&helper_resources_dir).map_err(|err| {
            Error::new(format!(
                "failed to create {}: {err}",
                helper_resources_dir.display()
            ))
        })?;

        // current_exe is the standalone app, or the Relax loader hosting it.
        // Both dispatch --type= before any application/loader initialization.
        copy_executable(main_executable, &helper_binary, true)?;
        write_if_changed(
            &helper_info_plist,
            &helper_bundle_info_plist(&helper_name, &helper_name, &helper_bundle_id),
        )?;
        write_if_changed(&helper_pkginfo, PKGINFO_CONTENTS)?;

        if helper_executable.is_none() {
            helper_executable = Some(helper_binary);
        }
    }
    let helper_executable =
        helper_executable.ok_or_else(|| Error::new("failed to create CEF helper bundle"))?;

    Ok(SyntheticAppBundle {
        bundle_dir,
        framework_dir,
        helper_executable,
        log_file,
    })
}

/// Where the synthetic bundles live, one directory each.
#[cfg(target_os = "macos")]
fn synthetic_bundle_base() -> PathBuf {
    env::temp_dir().join("makepad-cef").join("bundle")
}

/// The file every process running from (or about to run from) a synthetic
/// bundle holds a shared lock on; a bundle nobody holds is not in use.
#[cfg(target_os = "macos")]
const SYNTHETIC_BUNDLE_LOCK: &str = "bundle.lock";

/// The directory of `main_executable`'s synthetic bundle. Already running
/// from one, it is that one's. Otherwise it is named for this exact build:
/// the executable's canonical path, size and modification time. Two builds
/// (a copy elsewhere, a rebuild) launched together each get their own, so
/// neither replaces the other's executable while it starts or runs.
#[cfg(target_os = "macos")]
fn synthetic_bundle_root(main_executable: &Path, app_name: &str) -> PathBuf {
    let base = synthetic_bundle_base();
    let inside = main_executable
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .and_then(Path::parent)
        .filter(|root| {
            is_running_inside_app_bundle(&main_executable.to_path_buf())
                && root.parent().and_then(|parent| parent.canonicalize().ok()) == base.canonicalize().ok()
        });
    if let Some(root) = inside {
        return root.to_path_buf();
    }
    let canonical = main_executable.canonicalize().unwrap_or_else(|_| main_executable.to_path_buf());
    let metadata = std::fs::metadata(&canonical).ok();
    let modified_ns = metadata
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    let len = metadata.as_ref().map_or(0, |metadata| metadata.len());
    base.join(format!(
        "{app_name}-{:016x}",
        build_key(&canonical.to_string_lossy(), len, modified_ns)
    ))
}

/// FNV-1a over a build's identity: stable across processes and compilers,
/// unlike std's hasher.
#[cfg(target_os = "macos")]
fn build_key(path: &str, len: u64, modified_ns: u128) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = path
        .bytes()
        .chain(len.to_le_bytes())
        .chain(modified_ns.to_le_bytes());
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Held shared locks on the synthetic bundles this process runs from.
#[cfg(target_os = "macos")]
static HELD_BUNDLES: Mutex<Vec<(PathBuf, std::fs::File)>> = Mutex::new(Vec::new());

/// Mark the bundle at `root` in use for the rest of this process. A cleanup
/// that removed the bundle between opening its lock and taking it leaves
/// the lock file unlinked: then the bundle is made again.
#[cfg(target_os = "macos")]
fn hold_synthetic_bundle(root: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut held = HELD_BUNDLES.lock().unwrap();
    if held.iter().any(|(path, _)| path == root) {
        return Ok(());
    }
    let lock_path = root.join(SYNTHETIC_BUNDLE_LOCK);
    loop {
        std::fs::create_dir_all(root)
            .map_err(|err| Error::new(format!("failed to create {}: {err}", root.display())))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| Error::new(format!("failed to open {}: {err}", lock_path.display())))?;
        file.lock_shared()
            .map_err(|err| Error::new(format!("failed to lock {}: {err}", lock_path.display())))?;
        let same = match (file.metadata(), std::fs::metadata(&lock_path)) {
            (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
            _ => false,
        };
        if same {
            held.push((root.to_path_buf(), file));
            return Ok(());
        }
    }
}

/// Whether `name` is a directory name `synthetic_bundle_root` makes: an
/// app name, a dash and sixteen hex digits.
#[cfg(target_os = "macos")]
fn is_keyed_bundle_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(app, key)| {
        !app.is_empty() && key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Remove the keyed synthetic bundles no process holds (older builds, and
/// builds whose processes all ended), except `keep`. A bundle is removed
/// only while this process holds its lock exclusively, so a process
/// starting from it waits and then makes it again. Bundles of the older
/// unkeyed layout carry no lock and are never touched.
#[cfg(target_os = "macos")]
fn remove_unused_synthetic_bundles(keep: &Path) {
    let Ok(entries) = std::fs::read_dir(synthetic_bundle_base()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep || !entry.file_name().to_str().is_some_and(is_keyed_bundle_name) {
            continue;
        }
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(lock) = std::fs::OpenOptions::new().read(true).write(true).open(path.join(SYNTHETIC_BUNDLE_LOCK)) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => makepad_error_log::trace!("cef", "removed unused synthetic bundle {}", path.display()),
                Err(err) => makepad_error_log::trace!("cef", "could not remove {}: {err}", path.display()),
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn is_running_inside_app_bundle(executable: &PathBuf) -> bool {
    let Some(macos_dir) = executable.parent() else {
        return false;
    };
    let Some(contents_dir) = macos_dir.parent() else {
        return false;
    };
    let Some(bundle_dir) = contents_dir.parent() else {
        return false;
    };
    macos_dir.file_name().and_then(|value| value.to_str()) == Some("MacOS")
        && contents_dir.file_name().and_then(|value| value.to_str()) == Some("Contents")
        && bundle_dir.extension().and_then(|value| value.to_str()) == Some("app")
}


pub fn initialize() -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    return ensure_initialized();
    #[cfg(target_os = "macos")]
    on_cef_thread(|| {
        if let Err(error) = ensure_initialized() {
            *INITIALIZATION_ERROR.lock().unwrap() = Some(error.to_string());
            say!("[makepad-cef] initialize: {error}");
        }
    })
}

/// Queues platform preparation on the HAL main thread on macOS: the existing NSApp becomes
/// the CEF-aware subclass without replacing its delegate, and the external pump is installed. The heavy `cef_initialize` (subprocess
/// spawn, GPU bring-up) is left to `initialize()` / the first `Browser::new`,
/// so a window can be on screen first.
pub fn prepare() -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    return platform_prepare();
    #[cfg(target_os = "macos")]
    {
        // Loading the framework swaps the process allocator (a library constructor, see
        // makepad-alloc-epoch): a free on another thread inside that window crashes the process.
        // Under the HAL the app thread runs next to the HAL's main thread, so the load happens
        // here, at the start of the app thread before any other thread allocates, never later
        // on the main thread beside a running app.
        runtime()?;
        on_cef_thread(|| {
            if let Err(error) = platform_prepare() {
                *INITIALIZATION_ERROR.lock().unwrap() = Some(error.to_string());
                say!("[makepad-cef] prepare: {error}");
            }
        })
    }
}

/// True once `cef_initialize` has run.
pub fn is_initialized() -> bool {
    RUNTIME.get().and_then(|runtime| runtime.as_ref().ok())
        .is_some_and(|runtime| runtime.state.lock().unwrap().initialized)
}

impl SharedBrowserState {
    fn new(width: usize, height: usize, scale_factor: f32) -> Self {
        let scale_factor = scale_factor.max(0.1);
        Self {
            view: Mutex::new(ViewState {
                width: ((width.max(1) as f32 / scale_factor).round() as usize).max(1),
                height: ((height.max(1) as f32 / scale_factor).round() as usize).max(1),
                scale_factor,
            }),
            frame: Mutex::new(None),
            editable_focus: AtomicBool::new(false),
            ..Default::default()
        }
    }

    fn new_popup(
        logical_width: usize,
        logical_height: usize,
        scale_factor: f32,
        parent: Arc<SharedBrowserState>,
        accelerated: bool,
    ) -> Self {
        Self {
            view: Mutex::new(ViewState {
                width: logical_width.max(1),
                height: logical_height.max(1),
                scale_factor: scale_factor.max(0.1),
            }),
            popup_parent: Mutex::new(Some((parent, accelerated))),
            accelerated: AtomicBool::new(accelerated),
            ..Default::default()
        }
    }

    fn view(&self) -> ViewState {
        *self.view.lock().unwrap()
    }

    /// `width`/`height` are the PIXEL size of the surface; CEF's view rect is
    /// in device-independent points and it multiplies by
    /// `device_scale_factor` itself, so the stored view is the logical size.
    /// (Reporting pixels here made CEF paint at scale² — 5120x3008 for a
    /// 2560-pixel-wide view on a 2x display.)
    fn update_view(&self, width: usize, height: usize, scale_factor: f32) {
        let scale_factor = scale_factor.max(0.1);
        *self.view.lock().unwrap() = ViewState {
            width: ((width.max(1) as f32 / scale_factor).round() as usize).max(1),
            height: ((height.max(1) as f32 / scale_factor).round() as usize).max(1),
            scale_factor,
        };
    }

    fn set_frame(&self, frame: CapturedFrame) {
        *self.frame.lock().unwrap() = Some(frame);
    }

    fn try_take_frame(&self) -> Option<CapturedFrame> {
        let frame = self.frame.try_lock().ok()?.take()?;
        // A queued paint from the previous document cannot be relabeled as
        // content from a navigation that committed before the UI drained it.
        (frame.timestamp.navigation_epoch == self.navigation_epoch.load(Ordering::Acquire))
            .then_some(frame)
    }

    fn capture_timestamp(&self, navigation_epoch: u64) -> CaptureTimestamp {
        let callback_elapsed_ns = self.capture_clock.0.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        let callback_unix_ms = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(time) => time.as_millis().min(i64::MAX as u128) as i64,
            Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
        };
        CaptureTimestamp { callback_unix_ms, callback_elapsed_ns, navigation_epoch }
    }

    fn editable_focus(&self) -> bool {
        self.editable_focus.load(Ordering::Acquire)
    }

    fn set_editable_focus(&self, editable_focus: bool) {
        self.editable_focus.store(editable_focus, Ordering::Release);
    }

    fn update_nav(&self, f: impl FnOnce(&mut NavState)) {
        {
            let mut nav = self.nav.lock().unwrap();
            f(&mut nav);
        }
        self.nav_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn nav(&self) -> NavState {
        self.nav.lock().unwrap().clone()
    }
}

unsafe fn release_ref_counted(base: *mut ffi::cef_base_ref_counted_t) {
    if let Some(release) = (*base).release {
        release(base);
    }
}

/// Structs CEF passes INTO a callback arrive with one reference that belongs
/// to the callee (libcef_dll's `CppToC::Wrap` adds it "to be released once
/// the structure arrives on the other side"); every handler releases what it
/// receives. Structs we pass INTO CEF transfer our reference the same way.
unsafe fn release_param<T>(param: *mut T) {
    if !param.is_null() {
        release_ref_counted(param as *mut ffi::cef_base_ref_counted_t);
    }
}

unsafe extern "system" fn client_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let client = self_ as *mut ClientHandler;
    (*client).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn client_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let client = self_ as *mut ClientHandler;
    if (*client).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        if !(*client).render_handler.is_null() {
            release_ref_counted(&mut (*(*client).render_handler).cef_render_handler.base as *mut _);
        }
        if !(*client).display_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).display_handler).cef_display_handler.base as *mut _,
            );
        }
        if !(*client).load_handler.is_null() {
            release_ref_counted(&mut (*(*client).load_handler).cef_load_handler.base as *mut _);
        }
        if !(*client).life_span_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).life_span_handler).cef_life_span_handler.base as *mut _,
            );
        }
        if !(*client).request_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).request_handler).cef_request_handler.base as *mut _,
            );
        }
        if !(*client).context_menu_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).context_menu_handler).cef_context_menu_handler.base as *mut _,
            );
        }
        if !(*client).dialog_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).dialog_handler).cef_dialog_handler.base as *mut _,
            );
        }
        if !(*client).download_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).download_handler).cef_download_handler.base as *mut _,
            );
        }
        if !(*client).drag_handler.is_null() {
            release_ref_counted(&mut (*(*client).drag_handler).cef_drag_handler.base as *mut _);
        }
        if !(*client).jsdialog_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).jsdialog_handler).cef_jsdialog_handler.base as *mut _,
            );
        }
        if !(*client).permission_handler.is_null() {
            release_ref_counted(
                &mut (*(*client).permission_handler).cef_permission_handler.base as *mut _,
            );
        }
        if !(*client).audio_handler.is_null() {
            release_ref_counted(&mut (*(*client).audio_handler).cef_audio_handler.base as *mut _);
        }
        drop(Box::from_raw(client));
        1
    } else {
        0
    }
}

unsafe extern "system" fn client_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let client = self_ as *mut ClientHandler;
    ((*client).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn client_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let client = self_ as *mut ClientHandler;
    ((*client).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn render_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let render = self_ as *mut RenderHandler;
    (*render).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn render_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let render = self_ as *mut RenderHandler;
    if (*render).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(render));
        1
    } else {
        0
    }
}

unsafe extern "system" fn render_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let render = self_ as *mut RenderHandler;
    ((*render).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn render_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let render = self_ as *mut RenderHandler;
    ((*render).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn browser_process_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut BrowserProcessHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn browser_process_release(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut BrowserProcessHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn browser_process_has_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut BrowserProcessHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn browser_process_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut BrowserProcessHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

/// Another process started CEF on this process's profile (the same
/// `root_cache_path`): Chromium's process singleton forwarded its launch here
/// and that process exits. Unhandled, Chromium's default is to open a new
/// Chrome-styled NATIVE browser window in this process — a full Chromium
/// window beside an embedder whose browsers are all windowless. Every
/// browser here is the embedder's own, so the relaunch is handled by doing
/// nothing; `profile_root_cache_path` keeps a second instance off a profile
/// that is in use, so this is only the last line.
unsafe extern "system" fn browser_process_on_already_running_app_relaunch(
    _self: *mut ffi::cef_browser_process_handler_t,
    _command_line: *mut ffi::cef_command_line_t,
    _current_directory: *const ffi::cef_string_t,
) -> c_int {
    say!("CEF: another process tried to start on this profile; no browser window opened for it");
    1
}

unsafe extern "system" fn browser_process_on_schedule_message_pump_work(
    _self: *mut ffi::cef_browser_process_handler_t,
    delay_ms: i64,
) {
    schedule_pump_work(delay_ms);
}

fn generate_popup_token() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = u128::from(COUNTER.fetch_add(1, Ordering::Relaxed));
        let pid = u128::from(std::process::id());
        let val = nanos ^ (seq << 64) ^ (pid << 32);
        bytes = val.to_ne_bytes();
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

unsafe extern "system" fn app_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let app = self_ as *mut AppHandler;
    (*app).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn app_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let app = self_ as *mut AppHandler;
    if (*app).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        if !(*app).browser_process_handler.is_null() {
            release_ref_counted(
                &mut (*(*app).browser_process_handler)
                    .cef_browser_process_handler
                    .base as *mut _,
            );
        }
        drop(Box::from_raw(app));
        1
    } else {
        0
    }
}

unsafe extern "system" fn app_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let app = self_ as *mut AppHandler;
    ((*app).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn app_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let app = self_ as *mut AppHandler;
    ((*app).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn app_get_browser_process_handler(
    self_: *mut ffi::cef_app_t,
) -> *mut ffi::cef_browser_process_handler_t {
    let app = self_ as *mut AppHandler;
    let handler = (*app).browser_process_handler;
    if handler.is_null() {
        return ptr::null_mut();
    }
    let base = &mut (*handler).cef_browser_process_handler.base as *mut ffi::cef_base_ref_counted_t;
    if let Some(add_ref) = (*base).add_ref {
        add_ref(base);
    }
    &mut (*handler).cef_browser_process_handler
}

unsafe extern "system" fn app_on_before_command_line_processing(
    _self: *mut ffi::cef_app_t,
    process_type: *const ffi::cef_string_t,
    command_line: *mut ffi::cef_command_line_t,
) {
    if command_line.is_null() {
        return;
    }
    let Ok(runtime) = runtime() else {
        return;
    };
    if process_type.is_null() || (*process_type).length == 0 {
        if let (Ok(name), Ok(value)) = (
            CefString::new(&runtime.api, "remote-allow-origins"),
            CefString::new(&runtime.api, "*"),
        ) {
            let name_raw = name.raw();
            let value_raw = value.raw();
            if let Some(append_switch_with_value) = (*command_line).append_switch_with_value {
                append_switch_with_value(command_line, &name_raw, &value_raw);
            }
        }
    }
    #[cfg(target_os = "linux")]
    let _ = (runtime, process_type);
    #[cfg(target_os = "macos")]
    {
        let _ = process_type;
        let Ok(switch_name) = CefString::new(&runtime.api, MOCK_KEYCHAIN_SWITCH) else {
            return;
        };
        let switch_name_raw = switch_name.raw();
        if let Some(append_switch) = (*command_line).append_switch {
            append_switch(command_line, &switch_name_raw);
        }
    }
    // Windows CEF parses `GetCommandLineW` itself, so the switches unix
    // hands over in argv are appended here — browser process only (an empty
    // process type); Chromium forwards what its subprocesses need.
    #[cfg(windows)]
    {
        if !process_type.is_null() && (*process_type).length > 0 {
            return;
        }
        for switch in chromium_switches() {
            append_chromium_switch(&runtime.api, command_line, &switch, false);
        }
        for switch in extra_chromium_switches() {
            append_chromium_switch(&runtime.api, command_line, &switch, true);
        }
    }
}

/// `--name=value` → `("name", Some("value"))`, `--name` → `("name", None)`;
/// the first `=` splits, so a value may hold its own.
#[cfg_attr(not(windows), allow(dead_code))]
fn split_switch(switch: &str) -> (&str, Option<&str>) {
    let body = switch.trim_start_matches('-');
    match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    }
}

/// `--name` / `--name=value` onto a CEF command line; `replace` overrides a
/// switch already present (the defaults never do — the command line wins).
#[cfg(windows)]
unsafe fn append_chromium_switch(
    api: &CefApi,
    command_line: *mut ffi::cef_command_line_t,
    switch: &str,
    replace: bool,
) {
    let (name, value) = split_switch(switch);
    let Ok(name) = CefString::new(api, name) else {
        return;
    };
    let name_raw = name.raw();
    if !replace {
        if let Some(has_switch) = (*command_line).has_switch {
            if has_switch(command_line, &name_raw) != 0 {
                return;
            }
        }
    }
    match value {
        Some(value) => {
            let Ok(value) = CefString::new(api, value) else {
                return;
            };
            let value_raw = value.raw();
            if let Some(append_switch_with_value) = (*command_line).append_switch_with_value {
                append_switch_with_value(command_line, &name_raw, &value_raw);
            }
        }
        None => {
            if let Some(append_switch) = (*command_line).append_switch {
                append_switch(command_line, &name_raw);
            }
        }
    }
}

unsafe extern "system" fn client_null_handler(_self: *mut ffi::cef_client_t) -> *mut c_void {
    ptr::null_mut()
}

unsafe extern "system" fn client_get_render_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut ffi::cef_render_handler_t {
    let client = self_ as *mut ClientHandler;
    let render = (*client).render_handler;
    if !render.is_null() {
        let base = &mut (*render).cef_render_handler.base as *mut ffi::cef_base_ref_counted_t;
        if let Some(add_ref) = (*base).add_ref {
            add_ref(base);
        }
        return &mut (*render).cef_render_handler;
    }
    ptr::null_mut()
}

unsafe extern "system" fn client_get_display_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).display_handler) as *mut c_void
}

unsafe extern "system" fn client_get_load_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).load_handler) as *mut c_void
}

unsafe extern "system" fn client_get_life_span_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).life_span_handler) as *mut c_void
}

unsafe extern "system" fn client_get_request_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).request_handler) as *mut c_void
}

unsafe extern "system" fn client_get_context_menu_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).context_menu_handler) as *mut c_void
}

unsafe extern "system" fn client_get_dialog_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).dialog_handler) as *mut c_void
}

unsafe extern "system" fn client_get_download_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).download_handler) as *mut c_void
}

unsafe extern "system" fn client_get_drag_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    add_ref_and_return((*client).drag_handler) as *mut c_void
}

/// JavaScript dialogs (`alert`, `confirm`, `prompt`, "leave this page?")
/// never become native windows: CEF's default for them is a native panel
/// of its own, shown on screen even for a windowless browser in a hidden
/// app, and modal to the page until someone answers it. One handler serves
/// every browser; it holds no state.
unsafe extern "system" fn client_get_jsdialog_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    let handler = (*client).jsdialog_handler;
    if handler.is_null() {
        return ptr::null_mut();
    }
    if let Some(add_ref) = (*handler).cef_jsdialog_handler.base.add_ref {
        add_ref(&mut (*handler).cef_jsdialog_handler.base);
    }
    handler as *mut c_void
}

unsafe extern "system" fn jsdialog_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut JsDialogHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn jsdialog_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut JsDialogHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn jsdialog_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut JsDialogHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn jsdialog_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut JsDialogHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

impl JsDialogHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut JsDialogHandler {
        Box::into_raw(Box::new(Self {
            cef_jsdialog_handler: ffi::cef_jsdialog_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_jsdialog_handler_t>(),
                    add_ref: Some(jsdialog_add_ref),
                    release: Some(jsdialog_release),
                    has_one_ref: Some(jsdialog_has_one_ref),
                    has_at_least_one_ref: Some(jsdialog_has_at_least_one_ref),
                },
                on_jsdialog: Some(jsdialog_on_jsdialog),
                on_before_unload_dialog: Some(jsdialog_on_before_unload_dialog),
                on_reset_dialog_state: Some(jsdialog_on_reset_dialog_state),
                on_dialog_closed: Some(jsdialog_on_dialog_closed),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn jsdialog_on_jsdialog(
    self_: *mut ffi::cef_jsdialog_handler_t,
    browser: *mut ffi::cef_browser_t,
    origin_url: *const ffi::cef_string_t,
    dialog_type: ffi::cef_jsdialog_type_t,
    message_text: *const ffi::cef_string_t,
    default_prompt_text: *const ffi::cef_string_t,
    callback: *mut ffi::cef_jsdialog_callback_t,
    suppress_message: *mut c_int,
) -> c_int {
    release_param(browser);
    if self_.is_null() || callback.is_null() {
        release_param(callback);
        if !suppress_message.is_null() {
            *suppress_message = 1;
        }
        return 0;
    }
    let kind = match dialog_type {
        ffi::JSDIALOGTYPE_ALERT => JsDialogKind::Alert,
        ffi::JSDIALOGTYPE_CONFIRM => JsDialogKind::Confirm,
        ffi::JSDIALOGTYPE_PROMPT => JsDialogKind::Prompt,
        _ => {
            release_param(callback);
            if !suppress_message.is_null() {
                *suppress_message = 1;
            }
            return 0;
        }
    };
    let handler = self_ as *mut JsDialogHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::Relaxed) + 1;
    state
        .pending_js_dialogs
        .lock()
        .unwrap()
        .insert(request_id, callback as usize);
    state.js_dialog_requests.lock().unwrap().push(JsDialogRequest {
        request_id,
        kind,
        origin_url: cef_string_to_string(origin_url),
        message: cef_string_to_string(message_text),
        default_prompt: cef_string_to_string(default_prompt_text),
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn jsdialog_on_before_unload_dialog(
    self_: *mut ffi::cef_jsdialog_handler_t,
    browser: *mut ffi::cef_browser_t,
    message_text: *const ffi::cef_string_t,
    _is_reload: c_int,
    callback: *mut ffi::cef_jsdialog_callback_t,
) -> c_int {
    release_param(browser);
    if self_.is_null() || callback.is_null() {
        release_param(callback);
        return 0;
    }
    let handler = self_ as *mut JsDialogHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let origin_url = state.nav.lock().unwrap().url.clone();
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::Relaxed) + 1;
    state
        .pending_js_dialogs
        .lock()
        .unwrap()
        .insert(request_id, callback as usize);
    state.js_dialog_requests.lock().unwrap().push(JsDialogRequest {
        request_id,
        kind: JsDialogKind::BeforeUnload,
        origin_url,
        message: cef_string_to_string(message_text),
        default_prompt: String::new(),
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn jsdialog_on_reset_dialog_state(
    self_: *mut ffi::cef_jsdialog_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    release_param(browser);
    if !self_.is_null() {
        let handler = self_ as *mut JsDialogHandler;
        let state: &SharedBrowserState = &(*handler).state;
        for (_, raw) in state.pending_js_dialogs.lock().unwrap().drain() {
            if raw != 0 {
                release_ref_counted(raw as *mut ffi::cef_base_ref_counted_t);
            }
        }
    }
}

unsafe extern "system" fn jsdialog_on_dialog_closed(
    self_: *mut ffi::cef_jsdialog_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    jsdialog_on_reset_dialog_state(self_, browser);
}

unsafe extern "system" fn client_get_permission_handler(
    self_: *mut ffi::cef_client_t,
) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    let handler = (*client).permission_handler;
    if handler.is_null() {
        return ptr::null_mut();
    }
    if let Some(add_ref) = (*handler).cef_permission_handler.base.add_ref {
        add_ref(&mut (*handler).cef_permission_handler.base);
    }
    handler as *mut c_void
}

unsafe extern "system" fn permission_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut PermissionHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn permission_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut PermissionHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn permission_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut PermissionHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn permission_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut PermissionHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

impl PermissionHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut PermissionHandler {
        Box::into_raw(Box::new(Self {
            cef_permission_handler: ffi::cef_permission_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_permission_handler_t>(),
                    add_ref: Some(permission_add_ref),
                    release: Some(permission_release),
                    has_one_ref: Some(permission_has_one_ref),
                    has_at_least_one_ref: Some(permission_has_at_least_one_ref),
                },
                on_request_media_access_permission: Some(
                    permission_on_request_media_access_permission,
                ),
                on_show_permission_prompt: Some(permission_on_show_permission_prompt),
                on_dismiss_permission_prompt: Some(permission_on_dismiss_permission_prompt),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn permission_on_request_media_access_permission(
    self_: *mut ffi::cef_permission_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    requesting_origin: *const ffi::cef_string_t,
    requested_permissions: u32,
    callback: *mut ffi::cef_media_access_callback_t,
) -> c_int {
    release_param(browser);
    release_param(frame);
    if self_.is_null() || callback.is_null() {
        release_param(callback);
        return 0;
    }
    let mut permissions = 0u32;
    if (requested_permissions & ffi::CEF_MEDIA_PERMISSION_DEVICE_VIDEO_CAPTURE) != 0 {
        permissions |= SITE_PERMISSION_CAMERA;
    }
    if (requested_permissions & ffi::CEF_MEDIA_PERMISSION_DEVICE_AUDIO_CAPTURE) != 0 {
        permissions |= SITE_PERMISSION_MICROPHONE;
    }
    if (requested_permissions
        & (ffi::CEF_MEDIA_PERMISSION_DESKTOP_AUDIO_CAPTURE
            | ffi::CEF_MEDIA_PERMISSION_DESKTOP_VIDEO_CAPTURE))
        != 0
    {
        permissions |= SITE_PERMISSION_DESKTOP_CAPTURE;
    }
    if permissions == 0 {
        if let Some(cancel) = (*callback).cancel {
            cancel(callback);
        }
        release_param(callback);
        return 1;
    }
    let handler = self_ as *mut PermissionHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::Relaxed) + 1;
    state.pending_permissions.lock().unwrap().insert(
        request_id,
        PendingPermission::Media {
            callback: callback as usize,
            requested: requested_permissions,
        },
    );
    state
        .permission_requests
        .lock()
        .unwrap()
        .push(SitePermissionRequest {
            request_id,
            origin: cef_string_to_string(requesting_origin),
            permissions,
        });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn permission_on_show_permission_prompt(
    self_: *mut ffi::cef_permission_handler_t,
    browser: *mut ffi::cef_browser_t,
    prompt_id: u64,
    requesting_origin: *const ffi::cef_string_t,
    requested_permissions: u32,
    callback: *mut ffi::cef_permission_prompt_callback_t,
) -> c_int {
    release_param(browser);
    if self_.is_null() || callback.is_null() {
        release_param(callback);
        return 0;
    }
    if requested_permissions == ffi::CEF_PERMISSION_TYPE_NOTIFICATIONS {
        if let Some(cont) = (*callback).cont {
            cont(callback, ffi::CEF_PERMISSION_RESULT_ACCEPT);
        }
        release_param(callback);
        return 1;
    }
    let mut permissions = 0u32;
    if (requested_permissions
        & (ffi::CEF_PERMISSION_TYPE_CAMERA_STREAM | ffi::CEF_PERMISSION_TYPE_CAMERA_PAN_TILT_ZOOM))
        != 0
    {
        permissions |= SITE_PERMISSION_CAMERA;
    }
    if (requested_permissions & ffi::CEF_PERMISSION_TYPE_MIC_STREAM) != 0 {
        permissions |= SITE_PERMISSION_MICROPHONE;
    }
    if (requested_permissions & ffi::CEF_PERMISSION_TYPE_GEOLOCATION) != 0 {
        permissions |= SITE_PERMISSION_GEOLOCATION;
    }
    if permissions == 0 {
        permissions = SITE_PERMISSION_OTHER;
    }
    let handler = self_ as *mut PermissionHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::Relaxed) + 1;
    state.pending_permissions.lock().unwrap().insert(
        request_id,
        PendingPermission::Prompt {
            callback: callback as usize,
            prompt_id,
        },
    );
    state
        .permission_requests
        .lock()
        .unwrap()
        .push(SitePermissionRequest {
            request_id,
            origin: cef_string_to_string(requesting_origin),
            permissions,
        });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn permission_on_dismiss_permission_prompt(
    self_: *mut ffi::cef_permission_handler_t,
    browser: *mut ffi::cef_browser_t,
    prompt_id: u64,
    _result: ffi::cef_permission_request_result_t,
) {
    release_param(browser);
    if self_.is_null() {
        return;
    }
    let handler = self_ as *mut PermissionHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let mut pending = state.pending_permissions.lock().unwrap();
    let remove_id = pending.iter().find_map(|(&id, item)| match item {
        PendingPermission::Prompt { prompt_id: p, .. } if *p == prompt_id => Some(id),
        _ => None,
    });
    if let Some(id) = remove_id {
        if let Some(PendingPermission::Prompt { callback, .. }) = pending.remove(&id) {
            if callback != 0 {
                release_ref_counted(callback as *mut ffi::cef_base_ref_counted_t);
            }
        }
    }
}

/// Null unless the embedder enabled capture on this browser. CEF asks each
/// time the page becomes audible, and a null answer leaves the page playing
/// through the system device, exactly as it does with no handler bound.
unsafe extern "system" fn client_get_audio_handler(self_: *mut ffi::cef_client_t) -> *mut c_void {
    let client = self_ as *mut ClientHandler;
    let audio = (*client).audio_handler;
    if audio.is_null() {
        return ptr::null_mut();
    }
    let enabled = audio_tap(&mut (*audio).cef_audio_handler)
        .is_some_and(|tap| tap.enabled.load(Ordering::Acquire));
    if !enabled {
        return ptr::null_mut();
    }
    add_ref_and_return(audio) as *mut c_void
}

/// The capture state behind a handler CEF passed back, once capture has been
/// enabled on its browser.
unsafe fn audio_tap<'a>(self_: *mut ffi::cef_audio_handler_t) -> Option<&'a AudioTap> {
    let handler = &*(self_ as *mut AudioHandler);
    handler.state.audio.get()
}

/// UI thread. CEF pre-fills `params` with its defaults; returning 1 starts a
/// loopback capture of the page in the embedder's format, and Chromium mutes
/// the page's own output for as long as that capture runs.
unsafe extern "system" fn audio_get_parameters(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    params: *mut ffi::cef_audio_parameters_t,
) -> c_int {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return 0;
    };
    if params.is_null() || !tap.enabled.load(Ordering::Acquire) {
        return 0;
    }
    (*params).channel_layout = if tap.want_channels.load(Ordering::Acquire) == 1 {
        ffi::CEF_CHANNEL_LAYOUT_MONO
    } else {
        ffi::CEF_CHANNEL_LAYOUT_STEREO
    };
    (*params).sample_rate = tap.want_sample_rate.load(Ordering::Acquire) as c_int;
    (*params).frames_per_buffer = tap.want_frames_per_buffer.load(Ordering::Acquire) as c_int;
    1
}

/// Capture thread.
unsafe extern "system" fn audio_on_stream_started(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    params: *const ffi::cef_audio_parameters_t,
    channels: c_int,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    let state = &(*(self_ as *mut AudioHandler)).state;
    tap.navigation_epoch.store(state.navigation_epoch.load(Ordering::Acquire), Ordering::Release);
    if !params.is_null() {
        let params = &*params;
        tap.sample_rate
            .store(params.sample_rate.max(0) as u32, Ordering::Release);
        tap.channel_layout
            .store(params.channel_layout as u32, Ordering::Release);
        tap.frames_per_buffer
            .store(params.frames_per_buffer.max(0) as u32, Ordering::Release);
    }
    tap.channels.store(channels.max(0) as u32, Ordering::Release);
    tap.epoch.fetch_add(1, Ordering::AcqRel);
    tap.streaming.store(true, Ordering::Release);
    // A full queue loses this; the packets carry the epoch, and the drain
    // makes the event up again from the atomics above.
    let _ = tap.events.try_send(AudioEvent::Started(tap.format()));
}

/// Chromium stamps audio packets on its `TimeTicks` clock (time since boot,
/// in milliseconds), not on the Unix clock its callers and our frame stamps
/// use: measured 681593465 for a packet captured at Unix 1791865212859 ms.
/// Moved onto the Unix clock here, against this callback's own Unix time and
/// the ticks clock read now (Chromium's mac `TimeTicks` is
/// `mach_absolute_time`). A value already near the Unix time is kept.
fn unix_pts_ms(pts: i64, unix_now_ms: i64) -> i64 {
    const YEAR_MS: i64 = 365 * 24 * 3600 * 1000;
    if (unix_now_ms - pts).abs() < YEAR_MS {
        return pts;
    }
    match ticks_now_ms() {
        Some(ticks) => pts + (unix_now_ms - ticks),
        None => pts,
    }
}

#[cfg(target_os = "macos")]
fn ticks_now_ms() -> Option<i64> {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let mut base = Timebase { numer: 0, denom: 0 };
    if unsafe { mach_timebase_info(&mut base) } != 0 || base.denom == 0 {
        return None;
    }
    let ns = unsafe { mach_absolute_time() } as u128 * base.numer as u128 / base.denom as u128;
    Some((ns / 1_000_000) as i64)
}

/// Linux: Chromium's `TimeTicks` is `CLOCK_MONOTONIC`.
#[cfg(target_os = "linux")]
fn ticks_now_ms() -> Option<i64> {
    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }
    extern "C" {
        fn clock_gettime(clock: c_int, out: *mut Timespec) -> c_int;
    }
    const CLOCK_MONOTONIC: c_int = 1;
    let mut now = Timespec { sec: 0, nsec: 0 };
    if unsafe { clock_gettime(CLOCK_MONOTONIC, &mut now) } != 0 {
        return None;
    }
    Some(now.sec * 1000 + now.nsec / 1_000_000)
}

/// Windows: Chromium's `TimeTicks` is the performance counter (QPC), which the HAL clock reads
/// as absolute nanoseconds.
#[cfg(windows)]
fn ticks_now_ms() -> Option<i64> {
    Some((makepad_hal::clock::raw_ns() / 1_000_000) as i64)
}

/// Capture thread, once per packet: `data` is one plane of `frames` f32 per
/// channel. Interleaved into a recycled buffer and handed over without ever
/// waiting; a packet the embedder has no room for is dropped and counted.
unsafe extern "system" fn audio_on_stream_packet(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    data: *const *const f32,
    frames: c_int,
    pts: i64,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    let state = &(*(self_ as *mut AudioHandler)).state;
    let capture = state.capture_timestamp(tap.navigation_epoch.load(Ordering::Acquire));
    if !tap.enabled.load(Ordering::Acquire) || data.is_null() || frames <= 0 {
        return;
    }
    let frames = frames as usize;
    let channels = tap.channels.load(Ordering::Acquire) as usize;
    if channels == 0 {
        return;
    }
    let dropped = |tap: &AudioTap| {
        tap.dropped_packets.fetch_add(1, Ordering::Relaxed);
        tap.dropped_frames.fetch_add(frames as u64, Ordering::Relaxed);
    };
    let Ok(mut side) = tap.capture.try_lock() else {
        dropped(tap);
        return;
    };
    let mut samples = match side.held.take() {
        Some(samples) => samples,
        None => match side.spare.try_recv() {
            Ok(samples) => samples,
            Err(_) => {
                tap.pool_misses.fetch_add(1, Ordering::Relaxed);
                Vec::new()
            }
        },
    };
    samples.clear();
    samples.resize(frames * channels, 0.0);
    for channel in 0..channels {
        let plane = *data.add(channel);
        if plane.is_null() {
            continue;
        }
        let plane = slice::from_raw_parts(plane, frames);
        for (frame, sample) in plane.iter().enumerate() {
            samples[frame * channels + channel] = *sample;
        }
    }
    let packet = AudioPacket {
        epoch: tap.epoch.load(Ordering::Acquire),
        channels: channels as u32,
        frames,
        pts_ms: unix_pts_ms(pts, capture.callback_unix_ms),
        capture,
        samples,
    };
    match tap.events.try_send(AudioEvent::Packet(packet)) {
        Ok(()) => {
            tap.packets.fetch_add(1, Ordering::Relaxed);
        }
        Err(TrySendError::Full(event)) | Err(TrySendError::Disconnected(event)) => {
            dropped(tap);
            // Kept for the next packet, so an overflow frees nothing here.
            if let AudioEvent::Packet(packet) = event {
                side.held = Some(packet.samples);
            }
        }
    }
}

/// UI thread.
unsafe extern "system" fn audio_on_stream_stopped(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    tap.streaming.store(false, Ordering::Release);
    let _ = tap.events.try_send(AudioEvent::Stopped);
}

/// UI thread while the stream is being set up, capture thread after. CEF
/// stops the stream itself.
unsafe extern "system" fn audio_on_stream_error(
    self_: *mut ffi::cef_audio_handler_t,
    browser: *mut ffi::cef_browser_t,
    message: *const ffi::cef_string_t,
) {
    release_param(browser);
    let Some(tap) = audio_tap(self_) else {
        return;
    };
    let _ = tap
        .events
        .try_send(AudioEvent::Error(cef_string_to_string(message)));
}

unsafe extern "system" fn render_get_root_screen_rect(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    rect: *mut ffi::cef_rect_t,
) -> c_int {
    release_param(browser);
    if rect.is_null() {
        return 0;
    }
    let render = self_ as *mut RenderHandler;
    let view = (*render).state.view();
    *rect = ffi::cef_rect_t {
        x: 0,
        y: 0,
        width: view.width as c_int,
        height: view.height as c_int,
    };
    1
}

unsafe extern "system" fn render_get_view_rect(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    rect: *mut ffi::cef_rect_t,
) {
    release_param(browser);
    if rect.is_null() {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let view = (*render).state.view();
    *rect = ffi::cef_rect_t {
        x: 0,
        y: 0,
        width: view.width as c_int,
        height: view.height as c_int,
    };
}

unsafe extern "system" fn render_get_screen_point(
    _self: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    view_x: c_int,
    view_y: c_int,
    screen_x: *mut c_int,
    screen_y: *mut c_int,
) -> c_int {
    release_param(browser);
    if !screen_x.is_null() {
        *screen_x = view_x;
    }
    if !screen_y.is_null() {
        *screen_y = view_y;
    }
    1
}

unsafe extern "system" fn render_get_screen_info(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    screen_info: *mut ffi::cef_screen_info_t,
) -> c_int {
    release_param(browser);
    if screen_info.is_null() {
        return 0;
    }
    let render = self_ as *mut RenderHandler;
    let view = (*render).state.view();
    *screen_info = ffi::cef_screen_info_t {
        size: std::mem::size_of::<ffi::cef_screen_info_t>(),
        device_scale_factor: view.scale_factor,
        depth: 32,
        depth_per_component: 8,
        is_monochrome: 0,
        rect: ffi::cef_rect_t {
            x: 0,
            y: 0,
            width: view.width as c_int,
            height: view.height as c_int,
        },
        available_rect: ffi::cef_rect_t {
            x: 0,
            y: 0,
            width: view.width as c_int,
            height: view.height as c_int,
        },
    };
    1
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PopupRect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PopupBlit {
    src_x: usize,
    src_y: usize,
    dst_x: usize,
    dst_y: usize,
    width: usize,
    height: usize,
}

#[derive(Clone)]
struct SoftwareSurface {
    width: usize,
    height: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct PopupState {
    visible: bool,
    rect: PopupRect,
    software_view: Option<SoftwareSurface>,
    software_popup: Option<SoftwareSurface>,
    #[cfg(target_os = "macos")]
    metal_view: Option<Arc<MetalTextureCache>>,
    #[cfg(target_os = "macos")]
    metal_popup: Option<Arc<MetalTextureCache>>,
}

/// Computes the clipped source/destination pixel rectangle for compositing a
/// CEF `PET_POPUP` surface onto the main view surface.
fn compute_popup_blit(
    popup_rect: PopupRect,
    scale_factor: f32,
    popup_px: (usize, usize),
    view_px: (usize, usize),
) -> Option<PopupBlit> {
    if popup_rect.width <= 0 || popup_rect.height <= 0 {
        return None;
    }
    let (pw, ph) = popup_px;
    let (vw, vh) = view_px;
    if pw == 0 || ph == 0 || vw == 0 || vh == 0 {
        return None;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        f64::from(scale_factor)
    } else {
        1.0
    };
    let raw_dst_x = (f64::from(popup_rect.x) * scale).round() as i64;
    let raw_dst_y = (f64::from(popup_rect.y) * scale).round() as i64;
    let (src_x, dst_x) = if raw_dst_x < 0 {
        ((-raw_dst_x) as usize, 0)
    } else {
        (0, raw_dst_x as usize)
    };
    let (src_y, dst_y) = if raw_dst_y < 0 {
        ((-raw_dst_y) as usize, 0)
    } else {
        (0, raw_dst_y as usize)
    };
    if src_x >= pw || src_y >= ph || dst_x >= vw || dst_y >= vh {
        return None;
    }
    let width = (pw - src_x).min(vw - dst_x);
    let height = (ph - src_y).min(vh - dst_y);
    if width == 0 || height == 0 {
        return None;
    }
    Some(PopupBlit {
        src_x,
        src_y,
        dst_x,
        dst_y,
        width,
        height,
    })
}

/// Composites premultiplied BGRA8 `src` over `dst` using Porter-Duff source-over.
fn composite_bgra_premultiplied(
    dst: &mut [u8],
    dst_width: usize,
    src: &[u8],
    src_width: usize,
    blit: PopupBlit,
) {
    for row in 0..blit.height {
        let src_row = (blit.src_y + row) * src_width + blit.src_x;
        let dst_row = (blit.dst_y + row) * dst_width + blit.dst_x;
        for col in 0..blit.width {
            let si = (src_row + col) * 4;
            let di = (dst_row + col) * 4;
            let sa = src[si + 3];
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                dst[di..di + 4].copy_from_slice(&src[si..si + 4]);
                continue;
            }
            let inv = 255u32 - u32::from(sa);
            for ch in 0..4 {
                let s = u32::from(src[si + ch]);
                let d = u32::from(dst[di + ch]);
                dst[di + ch] = (s + (d * inv + 127) / 255).min(255) as u8;
            }
        }
    }
}

unsafe fn invalidate_browser_view(browser: *mut ffi::cef_browser_t) {
    if browser.is_null() {
        return;
    }
    let Some(get_host) = (*browser).get_host else {
        return;
    };
    let host = get_host(browser);
    if host.is_null() {
        return;
    }
    if let Some(invalidate) = (*host).invalidate {
        invalidate(host, ffi::PET_VIEW);
    }
    release_ref_counted(&mut (*host).base as *mut _);
}

fn publish_software_frame(state: &SharedBrowserState, bytes: &[u8], width: usize, height: usize) {
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    #[cfg(any(target_os = "linux", windows))]
    if let Some(sink) = state.frame_sink.lock().unwrap().clone() {
        sink_upload(state, &*sink, bytes, width, height, timestamp);
        return;
    }
    let pixels: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect();
    let n = state.software_frames.fetch_add(1, Ordering::AcqRel) + 1;
    let milestone = matches!(n, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000);
    let trace = cef_debug();
    if milestone || trace {
        let message = format!(
            "software paint #{n}: CPU buffer {width}x{height} (on_paint, {} bytes copied)",
            width * height * 4
        );
        if trace {
            makepad_error_log::trace!("cef", "{}", message);
        } else {
            say!("[makepad-cef] {message}");
        }
    }
    state.set_frame(CapturedFrame {
        frame: Frame {
            width,
            height,
            pixels,
        },
        sequence: n,
        timestamp,
    });
}

fn composite_software_popup(
    view: &SoftwareSurface,
    popup: &SoftwareSurface,
    rect: PopupRect,
    scale_factor: f32,
) -> Vec<u8> {
    let mut composited = view.bytes.clone();
    if let Some(blit) = compute_popup_blit(
        rect,
        scale_factor,
        (popup.width, popup.height),
        (view.width, view.height),
    ) {
        composite_bgra_premultiplied(
            &mut composited,
            view.width,
            &popup.bytes,
            popup.width,
            blit,
        );
    }
    composited
}

unsafe extern "system" fn render_on_popup_show(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    show: c_int,
) {
    if cef_debug() {
        say!("[makepad-cef] on_popup_show show={show}");
    }
    let render = self_ as *mut RenderHandler;
    let state: &SharedBrowserState = &(*render).state;
    if show != 0 {
        {
            let mut popup = state.popup.lock().unwrap();
            popup.visible = true;
            popup.software_popup = None;
            #[cfg(target_os = "macos")]
            {
                popup.metal_popup = None;
            }
        }
        invalidate_browser_view(browser);
    } else {
        let (prev_sw, prev_metal) = {
            let mut popup = state.popup.lock().unwrap();
            popup.visible = false;
            popup.rect = PopupRect::default();
            popup.software_popup = None;
            let sw = popup.software_view.take();
            #[cfg(target_os = "macos")]
            let metal = {
                popup.metal_popup = None;
                popup.metal_view.take()
            };
            #[cfg(not(target_os = "macos"))]
            let metal: Option<()> = None;
            (sw, metal)
        };
        if let Some(view) = prev_sw {
            publish_software_frame(state, &view.bytes, view.width, view.height);
        }
        #[cfg(target_os = "macos")]
        if let Some(view) = prev_metal {
            publish_metal_cached_view(state, &view, None);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = prev_metal;
        invalidate_browser_view(browser);
    }
    release_param(browser);
}

unsafe extern "system" fn render_on_popup_size(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    rect: *const ffi::cef_rect_t,
) {
    if !rect.is_null() {
        let render = self_ as *mut RenderHandler;
        let state: &SharedBrowserState = &(*render).state;
        let new_rect = PopupRect {
            x: (*rect).x,
            y: (*rect).y,
            width: (*rect).width,
            height: (*rect).height,
        };
        if cef_debug() {
            say!("[makepad-cef] on_popup_size rect={new_rect:?}");
        }
        let (sw_recomposite, metal_recomposite) = {
            let mut popup = state.popup.lock().unwrap();
            let changed = popup.rect != new_rect;
            popup.rect = new_rect;
            if changed && popup.visible {
                let sw = popup
                    .software_view
                    .as_ref()
                    .zip(popup.software_popup.as_ref())
                    .map(|(v, p)| {
                        let scale = state.view().scale_factor;
                        (v.width, v.height, composite_software_popup(v, p, new_rect, scale))
                    });
                #[cfg(target_os = "macos")]
                let metal = popup
                    .metal_view
                    .as_ref()
                    .zip(popup.metal_popup.as_ref())
                    .map(|(v, p)| (v.clone(), p.clone()));
                #[cfg(not(target_os = "macos"))]
                let metal: Option<()> = None;
                (sw, metal)
            } else {
                (None, None)
            }
        };
        if let Some((w, h, bytes)) = sw_recomposite {
            publish_software_frame(state, &bytes, w, h);
        }
        #[cfg(target_os = "macos")]
        if let Some((view, popup_tex)) = metal_recomposite {
            publish_metal_cached_view(state, &view, Some((&popup_tex, new_rect)));
        }
        #[cfg(not(target_os = "macos"))]
        let _ = metal_recomposite;
    }
    release_param(browser);
}

unsafe extern "system" fn render_on_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    buffer: *const c_void,
    width: c_int,
    height: c_int,
) {
    release_param(browser);
    if (type_ != ffi::PET_VIEW && type_ != ffi::PET_POPUP)
        || buffer.is_null()
        || width <= 0
        || height <= 0
    {
        return;
    }
    let render = self_ as *mut RenderHandler;
    let state: &SharedBrowserState = &(*render).state;
    let w = width as usize;
    let h = height as usize;
    let bytes = slice::from_raw_parts(buffer as *const u8, w * h * 4);

    if type_ == ffi::PET_POPUP {
        let composited = {
            let mut popup = state.popup.lock().unwrap();
            if !popup.visible {
                return;
            }
            let surface = SoftwareSurface {
                width: w,
                height: h,
                bytes: bytes.to_vec(),
            };
            popup.software_popup = Some(surface);
            let rect = popup.rect;
            popup
                .software_view
                .as_ref()
                .zip(popup.software_popup.as_ref())
                .map(|(view, pop)| {
                    let scale = state.view().scale_factor;
                    (
                        view.width,
                        view.height,
                        composite_software_popup(view, pop, rect, scale),
                    )
                })
        };
        if let Some((vw, vh, composited_bytes)) = composited {
            publish_software_frame(state, &composited_bytes, vw, vh);
        }
        return;
    }

    let composited = {
        let mut popup = state.popup.lock().unwrap();
        if !popup.visible {
            None
        } else {
            popup.software_view = Some(SoftwareSurface {
                width: w,
                height: h,
                bytes: bytes.to_vec(),
            });
            let rect = popup.rect;
            popup
                .software_view
                .as_ref()
                .zip(popup.software_popup.as_ref())
                .map(|(view, pop)| {
                    let scale = state.view().scale_factor;
                    composite_software_popup(view, pop, rect, scale)
                })
        }
    };
    if let Some(composited_bytes) = composited {
        publish_software_frame(state, &composited_bytes, w, h);
    } else {
        publish_software_frame(state, bytes, w, h);
    }
}

/// GPU path. CEF hands us an IOSurface out of its pool that is only valid
/// until we return, so the contents are copied (GPU blit, no CPU readback)
/// into the client-owned IOSurface the embedder registered with
/// `Browser::set_accelerated_target`. The blit is waited on: the pool may
/// hand the same surface to the next frame the moment this returns.
#[cfg(target_os = "macos")]
unsafe extern "system" fn render_on_accelerated_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    info: *const c_void,
) {
    release_param(browser);
    if (type_ != ffi::PET_VIEW && type_ != ffi::PET_POPUP) || info.is_null() {
        return;
    }
    let info = &*(info as *const ffi::cef_accelerated_paint_info_t);
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let iosurface = info.shared_texture_io_surface;
    if iosurface.is_null() {
        return;
    }
    let width = IOSurfaceGetWidth(iosurface);
    let height = IOSurfaceGetHeight(iosurface);
    if width == 0 || height == 0 {
        return;
    }

    if type_ == ffi::PET_POPUP {
        if cef_debug() {
            say!(
                "[makepad-cef] on_accelerated_paint PET_POPUP surface={}x{} visible_rect=({}, {}, {}, {})",
                width,
                height,
                info.extra.visible_rect.x,
                info.extra.visible_rect.y,
                info.extra.visible_rect.width,
                info.extra.visible_rect.height
            );
        }
        let Some(metal) = metal_blit() else { return };
        let visible = state.popup.lock().unwrap().visible;
        if !visible {
            return;
        }
        let vis_x = info.extra.visible_rect.x.max(0) as usize;
        let vis_y = info.extra.visible_rect.y.max(0) as usize;
        let (src_x, src_y, eff_w, eff_h) = if info.extra.visible_rect.width > 0
            && info.extra.visible_rect.height > 0
            && vis_x < width
            && vis_y < height
        {
            (
                vis_x,
                vis_y,
                (info.extra.visible_rect.width as usize).min(width - vis_x),
                (info.extra.visible_rect.height as usize).min(height - vis_y),
            )
        } else {
            (0, 0, width, height)
        };
        if eff_w == 0 || eff_h == 0 {
            return;
        }
        let source = metal_texture_for_iosurface(
            metal.device(),
            iosurface,
            width,
            height,
            MTL_PIXEL_FORMAT_BGRA8_UNORM,
        );
        if source.is_null() {
            return;
        }
        let Some(cache) = create_metal_cache_texture(metal.device(), eff_w, eff_h) else {
            let () = msg_send![source, release];
            return;
        };
        let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
        encode_metal_blit_region(
            command_buffer,
            source,
            (src_x, src_y),
            cache.texture(),
            (0, 0),
            (eff_w, eff_h),
        );
        let () = msg_send![command_buffer, commit];
        let () = msg_send![command_buffer, waitUntilCompleted];
        let () = msg_send![source, release];

        let cached_popup = Arc::new(cache);
        let recomposite = {
            let mut popup = state.popup.lock().unwrap();
            if !popup.visible {
                return;
            }
            popup.metal_popup = Some(cached_popup.clone());
            popup
                .metal_view
                .clone()
                .map(|view| (view, popup.rect))
        };
        if let Some((view_cache, rect)) = recomposite {
            publish_metal_cached_view(state, &view_cache, Some((&cached_popup, rect)));
        }
        return;
    }

    let popup_snapshot = {
        let popup = state.popup.lock().unwrap();
        if popup.visible {
            Some((popup.metal_popup.clone(), popup.rect))
        } else {
            None
        }
    };

    let sink = state.frame_sink.lock().unwrap().clone();
    if let Some(sink) = sink {
        let popup_opt = popup_snapshot
            .as_ref()
            .map(|(tex, rect)| (tex.as_deref(), *rect));
        sink_paint(state, &*sink, iosurface, width, height, popup_opt);
        return;
    }

    let started = std::time::Instant::now();
    let mut blitted = false;
    let mut copied = (0usize, 0usize);
    let target = state.accel_target.lock().unwrap().clone();
    if let Some(metal) = metal_blit() {
        if target.is_some() || popup_snapshot.is_some() {
            let source = metal_texture_for_iosurface(
                metal.device(),
                iosurface,
                width,
                height,
                MTL_PIXEL_FORMAT_BGRA8_UNORM,
            );
            if !source.is_null() {
                let view_cache = if popup_snapshot.is_some() {
                    create_metal_cache_texture(metal.device(), width, height)
                } else {
                    None
                };
                let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
                if let Some(cache) = view_cache.as_ref() {
                    encode_metal_blit_region(
                        command_buffer,
                        source,
                        (0, 0),
                        cache.texture(),
                        (0, 0),
                        (width, height),
                    );
                }
                if let Some(target) = target.as_ref() {
                    let popup_overlay = popup_snapshot
                        .as_ref()
                        .and_then(|(tex, rect)| tex.as_deref().map(|t| (t, *rect)));
                    copied = encode_metal_view_and_popup(
                        state,
                        metal,
                        command_buffer,
                        source,
                        (width, height),
                        target.texture as ObjcId,
                        (target.width, target.height),
                        popup_overlay,
                    );
                    blitted = true;
                }
                let () = msg_send![command_buffer, commit];
                let () = msg_send![command_buffer, waitUntilCompleted];
                let () = msg_send![source, release];
                if let Some(cache) = view_cache {
                    let mut popup = state.popup.lock().unwrap();
                    if popup.visible {
                        popup.metal_view = Some(Arc::new(cache));
                    }
                }
            }
        }
    }
    let micros = started.elapsed().as_micros() as u64;

    let stats = {
        let current = state.accel_target.lock().unwrap();
        // Resizing may have replaced the target while this copy ran; old pixels must never
        // promote a newly allocated surface in the app.
        let current_target = current.as_ref().zip(target.as_ref()).is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        let mut stats = state.accel.lock().unwrap();
        stats.frames += 1;
        stats.last_width = width;
        stats.last_height = height;
        stats.last_format = info.format;
        if blitted {
            stats.last_blit_micros = micros;
            stats.total_blit_micros += micros;
            if current_target {
                stats.target_frames += 1;
                stats.last_copy_width = copied.0;
                stats.last_copy_height = copied.1;
            }
        } else {
            stats.dropped_no_target += 1;
        }
        *stats
    };
        // Measured evidence of the GPU path: frames 1, 2, 10, 100, 1000... are
        // logged unconditionally (every frame with the `cef` topic).
        let milestone = matches!(stats.frames, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000);
        let trace = cef_debug();
        if milestone || trace {
            let message = format!(
                "accelerated paint #{}: IOSurface {}x{} format={} ({}) iosurface_pixel_format=0x{:08x} coded_size={}x{} visible_rect={:?} blit={}us (copied={}, no-target drops={})",
                stats.frames,
                width,
                height,
                info.format,
                if info.format == ffi::CEF_COLOR_TYPE_BGRA_8888 { "BGRA_8888" } else { "RGBA_8888" },
                IOSurfaceGetPixelFormat(iosurface),
                info.extra.coded_size.width,
                info.extra.coded_size.height,
                (
                    info.extra.visible_rect.x,
                    info.extra.visible_rect.y,
                    info.extra.visible_rect.width,
                    info.extra.visible_rect.height
                ),
                micros,
                blitted,
                stats.dropped_no_target
            );
            if trace {
                makepad_error_log::trace!("cef", "{}", message);
            } else {
                say!("[makepad-cef] {message}");
            }
        }

    if blitted {
        state.accel_frames.fetch_add(1, Ordering::AcqRel);
    }
}

/// Linux GPU path: CEF hands us a dmabuf out of its pool (valid until we
/// return); a sink's slot takes it with one GPU copy (waited on), stamped
/// with this callback's time and the probes read from CEF's own buffer.
/// Without a sink nothing in this process shows accelerated frames.
#[cfg(target_os = "linux")]
unsafe extern "system" fn render_on_accelerated_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    info: *const c_void,
) {
    use makepad_hal::dmabuf::copy;
    release_param(browser);
    if type_ != ffi::PET_VIEW || info.is_null() {
        return;
    }
    let info = &*(info as *const ffi::cef_accelerated_paint_info_t);
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let (width, height) = (info.extra.coded_size.width.max(0) as usize, info.extra.coded_size.height.max(0) as usize);
    if info.plane_count != 1 || info.planes[0].fd < 0 || width == 0 || height == 0 {
        let mut stats = state.accel.lock().unwrap();
        stats.dropped_no_target += 1;
        if stats.dropped_no_target == 1 {
            say!("[makepad-cef] accelerated paint with {} planes, {width}x{height}: not taken", info.plane_count);
        }
        return;
    }
    let Some(sink) = state.frame_sink.lock().unwrap().clone() else {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    };
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    let plane = info.planes[0];
    let layout = copy::Layout {
        width: width as u32,
        height: height as u32,
        fourcc: if info.format == ffi::CEF_COLOR_TYPE_BGRA_8888 { copy::AR24 } else { copy::AB24 },
        modifier: info.modifier,
        offset: plane.offset,
        stride: plane.stride as u64,
    };
    let Some(target) = sink.acquire(width, height) else {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    };
    let started = std::time::Instant::now();
    let fd = std::os::fd::BorrowedFd::borrow_raw(plane.fd);
    let probes = match copy::copy(fd, layout, target.handle, &sink.probes()) {
        Ok(probes) => probes,
        Err(error) => {
            sink.abandon(target.slot);
            let mut stats = state.accel.lock().unwrap();
            stats.dropped_no_target += 1;
            if stats.dropped_no_target < 4 {
                say!("[makepad-cef] accelerated paint into sink slot {}: {error}", target.slot);
            }
            return;
        }
    };
    let micros = started.elapsed().as_micros() as u64;
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes.iter().map(|p| luminance(p[0], p[1], p[2])).collect::<Vec<_>>());
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// Software paint into a sink (Linux): the CPU frame goes up into the slot.
#[cfg(target_os = "linux")]
fn sink_upload(state: &SharedBrowserState, sink: &dyn crate::FrameSink, pixels: &[u8], width: usize, height: usize, timestamp: CaptureTimestamp) {
    use makepad_hal::dmabuf::copy;
    let Some(target) = sink.acquire(width, height) else {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    };
    let started = std::time::Instant::now();
    if let Err(error) = copy::upload(target.handle, pixels, width as u32, height as u32, width * 4) {
        sink.abandon(target.slot);
        let mut stats = state.accel.lock().unwrap();
        stats.dropped_no_target += 1;
        if stats.dropped_no_target < 4 {
            say!("[makepad-cef] software paint into sink slot {}: {error}", target.slot);
        }
        return;
    }
    let micros = started.elapsed().as_micros() as u64;
    let probes: Vec<u8> = sink.probes().iter().map(|[x, y]| {
        let (x, y) = (*x as usize, *y as usize);
        if x >= width || y >= height {
            return 0;
        }
        let at = (y * width + x) * 4;
        luminance(pixels[at], pixels[at + 1], pixels[at + 2])
    }).collect();
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes);
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// Windows GPU path: CEF hands us a D3D11 shared texture (an NT handle valid until we return);
/// a sink's slot takes it with one GPU copy under the slot's keyed mutex, stamped with this
/// callback's time and the probes read from CEF's own texture. Without a sink nothing in this
/// process shows accelerated frames.
#[cfg(windows)]
unsafe extern "system" fn render_on_accelerated_paint(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    type_: ffi::cef_paint_element_type_t,
    _dirty_rects_count: usize,
    _dirty_rects: *const ffi::cef_rect_t,
    info: *const c_void,
) {
    use makepad_hal::shared_texture;
    release_param(browser);
    if type_ != ffi::PET_VIEW || info.is_null() {
        return;
    }
    let info = &*(info as *const ffi::cef_accelerated_paint_info_t);
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let (width, height) = (info.extra.coded_size.width.max(0) as usize, info.extra.coded_size.height.max(0) as usize);
    if info.shared_texture_handle.is_null() || width == 0 || height == 0 {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    }
    let Some(sink) = state.frame_sink.lock().unwrap().clone() else {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    };
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    let Some(target) = sink.acquire(width, height) else {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    };
    let started = std::time::Instant::now();
    let probes = match shared_texture::copy(info.shared_texture_handle as isize, target.handle, &sink.probes()) {
        Ok(probes) => probes,
        Err(error) => {
            sink.abandon(target.slot);
            let mut stats = state.accel.lock().unwrap();
            stats.dropped_no_target += 1;
            if stats.dropped_no_target < 4 {
                say!("[makepad-cef] accelerated paint into sink slot {}: {error}", target.slot);
            }
            return;
        }
    };
    let micros = started.elapsed().as_micros() as u64;
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes.iter().map(|p| luminance(p[0], p[1], p[2])).collect::<Vec<_>>());
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// Software paint into a sink (Windows): the CPU frame goes up into the slot.
#[cfg(windows)]
fn sink_upload(state: &SharedBrowserState, sink: &dyn crate::FrameSink, pixels: &[u8], width: usize, height: usize, timestamp: CaptureTimestamp) {
    use makepad_hal::shared_texture;
    let Some(target) = sink.acquire(width, height) else {
        state.accel.lock().unwrap().dropped_no_target += 1;
        return;
    };
    let started = std::time::Instant::now();
    if let Err(error) = shared_texture::upload(target.handle, pixels, width as u32, height as u32, width * 4) {
        sink.abandon(target.slot);
        let mut stats = state.accel.lock().unwrap();
        stats.dropped_no_target += 1;
        if stats.dropped_no_target < 4 {
            say!("[makepad-cef] software paint into sink slot {}: {error}", target.slot);
        }
        return;
    }
    let micros = started.elapsed().as_micros() as u64;
    let probes: Vec<u8> = sink.probes().iter().map(|[x, y]| {
        let (x, y) = (*x as usize, *y as usize);
        if x >= width || y >= height {
            return 0;
        }
        let at = (y * width + x) * 4;
        luminance(pixels[at], pixels[at + 1], pixels[at + 2])
    }).collect();
    let copied = (width.min(target.width), height.min(target.height));
    sink.publish(target.slot, copied, timestamp, &probes);
    sink_stats(state, width, height, copied, micros, target.slot);
}

/// A BGRA pixel's luminance byte (the probes' measure).
#[cfg(any(target_os = "linux", windows))]
fn luminance(b: u8, g: u8, r: u8) -> u8 {
    ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8
}

#[cfg(any(target_os = "linux", windows))]
fn sink_stats(state: &SharedBrowserState, width: usize, height: usize, copied: (usize, usize), micros: u64, slot: usize) {
    let frames = {
        let mut stats = state.accel.lock().unwrap();
        stats.frames += 1;
        stats.last_width = width;
        stats.last_height = height;
        stats.last_blit_micros = micros;
        stats.total_blit_micros += micros;
        stats.last_copy_width = copied.0;
        stats.last_copy_height = copied.1;
        stats.frames
    };
    if matches!(frames, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000) {
        say!("[makepad-cef] paint #{frames} into sink slot {slot}: {width}x{height}, copy {micros}us");
    }
}

#[cfg(target_os = "macos")]
unsafe fn encode_metal_blit_region(
    command_buffer: ObjcId,
    source: ObjcId,
    src_origin: (usize, usize),
    dest: ObjcId,
    dst_origin: (usize, usize),
    size: (usize, usize),
) {
    if size.0 == 0 || size.1 == 0 {
        return;
    }
    let encoder: ObjcId = msg_send![command_buffer, blitCommandEncoder];
    let () = msg_send![
        encoder,
        copyFromTexture: source
        sourceSlice: 0u64
        sourceLevel: 0u64
        sourceOrigin: MTLOrigin {
            x: src_origin.0 as u64,
            y: src_origin.1 as u64,
            z: 0,
        }
        sourceSize: MTLSize {
            width: size.0 as u64,
            height: size.1 as u64,
            depth: 1,
        }
        toTexture: dest
        destinationSlice: 0u64
        destinationLevel: 0u64
        destinationOrigin: MTLOrigin {
            x: dst_origin.0 as u64,
            y: dst_origin.1 as u64,
            z: 0,
        }
    ];
    let () = msg_send![encoder, endEncoding];
}

#[cfg(target_os = "macos")]
unsafe fn encode_metal_popup_overlay(
    metal: &MetalBlit,
    command_buffer: ObjcId,
    dest_texture: ObjcId,
    popup: &MetalTextureCache,
    blit: PopupBlit,
) {
    let pipeline = metal.popup_pipeline();
    if pipeline.is_null() {
        encode_metal_blit_region(
            command_buffer,
            popup.texture(),
            (blit.src_x, blit.src_y),
            dest_texture,
            (blit.dst_x, blit.dst_y),
            (blit.width, blit.height),
        );
        return;
    }
    let pass_desc: ObjcId = msg_send![class!(MTLRenderPassDescriptor), new];
    if pass_desc.is_null() {
        return;
    }
    let attachments: ObjcId = msg_send![pass_desc, colorAttachments];
    let color0: ObjcId = msg_send![attachments, objectAtIndexedSubscript: 0u64];
    let () = msg_send![color0, setTexture: dest_texture];
    let () = msg_send![color0, setLoadAction: MTL_LOAD_ACTION_LOAD];
    let () = msg_send![color0, setStoreAction: MTL_STORE_ACTION_STORE];

    let render_encoder: ObjcId = msg_send![
        command_buffer,
        renderCommandEncoderWithDescriptor: pass_desc
    ];
    let () = msg_send![pass_desc, release];
    if render_encoder.is_null() {
        return;
    }
    let viewport = MTLViewport {
        origin_x: blit.dst_x as f64,
        origin_y: blit.dst_y as f64,
        width: blit.width as f64,
        height: blit.height as f64,
        znear: 0.0,
        zfar: 1.0,
    };
    let uv_rect: [f32; 4] = [
        blit.src_x as f32 / popup.width as f32,
        blit.src_y as f32 / popup.height as f32,
        (blit.src_x + blit.width) as f32 / popup.width as f32,
        (blit.src_y + blit.height) as f32 / popup.height as f32,
    ];
    let () = msg_send![render_encoder, setRenderPipelineState: pipeline];
    let () = msg_send![render_encoder, setViewport: viewport];
    let () = msg_send![
        render_encoder,
        setVertexBytes: uv_rect.as_ptr() as *const c_void
        length: std::mem::size_of::<[f32; 4]>() as u64
        atIndex: 0u64
    ];
    let () = msg_send![render_encoder, setFragmentTexture: popup.texture() atIndex: 0u64];
    let () = msg_send![
        render_encoder,
        drawPrimitives: MTL_PRIMITIVE_TYPE_TRIANGLE_STRIP
        vertexStart: 0u64
        vertexCount: 4u64
    ];
    let () = msg_send![render_encoder, endEncoding];
}

#[cfg(target_os = "macos")]
unsafe fn encode_metal_view_and_popup(
    state: &SharedBrowserState,
    metal: &MetalBlit,
    command_buffer: ObjcId,
    view_texture: ObjcId,
    view_size: (usize, usize),
    dest_texture: ObjcId,
    dest_size: (usize, usize),
    popup: Option<(&MetalTextureCache, PopupRect)>,
) -> (usize, usize) {
    let copy = (view_size.0.min(dest_size.0), view_size.1.min(dest_size.1));
    encode_metal_blit_region(command_buffer, view_texture, (0, 0), dest_texture, (0, 0), copy);
    if let Some((popup_tex, popup_rect)) = popup {
        let scale = state.view().scale_factor;
        if let Some(blit) =
            compute_popup_blit(popup_rect, scale, (popup_tex.width, popup_tex.height), copy)
        {
            encode_metal_popup_overlay(metal, command_buffer, dest_texture, popup_tex, blit);
        }
    }
    copy
}

#[cfg(target_os = "macos")]
unsafe fn publish_metal_sink_slot(
    state: &SharedBrowserState,
    sink: &dyn crate::FrameSink,
    slot: usize,
    probe_surface: *mut c_void,
    probe_size: (usize, usize),
    view_size: (usize, usize),
    copy: (usize, usize),
    micros: u64,
    timestamp: CaptureTimestamp,
) {
    let probes = read_probes(probe_surface, probe_size.0, probe_size.1, &sink.probes());
    sink.publish(slot, copy, timestamp, &probes);
    let frames = {
        let mut stats = state.accel.lock().unwrap();
        stats.frames += 1;
        stats.last_width = view_size.0;
        stats.last_height = view_size.1;
        stats.last_blit_micros = micros;
        stats.total_blit_micros += micros;
        stats.last_copy_width = copy.0;
        stats.last_copy_height = copy.1;
        stats.frames
    };
    if matches!(frames, 1 | 2 | 10 | 100 | 1000 | 10000 | 100000) {
        say!(
            "[makepad-cef] accelerated paint #{frames} into sink slot {slot}: {}x{}, blit {micros}us",
            view_size.0,
            view_size.1
        );
    }
}

#[cfg(target_os = "macos")]
unsafe fn publish_metal_cached_view(
    state: &SharedBrowserState,
    view: &MetalTextureCache,
    popup: Option<(&MetalTextureCache, PopupRect)>,
) {
    let Some(metal) = metal_blit() else { return };
    if let Some(sink) = state.frame_sink.lock().unwrap().clone() {
        let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
        let Some(target) = sink.acquire(view.width, view.height) else {
            state.accel.lock().unwrap().dropped_no_target += 1;
            return;
        };
        let Some(dest) = sink_target(state, metal, target) else {
            sink.abandon(target.slot);
            return;
        };
        let started = std::time::Instant::now();
        let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
        let copy = encode_metal_view_and_popup(
            state,
            metal,
            command_buffer,
            view.texture(),
            (view.width, view.height),
            dest.texture as ObjcId,
            (dest.width, dest.height),
            popup,
        );
        let () = msg_send![command_buffer, commit];
        let () = msg_send![command_buffer, waitUntilCompleted];
        let micros = started.elapsed().as_micros() as u64;
        publish_metal_sink_slot(
            state,
            &*sink,
            target.slot,
            dest.iosurface as *mut c_void,
            copy,
            (view.width, view.height),
            copy,
            micros,
            timestamp,
        );
        return;
    }

    let Some(target) = state.accel_target.lock().unwrap().clone() else {
        return;
    };
    let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
    encode_metal_view_and_popup(
        state,
        metal,
        command_buffer,
        view.texture(),
        (view.width, view.height),
        target.texture as ObjcId,
        (target.width, target.height),
        popup,
    );
    let () = msg_send![command_buffer, commit];
    let () = msg_send![command_buffer, waitUntilCompleted];
    state.accel_frames.fetch_add(1, Ordering::AcqRel);
}

/// The sink path of an accelerated paint: a slot of the sink's ring takes
/// the frame (GPU copy, waited on), stamped with this callback's time and
/// the probes read from the surface while it is still ours. When `popup` is
/// `Some`, the view is cached for popup repaints and any active popup is
/// blended over the slot in the same command buffer.
#[cfg(target_os = "macos")]
unsafe fn sink_paint(
    state: &SharedBrowserState,
    sink: &dyn crate::FrameSink,
    iosurface: *mut c_void,
    width: usize,
    height: usize,
    popup: Option<(Option<&MetalTextureCache>, PopupRect)>,
) {
    let timestamp = state.capture_timestamp(state.navigation_epoch.load(Ordering::Acquire));
    let Some(metal) = metal_blit() else { return };
    let target = sink.acquire(width, height);
    if target.is_none() {
        state.accel.lock().unwrap().dropped_no_target += 1;
        if popup.is_none() {
            return;
        }
    }
    let dest = target.and_then(|t| match sink_target(state, metal, t) {
        Some(d) => Some((t, d)),
        None => {
            sink.abandon(t.slot);
            None
        }
    });
    if dest.is_none() && popup.is_none() {
        return;
    }
    let source = metal_texture_for_iosurface(
        metal.device(),
        iosurface,
        width,
        height,
        MTL_PIXEL_FORMAT_BGRA8_UNORM,
    );
    if source.is_null() {
        if let Some((t, _)) = dest {
            sink.abandon(t.slot);
        }
        return;
    }
    let view_cache = if popup.is_some() {
        create_metal_cache_texture(metal.device(), width, height)
    } else {
        None
    };

    let started = std::time::Instant::now();
    let command_buffer: ObjcId = msg_send![metal.queue(), commandBuffer];
    if let Some(cache) = view_cache.as_ref() {
        encode_metal_blit_region(command_buffer, source, (0, 0), cache.texture(), (0, 0), (width, height));
    }
    let popup_overlay = popup.and_then(|(tex, rect)| tex.map(|t| (t, rect)));
    let composited_copy = dest.as_ref().map(|(t, d)| {
        let copy = encode_metal_view_and_popup(
            state,
            metal,
            command_buffer,
            source,
            (width, height),
            d.texture as ObjcId,
            (d.width, d.height),
            popup_overlay,
        );
        (t.slot, d, copy)
    });
    let () = msg_send![command_buffer, commit];
    let () = msg_send![command_buffer, waitUntilCompleted];
    let () = msg_send![source, release];
    let micros = started.elapsed().as_micros() as u64;

    if let Some(cache) = view_cache {
        let mut guard = state.popup.lock().unwrap();
        if guard.visible {
            guard.metal_view = Some(Arc::new(cache));
        }
    }

    if let Some((slot, d, copy)) = composited_copy {
        let (probe_surface, probe_size) = if popup_overlay.is_some() {
            (d.iosurface as *mut c_void, copy)
        } else {
            (iosurface, (width, height))
        };
        publish_metal_sink_slot(
            state,
            sink,
            slot,
            probe_surface,
            probe_size,
            (width, height),
            copy,
            micros,
            timestamp,
        );
    }
}

/// The sink slot's texture on our blit device (wrapped once per handle).
#[cfg(target_os = "macos")]
unsafe fn sink_target(state: &SharedBrowserState, metal: &MetalBlit, target: crate::SinkTarget) -> Option<Arc<AccelTarget>> {
    let mut targets = state.sink_targets.lock().unwrap();
    if let Some((_, found)) = targets.iter().find(|(handle, t)| *handle == target.handle && t.width == target.width && t.height == target.height) {
        return Some(found.clone());
    }
    let iosurface = IOSurfaceLookup(u32::try_from(target.handle).ok()?);
    if iosurface.is_null() {
        return None;
    }
    let texture = metal_texture_for_iosurface(metal.device(), iosurface, target.width, target.height, MTL_PIXEL_FORMAT_BGRA8_UNORM);
    if texture.is_null() {
        CFRelease(iosurface as *const c_void);
        return None;
    }
    // IOSurfaceLookup returned it retained: the target keeps that reference.
    let wrapped = Arc::new(AccelTarget { iosurface: iosurface as usize, texture: texture as usize, width: target.width, height: target.height });
    targets.retain(|(handle, _)| *handle != target.handle);
    targets.push((target.handle, wrapped.clone()));
    Some(wrapped)
}

/// One luminance byte per probe point of a BGRA surface (0 outside it).
#[cfg(target_os = "macos")]
unsafe fn read_probes(iosurface: *mut c_void, width: usize, height: usize, probes: &[[u32; 2]]) -> Vec<u8> {
    if probes.is_empty() {
        return Vec::new();
    }
    if IOSurfaceLock(iosurface, IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut()) != 0 {
        return vec![0; probes.len()];
    }
    let base = IOSurfaceGetBaseAddress(iosurface) as *const u8;
    let row = IOSurfaceGetBytesPerRow(iosurface);
    let out = probes
        .iter()
        .map(|[x, y]| {
            let (x, y) = (*x as usize, *y as usize);
            if base.is_null() || x >= width || y >= height {
                return 0;
            }
            let px = base.add(y * row + x * 4);
            let (b, g, r) = (*px as u32, *px.add(1) as u32, *px.add(2) as u32);
            ((r * 77 + g * 150 + b * 29) >> 8) as u8
        })
        .collect();
    IOSurfaceUnlock(iosurface, IOSURFACE_LOCK_READ_ONLY, std::ptr::null_mut());
    out
}

unsafe extern "system" fn display_on_address_change(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    url: *const ffi::cef_string_t,
) {
    release_param(browser);
    let mut is_main_frame = true;
    if !frame.is_null() {
        if let Some(is_main) = (*frame).is_main {
            is_main_frame = is_main(frame) != 0;
        }
    }
    release_param(frame);
    if !is_main_frame {
        return;
    }
    let handler = self_ as *mut DisplayHandler;
    let url = cef_string_to_string(url);
    (*handler).state.update_nav(|nav| nav.url = url);
}

unsafe extern "system" fn display_on_title_change(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    title: *const ffi::cef_string_t,
) {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let title = cef_string_to_string(title);
    (*handler).state.update_nav(|nav| nav.title = title);
}

unsafe extern "system" fn display_on_loading_progress_change(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    progress: f64,
) {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let progress = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (*handler).state.update_nav(|nav| {
        nav.loading_progress = progress;
    });
}

/// Console messages the embedder may take. A page that logs in a loop
/// costs this many strings and no more.
const CONSOLE_KEEP: usize = 256;

/// What an evaluation's answer is written to the console as: the mark,
/// the evaluation's number, then `ok:` and the JSON of the value or
/// `err:` and the exception's text.
const EVALUATION_MARK: &str = "\u{1}makepad-cef-evaluation\u{1}";

unsafe extern "system" fn display_on_console_message(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    level: ffi::cef_log_severity_t,
    message: *const ffi::cef_string_t,
    source: *const ffi::cef_string_t,
    line: c_int,
) -> c_int {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let message = cef_string_to_string(message);
    // An evaluation's answer is the embedder's, not the log's.
    let ours = message.starts_with(EVALUATION_MARK);
    let state: &SharedBrowserState = &(*handler).state;
    let mut console = state.console.lock().unwrap();
    if console.len() >= CONSOLE_KEEP {
        console.pop_front();
    }
    console.push_back(ConsoleMessage {
        level: level as i32,
        message,
        source: cef_string_to_string(source),
        line: line as i32,
    });
    ours as c_int
}

unsafe extern "system" fn display_on_favicon_urlchange(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    icon_urls: ffi::cef_string_list_t,
) {
    display_on_favicon_urlchange_inner(self_, browser, icon_urls);
    release_param(browser);
}

unsafe fn display_on_favicon_urlchange_inner(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    icon_urls: ffi::cef_string_list_t,
) {
    let handler = self_ as *mut DisplayHandler;
    let Ok(runtime) = runtime() else {
        return;
    };
    let state = &(*handler).state;
    let mut first_url = None;
    if !icon_urls.is_null() {
        let count = (runtime.api.cef_string_list_size)(icon_urls);
        if count > 0 {
            let mut value = ffi::cef_string_t::default();
            if (runtime.api.cef_string_list_value)(icon_urls, 0, &mut value) != 0 {
                first_url = Some(cef_string_to_string(&value));
                (runtime.api.cef_string_utf16_clear)(&mut value);
            }
        }
    }
    if cef_debug() {
        makepad_error_log::trace!("cef", "favicon urls changed: {:?}", first_url);
    }
    let Some(url) = first_url else {
        *state.favicon_url.lock().unwrap() = String::new();
        *state.favicon.lock().unwrap() = None;
        state.nav_gen.fetch_add(1, Ordering::AcqRel);
        return;
    };
    if *state.favicon_url.lock().unwrap() == url {
        return;
    }
    *state.favicon_url.lock().unwrap() = url.clone();

    if browser.is_null() {
        return;
    }
    let Some(get_host) = (*browser).get_host else {
        return;
    };
    let host = get_host(browser);
    if host.is_null() {
        return;
    }
    if let Some(download_image) = (*host).download_image {
        if let Ok(url) = CefString::new(&runtime.api, &url) {
            let callback = DownloadImageCallback::allocate(state.clone());
            // Our one reference transfers to CEF with the call.
            // Plain image download: the `is_favicon` request path returns no
            // bitmaps in this embedding (no favicon service without a
            // profile), the normal fetch does.
            download_image(
                host,
                &url.value,
                0,
                FAVICON_MAX_SIZE,
                0,
                &mut (*callback).cef_callback,
            );
        }
    }
    release_ref_counted(&mut (*host).base as *mut _);
}

unsafe extern "system" fn download_image_on_finished(
    self_: *mut ffi::cef_download_image_callback_t,
    image_url: *const ffi::cef_string_t,
    http_status_code: c_int,
    image: *mut ffi::cef_image_t,
) {
    if cef_debug() {
        makepad_error_log::trace!(
            "cef",
            "favicon download {} -> http {}",
            cef_string_to_string(image_url),
            http_status_code
        );
    }
    download_image_on_finished_inner(self_, image);
    release_param(image);
}

unsafe fn download_image_on_finished_inner(
    self_: *mut ffi::cef_download_image_callback_t,
    image: *mut ffi::cef_image_t,
) {
    let callback = self_ as *mut DownloadImageCallback;
    let state = &(*callback).state;
    if cef_debug() {
        let empty = if image.is_null() {
            true
        } else {
            (*image).is_empty.map(|f| f(image) != 0).unwrap_or(true)
        };
        makepad_error_log::trace!("cef", "favicon download finished: image null={} empty={}", image.is_null(), empty);
    }
    if image.is_null() {
        return;
    }
    if let Some(is_empty) = (*image).is_empty {
        if is_empty(image) != 0 {
            return;
        }
    }
    let Some(get_as_bitmap) = (*image).get_as_bitmap else {
        return;
    };
    let mut width: c_int = 0;
    let mut height: c_int = 0;
    let bitmap = get_as_bitmap(
        image,
        1.0,
        ffi::CEF_COLOR_TYPE_BGRA_8888,
        ffi::CEF_ALPHA_TYPE_PREMULTIPLIED,
        &mut width,
        &mut height,
    );
    if bitmap.is_null() || width <= 0 || height <= 0 {
        return;
    }
    let expected = width as usize * height as usize * 4;
    let mut bytes = vec![0u8; expected];
    let mut ok = false;
    if let (Some(get_size), Some(get_data)) = ((*bitmap).get_size, (*bitmap).get_data) {
        if get_size(bitmap) >= expected {
            let copied = get_data(bitmap, bytes.as_mut_ptr() as *mut c_void, expected, 0);
            ok = copied == expected;
        }
    }
    release_ref_counted(&mut (*bitmap).base as *mut _);
    if !ok {
        return;
    }
    let pixels = bytes
        .chunks_exact(4)
        .map(|px| u32::from_le_bytes([px[0], px[1], px[2], px[3]]))
        .collect::<Vec<u32>>();
    if cef_debug() {
        makepad_error_log::trace!("cef", "favicon bitmap {}x{}", width, height);
    }
    *state.favicon.lock().unwrap() = Some(Frame {
        width: width as usize,
        height: height as usize,
        pixels,
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
}

unsafe extern "system" fn load_on_loading_state_change(
    self_: *mut ffi::cef_load_handler_t,
    browser: *mut ffi::cef_browser_t,
    is_loading: c_int,
    can_go_back: c_int,
    can_go_forward: c_int,
) {
    release_param(browser);
    let handler = self_ as *mut LoadHandler;
    (*handler).state.update_nav(|nav| {
        let was_loading = nav.loading;
        nav.loading = is_loading != 0;
        if nav.loading && !was_loading {
            nav.loading_progress = 0.0;
        } else if !nav.loading {
            nav.loading_progress = 1.0;
        }
        nav.can_go_back = can_go_back != 0;
        nav.can_go_forward = can_go_forward != 0;
    });
}

/// CEF calls this after navigation commit. Unlike the display generation,
/// it excludes titles, favicons, failed navigations and same-page history.
unsafe extern "system" fn load_on_load_start(
    self_: *mut ffi::cef_load_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    _transition_type: ffi::cef_transition_type_t,
) {
    let is_main = !frame.is_null() && (*frame).is_main.is_some_and(|is_main| is_main(frame) != 0);
    release_param(frame);
    release_param(browser);
    if is_main {
        let handler = &*(self_ as *mut LoadHandler);
        handler.state.navigation_epoch.fetch_add(1, Ordering::AcqRel);
    }
}

/// Popups (`window.open`, target=_blank) never become native windows here:
/// the request is cancelled and its URL queued for the embedder to open as a
/// tab.
fn is_external_app_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    let mut chars = scheme.bytes();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic()
        || !chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    if rest.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    !matches!(
        scheme.to_ascii_lowercase().as_str(),
        "http"
            | "https"
            | "ws"
            | "wss"
            | "about"
            | "data"
            | "blob"
            | "javascript"
            | "vbscript"
            | "file"
            | "devtools"
            | "chrome"
            | "chrome-devtools"
            | "chrome-extension"
            | "view-source"
    )
}

unsafe fn configure_windowless_info(
    window_info: *mut ffi::cef_window_info_t,
    logical_width: usize,
    logical_height: usize,
    accelerated: bool,
) {
    let bounds = ffi::cef_rect_t {
        x: 0,
        y: 0,
        width: logical_width.max(1) as c_int,
        height: logical_height.max(1) as c_int,
    };
    #[cfg(target_os = "macos")]
    {
        *window_info = ffi::cef_window_info_t {
            size: std::mem::size_of::<ffi::cef_window_info_t>(),
            window_name: ffi::cef_string_t::default(),
            bounds,
            hidden: 0,
            parent_view: ptr::null_mut(),
            windowless_rendering_enabled: 1,
            shared_texture_enabled: accelerated as c_int,
            external_begin_frame_enabled: 0,
            view: ptr::null_mut(),
            runtime_style: 0,
        };
    }
    #[cfg(windows)]
    {
        *window_info = ffi::cef_window_info_t {
            size: std::mem::size_of::<ffi::cef_window_info_t>(),
            ex_style: 0,
            window_name: ffi::cef_string_t::default(),
            style: 0,
            bounds,
            parent_window: ptr::null_mut(),
            menu: ptr::null_mut(),
            windowless_rendering_enabled: 1,
            shared_texture_enabled: accelerated as c_int,
            external_begin_frame_enabled: 0,
            window: ptr::null_mut(),
            runtime_style: 0,
        };
    }
    #[cfg(target_os = "linux")]
    {
        *window_info = ffi::cef_window_info_t {
            size: std::mem::size_of::<ffi::cef_window_info_t>(),
            bounds,
            windowless_rendering_enabled: 1,
            shared_texture_enabled: accelerated as c_int,
            ..Default::default()
        };
    }
}

fn is_blank_popup_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return true;
    }
    let Some(prefix) = trimmed.get(..11) else {
        return false;
    };
    prefix.eq_ignore_ascii_case("about:blank")
        && matches!(trimmed.as_bytes().get(11), None | Some(b'?') | Some(b'#'))
}

fn push_open_url_request(
    state: &SharedBrowserState,
    url: String,
    target_disposition: ffi::cef_window_open_disposition_t,
) {
    if is_external_app_url(&url) {
        state.external_url_requests.lock().unwrap().push(url);
        state.nav_gen.fetch_add(1, Ordering::AcqRel);
        return;
    }
    if !url.is_empty() {
        state.popup_requests.lock().unwrap().push(PopupRequest {
            url,
            background: target_disposition == ffi::CEF_WOD_NEW_BACKGROUND_TAB,
        });
        state.nav_gen.fetch_add(1, Ordering::AcqRel);
    }
}

unsafe extern "system" fn life_span_on_before_popup(
    self_: *mut ffi::cef_life_span_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    _popup_id: c_int,
    target_url: *const ffi::cef_string_t,
    _target_frame_name: *const ffi::cef_string_t,
    target_disposition: ffi::cef_window_open_disposition_t,
    _user_gesture: c_int,
    popup_features: *const ffi::cef_popup_features_t,
    window_info: *mut ffi::cef_window_info_t,
    client: *mut *mut ffi::cef_client_t,
    _settings: *mut ffi::cef_browser_settings_t,
    extra_info: *mut *mut ffi::cef_dictionary_value_t,
    _no_javascript_access: *mut c_int,
) -> c_int {
    release_param(browser);
    release_param(frame);
    let handler = self_ as *mut LifeSpanHandler;
    let state: &Arc<SharedBrowserState> = &(*handler).state;
    let url = cef_string_to_string(target_url);
    if is_external_app_url(&url) {
        state.external_url_requests.lock().unwrap().push(url);
        state.nav_gen.fetch_add(1, Ordering::AcqRel);
        return 1;
    }
    // Blank targets (`window.open('about:blank', '_blank')` / `window.open('', '_blank')`)
    // need a live child browser so callers can script the returned Window (e.g. `win.location.href = ...`).
    if (target_disposition == ffi::CEF_WOD_NEW_POPUP || is_blank_popup_url(&url))
        && !window_info.is_null()
        && !client.is_null()
    {
        let parent_view = state.view();
        let (width, height) = if !popup_features.is_null() {
            let features = &*popup_features;
            let w = if features.width_set != 0 && features.width > 0 {
                (features.width as usize).max(100)
            } else {
                parent_view.width
            };
            let h = if features.height_set != 0 && features.height > 0 {
                (features.height as usize).max(100)
            } else {
                parent_view.height
            };
            (w, h)
        } else {
            (parent_view.width, parent_view.height)
        };
        let accelerated = state.accelerated.load(Ordering::Acquire);
        let child_state = Arc::new(SharedBrowserState::new_popup(
            width,
            height,
            parent_view.scale_factor,
            state.clone(),
            accelerated,
        ));
        if let Some(template) = state.popup_document_script.lock().unwrap().clone() {
            *child_state.popup_document_script.lock().unwrap() = Some(template.clone());
            let token = generate_popup_token();
            let script = template.replace("__MAKEPAD_POPUP_TOKEN__", &token);
            if !extra_info.is_null() {
                if let Ok(rt) = runtime() {
                    let dict = (rt.api.cef_dictionary_value_create)();
                    if !dict.is_null() {
                        if let (Some(set_string), Ok(key), Ok(val)) = (
                            (*dict).set_string,
                            CefString::new(&rt.api, "document_start_script"),
                            CefString::new(&rt.api, &script),
                        ) {
                            let key_raw = key.raw();
                            let val_raw = val.raw();
                            set_string(dict, &key_raw, &val_raw);
                            *extra_info = dict;
                        } else {
                            release_ref_counted(&mut (*dict).base as *mut _);
                        }
                    }
                }
            }
            *child_state.popup_token.lock().unwrap() = Some(token);
            *child_state.adopted_document_script.lock().unwrap() = Some(script);
        }
        let child_client = ClientHandler::allocate_for_state(child_state);
        *client = &mut (*child_client).cef_client;
        configure_windowless_info(window_info, width, height, accelerated);
        return 0;
    }
    if !url.is_empty() {
        push_open_url_request(state, url, target_disposition);
    }
    1
}

unsafe extern "system" fn request_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut RequestHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn request_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut RequestHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn request_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut RequestHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn request_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut RequestHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn request_on_before_browse(
    self_: *mut ffi::cef_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    request: *mut ffi::cef_request_t,
    _user_gesture: c_int,
    _is_redirect: c_int,
) -> c_int {
    release_param(browser);
    release_param(frame);
    let mut cancel = 0;
    if !request.is_null() {
        if let Some(get_url) = (*request).get_url {
            let url_ptr = get_url(request);
            if !url_ptr.is_null() {
                let url = cef_string_to_string(url_ptr);
                if let Ok(rt) = runtime() {
                    (rt.api.cef_string_userfree_free)(url_ptr);
                }
                if is_external_app_url(&url) {
                    let handler = self_ as *mut RequestHandler;
                    let state: &SharedBrowserState = &(*handler).state;
                    state.external_url_requests.lock().unwrap().push(url);
                    state.nav_gen.fetch_add(1, Ordering::AcqRel);
                    cancel = 1;
                }
            }
        }
        release_param(request);
    }
    cancel
}

unsafe extern "system" fn request_get_auth_credentials(
    self_: *mut ffi::cef_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    is_proxy: c_int,
    host: *const ffi::cef_string_t,
    port: c_int,
    realm: *const ffi::cef_string_t,
    scheme: *const ffi::cef_string_t,
    callback: *mut ffi::cef_auth_callback_t,
) -> c_int {
    release_param(browser);
    release_param(frame);
    if self_.is_null() || callback.is_null() {
        release_param(callback);
        return 0;
    }
    let handler = self_ as *mut RequestHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::Relaxed) + 1;
    state
        .pending_auth_requests
        .lock()
        .unwrap()
        .insert(request_id, callback as usize);
    state.auth_requests.lock().unwrap().push(AuthRequest {
        request_id,
        is_proxy: is_proxy != 0,
        host: cef_string_to_string(host),
        port,
        realm: cef_string_to_string(realm),
        scheme: cef_string_to_string(scheme),
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn request_on_render_process_terminated(
    self_: *mut ffi::cef_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    status: c_int,
    error_code: c_int,
    error_string: *const ffi::cef_string_t,
) {
    release_param(browser);
    if self_.is_null() {
        return;
    }
    let status_label = match status {
        0 => "abnormal exit",
        1 => "killed",
        2 => "crashed",
        3 => "out of memory",
        4 => "launch failed",
        5 => "integrity failure",
        _ => "terminated",
    };
    let detail = cef_string_to_string(error_string);
    let message = if detail.is_empty() {
        format!("render process {status_label} (status={status}, code={error_code})")
    } else {
        format!("render process {status_label} (status={status}, code={error_code}): {detail}")
    };
    say!("[makepad-cef] {message}");
    let handler = self_ as *mut RequestHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let mut slot = state.error.lock().unwrap();
    if slot.is_none() {
        *slot = Some(message);
    }
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
}

unsafe extern "system" fn request_on_open_urlfrom_tab(
    self_: *mut ffi::cef_request_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    target_url: *const ffi::cef_string_t,
    target_disposition: ffi::cef_window_open_disposition_t,
    _user_gesture: c_int,
) -> c_int {
    release_param(browser);
    release_param(frame);
    if !matches!(
        target_disposition,
        ffi::CEF_WOD_NEW_FOREGROUND_TAB
            | ffi::CEF_WOD_NEW_BACKGROUND_TAB
            | ffi::CEF_WOD_NEW_POPUP
            | ffi::CEF_WOD_NEW_WINDOW
    ) {
        return 0;
    }
    let handler = self_ as *mut RequestHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let url = cef_string_to_string(target_url);
    push_open_url_request(state, url, target_disposition);
    1
}

impl RequestHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut RequestHandler {
        Box::into_raw(Box::new(Self {
            cef_request_handler: ffi::cef_request_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_request_handler_t>(),
                    add_ref: Some(request_add_ref),
                    release: Some(request_release),
                    has_one_ref: Some(request_has_one_ref),
                    has_at_least_one_ref: Some(request_has_at_least_one_ref),
                },
                on_before_browse: Some(request_on_before_browse),
                on_open_urlfrom_tab: Some(request_on_open_urlfrom_tab),
                get_resource_request_handler: None,
                get_auth_credentials: Some(request_get_auth_credentials),
                on_certificate_error: None,
                on_select_client_certificate: None,
                on_render_view_ready: None,
                on_render_process_unresponsive: None,
                on_render_process_responsive: None,
                on_render_process_terminated: Some(request_on_render_process_terminated),
                on_document_available_in_main_frame: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe fn take_userfree_string(ptr: ffi::cef_string_userfree_t) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let text = cef_string_to_string(ptr);
    if let Ok(rt) = runtime() {
        (rt.api.cef_string_userfree_free)(ptr);
    }
    text
}

unsafe extern "system" fn dialog_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut DialogHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn dialog_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut DialogHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn dialog_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut DialogHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn dialog_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut DialogHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn dialog_on_file_dialog(
    self_: *mut ffi::cef_dialog_handler_t,
    browser: *mut ffi::cef_browser_t,
    mode: ffi::cef_file_dialog_mode_t,
    title: *const ffi::cef_string_t,
    default_file_path: *const ffi::cef_string_t,
    accept_filters: ffi::cef_string_list_t,
    _accept_extensions: ffi::cef_string_list_t,
    _accept_descriptions: ffi::cef_string_list_t,
    callback: *mut ffi::cef_file_dialog_callback_t,
) -> c_int {
    release_param(browser);
    if callback.is_null() {
        return 0;
    }
    let handler = self_ as *mut DialogHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::AcqRel) + 1;
    let mode = match mode {
        ffi::CEF_FILE_DIALOG_OPEN_MULTIPLE => FileDialogMode::OpenMultiple,
        ffi::CEF_FILE_DIALOG_OPEN_FOLDER => FileDialogMode::OpenFolder,
        ffi::CEF_FILE_DIALOG_SAVE => FileDialogMode::Save,
        _ => FileDialogMode::Open,
    };
    let mut filters = Vec::new();
    if !accept_filters.is_null() {
        if let Ok(rt) = runtime() {
            let count = (rt.api.cef_string_list_size)(accept_filters);
            for i in 0..count {
                let mut value = ffi::cef_string_t::default();
                if (rt.api.cef_string_list_value)(accept_filters, i, &mut value) != 0 {
                    let s = cef_string_to_string(&value);
                    (rt.api.cef_string_utf16_clear)(&mut value);
                    if !s.is_empty() {
                        filters.push(s);
                    }
                }
            }
        }
    }
    state
        .pending_file_dialogs
        .lock()
        .unwrap()
        .insert(request_id, callback as usize);
    state.file_dialog_requests.lock().unwrap().push(FileDialogRequest {
        request_id,
        mode,
        title: cef_string_to_string(title),
        default_path: cef_string_to_string(default_file_path),
        accept_filters: filters,
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn context_menu_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut ContextMenuHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn context_menu_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut ContextMenuHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn context_menu_has_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut ContextMenuHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn context_menu_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut ContextMenuHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn context_menu_run(
    self_: *mut ffi::cef_context_menu_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
    params: *mut ffi::cef_context_menu_params_t,
    model: *mut ffi::cef_menu_model_t,
    callback: *mut ffi::cef_run_context_menu_callback_t,
) -> c_int {
    release_param(browser);
    release_param(frame);
    if self_.is_null() || model.is_null() || callback.is_null() {
        release_param(params);
        release_param(model);
        release_param(callback);
        return 0;
    }
    let (x, y, link_url, unfiltered_link_url, source_url, has_image, page_url, frame_url) =
        if !params.is_null() {
            let x = (*params).get_xcoord.map_or(0, |f| f(params));
            let y = (*params).get_ycoord.map_or(0, |f| f(params));
            let link_url = (*params)
                .get_link_url
                .map_or_else(String::new, |f| take_userfree_string(f(params)));
            let unfiltered_link_url = (*params)
                .get_unfiltered_link_url
                .map_or_else(String::new, |f| take_userfree_string(f(params)));
            let source_url = (*params)
                .get_source_url
                .map_or_else(String::new, |f| take_userfree_string(f(params)));
            let has_image = (*params)
                .has_image_contents
                .is_some_and(|f| f(params) != 0);
            let page_url = (*params)
                .get_page_url
                .map_or_else(String::new, |f| take_userfree_string(f(params)));
            let frame_url = (*params)
                .get_frame_url
                .map_or_else(String::new, |f| take_userfree_string(f(params)));
            (
                x,
                y,
                link_url,
                unfiltered_link_url,
                source_url,
                has_image,
                page_url,
                frame_url,
            )
        } else {
            (0, 0, String::new(), String::new(), String::new(), false, String::new(), String::new())
        };
    release_param(params);

    let mut items = Vec::new();
    let mut actions = HashMap::new();
    let mut next_custom_id = ffi::MENU_ID_USER_FIRST;
    let push_separator = |items: &mut Vec<ContextMenuItem>| {
        if !items.is_empty() && !items.last().is_some_and(|last| last.is_separator) {
            items.push(ContextMenuItem {
                command_id: -1,
                label: String::new(),
                enabled: false,
                is_separator: true,
            });
        }
    };
    let mut push_custom = |items: &mut Vec<ContextMenuItem>, label: &str, action: ContextMenuAction| {
        let id = next_custom_id;
        next_custom_id += 1;
        actions.insert(id, action);
        items.push(ContextMenuItem {
            command_id: id,
            label: label.to_string(),
            enabled: true,
            is_separator: false,
        });
    };

    if !link_url.is_empty() {
        let copy_url = if unfiltered_link_url.is_empty() {
            link_url.clone()
        } else {
            unfiltered_link_url
        };
        push_custom(&mut items, "Open Link in New Koma", ContextMenuAction::OpenUrl(link_url));
        push_custom(&mut items, "Copy Link Address", ContextMenuAction::CopyText(copy_url));
        push_separator(&mut items);
    }

    if !source_url.is_empty() && has_image {
        push_custom(
            &mut items,
            "Open Image in New Koma",
            ContextMenuAction::OpenUrl(source_url.clone()),
        );
        push_custom(
            &mut items,
            "Save Image As...",
            ContextMenuAction::DownloadUrl(source_url.clone()),
        );
        push_custom(
            &mut items,
            "Copy Image Address",
            ContextMenuAction::CopyText(source_url),
        );
        push_separator(&mut items);
    }

    let count = (*model).get_count.map_or(0, |f| f(model));
    for i in 0..count {
        if (*model).is_visible_at.is_some_and(|f| f(model, i) == 0) {
            continue;
        }
        let item_type = (*model)
            .get_type_at
            .map_or(ffi::MENUITEMTYPE_NONE, |f| f(model, i));
        match item_type {
            ffi::MENUITEMTYPE_SEPARATOR => {
                push_separator(&mut items);
            }
            ffi::MENUITEMTYPE_COMMAND | ffi::MENUITEMTYPE_CHECK | ffi::MENUITEMTYPE_RADIO => {
                let command_id = (*model).get_command_id_at.map_or(-1, |f| f(model, i));
                if command_id == ffi::MENU_ID_PRINT {
                    continue;
                }
                if command_id == ffi::MENU_ID_VIEW_SOURCE {
                    let source_target = if !frame_url.is_empty() {
                        &frame_url
                    } else {
                        &page_url
                    };
                    if source_target.is_empty() {
                        continue;
                    }
                    actions.insert(
                        command_id,
                        ContextMenuAction::OpenUrl(format!("view-source:{source_target}")),
                    );
                }
                let label = (*model)
                    .get_label_at
                    .map_or_else(String::new, |f| take_userfree_string(f(model, i)))
                    .replace('&', "");
                let enabled = (*model).is_enabled_at.is_none_or(|f| f(model, i) != 0);
                if command_id >= 0 && !label.is_empty() {
                    items.push(ContextMenuItem {
                        command_id,
                        label,
                        enabled,
                        is_separator: false,
                    });
                }
            }
            _ => {}
        }
    }
    release_param(model);
    if !items.iter().any(|item| item.command_id == ffi::MENU_ID_RELOAD) {
        let insert_at = items
            .iter()
            .position(|item| item.is_separator)
            .unwrap_or(items.len());
        items.insert(
            insert_at,
            ContextMenuItem {
                command_id: ffi::MENU_ID_RELOAD,
                label: "Reload".to_string(),
                enabled: true,
                is_separator: false,
            },
        );
    }
    if items.last().is_some_and(|item| item.is_separator) {
        items.pop();
    }
    if items.is_empty() {
        release_param(callback);
        return 0;
    }

    let handler = self_ as *mut ContextMenuHandler;
    let state: &SharedBrowserState = &(*handler).state;
    let request_id = state.next_dialog_id.fetch_add(1, Ordering::AcqRel) + 1;
    state.pending_context_menus.lock().unwrap().insert(
        request_id,
        PendingContextMenu {
            callback: callback as usize,
            actions,
        },
    );
    state.context_menu_requests.lock().unwrap().push(ContextMenuRequest {
        request_id,
        x,
        y,
        items,
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn context_menu_dismissed(
    self_: *mut ffi::cef_context_menu_handler_t,
    browser: *mut ffi::cef_browser_t,
    frame: *mut ffi::cef_frame_t,
) {
    release_param(browser);
    release_param(frame);
    if self_.is_null() {
        return;
    }
    let handler = self_ as *mut ContextMenuHandler;
    let state: &SharedBrowserState = &(*handler).state;
    for (_, pending) in state.pending_context_menus.lock().unwrap().drain() {
        if pending.callback != 0 {
            release_ref_counted(pending.callback as *mut ffi::cef_base_ref_counted_t);
        }
    }
}

impl ContextMenuHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut ContextMenuHandler {
        Box::into_raw(Box::new(Self {
            cef_context_menu_handler: ffi::cef_context_menu_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_context_menu_handler_t>(),
                    add_ref: Some(context_menu_add_ref),
                    release: Some(context_menu_release),
                    has_one_ref: Some(context_menu_has_one_ref),
                    has_at_least_one_ref: Some(context_menu_has_at_least_one_ref),
                },
                on_before_context_menu: None,
                run_context_menu: Some(context_menu_run),
                on_context_menu_command: None,
                on_context_menu_dismissed: Some(context_menu_dismissed),
                run_quick_menu: None,
                on_quick_menu_command: None,
                on_quick_menu_dismissed: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl DialogHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DialogHandler {
        Box::into_raw(Box::new(Self {
            cef_dialog_handler: ffi::cef_dialog_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_dialog_handler_t>(),
                    add_ref: Some(dialog_add_ref),
                    release: Some(dialog_release),
                    has_one_ref: Some(dialog_has_one_ref),
                    has_at_least_one_ref: Some(dialog_has_at_least_one_ref),
                },
                on_file_dialog: Some(dialog_on_file_dialog),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn download_add_ref(self_: *mut ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut DownloadHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn download_release(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut DownloadHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn download_has_one_ref(self_: *mut ffi::cef_base_ref_counted_t) -> c_int {
    let handler = self_ as *mut DownloadHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn download_has_at_least_one_ref(
    self_: *mut ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut DownloadHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn download_can_download(
    _self: *mut ffi::cef_download_handler_t,
    browser: *mut ffi::cef_browser_t,
    _url: *const ffi::cef_string_t,
    _request_method: *const ffi::cef_string_t,
) -> c_int {
    release_param(browser);
    1
}

unsafe extern "system" fn download_on_before_download(
    self_: *mut ffi::cef_download_handler_t,
    browser: *mut ffi::cef_browser_t,
    download_item: *mut ffi::cef_download_item_t,
    suggested_name: *const ffi::cef_string_t,
    callback: *mut ffi::cef_before_download_callback_t,
) -> c_int {
    release_param(browser);
    if callback.is_null() {
        release_param(download_item);
        return 0;
    }
    let mut download_id = 0u32;
    let mut url = String::new();
    let mut item_name = String::new();
    if !download_item.is_null() {
        let valid = (*download_item).is_valid.is_none_or(|f| f(download_item) != 0);
        if valid {
            if let Some(get_id) = (*download_item).get_id {
                download_id = get_id(download_item);
            }
            if let Some(get_url) = (*download_item).get_url {
                url = take_userfree_string(get_url(download_item));
            }
            if let Some(get_name) = (*download_item).get_suggested_file_name {
                item_name = take_userfree_string(get_name(download_item));
            }
        }
        release_param(download_item);
    }
    let suggested = cef_string_to_string(suggested_name);
    let suggested_name = if !suggested.is_empty() {
        suggested
    } else if !item_name.is_empty() {
        item_name
    } else {
        "download".to_string()
    };
    let handler = self_ as *mut DownloadHandler;
    let state: &SharedBrowserState = &(*handler).state;
    state
        .pending_downloads
        .lock()
        .unwrap()
        .insert(download_id, callback as usize);
    state.download_requests.lock().unwrap().push(DownloadRequest {
        download_id,
        url,
        suggested_name,
    });
    state.nav_gen.fetch_add(1, Ordering::AcqRel);
    1
}

unsafe extern "system" fn download_on_download_updated(
    self_: *mut ffi::cef_download_handler_t,
    browser: *mut ffi::cef_browser_t,
    download_item: *mut ffi::cef_download_item_t,
    callback: *mut ffi::cef_download_item_callback_t,
) {
    release_param(browser);
    release_param(callback);
    if download_item.is_null() {
        return;
    }
    let valid = (*download_item).is_valid.is_none_or(|f| f(download_item) != 0);
    if valid {
        let complete = (*download_item).is_complete.is_some_and(|f| f(download_item) != 0);
        let canceled = (*download_item).is_canceled.is_some_and(|f| f(download_item) != 0);
        let interrupted = (*download_item).is_interrupted.is_some_and(|f| f(download_item) != 0);
        let in_progress = (*download_item).is_in_progress.is_some_and(|f| f(download_item) != 0);
        let next_state = if complete {
            Some(DownloadState::Complete)
        } else if canceled {
            Some(DownloadState::Canceled)
        } else if interrupted {
            Some(DownloadState::Interrupted)
        } else if in_progress {
            Some(DownloadState::InProgress)
        } else {
            None
        };
        if let Some(next_state) = next_state {
            let download_id = (*download_item).get_id.map_or(0, |f| f(download_item));
            let percent = (*download_item).get_percent_complete.map_or(-1, |f| f(download_item));
            let full_path = (*download_item)
                .get_full_path
                .map_or_else(String::new, |f| take_userfree_string(f(download_item)));
            let suggested_name = (*download_item)
                .get_suggested_file_name
                .map_or_else(String::new, |f| take_userfree_string(f(download_item)));
            let file_name = Path::new(&full_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or(suggested_name);
            let handler = self_ as *mut DownloadHandler;
            let state: &SharedBrowserState = &(*handler).state;
            let mut reported = state.reported_download_states.lock().unwrap();
            let prev = reported.get(&download_id).copied();
            let should_emit = match next_state {
                DownloadState::InProgress => prev != Some((next_state, percent)),
                _ => prev.map(|(s, _)| s) != Some(next_state),
            };
            if should_emit {
                reported.insert(download_id, (next_state, percent));
                state.download_updates.lock().unwrap().push(DownloadUpdate {
                    download_id,
                    file_name,
                    full_path,
                    state: next_state,
                    percent,
                });
            }
        }
    }
    release_param(download_item);
}

impl DownloadHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DownloadHandler {
        Box::into_raw(Box::new(Self {
            cef_download_handler: ffi::cef_download_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_download_handler_t>(),
                    add_ref: Some(download_add_ref),
                    release: Some(download_release),
                    has_one_ref: Some(download_has_one_ref),
                    has_at_least_one_ref: Some(download_has_at_least_one_ref),
                },
                can_download: Some(download_can_download),
                on_before_download: Some(download_on_before_download),
                on_download_updated: Some(download_on_download_updated),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn display_on_cursor_change(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    _cursor: ffi::cef_cursor_handle_t,
    type_: ffi::cef_cursor_type_t,
    _custom_cursor_info: *const ffi::cef_cursor_info_t,
) -> c_int {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let state = &(*handler).state;
    state.cursor_type.store(type_, Ordering::Relaxed);
    1
}

unsafe extern "system" fn display_on_tooltip(
    self_: *mut ffi::cef_display_handler_t,
    browser: *mut ffi::cef_browser_t,
    text: *mut ffi::cef_string_t,
) -> c_int {
    release_param(browser);
    let handler = self_ as *mut DisplayHandler;
    let state = &(*handler).state;
    *state.tooltip.lock().unwrap() = cef_string_to_string(text);
    1
}

impl DisplayHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DisplayHandler {
        Box::into_raw(Box::new(Self {
            cef_display_handler: ffi::cef_display_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_display_handler_t>(),
                    add_ref: Some(display_add_ref),
                    release: Some(display_release),
                    has_one_ref: Some(display_has_one_ref),
                    has_at_least_one_ref: Some(display_has_at_least_one_ref),
                },
                on_address_change: Some(display_on_address_change),
                on_title_change: Some(display_on_title_change),
                on_favicon_urlchange: Some(display_on_favicon_urlchange),
                on_fullscreen_mode_change: None,
                on_tooltip: Some(display_on_tooltip),
                on_status_message: None,
                on_console_message: Some(display_on_console_message),
                on_auto_resize: None,
                on_loading_progress_change: Some(display_on_loading_progress_change),
                on_cursor_change: Some(display_on_cursor_change),
                on_media_access_change: None,
                on_contents_bounds_change: None,
                get_root_window_screen_rect: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl LoadHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut LoadHandler {
        Box::into_raw(Box::new(Self {
            cef_load_handler: ffi::cef_load_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_load_handler_t>(),
                    add_ref: Some(load_add_ref),
                    release: Some(load_release),
                    has_one_ref: Some(load_has_one_ref),
                    has_at_least_one_ref: Some(load_has_at_least_one_ref),
                },
                on_loading_state_change: Some(load_on_loading_state_change),
                on_load_start: Some(load_on_load_start),
                on_load_end: None,
                on_load_error: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl LifeSpanHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut LifeSpanHandler {
        Box::into_raw(Box::new(Self {
            cef_life_span_handler: ffi::cef_life_span_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_life_span_handler_t>(),
                    add_ref: Some(life_span_add_ref),
                    release: Some(life_span_release),
                    has_one_ref: Some(life_span_has_one_ref),
                    has_at_least_one_ref: Some(life_span_has_at_least_one_ref),
                },
                on_before_popup: Some(life_span_on_before_popup),
                on_before_popup_aborted: None,
                on_before_dev_tools_popup: None,
                on_after_created: Some(life_span_on_after_created),
                do_close: None,
                on_before_close: Some(life_span_on_before_close),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn life_span_on_after_created(
    self_: *mut ffi::cef_life_span_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    if browser.is_null() {
        return;
    }
    let handler = self_ as *mut LifeSpanHandler;
    let state = (*handler).state.clone();
    let parent = state.popup_parent.lock().unwrap().take();
    if let Some((parent_state, accelerated)) = parent {
        if let Some(add_ref) = (*browser).base.add_ref {
            add_ref(&mut (*browser).base);
        }
        if let Ok(runtime) = runtime() {
            runtime.live_browsers.fetch_add(1, Ordering::AcqRel);
        }
        let popup_browser = Browser::from_popup(browser, state, accelerated);
        parent_state
            .popup_browsers
            .lock()
            .unwrap()
            .push(popup_browser);
        parent_state.nav_gen.fetch_add(1, Ordering::AcqRel);
    }
    release_param(browser);
}

/// The browser is gone: one fewer for `shutdown` to wait for.
unsafe extern "system" fn life_span_on_before_close(
    self_: *mut ffi::cef_life_span_handler_t,
    browser: *mut ffi::cef_browser_t,
) {
    release_param(browser);
        if !self_.is_null() {
        let handler = self_ as *mut LifeSpanHandler;
        let state: &SharedBrowserState = &(*handler).state;
        state.closed.store(true, Ordering::Release);
        for (_, raw) in state.pending_file_dialogs.lock().unwrap().drain() {
            if raw != 0 {
                release_ref_counted(raw as *mut ffi::cef_base_ref_counted_t);
            }
        }
        for (_, pending) in state.pending_context_menus.lock().unwrap().drain() {
            if pending.callback != 0 {
                release_ref_counted(pending.callback as *mut ffi::cef_base_ref_counted_t);
            }
        }
        for (_, raw) in state.pending_downloads.lock().unwrap().drain() {
            if raw != 0 {
                release_ref_counted(raw as *mut ffi::cef_base_ref_counted_t);
            }
        }
        for (_, raw) in state.pending_js_dialogs.lock().unwrap().drain() {
            if raw != 0 {
                release_ref_counted(raw as *mut ffi::cef_base_ref_counted_t);
            }
        }
        for (_, raw) in state.pending_auth_requests.lock().unwrap().drain() {
            if raw != 0 {
                release_ref_counted(raw as *mut ffi::cef_base_ref_counted_t);
            }
        }
        for (_, pending) in state.pending_permissions.lock().unwrap().drain() {
            let raw = match pending {
                PendingPermission::Media { callback, .. } => callback,
                PendingPermission::Prompt { callback, .. } => callback,
            };
            if raw != 0 {
                release_ref_counted(raw as *mut ffi::cef_base_ref_counted_t);
            }
        }
    }
    if let Ok(runtime) = runtime() {
        let mut count = runtime.live_browsers.load(Ordering::Acquire);
        while let Err(now) = runtime.live_browsers.compare_exchange(count, count.saturating_sub(1), Ordering::AcqRel, Ordering::Acquire) {
            count = now;
        }
    }
}

impl CompletionCallback {
    fn allocate(done: Arc<AtomicBool>) -> *mut CompletionCallback {
        Box::into_raw(Box::new(Self {
            cef_callback: ffi::cef_completion_callback_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_completion_callback_t>(),
                    add_ref: Some(completion_add_ref),
                    release: Some(completion_release),
                    has_one_ref: Some(completion_has_one_ref),
                    has_at_least_one_ref: Some(completion_has_at_least_one_ref),
                },
                on_complete: Some(completion_on_complete),
            },
            ref_count: AtomicUsize::new(1),
            done,
        }))
    }
}

unsafe extern "system" fn completion_on_complete(self_: *mut ffi::cef_completion_callback_t) {
    let callback = self_ as *mut CompletionCallback;
    (*callback).done.store(true, Ordering::Release);
}

/// Write the profile out now — its cookies, which Chromium commits in
/// batches half a minute apart and does not commit for a process that
/// simply ends. Call it when the app is told it is shutting down: on macOS
/// the platform terminates the process from inside the event loop, so
/// nothing after `event_loop` (and so [`shutdown`]) ever runs, and a login
/// made in the last half minute of a session would be gone at the next
/// launch. Waits for the store's answer on the loop, bounded; harmless to
/// call more than once or with pages still open.
#[cfg(not(target_os = "macos"))]
pub fn flush_profile() {
    let Ok(runtime) = runtime() else {
        return;
    };
    {
        let state = runtime.state.lock().unwrap();
        if !state.initialized || state.shutting_down {
            return;
        }
    }
    let flushed = flush_cookies(runtime);
    say!("[makepad-cef] profile: cookie store {flushed}");
}

/// The cookie flush itself: asked of the global store, waited for on the
/// loop, bounded so a store that never answers does not hold the process.
#[cfg(not(target_os = "macos"))]
fn flush_cookies(runtime: &Runtime) -> String {
    let done = Arc::new(AtomicBool::new(false));
    unsafe {
        let manager = (runtime.api.cef_cookie_manager_get_global_manager)(ptr::null_mut());
        if manager.is_null() {
            return "not flushed: no global cookie manager".to_string();
        }
        let asked = match (*manager).flush_store {
            Some(flush_store) => {
                let callback = CompletionCallback::allocate(done.clone());
                flush_store(manager, &mut (*callback).cef_callback) != 0
            }
            None => false,
        };
        release_ref_counted(&mut (*manager).base as *mut _);
        if !asked {
            return "not flushed: flush_store refused".to_string();
        }
    }
    let started = Instant::now();
    let deadline = started + std::time::Duration::from_secs(2);
    while !done.load(Ordering::Acquire) && Instant::now() < deadline {
        do_message_loop_work_impl();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if done.load(Ordering::Acquire) {
        format!("flushed in {} ms", started.elapsed().as_millis())
    } else {
        "flush not confirmed within 2 s".to_string()
    }
}

impl DownloadImageCallback {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DownloadImageCallback {
        Box::into_raw(Box::new(Self {
            cef_callback: ffi::cef_download_image_callback_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_download_image_callback_t>(),
                    add_ref: Some(download_image_add_ref),
                    release: Some(download_image_release),
                    has_one_ref: Some(download_image_has_one_ref),
                    has_at_least_one_ref: Some(download_image_has_at_least_one_ref),
                },
                on_download_image_finished: Some(download_image_on_finished),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

unsafe extern "system" fn render_on_ime_composition_range_changed(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    _selected_range: *const ffi::cef_range_t,
    character_bounds_count: usize,
    character_bounds: *const ffi::cef_rect_t,
) {
    release_param(browser);
    if character_bounds_count > 0 && !character_bounds.is_null() {
        let bounds = std::slice::from_raw_parts(character_bounds, character_bounds_count);
        let r = bounds[bounds.len() - 1];
        let render = &*(self_ as *mut RenderHandler);
        *render.state.ime_caret.lock().unwrap() = Some((r.x, r.y, r.width, r.height));
    }
}

unsafe extern "system" fn render_on_text_selection_changed(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    selected_text: *const ffi::cef_string_t,
    _selected_range: *const ffi::cef_range_t,
) {
    release_param(browser);
    let render = &*(self_ as *mut RenderHandler);
    *render.state.selection.lock().unwrap() = cef_string_to_string(selected_text);
}

unsafe extern "system" fn render_on_virtual_keyboard_requested(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    input_mode: ffi::cef_text_input_mode_t,
) {
    release_param(browser);
    let render = self_ as *mut RenderHandler;
    (*render)
        .state
        .set_editable_focus(input_mode != TEXT_INPUT_MODE_NONE);
}

unsafe extern "system" fn drag_on_drag_enter(
    _self: *mut ffi::cef_drag_handler_t,
    browser: *mut ffi::cef_browser_t,
    drag_data: *mut ffi::cef_drag_data_t,
    _mask: ffi::cef_drag_operations_mask_t,
) -> c_int {
    release_param(browser);
    release_param(drag_data);
    0
}

unsafe fn take_nonempty_userfree_string(s: ffi::cef_string_userfree_t) -> Option<String> {
    let out = take_userfree_string(s);
    (!out.is_empty()).then_some(out)
}

unsafe extern "system" fn render_start_dragging(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    drag_data: *mut ffi::cef_drag_data_t,
    allowed_ops: ffi::cef_drag_operations_mask_t,
    x: c_int,
    y: c_int,
) -> c_int {
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    let mut payload = DragPayload::default();
    if !drag_data.is_null() {
        if let Ok(rt) = runtime() {
            if let Some(get_file_paths) = (*drag_data).get_file_paths {
                let list = (rt.api.cef_string_list_alloc)();
                if !list.is_null() {
                    if get_file_paths(drag_data, list) != 0 {
                        let count = (rt.api.cef_string_list_size)(list);
                        for i in 0..count {
                            let mut value = ffi::cef_string_t::default();
                            if (rt.api.cef_string_list_value)(list, i, &mut value) != 0 {
                                let path = cef_string_to_string(&value);
                                (rt.api.cef_string_utf16_clear)(&mut value);
                                if !path.is_empty() {
                                    payload.file_paths.push(path);
                                }
                            }
                        }
                    }
                    (rt.api.cef_string_list_free)(list);
                }
            }
            if let Some(get_fragment_text) = (*drag_data).get_fragment_text {
                payload.text = take_nonempty_userfree_string(get_fragment_text(drag_data));
            }
            if let Some(get_link_url) = (*drag_data).get_link_url {
                payload.url = take_nonempty_userfree_string(get_link_url(drag_data));
            }
        }
        if let Some(clone_fn) = (*drag_data).clone {
            let cloned = clone_fn(drag_data);
            if !cloned.is_null() {
                if let Some(reset) = (*cloned).reset_file_contents {
                    reset(cloned);
                }
                *state.source_drag_data.lock().unwrap() = Some(CefDragDataPtr(cloned));
            }
        }
    }
    state.start_drag_requests.lock().unwrap().push(StartDragRequest {
        payload,
        allowed_ops: allowed_ops as u32,
        x,
        y,
    });
    release_param(browser);
    release_param(drag_data);
    1
}

unsafe extern "system" fn render_update_drag_cursor(
    self_: *mut ffi::cef_render_handler_t,
    browser: *mut ffi::cef_browser_t,
    operation: ffi::cef_drag_operations_mask_t,
) {
    release_param(browser);
    let render = self_ as *mut RenderHandler;
    let state = &(*render).state;
    state.drag_cursor_op.store(operation as u32, Ordering::Relaxed);
}

impl DragHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut DragHandler {
        Box::into_raw(Box::new(Self {
            cef_drag_handler: ffi::cef_drag_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_drag_handler_t>(),
                    add_ref: Some(drag_add_ref),
                    release: Some(drag_release),
                    has_one_ref: Some(drag_has_one_ref),
                    has_at_least_one_ref: Some(drag_has_at_least_one_ref),
                },
                on_drag_enter: Some(drag_on_drag_enter),
                on_draggable_regions_changed: None,
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl RenderHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut RenderHandler {
        Box::into_raw(Box::new(Self {
            cef_render_handler: ffi::cef_render_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_render_handler_t>(),
                    add_ref: Some(render_add_ref),
                    release: Some(render_release),
                    has_one_ref: Some(render_has_one_ref),
                    has_at_least_one_ref: Some(render_has_at_least_one_ref),
                },
                get_accessibility_handler: None,
                get_root_screen_rect: Some(render_get_root_screen_rect),
                get_view_rect: Some(render_get_view_rect),
                get_screen_point: Some(render_get_screen_point),
                get_screen_info: Some(render_get_screen_info),
                on_popup_show: Some(render_on_popup_show),
                on_popup_size: Some(render_on_popup_size),
                on_paint: Some(render_on_paint),
                on_accelerated_paint: Some(render_on_accelerated_paint),
                get_touch_handle_size: None,
                on_touch_handle_state_changed: None,
                start_dragging: Some(render_start_dragging),
                update_drag_cursor: Some(render_update_drag_cursor),
                on_scroll_offset_changed: None,
                on_ime_composition_range_changed: Some(render_on_ime_composition_range_changed),
                on_text_selection_changed: Some(render_on_text_selection_changed),
                on_virtual_keyboard_requested: Some(render_on_virtual_keyboard_requested),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl AudioHandler {
    fn allocate(state: Arc<SharedBrowserState>) -> *mut AudioHandler {
        Box::into_raw(Box::new(Self {
            cef_audio_handler: ffi::cef_audio_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_audio_handler_t>(),
                    add_ref: Some(audio_add_ref),
                    release: Some(audio_release),
                    has_one_ref: Some(audio_has_one_ref),
                    has_at_least_one_ref: Some(audio_has_at_least_one_ref),
                },
                get_audio_parameters: Some(audio_get_parameters),
                on_audio_stream_started: Some(audio_on_stream_started),
                on_audio_stream_packet: Some(audio_on_stream_packet),
                on_audio_stream_stopped: Some(audio_on_stream_stopped),
                on_audio_stream_error: Some(audio_on_stream_error),
            },
            ref_count: AtomicUsize::new(1),
            state,
        }))
    }
}

impl ClientHandler {
    fn allocate_for_state(state: Arc<SharedBrowserState>) -> *mut ClientHandler {
        Self::allocate(
            RenderHandler::allocate(state.clone()),
            DisplayHandler::allocate(state.clone()),
            LoadHandler::allocate(state.clone()),
            LifeSpanHandler::allocate(state.clone()),
            RequestHandler::allocate(state.clone()),
            ContextMenuHandler::allocate(state.clone()),
            DialogHandler::allocate(state.clone()),
            DownloadHandler::allocate(state.clone()),
            DragHandler::allocate(state.clone()),
            JsDialogHandler::allocate(state.clone()),
            PermissionHandler::allocate(state.clone()),
            AudioHandler::allocate(state),
        )
    }

    fn allocate(
        render_handler: *mut RenderHandler,
        display_handler: *mut DisplayHandler,
        load_handler: *mut LoadHandler,
        life_span_handler: *mut LifeSpanHandler,
        request_handler: *mut RequestHandler,
        context_menu_handler: *mut ContextMenuHandler,
        dialog_handler: *mut DialogHandler,
        download_handler: *mut DownloadHandler,
        drag_handler: *mut DragHandler,
        jsdialog_handler: *mut JsDialogHandler,
        permission_handler: *mut PermissionHandler,
        audio_handler: *mut AudioHandler,
    ) -> *mut ClientHandler {
        Box::into_raw(Box::new(Self {
            cef_client: ffi::cef_client_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_client_t>(),
                    add_ref: Some(client_add_ref),
                    release: Some(client_release),
                    has_one_ref: Some(client_has_one_ref),
                    has_at_least_one_ref: Some(client_has_at_least_one_ref),
                },
                get_audio_handler: Some(client_get_audio_handler),
                get_command_handler: Some(client_null_handler),
                get_context_menu_handler: Some(client_get_context_menu_handler),
                get_dialog_handler: Some(client_get_dialog_handler),
                get_display_handler: Some(client_get_display_handler),
                get_download_handler: Some(client_get_download_handler),
                get_drag_handler: Some(client_get_drag_handler),
                get_find_handler: Some(client_null_handler),
                get_focus_handler: Some(client_null_handler),
                get_frame_handler: Some(client_null_handler),
                get_permission_handler: Some(client_get_permission_handler),
                get_jsdialog_handler: Some(client_get_jsdialog_handler),
                get_keyboard_handler: Some(client_null_handler),
                get_life_span_handler: Some(client_get_life_span_handler),
                get_load_handler: Some(client_get_load_handler),
                get_print_handler: Some(client_null_handler),
                get_render_handler: Some(client_get_render_handler),
                get_request_handler: Some(client_get_request_handler),
                on_process_message_received: None,
            },
            ref_count: AtomicUsize::new(1),
            render_handler,
            display_handler,
            load_handler,
            life_span_handler,
            request_handler,
            context_menu_handler,
            dialog_handler,
            download_handler,
            drag_handler,
            jsdialog_handler,
            permission_handler,
            audio_handler,
        }))
    }
}

impl BrowserProcessHandler {
    fn allocate() -> *mut BrowserProcessHandler {
        Box::into_raw(Box::new(Self {
            cef_browser_process_handler: ffi::cef_browser_process_handler_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_browser_process_handler_t>(),
                    add_ref: Some(browser_process_add_ref),
                    release: Some(browser_process_release),
                    has_one_ref: Some(browser_process_has_one_ref),
                    has_at_least_one_ref: Some(browser_process_has_at_least_one_ref),
                },
                on_register_custom_preferences: None,
                on_context_initialized: None,
                on_before_child_process_launch: None,
                on_already_running_app_relaunch: Some(browser_process_on_already_running_app_relaunch),
                on_schedule_message_pump_work: Some(browser_process_on_schedule_message_pump_work),
                get_default_client: None,
                get_default_request_context_handler: None,
            },
            ref_count: AtomicUsize::new(1),
        }))
    }
}

impl AppHandler {
    fn allocate() -> *mut AppHandler {
        let browser_process_handler = BrowserProcessHandler::allocate();
        Box::into_raw(Box::new(Self {
            cef_app: ffi::cef_app_t {
                base: ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<ffi::cef_app_t>(),
                    add_ref: Some(app_add_ref),
                    release: Some(app_release),
                    has_one_ref: Some(app_has_one_ref),
                    has_at_least_one_ref: Some(app_has_at_least_one_ref),
                },
                on_before_command_line_processing: Some(app_on_before_command_line_processing),
                on_register_custom_schemes: None,
                get_resource_bundle_handler: None,
                get_browser_process_handler: Some(app_get_browser_process_handler),
                get_render_process_handler: None,
            },
            ref_count: AtomicUsize::new(1),
            browser_process_handler,
        }))
    }
}

impl Browser {
    pub fn request_devtools_target(&self) -> Result<DevToolsTargetRequest> {
        let message = format!(r#"{{"id":{TARGET_INFO_MESSAGE_ID},"method":"Target.getTargetInfo"}}"#);
        self.request_devtools(TARGET_INFO_MESSAGE_ID, message, None)
    }

    fn request_devtools(
        &self, message_id: c_int, message: String, before: Option<&'static str>,
    ) -> Result<DevToolsTargetRequest> {
        let (reply, rx) = sync_channel(1);
        let request = DevToolsTargetRequest {
            reply: rx,
            registration: Arc::new(AtomicUsize::new(0)),
            started: Instant::now(),
        };
        let registration = request.registration.clone();
        self.with_host(move |host| unsafe {
            let (Some(add), Some(send)) =
                ((*host).add_dev_tools_message_observer, (*host).send_dev_tools_message)
            else {
                let _ = reply.try_send(Err(Error::new("CEF DevTools API unavailable")));
                return Ok(());
            };
            let observer = Box::into_raw(Box::new(TargetInfoObserver {
                cef_observer: ffi::cef_dev_tools_message_observer_t {
                    base: ffi::cef_base_ref_counted_t {
                        size: std::mem::size_of::<ffi::cef_dev_tools_message_observer_t>(),
                        add_ref: Some(target_info_add_ref),
                        release: Some(target_info_release),
                        has_one_ref: Some(target_info_has_one_ref),
                        has_at_least_one_ref: Some(target_info_has_at_least_one_ref),
                    },
                    on_dev_tools_message: None,
                    on_dev_tools_method_result: Some(target_info_result),
                    on_dev_tools_event: None,
                    on_dev_tools_agent_attached: None,
                    on_dev_tools_agent_detached: None,
                },
                ref_count: AtomicUsize::new(1),
                message_id,
                reply: reply.clone(),
            }));
            let handle = add(host, &mut (*observer).cef_observer);
            if handle.is_null() {
                let _ = reply.try_send(Err(Error::new("CEF did not register the DevTools observer")));
                return Ok(());
            }
            registration.store(handle as usize, Ordering::Release);
            if before.is_some_and(|cmd| send(host, cmd.as_ptr().cast(), cmd.len()) == 0)
                || send(host, message.as_ptr().cast(), message.len()) == 0
            {
                let _ = reply.try_send(Err(Error::new("CEF rejected the DevTools request")));
            }
            Ok(())
        })?;
        Ok(request)
    }

    /// Select Chromium's native light/dark appearance for this profile.
    /// Offscreen pages also need their media environment updated: they have
    /// no native Chrome window to propagate the profile theme to Blink.
    /// Call on the same UI thread that pumps CEF.
    pub fn set_dark_mode(&mut self, dark: bool) -> Result<()> {
        self.with_host(move |host| unsafe {
            let get = (*host).get_request_context
                .ok_or_else(|| Error::new("CEF request context unavailable"))?;
            let context = get(host);
            if context.is_null() {
                return Err(Error::new("CEF returned a null request context"));
            }
            let result = match (*context).set_chrome_color_scheme {
                Some(set) => {
                    set(context, if dark {ffi::CEF_COLOR_VARIANT_DARK} else {ffi::CEF_COLOR_VARIANT_LIGHT}, 0);
                    Ok(())
                }
                None => Err(Error::new("CEF color scheme API unavailable")),
            };
            release_ref_counted(&mut (*context).base.base as *mut _);
            result?;
            let send = (*host).send_dev_tools_message
                .ok_or_else(|| Error::new("CEF media environment API unavailable"))?;
            // CEF's in-process protocol transport updates the renderer media
            // environment. This opens no tools window, enables no debugger and
            // leaves pages, CSS, navigation history and form state intact.
            static NEXT_APPEARANCE_ID: AtomicU32 = AtomicU32::new(1);
            let id = NEXT_APPEARANCE_ID.fetch_add(1, Ordering::Relaxed);
            let value = if dark {"dark"} else {"light"};
            let message = format!(r#"{{"id":{id},"method":"Emulation.setEmulatedMedia","params":{{"features":[{{"name":"prefers-color-scheme","value":"{value}"}}]}}}}"#);
            if send(host, message.as_ptr().cast(), message.len()) == 0 {
                return Err(Error::new("CEF rejected the page color scheme update"));
            }
            Ok(())
        })
    }

    /// The latest error from queued native work (including browser creation).
    pub fn take_error(&mut self) -> Option<String> {
        self.error
            .lock()
            .unwrap()
            .take()
            .or_else(|| self.state.error.lock().unwrap().take())
    }

    fn with_browser(&self, f: impl FnOnce(*mut ffi::cef_browser_t) -> Result<()> + Send + 'static) -> Result<()> {
        #[cfg(not(target_os = "macos"))]
        {
            let browser = self.browser.load(Ordering::Acquire) as *mut ffi::cef_browser_t;
            if browser.is_null() { return Err(Error::new("browser is closed")); }
            f(browser)
        }
        #[cfg(target_os = "macos")]
        {
            let browser = self.browser.clone();
            let error = self.error.clone();
            on_cef_thread(move || {
                let browser = browser.load(Ordering::Acquire) as *mut ffi::cef_browser_t;
                if !browser.is_null() {
                    if let Err(err) = f(browser) { *error.lock().unwrap() = Some(err.to_string()); }
                }
            })
        }
    }

    fn with_host(&self, f: impl FnOnce(*mut ffi::cef_browser_host_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_browser(move |browser| unsafe {
            let host = (*browser).get_host.ok_or_else(|| Error::new("cef_browser_t::get_host missing"))?(browser);
            if host.is_null() { return Err(Error::new("cef_browser_t::get_host returned null")); }
            let result = f(host);
            release_ref_counted(&mut (*host).base as *mut _);
            result
        })
    }

    fn with_focused_frame(&self, f: impl FnOnce(*mut ffi::cef_frame_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_frame(true, f)
    }

    fn with_main_frame(&self, f: impl FnOnce(*mut ffi::cef_frame_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_frame(false, f)
    }

    fn with_frame(&self, focused: bool, f: impl FnOnce(*mut ffi::cef_frame_t) -> Result<()> + Send + 'static) -> Result<()> {
        self.with_browser(move |browser| unsafe {
            let mut frame = if focused {
                (*browser).get_focused_frame.map_or(ptr::null_mut(), |get| get(browser))
            } else { ptr::null_mut() };
            if frame.is_null() {
                frame = (*browser).get_main_frame.ok_or_else(|| Error::new("cef_browser_t::get_main_frame missing"))?(browser);
            }
            if frame.is_null() { return Err(Error::new("CEF returned a null frame")); }
            let result = f(frame);
            release_ref_counted(&mut (*frame).base as *mut _);
            result
        })
    }

    /// `width`/`height` are the PIXEL size of the surface the page is drawn
    /// into; `scale_factor` is the display scale. CEF works in points: the
    /// view rect it sees is `width/scale x height/scale`, and it paints
    /// `width x height` pixels. Mouse coordinates handed to `send_mouse_*`
    /// are in points as well.
    pub fn new(url: &str, width: usize, height: usize, scale_factor: f32) -> Result<Self> {
        Self::new_with_options(url, width, height, scale_factor, BrowserOptions::default())
    }

    /// [`Self::new`] with a say in how the browser paints.
    pub fn new_with_options(
        url: &str,
        width: usize,
        height: usize,
        scale_factor: f32,
        options: BrowserOptions,
    ) -> Result<Self> {
        let state = Arc::new(SharedBrowserState::new(width, height, scale_factor));
        let browser = Arc::new(AtomicUsize::new(0));
        let error = Arc::new(Mutex::new(None));
        let accelerated = accelerated_paint_available() && !options.software_frames;
        let url = url.to_string();
        let native_state = state.clone();
        let native_browser = browser.clone();
        let native_error = error.clone();
        on_cef_thread(move || {
            let state = native_state;
            let result: Result<usize> = (|| {
                ensure_initialized()?;
                let runtime = runtime()?;

                let logical = state.view();
                state.accelerated.store(accelerated, Ordering::Release);
                let client = ClientHandler::allocate_for_state(state.clone());

                let url = CefString::new(
                    &runtime.api,
                    if url.is_empty() { "about:blank" } else { &url },
                )?;
                let bounds = ffi::cef_rect_t {
                    x: 0,
                    y: 0,
                    width: logical.width as c_int,
                    height: logical.height as c_int,
                };
                #[cfg(target_os = "macos")]
                let mut window_info = ffi::cef_window_info_t {
                    size: std::mem::size_of::<ffi::cef_window_info_t>(),
                    window_name: ffi::cef_string_t::default(),
                    bounds,
                    hidden: 0,
                    parent_view: ptr::null_mut(),
                    windowless_rendering_enabled: 1,
                    shared_texture_enabled: accelerated as c_int,
                    external_begin_frame_enabled: 0,
                    view: ptr::null_mut(),
                    runtime_style: 0,
                };
                #[cfg(windows)]
                let mut window_info = ffi::cef_window_info_t {
                    size: std::mem::size_of::<ffi::cef_window_info_t>(),
                    ex_style: 0,
                    window_name: ffi::cef_string_t::default(),
                    style: 0,
                    bounds,
                    parent_window: ptr::null_mut(),
                    menu: ptr::null_mut(),
                    windowless_rendering_enabled: 1,
                    shared_texture_enabled: accelerated as c_int,
                    external_begin_frame_enabled: 0,
                    window: ptr::null_mut(),
                    runtime_style: 0,
                };
                #[cfg(target_os = "linux")]
                let mut window_info = ffi::cef_window_info_t {
                    size: std::mem::size_of::<ffi::cef_window_info_t>(),
                    bounds,
                    windowless_rendering_enabled: 1,
                    shared_texture_enabled: accelerated as c_int,
                    ..Default::default()
                };
                let mut browser_settings = ffi::cef_browser_settings_t {
                    size: std::mem::size_of::<ffi::cef_browser_settings_t>(),
                    windowless_frame_rate: 60,
                    // Themed, not black: what the page area shows before the site
                    // has composited anything, and behind area a reflow has not
                    // reached yet.
                    background_color: background_color(),
                    ..Default::default()
                };

                let browser = unsafe {
                    (runtime.api.cef_browser_host_create_browser_sync)(
                        &mut window_info,
                        &mut (*client).cef_client,
                        &url.value,
                        &mut browser_settings,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    )
                };

                if browser.is_null() {
                    unsafe {
                        release_ref_counted(&mut (*client).cef_client.base as *mut _);
                    }
                    return Err(Error::new(
                        "cef_browser_host_create_browser_sync returned null",
                    ));
                }
                runtime.live_browsers.fetch_add(1, Ordering::AcqRel);

                Ok(browser as usize)
            })();
            match result {
                Ok(ptr) => {
                    native_browser.store(ptr, Ordering::Release);
                    #[cfg(target_os = "macos")]
                    if let Ok(runtime) = runtime() {
                        let mut browsers = runtime.browsers.lock().unwrap();
                        browsers.retain(|browser| browser.strong_count() != 0);
                        browsers.push(Arc::downgrade(&native_browser));
                    }
                }
                Err(err) => *native_error.lock().unwrap() = Some(err.to_string()),
            }
        })?;

        #[cfg(not(target_os = "macos"))]
        if let Some(err) = error.lock().unwrap().take() {
            return Err(Error::new(err));
        }
        let mut this = Self {
            browser,
            error,
            state,
            width: 0,
            height: 0,
            scale_factor: 0.0,
            page_zoom: 1.0,
            visual_pinch: None,
            accelerated,
            hidden: false,
            audio: None,
        };
        let _ = this.resize(width, height, scale_factor);
        schedule_pump_work(0);
        Ok(this)
    }

    /// True when this browser was created with `shared_texture_enabled`, i.e.
    /// frames arrive through `on_accelerated_paint` as IOSurfaces.
    pub fn is_accelerated(&self) -> bool {
        self.accelerated
    }

    /// Which path has actually delivered frames so far.
    pub fn render_mode(&self) -> RenderMode {
        let accel = self.state.accel.lock().unwrap().frames;
        let software = self.state.software_frames.load(Ordering::Acquire);
        if accel > 0 {
            RenderMode::Accelerated
        } else if software > 0 {
            RenderMode::Software
        } else {
            RenderMode::None
        }
    }

    pub fn accelerated_stats(&self) -> AcceleratedStats {
        let stats = *self.state.accel.lock().unwrap();
        AcceleratedStats {
            frames: stats.frames,
            last_width: stats.last_width,
            last_height: stats.last_height,
            last_format: stats.last_format,
            last_blit_micros: stats.last_blit_micros,
            total_blit_micros: stats.total_blit_micros,
            dropped_no_target: stats.dropped_no_target,
            target_frames: stats.target_frames,
            last_copy_width: stats.last_copy_width,
            last_copy_height: stats.last_copy_height,
        }
    }

    /// Register the client-owned IOSurface that accelerated paints are copied
    /// into. `handle` is the IOSurface ID from HAL `TextureShared`; the
    /// embedder keeps the HAL texture alive and CEF retains its surface view.
    /// The surface pixel format must be BGRA8.
    ///
    /// The surface may be LARGER than the browser view — the blit fills its
    /// top-left `min(paint, target)` corner and `AcceleratedStats::
    /// last_copy_*` says how much of it holds page pixels. Over-allocating is
    /// how an embedder survives a drag-resize without a new surface (and a
    /// blank frame) at every step. A newly registered surface starts blank:
    /// `target_frames` counts blits into it, so keep showing the previous one
    /// until it is non-zero.
    #[cfg(target_os = "macos")]
    pub fn set_accelerated_target(
        &mut self,
        handle: u64,
        width: usize,
        height: usize,
    ) -> Result<()> {
        let id = u32::try_from(handle).map_err(|_| Error::new("invalid IOSurface ID"))?;
        let iosurface = unsafe { IOSurfaceLookup(id) };
        if iosurface.is_null() {
            return Err(Error::new(
                "the HAL's shared surface is no longer available",
            ));
        }
        let result = (|| {
            if width == 0 || height == 0 {
                let old = self.state.accel_target.lock().unwrap().take();
                drop(old);
                return Ok(());
            }
            let metal = metal_blit().ok_or_else(|| Error::new("no Metal device for CEF blits"))?;
            {
                let current = self.state.accel_target.lock().unwrap();
                if let Some(current) = current.as_ref() {
                    if current.iosurface == iosurface as usize
                        && current.width == width
                        && current.height == height
                    {
                        return Ok(());
                    }
                }
            }
            let texture = unsafe {
                metal_texture_for_iosurface(
                    metal.device(),
                    iosurface,
                    width,
                    height,
                    MTL_PIXEL_FORMAT_BGRA8_UNORM,
                )
            };
            if texture.is_null() {
                return Err(Error::new(format!(
                    "failed to wrap the {width}x{height} target IOSurface in a Metal texture"
                )));
            }
            unsafe {
                CFRetain(iosurface as *const c_void);
            }
            let replacement = Arc::new(AccelTarget {
                iosurface: iosurface as usize,
                texture: texture as usize,
                width,
                height,
            });
            let old = {
                let mut current = self.state.accel_target.lock().unwrap();
                let old = current.replace(replacement);
                let mut stats = self.state.accel.lock().unwrap();
                stats.target_frames = 0;
                stats.last_copy_width = 0;
                stats.last_copy_height = 0;
                old
            };
            drop(old);
            // The page may be idle: ask for a repaint so the new surface fills.
            let _ = self.with_host(move |host| unsafe {
                if let Some(invalidate) = (*host).invalidate {
                    invalidate(host, ffi::PET_VIEW);
                }
                Ok(())
            });
            Ok(())
        })();
        unsafe {
            CFRelease(iosurface as *const c_void);
        }
        result
    }
    /// Send accelerated frames to `sink` (None: back to the target set with
    /// `set_accelerated_target`). See [`crate::FrameSink`].
    pub fn set_frame_sink(&mut self, sink: Option<Arc<dyn crate::FrameSink>>) {
        *self.state.frame_sink.lock().unwrap() = sink;
        #[cfg(target_os = "macos")]
        self.state.sink_targets.lock().unwrap().clear();
        // The page may be idle: ask for a frame for the new sink.
        let _ = self.with_host(move |host| unsafe {
            if let Some(invalidate) = (*host).invalidate {
                invalidate(host, ffi::PET_VIEW);
            }
            Ok(())
        });
    }

    #[cfg(target_os = "macos")]
    pub fn clear_accelerated_target(&mut self) {
        let old = self.state.accel_target.lock().unwrap().take();
        drop(old);
    }

    /// Monotonic count of accelerated frames copied into the target; the
    /// embedder redraws when it changes.
    pub fn accelerated_frame_counter(&self) -> u64 {
        self.state.accel_frames.load(Ordering::Acquire)
    }

    /// Bumps whenever title / url / loading state / favicon / popup queue
    /// change.
    pub fn nav_generation(&self) -> u64 {
        self.state.nav_gen.load(Ordering::Acquire)
    }

    pub fn title(&self) -> String {
        self.state.nav().title
    }

    pub fn url(&self) -> String {
        self.state.nav().url
    }

    pub fn is_loading(&self) -> bool {
        self.state.nav().loading
    }

    pub fn loading_progress(&self) -> f64 {
        self.state.nav().loading_progress
    }

    pub fn can_go_back(&self) -> bool {
        self.state.nav().can_go_back
    }

    pub fn can_go_forward(&self) -> bool {
        self.state.nav().can_go_forward
    }

    pub fn go_back(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).go_back { f(browser); }
            Ok(())
        })
    }
    pub fn go_forward(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).go_forward { f(browser); }
            Ok(())
        })
    }
    pub fn reload(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).reload { f(browser); }
            Ok(())
        })
    }
    pub fn stop_load(&mut self) -> Result<()> {
        self.with_browser(|browser| unsafe {
            if let Some(f) = (*browser).stop_load { f(browser); }
            Ok(())
        })
    }
    pub fn set_hidden(&mut self, hidden: bool) -> Result<()> {
        if self.hidden == hidden {
            return Ok(());
        }
        self.hidden = hidden;
        self.with_host(move |host| unsafe {
            if let Some(was_hidden) = (*host).was_hidden {
                was_hidden(host, hidden as c_int);
            }
            if !hidden {
                if let Some(invalidate) = (*host).invalidate {
                    invalidate(host, ffi::PET_VIEW);
                }
            }
            Ok(())
        })
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    fn from_popup(
        raw_browser: *mut ffi::cef_browser_t,
        state: Arc<SharedBrowserState>,
        accelerated: bool,
    ) -> Self {
        let browser = Arc::new(AtomicUsize::new(raw_browser as usize));
        #[cfg(target_os = "macos")]
        if let Ok(runtime) = runtime() {
            let mut browsers = runtime.browsers.lock().unwrap();
            browsers.retain(|b| b.strong_count() != 0);
            browsers.push(Arc::downgrade(&browser));
        }
        let view = state.view();
        Self {
            browser,
            error: Arc::new(Mutex::new(None)),
            state,
            width: ((view.width as f32) * view.scale_factor).round() as usize,
            height: ((view.height as f32) * view.scale_factor).round() as usize,
            scale_factor: view.scale_factor,
            page_zoom: 1.0,
            visual_pinch: None,
            accelerated,
            hidden: false,
            audio: None,
        }
    }

    /// URLs the page asked to open in a new window (cancelled as popups).
    pub fn take_popup_requests(&mut self) -> Vec<PopupRequest> {
        std::mem::take(&mut *self.state.popup_requests.lock().unwrap())
    }

    /// URLs intercepted for the host OS (such as `mailto:` or `tel:`).
    pub fn take_external_url_requests(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.state.external_url_requests.lock().unwrap())
    }

    /// Live popup browsers opened with `window.opener` preserved.
    pub fn take_popup_browsers(&mut self) -> Vec<Browser> {
        std::mem::take(&mut *self.state.popup_browsers.lock().unwrap())
    }

    /// Whether CEF has closed this browser (e.g. via `window.close()`).
    pub fn is_closed(&self) -> bool {
        self.state.closed.load(Ordering::Acquire)
    }

    pub fn take_clipboard_writes(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.state.clipboard_writes.lock().unwrap())
    }

    pub fn take_start_drag_requests(&mut self) -> Vec<StartDragRequest> {
        std::mem::take(&mut *self.state.start_drag_requests.lock().unwrap())
    }

    pub fn drag_operation(&self) -> u32 {
        self.state.drag_cursor_op.load(Ordering::Relaxed)
    }

    pub fn tooltip(&self) -> String {
        self.state.tooltip.lock().unwrap().clone()
    }

    pub fn take_context_menu_requests(&mut self) -> Vec<ContextMenuRequest> {
        std::mem::take(&mut *self.state.context_menu_requests.lock().unwrap())
    }

    pub fn resolve_context_menu(&self, request_id: u64, command_id: Option<i32>) -> Result<()> {
        let pending = self
            .state
            .pending_context_menus
            .lock()
            .unwrap()
            .remove(&request_id);
        let Some(mut pending) = pending else {
            return Ok(());
        };
        let custom_action = command_id.and_then(|id| pending.actions.remove(&id));
        if pending.callback != 0 {
            let raw = pending.callback;
            let pass_id = if custom_action.is_some() { None } else { command_id };
            on_cef_thread(move || unsafe {
                let callback = raw as *mut ffi::cef_run_context_menu_callback_t;
                match pass_id {
                    Some(id) => {
                        if let Some(cont) = (*callback).cont {
                            cont(callback, id, ffi::EVENTFLAG_NONE);
                        }
                    }
                    None => {
                        if let Some(cancel) = (*callback).cancel {
                            cancel(callback);
                        }
                    }
                }
                release_ref_counted(&mut (*callback).base);
            })?;
        }
        match custom_action {
            Some(ContextMenuAction::OpenUrl(url)) => {
                self.state.popup_requests.lock().unwrap().push(PopupRequest {
                    url,
                    background: false,
                });
                self.state.nav_gen.fetch_add(1, Ordering::AcqRel);
            }
            Some(ContextMenuAction::CopyText(text)) => {
                self.state.clipboard_writes.lock().unwrap().push(text);
                self.state.nav_gen.fetch_add(1, Ordering::AcqRel);
            }
            Some(ContextMenuAction::DownloadUrl(url)) => {
                let _ = self.with_host(move |host| unsafe {
                    let rt = runtime()?;
                    let cef_url = CefString::new(&rt.api, &url)?;
                    if let Some(start_download) = (*host).start_download {
                        start_download(host, &cef_url.value);
                    }
                    Ok(())
                });
            }
            None => {}
        }
        Ok(())
    }

    pub fn take_file_dialog_requests(&mut self) -> Vec<FileDialogRequest> {
        std::mem::take(&mut *self.state.file_dialog_requests.lock().unwrap())
    }

    pub fn resolve_file_dialog(&self, request_id: u64, paths: Option<Vec<String>>) -> Result<()> {
        let raw = self
            .state
            .pending_file_dialogs
            .lock()
            .unwrap()
            .remove(&request_id);
        let Some(raw) = raw else {
            return Ok(());
        };
        if raw == 0 {
            return Ok(());
        }
        on_cef_thread(move || unsafe {
            let callback = raw as *mut ffi::cef_file_dialog_callback_t;
            let runtime = match runtime() {
                Ok(rt) => rt,
                Err(_) => {
                    release_ref_counted(&mut (*callback).base);
                    return;
                }
            };
            match paths.filter(|list| !list.is_empty()) {
                Some(paths) => {
                    let list = (runtime.api.cef_string_list_alloc)();
                    if !list.is_null() {
                        for path in paths {
                            if let Ok(cef_str) = CefString::new(&runtime.api, &path) {
                                (runtime.api.cef_string_list_append)(list, &cef_str.value);
                            }
                        }
                        if let Some(cont) = (*callback).cont {
                            cont(callback, list);
                        }
                        (runtime.api.cef_string_list_free)(list);
                    } else if let Some(cancel) = (*callback).cancel {
                        cancel(callback);
                    }
                }
                None => {
                    if let Some(cancel) = (*callback).cancel {
                        cancel(callback);
                    }
                }
            }
            release_ref_counted(&mut (*callback).base);
        })
    }

    pub fn take_download_requests(&mut self) -> Vec<DownloadRequest> {
        std::mem::take(&mut *self.state.download_requests.lock().unwrap())
    }

    pub fn take_download_updates(&mut self) -> Vec<DownloadUpdate> {
        std::mem::take(&mut *self.state.download_updates.lock().unwrap())
    }

    pub fn resolve_download(&self, download_id: u32, save_path: Option<String>) -> Result<()> {
        let raw = self
            .state
            .pending_downloads
            .lock()
            .unwrap()
            .remove(&download_id);
        let Some(raw) = raw else {
            return Ok(());
        };
        if raw == 0 {
            return Ok(());
        }
        on_cef_thread(move || unsafe {
            let callback = raw as *mut ffi::cef_before_download_callback_t;
            if let Some(path) = save_path.filter(|p| !p.is_empty()) {
                if let Ok(runtime) = runtime() {
                    if let Ok(cef_path) = CefString::new(&runtime.api, &path) {
                        if let Some(cont) = (*callback).cont {
                            cont(callback, &cef_path.value, 0);
                        }
                    }
                }
            }
            release_ref_counted(&mut (*callback).base);
        })
    }

    pub fn take_js_dialog_requests(&mut self) -> Vec<JsDialogRequest> {
        std::mem::take(&mut *self.state.js_dialog_requests.lock().unwrap())
    }

    pub fn resolve_js_dialog(&self, request_id: u64, success: bool, user_input: &str) -> Result<()> {
        let raw = self
            .state
            .pending_js_dialogs
            .lock()
            .unwrap()
            .remove(&request_id);
        let Some(raw) = raw else {
            return Ok(());
        };
        if raw == 0 {
            return Ok(());
        }
        let user_input = user_input.to_string();
        on_cef_thread(move || unsafe {
            let callback = raw as *mut ffi::cef_jsdialog_callback_t;
            if let Ok(rt) = runtime() {
                if let Some(cont) = (*callback).cont {
                    if let Ok(cef_input) = CefString::new(&rt.api, &user_input) {
                        cont(callback, if success { 1 } else { 0 }, &cef_input.value);
                    } else {
                        cont(callback, if success { 1 } else { 0 }, ptr::null());
                    }
                }
            }
            release_ref_counted(&mut (*callback).base);
        })
    }

    pub fn take_auth_requests(&mut self) -> Vec<AuthRequest> {
        std::mem::take(&mut *self.state.auth_requests.lock().unwrap())
    }

    pub fn resolve_auth_request(
        &self,
        request_id: u64,
        username: Option<&str>,
        password: &str,
    ) -> Result<()> {
        let raw = self
            .state
            .pending_auth_requests
            .lock()
            .unwrap()
            .remove(&request_id);
        let Some(raw) = raw else {
            return Ok(());
        };
        if raw == 0 {
            return Ok(());
        }
        let username = username.map(str::to_string);
        let password = password.to_string();
        on_cef_thread(move || unsafe {
            let callback = raw as *mut ffi::cef_auth_callback_t;
            match username {
                Some(user) => {
                    let mut continued = false;
                    if let Ok(rt) = runtime() {
                        if let (Ok(cef_user), Ok(cef_pass)) = (
                            CefString::new(&rt.api, &user),
                            CefString::new(&rt.api, &password),
                        ) {
                            if let Some(cont) = (*callback).cont {
                                cont(callback, &cef_user.value, &cef_pass.value);
                                continued = true;
                            }
                        }
                    }
                    if !continued {
                        if let Some(cancel) = (*callback).cancel {
                            cancel(callback);
                        }
                    }
                }
                None => {
                    if let Some(cancel) = (*callback).cancel {
                        cancel(callback);
                    }
                }
            }
            release_ref_counted(&mut (*callback).base);
        })
    }

    pub fn take_permission_requests(&mut self) -> Vec<SitePermissionRequest> {
        std::mem::take(&mut *self.state.permission_requests.lock().unwrap())
    }

    pub fn resolve_permission_request(&self, request_id: u64, granted: bool) -> Result<()> {
        let pending = self
            .state
            .pending_permissions
            .lock()
            .unwrap()
            .remove(&request_id);
        let Some(pending) = pending else {
            return Ok(());
        };
        on_cef_thread(move || unsafe {
            match pending {
                PendingPermission::Media {
                    callback,
                    requested,
                } => {
                    if callback != 0 {
                        let cb = callback as *mut ffi::cef_media_access_callback_t;
                        if granted {
                            if let Some(cont) = (*cb).cont {
                                cont(cb, requested);
                            }
                        } else if let Some(cancel) = (*cb).cancel {
                            cancel(cb);
                        }
                        release_ref_counted(&mut (*cb).base);
                    }
                }
                PendingPermission::Prompt { callback, .. } => {
                    if callback != 0 {
                        let cb = callback as *mut ffi::cef_permission_prompt_callback_t;
                        if let Some(cont) = (*cb).cont {
                            let result = if granted {
                                ffi::CEF_PERMISSION_RESULT_ACCEPT
                            } else {
                                ffi::CEF_PERMISSION_RESULT_DENY
                            };
                            cont(cb, result);
                        }
                        release_ref_counted(&mut (*cb).base);
                    }
                }
            }
        })
    }

    /// The latest favicon bitmap (BGRA8 premultiplied), once per change.
    pub fn take_favicon(&mut self) -> Option<Frame> {
        self.state.favicon.lock().unwrap().take()
    }

    /// Whether Chromium last said a text field holds the page's focus
    /// (`OnVirtualKeyboardRequested`, kept from the render thread). Desktop
    /// OSR often never fires it, so `false` means "not said", not "no
    /// field": key events from the widget are sent as field input either
    /// way (`focus_on_editable_field` in [`Self::send_key_event`]). An
    /// embedder that wants to keep its own single-letter shortcuts off a
    /// page reads this as one more sign, not as the truth.
    pub fn editable_focus(&self) -> bool {
        self.state.editable_focus()
    }

    /// The text the user has selected in the page (in a field or in the
    /// document), empty when nothing is. Chromium reports every selection
    /// the user makes; one a script makes without input is not seen.
    pub fn selected_text(&self) -> String {
        self.state.selection.lock().unwrap().clone()
    }

    /// The page's own Copy command on the focused frame: the page sees its
    /// `copy` event and Chromium writes its clipboard (the system one on
    /// macOS and Windows; on Linux, where the windowless browser runs
    /// without a display server, one private to this process — the
    /// embedder puts [`Self::selected_text`] on the real clipboard).
    pub fn copy_selection(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).copy.ok_or_else(|| Error::new("cef_frame_t::copy missing"))?(frame);
            Ok(())
        })
    }

    /// The page's own Cut command on the focused frame: as
    /// [`Self::copy_selection`], and an editable selection is removed.
    pub fn cut_selection(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).cut.ok_or_else(|| Error::new("cef_frame_t::cut missing"))?(frame);
            Ok(())
        })
    }

    /// The page's own Paste command on the focused frame: Chromium reads the
    /// clipboard (text, images, etc.) and dispatches the page's `paste` event.
    pub fn paste(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).paste.ok_or_else(|| Error::new("cef_frame_t::paste missing"))?(frame);
            Ok(())
        })
    }

    /// The page's own Select All command on the focused frame.
    pub fn select_all(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).select_all.ok_or_else(|| Error::new("cef_frame_t::select_all missing"))?(frame);
            Ok(())
        })
    }

    /// The page's own Undo command on the focused frame.
    pub fn undo(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).undo.ok_or_else(|| Error::new("cef_frame_t::undo missing"))?(frame);
            Ok(())
        })
    }

    /// The page's own Redo command on the focused frame.
    pub fn redo(&mut self) -> Result<()> {
        self.with_focused_frame(move |frame| unsafe {
            (*frame).redo.ok_or_else(|| Error::new("cef_frame_t::redo missing"))?(frame);
            Ok(())
        })
    }

    /// What the page wrote to its console since the last take, oldest
    /// first: `console.log` and its siblings, and the errors Chromium
    /// reports there. The answers to [`Self::evaluate_javascript`] are
    /// taken out first (see [`Self::take_evaluations`]).
    pub fn take_console_messages(&mut self) -> Vec<ConsoleMessage> {
        let mut console = self.state.console.lock().unwrap();
        let (ours, theirs): (Vec<_>, Vec<_>) =
            console.drain(..).partition(|message| message.message.starts_with(EVALUATION_MARK));
        console.extend(ours);
        theirs
    }

    /// Run an expression in the main frame and have its value come back.
    /// The value is JSON (`undefined` reads as `null`; what JSON cannot
    /// carry, such as a DOM node, reads as `{}`), or the exception's text.
    /// Returns the number the answer will carry in
    /// [`Self::take_evaluations`], some pumps later; an expression that
    /// never runs (no document yet) never answers. Statements are not
    /// expressions: wrap them in `(function(){..})()`. Call on the thread
    /// that pumps CEF.
    pub fn evaluate_javascript(&mut self, expression: &str) -> Result<u64> {
        let number = self.state.evaluations.fetch_add(1, Ordering::AcqRel) + 1;
        let code = format!(
            "(function(){{var m=\"\\u0001makepad-cef-evaluation\\u0001{number}:\";try{{var r=(function(){{return ({expression}\n);}})();console.log(m+\"ok:\"+JSON.stringify(r===undefined?null:r));}}catch(e){{console.log(m+\"err:\"+String(e&&e.message||e));}}}})()"
        );
        self.execute_javascript(&code)?;
        Ok(number)
    }

    /// The answers that have come back, oldest first, each under the
    /// number [`Self::evaluate_javascript`] gave out.
    pub fn take_evaluations(&mut self) -> Vec<Evaluation> {
        let mut console = self.state.console.lock().unwrap();
        let mut answers = Vec::new();
        console.retain(|message| {
            let Some(rest) = message.message.strip_prefix(EVALUATION_MARK) else {
                return true;
            };
            let Some((number, rest)) = rest.split_once(':') else {
                return true;
            };
            let Ok(number) = number.parse::<u64>() else {
                return true;
            };
            let result = match rest.split_once(':') {
                Some(("ok", json)) => Ok(json.to_string()),
                Some(("err", text)) => Err(text.to_string()),
                _ => Err(rest.to_string()),
            };
            answers.push(Evaluation { number, result });
            false
        });
        answers
    }

    pub fn resize(&mut self, width: usize, height: usize, scale_factor: f32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        let scale_factor = scale_factor.max(0.1);
        let scale_changed = (self.scale_factor - scale_factor).abs() >= f32::EPSILON;
        if self.width == width && self.height == height && !scale_changed {
            return Ok(());
        }
        self.end_visual_pinch()?;
        self.width = width;
        self.height = height;
        self.scale_factor = scale_factor;
        self.state.update_view(width, height, scale_factor);

        self.with_host(move |host| unsafe {
            if scale_changed {
                if let Some(notify_screen_info_changed) = (*host).notify_screen_info_changed {
                    notify_screen_info_changed(host);
                }
            }
            if let Some(was_resized) = (*host).was_resized {
                was_resized(host);
            }
            if let Some(invalidate) = (*host).invalidate {
                invalidate(host, ffi::PET_VIEW);
            }
            Ok(())
        })?;
        if self.page_zoom != 1.0 {
            self.apply_page_zoom()?;
        }
        Ok(())
    }

    /// Treat the trackpad pinch as two touches around its center, so Chromium
    /// zooms its visual viewport and still handles scrolling and hit testing.
    pub fn begin_visual_pinch(&mut self, x: f64, y: f64) -> Result<()> {
        self.end_visual_pinch()?;
        if !x.is_finite() || !y.is_finite() {
            return Ok(());
        }
        let dpi = f64::from(self.scale_factor);
        let size = [self.width as f64 / dpi, self.height as f64 / dpi];
        let mut center = [x.clamp(0.0, size[0]), y.clamp(0.0, size[1])];
        let room = |axis: usize| center[axis].min(size[axis] - center[axis]);
        let axis = if room(0) >= room(1) { 0 } else { 1 };
        // Near a corner, move the synthetic center just enough to fit both points.
        let margin = 40.0_f64.min(size[axis] / 2.0);
        center[axis] = center[axis].clamp(margin, size[axis] - margin);
        let max_radius = (center[axis].min(size[axis] - center[axis]) - 1.0).max(1.0);
        self.visual_pinch = Some(VisualPinch {
            center,
            axis,
            radius: (max_radius / 2.0).min(100.0),
            max_radius,
            started: false,
        });
        Ok(())
    }

    pub fn update_visual_pinch(&mut self, scale: f64) -> Result<()> {
        let Some(pinch) = &mut self.visual_pinch else { return Ok(()) };
        if !scale.is_finite() || scale <= 0.0 || scale == 1.0 {
            return Ok(());
        }
        let pressed = (!pinch.started).then(|| pinch.events(VisualPinch::PRESSED));
        pinch.started = true;
        pinch.radius = (pinch.radius * scale).clamp(0.5, pinch.max_radius);
        let moved = pinch.events(VisualPinch::MOVED);
        self.send_pinch_touches(pressed.into_iter().flatten().chain(moved))
    }

    pub fn end_visual_pinch(&mut self) -> Result<()> {
        if let Some(pinch) = self.visual_pinch.take().filter(|pinch| pinch.started) {
            self.send_pinch_touches(pinch.events(VisualPinch::RELEASED))?;
        }
        Ok(())
    }

    fn send_pinch_touches(
        &self,
        events: impl IntoIterator<Item = ffi::cef_touch_event_t> + Send + 'static,
    ) -> Result<()> {
        self.with_host(move |host| unsafe {
            if let Some(send) = (*host).send_touch_event {
                for event in events {
                    send(host, &event);
                }
            }
            Ok(())
        })
    }

    pub fn reset_zoom(&mut self) -> Result<()> {
        self.end_visual_pinch()?;
        self.set_page_zoom(1.0)?;
        self.send_zoom_command("Emulation.setPageScaleFactor", r#"{"pageScaleFactor":1}"#)
    }

    /// Scale and reflow one offscreen page without changing the profile's host zoom map.
    pub fn set_page_zoom(&mut self, factor: f64) -> Result<()> {
        if !(0.5..=2.0).contains(&factor) {
            return Err(Error::new("page zoom factor is outside 0.5..=2.0"));
        }
        if self.page_zoom != factor {
            self.page_zoom = factor;
            self.apply_page_zoom()?;
        }
        Ok(())
    }

    fn apply_page_zoom(&self) -> Result<()> {
        // Retain CEF's real backing size. Pair the smaller CSS viewport with
        // a higher DPR and renderer scale; Chromium maps input to it itself.
        let factor = self.page_zoom;
        if factor == 1.0 {
            return self.send_zoom_command("Emulation.clearDeviceMetricsOverride", "{}");
        }
        let dpr = f64::from(self.scale_factor) * factor;
        let width = (self.width as f64 / dpr).round().max(1.0) as u32;
        let height = (self.height as f64 / dpr).round().max(1.0) as u32;
        self.send_zoom_command(
            "Emulation.setDeviceMetricsOverride",
            &format!(r#"{{"width":{width},"height":{height},"deviceScaleFactor":{dpr},"mobile":false,"scale":{factor},"dontSetVisibleSize":true}}"#),
        )
    }

    fn send_zoom_command(&self, method: &str, params: &str) -> Result<()> {
        static NEXT_ZOOM_ID: AtomicU32 = AtomicU32::new(1 << 30);
        let id = NEXT_ZOOM_ID.fetch_add(1, Ordering::Relaxed);
        let message = format!(r#"{{"id":{id},"method":"{method}","params":{params}}}"#);
        self.with_host(move |host| unsafe {
            if (*host).send_dev_tools_message.is_none_or(|send| {
                send(host, message.as_ptr().cast(), message.len()) == 0
            }) {
                // A failed zoom must not close the browser.
                eprintln!("CEF rejected the page zoom update");
            }
            Ok(())
        })
    }

    /// Ask for a genuine repaint of the whole view (`invalidate(PET_VIEW)`):
    /// a still page delivers a fresh paint with its own callback timestamp.
    /// UI thread only; changes nothing about the page.
    pub fn request_repaint(&mut self) -> Result<()> {
        self.with_host(move |host| unsafe {
            if let Some(invalidate) = (*host).invalidate {
                invalidate(host, ffi::PET_VIEW);
            }
            Ok(())
        })
    }

    pub fn set_url(&mut self, url: &str) -> Result<()> {
        let url = if url.is_empty() { "about:blank" } else { url }.to_string();
        self.with_main_frame(move |frame| unsafe {
            let url = CefString::new(&runtime()?.api, &url)?;
            (*frame).load_url.ok_or_else(|| Error::new("cef_frame_t::load_url missing"))?(frame, &url.value);
            Ok(())
        })
    }

    /// Register a JSON-encoded JavaScript string before the first navigation.
    pub fn add_document_start_script(&self, source_json: &str) -> Result<DevToolsTargetRequest> {
        const ID: c_int = c_int::MAX - 1;
        let message = format!(r#"{{"id":{ID},"method":"Page.addScriptToEvaluateOnNewDocument","params":{{"source":{source_json}}}}}"#);
        // Chromium accepts the registration without Page.enable but does not
        // execute the registered script on navigation.
        self.request_devtools(ID, message, Some(r#"{"id":2147483645,"method":"Page.enable"}"#))
    }

    pub fn set_popup_document_script(&self, script: Option<String>) {
        *self.state.popup_document_script.lock().unwrap() = script;
    }

    pub fn popup_token(&self) -> Option<String> {
        self.state.popup_token.lock().unwrap().clone()
    }

    pub fn adopted_document_script(&self) -> Option<String> {
        self.state.adopted_document_script.lock().unwrap().clone()
    }

    /// Queues JavaScript on the browser's main frame.
    pub fn execute_javascript(&mut self, code: &str) -> Result<()> {
        let code = code.to_string();
        self.with_main_frame(move |frame| unsafe {
            let api = &runtime()?.api;
            let code = CefString::new(api, &code)?;
            let script_url = CefString::new(api, "")?;
            (*frame).execute_java_script.ok_or_else(|| Error::new("cef_frame_t::execute_java_script missing"))?(
                frame, &code.value, &script_url.value, 0);
            Ok(())
        })
    }

    pub fn set_focus(&mut self, focus: bool) -> Result<()> {
        self.with_host(move |host| unsafe {
            (*host)
                .set_focus
                .ok_or_else(|| Error::new("cef_browser_host_t::set_focus missing"))?(
                host,
                focus as c_int,
            );
            Ok(())
        })
    }

    pub fn send_mouse_move(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        mouse_leave: bool,
    ) -> Result<()> {
        let event = ffi::cef_mouse_event_t { x, y, modifiers };
        self.with_host(move |host| unsafe {
            (*host)
                .send_mouse_move_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_mouse_move_event missing"))?(
                host,
                &event,
                mouse_leave as c_int,
            );
            Ok(())
        })
    }

    /// Tell the page it lost mouse capture: Chromium ends any drag or
    /// pressed-button gesture it was tracking without delivering a mouse-up
    /// (so nothing is clicked). For an embedder that stops routing input to
    /// this browser mid-gesture.
    pub fn send_capture_lost_event(&mut self) -> Result<()> {
        self.with_host(move |host| unsafe {
            (*host)
                .send_capture_lost_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_capture_lost_event missing"))?(host);
            Ok(())
        })
    }

    pub fn send_mouse_click(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        button: i32,
        mouse_up: bool,
        click_count: i32,
    ) -> Result<()> {
        let event = ffi::cef_mouse_event_t { x, y, modifiers };
        self.with_host(move |host| unsafe {
            (*host)
                .send_mouse_click_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_mouse_click_event missing"))?(
                host,
                &event,
                button,
                mouse_up as c_int,
                click_count,
            );
            Ok(())
        })
    }

    pub fn send_mouse_wheel(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        delta_x: i32,
        delta_y: i32,
    ) -> Result<()> {
        let event = ffi::cef_mouse_event_t { x, y, modifiers };
        self.with_host(move |host| unsafe {
            (*host)
                .send_mouse_wheel_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_mouse_wheel_event missing"))?(
                host, &event, delta_x, delta_y,
            );
            Ok(())
        })
    }

    pub fn send_key_event(
        &mut self,
        event_type: i32,
        modifiers: u32,
        windows_key_code: i32,
        native_key_code: i32,
        character: u16,
        unmodified_character: u16,
        is_system_key: bool,
    ) -> Result<()> {
        let event = ffi::cef_key_event_t {
            size: std::mem::size_of::<ffi::cef_key_event_t>(),
            type_: event_type,
            modifiers,
            windows_key_code,
            native_key_code,
            is_system_key: is_system_key as c_int,
            character,
            unmodified_character,
            // The widget only sends keys when it has keyboard focus. Treat
            // those as field input so the page's player shortcuts (YouTube
            // L = skip 10s) do not steal letters meant for a text box.
            // CEF's virtual-keyboard callback is also honoured when it fires.
            focus_on_editable_field: 1,
        };
        self.with_host(move |host| unsafe {
            (*host)
                .send_key_event
                .ok_or_else(|| Error::new("cef_browser_host_t::send_key_event missing"))?(
                host, &event,
            );
            Ok(())
        })
    }

    pub fn ime_commit_text(&mut self, text: &str) -> Result<()> {
        let text = text.to_string();
        self.with_host(move |host| unsafe {
            let text = CefString::new(&runtime()?.api, &text)?;
            let no_replacement = ffi::cef_range_t { from: u32::MAX, to: u32::MAX };
            (*host).ime_commit_text.ok_or_else(|| Error::new("cef_browser_host_t::ime_commit_text missing"))?(
                host, &text.value, &no_replacement, 0);
            Ok(())
        })
    }

    pub fn ime_set_composition(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return self.ime_cancel_composition();
        }
        let text = text.to_string();
        self.with_host(move |host| unsafe {
            let utf16_len = text.encode_utf16().count() as u32;
            let text = CefString::new(&runtime()?.api, &text)?;
            let underline = ffi::cef_composition_underline_t {
                size: std::mem::size_of::<ffi::cef_composition_underline_t>(),
                range: ffi::cef_range_t { from: 0, to: utf16_len },
                color: 0xFF00_0000,
                background_color: 0,
                thick: 0,
                style: ffi::CEF_CUS_SOLID,
            };
            let no_replacement = ffi::cef_range_t { from: u32::MAX, to: u32::MAX };
            let selection = ffi::cef_range_t { from: utf16_len, to: utf16_len };
            (*host).ime_set_composition.ok_or_else(|| Error::new("cef_browser_host_t::ime_set_composition missing"))?(
                host, &text.value, 1, &underline, &no_replacement, &selection);
            Ok(())
        })
    }

    pub fn ime_cancel_composition(&mut self) -> Result<()> {
        self.with_host(move |host| unsafe {
            (*host).ime_cancel_composition.ok_or_else(|| Error::new("cef_browser_host_t::ime_cancel_composition missing"))?(host);
            Ok(())
        })
    }

    pub fn drag_target_enter(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        allowed_ops: u32,
        payload: Option<DragPayload>,
        from_page: bool,
    ) -> Result<()> {
        let state = self.state.clone();
        self.with_host(move |host| unsafe {
            let drag_enter = (*host)
                .drag_target_drag_enter
                .ok_or_else(|| Error::new("cef_browser_host_t::drag_target_drag_enter missing"))?;
            let event = ffi::cef_mouse_event_t { x, y, modifiers };
            if from_page {
                if let Some(source) = state.source_drag_data.lock().unwrap().as_ref() {
                    if !source.0.is_null() {
                        if let Some(add_ref) = (*source.0).base.add_ref {
                            add_ref(&mut (*source.0).base);
                        }
                        drag_enter(host, source.0, &event, allowed_ops as c_int);
                        return Ok(());
                    }
                }
            }
            let api = &runtime()?.api;
            let drag_data = (api.cef_drag_data_create)();
            if drag_data.is_null() {
                return Err(Error::new("cef_drag_data_create returned null"));
            }
            if let Some(payload) = payload {
                if let Some(add_file) = (*drag_data).add_file {
                    for path in &payload.file_paths {
                        let path_s = CefString::new(api, path)?;
                        let name = Path::new(path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        let name_s = CefString::new(api, name)?;
                        add_file(drag_data, &path_s.value, &name_s.value);
                    }
                }
                if let Some(text) = &payload.text {
                    if let Some(set_text) = (*drag_data).set_fragment_text {
                        let text_s = CefString::new(api, text)?;
                        set_text(drag_data, &text_s.value);
                    }
                }
                if let Some(url) = &payload.url {
                    if let Some(set_url) = (*drag_data).set_link_url {
                        let url_s = CefString::new(api, url)?;
                        set_url(drag_data, &url_s.value);
                    }
                }
            }
            drag_enter(host, drag_data, &event, allowed_ops as c_int);
            Ok(())
        })
    }

    pub fn drag_target_over(
        &mut self,
        x: i32,
        y: i32,
        modifiers: u32,
        allowed_ops: u32,
    ) -> Result<()> {
        self.with_host(move |host| unsafe {
            let drag_over = (*host)
                .drag_target_drag_over
                .ok_or_else(|| Error::new("cef_browser_host_t::drag_target_drag_over missing"))?;
            let event = ffi::cef_mouse_event_t { x, y, modifiers };
            drag_over(host, &event, allowed_ops as c_int);
            Ok(())
        })
    }

    pub fn drag_target_leave(&mut self) -> Result<()> {
        self.with_host(move |host| unsafe {
            let drag_leave = (*host)
                .drag_target_drag_leave
                .ok_or_else(|| Error::new("cef_browser_host_t::drag_target_drag_leave missing"))?;
            drag_leave(host);
            Ok(())
        })
    }

    pub fn drag_target_drop(&mut self, x: i32, y: i32, modifiers: u32) -> Result<()> {
        self.with_host(move |host| unsafe {
            let drag_drop = (*host)
                .drag_target_drop
                .ok_or_else(|| Error::new("cef_browser_host_t::drag_target_drop missing"))?;
            let event = ffi::cef_mouse_event_t { x, y, modifiers };
            drag_drop(host, &event);
            Ok(())
        })
    }

    pub fn drag_source_ended_at(&mut self, x: i32, y: i32, op: u32) -> Result<()> {
        let state = self.state.clone();
        self.with_host(move |host| unsafe {
            if let Some(ended_at) = (*host).drag_source_ended_at {
                ended_at(host, x, y, op as c_int);
            }
            if let Some(system_ended) = (*host).drag_source_system_drag_ended {
                system_ended(host);
            }
            *state.source_drag_data.lock().unwrap() = None;
            state.drag_cursor_op.store(crate::DRAG_OP_NONE, Ordering::Relaxed);
            Ok(())
        })
    }

    pub fn ime_caret_rect(&self) -> Option<(i32, i32, i32, i32)> {
        *self.state.ime_caret.lock().unwrap()
    }

    pub fn cursor_type(&self) -> CursorType {
        match self.state.cursor_type.load(Ordering::Relaxed) {
            0 => CursorType::Pointer,
            1 => CursorType::Cross,
            2 => CursorType::Hand,
            3 => CursorType::IBeam,
            4 | 34 => CursorType::Wait,
            5 => CursorType::Help,
            6 => CursorType::EastResize,
            7 => CursorType::NorthResize,
            8 => CursorType::NorthEastResize,
            9 => CursorType::NorthWestResize,
            10 => CursorType::SouthResize,
            11 => CursorType::SouthEastResize,
            12 => CursorType::SouthWestResize,
            13 => CursorType::WestResize,
            14 => CursorType::NorthSouthResize,
            15 => CursorType::EastWestResize,
            16 => CursorType::NorthEastSouthWestResize,
            17 => CursorType::NorthWestSouthEastResize,
            18 => CursorType::ColumnResize,
            19 => CursorType::RowResize,
            29 => CursorType::Move,
            37 => CursorType::None,
            38 => CursorType::NotAllowed,
            41 => CursorType::Grab,
            42 => CursorType::Grabbing,
            _ => CursorType::Pointer,
        }
    }
    pub fn enable_audio_capture(&mut self, config: AudioCaptureConfig) {
        if self.audio.is_none() {
            let (events, drain_events) = sync_channel(AUDIO_QUEUE_PACKETS);
            let (recycle, spare) = sync_channel(AUDIO_QUEUE_PACKETS);
            let packet_len = config.frames_per_buffer.clamp(128, 8_192) as usize * 2;
            for _ in 0..AUDIO_POOL_PACKETS {
                let _ = recycle.try_send(Vec::with_capacity(packet_len));
            }
            let tap = AudioTap {
                enabled: AtomicBool::new(false),
                want_sample_rate: AtomicU32::new(0),
                want_channels: AtomicU32::new(0),
                want_frames_per_buffer: AtomicU32::new(0),
                events,
                capture: Mutex::new(AudioCaptureSide { spare, held: None }),
                streaming: AtomicBool::new(false),
                epoch: AtomicU32::new(0),
                navigation_epoch: AtomicU64::new(0),
                sample_rate: AtomicU32::new(0),
                channels: AtomicU32::new(0),
                channel_layout: AtomicU32::new(0),
                frames_per_buffer: AtomicU32::new(0),
                packets: AtomicU64::new(0),
                dropped_packets: AtomicU64::new(0),
                dropped_frames: AtomicU64::new(0),
                pool_misses: AtomicU64::new(0),
            };
            if self.state.audio.set(tap).is_err() {
                return;
            }
            self.audio = Some(AudioDrain {
                events: drain_events,
                recycle,
                streaming: false,
                epoch: 0,
                pending: VecDeque::new(),
            });
        }
        if let Some(tap) = self.state.audio.get() {
            tap.set_config(config);
            tap.enabled.store(true, Ordering::Release);
        }
    }

    /// Stop capturing. The page's next stream plays through the system
    /// device again; one already running stays muted until Chromium stops
    /// it, and its packets are discarded.
    pub fn disable_audio_capture(&mut self) {
        if let Some(tap) = self.state.audio.get() {
            tap.enabled.store(false, Ordering::Release);
        }
    }

    /// The next capture event, or `None` when there is nothing waiting. Never
    /// blocks. Hand every packet back with [`Self::recycle_audio_packet`]
    /// once its samples have been copied out.
    pub fn poll_audio(&mut self) -> Option<AudioEvent> {
        let tap = self.state.audio.get()?;
        let drain = self.audio.as_mut()?;
        loop {
            if let Some(event) = drain.pending.pop_front() {
                return Some(event);
            }
            match drain.events.try_recv() {
                Ok(AudioEvent::Started(format)) => {
                    if !(drain.streaming && drain.epoch == format.epoch) {
                        drain.begin(format);
                    }
                }
                Ok(AudioEvent::Packet(packet)) => {
                    if !(drain.streaming && drain.epoch == packet.epoch) {
                        // Its `Started` found the queue full.
                        drain.begin(AudioFormat {
                            epoch: packet.epoch,
                            channels: packet.channels,
                            ..tap.format()
                        });
                    }
                    drain.pending.push_back(AudioEvent::Packet(packet));
                }
                Ok(AudioEvent::Stopped) => {
                    if drain.streaming {
                        drain.streaming = false;
                        return Some(AudioEvent::Stopped);
                    }
                }
                Ok(event @ AudioEvent::Error(_)) => return Some(event),
                Err(_) => {
                    // A `Stopped` that found the queue full.
                    if drain.streaming
                        && !tap.streaming.load(Ordering::Acquire)
                        && tap.epoch.load(Ordering::Acquire) == drain.epoch
                    {
                        drain.streaming = false;
                        return Some(AudioEvent::Stopped);
                    }
                    return None;
                }
            }
        }
    }

    /// Return a drained packet's buffer to the capture thread.
    pub fn recycle_audio_packet(&mut self, packet: AudioPacket) {
        if let Some(drain) = &self.audio {
            let _ = drain.recycle.try_send(packet.samples);
        }
    }

    pub fn audio_capture_stats(&self) -> AudioCaptureStats {
        let Some(tap) = self.state.audio.get() else {
            return AudioCaptureStats::default();
        };
        AudioCaptureStats {
            enabled: tap.enabled.load(Ordering::Acquire),
            streaming: tap.streaming.load(Ordering::Acquire),
            streams: tap.epoch.load(Ordering::Acquire),
            packets: tap.packets.load(Ordering::Relaxed),
            dropped_packets: tap.dropped_packets.load(Ordering::Relaxed),
            dropped_frames: tap.dropped_frames.load(Ordering::Relaxed),
            pool_misses: tap.pool_misses.load(Ordering::Relaxed),
        }
    }

    pub fn take_frame(&mut self) -> Option<Frame> {
        self.try_take_frame().map(|captured| captured.frame)
    }

    /// Take the latest software paint without waiting for its producer.
    /// `None` also means the publication slot is currently busy; try again
    /// on a later pump. The returned timestamps were sampled in the paint
    /// callback, never at this drain. Must run on the CEF pump thread.
    pub fn try_take_frame(&mut self) -> Option<CapturedFrame> {
        self.state.try_take_frame()
    }

    /// Committed main-frame document epoch, independent of audio restarts
    /// and display-state changes. Zero precedes the first committed load.
    pub fn navigation_epoch(&self) -> u64 {
        self.state.navigation_epoch.load(Ordering::Acquire)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.disable_audio_capture();
        let browser = self.browser.clone();
        if let Err(err) = on_cef_thread(move || close_browser(&browser)) {
            say!("[makepad-cef] closing browser: {err}");
        }
    }
}
/// Close the native reference exactly once, even if shutdown precedes the proxy's Drop.
fn close_browser(slot: &AtomicUsize) {
    unsafe {
        let browser = slot.swap(0, Ordering::AcqRel) as *mut ffi::cef_browser_t;
        if browser.is_null() {
            return;
        }
        if let Some(get) = (*browser).get_host {
            let host = get(browser);
            if !host.is_null() {
                if let Some(close) = (*host).close_browser {
                    close(host, 1);
                }
                release_ref_counted(&mut (*host).base as *mut _);
            }
        }
        release_ref_counted(&mut (*browser).base as *mut _);
    }
}

/// Ask CEF to persist its cookie store. Its own completion callback signals the result;
/// neither UI thread waits or sleeps. Called only on the CEF UI thread.
#[cfg(target_os = "macos")]
fn request_cookie_flush(runtime: &Runtime) -> Arc<AtomicBool> {
    let done = Arc::new(AtomicBool::new(false));
    unsafe {
        let manager = (runtime.api.cef_cookie_manager_get_global_manager)(ptr::null_mut());
        let asked = if manager.is_null() {
            false
        } else {
            let asked = if let Some(flush) = (*manager).flush_store {
                let callback = CompletionCallback::allocate(done.clone());
                // the callback's one reference passes to CEF with the call (it releases it after
                // `on_complete`); releasing it here as well freed it under CEF -> a call through
                // freed memory in the next pump, the exit segfault with CEF alive
                flush(manager, &mut (*callback).cef_callback) != 0
            } else {
                false
            };
            release_ref_counted(&mut (*manager).base as *mut _);
            asked
        };
        if !asked {
            say!("[makepad-cef] cookie store flush unavailable");
            done.store(true, Ordering::Release);
        }
    }
    done
}

/// Queue a profile flush; CEF commits it while its main-thread pump continues running.
#[cfg(target_os = "macos")]
pub fn flush_profile() {
    let _ = on_cef_thread(|| {
        if let Ok(runtime) = runtime() {
            let state = runtime.state.lock().unwrap();
            let ready = state.initialized && !state.shutting_down;
            drop(state);
            if ready {
                request_cookie_flush(runtime);
            }
        }
    });
}

/// Begin main-thread shutdown. The HAL guard is held until all browsers close and the cookie
/// flush completes, so returning from the app thread cannot strand CEF's callbacks.
#[cfg(target_os = "macos")]
pub fn shutdown() {
    if let Err(err) = on_cef_thread(|| {
        let Ok(runtime) = runtime() else {
            return;
        };
        {
            let mut state = runtime.state.lock().unwrap();
            if !state.initialized || state.shutting_down {
                return;
            }
            state.shutting_down = true;
        }
        let browsers = std::mem::take(&mut *runtime.browsers.lock().unwrap());
        for browser in browsers.into_iter().filter_map(|browser| browser.upgrade()) {
            close_browser(&browser);
        }
        schedule_pump_work(0);
    }) {
        say!("[makepad-cef] shutdown: {err}");
    }
}

#[cfg(target_os = "macos")]
fn advance_shutdown(runtime: &Runtime) {
    let state = runtime.state.lock().unwrap();
    if !state.initialized
        || !state.shutting_down
        || runtime.live_browsers.load(Ordering::Acquire) != 0
    {
        return;
    }
    let flush = state.shutdown_flush.clone();
    drop(state);
    let Some(flush) = flush else {
        let flush = request_cookie_flush(runtime);
        runtime.state.lock().unwrap().shutdown_flush = Some(flush);
        return;
    };
    if !flush.load(Ordering::Acquire) {
        return;
    }
    let app = {
        let mut state = runtime.state.lock().unwrap();
        state.initialized = false;
        std::mem::take(&mut state.app) as *mut AppHandler
    };
    if let Ok(pump) = external_pump() {
        pump.kill_timer();
    }
    unsafe {
        (runtime.api.cef_shutdown)();
        if !app.is_null() {
            release_ref_counted(&mut (*app).cef_app.base as *mut _);
        }
    }
    // Dropping outside the state lock may wake the HAL loop for its final exit.
    let guard = runtime.state.lock().unwrap().main_loop.take();
    drop(guard);
}

pub fn bootstrap() -> Result<BootstrapResult> {
    if let Some(code) = crate::run_helper_if_subprocess() {
        return Ok(BootstrapResult::Exit(code));
    }
    #[cfg(target_os = "macos")]
    return Ok(BootstrapResult::Continue);
    #[cfg(not(target_os = "macos"))]
    {
    let runtime = runtime()?;
    let args = MainArgsStorage::current_process()?;
    let app = AppHandler::allocate();
    let exit_code = unsafe {
        (runtime.api.cef_execute_process)(&args.main_args, &mut (*app).cef_app, ptr::null_mut())
    };
    unsafe {
        release_ref_counted(&mut (*app).cef_app.base as *mut _);
    }
    if exit_code >= 0 {
        Ok(BootstrapResult::Exit(exit_code))
    } else {
        Ok(BootstrapResult::Continue)
    }
    }
}

fn do_message_loop_work_impl() {
    if let Ok(runtime) = runtime() {
        let should_pump = {
            let state = runtime.state.lock().unwrap();
            state.initialized && (cfg!(target_os = "macos") || !state.shutting_down)
        };
        if should_pump {
            unsafe {
                (runtime.api.cef_do_message_loop_work)();
            }
        }
        #[cfg(target_os = "macos")]
        advance_shutdown(runtime);
    }
}

pub fn do_message_loop_work() {
    #[cfg(target_os = "macos")]
    {
        static PENDING: AtomicBool = AtomicBool::new(false);
        if !PENDING.swap(true, Ordering::AcqRel) {
            if on_cef_thread(|| {
                PENDING.store(false, Ordering::Release);
                if let Ok(pump) = external_pump() { pump.perform_message_loop_work(); }
            }).is_err() { PENDING.store(false, Ordering::Release); }
        }
    }
    #[cfg(not(target_os = "macos"))]
    do_message_loop_work_impl();
}

#[cfg(not(target_os = "macos"))]
pub fn shutdown() {
    let Ok(runtime) = runtime() else {
        return;
    };
    {
        let state = runtime.state.lock().unwrap();
        if !state.initialized || state.shutting_down {
            return;
        }
    }
    // Browsers that were dropped have been told to close, and CEF closes
    // them on its own loop: it has to be turned until they are gone, or
    // the shutdown below finds them open and the profile they were using —
    // the cookies of a session, kept in batches — never reaches the disk.
    // Bounded, so a page that will not close does not hold the process.
    let open = runtime.live_browsers.load(Ordering::Acquire);
    let started = Instant::now();
    let deadline = started + std::time::Duration::from_secs(2);
    while runtime.live_browsers.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
        do_message_loop_work_impl();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let left = runtime.live_browsers.load(Ordering::Acquire);
    let closed_ms = started.elapsed().as_millis();
    let flushed = flush_cookies(runtime);
    say!(
        "[makepad-cef] shutdown: {open} browsers open, {left} left after {closed_ms} ms; cookie store {flushed}"
    );
    let mut state = runtime.state.lock().unwrap();
    if !state.initialized || state.shutting_down {
        return;
    }
    state.shutting_down = true;
    unsafe {
        (runtime.api.cef_shutdown)();
    }
    let app = state.app as *mut AppHandler;
    state.app = 0;
    if !app.is_null() {
        unsafe {
            release_ref_counted(&mut (*app).cef_app.base as *mut _);
        }
    }
    state.initialized = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_switch_separates_name_and_value_at_the_first_equals() {
        assert_eq!(split_switch("--disable-sync"), ("disable-sync", None));
        assert_eq!(
            split_switch("--gcm-checkin-url=http://127.0.0.1:9/checkin"),
            ("gcm-checkin-url", Some("http://127.0.0.1:9/checkin"))
        );
        assert_eq!(
            split_switch("--disable-features=A,B=c"),
            ("disable-features", Some("A,B=c"))
        );
        assert_eq!(split_switch("bare"), ("bare", None));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn each_build_gets_its_own_bundle_and_only_keyed_ones_are_swept() {
        let a = build_key("/x/target/release/app", 10, 1);
        assert_eq!(a, build_key("/x/target/release/app", 10, 1));
        assert_ne!(a, build_key("/y/copy/app", 10, 1));
        assert_ne!(a, build_key("/x/target/release/app", 11, 1));
        assert_ne!(a, build_key("/x/target/release/app", 10, 2));
        assert!(is_keyed_bundle_name(&format!("makepad-stage-{a:016x}")));
        for unkeyed in ["makepad-stage", "stage-rec1a-047ddc06c0e3", "-0123456789abcdef", "app-0123456789abcdeg"] {
            assert!(!is_keyed_bundle_name(unkeyed), "{unkeyed}");
        }
        // Running from a keyed bundle maps back to that bundle.
        let root = synthetic_bundle_base().join(format!("app-{a:016x}"));
        let exe = root.join("app.app/Contents/MacOS/app");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert_eq!(synthetic_bundle_root(&exe, "app").canonicalize().unwrap(), root.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_claimed_profile_is_not_claimed_again() {
        let dir = env::temp_dir().join(format!("makepad-cef-claim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(claim_profile(&dir));
        // A second claim (another open of the lock, as another process
        // would make) is refused while the first is held.
        assert!(!claim_profile(&dir));
        let _ = std::fs::remove_file(dir.join("MakepadProfileLock"));
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn chromium_switches_keep_the_renderer_off_the_network() {
        let switches = chromium_switches();
        for expected in [
            "--disable-background-networking",
            "--disable-sync",
            "--disable-component-update",
            "--gcm-mcs-endpoint=127.0.0.1:9",
        ] {
            assert!(switches.iter().any(|s| s == expected), "missing {expected}");
        }
        // Every entry is a well-formed `--switch[=value]`.
        for switch in &switches {
            assert!(switch.starts_with("--"), "{switch}");
            let (name, _) = split_switch(switch);
            assert!(!name.is_empty() && !name.contains('='), "{switch}");
        }
        // The ANGLE backend is a switch exactly when one is configured.
        let angle = switches.iter().filter(|s| s.starts_with("--use-angle=")).count();
        assert_eq!(angle, usize::from(use_angle_backend().is_some()));
    }

    #[test]
    fn link_tree_places_every_file_and_is_idempotent() {
        let root = env::temp_dir().join(format!("makepad-cef-link-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("Resources");
        let target = root.join("Release");
        std::fs::create_dir_all(source.join("locales")).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(source.join("icudtl.dat"), b"icu").unwrap();
        std::fs::write(source.join("locales").join("en-US.pak"), b"en").unwrap();
        std::fs::write(target.join("libcef.dll"), b"dll").unwrap();

        link_tree(&source, &target).unwrap();
        assert_eq!(std::fs::read(target.join("icudtl.dat")).unwrap(), b"icu");
        assert_eq!(
            std::fs::read(target.join("locales").join("en-US.pak")).unwrap(),
            b"en"
        );
        assert_eq!(std::fs::read(target.join("libcef.dll")).unwrap(), b"dll");

        // A second walk changes nothing and touches nothing already there.
        std::fs::write(target.join("icudtl.dat"), b"kept").unwrap();
        link_tree(&source, &target).unwrap();
        assert_eq!(std::fs::read(target.join("icudtl.dat")).unwrap(), b"kept");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn api_version_is_pinned_to_the_ffi_layout() {
        // `ffi.rs` is the 138 layout; a newer libcef serves it when asked.
        assert_eq!(CEF_API_VERSION, 13800);
    }

    #[test]
    fn external_app_url_allows_non_browser_schemes() {
        assert!(is_external_app_url("mailto:user@example.com"));
        assert!(is_external_app_url("TEL:+819012345678"));
        assert!(is_external_app_url("slack://open"));
        assert!(is_external_app_url("vscode://file/tmp/a"));
        assert!(!is_external_app_url("https://example.com"));
        assert!(!is_external_app_url("http://example.com"));
        assert!(!is_external_app_url("about:blank"));
        assert!(!is_external_app_url("data:text/html,ok"));
        assert!(!is_external_app_url("file:///tmp/a.html"));
        assert!(!is_external_app_url("javascript:alert(1)"));
        assert!(!is_external_app_url("mailto:"));
        assert!(!is_external_app_url("/relative/path:1"));
        assert!(!is_external_app_url("mailto:user@example.com\n"));
    }

    #[test]
    fn blank_popup_url_matches_empty_and_about_blank() {
        assert!(is_blank_popup_url(""));
        assert!(is_blank_popup_url("   "));
        assert!(is_blank_popup_url("about:blank"));
        assert!(is_blank_popup_url("ABOUT:BLANK"));
        assert!(is_blank_popup_url("about:blank#section"));
        assert!(is_blank_popup_url("about:blank?foo=1"));
        assert!(!is_blank_popup_url("about:blanket"));
        assert!(!is_blank_popup_url("about:settings"));
        assert!(!is_blank_popup_url("https://example.com"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bundled_helper_executable_requires_all_helper_apps() {
        let root = env::temp_dir().join(format!("makepad-cef-bundled-helper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let exe = root.join("Koma.app/Contents/MacOS/browser-host");
        let framework = root.join("Koma.app/Contents/Frameworks/Chromium Embedded Framework.framework");
        let frameworks_dir = framework.parent().unwrap();
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&framework).unwrap();

        for (i, (suffix, _)) in HELPER_APP_SUFFIXES.iter().enumerate() {
            assert_eq!(bundled_helper_executable(&exe, &framework), None);
            let helper_name = format!("browser-host Helper{suffix}");
            let helper_bin = frameworks_dir
                .join(format!("{helper_name}.app/Contents/MacOS"))
                .join(&helper_name);
            std::fs::create_dir_all(helper_bin.parent().unwrap()).unwrap();
            std::fs::write(&helper_bin, b"").unwrap();
            if i + 1 == HELPER_APP_SUFFIXES.len() {
                assert_eq!(
                    bundled_helper_executable(&exe, &framework),
                    Some(frameworks_dir.join("browser-host Helper.app/Contents/MacOS/browser-host Helper"))
                );
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compute_popup_blit_scales_and_clips_to_view_bounds() {
        // Retina 2x placement inside view.
        assert_eq!(
            compute_popup_blit(
                PopupRect { x: 10, y: 20, width: 50, height: 30 },
                2.0,
                (100, 60),
                (400, 300),
            ),
            Some(PopupBlit {
                src_x: 0,
                src_y: 0,
                dst_x: 20,
                dst_y: 40,
                width: 100,
                height: 60,
            })
        );

        // Negative origin clips the leading edge of the popup.
        assert_eq!(
            compute_popup_blit(
                PopupRect { x: -5, y: -3, width: 40, height: 20 },
                2.0,
                (80, 40),
                (200, 200),
            ),
            Some(PopupBlit {
                src_x: 10,
                src_y: 6,
                dst_x: 0,
                dst_y: 0,
                width: 70,
                height: 34,
            })
        );

        // Overflow past right/bottom edge clips to remaining view area.
        assert_eq!(
            compute_popup_blit(
                PopupRect { x: 90, y: 80, width: 50, height: 40 },
                1.0,
                (50, 40),
                (100, 100),
            ),
            Some(PopupBlit {
                src_x: 0,
                src_y: 0,
                dst_x: 90,
                dst_y: 80,
                width: 10,
                height: 20,
            })
        );

        // Completely outside or empty returns None.
        assert_eq!(
            compute_popup_blit(
                PopupRect { x: 100, y: 0, width: 20, height: 20 },
                1.0,
                (20, 20),
                (100, 100),
            ),
            None
        );
        assert_eq!(
            compute_popup_blit(
                PopupRect { x: 10, y: 10, width: 0, height: 20 },
                1.0,
                (20, 20),
                (100, 100),
            ),
            None
        );
    }

    #[test]
    fn composite_bgra_premultiplied_blends_opaque_transparent_and_translucent_pixels() {
        // 4x2 opaque blue background (BGRA = [200, 100, 50, 255]).
        let mut dst = Vec::new();
        for _ in 0..8 {
            dst.extend_from_slice(&[200, 100, 50, 255]);
        }
        // 2x1 popup:
        // pixel 0: transparent [0, 0, 0, 0] -> leaves dst unchanged
        // pixel 1: 50% premultiplied red [0, 0, 128, 128] -> blends over dst
        // Row 2 (2x2 popup):
        // pixel (0,1): opaque green [0, 255, 0, 255] -> replaces dst
        // pixel (1,1): opaque white [255, 255, 255, 255] -> replaces dst
        let src = vec![
            0, 0, 0, 0,
            0, 0, 128, 128,
            0, 255, 0, 255,
            255, 255, 255, 255,
        ];
        let blit = PopupBlit {
            src_x: 0,
            src_y: 0,
            dst_x: 1,
            dst_y: 0,
            width: 2,
            height: 2,
        };
        composite_bgra_premultiplied(&mut dst, 4, &src, 2, blit);

        let px = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 4 + x) * 4;
            [dst[i], dst[i + 1], dst[i + 2], dst[i + 3]]
        };
        // Untouched outside popup rect.
        assert_eq!(px(0, 0), [200, 100, 50, 255]);
        assert_eq!(px(3, 1), [200, 100, 50, 255]);
        // Transparent popup pixel keeps background.
        assert_eq!(px(1, 0), [200, 100, 50, 255]);
        // Translucent premultiplied red over background: s + round(d * (255 - 128) / 255).
        assert_eq!(px(2, 0), [100, 50, 153, 255]);
        // Opaque pixels replace background cleanly.
        assert_eq!(px(1, 1), [0, 255, 0, 255]);
        assert_eq!(px(2, 1), [255, 255, 255, 255]);
    }
}
