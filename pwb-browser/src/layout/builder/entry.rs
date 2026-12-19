//! Layout tree entry point: viewport setup and cursor inheritance.

use super::positioning::layout_node;
use crate::dom::Dom;
use crate::layout::box_types::{LayoutBox, LayoutCtx};
use crate::layout::text::{docked_devtools_width, resolve_unit};
use crate::style::compute_style;
use pwb_core::spec::CursorStyle;

/// Build a unified Layout Tree for the DOM.
pub fn build_layout_tree(
    dom: &Dom,
    viewport_width: u32,
    viewport_height: u32,
    scroll_y: f32,
) -> LayoutBox {
    // Theme page defaults: pixel-based fonts and spacing scaled gently with
    // the window (instead of `vh`, which made text tiny on short windows).
    // They are CSS pixels, so the window is measured in CSS pixels too — the
    // viewport itself stays in device pixels for percentage/% units.
    let scale = crate::dpi::scale();
    let css_width = (viewport_width as f32 / scale).round().max(1.0) as u32;
    let css_height = (viewport_height as f32 / scale).round().max(1.0) as u32;
    let page = crate::theme::PageDefaults::for_window(
        &crate::theme::active_theme(),
        css_width,
        css_height,
    );
    let margin_x = crate::dpi::px(page.margin);

    // The browser chrome is a fixed overlay painted above the page. Reserve its
    // height in the page's top flow, or the first lines of every page render
    // underneath the address bar.
    let chrome_height = dom
        .root
        .children
        .iter()
        .find(|child| {
            child.id >= crate::dom::CHROME_ID_BASE
                && child.attributes.get("id").map(String::as_str) == Some("__pwb_chrome")
        })
        .and_then(|node| {
            compute_style(node).height.and_then(|height| {
                resolve_unit(
                    height,
                    viewport_height as f32,
                    viewport_width as f32,
                    viewport_height as f32,
                )
            })
        })
        .unwrap_or(0.0);
    let mut current_y = if chrome_height > 0.0 {
        chrome_height + crate::dpi::px(page.top_gap)
    } else {
        margin_x
    } - scroll_y;

    // When the devtools are docked (visible) they occupy their own column on
    // the right: the page lays out beside them and the site content shrinks to
    // make room instead of being covered by the overlay.
    let dock_w =
        docked_devtools_width(dom, viewport_width as f32, viewport_height as f32).unwrap_or(0.0);
    let max_w = (viewport_width as f32 - (margin_x * 2.0) - dock_w).max(100.0);

    let ctx = LayoutCtx {
        viewport_w: viewport_width as f32,
        viewport_h: viewport_height as f32,
        page,
    };
    let viewport = ctx.viewport_rect();
    let mut root = layout_node(
        &dom.root,
        &ctx,
        margin_x,
        &mut current_y,
        max_w,
        viewport,
        false,
        None,
    );
    // Inherit cursor from parent: children with no explicit cursor adopt
    // their parent's cursor (matching CSS `cursor: inherit` behavior).
    propagate_cursor(&mut root, None);
    root
}

/// Recursively set `cursor` on children that have `None`, using the
/// parent's cursor (CSS `cursor: inherit` behavior).
fn propagate_cursor(box_node: &mut LayoutBox, parent_cursor: Option<CursorStyle>) {
    if box_node.style.cursor.is_none() {
        box_node.style.cursor = parent_cursor;
    }
    let my_cursor = box_node.style.cursor;
    for child in &mut box_node.children {
        propagate_cursor(child, my_cursor);
    }
}
