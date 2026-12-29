//! Bidirectional mapping between document positions and DOM `(node, offset)`
//! points, driven by the [`ViewDesc`] tree mounted on the editor's root.
//!
//! v0.1 covers the cases an editor actually needs:
//!
//! * inter-block boundaries at the root → `(root, child_index)`;
//! * positions inside a textblock at a child boundary → `(element, child_index)`;
//! * positions inside a text run → `(text_node, char_offset)`.
//!
//! The inverse maps `(root|element, child_index)` and `(text_node, offset)`
//! back to absolute document positions.

use wasm_bindgen::JsValue;
use web_sys::Element;

use crate::desc::ViewDesc;

/// Root children keep stable DOM identities. A text edit only changes the
/// following numeric offsets, never the DOM keys of unaffected blocks.
pub(crate) struct BlockIndex {
    by_node: js_sys::WeakMap,
    pub(super) starts: Vec<usize>,
}

impl BlockIndex {
    pub fn new(children: &[ViewDesc]) -> Self {
        let mut index = Self {
            by_node: js_sys::WeakMap::new(),
            starts: vec![0],
        };
        index.refresh(children, 0..children.len());
        index
    }

    pub fn refresh(&mut self, children: &[ViewDesc], changed: std::ops::Range<usize>) {
        self.starts.truncate(changed.start + 1);
        let mut pos = self.starts[changed.start];
        for (i, child) in children.iter().enumerate().skip(changed.start) {
            if i < changed.end {
                self.by_node.set(&child.dom_node(), &JsValue::from(i));
            }
            pos += child.node().node_size();
            self.starts.push(pos);
        }
    }

    pub fn point(
        &self,
        root: &Element,
        children: &[ViewDesc],
        pos: usize,
    ) -> Option<(web_sys::Node, u32)> {
        match self.starts.binary_search(&pos) {
            Ok(i) => Some((root.clone().into(), i as u32)),
            Err(i) => {
                let block = i.checked_sub(1)?;
                resolve_child(children.get(block)?, pos - self.starts[block])
            }
        }
    }

    pub fn position(
        &self,
        root: &Element,
        children: &[ViewDesc],
        target: &web_sys::Node,
        offset: u32,
    ) -> Option<usize> {
        if root.is_same_node(Some(target)) {
            return self.starts.get(offset as usize).copied();
        }
        let i = self.block(children, target)?;
        inside_for_dom(&children[i], target, offset, self.starts[i])
    }

    pub fn block(&self, children: &[ViewDesc], target: &web_sys::Node) -> Option<usize> {
        let mut node = target.clone();
        loop {
            if let Some(index) = self.by_node.get(&node).as_f64() {
                let i = index as usize;
                // A retained selection may refer to a detached, replaced node.
                if children.get(i)?.dom_node().is_same_node(Some(&node)) {
                    return Some(i);
                }
            }
            node = node.parent_node()?;
        }
    }
}

// Browsers use UTF-16 units, Taino uses scalar values. Only the selected
// run needs converting. A half-surrogate offset resolves before the scalar.
pub(crate) fn scalar_offset(text: &str, offset: u32) -> usize {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= offset as usize
        })
        .count()
}

/// Map document position `pos` to a DOM selection point.
pub fn doc_pos_to_dom(
    root: &Element,
    children: &[ViewDesc],
    pos: usize,
) -> Option<(web_sys::Node, u32)> {
    let mut cur = 0usize;
    for (idx, desc) in children.iter().enumerate() {
        let nsize = desc.node().node_size();
        if pos == cur {
            return Some((root.clone().into(), idx as u32));
        }
        if pos > cur && pos < cur + nsize {
            return resolve_child(desc, pos - cur);
        }
        cur += nsize;
    }
    if pos == cur {
        return Some((root.clone().into(), children.len() as u32));
    }
    None
}

fn resolve_child(desc: &ViewDesc, offset: usize) -> Option<(web_sys::Node, u32)> {
    match desc {
        ViewDesc::Text { text, node, .. } => {
            let units: usize = node.text()?.chars().take(offset).map(char::len_utf16).sum();
            Some((text.clone().into(), units as u32))
        }
        ViewDesc::Element { dom, children, .. } => {
            let content_offset = offset.checked_sub(1)?;
            let mut cur = 0usize;
            for (idx, c) in children.iter().enumerate() {
                let csize = c.node().node_size();
                if content_offset == cur {
                    return Some((dom.clone().into(), idx as u32));
                }
                if content_offset > cur && content_offset < cur + csize {
                    return resolve_child(c, content_offset - cur);
                }
                cur += csize;
            }
            if content_offset == cur {
                return Some((dom.clone().into(), children.len() as u32));
            }
            None
        }
    }
}

/// Map a DOM `(node, offset)` point back to an absolute document position.
pub fn dom_to_doc_pos(
    root: &Element,
    children: &[ViewDesc],
    dom_node: &web_sys::Node,
    offset: u32,
) -> Option<usize> {
    if root.is_same_node(Some(dom_node)) {
        let mut pos = 0;
        for (i, desc) in children.iter().enumerate() {
            if i == offset as usize {
                return Some(pos);
            }
            pos += desc.node().node_size();
        }
        return Some(pos);
    }

    let mut pos = 0usize;
    for desc in children {
        if let Some(p) = inside_for_dom(desc, dom_node, offset, pos) {
            return Some(p);
        }
        pos += desc.node().node_size();
    }
    None
}

fn inside_for_dom(
    desc: &ViewDesc,
    target: &web_sys::Node,
    offset: u32,
    start: usize,
) -> Option<usize> {
    match desc {
        ViewDesc::Text {
            text,
            wrapper,
            node,
        } => {
            if text.is_same_node(Some(target)) {
                return Some(start + scalar_offset(node.text()?, offset));
            }
            if let Some(w) = wrapper {
                if w.is_same_node(Some(target)) {
                    let len = node.node_size();
                    return Some(if offset == 0 { start } else { start + len });
                }
            }
            None
        }
        ViewDesc::Element { dom, children, .. } => {
            let mut pos = start + 1;
            if dom.is_same_node(Some(target)) {
                return Some(
                    pos + children
                        .iter()
                        .take(offset as usize)
                        .map(|c| c.node().node_size())
                        .sum::<usize>(),
                );
            }
            for c in children {
                if let Some(p) = inside_for_dom(c, target, offset, pos) {
                    return Some(p);
                }
                pos += c.node().node_size();
            }
            None
        }
    }
}
