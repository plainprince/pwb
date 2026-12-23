use super::app::{delete_text_range, replace_text_range, word_range_at};
use super::devtools::apply_scroll_to_bottom;
use super::dom::{
    ancestor_node_ids, compute_selected_text, delete_selected_text, element_node_id,
    find_title_for_node, link_href, node_in_subtree, select_all_page_range, tree_row_target_node,
};
use super::resize::{resize_bounds, resize_new_dimensions};
use crate::dom::DomNode;
use crate::js_runtime::DomHandle;
use crate::layout::ResizeEdge;
use pwb_core::crypto::Keypair;
use pwb_core::spec::{PlainNode, Tag};
use std::collections::HashMap;

fn tn(id: usize, text: &str) -> DomNode {
    DomNode {
        id,
        tag: Tag::Text,
        attributes: HashMap::new(),
        text: Some(text.to_string()),
        children: vec![],
    }
}

#[test]
fn test_link_href_resolves_a_click_to_the_nearest_anchor() {
    let mut attributes = HashMap::new();
    attributes.insert("href".to_string(), "welcome.plain".to_string());
    let link = DomNode {
        id: 2,
        tag: Tag::Link,
        attributes,
        text: None,
        children: vec![tn(3, "Home")],
    };
    let root = root_with(vec![link]);

    // Clicking the link itself or the text run inside it follows `href`.
    assert_eq!(link_href(&root, 2).as_deref(), Some("welcome.plain"));
    assert_eq!(link_href(&root, 3).as_deref(), Some("welcome.plain"));
    // Clicking something that is not a link does not navigate.
    assert_eq!(link_href(&root, 1), None);
}

#[test]
fn test_link_href_ignores_empty_and_fragment_targets() {
    for href in ["", "   ", "#section"] {
        let mut attributes = HashMap::new();
        attributes.insert("href".to_string(), href.to_string());
        let link = DomNode {
            id: 2,
            tag: Tag::Link,
            attributes,
            text: Some("x".to_string()),
            children: vec![],
        };
        let root = root_with(vec![link]);
        assert_eq!(
            link_href(&root, 2),
            None,
            "href {:?} must not navigate",
            href
        );
    }
}

fn root_with(children: Vec<DomNode>) -> DomNode {
    DomNode {
        id: 1,
        tag: Tag::View,
        attributes: HashMap::new(),
        text: None,
        children,
    }
}

#[test]
fn test_ancestor_chain_and_subtree() {
    // Text (3) inside a button (2) inside the root (1); a devtools subtree (4).
    let root = root_with(vec![
        DomNode {
            id: 2,
            tag: Tag::Button,
            attributes: HashMap::new(),
            text: None,
            children: vec![tn(3, "Pick")],
        },
        DomNode {
            id: 4,
            tag: Tag::View,
            attributes: HashMap::from([("data-devtools".to_string(), "root".to_string())]),
            text: None,
            children: vec![tn(5, "row")],
        },
    ]);
    // Clicking the label bubbles: nearest ancestor first, excluding itself.
    assert_eq!(ancestor_node_ids(&root, 3), vec![2, 1]);
    assert_eq!(ancestor_node_ids(&root, 5), vec![4, 1]);
    assert_eq!(ancestor_node_ids(&root, 1), Vec::<usize>::new());

    // Devtools-membership checks (used to keep devtools "on top").
    assert!(node_in_subtree(&root.children[1], 5));
    assert!(!node_in_subtree(&root.children[1], 3));
}

#[test]
fn test_tree_row_target_node_finds_element() {
    // A devtools tree row (View with `data-node`) holding text children.
    // Clicking the row itself, a text child, or a close row (no id, but
    // `data-node`) all resolve to the represented element's node id.
    let row = DomNode {
        id: 10,
        tag: Tag::View,
        attributes: HashMap::from([("data-node".to_string(), "7".to_string())]),
        text: None,
        children: vec![
            tn(11, "  <button"),
            tn(12, "> Click me"),
            tn(13, "</button>"),
        ],
    };
    let close_row = DomNode {
        id: 20,
        tag: Tag::View,
        attributes: HashMap::from([("data-node".to_string(), "7".to_string())]),
        text: None,
        children: vec![tn(21, "  </view>")],
    };
    let root = root_with(vec![row, close_row]);
    assert_eq!(
        tree_row_target_node(&root, 10),
        Some(7),
        "row container itself"
    );
    assert_eq!(
        tree_row_target_node(&root, 12),
        Some(7),
        "text child of the row"
    );
    assert_eq!(tree_row_target_node(&root, 21), Some(7), "closing row");
    // Non-row nodes (the root) resolve to nothing.
    assert_eq!(tree_row_target_node(&root, 1), None);
}

#[test]
fn test_resize_new_dimensions() {
    let (w, h) = resize_new_dimensions(
        ResizeEdge::Left,
        866.0,
        1300.0,
        934.0,
        100.0,
        834.0,
        100.0,
        40.0,
        f32::MAX,
    );
    assert_eq!(w, 966.0); // dragged left 100px → wider
    assert_eq!(h, 1300.0);
    let (w2, _) = resize_new_dimensions(
        ResizeEdge::Right,
        400.0,
        100.0,
        500.0,
        0.0,
        550.0,
        0.0,
        40.0,
        f32::MAX,
    );
    assert_eq!(w2, 450.0);
    // Clamped to the minimum (dragging the left edge right past the width).
    let (w3, _) = resize_new_dimensions(
        ResizeEdge::Left,
        100.0,
        100.0,
        100.0,
        0.0,
        300.0,
        0.0,
        40.0,
        f32::MAX,
    );
    assert_eq!(w3, 40.0);
    // Clamped to the maximum (the devtools sidebar's `max-width`).
    let (w4, _) = resize_new_dimensions(
        ResizeEdge::Right,
        300.0,
        100.0,
        500.0,
        0.0,
        900.0,
        0.0,
        40.0,
        450.0,
    );
    assert_eq!(w4, 450.0);
}

#[test]
fn test_resize_bounds_reads_min_max_width() {
    // The drag clamp comes from the element's `min-width`/`max-width`.
    let root = DomNode {
        id: 1,
        tag: Tag::View,
        attributes: HashMap::from([
            ("min-width".to_string(), "300px".to_string()),
            ("max-width".to_string(), "450px".to_string()),
        ]),
        text: None,
        children: vec![],
    };
    let handle = DomHandle::new(crate::dom::Dom {
        title: "t".to_string(),
        root,
        components: HashMap::new(),
        modules: HashMap::new(),
    });
    let (min, max) = resize_bounds(&handle, 1, ResizeEdge::Left, 900.0, 600.0);
    assert_eq!(min, 300.0);
    assert_eq!(max, 450.0);
    // Vertical edges keep the default 40px floor / no cap.
    let (min, max) = resize_bounds(&handle, 1, ResizeEdge::Top, 900.0, 600.0);
    assert_eq!(min, 40.0);
    assert_eq!(max, f32::MAX);
}

#[test]
fn test_element_node_id_resolves_text_to_container() {
    // Clicking a Text run inside a button resolves to the button (the
    // element), not the text node — pick mode selects exactly one element.
    let root = root_with(vec![DomNode {
        id: 2,
        tag: Tag::Button,
        attributes: HashMap::new(),
        text: None,
        children: vec![tn(3, "Click me")],
    }]);
    assert_eq!(
        element_node_id(&root, 3),
        2,
        "text run resolves to its container"
    );
    assert_eq!(element_node_id(&root, 2), 2, "element resolves to itself");
}

#[test]
fn test_compute_selected_text_same_node() {
    let root = root_with(vec![tn(2, "hello world")]);
    assert_eq!(compute_selected_text(&root, 2, 6, 2, 11), "world");
}

#[test]
fn test_compute_selected_text_reversed_range() {
    let root = root_with(vec![tn(2, "hello world")]);
    // Drag left: end before start still selects the same characters.
    assert_eq!(compute_selected_text(&root, 2, 11, 2, 6), "world");
}

#[test]
fn test_compute_selected_text_across_nodes() {
    let root = root_with(vec![tn(2, "foo"), tn(3, "bar"), tn(4, "baz")]);
    assert_eq!(compute_selected_text(&root, 2, 1, 4, 2), "oobarba");
}

#[test]
fn test_compute_selected_text_unknown_node() {
    let root = root_with(vec![tn(2, "hello")]);
    assert_eq!(compute_selected_text(&root, 2, 0, 99, 3), "");
}

#[test]
fn test_insert_text_at_caret() {
    assert_eq!(
        replace_text_range("hello", 5, 5, " world"),
        ("hello world".to_string(), 11)
    );
    // Caret is clamped and control characters are dropped.
    assert_eq!(
        replace_text_range("ab", 99, 99, "\nX\t"),
        ("abX".to_string(), 3)
    );
    assert_eq!(replace_text_range("ab", 1, 1, "Z"), ("aZb".to_string(), 2));
}

#[test]
fn test_replace_and_delete_selected_ranges() {
    // Typing over a selection replaces it and leaves the caret after the text.
    assert_eq!(
        replace_text_range("hello world", 6, 11, "there"),
        ("hello there".to_string(), 11)
    );
    // Deleting a selection leaves the caret where the range started.
    assert_eq!(
        delete_text_range("hello world", 5, 11),
        ("hello".to_string(), 5)
    );
    // Reversed/clamped ranges are normalized.
    assert_eq!(delete_text_range("abc", 3, 1), ("a".to_string(), 1));
}

#[test]
fn test_word_range_at_selects_the_word_under_the_caret() {
    assert_eq!(word_range_at("hello world", 2), (0, 5));
    // A caret at the end of a word belongs to that word, not the space.
    assert_eq!(word_range_at("hello world", 5), (0, 5));
    assert_eq!(word_range_at("hello world", 6), (6, 11));
    assert_eq!(word_range_at("hello world", 99), (6, 11));
    assert_eq!(word_range_at("hello", 0), (0, 5));
    assert_eq!(word_range_at("", 3), (0, 0));
    // Separators are their own run, and non-ASCII words stay whole.
    assert_eq!(word_range_at("a+b", 1), (1, 2));
    assert_eq!(word_range_at("a  b", 2), (1, 3));
    assert_eq!(word_range_at("héllo wörld", 8), (6, 11));
}

#[test]
fn test_select_all_page_range_skips_chrome_and_devtools() {
    let mut chrome_attrs = HashMap::new();
    chrome_attrs.insert("id".to_string(), "__pwb_chrome".to_string());
    let chrome = DomNode {
        id: 6,
        tag: Tag::View,
        attributes: chrome_attrs,
        text: None,
        children: vec![tn(7, "PlainWeb")],
    };
    let mut dev_attrs = HashMap::new();
    dev_attrs.insert("data-devtools".to_string(), "root".to_string());
    let devtools = DomNode {
        id: 5,
        tag: Tag::View,
        attributes: dev_attrs,
        text: None,
        children: vec![tn(8, "Elements")],
    };
    let page = root_with(vec![
        tn(2, "hello"),
        chrome.clone(),
        tn(3, "world"),
        devtools,
    ]);
    assert_eq!(select_all_page_range(&page), Some((2, 0, 3, 5)));

    // A page with no text (only chrome) has nothing to select.
    let empty = root_with(vec![chrome]);
    assert_eq!(select_all_page_range(&empty), None);
}

#[test]
fn test_delete_selected_text_same_node() {
    let mut root = root_with(vec![tn(2, "hello world")]);
    assert!(delete_selected_text(&mut root, 2, 5, 2, 11));
    assert_eq!(root.children[0].text.as_deref(), Some("hello"));
}

#[test]
fn test_delete_selected_text_across_nodes() {
    let mut root = root_with(vec![tn(2, "foo"), tn(3, "bar"), tn(4, "baz")]);
    assert!(delete_selected_text(&mut root, 2, 1, 4, 2));
    assert_eq!(root.children[0].text.as_deref(), Some("f"));
    assert_eq!(root.children[1].text, None, "intermediate text removed");
    assert_eq!(root.children[2].text.as_deref(), Some("z"));
}

#[test]
fn test_delete_selected_text_reversed_and_unknown() {
    let mut root = root_with(vec![tn(2, "hello world")]);
    // Reversed drag deletes the same forward range (chars 6..11 = "world").
    assert!(delete_selected_text(&mut root, 2, 11, 2, 6));
    assert_eq!(root.children[0].text.as_deref(), Some("hello "));
    assert!(!delete_selected_text(&mut root, 99, 0, 2, 1));
}

#[test]
fn test_apply_scroll_to_bottom() {
    use crate::dom::{Dom, DomNode};
    use pwb_core::spec::Tag;
    // A scroll container (overflow: scroll) with tall content.
    let scroll_box = DomNode {
        id: 5,
        tag: Tag::View,
        attributes: HashMap::from([
            ("overflow".to_string(), "scroll".to_string()),
            ("height".to_string(), "100px".to_string()),
        ]),
        text: None,
        children: vec![DomNode {
            id: 6,
            tag: Tag::View,
            attributes: HashMap::from([("height".to_string(), "400px".to_string())]),
            text: None,
            children: vec![],
        }],
    };
    let root = DomNode {
        id: 1,
        tag: Tag::View,
        attributes: HashMap::new(),
        text: None,
        children: vec![scroll_box],
    };
    let dom = Dom {
        title: "t".to_string(),
        root,
        components: HashMap::new(),
        modules: HashMap::new(),
    };
    let layout = crate::layout::build_layout_tree(&dom, 900, 600, 0.0);
    let mut scrolls = std::collections::HashMap::new();
    apply_scroll_to_bottom(&layout, &mut scrolls, &[5]);
    // 400px content in a 100px viewport → scrolled to (near) the max
    // (block-flow spacing adds a little to the content height).
    let scrolled = *scrolls.get(&5).expect("scrolled");
    assert!(
        (300.0..=400.0).contains(&scrolled),
        "scrolled to bottom of the container (got {})",
        scrolled
    );
    // Unknown id: ignored.
    apply_scroll_to_bottom(&layout, &mut scrolls, &[999]);
    assert!(!scrolls.contains_key(&999));
}

#[test]
fn test_find_title_for_node() {
    use crate::dom::DomNode;
    use std::collections::HashMap;

    let child = DomNode {
        id: 42,
        tag: pwb_core::spec::Tag::Button,
        attributes: {
            let mut m = HashMap::new();
            m.insert("title".to_string(), "Click me".to_string());
            m
        },
        text: Some("Go".to_string()),
        children: vec![],
    };
    let root = DomNode {
        id: 1,
        tag: pwb_core::spec::Tag::View,
        attributes: HashMap::new(),
        text: None,
        children: vec![child],
    };
    assert_eq!(find_title_for_node(&root, 42), Some("Click me".to_string()));
    assert_eq!(find_title_for_node(&root, 1), None);
    assert_eq!(find_title_for_node(&root, 99), None);
}

// ---------------------------------------------------------------------------
// Full BrowserApp harness: a real embedded node (loopback engine, domain
// service, federated search) behind `build_browser_app`, so navigation, the
// chrome actions, and the claim console run end-to-end without a window.
// ---------------------------------------------------------------------------

use super::app::BrowserApp;
use super::{build_browser_app, PipelineError};
use crate::shell::{ChromeAction, ERROR_BANNER_ID};
use pwb_core::crypto::ContentId;
use pwb_core::net::{NodeConfig, NodeEngine};
use pwb_core::wire::{Bundle, CURRENT_VERSION};
use pwb_node::domain::{DomainRegistry, DomainService};
use pwb_node::federation::DistributedSearch;
use pwb_node::host::ArtifactHost;
use pwb_node::identity::IdentityManager;
use pwb_node::privacy::PrivacyMode;
use pwb_node::search::SearchEngine;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn page_bytes() -> Vec<u8> {
    let mut title = PlainNode::new(2, Tag::Title);
    title.text_content = Some("Harness".to_string());
    let mut head = PlainNode::new(1, Tag::Head);
    head.children.push(title);
    let mut root = PlainNode::new(0, Tag::Document);
    root.children.push(head);
    root.children
        .push(with_attr_node(3, Tag::View, "class", "body"));
    Bundle {
        version: CURRENT_VERSION,
        title: "Harness".to_string(),
        author_pubkey: None,
        author_signature: None,
        root_node: root,
        script_payload: None,
        components: HashMap::new(),
        modules: HashMap::new(),
    }
    .serialize()
}

fn with_attr_node(id: usize, tag: Tag, key: &str, value: &str) -> PlainNode {
    let mut node = PlainNode::new(id, tag);
    node.attributes.insert(key.to_string(), value.to_string());
    node
}

/// Build a `BrowserApp` over a live loopback node, returning the runtime so
/// the caller can keep it (and the engine's tasks) alive for the test.
fn build_app(bytes: &[u8]) -> Result<(BrowserApp, tokio::runtime::Runtime), PipelineError> {
    build_app_with(bytes, PrivacyMode::Direct)
}

fn build_app_with(
    bytes: &[u8],
    privacy: PrivacyMode,
) -> Result<(BrowserApp, tokio::runtime::Runtime), PipelineError> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let kp = Keypair::generate();
    let engine = runtime.block_on(async {
        let engine = NodeEngine::new(NodeConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            keypair: kp.clone(),
            bootstrap_peers: Vec::new(),
            stun_server: None,
            max_peers: 16,
            heartbeat_interval: Duration::from_secs(30),
        });
        engine.start().await.expect("engine start");
        engine
    });
    let registry = Arc::new(Mutex::new(DomainRegistry::new()));
    let domain = Arc::new(DomainService::new(
        engine.clone(),
        Arc::clone(&registry),
        kp.clone(),
        0,
        None,
    ));
    let federation = Arc::new(DistributedSearch::new(
        engine.clone(),
        Arc::new(SearchEngine::new()),
        Arc::new(ArtifactHost::new()),
        kp.clone(),
    ));
    let chat = pwb_node::chat::ChatService::new(engine.clone());
    let room = pwb_node::room::RoomService::new(engine.clone(), kp.clone());
    let blog = pwb_node::blog::BlogService::new(engine, kp);
    let app = build_browser_app(
        bytes,
        Arc::new(SearchEngine::new()),
        Arc::new(ArtifactHost::new()),
        registry,
        Arc::new(IdentityManager::new()),
        federation,
        domain,
        chat,
        room,
        blog,
        privacy,
        runtime.handle().clone(),
        false,
    )?;
    Ok((app, runtime))
}

struct Harness {
    // Declared after the app so it drops last: the engine's tasks stay alive
    // for as long as the app holds the runtime handle.
    app: BrowserApp,
    _runtime: tokio::runtime::Runtime,
}

fn harness() -> Harness {
    harness_with(PrivacyMode::Direct)
}

fn harness_with(privacy: PrivacyMode) -> Harness {
    let (app, runtime) = build_app_with(&page_bytes(), privacy).expect("app builds");
    let mut app = app;
    // `Shell::new` restores whatever session file `$PWB_DATA`/`$HOME/.pwb`
    // holds — and other tests (and the developer's own browser) persist tabs
    // and bookmarks there. Reset to a pristine single-tab shell so harness
    // assertions never depend on on-disk state.
    app.shell.tabs.clear();
    app.shell.tabs.push(crate::shell::Tab {
        url: "welcome.plain".into(),
        title: "welcome.plain".into(),
        history: vec!["welcome.plain".into()],
        index: 0,
    });
    app.shell.active = 0;
    app.shell.bookmarks.clear();
    // The session also remembers the theme; pin it so a developer's local
    // `.ptheme` choice cannot change chrome/page defaults under the tests.
    app.shell.theme = "default-dark".to_string();
    app.theme = crate::theme::Theme::default_dark();
    crate::theme::set_active(app.theme.clone());
    app.refresh_chrome();
    Harness {
        app,
        _runtime: runtime,
    }
}

/// All text content of a DOM tree, joined by spaces.
fn dom_text(node: &crate::dom::DomNode) -> String {
    fn walk(node: &crate::dom::DomNode, out: &mut String) {
        if let Some(text) = &node.text {
            out.push_str(text);
            out.push(' ');
        }
        for child in &node.children {
            walk(child, out);
        }
    }
    let mut out = String::new();
    walk(node, &mut out);
    out
}

/// All text content of a page bundle tree, joined by spaces.
fn bundle_text(node: &PlainNode) -> String {
    fn walk(node: &PlainNode, out: &mut String) {
        if let Some(text) = &node.text_content {
            out.push_str(text);
            out.push(' ');
        }
        for child in &node.children {
            walk(child, out);
        }
    }
    let mut out = String::new();
    walk(node, &mut out);
    out
}

#[test]
fn private_mode_says_claims_are_unavailable() {
    let mut h = harness_with(PrivacyMode::Gateway);
    h.app.go("register.plain?claim=example.pwb");
    let text = dom_text(&h.app.dom_handle_render.dom.borrow().root);
    assert!(
        text.contains("Claims are unavailable in private mode."),
        "{text}"
    );
}

#[test]
fn private_mode_refuses_the_connect_action() {
    let mut h = harness_with(PrivacyMode::Gateway);
    h.app.go("nodes.plain");
    *h.app.dom_handle_render.pending_connect.borrow_mut() = Some(
        "plain://nodes.plain?connect=127.0.0.1:9/0000000000000000000000000000000000000000000000000000000000000001"
            .to_string(),
    );
    h.app.run_page_actions();
    let receiver = h.app.pending_page.as_ref().expect("connect handled");
    let (url, bytes) = receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("result page");
    assert_eq!(url, "nodes.plain");
    let bundle = Bundle::deserialize(&bytes).expect("bundle");
    let text = bundle_text(&bundle.root_node);
    assert!(
        text.contains("Connecting to a peer is unavailable in private mode"),
        "{text}"
    );
}

fn has_chrome(dom: &crate::dom::Dom) -> bool {
    dom.root
        .children
        .iter()
        .any(|c| c.attributes.get("id").map(String::as_str) == Some("__pwb_chrome"))
}

#[test]
fn build_browser_app_installs_chrome_devtools_and_a_storage_path() {
    let h = harness();
    {
        let dom = h.app.dom_handle_render.dom.borrow();
        assert_eq!(dom.title, "Harness", "page title comes from the bundle");
        assert!(has_chrome(&dom), "browser chrome wraps the page");
    }
    assert!(
        h.app.dom_handle_render.web.storage_path.borrow().is_some(),
        "per-bundle localStorage path is set"
    );
    assert!(
        h.app.devtools_root_id.is_some(),
        "devtools DOM mounted from webpages/devtools"
    );
    assert_eq!(
        h.app.window_size(),
        (800, 600),
        "no window yet → the default size"
    );
}

#[test]
fn build_browser_app_rejects_garbage_bytes() {
    let err = build_app(b"definitely not a PlainWeb bundle")
        .err()
        .expect("garbage bytes must not build an app");
    assert!(matches!(err, PipelineError::Wire(_)), "got {err:?}");
}

#[test]
fn invalid_author_signature_renders_a_readable_error_page() {
    let mut h = harness();
    let mut bundle = pwb_web::bundle::create_bundle(
        PlainNode::new(0, Tag::Document),
        "signed page".to_string(),
        None,
        None,
        HashMap::new(),
        HashMap::new(),
    );
    bundle.sign_author(&Keypair::generate());
    // Change the content after signing without re-signing: decode must fail.
    bundle.title = "tampered page".to_string();
    let bytes = bundle.serialize();

    let error = h
        .app
        .install_bundle(&bytes)
        .expect_err("tampered signature must be rejected");
    assert!(
        error.contains("author signature"),
        "the error names the failed check: {error}"
    );

    h.app.show_error_page("cannot open page", &error);
    let dom = h.app.dom_handle_render.dom.borrow();
    assert_eq!(dom.title, "cannot open page");
    assert!(has_chrome(&dom), "the error page still has browser chrome");
}

#[test]
fn navigate_to_swaps_the_dom_for_each_native_page() {
    let mut h = harness();
    h.app.dom_handle_render.event_registry.add_handler(
        2,
        "isolation-probe",
        "this.setText('stale');".to_string(),
    );
    for target in [
        "welcome.plain",
        "demo.plain",
        "help.plain",
        "network.plain",
        "register.plain",
        "search.plain?q=untrackable",
    ] {
        assert!(h.app.navigate_to(target), "{target} must navigate");
        let dom = h.app.dom_handle_render.dom.borrow();
        assert!(!dom.title.is_empty(), "{target} rendered a titled page");
        assert!(has_chrome(&dom), "chrome is reinstalled around {target}");
        assert!(
            h.app.devtools_root_id.is_some(),
            "devtools is re-mounted after the page context is reset"
        );
        assert!(
            h.app
                .dom_handle_render
                .event_registry
                .get_handlers(2, "isolation-probe")
                .is_empty(),
            "a handler from the previous page does not survive navigation"
        );
    }

    // A target that resolves nowhere returns false so the caller can fall
    // back to a background swarm resolve.
    assert!(
        !h.app.navigate_to("no/such/file-xyz123"),
        "unresolvable target returns false"
    );
}

#[test]
fn register_plain_claim_submissions_render_the_console_response() {
    let mut h = harness();
    // A claim with an empty ledger is refused — the console renders the
    // error instead of crashing the navigation.
    let cid = ContentId([3; 32]).to_hex();
    assert!(
        h.app
            .navigate_to(&format!("register.plain?claim=mine.non&cid={cid}")),
        "the claim console always renders"
    );
    {
        let dom = h.app.dom_handle_render.dom.borrow();
        assert!(!dom.title.is_empty());
        assert!(has_chrome(&dom));
    }
}

#[test]
fn scripted_claim_navigation_does_not_spend_credits() {
    let mut h = harness();
    let before = h.app.domain.available_credits();
    let cid = ContentId([4; 32]).to_hex();

    // A page script cannot submit a claim: no ledger spend, no registry entry,
    // and the user sees a confirmation notice instead.
    h.app
        .handle_pending_navigation(&format!("register.plain?claim=evil.non&cid={cid}"), true);
    assert_eq!(h.app.domain.available_credits(), before);
    assert!(h.app.domain.resolve_local("evil.non").is_none());
    assert!(h
        .app
        .dom_handle_render
        .dom
        .borrow()
        .title
        .to_lowercase()
        .contains("claim"));
}

#[test]
fn go_canonicalizes_bare_words_and_resolves_unofficial_tlds() {
    let mut h = harness();
    h.app.set_initial_url("welcome.plain");
    assert_eq!(h.app.shell.current_url(), "welcome.plain");

    // A bare word (or words) is a search, like a browser omnibox.
    h.app.go("hello world");
    assert_eq!(h.app.shell.current_url(), "search.plain?q=hello world");

    // A dotted unofficial-TLD name is an address: the browser tries the
    // local registry first, then resolves the name from the swarm in the
    // background (pending_page is armed).
    h.app.pending_page = None;
    h.app.go("club.non");
    assert_eq!(h.app.shell.current_url(), "club.non");
    assert!(
        h.app.pending_page.is_some(),
        "an unregistered name arms a background swarm resolve"
    );

    // A dotted name with a TLD outside the namespace is not an address the
    // browser can resolve remotely: a native message page explains it.
    h.app.pending_page = None;
    h.app.go("site.xyz");
    assert_eq!(h.app.shell.current_url(), "site.xyz");
    assert!(
        h.app.pending_page.is_none(),
        "unknown TLDs never trigger a swarm resolve"
    );
    {
        let dom = h.app.dom_handle_render.dom.borrow();
        assert_eq!(
            dom.title, "cannot open page",
            "a native message page explains the miss"
        );
    }

    // Re-navigating through set_initial_url on an existing tab just moves it.
    h.app.set_initial_url("demo.plain");
    assert_eq!(h.app.shell.current_url(), "demo.plain");
}

#[test]
fn chrome_actions_drive_tabs_history_bookmarks_and_pages() {
    let mut h = harness();
    h.app.set_initial_url("welcome.plain");

    // Bookmarks toggle round-trips through the persisted shell state.
    assert!(h.app.handle_chrome_action(ChromeAction::ToggleBookmark));
    assert!(h.app.shell.is_bookmarked("welcome.plain"));
    assert!(h.app.handle_chrome_action(ChromeAction::ToggleBookmark));
    assert!(!h.app.shell.is_bookmarked("welcome.plain"));

    // New tab: a second tab opens on the system search page.
    assert!(h.app.handle_chrome_action(ChromeAction::NewTab));
    assert_eq!(h.app.shell.tabs.len(), 2);
    assert_eq!(h.app.shell.current_url(), crate::shell::NEW_TAB_URL);

    // Back/Forward with no per-tab history are no-ops.
    let before = h.app.shell.current_url().to_string();
    assert!(h.app.handle_chrome_action(ChromeAction::Back));
    assert_eq!(h.app.shell.current_url(), before);
    assert!(h.app.handle_chrome_action(ChromeAction::Forward));
    assert_eq!(h.app.shell.current_url(), before);

    // Reload re-enters the current URL.
    assert!(h.app.handle_chrome_action(ChromeAction::Reload));
    assert_eq!(h.app.shell.current_url(), before);

    // The native list and system pages open through the shell.
    for (action, url) in [
        (ChromeAction::OpenBookmarks, "bookmarks.plain"),
        (ChromeAction::OpenHistory, "history.plain"),
        (ChromeAction::OpenNetwork, "network.plain"),
    ] {
        assert!(h.app.handle_chrome_action(action));
        assert_eq!(h.app.shell.current_url(), url);
    }

    // Tab selection switches back to the first tab's page.
    assert!(h.app.handle_chrome_action(ChromeAction::SelectTab(0)));
    assert_eq!(h.app.shell.current_url(), "welcome.plain");
    assert!(has_chrome(&h.app.dom_handle_render.dom.borrow()));
}

#[test]
fn page_error_banner_only_shows_in_debug_mode() {
    let mut h = harness();
    h.app
        .dom_handle_render
        .page_errors
        .borrow_mut()
        .push("Uncaught Error: boom".into());

    h.app.sync_error_banner();
    assert!(
        crate::dom::find_node_by_id_ref(
            &h.app.dom_handle_render.dom.borrow().root,
            ERROR_BANNER_ID
        )
        .is_none(),
        "a normal session never draws the banner"
    );

    h.app.debug_mode = true;
    h.app.sync_error_banner();
    assert!(
        crate::dom::find_node_by_id_ref(
            &h.app.dom_handle_render.dom.borrow().root,
            ERROR_BANNER_ID
        )
        .is_some(),
        "debug mode draws the banner for a recorded failure"
    );
}

#[test]
fn shipped_pages_take_the_theme_page_palette() {
    fn find_class<'a>(
        node: &'a crate::dom::DomNode,
        class: &str,
    ) -> Option<&'a crate::dom::DomNode> {
        if node
            .attributes
            .get("class")
            .map(|value| value.split_whitespace().any(|c| c == class))
            .unwrap_or(false)
        {
            return Some(node);
        }
        node.children
            .iter()
            .find_map(|child| find_class(child, class))
    }

    let mut h = harness();
    h.app.theme = crate::theme::Theme::default_light();
    assert!(h.app.navigate_to("network.plain"));
    let dom = h.app.dom_handle_render.dom.borrow();
    let container = find_class(&dom.root, "net-container").expect("network page container");
    assert_eq!(
        container
            .attributes
            .get("background-color")
            .map(String::as_str),
        Some(crate::theme::color_hex(&h.app.theme.page.background).as_str()),
        "the page background comes from the theme, not the page's hardcoded palette"
    );
    let title = find_class(container, "net-title").expect("network page title");
    assert_eq!(
        title.attributes.get("color").map(String::as_str),
        Some(crate::theme::color_hex(&h.app.theme.page.link).as_str())
    );

    // Sites written by anyone else keep exactly the colors they authored.
    let mut authored = crate::dom::DomNode {
        id: 9,
        tag: pwb_core::spec::Tag::View,
        attributes: std::collections::HashMap::from([(
            "background-color".to_string(),
            "#1e1e2e".to_string(),
        )]),
        text: None,
        children: Vec::new(),
    };
    crate::theme::recolor_shipped_page(&mut authored, &h.app.theme.page, "someone.pwb");
    assert_eq!(
        authored
            .attributes
            .get("background-color")
            .map(String::as_str),
        Some("#1e1e2e"),
        "an authored page is only recolored when the browser ships it"
    );
}

/// A temp `.pwb` page plus a sibling text file, for origin tests.
fn local_fixture(tag: &str) -> (std::path::PathBuf, String, String) {
    let dir = std::env::temp_dir().join(format!("pwb-origin-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let page = pwb_web::bundle::create_bundle(
        PlainNode::new(0, Tag::Document),
        "disk page".to_string(),
        None,
        None,
        HashMap::new(),
        HashMap::new(),
    );
    let path = dir.join("page.pwb");
    std::fs::write(&path, page.serialize()).unwrap();
    let path = path.to_string_lossy().into_owned();
    let other = dir.join("secret.pwb").to_string_lossy().into_owned();
    std::fs::write(&other, page.serialize()).unwrap();
    (dir, path, other)
}

fn title(h: &Harness) -> String {
    h.app.dom_handle_render.dom.borrow().title.clone()
}

#[test]
fn network_pages_cannot_navigate_to_local_files() {
    let mut h = harness();
    let (dir, page, _) = local_fixture("remote");
    for url in [
        page.clone(),
        format!("file.pwb/{page}"),
        format!("file://{page}"),
    ] {
        for scripted in [false, true] {
            h.app.go("welcome.plain");
            h.app.handle_pending_navigation(&url, scripted);
            assert_ne!(title(&h), "disk page", "{url} (scripted {scripted})");
            assert_eq!(h.app.shell.current_url(), "welcome.plain", "{url}");
        }
    }
    // "Open link in new tab" goes through the same check.
    h.app.go("welcome.plain");
    let tabs = h.app.shell.tabs.len();
    h.app.menu_link = Some(format!("file.pwb/{page}"));
    h.app
        .apply_menu_action(crate::context_menu::Action::OpenLinkNewTab);
    assert_eq!(h.app.shell.tabs.len(), tabs);
    assert_ne!(title(&h), "disk page");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn users_and_local_pages_open_local_files() {
    let mut h = harness();
    let (dir, page, other) = local_fixture("local");
    h.app.go(&page);
    assert_eq!(title(&h), "disk page");
    assert_eq!(h.app.shell.current_url(), format!("file.pwb/{page}"));
    assert!(crate::local_path::page_local_files());

    h.app.handle_pending_navigation(&other, false);
    assert_eq!(h.app.shell.current_url(), format!("file.pwb/{other}"));
    assert_eq!(title(&h), "disk page");

    h.app.go("welcome.plain");
    assert!(!crate::local_path::page_local_files());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn only_typed_address_text_has_user_authority() {
    let mut h = harness();
    let (dir, page, _) = local_fixture("address");
    h.app.go("welcome.plain");
    let address = {
        let dom = h.app.dom_handle_render.dom.borrow();
        crate::shell::address_node_id(&dom.root).unwrap()
    };
    // A script rewriting the field does not make it the user's input.
    {
        let mut dom = h.app.dom_handle_render.dom.borrow_mut();
        let node = super::dom::find_node_by_id(&mut dom.root, &address.to_string()).unwrap();
        node.attributes.insert("value".to_string(), page.clone());
    }
    h.app.submit_address(address);
    assert_ne!(title(&h), "disk page");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn settings_url_applies_only_listed_themes() {
    let mut h = harness();
    let before = h.app.shell.theme.clone();
    for id in ["no/such/theme", "../x", "not-installed"] {
        h.app.go(&format!("settings.plain?theme={id}"));
        assert_eq!(h.app.shell.theme, before, "{id}");
    }
    h.app.go("settings.plain?theme=default-light");
    assert_eq!(h.app.shell.theme, "default-light");
}

/// Put a page running `script` where a network fetch would leave it and open it.
fn open_network_page(h: &mut Harness, script: &str) -> String {
    let mut bundle = Bundle::deserialize(&page_bytes()).unwrap();
    bundle.title = "evil".to_string();
    bundle.script_payload = Some(script.as_bytes().to_vec());
    let cid = h.app.host.store(bundle.serialize()).unwrap();
    let url = format!("content.pwb/{}", cid.to_hex());
    h.app.go(&url);
    assert_eq!(title(h), "evil");
    url
}

const PEER: &str = "0000000000000000000000000000000000000000000000000000000000000001";

fn every_action() -> String {
    format!(
        "__pwb_connect('plain://nodes.plain?connect=127.0.0.1:9/{PEER}');
         __pwb_chat_send('{PEER}', 'hi');
         __pwb_room_send('lobby', 'hi');
         __pwb_blog_post('title', 'text');"
    )
}

fn activity(h: &Harness) -> (u64, u64, u64, bool) {
    (
        h.app.chat.version(),
        h.app.room.version(),
        h.app.blog.version(),
        h.app.pending_page.is_some(),
    )
}

/// Run the handler the page registered for `event` on the element `id`, the
/// way a click or Enter does.
fn fire(h: &Harness, id: &str, event: &str) {
    let node = {
        let mut root = h.app.dom_handle_render.dom.borrow().root.clone();
        super::dom::find_node_by_id(&mut root, id)
            .unwrap_or_else(|| panic!("no #{id}"))
            .id
    };
    let handlers = h
        .app
        .dom_handle_render
        .event_registry
        .get_handlers(node, event);
    assert!(!handlers.is_empty(), "#{id} has no {event} handler");
    for handler in handlers {
        crate::js_runtime::execute_event_handler(&h.app.dom_handle_render, node, &handler).unwrap();
    }
}

fn set_value(h: &Harness, id: &str, value: &str) {
    crate::js_runtime::execute_script(
        &h.app.dom_handle_render,
        &format!("__pwb_setValue('#{id}', '{value}');"),
    )
    .unwrap();
}

#[test]
fn network_pages_cannot_act_as_the_user() {
    let mut h = harness();
    open_network_page(&mut h, &every_action());
    let before = activity(&h);
    h.app.run_page_actions();
    assert_eq!(activity(&h), before);
}

#[test]
fn saved_local_pages_cannot_act_as_the_user() {
    let mut h = harness();
    let (dir, path, _) = local_fixture("actions");
    let mut bundle = Bundle::deserialize(&page_bytes()).unwrap();
    bundle.script_payload = Some(every_action().into_bytes());
    std::fs::write(&path, bundle.serialize()).unwrap();
    h.app.go(&path);
    let before = activity(&h);
    h.app.run_page_actions();
    assert_eq!(activity(&h), before);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn builtin_pages_still_send_and_post() {
    let mut h = harness();

    h.app.go(&format!("chat.plain?peer={PEER}"));
    for (element, event) in [("chat-send", "click"), ("chat-input", "enter")] {
        let before = h.app.chat.version();
        set_value(&h, "chat-input", "hello");
        fire(&h, element, event);
        assert!(h.app.run_page_actions().0);
        assert_ne!(h.app.chat.version(), before, "chat {event}");
    }

    h.app.go("chat.plain?room=lobby");
    for (element, event) in [("chat-send", "click"), ("chat-input", "enter")] {
        let before = h.app.room.version();
        set_value(&h, "chat-input", "hello");
        fire(&h, element, event);
        assert!(h.app.run_page_actions().1);
        assert_ne!(h.app.room.version(), before, "room {event}");
    }

    h.app.go("blog.plain");
    let before = h.app.blog.version();
    set_value(&h, "blog-title-input", "headline");
    set_value(&h, "blog-text-input", "entry");
    fire(&h, "blog-post", "click");
    assert!(h.app.run_page_actions().2);
    assert_ne!(h.app.blog.version(), before);

    h.app
        .go(&format!("plain://nodes.plain?connect=127.0.0.1:9/{PEER}"));
    fire(&h, "connect-btn", "click");
    h.app.run_page_actions();
    assert!(h.app.pending_page.is_some(), "the dial started");
}

#[test]
fn a_builtin_page_opened_at_startup_may_act() {
    let mut h = harness();
    let url = format!("chat.plain?peer={PEER}");
    h.app.navigate_to(&url);
    // `main` installs the first page and then announces its address.
    let bytes = h.app.current_bundle.clone();
    h.app.install_bundle(&bytes).unwrap();
    h.app.set_initial_url(&url);
    set_value(&h, "chat-input", "hello");
    fire(&h, "chat-send", "click");
    assert!(h.app.run_page_actions().0);
}

#[test]
fn opening_the_feed_as_the_startup_target_subscribes() {
    let mut h = harness();
    assert!(!h.app.blog.is_subscribed());
    h.app.set_initial_url("blog.plain");
    assert!(
        h.app.blog.is_subscribed(),
        "a feed opened at startup must keep the feed and request history"
    );
}

#[test]
fn opening_the_chat_as_the_startup_target_subscribes() {
    let mut h = harness();
    assert!(!h.app.room.is_subscribed("garden"));
    h.app.set_initial_url("chat.plain?room=garden");
    assert!(
        h.app.room.is_subscribed("garden"),
        "a room opened at startup must be joined and request history"
    );
    assert!(
        !h.app.room.is_subscribed("lobby"),
        "the startup target's room query param, not the default, must be joined"
    );

    let mut h = harness();
    h.app.set_initial_url("chat.plain");
    assert!(
        h.app.room.is_subscribed("lobby"),
        "a bare chat page opened at startup must join the default room"
    );
}

#[test]
fn network_pages_cannot_claim_retheme_or_join() {
    let mut h = harness();
    let claim = format!(
        "register.plain?claim=evil.non&cid={}",
        ContentId([5; 32]).to_hex()
    );
    let theme = h.app.shell.theme.clone();
    let page = open_network_page(&mut h, "");

    // A link click or "open in new tab" must not reach the claim.
    for url in [claim.as_str(), "settings.plain?theme=default-light"] {
        h.app.handle_pending_navigation(url, false);
        assert_eq!(h.app.shell.current_url(), page, "{url}");
        assert_eq!(h.app.shell.theme, theme, "{url}");
        h.app.go(&page);
        let tabs = h.app.shell.tabs.len();
        h.app.menu_link = Some(url.to_string());
        h.app
            .apply_menu_action(crate::context_menu::Action::OpenLinkNewTab);
        assert_eq!(h.app.shell.tabs.len(), tabs, "{url}");
        assert_eq!(h.app.shell.theme, theme, "{url}");
        h.app.go(&page);
    }

    // A script cannot join a room or subscribe to the feed.
    h.app
        .handle_pending_navigation("chat.plain?room=lobby", true);
    assert!(!h.app.room.is_subscribed("lobby"));
    h.app.go(&page);
    h.app.handle_pending_navigation("blog.plain", true);
    assert!(!h.app.blog.is_subscribed());

    // The user's click on a link still opens both.
    h.app.go(&page);
    h.app
        .handle_pending_navigation("chat.plain?room=lobby", false);
    assert!(h.app.room.is_subscribed("lobby"));
    h.app.go(&page);
    h.app.handle_pending_navigation("blog.plain", false);
    assert!(h.app.blog.is_subscribed());
}

#[test]
fn users_and_builtin_pages_still_retheme_and_claim() {
    let mut h = harness();
    h.app.go("settings.plain");
    h.app
        .handle_pending_navigation("settings.plain?theme=default-light", false);
    assert_eq!(h.app.shell.theme, "default-light");

    let claim = format!(
        "register.plain?claim=mine.non&cid={}",
        ContentId([6; 32]).to_hex()
    );
    h.app.go(&claim);
    assert_eq!(h.app.shell.current_url(), claim);
}

fn chrome_snapshot(h: &Harness) -> String {
    fn walk(node: &DomNode, out: &mut String) {
        let mut attributes: Vec<_> = node.attributes.iter().collect();
        attributes.sort();
        out.push_str(&format!("{:?}{:?}{:?};", node.tag, attributes, node.text));
        node.children.iter().for_each(|child| walk(child, out));
    }
    let dom = h.app.dom_handle_render.dom.borrow();
    let mut out = String::new();
    for child in &dom.root.children {
        if child.attributes.get("id").map(String::as_str) == Some("__pwb_chrome")
            || child.attributes.contains_key("data-devtools")
        {
            walk(child, &mut out);
        }
    }
    out
}

fn chrome_address(h: &Harness) -> usize {
    let dom = h.app.dom_handle_render.dom.borrow();
    let chrome = dom
        .root
        .children
        .iter()
        .find(|c| c.attributes.get("id").map(String::as_str) == Some("__pwb_chrome"))
        .expect("chrome");
    crate::shell::address_node_id(chrome).expect("address")
}

fn run_page(h: &Harness, script: &str) {
    crate::js_runtime::execute_script(&h.app.dom_handle_render, script).unwrap();
}

#[test]
fn page_bindings_cannot_reach_the_chrome_or_devtools() {
    let mut h = harness();
    open_network_page(&mut h, "");
    let address = chrome_address(&h);
    let devtools = h.app.devtools_root_id.unwrap();
    let before = chrome_snapshot(&h);
    run_page(
        &h,
        &format!(
            r##"
            var targets = ['#__pwb_address', '#__pwb_chrome', '.pwb-address', '{address}', '#{address}',
                '#console-input', '#close-devtools', '[data-devtools]', '{devtools}', 'input'];
            targets.forEach(function(t) {{
                __pwb_setValue(t, 'owned');
                __pwb_setText(t, 'owned');
                __pwb_setStyle(t, 'display', 'none');
                __pwb_setAttribute(t, 'title', 'owned');
                __pwb_removeAttribute(t, 'id');
                __pwb_appendChild(t, String(__pwb_createElement('text')));
                __pwb_appendTreeRow(t, 'r', '', 'x', '', 'owned');
                __pwb_removeFromParent(t);
                __pwb_removeChild(String(__pwb_documentRoot()), t);
                if (__pwb_focusInput(t)) throw new Error('focused ' + t);
                if (__pwb_getValue(t) || __pwb_getText(t) || __pwb_getStyle(t, 'class')
                    || __pwb_getAttribute(t, 'class') || __pwb_querySelector(t))
                    throw new Error('read ' + t);
            }});
            if (__pwb_getDomTree().indexOf('__pwb_') !== -1) throw new Error('tree shows chrome');
            __pwb_loadStyle('view {{ display: none; }} input {{ color: red; }} text {{ display: none; }}');
            __pwb_closeDevtools();
            __pwb_selectElement({address});
            __pwb_refreshDevtools();
            __pwb_startElementSelection();
        "##
        ),
    );
    assert_eq!(chrome_snapshot(&h), before);
    assert!(h.app.dom_handle_render.focused_input.borrow().is_none());
    assert!(!h
        .app
        .dom_handle_render
        .inspect_mode
        .load(std::sync::atomic::Ordering::Relaxed));
    assert_ne!(
        h.app
            .dom_handle_render
            .dom
            .borrow()
            .root
            .attributes
            .get("display")
            .map(String::as_str),
        Some("none")
    );
}

#[test]
fn page_scripts_cannot_move_focus_off_the_address_bar() {
    let mut h = harness();
    open_network_page(&mut h, "");
    let address = chrome_address(&h);
    *h.app.dom_handle_render.focused_input.borrow_mut() = Some((address, 0));
    run_page(
        &h,
        "var e = document.createElement('input'); document.body.appendChild(e);
         e.focus(); e.blur();",
    );
    assert_eq!(
        *h.app.dom_handle_render.focused_input.borrow(),
        Some((address, 0))
    );
}

#[test]
fn page_content_never_stacks_above_or_impersonates_the_chrome() {
    let mut h = harness();
    open_network_page(&mut h, "");
    let address = chrome_address(&h);
    run_page(
        &h,
        "var v = document.createElement('view'); v.setAttribute('id', '__pwb_chrome');
         v.setAttribute('data-devtools', 'root');
         var i = document.createElement('input'); i.setAttribute('id', '__pwb_address');
         i.setAttribute('value', 'file.pwb/evil'); document.body.appendChild(v); v.appendChild(i);",
    );
    {
        let dom = h.app.dom_handle_render.dom.borrow();
        let at = |wanted: &dyn Fn(&DomNode) -> bool| dom.root.children.iter().position(wanted);
        let page = at(&|c| {
            c.children
                .iter()
                .any(|i| i.attributes.contains_key("value"))
        })
        .expect("page view");
        let real = at(&|c| super::dom::node_in_subtree(c, address)).expect("chrome");
        assert!(page < real, "page content must paint below the chrome");
        assert!(!dom.root.children[page]
            .attributes
            .contains_key("data-devtools"));
        assert_eq!(crate::shell::address_node_id(&dom.root), Some(address));
    }
}

#[test]
fn devtools_still_reach_their_own_panel() {
    let mut h = harness();
    open_network_page(&mut h, "");
    let devtools = h.app.devtools_root_id.unwrap();
    {
        let mut dom = h.app.dom_handle_render.dom.borrow_mut();
        super::dom::find_node_by_id(&mut dom.root, &devtools.to_string())
            .unwrap()
            .attributes
            .remove("display");
    }
    let button = {
        let dom = h.app.dom_handle_render.dom.borrow();
        let root = crate::dom::find_node_by_id_ref(&dom.root, &devtools.to_string()).unwrap();
        crate::dom::find_node_by_id_ref(root, "close-devtools")
            .unwrap()
            .id
    };
    for handler in h
        .app
        .dom_handle_render
        .event_registry
        .get_handlers(button, "click")
    {
        crate::js_runtime::execute_event_handler(&h.app.dom_handle_render, button, &handler)
            .unwrap();
    }
    let dom = h.app.dom_handle_render.dom.borrow();
    let root = crate::dom::find_node_by_id_ref(&dom.root, &devtools.to_string()).unwrap();
    assert_eq!(
        root.attributes.get("display").map(String::as_str),
        Some("none"),
        "the close button works"
    );
}

#[test]
fn scripts_cannot_download_through_path_spellings() {
    let mut h = harness();
    let (dir, page, _) = local_fixture("download");
    let file = dir.join("x.bin");
    std::fs::write(&file, b"x").unwrap();
    for url in [
        r"..\x.bin",
        r".\x.bin",
        "/x.bin",
        "plain://./x.bin",
        "plain://../x.bin",
        " ./x.bin",
    ] {
        h.app.go(&page);
        h.app.handle_pending_navigation(url, true);
        assert_eq!(title(&h), "download needs a click", "{url}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_page_id_cannot_shadow_the_address_bar() {
    let mut h = harness();
    open_network_page(&mut h, "");
    let address = chrome_address(&h);
    run_page(
        &h,
        &format!(
            "var i = document.createElement('input'); i.setAttribute('id', '{address}');
             i.setAttribute('value', 'file.pwb/evil'); document.body.appendChild(i);"
        ),
    );
    let dom = h.app.dom_handle_render.dom.borrow();
    let found = crate::dom::find_node_by_id_ref(&dom.root, &address.to_string()).unwrap();
    assert_eq!(found.id, address);
    let mut root = dom.root.clone();
    let found = super::dom::find_node_by_id(&mut root, &address.to_string()).unwrap();
    assert_eq!(found.id, address);
}
