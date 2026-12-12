//! Minimal CEF subprocess entry, also compiled directly into Relax. Keep this
//! module std-only: it must run before the loader, Cx or allocator setup.
//! The library stays loaded until process exit (Chromium installs allocator hooks).

#[cfg(unix)]
use std::ffi::CString;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// ABI layout implemented by makepad-cef, also negotiated by the browser process.
pub(crate) const CEF_API_VERSION: c_int = 13800;

/// Some(exit code) when this process is a CEF subprocess; None otherwise.
/// Call this first in main and exit immediately on Some, before initializing
/// allocators, Cx, worker threads or a JIT. A helper setup error returns Some(1).
pub fn run_helper_if_subprocess() -> Option<i32> {
    if !std::env::args_os()
        .skip(1)
        .any(|a| a.to_string_lossy().starts_with("--type="))
    {
        return None;
    }
    Some(match library_path().and_then(|lib| run(lib.as_os_str())) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("makepad: CEF subprocess: {e}");
            1
        }
    })
}

fn library_path() -> Result<std::path::PathBuf, String> {
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let dir = exe
            .parent()
            .ok_or("CEF helper has no executable directory")?;
        Ok(dir.join("../../../Chromium Embedded Framework.framework/Chromium Embedded Framework"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("MAKEPAD_CEF_LIBRARY")
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from)
            .ok_or_else(|| "MAKEPAD_CEF_LIBRARY is missing for the CEF subprocess".into())
    }
}

type ApiHash = unsafe extern "C" fn(c_int, c_int) -> *const c_char;

#[cfg(unix)]
fn run(lib: &std::ffi::OsStr) -> Result<i32, String> {
    use std::os::unix::ffi::OsStrExt;
    #[repr(C)]
    struct MainArgs {
        argc: c_int,
        argv: *mut *mut c_char,
    }
    type ExecuteProcess = unsafe extern "C" fn(*const MainArgs, *mut c_void, *mut c_void) -> c_int;
    #[cfg_attr(target_os = "linux", link(name = "dl"))]
    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }
    #[cfg(target_os = "macos")]
    let flags = 0x1 | 0x4 | 0x100; // RTLD_LAZY | RTLD_LOCAL | RTLD_FIRST
    #[cfg(not(target_os = "macos"))]
    let flags = 2; // RTLD_NOW (RTLD_LOCAL is zero on Linux)
    let path = CString::new(lib.as_bytes()).map_err(|e| e.to_string())?;
    unsafe {
        let h = dlopen(path.as_ptr(), flags);
        if h.is_null() {
            let e = dlerror();
            return Err(format!(
                "dlopen {}: {}",
                lib.to_string_lossy(),
                if e.is_null() {
                    "?".into()
                } else {
                    std::ffi::CStr::from_ptr(e).to_string_lossy()
                }
            ));
        }
        let hash = dlsym(h, c"cef_api_hash".as_ptr());
        let exec = dlsym(h, c"cef_execute_process".as_ptr());
        if hash.is_null() || exec.is_null() {
            return Err("libcef lacks cef_api_hash / cef_execute_process".into());
        }
        let hash: ApiHash = std::mem::transmute(hash);
        if hash(CEF_API_VERSION, 0).is_null() {
            return Err("cef_api_hash returned null".into());
        }
        // argv as this process got it (CEF parses its switches from it)
        let args: Vec<CString> = std::env::args_os()
            .map(|a| CString::new(a.as_bytes()))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut ptrs: Vec<*mut c_char> = args.iter().map(|a| a.as_ptr() as *mut c_char).collect();
        ptrs.push(std::ptr::null_mut());
        let main_args = MainArgs {
            argc: args.len() as c_int,
            argv: ptrs.as_mut_ptr(),
        };
        let exec: ExecuteProcess = std::mem::transmute(exec);
        let app = if is_renderer_process() {
            allocate_renderer_app(
                dlsym(h, c"cef_string_utf8_to_utf16".as_ptr()),
                dlsym(h, c"cef_string_utf16_clear".as_ptr()),
                dlsym(h, c"cef_string_userfree_utf16_free".as_ptr()),
            )
        } else {
            std::ptr::null_mut()
        };
        let app_ptr = if app.is_null() {
            std::ptr::null_mut()
        } else {
            &mut (*app).cef_app as *mut crate::ffi::cef_app_t as *mut c_void
        };
        let code = exec(&main_args, app_ptr, std::ptr::null_mut());
        if !app.is_null() {
            renderer_app_release(&mut (*app).cef_app.base);
        }
        Ok(code)
    }
}

#[cfg(windows)]
fn run(lib: &std::ffi::OsStr) -> Result<i32, String> {
    use std::os::windows::ffi::OsStrExt;
    // Windows CEF reads its switches from GetCommandLineW itself; it takes the module instance
    #[repr(C)]
    struct MainArgs {
        instance: *mut c_void,
    }
    type ExecuteProcess = unsafe extern "C" fn(*const MainArgs, *mut c_void, *mut c_void) -> c_int;
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetLastError() -> u32;
    }
    let wide: Vec<u16> = lib.encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        // libcef.dll's own folder first for its dependents (chrome_elf.dll sits beside it): a plain
        // LoadLibraryW searches the exe's folder -- the loader's -- and fails with error 126
        // (LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)
        let h = LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0x0000_0100 | 0x0000_1000,
        );
        if h.is_null() {
            return Err(format!(
                "LoadLibraryEx {}: error {}",
                lib.to_string_lossy(),
                GetLastError()
            ));
        }
        let hash = GetProcAddress(h, c"cef_api_hash".as_ptr());
        let exec = GetProcAddress(h, c"cef_execute_process".as_ptr());
        if hash.is_null() || exec.is_null() {
            return Err("libcef lacks cef_api_hash / cef_execute_process".into());
        }
        let hash: ApiHash = std::mem::transmute(hash);
        if hash(CEF_API_VERSION, 0).is_null() {
            return Err("cef_api_hash returned null".into());
        }
        let main_args = MainArgs {
            instance: GetModuleHandleW(std::ptr::null()),
        };
        let exec: ExecuteProcess = std::mem::transmute(exec);
        let app = if is_renderer_process() {
            allocate_renderer_app(
                GetProcAddress(h, c"cef_string_utf8_to_utf16".as_ptr()),
                GetProcAddress(h, c"cef_string_utf16_clear".as_ptr()),
                GetProcAddress(h, c"cef_string_userfree_utf16_free".as_ptr()),
            )
        } else {
            std::ptr::null_mut()
        };
        let app_ptr = if app.is_null() {
            std::ptr::null_mut()
        } else {
            &mut (*app).cef_app as *mut crate::ffi::cef_app_t as *mut c_void
        };
        let code = exec(&main_args, app_ptr, std::ptr::null_mut());
        if !app.is_null() {
            renderer_app_release(&mut (*app).cef_app.base);
        }
        Ok(code)
    }
}

fn is_renderer_process() -> bool {
    std::env::args_os()
        .skip(1)
        .any(|a| a == "--type=renderer")
}

unsafe fn allocate_renderer_app(
    utf8_to_utf16: *mut c_void,
    utf16_clear: *mut c_void,
    userfree_free: *mut c_void,
) -> *mut RendererApp {
    if utf8_to_utf16.is_null() || utf16_clear.is_null() || userfree_free.is_null() {
        return std::ptr::null_mut();
    }
    RendererApp::allocate(RendererStrings {
        utf8_to_utf16: std::mem::transmute(utf8_to_utf16),
        utf16_clear: std::mem::transmute(utf16_clear),
        userfree_free: std::mem::transmute(userfree_free),
    })
}

#[derive(Clone, Copy)]
struct RendererStrings {
    utf8_to_utf16: unsafe extern "C" fn(*const c_char, usize, *mut crate::ffi::cef_string_t) -> c_int,
    utf16_clear: unsafe extern "C" fn(*mut crate::ffi::cef_string_t),
    userfree_free: unsafe extern "C" fn(crate::ffi::cef_string_userfree_t),
}

impl RendererStrings {
    unsafe fn to_cef(&self, text: &str) -> crate::ffi::cef_string_t {
        let mut out = crate::ffi::cef_string_t::default();
        if !text.is_empty() {
            (self.utf8_to_utf16)(text.as_ptr() as *const c_char, text.len(), &mut out);
        }
        out
    }

    unsafe fn from_userfree(&self, ptr: crate::ffi::cef_string_userfree_t) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let s = &*ptr;
        let result = if s.str_.is_null() || s.length == 0 {
            String::new()
        } else {
            let slice = std::slice::from_raw_parts(s.str_, s.length);
            String::from_utf16_lossy(slice)
        };
        (self.userfree_free)(ptr);
        result
    }
}

#[repr(C)]
struct SubprocessRenderHandler {
    cef_handler: crate::ffi::cef_render_process_handler_t,
    ref_count: AtomicUsize,
    strings: RendererStrings,
    scripts: Mutex<HashMap<c_int, String>>,
}

#[repr(C)]
struct RendererApp {
    cef_app: crate::ffi::cef_app_t,
    ref_count: AtomicUsize,
    render_handler: *mut SubprocessRenderHandler,
}

impl SubprocessRenderHandler {
    fn allocate(strings: RendererStrings) -> *mut Self {
        Box::into_raw(Box::new(Self {
            cef_handler: crate::ffi::cef_render_process_handler_t {
                base: crate::ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<crate::ffi::cef_render_process_handler_t>(),
                    add_ref: Some(sub_rp_add_ref),
                    release: Some(sub_rp_release),
                    has_one_ref: Some(sub_rp_has_one_ref),
                    has_at_least_one_ref: Some(sub_rp_has_at_least_one_ref),
                },
                on_web_kit_initialized: None,
                on_browser_created: Some(sub_rp_on_browser_created),
                on_browser_destroyed: Some(sub_rp_on_browser_destroyed),
                get_load_handler: None,
                on_context_created: Some(sub_rp_on_context_created),
                on_context_released: None,
                on_uncaught_exception: None,
                on_focused_node_changed: None,
                on_process_message_received: None,
            },
            ref_count: AtomicUsize::new(1),
            strings,
            scripts: Mutex::new(HashMap::new()),
        }))
    }
}

impl RendererApp {
    fn allocate(strings: RendererStrings) -> *mut Self {
        let render_handler = SubprocessRenderHandler::allocate(strings);
        Box::into_raw(Box::new(Self {
            cef_app: crate::ffi::cef_app_t {
                base: crate::ffi::cef_base_ref_counted_t {
                    size: std::mem::size_of::<crate::ffi::cef_app_t>(),
                    add_ref: Some(renderer_app_add_ref),
                    release: Some(renderer_app_release),
                    has_one_ref: Some(renderer_app_has_one_ref),
                    has_at_least_one_ref: Some(renderer_app_has_at_least_one_ref),
                },
                on_before_command_line_processing: None,
                on_register_custom_schemes: None,
                get_resource_bundle_handler: None,
                get_browser_process_handler: None,
                get_render_process_handler: Some(renderer_app_get_render_process_handler),
            },
            ref_count: AtomicUsize::new(1),
            render_handler,
        }))
    }
}

unsafe extern "system" fn renderer_app_add_ref(self_: *mut crate::ffi::cef_base_ref_counted_t) {
    let app = self_ as *mut RendererApp;
    (*app).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn renderer_app_release(
    self_: *mut crate::ffi::cef_base_ref_counted_t,
) -> c_int {
    let app = self_ as *mut RendererApp;
    if (*app).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        if !(*app).render_handler.is_null() {
            sub_rp_release(&mut (*(*app).render_handler).cef_handler.base);
        }
        drop(Box::from_raw(app));
        1
    } else {
        0
    }
}

unsafe extern "system" fn renderer_app_has_one_ref(
    self_: *mut crate::ffi::cef_base_ref_counted_t,
) -> c_int {
    let app = self_ as *mut RendererApp;
    ((*app).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn renderer_app_has_at_least_one_ref(
    self_: *mut crate::ffi::cef_base_ref_counted_t,
) -> c_int {
    let app = self_ as *mut RendererApp;
    ((*app).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn renderer_app_get_render_process_handler(
    self_: *mut crate::ffi::cef_app_t,
) -> *mut crate::ffi::cef_render_process_handler_t {
    let app = self_ as *mut RendererApp;
    let handler = (*app).render_handler;
    if handler.is_null() {
        return std::ptr::null_mut();
    }
    sub_rp_add_ref(&mut (*handler).cef_handler.base);
    &mut (*handler).cef_handler
}

unsafe extern "system" fn sub_rp_add_ref(self_: *mut crate::ffi::cef_base_ref_counted_t) {
    let handler = self_ as *mut SubprocessRenderHandler;
    (*handler).ref_count.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "system" fn sub_rp_release(
    self_: *mut crate::ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut SubprocessRenderHandler;
    if (*handler).ref_count.fetch_sub(1, Ordering::AcqRel) == 1 {
        drop(Box::from_raw(handler));
        1
    } else {
        0
    }
}

unsafe extern "system" fn sub_rp_has_one_ref(
    self_: *mut crate::ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut SubprocessRenderHandler;
    ((*handler).ref_count.load(Ordering::Acquire) == 1) as c_int
}

unsafe extern "system" fn sub_rp_has_at_least_one_ref(
    self_: *mut crate::ffi::cef_base_ref_counted_t,
) -> c_int {
    let handler = self_ as *mut SubprocessRenderHandler;
    ((*handler).ref_count.load(Ordering::Acquire) >= 1) as c_int
}

unsafe extern "system" fn sub_rp_on_browser_created(
    self_: *mut crate::ffi::cef_render_process_handler_t,
    browser: *mut crate::ffi::cef_browser_t,
    extra_info: *mut crate::ffi::cef_dictionary_value_t,
) {
    if browser.is_null() || extra_info.is_null() {
        return;
    }
    let Some(get_id) = (*browser).get_identifier else {
        return;
    };
    let Some(get_string) = (*extra_info).get_string else {
        return;
    };
    let handler = self_ as *mut SubprocessRenderHandler;
    let strings = (*handler).strings;
    let mut key = strings.to_cef("document_start_script");
    let ptr = get_string(extra_info, &key);
    (strings.utf16_clear)(&mut key);
    let script = strings.from_userfree(ptr);
    if !script.is_empty() {
        (*handler).scripts.lock().unwrap().insert(get_id(browser), script);
    }
}

unsafe extern "system" fn sub_rp_on_browser_destroyed(
    self_: *mut crate::ffi::cef_render_process_handler_t,
    browser: *mut crate::ffi::cef_browser_t,
) {
    if browser.is_null() {
        return;
    }
    if let Some(get_id) = (*browser).get_identifier {
        let handler = self_ as *mut SubprocessRenderHandler;
        (*handler).scripts.lock().unwrap().remove(&get_id(browser));
    }
}

unsafe extern "system" fn sub_rp_on_context_created(
    self_: *mut crate::ffi::cef_render_process_handler_t,
    browser: *mut crate::ffi::cef_browser_t,
    frame: *mut crate::ffi::cef_frame_t,
    _context: *mut c_void,
) {
    if browser.is_null() || frame.is_null() {
        return;
    }
    let Some(is_main) = (*frame).is_main else {
        return;
    };
    if is_main(frame) == 0 {
        return;
    }
    let Some(get_id) = (*browser).get_identifier else {
        return;
    };
    let Some(execute) = (*frame).execute_java_script else {
        return;
    };
    let handler = self_ as *mut SubprocessRenderHandler;
    let script = (*handler).scripts.lock().unwrap().get(&get_id(browser)).cloned();
    let Some(script) = script else {
        return;
    };
    let strings = (*handler).strings;
    let mut code = strings.to_cef(&script);
    let mut url = strings.to_cef("koma://document-start");
    execute(frame, &code, &url, 0);
    (strings.utf16_clear)(&mut code);
    (strings.utf16_clear)(&mut url);
}
