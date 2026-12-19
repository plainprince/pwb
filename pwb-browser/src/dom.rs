//! DOM tree representation and conversion (`pwb-browser::dom`).

use pwb_core::spec::{PlainNode, Tag};
use pwb_core::wire::Bundle;

/// The tree holds the page and, as children of its root, what the browser draws
/// over it. Node ids say which is which: page ids stay below
/// [`DEVTOOLS_ID_BASE`], the devtools root is numbered from there, and the
/// chrome (and error banner) from [`CHROME_ID_BASE`]. Page bindings cannot
/// descend into a subtree numbered for the browser.
pub const DEVTOOLS_ID_BASE: usize = 1 << (usize::BITS / 2 + 8);
/// See [`DEVTOOLS_ID_BASE`].
pub const CHROME_ID_BASE: usize = DEVTOOLS_ID_BASE * 2;

/// Whether `name` is an attribute that would let a page node pass for, or (on
/// the root) hide, what the browser draws over the page. The root contains the
/// chrome, so its box must stay the window.
pub(crate) fn is_reserved_attribute(name: &str, on_root: bool) -> bool {
    let name = name.trim().to_ascii_lowercase();
    name == "data-devtools"
        || on_root
            && matches!(
                name.as_str(),
                "display"
                    | "position"
                    | "overflow"
                    | "overflow-x"
                    | "overflow-y"
                    | "width"
                    | "height"
                    | "min-width"
                    | "max-width"
                    | "min-height"
                    | "max-height"
                    | "left"
                    | "right"
                    | "top"
                    | "bottom"
            )
}

/// Drop reserved attributes from a page tree.
pub(crate) fn strip_reserved_attributes(node: &mut DomNode, is_root: bool) {
    node.attributes
        .retain(|name, _| !is_reserved_attribute(name, is_root));
    for child in &mut node.children {
        strip_reserved_attributes(child, false);
    }
}

/// Whether the bundle's ids are unique and well inside the page range.
fn has_page_ids(node: &DomNode, seen: &mut std::collections::HashSet<usize>) -> bool {
    node.id < DEVTOOLS_ID_BASE / 2
        && seen.insert(node.id)
        && node.children.iter().all(|child| has_page_ids(child, seen))
}

fn renumber(node: &mut DomNode, next: &mut usize) {
    node.id = *next;
    *next += 1;
    for child in &mut node.children {
        renumber(child, next);
    }
}

/// Runtime DOM element representation.
#[derive(Debug, Clone)]
pub struct DomNode {
    pub id: usize,
    pub tag: Tag,
    pub attributes: std::collections::HashMap<String, String>,
    pub text: Option<String>,
    pub children: Vec<DomNode>,
}

#[derive(Debug, Clone)]
pub struct Dom {
    pub title: String,
    pub root: DomNode,
    /// Component registry: name → component body (from `<component>` defs).
    pub components: std::collections::HashMap<String, DomNode>,
    /// Named script modules for `pwb.import(name)` / `pwb.hotload(name)`.
    pub modules: std::collections::HashMap<String, Vec<u8>>,
}

impl Dom {
    pub fn from_bundle(bundle: &Bundle) -> Self {
        // The bundle is untrusted: it must not claim the browser's id ranges
        // or markers.
        let mut root = convert_node(&bundle.root_node);
        if !has_page_ids(&root, &mut std::collections::HashSet::new()) {
            renumber(&mut root, &mut 0);
        }
        strip_reserved_attributes(&mut root, true);
        Dom {
            title: bundle.title.clone(),
            root,
            components: bundle
                .components
                .iter()
                .map(|(name, body)| {
                    let mut body = convert_node(body);
                    strip_reserved_attributes(&mut body, false);
                    (name.clone(), body)
                })
                .collect(),
            modules: bundle.modules.clone(),
        }
    }
    pub fn add_child(&mut self, child: DomNode) {
        self.root.children.push(child);
    }
}

/// Whether `id` names `node`, by number or `id` attribute. A browser node's
/// number is its own: a page cannot take it over with an attribute.
pub(crate) fn id_matches(node: &DomNode, id: &str) -> bool {
    node.id.to_string() == id
        || node.attributes.get("id").is_some_and(|value| value == id)
            && !id.parse::<usize>().is_ok_and(|n| n >= DEVTOOLS_ID_BASE)
}

/// Immutable depth-first lookup of a node by its numeric id (or id attribute).
pub fn find_node_by_id_ref<'a>(node: &'a DomNode, id: &str) -> Option<&'a DomNode> {
    if id_matches(node, id) {
        return Some(node);
    }
    for child in &node.children {
        if let Some(found) = find_node_by_id_ref(child, id) {
            return Some(found);
        }
    }
    None
}
/// Convert a compiled PML node into a runtime DOM node (used by the browser
/// chrome, which is generated as PML so PSS can style it).
pub fn dom_node_from_plain(node: &PlainNode) -> DomNode {
    convert_node(node)
}

fn convert_node(node: &PlainNode) -> DomNode {
    DomNode {
        id: node.id,
        tag: node.tag,
        attributes: node.attributes.clone(),
        text: node.text_content.clone(),
        children: node.children.iter().map(convert_node).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn node(id: usize, tag: Tag, text: Option<&str>, children: Vec<DomNode>) -> DomNode {
        DomNode {
            id,
            tag,
            attributes: HashMap::new(),
            text: text.map(|s| s.to_string()),
            children,
        }
    }

    #[test]
    fn test_find_node_by_id_ref_matches_numeric_and_attribute() {
        let deep = node(3, Tag::Text, Some("deep"), vec![]);
        let mid = node(2, Tag::View, None, vec![deep]);
        let root = node(
            1,
            Tag::Document,
            None,
            vec![DomNode {
                id: 4,
                tag: Tag::View,
                attributes: HashMap::from([("id".to_string(), "hero".to_string())]),
                text: None,
                children: vec![],
            }],
        );
        let root = node(0, Tag::Document, None, vec![root, mid]);

        // Numeric id, attribute id, and a nested child.
        assert_eq!(find_node_by_id_ref(&root, "0").map(|n| n.id), Some(0));
        assert_eq!(find_node_by_id_ref(&root, "hero").map(|n| n.id), Some(4));
        assert_eq!(find_node_by_id_ref(&root, "3").map(|n| n.id), Some(3));
        assert!(find_node_by_id_ref(&root, "99").is_none());
    }

    #[test]
    fn test_dom_from_bundle_and_add_child() {
        let mut title = PlainNode::new(1, Tag::Title);
        title.text_content = Some("Doc".into());
        let mut root = PlainNode::new(0, Tag::Document);
        root.children.push(title);
        let bundle = pwb_core::wire::Bundle {
            version: pwb_core::wire::CURRENT_VERSION,
            title: "Doc".into(),
            author_pubkey: None,
            author_signature: None,
            root_node: root,
            script_payload: None,
            components: HashMap::new(),
            modules: HashMap::from([("m.js".to_string(), vec![1, 2, 3])]),
        };
        let mut dom = Dom::from_bundle(&bundle);
        assert_eq!(dom.title, "Doc");
        assert_eq!(dom.root.children.len(), 1);
        assert_eq!(dom.root.children[0].tag, Tag::Title);
        assert!(dom.modules.contains_key("m.js"));

        dom.add_child(node(9, Tag::View, None, vec![]));
        assert_eq!(dom.root.children.len(), 2);
    }
}
