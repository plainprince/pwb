//! Browser application state and the winit event handler.

use super::devtools::{mount_devtools, refresh_devtools, DevToolsState};
use super::dom::{
    ancestor_node_ids, compute_selected_text, element_node_id, find_node_by_id,
    find_node_with_attr, hovered_title, node_id_attr, node_in_subtree, TOOLTIP_DELAY,
};
use super::resize::{resize_bounds, resize_new_dimensions, ResizeDrag};
use crate::context_menu::{self, Action, Entry, MenuContext};
use crate::dom::{Dom, CHROME_ID_BASE, DEVTOOLS_ID_BASE};
use crate::js_runtime::{
    execute_devtools_script, execute_event_handler, execute_event_handler_typed, execute_script,
    log_console, reset_js_context, DomHandle,
};
use crate::layout::{
    build_layout_tree, caret_index_at_x, find_box_by_id, hit_test_resize_handle,
    hit_test_text_char_scrolled, resolve_unit, ResizeEdge,
};
use crate::local_path::{self, Origin};
use crate::pipeline::{apply_scroll_to_bottom, tree_row_target_node};
use crate::render::{
    draw_hover_highlight_scrolled, draw_input_selection, draw_selected_highlight_scrolled,
    draw_tooltip, find_scroll_container, hit_test_cursor_from_layout_scrolled,
    hit_test_layout_box_scrolled, render_dom_into_pixmap, SelectionPoint, TextSelection,
};
use crate::resolver::{
    content_id_of, is_blog_target, is_builtin_address, is_chat_target, is_register_target,
    is_system_target, pwb_name_of, register_claim_of, resolve_address_with_context, room_of,
    search_query_of,
};
use crate::shell::{self, ChromeAction, Shell};
use crate::shortcuts::{self, Command};
use crate::theme::{self, Theme, ThemeStore};
use arboard::Clipboard;
use pwb_core::spec::Tag;
use pwb_node::blog::BlogService;
use pwb_node::chat::{ChatRoute, ChatService};
use pwb_node::domain::{DomainRegistry, DomainService};
use pwb_node::federation::DistributedSearch;
use pwb_node::host::ArtifactHost;
use pwb_node::identity::IdentityManager;
use pwb_node::privacy::PrivacyMode;
use pwb_node::room::RoomService;
use pwb_node::search::SearchEngine;
use pwb_node::system::{
    render_message_bundle, render_search_pending_bundle, render_search_results_bundle_with_status,
    NetworkSnapshot,
};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{CursorIcon, Window, WindowAttributes, WindowId};

/// The winit application state. `window`/`context`/`surface` are created lazily in
/// `resumed` (winit 0.30's `ApplicationHandler` API, which replaces the deprecated
/// `EventLoop::run` + `EventLoop::create_window`), and the interactive session state
/// (scroll, selection, drag-resize, cursor tracking, modifier shortcuts) lives here
/// so it persists between events.
pub struct BrowserApp {
    pub(super) window: Option<Rc<Window>>,
    pub(super) context: Option<softbuffer::Context<Rc<Window>>>,
    pub(super) surface: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    pub(super) dom_handle_render: DomHandle,
    pub(super) devtools_state: Arc<Mutex<DevToolsState>>,
    /// Result slot for native (macOS/Windows) menus. Linux paints its menu in
    /// the window, so there is no callback to route back through here.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub(super) menu_result: Arc<Mutex<Option<Action>>>,
    /// Long-lived system clipboard handle. Keeping it alive (instead of
    /// creating a `Clipboard` per operation and dropping it immediately) is
    /// what lets X11/Wayland clipboard managers read the contents on Linux.
    pub(super) clipboard: Option<Clipboard>,
    /// Open in-window context menu position and its rows (Linux): the menu is
    /// painted above the page and the next left click either selects an item
    /// or closes it.
    pub(super) inline_menu: Option<(SelectionPoint, Vec<Entry>, Option<usize>)>,
    /// URL of the link the open menu was invoked on, backing its link actions.
    pub(super) menu_link: Option<String>,
    /// True when the press that just closed the in-window menu must not turn
    /// into a page click on release.
    pub(super) swallow_click: bool,
    pub(super) devtools_root_id: Option<usize>,
    pub(super) devtools_mounted: bool,
    /// The compiled devtools bundle, kept so the panel can be re-mounted (and
    /// its script re-run) after a navigation creates a fresh JS context.
    pub(super) devtools_bundle: Option<pwb_core::wire::Bundle>,
    pub(super) dump_png_path: Option<String>,
    pub(super) scroll_y: f32,
    /// Per-element vertical scroll offsets for `overflow: scroll/auto` boxes,
    /// keyed by node id.
    pub(super) element_scrolls: std::collections::HashMap<usize, f32>,
    pub(super) selection: TextSelection,
    /// Text selected inside the focused `<input>`, stored as
    /// `(node_id, anchor, caret)` so Shift+arrows can extend in either
    /// direction. `None` when the focus has no selected range.
    pub(super) input_selection: Option<(usize, usize, usize)>,
    /// Active click-drag inside an `<input>`: `(node_id, anchor char)`.
    pub(super) input_drag: Option<(usize, usize)>,
    /// Previous press inside an input, for double/triple-click detection:
    /// `(time, node_id, x, y, click count)`.
    pub(super) last_input_click: Option<(std::time::Instant, usize, f32, f32, u8)>,
    pub(super) current_mouse_pos: SelectionPoint,
    /// The tooltip currently drawn on screen (the dwell-approved `title`), so
    /// `about_to_wait` can tell whether a fully-dwelled candidate still needs
    /// its first repaint.
    pub(super) last_tooltip: Option<String>,
    /// The `title` currently under the cursor (dwell candidate), independent of
    /// whether the tooltip has appeared yet.
    pub(super) hovered_title_candidate: Option<String>,
    /// When `hovered_title_candidate` first came under the cursor; the tooltip
    /// appears only once [`TOOLTIP_DELAY`] has elapsed.
    pub(super) tooltip_hover_since: Option<std::time::Instant>,
    pub(super) modifiers_state: winit::keyboard::ModifiersState,
    pub(super) resize_state: Option<ResizeDrag>,
    pub(super) pixmap: tiny_skia::Pixmap,
    /// The bundle bytes of the page currently installed. `Ctrl/Cmd+S` writes
    /// exactly what the network served rather than re-serializing the live DOM,
    /// so the download is a faithful copy of the page.
    pub(super) current_bundle: Vec<u8>,
    /// Resolver dependencies for in-place navigation swaps.
    pub(super) search: Arc<SearchEngine>,
    pub(super) host: Arc<ArtifactHost>,
    pub(super) registry: Arc<Mutex<DomainRegistry>>,
    pub(super) identity: Arc<IdentityManager>,
    /// Federated, DHT-sharded search service (shard routing + service receipts).
    pub(super) federation: Arc<DistributedSearch>,
    /// Domain-claim service backing `register.plain` and remote `.pwb` lookups.
    pub(super) domain: Arc<DomainService>,
    /// Direct E2EE chat service backing `chat.plain`: outbound sends are
    /// sealed for the peer (directly, or across an onion circuit when the
    /// browser runs in onion privacy mode), inbound messages land in
    /// per-peer transcripts.
    pub(super) chat: Arc<ChatService>,
    /// The chat version seen at the last render; a bump means a send echo, a
    /// recorded failure, or an inbound message — re-render `chat.plain`.
    pub(super) last_chat_version: u64,
    /// Public-room service backing `chat.plain?room=`: posts are signed as
    /// this identity and flooded to the network, membership is announced to
    /// peers, and history is fetched when a room is opened.
    pub(super) room: Arc<RoomService>,
    /// The room version seen at the last render; a bump means a post echo, a
    /// membership change, or an inbound post — re-render the room page.
    pub(super) last_room_version: u64,
    /// Global-feed service backing `blog.plain`: entries are signed as this
    /// identity and flooded to the network, and the feed is kept while the
    /// page is open.
    pub(super) blog: Arc<BlogService>,
    /// The feed version seen at the last render; a bump means a post echo, a
    /// reader announcement, or an inbound entry — re-render `blog.plain`.
    pub(super) last_blog_version: u64,
    /// Tokio runtime handle used to spawn background shard-query tasks.
    pub(super) runtime: tokio::runtime::Handle,
    /// In-flight async page load (federated search results or remote `.pwb`
    /// resolution): delivers the rendered page bytes once the background task
    /// completes (polled from `about_to_wait`).
    pub(super) pending_page: Option<std::sync::mpsc::Receiver<(String, Vec<u8>)>>,
    /// Tabs, per-tab history, and bookmarks. The fixed chrome at the top of
    /// every page is rebuilt from this state.
    pub(super) shell: Shell,
    /// Active theme (colors, layout, icons, sizes) used to build the chrome and
    /// as the fallback style for pages.
    pub(super) theme: Theme,
    /// Themes discovered on disk; polled so editing the active `.ptheme` file
    /// hot-reloads it.
    pub(super) theme_store: ThemeStore,
    pub(super) last_theme_check: std::time::Instant,
    /// Whether remote lookups use onion circuits or the direct transport.
    pub(super) privacy: PrivacyMode,
    /// How many entries of `dom_handle_render.page_errors` the error banner
    /// already shows, so a check only rebuilds it when a new failure lands.
    pub(super) shown_page_errors: usize,
    /// Who the page on screen speaks for when it names a path.
    pub(super) page_origin: Origin,
    /// Address-bar text as last edited by the user (not by a script).
    pub(super) typed_address: Option<String>,
    /// Developer mode (`--debug`). Off by default: page failures still go to
    /// stderr and the devtools console, but only debug mode draws the banner
    /// under the chrome bar.
    pub(super) debug_mode: bool,
}

/// How many top hits a federated search prefetches so "Visit Site" resolves
/// instantly from the local artifact store.
const SEARCH_PREFETCH: usize = 10;

/// Replace the character range `start..end` of a single-line value, returning
/// the new value and the caret after the inserted text. Control characters
/// (newlines, tabs) are dropped.
pub(super) fn replace_text_range(
    value: &str,
    start: usize,
    end: usize,
    text: &str,
) -> (String, usize) {
    let chars: Vec<char> = value.chars().collect();
    let a = start.min(chars.len());
    let b = end.min(chars.len());
    // Accept ranges given in either direction (selection anchors can sit after
    // the caret).
    let (start, end) = if a <= b { (a, b) } else { (b, a) };
    let inserted: Vec<char> = text.chars().filter(|ch| !ch.is_control()).collect();
    let mut out: Vec<char> = chars[..start].to_vec();
    out.extend_from_slice(&inserted);
    out.extend_from_slice(&chars[end..]);
    let caret = start + inserted.len();
    (out.into_iter().collect(), caret)
}

/// Delete the character range `start..end` of a single-line value, returning
/// the new value and the caret where the range was removed.
pub(super) fn delete_text_range(value: &str, start: usize, end: usize) -> (String, usize) {
    replace_text_range(value, start, end, "")
}

/// Map a horizontal position to a caret index inside an input, using the same
/// font size and padding the input renderer uses.
pub(super) fn input_caret_at_box(
    input: &crate::layout::LayoutBox,
    mx: f32,
    width: f32,
    height: f32,
) -> usize {
    let font_size = input
        .style
        .font_size
        .and_then(|uv| resolve_unit(uv, input.rect.width(), width, height))
        .unwrap_or(0.025 * height);
    let pad = input
        .style
        .padding
        .and_then(|uv| resolve_unit(uv, input.rect.width(), width, height))
        .unwrap_or(0.012 * height);
    caret_index_at_x(
        input.value.as_deref().unwrap_or(""),
        font_size,
        mx - (input.rect.left() + pad + 1.0),
    )
}

/// The character range of the word at `caret` (an insertion point between
/// characters). A run of punctuation or whitespace counts as its own word, so
/// double-clicking a separator selects that run rather than nothing.
pub(super) fn word_range_at(value: &str, caret: usize) -> (usize, usize) {
    let chars: Vec<char> = value.chars().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let class = |ch: char| {
        if word(ch) {
            0u8
        } else if ch.is_whitespace() {
            1
        } else {
            2
        }
    };
    // The caret sits between characters: at whitespace, prefer the word on the
    // left (a double-click just after a word should select that word).
    let mut index = caret.min(chars.len() - 1);
    if chars[index].is_whitespace() && index > 0 && word(chars[index - 1]) {
        index -= 1;
    }
    let kind = class(chars[index]);
    let mut start = index;
    while start > 0 && class(chars[start - 1]) == kind {
        start -= 1;
    }
    let mut end = index + 1;
    while end < chars.len() && class(chars[end]) == kind {
        end += 1;
    }
    (start, end)
}

impl BrowserApp {
    /// The focused input as `(node_id, value, caret)`, if one is focused.
    fn focused_input_state(&self) -> Option<(usize, String, usize)> {
        let (node_id, caret) = (*self.dom_handle_render.focused_input.borrow())?;
        let dom = self.dom_handle_render.dom.borrow();
        let node = crate::dom::find_node_by_id_ref(&dom.root, &node_id.to_string())?;
        let value = node.attributes.get("value").cloned().unwrap_or_default();
        let caret = caret.min(value.chars().count());
        Some((node_id, value, caret))
    }

    fn set_input_value(&mut self, node_id: usize, value: String, caret: usize) {
        let mut dom = self.dom_handle_render.dom.borrow_mut();
        if let Some(node) = find_node_by_id(&mut dom.root, &node_id.to_string()) {
            if value.is_empty() {
                node.attributes.remove("value");
            } else {
                node.attributes.insert("value".to_string(), value);
            }
        }
        drop(dom);
        *self.dom_handle_render.focused_input.borrow_mut() = Some((node_id, caret));
        if self.is_chrome_address(node_id) {
            self.typed_address = Some(self.input_value(node_id));
        }
    }

    /// Whether `node_id` is the browser's own address input, not a page element
    /// borrowing its id.
    fn is_chrome_address(&self, node_id: usize) -> bool {
        let dom = self.dom_handle_render.dom.borrow();
        shell::address_node_id(&dom.root) == Some(node_id)
    }

    /// Enter in the address bar. Only text the user edited carries the user's
    /// authority: a script can rewrite the field or imitate it.
    pub(super) fn submit_address(&mut self, node_id: usize) {
        let value = self.input_value(node_id);
        if value.trim().is_empty() {
            return;
        }
        let origin = if !self.is_chrome_address(node_id) {
            self.page_origin
        } else if self.typed_address.as_deref() == Some(value.as_str()) {
            Origin::User
        } else if value == self.shell.current_url() {
            Origin::ListPage
        } else {
            self.page_origin
        };
        self.go_from(&value, origin);
    }

    fn set_page_origin(&mut self, origin: Origin) {
        self.page_origin = origin;
        local_path::set_page_local_files(origin == Origin::LocalPage);
    }

    /// Apply [`local_path::admit`] for `origin`; a refusal shows an error page.
    fn admit_url(&mut self, url: &str, origin: Origin) -> Option<String> {
        let private = self.privacy == PrivacyMode::Gateway;
        let admitted = {
            let registry = self.registry.lock().unwrap();
            local_path::admit(url, origin, private, |name| {
                registry.resolve(name).is_some()
            })
        };
        if admitted.is_none() {
            let (title, message) = if private && origin == Origin::User {
                (
                    "local file blocked",
                    "Private mode does not open network or device paths, because the OS would bypass the proxy. Use an ordinary drive path, or a URL.",
                )
            } else {
                (
                    "local file blocked",
                    "This page cannot open files on your computer. Type the path into the address bar yourself.",
                )
            };
            self.show_error_page(title, message);
        }
        admitted
    }

    /// Some addresses act by being opened: `register.plain?claim=` spends
    /// credits and `settings.plain?theme=` changes the theme. Only the user
    /// and the browser's own pages may open those; a refusal shows an error
    /// page.
    fn admit_effects(&mut self, url: &str, origin: Origin) -> bool {
        let claims = is_register_target(url) && register_claim_of(url).is_some();
        let rethemes =
            url.starts_with("settings.plain?") && shell::settings_theme_of(url).is_some();
        if origin == Origin::User || origin.is_browser_page() || !(claims || rethemes) {
            return true;
        }
        self.show_error_page(
            "action blocked",
            "This page cannot spend your credits or change your settings. Type the address into the address bar yourself.",
        );
        false
    }

    /// Lazily open the system clipboard and keep it for the process lifetime.
    fn clipboard(&mut self) -> Option<&mut Clipboard> {
        if self.clipboard.is_none() {
            self.clipboard = Clipboard::new().ok();
        }
        self.clipboard.as_mut()
    }

    fn copy_text_to_clipboard(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let Some(clipboard) = self.clipboard() else {
            eprintln!("[Clipboard] Failed to access clipboard");
            return false;
        };
        match clipboard.set_text(text.to_string()) {
            Ok(()) => {
                println!(
                    "[Clipboard] Copied {} chars to system clipboard",
                    text.chars().count()
                );
                true
            }
            Err(e) => {
                eprintln!("[Clipboard] Failed to write clipboard: {}", e);
                false
            }
        }
    }

    fn clipboard_text(&mut self) -> Option<String> {
        let clipboard = self.clipboard()?;
        match clipboard.get_text() {
            Ok(text) => Some(text),
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(e) => {
                eprintln!("[Clipboard] Failed to read clipboard: {}", e);
                None
            }
        }
    }

    /// Normalized `(start, end)` of the text selected inside the focused
    /// input, if that range is still valid for the focused node.
    fn input_selection_range(&self) -> Option<(usize, usize)> {
        let (node_id, _) = (*self.dom_handle_render.focused_input.borrow())?;
        let (selected_node, anchor, caret) = self.input_selection?;
        if selected_node != node_id {
            return None;
        }
        let len = self.input_value(node_id).chars().count();
        let anchor = anchor.min(len);
        let caret = caret.min(len);
        (anchor != caret).then_some((anchor.min(caret), anchor.max(caret)))
    }

    /// Copy the focused input's selected text, or the selected page text.
    /// With no selection there is nothing to copy (Chrome behaves the same).
    fn copy_current_text(&mut self) -> bool {
        if let Some((start, end)) = self.input_selection_range() {
            let Some((_, value, _)) = self.focused_input_state() else {
                return false;
            };
            let text: String = value.chars().skip(start).take(end - start).collect();
            return self.copy_text_to_clipboard(&text);
        }
        let text = self.selection.selected_text_buffer.clone();
        self.copy_text_to_clipboard(&text)
    }

    /// Cut the focused input's selected text, or delete selected page text.
    fn cut_current_text(&mut self) -> bool {
        if let Some((start, end)) = self.input_selection_range() {
            let Some((node_id, value, _)) = self.focused_input_state() else {
                return false;
            };
            let text: String = value.chars().skip(start).take(end - start).collect();
            if !self.copy_text_to_clipboard(&text) {
                return false;
            }
            let (new_value, caret) = delete_text_range(&value, start, end);
            self.input_selection = None;
            self.set_input_value(node_id, new_value, caret);
            return true;
        }

        let (Some(sn), Some(sc), Some(en), Some(ec)) = (
            self.selection.start_node_id,
            self.selection.start_char_pos,
            self.selection.end_node_id,
            self.selection.end_char_pos,
        ) else {
            return false;
        };
        let text = {
            let dom = self.dom_handle_render.dom.borrow();
            compute_selected_text(&dom.root, sn, sc, en, ec)
        };
        if text.is_empty() || !self.copy_text_to_clipboard(&text) {
            return false;
        }
        {
            let mut dom = self.dom_handle_render.dom.borrow_mut();
            super::dom::delete_selected_text(&mut dom.root, sn, sc, en, ec);
        }
        self.selection = TextSelection::default();
        true
    }

    /// Paste clipboard text into the focused `<input>`, replacing the selected
    /// range when there is one.
    fn paste_into_focused_input(&mut self) -> bool {
        let Some((node_id, value, caret)) = self.focused_input_state() else {
            return false;
        };
        let Some(text) = self.clipboard_text() else {
            return false;
        };
        // `<input>` is single-line: flatten pasted newlines to spaces.
        let text = text.replace(['\r', '\n'], " ");
        let (start, end) = self
            .input_selection_range()
            .unwrap_or((caret.min(value.chars().count()), caret));
        let (new_value, new_caret) = replace_text_range(&value, start, end, &text);
        self.input_selection = None;
        self.set_input_value(node_id, new_value, new_caret);
        true
    }

    /// `Ctrl/Cmd+A`: select the focused input's whole value, else all page
    /// text (browser chrome and devtools excluded).
    fn select_all(&mut self) -> bool {
        if let Some((node_id, value, _)) = self.focused_input_state() {
            let len = value.chars().count();
            *self.dom_handle_render.focused_input.borrow_mut() = Some((node_id, len));
            self.input_selection = Some((node_id, 0, len));
            self.selection = TextSelection::default();
            return true;
        }

        let range = {
            let dom = self.dom_handle_render.dom.borrow();
            super::dom::select_all_page_range(&dom.root)
        };
        let Some((sn, sc, en, ec)) = range else {
            return false;
        };
        let text = {
            let dom = self.dom_handle_render.dom.borrow();
            compute_selected_text(&dom.root, sn, sc, en, ec)
        };
        self.selection = TextSelection {
            start_node_id: Some(sn),
            start_char_pos: Some(sc),
            end_node_id: Some(en),
            end_char_pos: Some(ec),
            is_selecting: false,
            selected_text_buffer: text,
        };
        true
    }

    /// Perform a context-menu action. Native menus record the choice while
    /// their nested event loop runs; the event loop applies it afterwards.
    pub(super) fn apply_menu_action(&mut self, action: Action) {
        let link = self.menu_link.clone();
        match action {
            Action::Copy => {
                self.copy_current_text();
            }
            Action::Cut => {
                self.cut_current_text();
            }
            Action::Paste => {
                self.paste_into_focused_input();
            }
            Action::SelectAll => {
                self.select_all();
            }
            Action::Inspect => self.open_inspector(),
            Action::OpenLinkNewTab => {
                let origin = self.page_origin;
                if let Some(href) = link
                    .and_then(|href| self.admit_url(&href, origin))
                    .filter(|href| self.admit_effects(href, origin))
                {
                    self.shell.new_tab(&href);
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&href);
                }
            }
            Action::CopyLinkAddress => {
                if let Some(href) = link {
                    self.copy_text_to_clipboard(&href);
                }
            }
        }
        self.menu_link = None;
    }

    /// Take the action recorded by a native menu, if any, and perform it.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn apply_pending_menu_action(&mut self) {
        let action = self.menu_result.lock().unwrap().take();
        if let Some(action) = action {
            self.apply_menu_action(action);
        } else {
            self.menu_link = None;
        }
    }

    /// Open devtools with element-pick mode on (context menu / `Ctrl+Shift+C`).
    fn open_inspector(&mut self) {
        let mut dev = self.devtools_state.lock().unwrap();
        dev.is_open = true;
        drop(dev);
        if let Some(root_id) = self.devtools_root_id {
            if let Ok(mut dom) = self.dom_handle_render.dom.try_borrow_mut() {
                if let Some(node) = find_node_by_id(&mut dom.root, &root_id.to_string()) {
                    node.attributes.remove("display");
                }
            }
        }
        self.dom_handle_render
            .inspect_mode
            .store(true, Ordering::Relaxed);
        println!("[ContextMenu] DevTools opened, pick mode on");
    }

    /// Hot-swap the DOM bundle for `url` within the same event loop: resolve
    /// the URL to a `.pwb` bundle, replace the DOM handle, re-run the page
    /// script, and re-mount devtools. Returns `true` on success.
    ///
    /// `register.plain` is handled by the domain service directly (render the
    /// live claim console, or apply a `?claim=…&cid=…` submission). A `.pwb`
    /// name that is not known locally returns `false` so the caller can fall
    /// back to [`BrowserApp::start_domain_resolve`].
    pub(super) fn navigate_to(&mut self, url: &str) -> bool {
        if is_register_target(url) {
            // A private node cannot claim: nothing is debited or recorded.
            let unavailable = (self.privacy == PrivacyMode::Gateway)
                .then_some("Claims are unavailable in private mode.");
            let bytes = match register_claim_of(url) {
                Some((domain, cid)) if unavailable.is_none() => {
                    self.domain.claim_and_render(&self.host, &domain, &cid)
                }
                _ => self.domain.render_view(&self.host, None, unavailable),
            };
            if let Err(error) = self.install_bundle(&bytes) {
                self.show_error_page("cannot open page", &error);
                return true;
            }
            self.set_page_origin(Origin::BuiltinPage);
            println!("[Browser] Navigated to {}", url);
            return true;
        }

        // An open room is a membership: join before resolving so the page
        // renders with its roster and transcript in one go. The join is
        // idempotent and announces at most once per session, so re-rendering
        // this page does not spam the network.
        if let Some(room) = room_of(url) {
            if let Err(error) = self.room.join(&room) {
                eprintln!("[Room] Cannot join {room}: {error}");
            }
        }

        // Opening the feed is a subscription: subscribe before resolving so
        // the page renders with its entries and the sync request goes out.
        if is_blog_target(url) {
            if let Err(error) = self.blog.subscribe() {
                eprintln!("[Blog] Cannot subscribe: {error}");
            }
        }

        let bytes: Vec<u8> = {
            let registry = self.registry.lock().unwrap();
            let peers = self.domain.peers();
            let network = NetworkSnapshot {
                listen_addr: self.domain.listen_addr(),
                discovery_addr: self.domain.discovery_addr(),
                public_addr: self.domain.public_addr(),
                peers: peers.clone(),
            };
            match resolve_address_with_context(
                url,
                &self.search,
                &self.host,
                &registry,
                &self.identity,
                self.domain.available_credits(),
                &peers,
                network,
                self.chat.snapshot(),
                self.room.snapshot(),
                self.blog.snapshot(),
            ) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("[Browser] Navigation failed to resolve '{}': {:?}", url, e);
                    return false;
                }
            }
        };

        // Publishing a visited page broadcasts the bundle and the browser's
        // identity. That is useful for direct mode but defeats anonymous
        // browsing, so onion mode only caches the page locally (the fetch path
        // already does that).
        if self.privacy == PrivacyMode::Direct && !is_system_target(url) {
            self.federation.index_and_publish(&bytes);
        }

        if let Err(error) = self.install_bundle(&bytes) {
            self.show_error_page("cannot open page", &error);
            return true;
        }
        if url.trim_start_matches("plain://").starts_with("file.pwb/") {
            self.set_page_origin(Origin::LocalPage);
        } else if is_builtin_address(url) {
            self.set_page_origin(Origin::BuiltinPage);
        }
        println!("[Browser] Navigated to {}", url);
        true
    }

    /// Adopt the command-line target as the initial tab URL and draw the
    /// shell around the already-resolved page. Called once by `main` after the
    /// app is built (the initial bundle is resolved before the window exists).
    pub fn set_initial_url(&mut self, url: &str) {
        // A chat page opened directly as the startup target joins its room
        // too: `navigate_to` joins on later visits, but the first page was
        // resolved before this call, so without this the composer would refuse
        // posts and history would never be fetched. A bare `chat.plain` uses
        // the default room, the same one the browser joins at start. The
        // version bump makes the next tick re-render with the joined room.
        let room = room_of(url)
            .or_else(|| is_chat_target(url).then(|| pwb_node::room::DEFAULT_ROOM.to_string()));
        if let Some(room) = room {
            if let Err(error) = self.room.join(&room) {
                eprintln!("[Room] Cannot join {room}: {error}");
            }
        }
        // A feed opened directly as the startup target is a subscription too:
        // `navigate_to` subscribes on later visits, but the first page was
        // resolved before this call, so without this the composer would refuse
        // posts and the sync request would never go out. The version bump
        // makes the next tick re-render with the subscribed feed.
        if is_blog_target(url) {
            if let Err(error) = self.blog.subscribe() {
                eprintln!("[Blog] Cannot subscribe: {error}");
            }
        }
        if url.starts_with("file.pwb/") {
            self.set_page_origin(Origin::LocalPage);
        } else if is_builtin_address(url) {
            self.set_page_origin(Origin::BuiltinPage);
        }
        if self.shell.tabs.is_empty() {
            self.shell.new_tab(url);
        } else {
            self.shell.navigate(url);
        }
        self.reveal_active_tab();
        self.refresh_chrome();
    }

    /// Rebuild the fixed chrome from the current shell state. Returns `false` when the DOM is
    /// borrowed by a running script, so callers can retry on the next tick.
    pub(super) fn refresh_chrome(&mut self) -> bool {
        self.sync_scale();
        let (width, height) = self.logical_window_size();
        // Preserve text typed into the address bar: a chrome rebuild (hover,
        // peer count, theme reload) must not wipe an in-progress URL.
        let focused = *self.dom_handle_render.focused_input.borrow();
        let editing_address = focused
            .filter(|(node_id, _)| self.is_chrome_address(*node_id))
            .map(|(node_id, caret)| (self.input_value(node_id), caret));
        if let Ok(mut dom) = self.dom_handle_render.dom.try_borrow_mut() {
            shell::install_chrome(&mut dom, &self.shell, &self.theme, width, height);
            if let Some((value, caret)) = editing_address {
                if let Some(id) = shell::address_node_id(&dom.root) {
                    if let Some(node) = find_node_by_id(&mut dom.root, &id.to_string()) {
                        if value.is_empty() {
                            node.attributes.remove("value");
                        } else {
                            node.attributes.insert("value".to_string(), value);
                        }
                    }
                    *self.dom_handle_render.focused_input.borrow_mut() = Some((id, caret));
                }
            }
            true
        } else {
            false
        }
    }

    /// Mount the "page JavaScript failed" banner when debug mode is on and
    /// page code has failed since the last check. Runs after navigation and on
    /// every idle tick. Outside debug mode the page-error log is left alone,
    /// so a normal session never shows the banner.
    pub(super) fn sync_error_banner(&mut self) {
        if !self.debug_mode {
            return;
        }
        let errors = self.dom_handle_render.page_errors();
        if errors.len() == self.shown_page_errors {
            return;
        }
        let (width, height) = self.logical_window_size();
        if let Ok(mut dom) = self.dom_handle_render.dom.try_borrow_mut() {
            shell::install_error_banner(&mut dom, &errors, &self.theme, width, height);
            self.shown_page_errors = errors.len();
            if let Some(w) = self.window.as_ref() {
                w.request_redraw();
            }
        }
    }

    /// Keep the active tab inside the visible tab window after it changes.
    fn reveal_active_tab(&mut self) {
        let (width, height) = self.logical_window_size();
        let count = shell::visible_tab_count(&self.shell, &self.theme, width as f32, height as f32);
        self.shell.reveal_active(count);
    }

    /// Apply `theme` to the running browser: install it as the layout/render
    /// fallback, rebuild the chrome, and persist the choice with the session.
    fn apply_theme(&mut self, theme: Theme) {
        println!("[Theme] Active theme: {} ({})", theme.name, theme.id);
        theme::set_active(theme.clone());
        self.theme = theme;
        self.shell.theme = self.theme.id.clone();
        self.shell.save();
        self.refresh_chrome();
    }

    /// Navigate to `url` and commit it to the active tab's history.
    pub(super) fn go(&mut self, url: &str) {
        self.go_from(url, Origin::User);
    }

    /// [`Self::go`] on behalf of `origin`, which limits access to local paths.
    fn go_from(&mut self, url: &str, origin: Origin) {
        let url = url.trim();
        if url.is_empty() {
            return;
        }
        // A bare word (or words) is a search, like a browser omnibox; a
        // dotted name, URI scheme, or path is treated as an address.
        let looks_like_address =
            url.contains('.') || url.contains(':') || url.contains(['/', '\\']);
        let canonical = if looks_like_address {
            url.to_string()
        } else {
            format!("search.plain?q={}", url)
        };
        let Some(canonical) = self.admit_url(&canonical, origin) else {
            return;
        };
        if !self.admit_effects(&canonical, origin) {
            return;
        }
        // A link to an image, PDF, or any file PlainWeb cannot render is a
        // download, not a navigation: save it and stay on the current page so
        // the download does not land in back/forward history.
        if let Some(download) = crate::downloads::download_target(&canonical) {
            self.save_download_target(download);
            return;
        }
        self.shell.navigate(&canonical);
        self.reveal_active_tab();
        self.refresh_chrome();
        self.load_url(&canonical);
    }

    /// Load a URL without touching history (back/forward/tab switches).
    pub(super) fn load_url(&mut self, url: &str) {
        match url {
            "bookmarks.plain" | "history.plain" => {
                let kind = if url == "history.plain" {
                    "history"
                } else {
                    "bookmarks"
                };
                let bytes = shell::list_page(&self.shell, &self.theme, kind);
                if let Err(error) = self.install_bundle(&bytes) {
                    self.show_error_page("cannot open page", &error);
                } else {
                    self.set_page_origin(Origin::ListPage);
                }
                return;
            }
            _ => {}
        }
        // Settings: `settings.plain` lists installed themes and
        // `settings.plain?theme=<id>` switches to one.
        if url == "settings.plain" || url.starts_with("settings.plain?") {
            if let Some(id) = shell::settings_theme_of(url) {
                // Only an installed theme: the id comes from a URL.
                if id != self.shell.theme
                    && self.theme_store.list().iter().any(|info| info.id == id)
                {
                    let theme = self.theme_store.load(&id);
                    self.apply_theme(theme);
                }
            }
            let bytes = shell::settings_page(
                &self.shell,
                &self.theme,
                &self.theme_store.list(),
                self.theme_store.dir(),
            );
            if let Err(error) = self.install_bundle(&bytes) {
                self.show_error_page("cannot open settings", &error);
            } else {
                self.set_page_origin(Origin::BuiltinPage);
            }
            return;
        }
        if let Some(query) = search_query_of(url) {
            self.start_federated_search(&query);
            return;
        }
        if self.navigate_to(url) {
            return;
        }
        if let Some(cid) = content_id_of(url) {
            self.start_content_fetch(cid);
            return;
        }
        if let Some(name) = pwb_name_of(url) {
            self.start_domain_resolve(&name);
            return;
        }
        let bytes = render_message_bundle(
            "cannot open page",
            &format!("PlainWeb could not resolve '{url}'."),
        )
        .serialize();
        if let Err(error) = self.install_bundle(&bytes) {
            eprintln!("[Browser] Could not render the fallback page: {error}");
        }
    }

    /// Apply a navigation requested by a page (a link click or
    /// `__pwb_navigate`). `scripted` is true only for the JavaScript path.
    ///
    /// SECURITY: a page script must not be able to spend credits. A
    /// `register.plain?claim=…` URL submitted by `__pwb_navigate` only renders
    /// a notice; the user has to open the console and submit the claim
    /// themselves. A native link click is a user gesture and still navigates.
    pub(super) fn handle_pending_navigation(&mut self, url: &str, scripted: bool) {
        if scripted && is_register_target(url) && register_claim_of(url).is_some() {
            self.show_error_page(
                "claim needs confirmation",
                "A page script cannot spend credits. Open register.plain from the address bar and submit the claim yourself.",
            );
            return;
        }
        // Downloading copies a local file into the downloads folder. That is a
        // user gesture, not something a page script may start on its own.
        // Checked on the path that would be opened, not the spelling: `..\x`,
        // `/x` and `plain://./x` all become `file.pwb/…`.
        let admitted = {
            let registry = self.registry.lock().unwrap();
            local_path::admit(
                url,
                self.page_origin,
                self.privacy == PrivacyMode::Gateway,
                |name| registry.resolve(name).is_some(),
            )
        };
        if scripted && admitted.is_some_and(|url| crate::downloads::is_download_target(&url)) {
            self.show_error_page(
                "download needs a click",
                "A page script cannot start a download. Click the link (or open the file from the address bar) yourself.",
            );
            return;
        }
        // Opening a room or the feed announces the user's identity to the
        // network, so another page's script cannot do it. A click can.
        if scripted
            && !self.page_origin.is_browser_page()
            && (room_of(url).is_some() || is_blog_target(url))
        {
            self.show_error_page(
                "joining needs a click",
                "A page script cannot join a room or the feed for you. Click a link or open it from the address bar yourself.",
            );
            return;
        }
        self.go_from(url, self.page_origin);
    }

    /// Perform what the page asked for through `__pwb_connect`,
    /// `__pwb_chat_send`, `__pwb_room_send` and `__pwb_blog_post`. Returns
    /// whether a chat, room, or blog action was taken.
    ///
    /// SECURITY: these dial and publish under the user's identity with no
    /// further confirmation, so only the browser's own pages get them.
    pub(super) fn run_page_actions(&mut self) -> (bool, bool, bool) {
        if !self.page_origin.is_browser_page() {
            let page = &self.dom_handle_render;
            let dropped = [
                page.pending_connect.borrow_mut().take().is_some(),
                page.pending_chat.borrow_mut().take().is_some(),
                page.pending_room.borrow_mut().take().is_some(),
                page.pending_blog.borrow_mut().take().is_some(),
            ];
            if dropped.contains(&true) {
                eprintln!("[Browser] Blocked a page that tried to act as you");
            }
            return (false, false, false);
        }

        // `nodes.plain` connect card action: dial the peer and render the
        // outcome. The dial probes with Ping/Pong before reporting success.
        let pending_connect = self.dom_handle_render.pending_connect.borrow_mut().take();
        if let Some(link) = pending_connect {
            let (tx, rx) = std::sync::mpsc::channel();
            self.pending_page = Some(rx);
            let domain = Arc::clone(&self.domain);
            let privacy = self.privacy;
            self.runtime.spawn(async move {
                if privacy == PrivacyMode::Gateway {
                    let bytes = render_message_bundle(
                        "connect unavailable",
                        "Connecting to a peer is unavailable in private mode: it would reveal your address.",
                    )
                    .serialize();
                    let _ = tx.send(("nodes.plain".to_string(), bytes));
                    return;
                }
                let bytes = match domain.dial_link(&link).await {
                    Ok(peer) => render_message_bundle(
                        "peer connected",
                        &format!(
                            "Connected to {} at {} after a Ping/Pong probe.",
                            peer.public_key, peer.address
                        ),
                    )
                    .serialize(),
                    Err(e) => render_message_bundle("connect failed", &e).serialize(),
                };
                let _ = tx.send(("nodes.plain".to_string(), bytes));
            });
        }

        // `chat.plain` composer action: hand the message to the chat
        // service, which seals it with the networking layer's E2EE flag and
        // records the outbound echo (or the failure). Then re-render the page
        // when the chat state changed — a send, a failure, or an inbound
        // message delivered while the page is on screen.
        let pending_chat = self.dom_handle_render.pending_chat.borrow_mut().take();
        let chat_refresh = pending_chat.is_some();
        if let Some((peer_hex, text)) = pending_chat {
            let parsed = hex::decode(peer_hex.trim()).ok().and_then(|bytes| {
                (bytes.len() == 32).then(|| {
                    let mut key = [0u8; 32];
                    key.copy_from_slice(&bytes);
                    pwb_core::crypto::PublicKey(key)
                })
            });
            match parsed {
                Some(peer) => {
                    // Chat follows the browser's privacy mode: onion mode
                    // routes through a circuit when one can be built (and
                    // records a visible note when it falls back), --direct
                    // stays on the direct transport.
                    let route = if self.privacy == PrivacyMode::Onion {
                        ChatRoute::Auto
                    } else {
                        ChatRoute::Direct
                    };
                    if let Err(error) = self.chat.send_via(&peer, &text, route) {
                        println!("[Chat] send failed: {error}");
                    }
                }
                None => {
                    println!("[Chat] ignoring send with a malformed peer key");
                }
            }
        }

        // `chat.plain?room=` composer action: sign the line as this identity
        // and flood it to every peer, which relays it on.
        let pending_room = self.dom_handle_render.pending_room.borrow_mut().take();
        let room_refresh = pending_room.is_some();
        if let Some((room, text)) = pending_room {
            if let Err(error) = self.room.post(&room, &text) {
                println!("[Room] post failed: {error}");
            }
        }

        // `blog.plain` composer action: sign the entry as this identity and
        // flood it to every peer, which relays it on.
        let pending_blog = self.dom_handle_render.pending_blog.borrow_mut().take();
        let blog_refresh = pending_blog.is_some();
        if let Some((title, text)) = pending_blog {
            if let Err(error) = self.blog.post(&title, &text) {
                println!("[Blog] post failed: {error}");
            }
        }

        (chat_refresh, room_refresh, blog_refresh)
    }

    /// Execute a chrome button click. Returns `false` for actions this shell
    /// does not implement.
    pub(super) fn handle_chrome_action(&mut self, action: ChromeAction) -> bool {
        match action {
            ChromeAction::Back => {
                if let Some(url) = self.shell.back() {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            ChromeAction::Forward => {
                if let Some(url) = self.shell.forward() {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            ChromeAction::Reload => {
                let url = self.shell.current_url().to_string();
                self.load_url(&url);
            }
            ChromeAction::NewTab => {
                self.shell.new_tab(shell::NEW_TAB_URL);
                self.reveal_active_tab();
                self.refresh_chrome();
                self.load_url(shell::NEW_TAB_URL);
            }
            ChromeAction::CloseTab(index) => {
                if let Some(url) = self.shell.close_tab(index) {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            ChromeAction::SelectTab(index) => {
                if let Some(url) = self.shell.select(index) {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            ChromeAction::ScrollTabs(delta) => {
                self.shell.scroll_tabs(delta);
                self.refresh_chrome();
            }
            ChromeAction::ToggleBookmark => {
                let bookmarked = self.shell.toggle_bookmark();
                refresh_devtools(&self.dom_handle_render, self.window_size());
                println!(
                    "[Shell] {} {}",
                    if bookmarked {
                        "Bookmarked"
                    } else {
                        "Removed bookmark for"
                    },
                    self.shell.current_url()
                );
                self.refresh_chrome();
            }
            ChromeAction::OpenBookmarks => self.go("bookmarks.plain"),
            ChromeAction::OpenHistory => self.go("history.plain"),
            ChromeAction::OpenNetwork => self.go("network.plain"),
            ChromeAction::OpenSettings => self.go("settings.plain"),
        }
        true
    }

    pub(super) fn window_size(&self) -> (u32, u32) {
        self.window
            .as_ref()
            .map(|window| {
                let size = window.inner_size();
                (size.width, size.height)
            })
            .unwrap_or((800, 600))
    }

    /// The window size in CSS pixels: what the theme metrics, the chrome tree,
    /// and devtools truncation are authored against. The surface and layout keep
    /// using physical pixels, so nothing loses resolution.
    pub(super) fn logical_window_size(&self) -> (u32, u32) {
        let (width, height) = self.window_size();
        crate::dpi::logical_size(width, height)
    }

    /// Save the current page as `<title>.pwb` plus a `<title>_files/` folder
    /// with its images (`Ctrl/Cmd+S`). Writes the bundle exactly as served.
    pub(super) fn save_current_page(&mut self) {
        if self.current_bundle.is_empty() {
            self.announce_download("Nothing to download yet");
            return;
        }
        let (title, assets) = {
            let dom = self.dom_handle_render.dom.borrow();
            (dom.title.clone(), image_sources(&dom.root))
        };
        let mut assets = assets;
        if self.page_origin != Origin::LocalPage {
            assets.retain(|src| src.starts_with("data:"));
        }
        let url = self.shell.current_url().to_string();
        match crate::downloads::save_page(&url, &title, &self.current_bundle, &assets) {
            Ok(saved) => {
                let images = match saved.assets.len() {
                    0 => String::new(),
                    1 => " + 1 image".to_string(),
                    count => format!(" + {count} images"),
                };
                self.announce_download(&format!(
                    "Saved {}{images} to {}",
                    saved
                        .bundle
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy(),
                    saved
                        .bundle
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("."))
                        .display()
                ));
            }
            Err(error) => self.announce_download(&format!("Download failed: {error}")),
        }
    }

    /// Save a file the browser cannot render (an image, a PDF, any unknown
    /// type) instead of navigating to it.
    pub(super) fn save_download_target(&mut self, download: crate::downloads::Download) {
        match crate::downloads::save(&download) {
            Ok(path) => self.announce_download(&format!(
                "Downloaded {} to {}",
                download.name,
                path.parent()
                    .unwrap_or_else(|| std::path::Path::new("."))
                    .display()
            )),
            Err(error) => {
                self.announce_download(&format!("Could not download {}: {error}", download.name))
            }
        }
    }

    /// Download feedback that does not navigate away from the page: a log line
    /// in the terminal and devtools console, plus a transient window title.
    fn announce_download(&self, message: &str) {
        println!("[Download] {message}");
        log_console(&self.dom_handle_render, message);
        if let Some(window) = self.window.as_ref() {
            window.set_title(&format!("PlainWeb Browser — {message}"));
        }
    }

    /// Adopt the display scale reported by the window/compositor (or the
    /// `PWB_SCALE` override). Called whenever the window is (re)configured, so
    /// a monitor change or a Wayland output-scale update re-lays out at the
    /// right size before the next frame.
    pub(super) fn sync_scale(&self) {
        let Some(window) = self.window.as_ref() else {
            return;
        };
        let factor = crate::dpi::env_scale().unwrap_or_else(|| window.scale_factor() as f32);
        crate::dpi::set_scale(factor);
    }

    /// Focus the address input (Ctrl/Cmd+L).
    fn focus_address(&mut self) -> bool {
        let node_id = {
            let dom = self.dom_handle_render.dom.borrow();
            shell::address_node_id(&dom.root)
        };
        let Some(node_id) = node_id else {
            return false;
        };
        let len = {
            let dom = self.dom_handle_render.dom.borrow();
            crate::dom::find_node_by_id_ref(&dom.root, &node_id.to_string())
                .and_then(|node| node.attributes.get("value").cloned())
                .unwrap_or_default()
                .chars()
                .count()
        };
        *self.dom_handle_render.focused_input.borrow_mut() = Some((node_id, len));
        // Like Chrome's omnibox: focusing the address bar selects the URL, so
        // typing replaces it and Paste/Copy operate on the whole value.
        self.input_selection = (len > 0).then_some((node_id, 0, len));
        true
    }

    /// The fixed end of an input selection while Shift extends it: the stored
    /// anchor when one exists, else the current caret.
    fn input_selection_anchor(&self, node_id: usize, caret: usize) -> usize {
        match self.input_selection {
            Some((selected, anchor, _)) if selected == node_id => anchor,
            _ => caret,
        }
    }

    /// Execute a resolved browser shortcut. Returns `true` when the key was
    /// consumed (the page and the focused input must not see it).
    fn run_command(&mut self, command: Command, window: &Window) -> bool {
        let input_focused = self.focused_input_state().is_some();
        match command {
            Command::Back | Command::Forward => {
                // On macOS Option+Left/Right moves by word inside a text field,
                // so leave the key to the input. Windows/Linux browsers still
                // navigate from a focused field.
                if input_focused && cfg!(target_os = "macos") {
                    return false;
                }
                let url = if command == Command::Back {
                    self.shell.back()
                } else {
                    self.shell.forward()
                };
                if let Some(url) = url {
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            Command::Reload => {
                let url = self.shell.current_url().to_string();
                self.load_url(&url);
            }
            Command::FocusAddress => {
                self.focus_address();
            }
            Command::NewTab => {
                self.shell.new_tab(shell::NEW_TAB_URL);
                self.reveal_active_tab();
                self.refresh_chrome();
                self.load_url(shell::NEW_TAB_URL);
            }
            Command::CloseTab => {
                if let Some(url) = self.shell.close_active() {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            Command::ReopenTab => {
                if let Some(url) = self.shell.reopen_closed() {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            Command::NextTab | Command::PrevTab => {
                let count = self.shell.tabs.len();
                if count > 1 {
                    let step = if command == Command::NextTab {
                        1
                    } else {
                        count - 1
                    };
                    let index = (self.shell.active + step) % count;
                    if let Some(url) = self.shell.select(index) {
                        self.reveal_active_tab();
                        self.refresh_chrome();
                        self.load_url(&url);
                    }
                }
            }
            Command::SelectTab(index) => {
                let index = if index == usize::MAX {
                    self.shell.tabs.len().saturating_sub(1)
                } else {
                    index
                };
                if let Some(url) = self.shell.select(index) {
                    self.reveal_active_tab();
                    self.refresh_chrome();
                    self.load_url(&url);
                }
            }
            Command::ToggleBookmark => {
                let bookmarked = self.shell.toggle_bookmark();
                println!(
                    "[Shell] {} {}",
                    if bookmarked {
                        "Bookmarked"
                    } else {
                        "Removed bookmark for"
                    },
                    self.shell.current_url()
                );
                self.refresh_chrome();
            }
            Command::SavePage => self.save_current_page(),
            Command::SelectAll => {
                self.select_all();
                let size = window.inner_size();
                refresh_devtools(&self.dom_handle_render, (size.width, size.height));
            }
            Command::Copy => {
                self.copy_current_text();
            }
            Command::Cut => {
                self.cut_current_text();
                let size = window.inner_size();
                refresh_devtools(&self.dom_handle_render, (size.width, size.height));
            }
            Command::Paste => {
                self.paste_into_focused_input();
                let size = window.inner_size();
                refresh_devtools(&self.dom_handle_render, (size.width, size.height));
            }
            Command::DevTools => self.toggle_devtools(),
            Command::Inspect => self.open_inspector(),
            Command::Home => self.go(shell::NEW_TAB_URL),
        }
        window.request_redraw();
        true
    }

    /// Toggle the devtools panel (F12, `Ctrl/Cmd+Shift+I/J`).
    fn toggle_devtools(&mut self) {
        let mut devtools = self.devtools_state.lock().unwrap();
        let mut will_open = !devtools.is_open;

        // When devtools are mounted as DOM, the DOM display attribute is the
        // source of truth (the close button may have hidden them).
        if let Some(root_id) = self.devtools_root_id {
            if let Ok(mut dom) = self.dom_handle_render.dom.try_borrow_mut() {
                if let Some(root) = find_node_by_id(&mut dom.root, &root_id.to_string()) {
                    let hidden = root
                        .attributes
                        .get("display")
                        .map(|d| d == "none")
                        .unwrap_or(false);
                    will_open = hidden;
                    if hidden {
                        root.attributes.remove("display");
                    } else {
                        root.attributes
                            .insert("display".to_string(), "none".to_string());
                    }
                }
                // Closing devtools also ends pick mode and deactivates the
                // Pick button.
                if !will_open {
                    self.dom_handle_render
                        .inspect_mode
                        .store(false, Ordering::Relaxed);
                    if let Some(btn) = find_node_by_id(&mut dom.root, "select-element") {
                        btn.attributes
                            .insert("background-color".to_string(), "#2d2d2d".to_string());
                        btn.attributes
                            .insert("color".to_string(), "#cccccc".to_string());
                    }
                }
            }
        }
        devtools.is_open = will_open;
        println!(
            "\n[DevTools] Keyboard shortcut triggered! DevTools {}",
            if will_open { "opened" } else { "closed" }
        );
        // When opening, the tree was never built while the panel was hidden
        // (`__pwb_refreshDevtools` no-ops on `display: none`), so rebuild it
        // now that it is visible.
        if will_open {
            let (width, height) = self.window_size();
            refresh_devtools(&self.dom_handle_render, (width, height));
        }
    }

    /// Read the value of an `<input>` node.
    fn input_value(&self, node_id: usize) -> String {
        let dom = self.dom_handle_render.dom.borrow();
        crate::dom::find_node_by_id_ref(&dom.root, &node_id.to_string())
            .and_then(|node| node.attributes.get("value").cloned())
            .unwrap_or_default()
    }

    /// Fetch a `content.pwb/<cid>` target from the swarm in the background.
    /// Search results render every hit, but only the first few are prefetched;
    /// clicking any other result must still load it on demand.
    pub(super) fn start_content_fetch(&mut self, cid: pwb_core::crypto::ContentId) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending_page = Some(rx);

        let federation = Arc::clone(&self.federation);
        let privacy = self.privacy;
        let cid_hex = cid.to_hex();
        println!(
            "[Content] Fetching {cid_hex} from peers ({})…",
            crate::profile::route_label(privacy)
        );
        self.runtime.spawn(async move {
            let bytes = match privacy {
                PrivacyMode::Onion => match federation.fetch_private(&cid).await {
                    Ok(bytes) => bytes,
                    Err(error) => render_message_bundle(
                        "content unavailable privately",
                        &format!(
                            "No onion circuit could fetch content {cid_hex}: {error}. Use --direct only if you accept revealing your address."
                        ),
                    )
                    .serialize(),
                },
                PrivacyMode::Direct | PrivacyMode::Gateway => match federation.fetch(&cid).await {
                    Some(bytes) => bytes,
                    None => render_message_bundle(
                        "content unavailable",
                        &format!("No peer served content {cid_hex}."),
                    )
                    .serialize(),
                },
            };
            let _ = tx.send((format!("content.pwb/{cid_hex}"), bytes));
        });
    }

    /// Resolve a `.pwb` name from the swarm in the background: ask the domain
    /// service for the name, fetch its content bundle from peers, and deliver
    /// the rendered page bytes over the pending channel. On failure a native
    /// status page explains why.
    pub(super) fn start_domain_resolve(&mut self, name: &str) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.pending_page = Some(rx);

        let service = Arc::clone(&self.domain);
        let federation = Arc::clone(&self.federation);
        let privacy = self.privacy;
        let name = name.to_string();
        println!(
            "[Domain] Asking the swarm for '{name}' ({})…",
            crate::profile::route_label(privacy)
        );
        self.runtime.spawn(async move {
            let (record, failure) = match privacy {
                PrivacyMode::Onion => match service.resolve_private(&name).await {
                    Ok(Some(record)) => (Some(record), None),
                    Ok(None) => (None, None),
                    Err(error) => (None, Some(error.to_string())),
                },
                PrivacyMode::Direct | PrivacyMode::Gateway => (service.resolve(&name).await, None),
            };
            let bytes = match record {
                Some(record) => {
                    let fetched = match privacy {
                        PrivacyMode::Onion => federation
                            .fetch_private(&record.target_content_id)
                            .await
                            .ok(),
                        PrivacyMode::Direct | PrivacyMode::Gateway => {
                            federation.fetch(&record.target_content_id).await
                        }
                    };
                    match fetched {
                        Some(bytes) => bytes,
                        None => render_message_bundle(
                            "content unavailable",
                            &format!(
                                "'{name}' resolved to {}, but no peer served its content{}.",
                                record.target_content_id.to_hex(),
                                if privacy == PrivacyMode::Onion {
                                    " through an onion circuit"
                                } else {
                                    ""
                                }
                            ),
                        )
                        .serialize(),
                    }
                }
                None => match failure {
                    Some(error) => render_message_bundle(
                        "private lookup failed",
                        &format!("No onion circuit could resolve '{name}': {error}."),
                    )
                    .serialize(),
                    None => render_message_bundle(
                        "domain not found",
                        &format!("No node on the swarm knows the domain '{name}'."),
                    )
                    .serialize(),
                },
            };
            let _ = tx.send((name, bytes));
        });
    }

    /// Install already-resolved `.pwb` bundle bytes as the live DOM: replace the
    /// DOM handle, set the storage path, re-run the page script, and update the
    /// window title. Returns the decode error when the artifact is malformed or
    /// its author signature is invalid, so the caller can render a readable page.
    pub(super) fn install_bundle(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.inline_menu = None;
        self.input_selection = None;
        self.selection = TextSelection::default();
        let bundle = pwb_core::wire::Bundle::deserialize(bytes).map_err(|e| {
            eprintln!("[Browser] Failed to deserialize bundle: {e}");
            e.to_string()
        })?;

        // A top-level navigation is a new page. Drop the previous page's
        // globals, handlers, timers, fetch callbacks, and detached nodes before
        // installing the new tree; node ids are reused across bundles, so
        // keeping them would let one page run code against the next page.
        self.dom_handle_render.reset_page_state();
        reset_js_context();
        // The previous page's failures are gone with its handlers, and so is
        // its banner: a fresh page starts without one.
        self.shown_page_errors = 0;
        // Untrusted until the caller knows the bytes came from a local file.
        self.set_page_origin(Origin::RemotePage);
        self.typed_address = None;

        // Keep the exact bytes so `Ctrl/Cmd+S` saves the page as served.
        self.current_bundle = bytes.to_vec();

        // Replace the DOM in place (the JS context shares this DomHandle, so
        // it will see the new tree on the next script call), then mount the
        // shell chrome as a fixed overlay above the page.
        let url = self.shell.current_url().to_string();
        self.shell.set_title(&url, &bundle.title);
        let mut new_dom = Dom::from_bundle(&bundle);
        // Theme page-PSS applies as fallbacks only (authored styles win), then
        // the chrome is mounted above the page.
        theme::apply_page_defaults(&mut new_dom.root, &self.theme);
        // Pages the browser ships itself (the `*.plain` system pages and the
        // builtin `webpages/`) are authored in the default palette; the theme
        // recolors them so the whole window follows it. Sites written by anyone
        // else keep exactly the colors they authored.
        theme::recolor_shipped_page(&mut new_dom.root, &self.theme.page, &url);
        let (width, height) = self.logical_window_size();
        shell::install_chrome(&mut new_dom, &self.shell, &self.theme, width, height);
        *self.dom_handle_render.dom.borrow_mut() = new_dom;

        // Re-mount devtools in the fresh context. The panel is browser chrome,
        // not page state: it keeps its open/closed setting across navigation.
        if let Some(devtools_bundle) = self.devtools_bundle.clone() {
            let open = self.devtools_state.lock().unwrap().is_open;
            self.devtools_root_id = mount_devtools(&self.dom_handle_render, &devtools_bundle, open);
            self.devtools_mounted = self.devtools_root_id.is_some();
        } else {
            self.devtools_root_id = None;
            self.devtools_mounted = false;
        }

        // Set localStorage path for the new bundle.
        {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            use std::hash::Hasher;
            hasher.write(bytes);
            let hash = hasher.finish();
            let dir = crate::profile::storage_dir();
            *self.dom_handle_render.web.storage_path.borrow_mut() =
                Some(dir.join(format!("{:016x}.json", hash)));
        }

        // Re-run the page script so handlers are registered for the new DOM.
        if let Some(script_bytes) = &bundle.script_payload {
            if let Ok(script_str) = std::str::from_utf8(script_bytes) {
                if let Err(e) = execute_script(&self.dom_handle_render, script_str) {
                    eprintln!("[Browser] Navigation script failed: {:?}", e);
                }
            }
        }
        // Surface a page script that threw while this page was installed.
        self.sync_error_banner();

        // Update window title.
        if let Some(w) = self.window.as_ref() {
            w.set_title(&format!(
                "PlainWeb Browser — {} — {}",
                self.dom_handle_render.dom.borrow().title,
                self.shell.connection_label()
            ));
        }
        Ok(())
    }

    /// Render a readable local error page. The page is a normal unsigned
    /// bundle, so it goes through the same install path (fresh JS context,
    /// chrome, devtools) instead of leaving the previous page on screen.
    pub(super) fn show_error_page(&mut self, title: &str, message: &str) {
        let bytes = render_message_bundle(title, message).serialize();
        if let Err(error) = self.install_bundle(&bytes) {
            eprintln!("[Browser] Could not render the error page: {error}");
        }
        // The error page is the browser's own, not the failed site's: it takes
        // the theme palette even though the tab still shows the site's URL.
        let mut dom = self.dom_handle_render.dom.borrow_mut();
        crate::theme::recolor_page(&mut dom.root, &self.theme.page);
    }

    /// Start a federated, swarm-wide search: show a transient "searching" page
    /// immediately, then spawn a background task that routes the query across
    /// the sharded index, prefetches the top hits into the local store, and
    /// sends the rendered results page back over a channel for
    /// [`BrowserApp::about_to_wait`] to install.
    pub(super) fn start_federated_search(&mut self, query: &str) {
        if self.window.is_some() {
            let pending = render_search_pending_bundle(query).serialize();
            if let Err(error) = self.install_bundle(&pending) {
                self.show_error_page("search unavailable", &error);
            }
        }

        let (tx, rx) = std::sync::mpsc::channel();
        self.pending_page = Some(rx);

        let federation = Arc::clone(&self.federation);
        let privacy = self.privacy;
        let query = query.to_string();
        println!(
            "[Search] Federated query across the swarm ({}): '{query}'",
            crate::profile::route_label(privacy)
        );
        self.runtime.spawn(async move {
            let bytes = match privacy {
                PrivacyMode::Onion => match federation.query_private_report(&query).await {
                    Ok(report) => {
                        let partial = report.partial();
                        let answered = report.shards_answered;
                        let expected = report.shards_expected;
                        let results = report.results;
                        println!(
                            "[Search] Merged {} result(s) through onion circuits ({answered}/{expected} shards answered).",
                            results.len()
                        );
                        render_search_results_bundle_with_status(&query, &results, partial)
                            .serialize()
                    }
                    Err(error) => render_message_bundle(
                        "private search unavailable",
                        &format!(
                            "Could not search anonymously: {error}. The browser will not fall back to direct traffic; join more peers or pass --direct to accept revealing your address."
                        ),
                    )
                    .serialize(),
                },
                PrivacyMode::Direct | PrivacyMode::Gateway => {
                    let report = federation.query_report(&query).await;
                    let partial = report.partial();
                    let answered = report.shards_answered;
                    let expected = report.shards_expected;
                    let results = report.results;
                    for result in results.iter().take(SEARCH_PREFETCH) {
                        let _ = federation.fetch(&result.content_id).await;
                    }
                    println!(
                        "[Search] Merged {} result(s) from the sharded index ({answered}/{expected} shards answered).",
                        results.len()
                    );
                    render_search_results_bundle_with_status(&query, &results, partial).serialize()
                }
            };
            let _ = tx.send((format!("search.plain?q={query}"), bytes));
        });
    }
}

impl ApplicationHandler for BrowserApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let window_title = format!(
            "PlainWeb Browser — {}",
            self.dom_handle_render.dom.borrow().title
        );
        let window_attrs = WindowAttributes::default()
            .with_title(window_title)
            .with_inner_size(winit::dpi::LogicalSize::new(900.0, 650.0))
            // The chrome bar is a fixed-height toolbar; below this width the
            // address field and its controls stop fitting on one row.
            .with_min_inner_size(winit::dpi::LogicalSize::new(760.0, 480.0));

        // NOTE: The softbuffer surface MUST be created once for the window's lifetime.
        // On macOS every `Surface::new` attaches a new `CALayer` sublayer to the window's
        // root layer, and softbuffer never removes it on drop — creating a surface per
        // event (or per frame) piles up layers that the WindowServer has to composite,
        // degrading the whole system the longer the app runs.
        let window = Rc::new(
            event_loop
                .create_window(window_attrs)
                .expect("failed to create window"),
        );
        let context =
            softbuffer::Context::new(window.clone()).expect("failed to create softbuffer context");
        let surface = softbuffer::Surface::new(&context, window.clone())
            .expect("failed to create softbuffer surface");

        self.window = Some(window);
        self.context = Some(context);
        self.surface = Some(surface);

        // Adopt the display scale before the first chrome/layout pass so a
        // HiDPI or fractional-scaled output is correct from the first frame.
        self.sync_scale();

        // The devtools tree was populated at mount time before any window existed
        // (the startup `__pwb_refreshDevtools()` call has no size, so leaf rows
        // used a tiny default truncation budget). Rebuild it now with the real
        // window dimensions so the tree fits its actual width.
        if self.devtools_mounted {
            if let Some(w) = self.window.as_ref() {
                let inner = w.inner_size();
                refresh_devtools(&self.dom_handle_render, (inner.width, inner.height));
            }
        }
    }

    /// Runs before the event loop sleeps: fire due JS timers and resolve
    /// completed async ops (fetch, WebSocket). If any ran, refresh the devtools
    /// tree (their handlers may have mutated the DOM) and redraw. Also wakes the
    /// loop at the next timer deadline instead of sleeping forever.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Theme auto-reload: poll (cheaply, a few times a second) whether the
        // active .ptheme file changed on disk and re-apply it in place.
        if self.last_theme_check.elapsed() >= std::time::Duration::from_millis(400) {
            self.last_theme_check = std::time::Instant::now();
            if let Some(updated) = self.theme_store.reload_if_changed(&self.shell.theme) {
                println!("[Theme] Reloaded {}", updated.name);
                self.apply_theme(updated);
                // A theme owns the page defaults, so the open page is rebuilt
                // with the new palette (sizes, colors) instead of staying on
                // the previous theme until the next navigation.
                let url = self.shell.current_url().to_string();
                self.load_url(&url);
                if let Some(w) = self.window.as_ref() {
                    w.request_redraw();
                }
            }
        }

        // Connection badge: the chrome is a static tree, so mirror the live
        // peer count into it (and the window title) when it changes. Waking
        // once a second keeps an idle window honest; later branches below can
        // shorten the wait for pending work.
        let peers = self.domain.peers().len();
        if peers != self.shell.peers {
            let previous = self.shell.peers;
            self.shell.peers = peers;
            if !self.refresh_chrome() {
                // A script holds the DOM right now; try again on the next tick.
                self.shell.peers = previous;
            } else if let Some(w) = self.window.as_ref() {
                w.set_title(&format!(
                    "PlainWeb Browser — {} — {}",
                    self.dom_handle_render.dom.borrow().title,
                    self.shell.connection_label()
                ));
                w.request_redraw();
            }
        }
        let mut fired = false;
        fired |= crate::js_runtime::pump_timers(&self.dom_handle_render);
        fired |= crate::js_runtime::poll_async_ops(&self.dom_handle_render);
        // Event handlers, timers, and fetch/WebSocket callbacks all report
        // failures through the same page-error log; this is the one place that
        // mirrors a new failure into the visible banner.
        self.sync_error_banner();
        if fired {
            if let Some(w) = self.window.as_ref() {
                let inner = w.inner_size();
                refresh_devtools(&self.dom_handle_render, (inner.width, inner.height));
                w.request_redraw();
            }
        }
        // Wake at least once a second so the connection badge follows the live
        // peer count even in an idle window; a sooner timer still wins.
        let badge_wake = std::time::Instant::now() + std::time::Duration::from_secs(1);
        event_loop.set_control_flow(ControlFlow::WaitUntil(
            crate::webapi::next_timer_deadline()
                .map_or(badge_wake, |deadline| deadline.min(badge_wake)),
        ));

        // In-place navigation swap: when a JS handler set pending_navigate on
        // the DomHandle, resolve the URL and swap the DOM bundle without
        // recreating the winit EventLoop (which cannot be recreated in the
        // same process).
        let pending_url = self.dom_handle_render.pending_navigate.borrow_mut().take();
        let scripted = self.dom_handle_render.scripted_navigate.replace(false);
        if let Some(url) = pending_url {
            self.handle_pending_navigation(&url, scripted);
            if let Some(w) = self.window.as_ref() {
                w.request_redraw();
            }
        }

        let (mut chat_refresh, mut room_refresh, mut blog_refresh) = self.run_page_actions();
        let chat_version = self.chat.version();
        if chat_version != self.last_chat_version {
            self.last_chat_version = chat_version;
            chat_refresh = true;
        }
        let room_version = self.room.version();
        if room_version != self.last_room_version {
            self.last_room_version = room_version;
            room_refresh = true;
        }
        let blog_version = self.blog.version();
        if blog_version != self.last_blog_version {
            self.last_blog_version = blog_version;
            blog_refresh = true;
        }

        let chat_page_refresh =
            (chat_refresh || room_refresh) && is_chat_target(self.shell.current_url());
        let blog_page_refresh = blog_refresh && is_blog_target(self.shell.current_url());
        if chat_page_refresh || blog_page_refresh {
            let url = self.shell.current_url().to_string();
            self.navigate_to(&url);
            if let Some(w) = self.window.as_ref() {
                w.request_redraw();
            }
        }

        // Poll an in-flight async page load (federated search results or a
        // remote `.pwb` resolution); install the page as soon as it completes.
        if let Some(receiver) = self.pending_page.as_ref() {
            match receiver.try_recv() {
                Ok((url, bytes)) => {
                    self.pending_page = None;
                    // The async load knows its final URL (search results,
                    // content id, or resolved `.pwb` name); commit it now so
                    // history and the address bar reflect what is on screen.
                    self.shell.navigate(&url);
                    if self.window.is_some() {
                        if let Err(error) = self.install_bundle(&bytes) {
                            self.show_error_page("page unavailable", &error);
                        }
                    } else {
                        self.refresh_chrome();
                    }
                    if let Some(w) = self.window.as_ref() {
                        w.request_redraw();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(
                        std::time::Instant::now() + std::time::Duration::from_millis(30),
                    ));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_page = None;
                }
            }
        }

        // Tooltip dwell: a still pointer produces no events, so wake the loop
        // at the dwell deadline (or immediately, once it has passed and the
        // tooltip still hasn't been drawn).
        if self.hovered_title_candidate.is_some()
            && self.last_tooltip != self.hovered_title_candidate
        {
            if let Some(since) = self.tooltip_hover_since {
                let deadline = since + TOOLTIP_DELAY;
                let now = std::time::Instant::now();
                if now < deadline {
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                } else if let Some(w) = self.window.as_ref() {
                    w.request_redraw();
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        event_loop.set_control_flow(ControlFlow::Wait);
        // Owned handle so actions that need `&mut self` can run while the
        // window is in use (Rc clone is cheap).
        let Some(window) = self.window.clone() else {
            return;
        };
        if window_id != window.id() {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } if key_event.state == ElementState::Pressed => {
                // The in-window menu is modal: arrows move its highlight,
                // Enter runs the selected row, Escape closes it, and nothing
                // else reaches the page. (This must live in the first keyboard
                // arm; later arms for pressed keys are unreachable.)
                if self.inline_menu.is_some() {
                    use winit::keyboard::{Key, NamedKey};
                    let mut close = false;
                    let mut chosen = None;
                    if let Some((_, entries, selected)) = &mut self.inline_menu {
                        match &key_event.logical_key {
                            Key::Named(NamedKey::Escape) => close = true,
                            Key::Named(NamedKey::ArrowDown) => {
                                *selected = context_menu::inline::step(entries, *selected, true);
                            }
                            Key::Named(NamedKey::ArrowUp) => {
                                *selected = context_menu::inline::step(entries, *selected, false);
                            }
                            Key::Named(NamedKey::Enter) => {
                                chosen = context_menu::inline::selected_action(entries, *selected);
                                close = chosen.is_some();
                            }
                            _ => {}
                        }
                    }
                    if close {
                        self.inline_menu = None;
                    }
                    if let Some(action) = chosen {
                        self.apply_menu_action(action);
                        let size = window.inner_size();
                        refresh_devtools(&self.dom_handle_render, (size.width, size.height));
                    }
                    window.request_redraw();
                    return;
                }

                // Browser shortcuts, resolved by one cross-platform table
                // (Ctrl on Linux/Windows, Cmd on macOS, either accepted on
                // both). This runs before page input so a focused input cannot
                // swallow Ctrl/Cmd+L, A, T, W, …
                if let Some(command) = shortcuts::command(
                    key_event.physical_key,
                    &key_event.logical_key,
                    self.modifiers_state,
                ) {
                    if self.run_command(command, &window) {
                        return;
                    }
                }

                // Typing/editing in a focused `<input>`. Modifier combos are
                // browser shortcuts; Shift extends the text selection, and
                // typing/Backspace/Delete replace or delete it.
                // Alt is allowed here: it carries Option-key characters on
                // macOS, and Alt+Left/Right that were not consumed as history
                // navigation move the input caret.
                if !self.modifiers_state.control_key() && !self.modifiers_state.super_key() {
                    let focused = *self.dom_handle_render.focused_input.borrow();
                    if let Some((node_id, caret)) = focused {
                        let shift = self.modifiers_state.shift_key();
                        let value = self.input_value(node_id);
                        let value_len = value.chars().count();
                        let mut caret = caret.min(value_len);
                        let selection = self.input_selection_range();
                        let mut submit = false;
                        let mut blur = false;
                        let mut consumed = false;
                        // `Some((start, end, text))`: replace that range.
                        let mut edit: Option<(usize, usize, String)> = None;
                        // Shift+movement extends from the existing anchor.
                        let mut extend: Option<(usize, usize)> = None;
                        match &key_event.logical_key {
                            winit::keyboard::Key::Character(c) if !c.is_empty() => {
                                let text: String =
                                    c.chars().filter(|ch| !ch.is_control()).collect();
                                if !text.is_empty() {
                                    let (start, end) = selection.unwrap_or((caret, caret));
                                    edit = Some((start, end, text));
                                }
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Space) => {
                                let (start, end) = selection.unwrap_or((caret, caret));
                                edit = Some((start, end, " ".to_string()));
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Backspace) => {
                                if let Some((start, end)) = selection {
                                    edit = Some((start, end, String::new()));
                                } else if caret > 0 {
                                    edit = Some((caret - 1, caret, String::new()));
                                }
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Delete) => {
                                if let Some((start, end)) = selection {
                                    edit = Some((start, end, String::new()));
                                } else if caret < value_len {
                                    edit = Some((caret, caret + 1, String::new()));
                                }
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowLeft) => {
                                let next = caret.saturating_sub(1);
                                if shift {
                                    let anchor = self.input_selection_anchor(node_id, caret);
                                    extend = Some((anchor, next));
                                }
                                caret = next;
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowRight) => {
                                let next = (caret + 1).min(value_len);
                                if shift {
                                    let anchor = self.input_selection_anchor(node_id, caret);
                                    extend = Some((anchor, next));
                                }
                                caret = next;
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Home) => {
                                if shift {
                                    let anchor = self.input_selection_anchor(node_id, caret);
                                    extend = Some((anchor, 0));
                                }
                                caret = 0;
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::End) => {
                                if shift {
                                    let anchor = self.input_selection_anchor(node_id, caret);
                                    extend = Some((anchor, value_len));
                                }
                                caret = value_len;
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Enter) => {
                                submit = true;
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowUp) => {
                                let handlers = self
                                    .dom_handle_render
                                    .event_registry
                                    .get_handlers(node_id, "arrowup");
                                for handler in &handlers {
                                    if let Err(e) = execute_event_handler_typed(
                                        &self.dom_handle_render,
                                        node_id,
                                        handler,
                                        Some("arrowup"),
                                    ) {
                                        eprintln!("[EventHandler Error] {}", e);
                                    }
                                }
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::ArrowDown) => {
                                let handlers = self
                                    .dom_handle_render
                                    .event_registry
                                    .get_handlers(node_id, "arrowdown");
                                for handler in &handlers {
                                    if let Err(e) = execute_event_handler_typed(
                                        &self.dom_handle_render,
                                        node_id,
                                        handler,
                                        Some("arrowdown"),
                                    ) {
                                        eprintln!("[EventHandler Error] {}", e);
                                    }
                                }
                                consumed = true;
                            }
                            winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape) => {
                                blur = true;
                                consumed = true;
                            }
                            _ => {}
                        }

                        if !shift {
                            self.input_selection = None;
                        }
                        if let Some((anchor, focus)) = extend {
                            self.input_selection =
                                (anchor != focus).then_some((node_id, anchor, focus));
                        }
                        if let Some((start, end, text)) = edit {
                            let (new_value, new_caret) =
                                replace_text_range(&value, start, end, &text);
                            self.input_selection = None;
                            self.set_input_value(node_id, new_value, new_caret);
                            caret = new_caret;
                            consumed = true;
                        }

                        if submit {
                            // The address bar is shell chrome, not a page
                            // form: Enter navigates instead of dispatching a
                            // page "enter" handler.
                            self.input_selection = None;
                            if self.is_chrome_address(node_id) {
                                *self.dom_handle_render.focused_input.borrow_mut() = None;
                                self.submit_address(node_id);
                                window.request_redraw();
                                return;
                            }
                            let handlers = self
                                .dom_handle_render
                                .event_registry
                                .get_handlers(node_id, "enter");
                            for handler in &handlers {
                                if let Err(e) = execute_event_handler_typed(
                                    &self.dom_handle_render,
                                    node_id,
                                    handler,
                                    Some("enter"),
                                ) {
                                    eprintln!("[EventHandler Error] {}", e);
                                }
                            }
                            *self.dom_handle_render.focused_input.borrow_mut() = None;
                        } else if blur {
                            self.input_selection = None;
                            *self.dom_handle_render.focused_input.borrow_mut() = None;
                        } else if consumed {
                            *self.dom_handle_render.focused_input.borrow_mut() =
                                Some((node_id, caret));
                        }

                        // If an "enter" handler requested navigation (via
                        // `__pwb_navigate`), request redraw so `about_to_wait`
                        // hot-swaps the DOM without recreating the EventLoop.
                        if self.dom_handle_render.pending_navigate.borrow().is_some() {
                            window.request_redraw();
                            return;
                        }

                        if consumed {
                            let size = window.inner_size();
                            refresh_devtools(&self.dom_handle_render, (size.width, size.height));
                            window.request_redraw();
                        }
                    }
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers_state = mods.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let mx = position.x as f32;
                let my = position.y as f32;
                self.current_mouse_pos = SelectionPoint { x: mx, y: my };

                // The in-window context menu paints a hover highlight under the
                // pointer, so every move over it needs a repaint. Page hover
                // state (tooltips, cursors, inspect tint) stays frozen while
                // the menu owns the pointer.
                if let Some((_, _, selected)) = &mut self.inline_menu {
                    // Moving the pointer returns the highlight to the row
                    // under it, taking over from keyboard selection.
                    *selected = None;
                    window.set_cursor(CursorIcon::Default);
                    window.request_redraw();
                    return;
                }

                // Only the layout tree is needed for hit-testing; rasterizing the whole
                // frame on every mouse move is a large waste of CPU/GPU. One tree build
                // serves the resize drag, selection update, and cursor icon.
                let size = window.inner_size();
                let layout_root = {
                    let dom = self.dom_handle_render.dom.borrow();
                    build_layout_tree(&dom, size.width.max(1), size.height.max(1), self.scroll_y)
                };

                // Dragging inside an input extends its text selection. The
                // caret follows the pointer even outside the field, clamping
                // at either end of the value.
                if let Some((drag_node, anchor)) = self.input_drag {
                    if let Some(input_box) = find_box_by_id(&layout_root, drag_node) {
                        let caret = input_caret_at_box(
                            input_box,
                            mx,
                            size.width as f32,
                            size.height as f32,
                        );
                        *self.dom_handle_render.focused_input.borrow_mut() =
                            Some((drag_node, caret));
                        self.input_selection =
                            (anchor != caret).then_some((drag_node, anchor, caret));
                        window.request_redraw();
                    }
                }

                // Chrome hover state: tabs show their ×, and controls get a
                // hover background. Rebuild only when the hovered control
                // changes (ids are stable across rebuilds).
                let hovered = {
                    let dom = self.dom_handle_render.dom.borrow();
                    hit_test_layout_box_scrolled(&layout_root, mx, my, &self.element_scrolls)
                        .and_then(|hit| shell::chrome_hover_suffix(&dom.root, hit.node_id))
                };
                if hovered != self.shell.chrome_hover {
                    self.shell.chrome_hover = hovered;
                    if self.refresh_chrome() {
                        window.request_redraw();
                    }
                }

                if let Some(drag) = &mut self.resize_state {
                    // Drag-resize: update the element's width/height attributes from the
                    // mouse delta; layout (and the redraw) follows. The attribute stores
                    // CSS px — an exact device pixel, so no scale compensation is needed.
                    let (new_w, new_h) = resize_new_dimensions(
                        drag.edge,
                        drag.start_w,
                        drag.start_h,
                        drag.start_mx,
                        drag.start_my,
                        mx,
                        my,
                        drag.min_w,
                        drag.max_w,
                    );
                    let mut dom_mut = self.dom_handle_render.dom.borrow_mut();
                    if let Some(node) =
                        find_node_by_id(&mut dom_mut.root, &drag.node_id.to_string())
                    {
                        // px is an exact device pixel, so the attribute stores the
                        // measured physical size directly.
                        if new_w != drag.start_w {
                            node.attributes
                                .insert("width".to_string(), format!("{}px", new_w.round()));
                        }
                        if new_h != drag.start_h {
                            node.attributes
                                .insert("height".to_string(), format!("{}px", new_h.round()));
                        }
                    }
                    drop(dom_mut);
                    // The drag changed width/height attributes: reflect them in
                    // the devtools tree + styles panel.
                    refresh_devtools(&self.dom_handle_render, (size.width, size.height));
                    window.request_redraw();
                    window.set_cursor(drag.cursor());
                } else {
                    if self.selection.is_selecting {
                        // Dragging moves the selection's end boundary to the text under the cursor.
                        if let Some((node_id, char_idx)) = hit_test_text_char_scrolled(
                            &layout_root,
                            mx,
                            my,
                            size.width as f32,
                            size.height as f32,
                            &self.element_scrolls,
                        ) {
                            self.selection.end_node_id = Some(node_id);
                            self.selection.end_char_pos = Some(char_idx);
                        }
                        window.request_redraw();
                    }

                    // Resize handles take cursor priority over the element's own cursor.
                    if let Some((_, edge)) = hit_test_resize_handle(&layout_root, mx, my) {
                        window.set_cursor(match edge {
                            ResizeEdge::Left | ResizeEdge::Right => CursorIcon::EwResize,
                            ResizeEdge::Top | ResizeEdge::Bottom => CursorIcon::NsResize,
                        });
                    } else {
                        let hover_cursor = hit_test_cursor_from_layout_scrolled(
                            &layout_root,
                            mx,
                            my,
                            &self.element_scrolls,
                        );
                        window.set_cursor(hover_cursor);
                    }

                    // Pick mode: repaint on every move so the outline + tint
                    // tracks the element under the cursor live (the highlight is
                    // drawn in RedrawRequested when inspect_mode is set).
                    if self.dom_handle_render.inspect_mode.load(Ordering::Relaxed) {
                        window.request_redraw();
                    }

                    // Tooltip dwell tracking: when the hovered `title` changes,
                    // restart the dwell timer and repaint immediately so the old
                    // tooltip disappears; a redraw to *show* the new one is
                    // scheduled by `about_to_wait` once `TOOLTIP_DELAY` passes.
                    let dom_snapshot = self.dom_handle_render.dom.borrow();
                    let tt =
                        hovered_title(&dom_snapshot, &layout_root, mx, my, &self.element_scrolls);
                    drop(dom_snapshot);
                    if tt != self.hovered_title_candidate {
                        self.hovered_title_candidate = tt;
                        self.tooltip_hover_since = self
                            .hovered_title_candidate
                            .as_ref()
                            .map(|_| std::time::Instant::now());
                        window.request_redraw();
                    } else if self.hovered_title_candidate.is_some()
                        && self.last_tooltip != self.hovered_title_candidate
                    {
                        // Same candidate, tooltip not yet shown: wake the loop at
                        // the dwell deadline (a still pointer produces no events).
                        if let Some(since) = self.tooltip_hover_since {
                            event_loop
                                .set_control_flow(ControlFlow::WaitUntil(since + TOOLTIP_DELAY));
                        }
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Back,
                ..
            } => {
                // Mouse side buttons walk the active tab's history, like
                // Alt+Left / Alt+Right. Only the press acts, so the matching
                // release is ignored.
                self.handle_chrome_action(ChromeAction::Back);
                window.request_redraw();
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Forward,
                ..
            } => {
                self.handle_chrome_action(ChromeAction::Forward);
                window.request_redraw();
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                let size = window.inner_size();
                let width = size.width.max(1);
                let height = size.height.max(1);

                match state {
                    ElementState::Pressed => {
                        let mx = self.current_mouse_pos.x;
                        let my = self.current_mouse_pos.y;

                        // In-window context menu: a click selects an item or
                        // dismisses the menu, and never reaches the page.
                        if let Some((pos, entries, _)) = self.inline_menu.take() {
                            self.swallow_click = true;
                            let rect = context_menu::inline::menu_rect(
                                pos.x,
                                pos.y,
                                width as f32,
                                height as f32,
                                &entries,
                            );
                            if let Some(action) = context_menu::inline::hit(rect, mx, my, &entries)
                            {
                                self.apply_menu_action(action);
                                let size = window.inner_size();
                                refresh_devtools(
                                    &self.dom_handle_render,
                                    (size.width, size.height),
                                );
                            }
                            window.request_redraw();
                            return;
                        }

                        let layout_root = {
                            let dom = self.dom_handle_render.dom.borrow();
                            build_layout_tree(&dom, width, height, self.scroll_y)
                        };

                        // 1. Grab a resize handle first (highest priority).
                        if let Some((node_id, edge)) = hit_test_resize_handle(&layout_root, mx, my)
                        {
                            self.last_input_click = None;
                            self.input_drag = None;
                            if let Some(b) = find_box_by_id(&layout_root, node_id) {
                                let (min_w, max_w) = resize_bounds(
                                    &self.dom_handle_render,
                                    node_id,
                                    edge,
                                    width as f32,
                                    height as f32,
                                );
                                self.resize_state = Some(ResizeDrag {
                                    node_id,
                                    edge,
                                    start_w: b.rect.width(),
                                    start_h: b.rect.height(),
                                    start_mx: mx,
                                    start_my: my,
                                    min_w,
                                    max_w,
                                });
                                println!("[Resize] Grabbed {:?} edge of node {} (min {:.0}px, max {:.0}px)", edge, node_id, min_w, max_w);
                            }
                        } else if let Some(input_box) = hit_test_layout_box_scrolled(
                            &layout_root,
                            mx,
                            my,
                            &self.element_scrolls,
                        )
                        .filter(|b| b.tag == Tag::Input)
                        {
                            // 2. Clicking an `<input>` focuses it: the first
                            //    click places the caret, a double-click selects
                            //    the word, a triple-click selects everything.
                            //    A press also starts a drag selection.
                            let value = input_box.value.as_deref().unwrap_or("");
                            let value_len = value.chars().count();
                            let click_caret =
                                input_caret_at_box(input_box, mx, width as f32, height as f32);
                            let now = std::time::Instant::now();
                            let count = match self.last_input_click {
                                Some((at, node, x, y, count))
                                    if node == input_box.node_id
                                        && now.duration_since(at)
                                            <= std::time::Duration::from_millis(450)
                                        && (mx - x).abs() <= 6.0
                                        && (my - y).abs() <= 6.0 =>
                                {
                                    (count + 1).min(3)
                                }
                                _ => 1,
                            };
                            self.last_input_click = Some((now, input_box.node_id, mx, my, count));
                            // The unfocused address bar shows a shortened URL;
                            // a single click expands to the full one with the
                            // caret at the end (select-all-like), so the caret
                            // index never points into the wrong string.
                            let is_address = self.is_chrome_address(input_box.node_id);
                            let (anchor, caret, selected) = match count {
                                2 => {
                                    let (start, end) = word_range_at(value, click_caret);
                                    (start, end, Some((start, end)))
                                }
                                3 => (0, value_len, Some((0, value_len))),
                                _ if is_address => (value_len, value_len, None),
                                _ => (click_caret, click_caret, None),
                            };
                            *self.dom_handle_render.focused_input.borrow_mut() =
                                Some((input_box.node_id, caret));
                            self.input_selection =
                                selected.map(|(start, end)| (input_box.node_id, start, end));
                            self.input_drag = Some((input_box.node_id, anchor));
                            self.selection = TextSelection::default();
                            println!(
                                "[Input] Focused node {} at caret {} (click {})",
                                input_box.node_id, caret, count
                            );
                        } else {
                            // 2b. Clicking anywhere else blurs the focused input and
                            //     anchors a text selection at the character under the
                            //     cursor (layout only — frame rasterized on redraw).
                            *self.dom_handle_render.focused_input.borrow_mut() = None;
                            self.input_selection = None;
                            self.input_drag = None;
                            self.last_input_click = None;
                            // Chrome text (a tab label, the peer count) is UI, not
                            // page content: clicking it must not start a text
                            // selection or the click reads as a drag.
                            let over_chrome = {
                                let dom = self.dom_handle_render.dom.borrow();
                                hit_test_layout_box_scrolled(
                                    &layout_root,
                                    mx,
                                    my,
                                    &self.element_scrolls,
                                )
                                .and_then(|target| {
                                    shell::chrome_hover_suffix(&dom.root, target.node_id)
                                })
                                .is_some()
                            };
                            if over_chrome {
                                self.selection = TextSelection::default();
                                window.request_redraw();
                                return;
                            }
                            let hit = hit_test_text_char_scrolled(
                                &layout_root,
                                mx,
                                my,
                                width as f32,
                                height as f32,
                                &self.element_scrolls,
                            );
                            match hit {
                                Some((node_id, char_idx)) => {
                                    if self.modifiers_state.shift_key() {
                                        // Shift+click extends: move only the end boundary.
                                        self.selection.end_node_id = Some(node_id);
                                        self.selection.end_char_pos = Some(char_idx);
                                    } else {
                                        self.selection.start_node_id = Some(node_id);
                                        self.selection.start_char_pos = Some(char_idx);
                                        self.selection.end_node_id = Some(node_id);
                                        self.selection.end_char_pos = Some(char_idx);
                                    }
                                    self.selection.is_selecting = true;
                                }
                                None => {
                                    // Clicking non-text (buttons, views) clears the selection.
                                    self.selection = TextSelection::default();
                                }
                            }
                        }
                        window.request_redraw();
                    }
                    ElementState::Released => {
                        // The press that closed the context menu must not also
                        // activate the page element underneath it.
                        if std::mem::take(&mut self.swallow_click) {
                            return;
                        }
                        // A drag-resize ends here without dispatching a click.
                        if self.resize_state.take().is_some() {
                            println!("[Resize] Released resize handle");
                            window.request_redraw();
                            return;
                        }

                        self.selection.is_selecting = false;
                        let dragged_input = self.input_drag.take().is_some();
                        // A selection drag inside an input must not also click
                        // whatever the pointer ended over (e.g. a link).
                        if dragged_input && self.input_selection_range().is_some() {
                            window.request_redraw();
                            return;
                        }

                        // Finalize the copied-text buffer from the finalized range.
                        if let (Some(sn), Some(sc)) =
                            (self.selection.start_node_id, self.selection.start_char_pos)
                        {
                            if let (Some(en), Some(ec)) =
                                (self.selection.end_node_id, self.selection.end_char_pos)
                            {
                                if sn != en || sc != ec {
                                    let dom = self.dom_handle_render.dom.borrow();
                                    self.selection.selected_text_buffer =
                                        compute_selected_text(&dom.root, sn, sc, en, ec);
                                }
                            }
                        }
                        // Layout only — the full frame is rasterized by RedrawRequested.
                        let size = window.inner_size();
                        let layout_root = {
                            let dom = self.dom_handle_render.dom.borrow();
                            build_layout_tree(
                                &dom,
                                size.width.max(1),
                                size.height.max(1),
                                self.scroll_y,
                            )
                        };

                        if let Some(target_box) = hit_test_layout_box_scrolled(
                            &layout_root,
                            self.current_mouse_pos.x,
                            self.current_mouse_pos.y,
                            &self.element_scrolls,
                        ) {
                            let el_id = target_box
                                .element_id
                                .clone()
                                .unwrap_or_else(|| format!("node_{}", target_box.node_id));
                            let node_id = target_box.node_id;

                            // Shell chrome is above the page: a click on a tab,
                            // nav button, or bookmark toggle is handled here and
                            // never reaches the page's link/JS handlers.
                            let chrome = {
                                let dom = self.dom_handle_render.dom.borrow();
                                shell::chrome_action(&dom.root, node_id)
                            };
                            if let Some(action) = chrome {
                                self.handle_chrome_action(action);
                                window.request_redraw();
                                return;
                            }

                            // Clicking a devtools Elements tree row selects the element it
                            // represents — same preview (outline + tint) as pick mode — and
                            // the click is consumed (devtools internals must not fire page
                            // handlers). The row is found by walking up from the hit text
                            // node to its `data-node`-tagged container, so clicking the
                            // opening tag, the content, or the closing `</tag>` all work.
                            {
                                let dom = self.dom_handle_render.dom.borrow();
                                let row_target = tree_row_target_node(&dom.root, node_id);
                                drop(dom);
                                if let Some(target) = row_target {
                                    let _ = execute_devtools_script(
                                        &self.dom_handle_render,
                                        &format!("__pwb_selectElement({});", target),
                                        "browser.js",
                                    );
                                    // Rebuild the devtools tree to reflect the new selection
                                    let size = window.inner_size();
                                    refresh_devtools(
                                        &self.dom_handle_render,
                                        (size.width, size.height),
                                    );
                                    window.request_redraw();
                                    return;
                                }
                            }

                            // In inspect (pick) mode, clicking selects exactly one element:
                            // it is reported, its tree row is highlighted, the styles
                            // panel fills in, and pick mode turns itself off. The click is
                            // consumed by the pick — the page's click handlers must NOT
                            // fire (that would mutate the element you're inspecting).
                            if self.dom_handle_render.inspect_mode.load(Ordering::Relaxed) {
                                // A click lands on whatever is under the cursor — often a
                                // Text run inside a container. Resolve it to the actual
                                // element so exactly one element is selected (the one you
                                // clicked), not the text node inside it.
                                let pick_id = {
                                    let dom = self.dom_handle_render.dom.borrow();
                                    element_node_id(&dom.root, node_id)
                                };
                                // Clicking devtools internals (outside a tree row) never
                                // picks — the page is what's being inspected.
                                let over_devtools = {
                                    let dom = self.dom_handle_render.dom.borrow();
                                    find_node_with_attr(&dom.root, "data-devtools")
                                        .map(|root| node_in_subtree(root, pick_id))
                                        .unwrap_or(false)
                                };
                                if !over_devtools && pick_id < CHROME_ID_BASE {
                                    let (tag_name, el_label) = {
                                        let dom = self.dom_handle_render.dom.borrow();
                                        crate::dom::find_node_by_id_ref(
                                            &dom.root,
                                            &pick_id.to_string(),
                                        )
                                        .map(|n| {
                                            let id = n
                                                .attributes
                                                .get("id")
                                                .cloned()
                                                .unwrap_or_else(|| format!("node_{}", pick_id));
                                            (n.tag.name().to_string(), id)
                                        })
                                        .unwrap_or_else(
                                            || (target_box.tag.name().to_string(), el_id.clone()),
                                        )
                                    };
                                    log_console(
                                        &self.dom_handle_render,
                                        &format!("Inspected <{}>#{}", tag_name, el_label),
                                    );
                                    self.dom_handle_render
                                        .inspect_mode
                                        .store(false, Ordering::Relaxed);
                                    let _ = execute_devtools_script(
                                        &self.dom_handle_render,
                                        &format!("__pwb_selectElement({});", pick_id),
                                        "browser.js",
                                    );
                                }
                            } else {
                                // Native hyperlink navigation: a click on an `<a>`/Link
                                // (or on text inside it) follows its `href`, unless a JS
                                // click handler already requested a navigation.
                                if self.dom_handle_render.pending_navigate.borrow().is_none() {
                                    let href = {
                                        let dom = self.dom_handle_render.dom.borrow();
                                        super::dom::link_href(&dom.root, node_id)
                                    };
                                    if let Some(href) = href {
                                        println!("[Navigate] Link click → {}", href);
                                        *self.dom_handle_render.pending_navigate.borrow_mut() =
                                            Some(href);
                                    }
                                }

                                // Handlers are registered under the node id (new API) and the
                                // element id attribute / node id string (legacy API). A text
                                // run inside a container (e.g. a tab label in a View) hits
                                // the Text node, so clicks bubble up to the nearest
                                // ancestor that has a click handler — like a browser.
                                let chain: Vec<(usize, String)> = {
                                    let dom = self.dom_handle_render.dom.borrow();
                                    let mut ids = vec![node_id];
                                    ids.extend(ancestor_node_ids(&dom.root, node_id));
                                    ids.into_iter()
                                        .map(|id| {
                                            let el = node_id_attr(&dom.root, id)
                                                .unwrap_or_else(|| format!("node_{}", id));
                                            (id, el)
                                        })
                                        .collect()
                                };
                                for (target, target_el) in chain {
                                    // Page handlers never run for the chrome.
                                    if target >= CHROME_ID_BASE {
                                        continue;
                                    }
                                    let handlers = self
                                        .dom_handle_render
                                        .event_registry
                                        .get_handlers(target, "click");
                                    if !handlers.is_empty() {
                                        println!("[EventHandler] Dispatching click event for element '#{}'...", target_el);
                                        for handler_script in handlers {
                                            if let Err(e) = execute_event_handler(
                                                &self.dom_handle_render,
                                                target,
                                                &handler_script,
                                            ) {
                                                eprintln!("[EventHandler Error] {}", e);
                                            }
                                        }
                                        break;
                                    }
                                    let mut legacy_handlers = self
                                        .dom_handle_render
                                        .event_registry
                                        .get_click_handlers(&target_el);
                                    if legacy_handlers.is_empty() {
                                        legacy_handlers = self
                                            .dom_handle_render
                                            .event_registry
                                            .get_click_handlers(&target.to_string());
                                    }
                                    // Legacy handlers are keyed by strings a
                                    // page chooses; keep them off the panel.
                                    if target >= DEVTOOLS_ID_BASE {
                                        continue;
                                    }
                                    if !legacy_handlers.is_empty() {
                                        println!("[EventHandler] Dispatching click event for element '#{}' (legacy API)...", target_el);
                                        for handler_script in legacy_handlers {
                                            if let Err(e) = execute_event_handler(
                                                &self.dom_handle_render,
                                                target,
                                                &handler_script,
                                            ) {
                                                eprintln!("[EventHandler Error] {}", e);
                                            }
                                        }
                                        break;
                                    }
                                }
                            }
                        }

                        // The handlers may have mutated the DOM (text/styles):
                        // refresh the devtools Elements tree and styles panel.
                        refresh_devtools(&self.dom_handle_render, (width, height));

                        // If a click handler requested navigation (via
                        // `__pwb_navigate`), set pending so `about_to_wait`
                        // hot-swaps the DOM without recreating the EventLoop.
                        if self.dom_handle_render.pending_navigate.borrow().is_some() {
                            window.request_redraw();
                            return;
                        }

                        window.request_redraw();
                    }
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Right,
                ..
            } => {
                // Right-click: dispatch a `contextmenu` DOM event to the element
                // under the cursor. If any handler calls `preventDefault()` the
                // menu is suppressed; otherwise it shows, scoped to what was
                // clicked (input vs. page).
                self.inline_menu = None;
                self.menu_link = None;
                let size = window.inner_size();
                let width = size.width.max(1);
                let height = size.height.max(1);
                let mx = self.current_mouse_pos.x;
                let my = self.current_mouse_pos.y;
                let layout_root = {
                    let dom = self.dom_handle_render.dom.borrow();
                    build_layout_tree(&dom, width, height, self.scroll_y)
                };
                // Reset once for the whole dispatch: any handler calling
                // `preventDefault()` suppresses the menu.
                self.dom_handle_render
                    .suppress_context_menu
                    .store(false, Ordering::Relaxed);
                let target =
                    hit_test_layout_box_scrolled(&layout_root, mx, my, &self.element_scrolls)
                        .map(|hit| (hit.node_id, hit.tag, hit.value.clone()));
                // Link actions need the resolved URL, not just the flag.
                self.menu_link = target.as_ref().and_then(|(node_id, tag, ..)| {
                    if *tag == Tag::Input {
                        return None;
                    }
                    let dom = self.dom_handle_render.dom.borrow();
                    super::dom::link_href(&dom.root, *node_id)
                });
                if let Some(node_id) = target
                    .as_ref()
                    .map(|target| target.0)
                    .filter(|id| *id < CHROME_ID_BASE)
                {
                    let handlers = self
                        .dom_handle_render
                        .event_registry
                        .get_handlers(node_id, "contextmenu");
                    for handler_script in handlers {
                        if let Err(e) = execute_event_handler_typed(
                            &self.dom_handle_render,
                            node_id,
                            &handler_script,
                            Some("contextmenu"),
                        ) {
                            eprintln!("[EventHandler Error] {}", e);
                        }
                    }
                }
                let suppressed = self
                    .dom_handle_render
                    .suppress_context_menu
                    .load(Ordering::Relaxed);
                self.dom_handle_render
                    .suppress_context_menu
                    .store(false, Ordering::Relaxed);
                if !suppressed {
                    let mut menu_ctx = MenuContext {
                        editable: false,
                        has_selection: !self.selection.selected_text_buffer.is_empty(),
                        can_inspect: self.devtools_root_id.is_some(),
                        link: self.menu_link.is_some(),
                    };
                    // A right-click is not part of a double-click sequence and
                    // never starts an input drag.
                    self.last_input_click = None;
                    self.input_drag = None;
                    // Right-clicking an input focuses it (Chrome does), so
                    // Paste and Select All target the field under the pointer.
                    if let Some((node_id, tag, value)) = target {
                        if tag == Tag::Input {
                            let already = (*self.dom_handle_render.focused_input.borrow())
                                .map(|(focused, _)| focused == node_id)
                                .unwrap_or(false);
                            if !already {
                                let is_address = self.is_chrome_address(node_id);
                                let len = value.as_deref().unwrap_or("").chars().count();
                                let caret = match find_box_by_id(&layout_root, node_id) {
                                    Some(input_box) if !is_address => input_caret_at_box(
                                        input_box,
                                        mx,
                                        width as f32,
                                        height as f32,
                                    ),
                                    _ => len,
                                };
                                *self.dom_handle_render.focused_input.borrow_mut() =
                                    Some((node_id, caret));
                                // The URL bar selects its URL on focus, like
                                // Ctrl/Cmd+L; a regular field places the caret.
                                self.input_selection =
                                    (is_address && len > 0).then_some((node_id, 0, len));
                                self.selection = TextSelection::default();
                            }
                            menu_ctx.editable = true;
                            menu_ctx.has_selection = self.input_selection_range().is_some();
                        } else {
                            // A page menu acts on the page: drop input focus so
                            // Select All copies page text, not a field that was
                            // focused before the right-click.
                            *self.dom_handle_render.focused_input.borrow_mut() = None;
                            self.input_selection = None;
                        }
                    }
                    let entries = context_menu::entries(&menu_ctx);
                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                    {
                        *self.menu_result.lock().unwrap() = None;
                        context_menu::show_context_menu(&window, mx, my, &entries);
                        // The native menu runs a nested event loop; once it
                        // closes, apply the chosen action.
                        self.apply_pending_menu_action();
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                    {
                        // No popup-menu API on Linux/Wayland: paint the menu
                        // in the window and resolve the next click ourselves.
                        self.inline_menu = Some((self.current_mouse_pos, entries, None));
                        println!("[ContextMenu] In-window menu opened");
                    }
                } else {
                    println!("[ContextMenu] Menu suppressed by preventDefault()");
                }
                // The handler may have mutated the DOM: refresh devtools.
                refresh_devtools(&self.dom_handle_render, (size.width, size.height));
                window.request_redraw();
            }
            WindowEvent::MouseWheel { delta, .. } => {
                self.inline_menu = None;
                let (delta_x, delta_y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(pos) => (pos.x as f32, pos.y as f32),
                };
                // Line deltas are in CSS pixels: one notch scrolls the same
                // amount visually whatever the display density.
                let scroll_amount = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y * crate::dpi::px(25.0),
                    MouseScrollDelta::PixelDelta(pos) => pos.y as f32,
                };
                let size = window.inner_size();
                let width = size.width.max(1);
                let height = size.height.max(1);
                let dom_snapshot = self.dom_handle_render.dom.borrow();
                let layout_root = build_layout_tree(&dom_snapshot, width, height, 0.0);

                // The wheel over the tab strip scrolls the tabs horizontally
                // (vertical wheel or horizontal trackpad pan), not the page.
                let over_tabs = hit_test_layout_box_scrolled(
                    &layout_root,
                    self.current_mouse_pos.x,
                    self.current_mouse_pos.y,
                    &self.element_scrolls,
                )
                .and_then(|hit| shell::chrome_hover_suffix(&dom_snapshot.root, hit.node_id))
                .map(|suffix| {
                    suffix == "tabs_row"
                        || suffix == "tabs"
                        || suffix == "new_tab"
                        || suffix == "tabscroll_left"
                        || suffix == "tabscroll_right"
                        || suffix.starts_with("tab_")
                        || suffix.starts_with("close_")
                })
                .unwrap_or(false);
                if over_tabs {
                    let step = if delta_y.abs() >= delta_x.abs() {
                        if delta_y > 0.0 {
                            1
                        } else if delta_y < 0.0 {
                            -1
                        } else {
                            0
                        }
                    } else if delta_x > 0.0 {
                        1
                    } else {
                        -1
                    };
                    drop(dom_snapshot);
                    if step != 0 {
                        self.shell.scroll_tabs(step);
                        self.refresh_chrome();
                    }
                    window.request_redraw();
                    return;
                }

                // Over a scroll container (e.g. the devtools tree/console), scroll
                // that element instead of the page.
                if let Some(container) = find_scroll_container(
                    &layout_root,
                    self.current_mouse_pos.x,
                    self.current_mouse_pos.y,
                    &self.element_scrolls,
                ) {
                    let max_scroll = (container.content_height - container.rect.height()).max(0.0);
                    let entry = self.element_scrolls.entry(container.node_id).or_insert(0.0);
                    *entry = (*entry - scroll_amount).clamp(0.0, max_scroll);
                    drop(dom_snapshot);
                    window.request_redraw();
                    return;
                }

                // Otherwise the wheel is for the page — unless the cursor is over
                // the devtools (they sit "on top": wheel there never scrolls the
                // page underneath).
                let over_devtools = hit_test_layout_box_scrolled(
                    &layout_root,
                    self.current_mouse_pos.x,
                    self.current_mouse_pos.y,
                    &self.element_scrolls,
                )
                .and_then(|hit| {
                    find_node_with_attr(&dom_snapshot.root, "data-devtools")
                        .map(|root| node_in_subtree(root, hit.node_id))
                })
                .unwrap_or(false);
                if !over_devtools {
                    self.scroll_y = (self.scroll_y - scroll_amount).max(0.0);
                    let content_height = layout_root.rect.height();
                    let max_scroll = (content_height - height as f32).max(0.0);
                    self.scroll_y = self.scroll_y.min(max_scroll);
                }

                window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                let size = window.inner_size();
                let width = size.width.max(1);
                let height = size.height.max(1);

                if let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) {
                    let _ = self.surface.as_mut().unwrap().resize(w, h);

                    let dom_snapshot = self.dom_handle_render.dom.borrow();
                    // Auto-scroll elements flagged for "scroll to bottom" (the
                    // devtools console jumps to its newest line). Compute each
                    // box's max scroll against the fresh layout, then render
                    // with the updated offsets.
                    let pending_scroll: Vec<usize> = self
                        .dom_handle_render
                        .scroll_to_bottom
                        .borrow_mut()
                        .drain(..)
                        .collect();
                    if !pending_scroll.is_empty() {
                        let layout_root =
                            build_layout_tree(&dom_snapshot, width, height, self.scroll_y);
                        apply_scroll_to_bottom(
                            &layout_root,
                            &mut self.element_scrolls,
                            &pending_scroll,
                        );
                    }
                    let input_focus = *self.dom_handle_render.focused_input.borrow();
                    let (layout_root, _scrollbar_info) = render_dom_into_pixmap(
                        &mut self.pixmap,
                        &dom_snapshot,
                        width,
                        height,
                        self.scroll_y,
                        &self.selection,
                        &self.element_scrolls,
                        input_focus,
                    );

                    // Input text selection paints over the input's single text
                    // run (the renderer draws the value, then this overlay).
                    if let (Some((focused_id, _)), Some((selected_node, anchor, caret))) =
                        (input_focus, self.input_selection)
                    {
                        if selected_node == focused_id {
                            let (start, end) = (anchor.min(caret), anchor.max(caret));
                            draw_input_selection(
                                &mut self.pixmap,
                                &layout_root,
                                focused_id,
                                start,
                                end,
                                width as f32,
                                height as f32,
                                &self.element_scrolls,
                            );
                        }
                    }

                    // Re-hit-test the cursor against the freshly laid-out tree: a click
                    // handler may have resized/moved the element under the pointer, so
                    // the old icon (e.g. pointer over a now-shrunk button) must update.
                    let hover_cursor = hit_test_cursor_from_layout_scrolled(
                        &layout_root,
                        self.current_mouse_pos.x,
                        self.current_mouse_pos.y,
                        &self.element_scrolls,
                    );
                    window.set_cursor(hover_cursor);

                    // Mark the hovered element in the main section — devtools-only:
                    // a solid fill + outline while the Pick button is active, nothing
                    // otherwise (the element is reported on the Pick click itself).
                    // Never highlight devtools internals: they sit "on top" of the page.
                    let inspect = self.dom_handle_render.inspect_mode.load(Ordering::Relaxed);
                    if inspect {
                        let over_devtools = hit_test_layout_box_scrolled(
                            &layout_root,
                            self.current_mouse_pos.x,
                            self.current_mouse_pos.y,
                            &self.element_scrolls,
                        )
                        .and_then(|hit| {
                            find_node_with_attr(&dom_snapshot.root, "data-devtools")
                                .map(|root| node_in_subtree(root, hit.node_id))
                        })
                        .unwrap_or(false);
                        if !over_devtools {
                            draw_hover_highlight_scrolled(
                                &mut self.pixmap,
                                &layout_root,
                                self.current_mouse_pos.x,
                                self.current_mouse_pos.y,
                                true,
                                &self.element_scrolls,
                            );
                        }
                    }

                    // A devtools-selected element keeps its outline + tint in the
                    // main section (same preview as pick mode), so selecting it from
                    // the Elements tree makes it visible in the page. Skip devtools
                    // internals (the selection is a devtools node, not a page one).
                    // The check is on the selected node ONLY — not on what the cursor
                    // happens to be over: right after clicking a tree row the cursor
                    // is still inside the devtools, and gating on it hid the page
                    // highlight until the next click into page content.
                    if let Some(selected) = *self.dom_handle_render.selected_node_id.borrow() {
                        let selected_in_devtools =
                            find_node_with_attr(&dom_snapshot.root, "data-devtools")
                                .map(|root| node_in_subtree(root, selected))
                                .unwrap_or(false);
                        if !selected_in_devtools {
                            draw_selected_highlight_scrolled(
                                &mut self.pixmap,
                                &layout_root,
                                selected,
                                &self.element_scrolls,
                            );
                        }
                    }

                    // Tooltip: draw the hovered element's `title` once the
                    // pointer has dwelled on it for `TOOLTIP_DELAY` (native
                    // tooltips never pop instantly). `last_tooltip` records what
                    // was drawn so `about_to_wait` knows when the dwell-eligible
                    // candidate still needs its first repaint.
                    let tooltip_title = self.hovered_title_candidate.clone().filter(|_| {
                        self.tooltip_hover_since
                            .map(|s| s.elapsed() >= TOOLTIP_DELAY)
                            .unwrap_or(false)
                    });
                    if let Some(title) = &tooltip_title {
                        draw_tooltip(
                            &mut self.pixmap,
                            title,
                            self.current_mouse_pos.x,
                            self.current_mouse_pos.y,
                            width,
                            height,
                        );
                    }
                    self.last_tooltip = tooltip_title;

                    // In-window context menu paints last, above page content.
                    if let Some((pos, entries, selected)) = &self.inline_menu {
                        let rect = context_menu::inline::menu_rect(
                            pos.x,
                            pos.y,
                            width as f32,
                            height as f32,
                            entries,
                        );
                        context_menu::inline::draw(
                            &mut self.pixmap,
                            rect,
                            self.current_mouse_pos.x,
                            self.current_mouse_pos.y,
                            entries,
                            *selected,
                        );
                    }

                    // Debug: dump the rendered frame so the devtools can be inspected
                    // without macOS screen-capture permissions.
                    if let Some(path) = &self.dump_png_path {
                        if !path.is_empty() {
                            let _ = self.pixmap.save_png(path);
                        }
                    }

                    if let Ok(mut buffer) = self.surface.as_mut().unwrap().buffer_mut() {
                        let pixels = self.pixmap.data();
                        for (i, pixel) in buffer.iter_mut().enumerate() {
                            let idx = i * 4;
                            if idx + 3 < pixels.len() {
                                let r = pixels[idx] as u32;
                                let g = pixels[idx + 1] as u32;
                                let b = pixels[idx + 2] as u32;
                                let a = pixels[idx + 3] as u32;

                                *pixel = (a << 24) | (r << 16) | (g << 8) | b;
                            }
                        }
                        let _ = buffer.present();
                    }
                }
            }
            WindowEvent::Resized(_) => {
                // Chrome metrics and the visible tab window depend on the
                // window size, so rebuild the bar instead of only repainting.
                self.refresh_chrome();
                window.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // HiDPI / Wayland output-scale change (or the user dragging the
                // window to a monitor with a different density). Re-adopt the
                // scale, rebuild the chrome for the new CSS size, and repaint at
                // the new device resolution instead of upscaling a stale frame.
                let previous = crate::dpi::scale();
                let next = match crate::dpi::env_scale() {
                    Some(forced) => forced,
                    None => scale_factor as f32,
                };
                crate::dpi::set_scale(next);
                // Scroll offsets live in device pixels; keep the content where
                // the user left it instead of jumping by the density ratio.
                let ratio = crate::dpi::scale() / previous;
                if (ratio - 1.0).abs() > f32::EPSILON {
                    self.scroll_y *= ratio;
                    for offset in self.element_scrolls.values_mut() {
                        *offset *= ratio;
                    }
                }
                self.refresh_chrome();
                let (width, height) = self.window_size();
                refresh_devtools(&self.dom_handle_render, (width, height));
                window.request_redraw();
            }
            _ => {}
        }
    }
}

/// The `src` of every `<image>` in `node`'s subtree, in document order. Used
/// by "save page" to write the page's images beside its bundle.
fn image_sources(node: &crate::dom::DomNode) -> Vec<String> {
    fn walk(node: &crate::dom::DomNode, out: &mut Vec<String>) {
        if node.tag == Tag::Image {
            if let Some(src) = node
                .attributes
                .get("src")
                .filter(|src| !src.trim().is_empty())
            {
                out.push(src.clone());
            }
        }
        for child in &node.children {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(node, &mut out);
    out
}
