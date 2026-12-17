//! browser_host: Chromium for one makepad app, in a process of its own.
//!
//! Started by libs/browser_view as a hosted child (`--stdin-loop`), never by
//! hand. Each page the app opens is a CEF browser (accelerated paint) and a
//! window here that is never drawn: it only receives the page's geometry
//! and input, the hosted-app way (no shared swapchain is made for it). The
//! page is driven by `ViewOp`s and reports `ViewEvent`s on the custom
//! channel (libs/browser_view/src/protocol.rs).
//!
//! Frames: the app sends each page a frame ring (makepad_app_host::
//! frame_ring); CEF's accelerated paint is copied straight into the ring's
//! next slot on the GPU and stamped (a lossless ring makes CEF's paint wait
//! for a free slot). Sound: an audio ring setup turns on CEF's audio capture
//! for the page and its packets go into that shared-memory ring.
//!
//! A closed page's window is kept and the next page opens in it: a hosted
//! child cannot close one of its windows on its own. Its browser goes.

pub use makepad_widgets;

use makepad_app_host::{AudioRecord, AudioRingPacket, AudioRingSetup, ProducerAudioRing, ProducerRing, RingSetup};
use makepad_browser_view::cef_input;
use makepad_browser_view::protocol::{self, ViewEvent, ViewOp};
use makepad_cef::{
    AudioCaptureConfig, AudioEvent, BootstrapResult, Browser, CaptureTimestamp, CursorType,
    DevToolsTargetRequest, DownloadState, DragPayload, FileDialogMode, FrameSink, SinkTarget,
};
use makepad_widgets::makepad_platform::makepad_micro_serde::{DeJson, JsonValue, SerJson};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets.*
    load_all_resources() do #(App::script_component(vm)){
    }
}

/// How often the pages are pumped and their state read (titles, loading,
/// consoles, sound).
const POLL: f64 = 1.0 / 60.0;
/// Two presses this close (seconds, points) are a double click.
const MULTI_CLICK_SECONDS: f64 = 0.5;
const MULTI_CLICK_DISTANCE: f64 = 4.0;

/// What the app was last told about a page.
#[derive(Clone, PartialEq)]
struct Shown {
    title: String,
    url: String,
    loading: bool,
    loading_progress: f64,
    can_go_back: bool,
    can_go_forward: bool,
    epoch: u64,
}

struct Page {
    /// The app's view id; None: a free window waiting for the next page.
    view: Option<u64>,
    popup_id: Option<u64>,
    window: WindowHandle,
    browser: Option<Browser>,
    /// The page's size in points and its dpi, from the window's geometry.
    size: Option<(Vec2d, f64)>,
    /// What to load once the page exists (it needs its size first).
    url: Option<String>,
    document_script: Option<String>,
    document_setup: Option<DevToolsTargetRequest>,
    error: Option<String>,
    shown: Option<Shown>,
    error_sent: bool,
    pressed: MouseButton,
    scroll_remainder: Vec2d,
    /// A paste arrived as text ahead of its key chord.
    pasted_text: bool,
    composing: bool,
    /// The last press: when, where, and its click count.
    last_press: (f64, Vec2d, i32),
    /// Applied at the next poll once the page exists.
    dark: Option<bool>,
    hidden: Option<bool>,
    commands: Vec<ViewOp>,
    evals: Vec<(u64, String)>,
    /// CEF's evaluation numbers and the app's.
    eval_ids: Vec<(u64, u64)>,
    /// The page's frame ring (CEF's sink once the page exists).
    ring: Option<Arc<RingSink>>,
    /// The page's sound: its ring, and records it had no room for yet.
    audio: Option<ProducerAudioRing>,
    audio_start: bool,
    audio_backlog: VecDeque<AudioRecord>,
    last_ime_caret: Option<(i32, i32, i32, i32)>,
    last_cursor: MouseCursor,
    last_drag_op: u32,
    last_tooltip: String,
    devtools_port_sent: bool,
    devtools_target_request: Option<DevToolsTargetRequest>,
}

/// A frame ring as CEF's frame sink.
struct RingSink(ProducerRing);

impl FrameSink for RingSink {
    fn acquire(&self, _width: usize, _height: usize) -> Option<SinkTarget> {
        let slot = self.0.acquire()?;
        let target = &self.0.setup.slots[slot];
        Some(SinkTarget { slot, handle: target.handle, width: target.width as usize, height: target.height as usize })
    }

    fn probes(&self) -> Vec<[u32; 2]> {
        self.0.probes().collect()
    }

    fn publish(&self, slot: usize, copied: (usize, usize), timestamp: CaptureTimestamp, probes: &[u8]) {
        self.0.publish(slot, copied.0 as u32, copied.1 as u32, timestamp.callback_unix_ms, timestamp.callback_elapsed_ns, timestamp.navigation_epoch, probes);
    }

    fn abandon(&self, slot: usize) {
        self.0.abandon(slot);
    }
}

/// Packets a page's sound arrives in.
const AUDIO_CONFIG: AudioCaptureConfig = AudioCaptureConfig { sample_rate: 48_000, channels: 2, frames_per_buffer: 480 };

#[derive(Script, ScriptHook)]
pub struct App {
    #[rust]
    pages: Vec<Page>,
    #[rust]
    poll: Timer,
    /// The page holding the keyboard (its view id).
    #[rust]
    focus: Option<u64>,
    #[rust]
    next_popup_id: u64,
}

impl Page {
    fn new(cx: &mut Cx) -> Page {
        Page {
            view: None,
            popup_id: None,
            window: WindowHandle::new(cx),
            browser: None,
            size: None,
            url: None,
            document_script: None,
            document_setup: None,
            error: None,
            shown: None,
            error_sent: false,
            pressed: MouseButton::empty(),
            scroll_remainder: Vec2d::default(),
            pasted_text: false,
            composing: false,
            last_press: (f64::MIN, Vec2d::default(), 0),
            dark: None,
            hidden: None,
            commands: Vec::new(),
            evals: Vec::new(),
            eval_ids: Vec::new(),
            ring: None,
            audio: None,
            audio_start: false,
            audio_backlog: VecDeque::new(),
            last_ime_caret: None,
            last_cursor: MouseCursor::Default,
            last_drag_op: 0,
            last_tooltip: String::new(),
            devtools_port_sent: false,
            devtools_target_request: None,
        }
    }

    /// The page in pixels.
    fn pixels(&self) -> Option<(usize, usize, f32)> {
        let (size, dpi) = self.size?;
        Some((((size.x * dpi).round().max(1.0)) as usize, ((size.y * dpi).round().max(1.0)) as usize, dpi as f32))
    }

    /// Make the page once it has a size and somewhere to go.
    fn ensure_browser(&mut self) {
        if self.browser.is_some() || self.error.is_some() {
            return;
        }
        let Some((width, height, dpi)) = self.pixels() else { return };
        let Some(url) = self.url.take() else { return };
        let script = self.document_script.take();
        let browser = if let Some(script) = script {
            Browser::new("about:blank", width, height, dpi).and_then(|mut browser| {
                match browser.add_document_start_script(&script.serialize_json()) {
                    Ok(setup) => {
                        self.document_setup = Some(setup);
                        self.url = Some(url);
                    }
                    Err(error) => {
                        eprintln!("browser host: document-start script: {error}");
                        browser.set_url(&url)?;
                    }
                }
                Ok(browser)
            })
        } else {
            Browser::new(&url, width, height, dpi)
        };
        match browser {
            Ok(browser) => {
                self.browser = Some(browser);
                for op in std::mem::take(&mut self.commands) { self.command(op); }
            }
            Err(error) => {
                eprintln!("browser host: page {:?}: {error}", self.view);
                self.error = Some(error.to_string());
            }
        }
    }

    /// Commands received before the first geometry wait for the page.
    fn command(&mut self, op: ViewOp) {
        if matches!(op, ViewOp::CaptureLost) { self.pressed = MouseButton::empty(); }
        let Some(browser) = &mut self.browser else {
            self.commands.push(op);
            return;
        };
        let _ = match op {
            ViewOp::Back => browser.go_back(),
            ViewOp::Forward => browser.go_forward(),
            ViewOp::History { delta: -1 } => browser.go_back(),
            ViewOp::History { delta: 1 } => browser.go_forward(),
            ViewOp::History { delta: 0 } => Ok(()),
            ViewOp::History { delta } => browser.execute_javascript(&format!("window.history.go({delta})")),
            ViewOp::Reload => browser.reload(),
            ViewOp::PageZoom { factor } => browser.set_page_zoom(factor),
            ViewOp::ResetZoom => browser.reset_zoom(),
            ViewOp::BeginVisualPinch { x, y } => browser.begin_visual_pinch(x, y),
            ViewOp::UpdateVisualPinch { scale } => browser.update_visual_pinch(scale),
            ViewOp::EndVisualPinch => browser.end_visual_pinch(),
            ViewOp::Stop => browser.stop_load(),
            ViewOp::Focus { on } => {
                if !on && std::mem::take(&mut self.composing) {
                    let _ = browser.ime_cancel_composition();
                }
                browser.set_focus(on)
            }
            ViewOp::MouseMove { x, y, modifiers, leave } => browser.send_mouse_move(x, y, modifiers, leave),
            ViewOp::MouseClick { x, y, modifiers, button, up, clicks } => browser.send_mouse_click(x, y, modifiers, button, up, clicks),
            ViewOp::MouseWheel { x, y, modifiers, dx, dy } => browser.send_mouse_wheel(x, y, modifiers, dx, dy),
            ViewOp::Key { kind, modifiers, windows_key_code, native_key_code, character, unmodified_character, system } => {
                browser.send_key_event(kind, modifiers, windows_key_code, native_key_code, character, unmodified_character, system)
            }
            ViewOp::Text { text } => {
                self.composing = false;
                browser.ime_commit_text(&text)
            }
            ViewOp::ImeComposition { text } => {
                self.composing = !text.is_empty();
                browser.ime_set_composition(&text)
            }
            ViewOp::ImeCancelComposition => {
                self.composing = false;
                browser.ime_cancel_composition()
            }
            ViewOp::DragEnter { x, y, modifiers, allowed_ops, files, text, url, from_page } => {
                let payload = (!from_page).then_some(DragPayload { file_paths: files, text, url });
                browser.drag_target_enter(x, y, modifiers, allowed_ops, payload, from_page)
            }
            ViewOp::DragOver { x, y, modifiers, allowed_ops } => {
                browser.drag_target_over(x, y, modifiers, allowed_ops)
            }
            ViewOp::DragLeave => browser.drag_target_leave(),
            ViewOp::DragDrop { x, y, modifiers } => browser.drag_target_drop(x, y, modifiers),
            ViewOp::DragSourceEnded { x, y, op } => browser.drag_source_ended_at(x, y, op),
            ViewOp::CaptureLost => browser.send_capture_lost_event(),
            ViewOp::SetPopupDocumentScript { script } => {
                browser.set_popup_document_script(script);
                Ok(())
            }
            _ => Ok(()),
        };
    }

    fn navigate(&mut self, url: &str) {
        self.composing = false;
        if self.document_setup.is_some() {
            self.url = Some(url.to_string());
            return;
        }
        match &mut self.browser {
            Some(browser) => {
                if let Err(error) = browser.set_url(url) {
                    self.error = Some(error.to_string());
                }
            }
            None => self.url = Some(url.to_string()),
        }
        self.ensure_browser();
    }

    /// A copy or cut: the selection goes on the shared clipboard and the
    /// page runs its own command too (its copy/cut event, a cut's removal).
    fn clipboard(browser: &mut Browser, event: &TextClipboardEvent, cut: bool) {
        let text = browser.selected_text();
        let _ = if cut { browser.cut_selection() } else { browser.copy_selection() };
        if !text.is_empty() {
            *event.response.borrow_mut() = Some(text);
        }
    }

    fn point(abs: Vec2d) -> (i32, i32) {
        (abs.x.round() as i32, abs.y.round() as i32)
    }

    /// One of the window's input events, as CEF input.
    fn input(&mut self, _cx: &mut Cx, event: &Event) {
        let Some(browser) = &mut self.browser else { return };
        match event {
            Event::MouseDown(e) => {
                let clicks = if e.time - self.last_press.0 < MULTI_CLICK_SECONDS && (e.abs - self.last_press.1).length() < MULTI_CLICK_DISTANCE { self.last_press.2 + 1 } else { 1 };
                self.last_press = (e.time, e.abs, clicks);
                self.pressed.insert(e.button);
                let _ = browser.set_focus(true);
                let (x, y) = Self::point(e.abs);
                let modifiers = cef_input::cef_modifiers(e.modifiers, self.pressed);
                let _ = browser.send_mouse_move(x, y, modifiers, false);
                let _ = browser.send_mouse_click(x, y, modifiers, cef_input::cef_mouse_button(Some(e.button)), false, clicks);
            }
            Event::MouseMove(e) => {
                let (x, y) = Self::point(e.abs);
                let _ = browser.send_mouse_move(x, y, cef_input::cef_modifiers(e.modifiers, self.pressed), false);
            }
            Event::MouseUp(e) => {
                if self.pressed.contains(e.button) {
                    let (x, y) = Self::point(e.abs);
                    let modifiers = cef_input::cef_modifiers(e.modifiers, self.pressed);
                    let _ = browser.send_mouse_move(x, y, modifiers, false);
                    let _ = browser.send_mouse_click(x, y, modifiers, cef_input::cef_mouse_button(Some(e.button)), true, self.last_press.2.max(1));
                }
                self.pressed.remove(e.button);
            }
            Event::MouseLeave(e) => {
                let (x, y) = Self::point(e.abs);
                let _ = browser.send_mouse_move(x, y, cef_input::cef_modifiers(e.modifiers, self.pressed), true);
            }
            Event::Scroll(e) => {
                let (dx, dy) = cef_input::cef_scroll_delta(e.scroll, &mut self.scroll_remainder);
                if dx != 0 || dy != 0 {
                    let (x, y) = Self::point(e.abs);
                    let modifiers = cef_input::cef_modifiers(e.modifiers, self.pressed) | cef_input::EVENTFLAG_PRECISION_SCROLLING_DELTA;
                    let _ = browser.send_mouse_wheel(x, y, modifiers, dx, dy);
                }
            }
            Event::KeyDown(key) => {
                if !cef_input::page_takes_key_down(key, &mut self.pasted_text) {
                    return;
                }
                // macOS windowless CEF does not trigger AppKit Edit menu shortcuts
                // (Select All, Undo, Redo, Paste) from RAWKEYDOWN alone.
                if cfg!(target_os = "macos") {
                    if let Some(command) = macos_edit_command(key) {
                        let _ = match command {
                            MacosEditCommand::Paste => browser.paste(),
                            MacosEditCommand::SelectAll => browser.select_all(),
                            MacosEditCommand::Undo => browser.undo(),
                            MacosEditCommand::Redo => browser.redo(),
                        };
                        return;
                    }
                }
                let modifiers = cef_input::key_event_modifiers(key);
                let (windows_key_code, native_key_code) = (cef_input::windows_key_code(key.key_code), cef_input::native_key_code(key.key_code));
                let typing = !(key.modifiers.control || key.modifiers.alt || key.modifiers.logo);
                let character = if typing { cef_input::key_char(key.key_code, key.modifiers.shift).map_or(0, |ch| ch as u16) } else { 0 };
                // Off-screen pages take RAWKEYDOWN (KEYDOWN is Chromium's own follow-up).
                let _ = browser.send_key_event(cef_input::KEY_EVENT_RAWKEYDOWN, modifiers, windows_key_code, native_key_code, character, character, false);
                if character != 0 && typing && cef_input::sends_char_on_keydown(key.key_code) {
                    let _ = browser.send_key_event(cef_input::KEY_EVENT_CHAR, modifiers, windows_key_code, native_key_code, character, character, false);
                }
            }
            Event::KeyUp(key) => {
                let modifiers = cef_input::key_event_modifiers(key);
                let character = cef_input::key_up_character(key.key_code, key.modifiers);
                let _ = browser.send_key_event(cef_input::KEY_EVENT_KEYUP, modifiers, cef_input::windows_key_code(key.key_code), cef_input::native_key_code(key.key_code), character, character, false);
            }
            Event::TextInput(text) => {
                if text.was_paste {
                    self.pasted_text = true;
                }
                if text.replace_last {
                    self.composing = !text.input.is_empty();
                    let _ = if text.input.is_empty() {
                        browser.ime_cancel_composition()
                    } else {
                        browser.ime_set_composition(&text.input)
                    };
                    return;
                }
                if text.input.is_empty() {
                    return;
                }
                let composing = std::mem::take(&mut self.composing);
                match typed_char_event(text, composing) {
                    Some((windows_key_code, character)) => {
                        let native_key_code = cef_input::native_key_code_for_char(char::from_u32(character as u32).unwrap_or('\0'));
                        // Committed text already reflects modifiers; forwarding stale `keys_down` modifiers suppresses input in CEF.
                        let _ = browser.send_key_event(cef_input::KEY_EVENT_CHAR, cef_input::EVENTFLAG_NONE, windows_key_code, native_key_code, character, character, false);
                    }
                    _ => {
                        let _ = browser.ime_commit_text(&text.input);
                    }
                }
            }
            Event::TextCopy(event) => Self::clipboard(browser, event, false),
            Event::TextCut(event) => Self::clipboard(browser, event, true),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MacosEditCommand {
    Paste,
    SelectAll,
    Undo,
    Redo,
}

fn macos_edit_command(key: &KeyEvent) -> Option<MacosEditCommand> {
    if key.modifiers.alt {
        return None;
    }
    if key.key_code == KeyCode::KeyV && (key.modifiers.control || key.modifiers.logo) {
        return Some(MacosEditCommand::Paste);
    }
    if !key.modifiers.logo || key.modifiers.control {
        return None;
    }
    match (key.key_code, key.modifiers.shift) {
        (KeyCode::KeyA, false) => Some(MacosEditCommand::SelectAll),
        (KeyCode::KeyZ, false) => Some(MacosEditCommand::Undo),
        (KeyCode::KeyZ, true) => Some(MacosEditCommand::Redo),
        _ => None,
    }
}

fn typed_char_event(text: &TextInputEvent, composing: bool) -> Option<(i32, u16)> {
    if composing || text.was_paste {
        return None;
    }
    cef_input::char_event_data(&text.input)
}

#[test]
fn macos_edit_command_matches_standard_shortcuts() {
    let key = |key_code, modifiers| KeyEvent {
        key_code,
        modifiers,
        is_repeat: false,
        time: 0.0,
    };
    let logo = KeyModifiers { logo: true, ..Default::default() };
    let logo_shift = KeyModifiers { logo: true, shift: true, ..Default::default() };
    let ctrl = KeyModifiers { control: true, ..Default::default() };
    let logo_alt = KeyModifiers { logo: true, alt: true, ..Default::default() };
    assert_eq!(macos_edit_command(&key(KeyCode::KeyA, logo)), Some(MacosEditCommand::SelectAll));
    assert_eq!(macos_edit_command(&key(KeyCode::KeyA, logo_shift)), None);
    assert_eq!(macos_edit_command(&key(KeyCode::KeyA, ctrl)), None);
    assert_eq!(macos_edit_command(&key(KeyCode::KeyA, logo_alt)), None);
    assert_eq!(macos_edit_command(&key(KeyCode::KeyZ, logo)), Some(MacosEditCommand::Undo));
    assert_eq!(macos_edit_command(&key(KeyCode::KeyZ, logo_shift)), Some(MacosEditCommand::Redo));
    assert_eq!(macos_edit_command(&key(KeyCode::KeyZ, ctrl)), None);
    assert_eq!(macos_edit_command(&key(KeyCode::KeyV, logo)), Some(MacosEditCommand::Paste));
    assert_eq!(macos_edit_command(&key(KeyCode::KeyV, ctrl)), Some(MacosEditCommand::Paste));
    assert_eq!(macos_edit_command(&key(KeyCode::KeyV, logo_alt)), None);
}

#[test]
fn single_character_composition_and_paste_use_text_commit() {
    let mut text = TextInputEvent { input: "字".into(), ..Default::default() };
    assert!(typed_char_event(&text, false).is_some());
    assert!(typed_char_event(&text, true).is_none());
    text.was_paste = true;
    assert!(typed_char_event(&text, false).is_none());
}

impl App {
    fn send(view: u64, event: ViewEvent) {
        Cx::send_studio_message(makepad_widgets::makepad_platform::studio::AppToStudio::Custom(protocol::event_to_json(view, &event)));
    }

    fn page_mut(&mut self, view: u64) -> Option<&mut Page> {
        self.pages.iter_mut().find(|page| page.view == Some(view))
    }

    fn op(&mut self, cx: &mut Cx, view: u64, op: ViewOp) {
        if let ViewOp::Open { url, dark, background, document_script } = op {
            makepad_cef::set_background_color(background);
            makepad_cef::set_application_dark_mode(dark);
            let at = match self.pages.iter().position(|page| page.view.is_none() && page.popup_id.is_none()) {
                Some(at) => at,
                None => {
                    self.pages.push(Page::new(cx));
                    self.pages.len() - 1
                }
            };
            let page = &mut self.pages[at];
            page.view = Some(view);
            page.popup_id = None;
            page.shown = None;
            page.error = None;
            page.error_sent = false;
            page.dark = Some(dark);
            page.hidden = Some(false);
            page.last_ime_caret = None;
            page.last_cursor = MouseCursor::Default;
            page.last_drag_op = 0;
            page.last_tooltip.clear();
            page.devtools_port_sent = false;
            page.document_script = document_script;
            page.navigate(&url);
            Self::send(view, ViewEvent::Window { window_id: page.window.window_id().id() });
            return;
        }
        if let ViewOp::AdoptPopup { popup_id, view_id } = op {
            if let Some(page) = self.pages.iter_mut().find(|page| page.popup_id == Some(popup_id)) {
                page.popup_id = None;
                page.view = Some(view_id);
            }
            return;
        }
        if let ViewOp::Focus { on } = op {
            if on {
                self.focus = Some(view);
            } else if self.focus == Some(view) {
                self.focus = None;
            }
        }
        let Some(page) = self.page_mut(view) else { return };
        if let ViewOp::Navigate { url } = &op {
            page.navigate(url);
            return;
        }
        if let ViewOp::Close = op {
            // The window stays for the next page; the browser goes.
            Self::release_window_capture(cx, page.window.window_id());
            page.devtools_target_request = None;
            page.browser = None;
            page.url = None;
            page.document_script = None;
            page.document_setup = None;
            page.ring = None;
            page.audio = None;
            page.audio_backlog.clear();
            page.view = None;
            page.evals.clear();
            page.eval_ids.clear();
            page.commands.clear();
            page.pressed = MouseButton::empty();
            page.composing = false;
            page.last_ime_caret = None;
            page.last_cursor = MouseCursor::Default;
            page.last_drag_op = 0;
            page.last_tooltip.clear();
            page.devtools_port_sent = false;
            if self.focus == Some(view) {
                self.focus = None;
            }
            Self::send(view, ViewEvent::Closed);
            return;
        }
        match op {
            ViewOp::Hidden { on } => page.hidden = Some(on),
            ViewOp::Appearance { dark, background } => {
                makepad_cef::set_background_color(background);
                makepad_cef::set_application_dark_mode(dark);
                page.dark = Some(dark);
            }
            ViewOp::Eval { id, expression } => page.evals.push((id, expression)),
            ViewOp::AudioStop => {
                page.audio = None;
                page.audio_backlog.clear();
                if let Some(browser) = &mut page.browser {
                    browser.disable_audio_capture();
                }
            }
            ViewOp::FileDialogResult { request_id, paths } => {
                if let Some(browser) = &page.browser {
                    let _ = browser.resolve_file_dialog(request_id, paths);
                }
            }
            ViewOp::DownloadResult { download_id, save_path } => {
                if let Some(browser) = &page.browser {
                    let _ = browser.resolve_download(download_id, save_path);
                }
            }
            ViewOp::JsDialogResult { request_id, accept, user_input } => {
                if let Some(browser) = &page.browser {
                    let _ = browser.resolve_js_dialog(request_id, accept, &user_input);
                }
            }
            ViewOp::AuthResult { request_id, username, password } => {
                if let Some(browser) = &page.browser {
                    let _ = browser.resolve_auth_request(request_id, username.as_deref(), &password);
                }
            }
            ViewOp::ContextMenuResult { request_id, command_id } => {
                if let Some(browser) = &page.browser {
                    let _ = browser.resolve_context_menu(request_id, command_id);
                }
                Self::release_window_capture(cx, page.window.window_id());
                page.command(ViewOp::CaptureLost);
            }
            ViewOp::CaptureLost => {
                Self::release_window_capture(cx, page.window.window_id());
                page.command(ViewOp::CaptureLost);
            }
            ViewOp::PermissionResult { request_id, granted } => {
                if let Some(browser) = &page.browser {
                    let _ = browser.resolve_permission_request(request_id, granted);
                }
            }
            op => page.command(op),
        }
    }

    /// Clear the platform-level mouse capture when it belongs to `window`, so a
    /// swallowed release (e.g. a host-side context menu) cannot misroute future
    /// `MouseUp`/`MouseMove` events from other pages back to `window`.
    fn release_window_capture(cx: &mut Cx, window: WindowId) {
        if cx.fingers.first_mouse_button.is_some_and(|(_, w)| w == window) {
            cx.fingers.first_mouse_button = None;
        }
    }

    /// The app's frame ring for page `view`: CEF copies its frames into it
    /// from now on (once the page exists).
    fn ring_setup(&mut self, setup: RingSetup) {
        let view = setup.ring;
        match ProducerRing::open(setup) {
            Ok(ring) => {
                if let Some(page) = self.page_mut(view) {
                    page.ring = Some(Arc::new(RingSink(ring)));
                }
            }
            Err(error) => eprintln!("browser host: page {view}: frame ring: {error}"),
        }
    }

    /// The app's audio ring for page `view`: its sound is captured into it.
    fn audio_setup(&mut self, setup: AudioRingSetup) {
        let view = setup.ring;
        match ProducerAudioRing::open(setup) {
            Ok(ring) => {
                if let Some(page) = self.page_mut(view) {
                    page.audio = Some(ring);
                    page.audio_start = true;
                    page.audio_backlog.clear();
                }
            }
            Err(error) => eprintln!("browser host: page {view}: audio ring: {error}"),
        }
    }

    /// Apply what waits for a page and report what changed.
    fn poll(&mut self, cx: &mut Cx) {
        makepad_cef::do_message_loop_work();
        let mut spawned_popups: Vec<(u64, Browser)> = Vec::new();
        for page in &mut self.pages {
            let Some(view) = page.view else { continue };
            if let Some(result) = page.document_setup.as_ref().and_then(DevToolsTargetRequest::poll) {
                page.document_setup = None;
                if let Err(error) = result {
                    eprintln!("browser host: document-start script: {error}");
                }
                if let (Some(url), Some(browser)) = (page.url.take(), &mut page.browser) {
                    // Replace the setup document so it does not become a Back entry.
                    // Local files must use CEF navigation: about:blank cannot load them from JS.
                    if !(url.starts_with("https://") || url.starts_with("http://"))
                        || browser.execute_javascript(&format!(
                            "location.replace({})", url.serialize_json(),
                        )).is_err()
                    {
                        page.navigate(&url);
                    }
                }
            }
            if let Some(error) = page.browser.as_mut().and_then(Browser::take_error) {
                page.error = Some(error);
                page.browser = None;
            }
            if let Some(message) = page.error.clone() {
                page.devtools_target_request = None;
                if !std::mem::replace(&mut page.error_sent, true) {
                    Self::send(view, ViewEvent::Error { message });
                }
                continue;
            }
            let (dark, hidden) = (page.dark, page.hidden);
            let evals = std::mem::take(&mut page.evals);
            let ring = page.ring.clone();
            let audio_start = page.audio.is_some() && page.audio_start;
            let mut audio_events = Vec::new();
            let polled = page.browser.as_mut().map(|cef| {
                if let Some(ring) = ring {
                    cef.set_frame_sink(Some(ring));
                }
                if audio_start {
                    cef.enable_audio_capture(AUDIO_CONFIG);
                }
                while let Some(event) = cef.poll_audio() {
                    audio_events.push(match event {
                        AudioEvent::Started(format) => AudioRecord::Started {
                            epoch: format.epoch,
                            sample_rate: format.sample_rate,
                            channels: format.channels,
                            frames_per_buffer: format.frames_per_buffer,
                        },
                        AudioEvent::Packet(mut packet) => {
                            let record = AudioRecord::Packet(AudioRingPacket {
                                epoch: packet.epoch,
                                channels: packet.channels,
                                frames: packet.frames as u32,
                                pts_ms: packet.pts_ms,
                                unix_ms: packet.capture.callback_unix_ms,
                                elapsed_ns: packet.capture.callback_elapsed_ns,
                                content_epoch: packet.capture.navigation_epoch,
                                samples: packet.samples.clone(),
                            });
                            packet.samples.clear();
                            cef.recycle_audio_packet(packet);
                            record
                        }
                        AudioEvent::Stopped => AudioRecord::Stopped,
                        AudioEvent::Error(error) => AudioRecord::Error(error),
                    });
                }
                if let Some(dark) = dark {
                    let _ = cef.set_dark_mode(dark);
                }
                if let Some(hidden) = hidden {
                    let _ = cef.set_hidden(hidden);
                }
                let started: Vec<_> = evals.iter().filter_map(|(id, expression)| match cef.evaluate_javascript(expression) {
                    Ok(number) => Some(Ok((number, *id))),
                    Err(error) => Some(Err((*id, error.to_string()))),
                }).collect();
                let shown = Shown {
                    title: cef.title(),
                    url: cef.url(),
                    loading: cef.is_loading(),
                    loading_progress: cef.loading_progress(),
                    can_go_back: cef.can_go_back(),
                    can_go_forward: cef.can_go_forward(),
                    epoch: cef.navigation_epoch(),
                };
                (
                    started,
                    shown,
                    cef.take_popup_requests(),
                    cef.take_external_url_requests(),
                    cef.take_popup_browsers(),
                    cef.take_file_dialog_requests(),
                    cef.take_download_requests(),
                    cef.take_download_updates(),
                    cef.take_js_dialog_requests(),
                    cef.take_auth_requests(),
                    cef.take_permission_requests(),
                    cef.take_context_menu_requests(),
                    cef.take_clipboard_writes(),
                    cef.is_closed(),
                    cef.take_console_messages(),
                    cef.take_evaluations(),
                    cef.ime_caret_rect(),
                    cef.cursor_type(),
                    cef.take_start_drag_requests(),
                    cef.drag_operation(),
                    cef.tooltip(),
                )
            });
            let Some((started, shown, popups, external_urls, popup_browsers, file_dialogs, download_requests, download_updates, js_dialogs, auth_requests, permission_requests, context_menus, clipboard_writes, closed, console, evaluations, ime_caret, cursor_type, start_drags, drag_op, tooltip)) = polled else {
                // No page yet (it waits for its size): keep what waits.
                page.evals = evals;
                continue;
            };
            if let Some(rect) = ime_caret {
                if page.last_ime_caret != Some(rect) {
                    page.last_ime_caret = Some(rect);
                    Self::send(view, ViewEvent::ImeCaret { x: rect.0, y: rect.1, width: rect.2, height: rect.3 });
                }
            }
            let cursor = cef_cursor_to_makepad(cursor_type);
            if page.last_cursor != cursor {
                page.last_cursor = cursor;
                Self::send(view, ViewEvent::CursorChanged { cursor });
            }
            for drag in start_drags {
                Self::send(view, ViewEvent::StartDragging {
                    files: drag.payload.file_paths,
                    text: drag.payload.text,
                    url: drag.payload.url,
                    allowed_ops: drag.allowed_ops,
                    x: drag.x,
                    y: drag.y,
                });
            }
            if page.last_drag_op != drag_op {
                page.last_drag_op = drag_op;
                Self::send(view, ViewEvent::DragOperation { op: drag_op });
            }
            if page.last_tooltip != tooltip {
                page.last_tooltip = tooltip.clone();
                Self::send(view, ViewEvent::TooltipChanged { text: tooltip });
            }
            if !page.devtools_port_sent {
                if let Some(port) = makepad_cef::remote_debugging_port() {
                    page.devtools_port_sent = true;
                    Self::send(view, ViewEvent::DevToolsReady { port });
                    if let Some(browser) = &page.browser {
                        match browser.request_devtools_target() {
                            Ok(request) => page.devtools_target_request = Some(request),
                            Err(error) => Self::send(view, ViewEvent::DevToolsTargetError { message: error.to_string() }),
                        }
                    }
                }
            }
            if let Some(result) = page.devtools_target_request.as_ref().and_then(DevToolsTargetRequest::poll) {
                page.devtools_target_request = None;
                let event = match result {
                    Ok(json) => {
                        let response = JsonValue::deserialize_json(&json).ok();
                        match response.as_ref().and_then(|value| value.key("targetInfo"))
                            .and_then(|target| target.key("targetId")).and_then(JsonValue::string)
                            .filter(|target_id| !target_id.is_empty())
                        {
                            Some(target_id) => ViewEvent::DevToolsTarget { target_id: target_id.to_owned() },
                            None => ViewEvent::DevToolsTargetError { message: "CEF did not return a page target ID".into() },
                        }
                    }
                    Err(error) => ViewEvent::DevToolsTargetError { message: error.to_string() },
                };
                Self::send(view, event);
            }
            page.dark = None;
            page.hidden = None;
            page.ring = None;
            if audio_start {
                page.audio_start = false;
            }
            if let Some(audio) = &mut page.audio {
                page.audio_backlog.extend(audio_events);
                while let Some(record) = page.audio_backlog.front() {
                    if !audio.write(record) {
                        break;
                    }
                    page.audio_backlog.pop_front();
                }
            }
            for started in started {
                match started {
                    Ok(pair) => page.eval_ids.push(pair),
                    Err((id, value)) => Self::send(view, ViewEvent::Evaluated { id, ok: false, value }),
                }
            }
            if page.shown.as_ref() != Some(&shown) {
                Self::send(view, ViewEvent::State {
                    title: shown.title.clone(),
                    url: shown.url.clone(),
                    loading: shown.loading,
                    loading_progress: shown.loading_progress,
                    can_go_back: shown.can_go_back,
                    can_go_forward: shown.can_go_forward,
                    epoch: shown.epoch,
                });
                page.shown = Some(shown);
            }
            for popup in popups {
                Self::send(view, ViewEvent::Popup { url: popup.url, background: popup.background });
            }
            for url in external_urls {
                Self::send(view, ViewEvent::ExternalUrl { url });
            }
            for popup_browser in popup_browsers {
                spawned_popups.push((view, popup_browser));
            }
            for req in file_dialogs {
                let mode = match req.mode {
                    FileDialogMode::Open => 0,
                    FileDialogMode::OpenMultiple => 1,
                    FileDialogMode::OpenFolder => 2,
                    FileDialogMode::Save => 3,
                };
                Self::send(view, ViewEvent::FileDialog {
                    request_id: req.request_id,
                    mode,
                    title: req.title,
                    default_path: req.default_path,
                    accept_filters: req.accept_filters,
                });
            }
            for text in clipboard_writes {
                cx.copy_to_clipboard(&text);
            }
            for req in context_menus {
                let items = req.items.into_iter().map(|item| protocol::ContextMenuItem {
                    command_id: item.command_id,
                    label: item.label,
                    enabled: item.enabled,
                    is_separator: item.is_separator,
                }).collect();
                Self::send(view, ViewEvent::ContextMenu {
                    request_id: req.request_id,
                    x: req.x,
                    y: req.y,
                    items,
                });
            }
            for req in download_requests {
                Self::send(view, ViewEvent::DownloadRequested {
                    download_id: req.download_id,
                    suggested_name: req.suggested_name,
                    url: req.url,
                });
            }
            for upd in download_updates {
                let state = match upd.state {
                    DownloadState::InProgress => 0,
                    DownloadState::Complete => 1,
                    DownloadState::Canceled => 2,
                    DownloadState::Interrupted => 3,
                };
                Self::send(view, ViewEvent::DownloadUpdated {
                    download_id: upd.download_id,
                    file_name: upd.file_name,
                    full_path: upd.full_path,
                    state,
                    percent: upd.percent,
                });
            }
            for req in js_dialogs {
                let kind = match req.kind {
                    makepad_cef::JsDialogKind::Alert => 0,
                    makepad_cef::JsDialogKind::Confirm => 1,
                    makepad_cef::JsDialogKind::Prompt => 2,
                    makepad_cef::JsDialogKind::BeforeUnload => 3,
                };
                Self::send(view, ViewEvent::JsDialog {
                    request_id: req.request_id,
                    kind,
                    origin_url: req.origin_url,
                    message: req.message,
                    default_prompt: req.default_prompt,
                });
            }
            for req in auth_requests {
                Self::send(view, ViewEvent::AuthRequested {
                    request_id: req.request_id,
                    is_proxy: req.is_proxy,
                    host: req.host,
                    port: req.port,
                    realm: req.realm,
                    scheme: req.scheme,
                });
            }
            for req in permission_requests {
                Self::send(view, ViewEvent::PermissionRequested {
                    request_id: req.request_id,
                    origin: req.origin,
                    permissions: req.permissions,
                });
            }
            if closed {
                page.devtools_target_request = None;
                page.browser = None;
                page.url = None;
                page.document_script = None;
                page.document_setup = None;
                page.ring = None;
                page.audio = None;
                page.audio_backlog.clear();
                page.view = None;
                page.popup_id = None;
                page.evals.clear();
                page.eval_ids.clear();
                page.commands.clear();
                page.pressed = MouseButton::empty();
                page.composing = false;
                page.last_ime_caret = None;
                page.last_cursor = MouseCursor::Default;
                page.last_drag_op = 0;
                page.devtools_port_sent = false;
                if self.focus == Some(view) {
                    self.focus = None;
                }
                Self::send(view, ViewEvent::Closed);
            }
            for line in console {
                Self::send(view, ViewEvent::Console { level: line.level, message: line.message, source: line.source, line: line.line });
            }
            for evaluation in evaluations {
                let Some(at) = page.eval_ids.iter().position(|(number, _)| *number == evaluation.number) else { continue };
                let (_, id) = page.eval_ids.remove(at);
                let (ok, value) = match evaluation.result {
                    Ok(value) => (true, value),
                    Err(value) => (false, value),
                };
                Self::send(view, ViewEvent::Evaluated { id, ok, value });
            }
        }
        for (parent_view, popup_browser) in spawned_popups {
            self.next_popup_id += 1;
            let popup_id = self.next_popup_id;
            let url = popup_browser.url();
            let at = match self.pages.iter().position(|page| page.view.is_none() && page.popup_id.is_none()) {
                Some(at) => at,
                None => {
                    self.pages.push(Page::new(cx));
                    self.pages.len() - 1
                }
            };
            let page = &mut self.pages[at];
            page.view = None;
            page.popup_id = Some(popup_id);
            let popup_token = popup_browser.popup_token();
            let document_setup = popup_browser
                .adopted_document_script()
                .and_then(|script| popup_browser.add_document_start_script(&script.serialize_json()).ok());
            page.browser = Some(popup_browser);
            page.document_setup = document_setup;
            page.shown = None;
            page.error = None;
            page.error_sent = false;
            page.hidden = Some(false);
            page.last_ime_caret = None;
            page.last_cursor = MouseCursor::Default;
            page.last_drag_op = 0;
            page.last_tooltip.clear();
            page.devtools_port_sent = false;
            let window_id = page.window.window_id().id();
            Self::send(parent_view, ViewEvent::PopupWindow { popup_id, url, window_id, popup_token });
        }
    }
}

impl AppMain for App {
    fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        crate::makepad_widgets::script_mod(vm);
        self::script_mod(vm)
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event) {
        match event {
            Event::Startup => {
                if !cx.in_makepad_studio() {
                    log!("browser host: runs only hosted (libs/browser_view starts it)");
                    cx.quit();
                    return;
                }
                self.poll = cx.start_interval(POLL);
            }
            Event::Custom(json) => {
                if let Some((view, op)) = protocol::parse_op(json) {
                    self.op(cx, view, op);
                    makepad_cef::do_message_loop_work();
                } else if let Some(setup) = RingSetup::parse(json) {
                    self.ring_setup(setup);
                } else if let Some(setup) = AudioRingSetup::parse(json) {
                    self.audio_setup(setup);
                }
            }
            Event::WindowGeomChange(e) => {
                if let Some(page) = self.pages.iter_mut().find(|page| page.window.window_id().id() == e.window_id.id()) {
                    page.size = Some((e.new_geom.inner_size, e.new_geom.dpi_factor));
                    match (page.pixels(), &mut page.browser) {
                        (Some((width, height, dpi)), Some(browser)) => {
                            let _ = browser.resize(width, height, dpi);
                            makepad_cef::do_message_loop_work();
                        }
                        _ => page.ensure_browser(),
                    }
                }
            }
            Event::Shutdown => {
                self.pages.clear();
                return;
            }
            _ => {}
        }
        if self.poll.is_event(event).is_some() {
            self.poll(cx);
        }
        // Pointer input goes to its window's page, keys to the focused one.
        let window = match event {
            Event::MouseDown(e) => Some(e.window_id),
            Event::MouseMove(e) => Some(e.window_id),
            Event::MouseUp(e) => Some(e.window_id),
            Event::MouseLeave(e) => Some(e.window_id),
            Event::Scroll(e) => Some(e.window_id),
            _ => None,
        };
        let page = match window {
            Some(window) => self.pages.iter_mut().find(|page| page.view.is_some() && page.window.window_id().id() == window.id()),
            None if matches!(event, Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_) | Event::TextCopy(_) | Event::TextCut(_)) => {
                let focus = self.focus;
                self.pages.iter_mut().find(|page| page.view.is_some() && page.view == focus)
            }
            None => None,
        };
        if let Some(page) = page {
            if let Event::MouseDown(_) = event {
                self.focus = page.view;
            }
            page.input(cx, event);
            makepad_cef::do_message_loop_work();
        }
    }
}

/// Run the Browser Host with the current process arguments.
pub fn run() {
    if let Some(code) = makepad_cef::run_helper_if_subprocess() {
        std::process::exit(code);
    }
    run_app(app_main);
}

fn cef_cursor_to_makepad(cursor: CursorType) -> MouseCursor {
    match cursor {
        CursorType::Pointer => MouseCursor::Default,
        CursorType::Cross => MouseCursor::Crosshair,
        CursorType::Hand => MouseCursor::Hand,
        CursorType::IBeam => MouseCursor::Text,
        CursorType::Wait => MouseCursor::Wait,
        CursorType::Help => MouseCursor::Help,
        CursorType::EastResize => MouseCursor::EResize,
        CursorType::NorthResize => MouseCursor::NResize,
        CursorType::NorthEastResize => MouseCursor::NeResize,
        CursorType::NorthWestResize => MouseCursor::NwResize,
        CursorType::SouthResize => MouseCursor::SResize,
        CursorType::SouthEastResize => MouseCursor::SeResize,
        CursorType::SouthWestResize => MouseCursor::SwResize,
        CursorType::WestResize => MouseCursor::WResize,
        CursorType::NorthSouthResize => MouseCursor::NsResize,
        CursorType::EastWestResize => MouseCursor::EwResize,
        CursorType::NorthEastSouthWestResize => MouseCursor::NeswResize,
        CursorType::NorthWestSouthEastResize => MouseCursor::NwseResize,
        CursorType::ColumnResize => MouseCursor::ColResize,
        CursorType::RowResize => MouseCursor::RowResize,
        CursorType::Move => MouseCursor::Move,
        CursorType::None => MouseCursor::Hidden,
        CursorType::NotAllowed => MouseCursor::NotAllowed,
        CursorType::Grab => MouseCursor::Grab,
        CursorType::Grabbing => MouseCursor::Grabbing,
    }
}

/// Run the Browser Host with CEF installed in the embedding app's workspace.
pub fn run_with_cef_workspace(workspace: &'static std::path::Path, setup_command: &'static str) {
    makepad_cef::set_distribution_workspace(workspace, setup_command);
    run();
}

/// CEF's process bootstrap, then the hosted makepad event loop.
pub fn app_main() {
    match makepad_cef::bootstrap() {
        Ok(BootstrapResult::Continue) => {}
        Ok(BootstrapResult::Exit(code)) => std::process::exit(code),
        Err(err) => panic!("CEF bootstrap failed: {err}"),
    }
    Cx::init_log();
    if Cx::pre_start() {
        return;
    }
    if let Err(err) = makepad_cef::prepare() {
        panic!("CEF prepare failed: {err}");
    }
    let cx = Rc::new(RefCell::new(Cx::new(makepad_widgets::_app_main_event_closure!(App))));
    if makepad_widgets::should_run_stdin_loop_from_env() {
        cx.borrow_mut().in_makepad_studio = true;
        makepad_widgets::makepad_platform::memory_watchdog::start_stdin_orphan_watchdog();
    }
    let studio_http = makepad_widgets::resolve_studio_http();
    cx.borrow_mut().init_websockets(&studio_http);
    cx.borrow_mut().init_cx_os();
    Cx::event_loop(cx.clone());
    drop(cx);
    makepad_cef::shutdown();
}
