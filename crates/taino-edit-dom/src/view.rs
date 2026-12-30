//! [`EditorView`] — mount a document into a `contenteditable` element and
//! own the [`ViewDesc`] tree that mirrors it.
//!
//! The view owns the mutation observer and position index. Adapters forward
//! input and composition events and apply the resulting transforms.

use std::cell::Cell;

use taino_edit_core::{Command, DomSpec, Fragment, Node, Schema, Selection, Slice, Transform};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Document, Element};

use crate::decoration::Decoration;
use crate::desc::ViewDesc;
use crate::mutations::Mutations;
use crate::position_map::{scalar_offset, BlockIndex};

/// What a [`ViewPlugin`] asks the editor to do in response to a DOM event.
pub enum ViewAction {
    /// Replace the selection (e.g. a cell drag selecting a range).
    Select(Selection),
    /// Run an editing [`Command`] against the state (e.g. a column resize
    /// reusing `set_column_width`). The adapter applies it to its state.
    Command(Command),
}

/// A DOM-aware editor plugin: it reacts to raw browser events and
/// contributes [`Decoration`]s, with access to the live [`EditorView`] (its
/// document, schema and DOM-position primitives). Extensions whose
/// behaviour is purely structural use the schema/keymap surface in
/// `taino-edit-extensions`; those needing real pointer interaction
/// (table cell-drag-select, column resizing, …) implement this instead.
///
/// Adapters wire the editor's pointer/keyboard events to
/// [`EditorView::handle_view_event`] and refresh decorations through
/// [`EditorView::refresh_view_decorations`]; a plugin therefore stays
/// framework-agnostic.
pub trait ViewPlugin {
    /// Handle a raw DOM event. Return an action to apply, or `None` to pass.
    fn handle_event(&self, _view: &EditorView, _event: &web_sys::Event) -> Option<ViewAction> {
        None
    }

    /// Decorations to render for the current document and selection.
    fn decorations(&self, _view: &EditorView, _selection: Option<Selection>) -> Vec<Decoration> {
        Vec::new()
    }
}

/// The DOM-bound editor view.
pub struct EditorView {
    root: Element,
    schema: Schema,
    doc: Node,
    /// Descriptors mirroring `doc.content()` children. The document node
    /// itself is "transparent" — its children become the direct children of
    /// the root element.
    children: Vec<ViewDesc>,
    blocks: BlockIndex,
    mutations: Mutations,
    /// `true` while an IME composition is in progress — adapters wire
    /// `compositionstart`/`compositionend` to flip it. While set,
    /// [`read_dom_changes`](EditorView::read_dom_changes) returns `None` so
    /// transient intermediate-glyph states never trigger transactions.
    composing: Cell<bool>,
    /// Decorations currently applied on top of the rendered DOM.
    decorations: Vec<Decoration>,
    /// DOM-aware plugins consulted for event handling and decorations.
    plugins: Vec<Box<dyn ViewPlugin>>,
    /// The overlay layer for inline (range-level) decorations, created lazily
    /// as a *sibling* of `root`. Kept out of `root` so it never shifts the
    /// root's child indexing that selection mapping depends on.
    overlay: Option<Element>,
}

impl std::fmt::Debug for EditorView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditorView")
            .field("doc", &self.doc)
            .field("children", &self.children)
            .field("decorations", &self.decorations)
            .field("plugins", &self.plugins.len())
            .finish_non_exhaustive()
    }
}

impl Drop for EditorView {
    fn drop(&mut self) {
        // The inline-decoration overlay is a sibling of `root`, so it would
        // otherwise outlive the view when the adapter removes the editor.
        if let Some(layer) = &self.overlay {
            if let Some(parent) = layer.parent_element() {
                let _ = parent.remove_child(layer);
            }
        }
    }
}

impl EditorView {
    /// Mount `doc` into `root`, marking the latter `contenteditable` and
    /// replacing any pre-existing children. Also sets `tabindex="0"` so the
    /// editor is reachable via the keyboard's Tab focus chain (a11y baseline);
    /// callers can change it later with [`set_tabindex`](EditorView::set_tabindex).
    pub fn mount(doc: Node, schema: Schema, root: Element) -> Self {
        let _ = root.set_attribute("contenteditable", "true");
        if !root.has_attribute("tabindex") {
            let _ = root.set_attribute("tabindex", "0");
        }
        let document = root
            .owner_document()
            .expect("root element has an owner Document");

        // Empty `root`.
        while let Some(child) = root.first_child() {
            if root.remove_child(&child).is_err() {
                break; // never spin if a child can't be removed
            }
        }

        let mut children = Vec::with_capacity(doc.child_count());
        for child in doc.content().iter() {
            let desc = render(child, &document);
            let _ = root.append_child(&desc.dom_node());
            children.push(desc);
        }

        EditorView {
            blocks: BlockIndex::new(&children),
            mutations: Mutations::new(&root),
            root,
            schema,
            doc,
            children,
            composing: Cell::new(false),
            decorations: Vec::new(),
            plugins: Vec::new(),
            overlay: None,
        }
    }

    /// Install the DOM-aware [`ViewPlugin`]s (replacing any existing set).
    pub fn set_view_plugins(&mut self, plugins: Vec<Box<dyn ViewPlugin>>) {
        self.plugins = plugins;
    }

    /// Offer a raw DOM event to each view plugin in turn; returns the first
    /// [`ViewAction`] a plugin produces (the adapter applies it to state).
    pub fn handle_view_event(&self, event: &web_sys::Event) -> Option<ViewAction> {
        for p in &self.plugins {
            if let Some(action) = p.handle_event(self, event) {
                return Some(action);
            }
        }
        None
    }

    /// Recompute decorations from every plugin for the given selection and
    /// apply them. Adapters call this after the state signal changes.
    pub fn refresh_view_decorations(&mut self, selection: Option<Selection>) {
        let decos: Vec<Decoration> = self
            .plugins
            .iter()
            .flat_map(|p| p.decorations(self, selection))
            .collect();
        self.set_decorations(decos);
    }

    /// Map a viewport point to the document position just before the
    /// innermost rendered node element under it (walking up from
    /// `elementFromPoint` to the nearest node in the view tree). Used by
    /// pointer-driven plugins (e.g. table cell drag-select). `None` if the
    /// point isn't over the editor.
    pub fn pos_at_point(&self, x: f32, y: f32) -> Option<usize> {
        let document = web_sys::window()?.document()?;
        let mut el = document.element_from_point(x, y)?;
        loop {
            if let Some(pos) = pos_before_element(&self.children, 0, &el) {
                return Some(pos);
            }
            let parent = el.parent_element()?;
            let same_root = parent.is_same_node(Some(self.root.as_ref()));
            if !same_root && !self.root.contains(Some(parent.as_ref())) {
                return None;
            }
            el = parent;
        }
    }

    /// The DOM element of the node that begins at document position `pos`
    /// (any depth — block or nested cell). Used by pointer plugins to read
    /// a cell's geometry (e.g. for column-resize hit-testing).
    pub fn node_dom_at(&self, pos: usize) -> Option<Element> {
        dom_element_at(&self.children, 0, pos).cloned()
    }

    /// Replace the set of decorations applied on top of the rendered DOM.
    /// Previous decorations are removed; new ones are applied. Decorations
    /// that target positions outside the current document are silently
    /// skipped.
    ///
    /// [`Node`](Decoration::Node) decorations toggle a CSS class on the target
    /// element; [`Inline`](Decoration::Inline) decorations are drawn as boxes
    /// in an overlay layer that is rebuilt wholesale on every call.
    pub fn set_decorations(&mut self, decorations: Vec<Decoration>) {
        // Node decorations: remove the previous class set, then add the new.
        for d in &self.decorations {
            if matches!(d, Decoration::Node { .. }) {
                apply_decoration(&self.children, d, false);
            }
        }
        for d in &decorations {
            if matches!(d, Decoration::Node { .. }) {
                apply_decoration(&self.children, d, true);
            }
        }
        self.decorations = decorations;
        // Inline decorations: create the overlay layer only when needed, then
        // (re)paint it from the current decoration set.
        let any_inline = self
            .decorations
            .iter()
            .any(|d| matches!(d, Decoration::Inline { .. }));
        let _ = self.ensure_overlay(any_inline);
        self.paint_inline_overlay();
    }

    /// The decorations currently applied.
    pub fn decorations(&self) -> &[Decoration] {
        &self.decorations
    }

    /// Recompute the inline-decoration overlay against the *current* layout.
    ///
    /// The boxes are positioned from live client rects, so they only stay
    /// aligned with the text while the layout is unchanged. Adapters wire this
    /// to `scroll` (capture) and `resize` so highlights track the text when
    /// the geometry shifts without a document edit. A no-op when there is no
    /// overlay (i.e. no inline decorations).
    pub fn reposition_inline_decorations(&self) {
        self.paint_inline_overlay();
    }

    /// Clear and redraw the overlay boxes for the current inline decorations.
    /// Each inline range becomes one box per client rect (so a range spanning
    /// lines draws several boxes), positioned over the text it covers. The
    /// overlay is a sibling of `root`, so this never alters the editable DOM —
    /// typing and the diff/patch read-back are unaffected.
    ///
    /// Takes `&self`: it mutates the overlay element + document DOM (both
    /// interior-mutable handles) but no view field, so `scroll`/`resize`
    /// handlers can call it through a shared reference.
    fn paint_inline_overlay(&self) {
        let Some(layer) = &self.overlay else {
            return;
        };
        layer.set_inner_html("");
        let Some(document) = self.root.owner_document() else {
            return;
        };
        // The overlay sits at its containing block's origin; its own client
        // rect gives that origin in viewport coordinates, so each box can be
        // placed relative to it regardless of the positioning context.
        let origin = layer.get_bounding_client_rect();
        for d in &self.decorations {
            let Decoration::Inline { from, to, class } = d else {
                continue;
            };
            let (Some((sn, so)), Some((en, eo))) = (
                self.blocks.point(&self.root, &self.children, *from),
                self.blocks.point(&self.root, &self.children, *to),
            ) else {
                continue;
            };
            let Ok(range) = document.create_range() else {
                continue;
            };
            if range.set_start(&sn, so).is_err() || range.set_end(&en, eo).is_err() {
                continue;
            }
            let Some(rects) = range.get_client_rects() else {
                continue;
            };
            for i in 0..rects.length() {
                let Some(r) = rects.get(i) else { continue };
                if r.width() <= 0.0 && r.height() <= 0.0 {
                    continue;
                }
                let Ok(box_el) = document.create_element("span") else {
                    continue;
                };
                let _ = box_el.set_attribute("class", class);
                let style = format!(
                    "position:absolute;left:{:.2}px;top:{:.2}px;width:{:.2}px;\
                     height:{:.2}px;pointer-events:none;",
                    r.left() - origin.left(),
                    r.top() - origin.top(),
                    r.width(),
                    r.height(),
                );
                let _ = box_el.set_attribute("style", &style);
                let _ = layer.append_child(&box_el);
            }
        }
    }

    /// The overlay layer, created as a sibling of `root` on first need. When
    /// `want` is false and no overlay exists yet, returns `None` (don't make
    /// one only to clear it). `None` too if `root` has no parent to host it.
    fn ensure_overlay(&mut self, want: bool) -> Option<Element> {
        if let Some(layer) = &self.overlay {
            return Some(layer.clone());
        }
        if !want {
            return None;
        }
        let parent = self.root.parent_element()?;
        let document = self.root.owner_document()?;
        let layer = document.create_element("div").ok()?;
        let _ = layer.set_attribute("class", "taino-deco-layer");
        let _ = layer.set_attribute(
            "style",
            "position:absolute;left:0;top:0;width:0;height:0;pointer-events:none;",
        );
        let _ = parent.append_child(&layer);
        self.overlay = Some(layer.clone());
        Some(layer)
    }

    /// Programmatically focus the editor.
    pub fn focus(&self) -> Result<(), JsValue> {
        let el: web_sys::HtmlElement = self.root.clone().dyn_into()?;
        el.focus()
    }

    /// Whether the editor is the document's active (focused) element.
    pub fn has_focus(&self) -> bool {
        let Some(document) = self.root.owner_document() else {
            return false;
        };
        let Some(active) = document.active_element() else {
            return false;
        };
        wasm_bindgen::JsValue::from(active) == wasm_bindgen::JsValue::from(&self.root)
    }

    /// Override the tab index. Pass `-1` to take the editor out of the Tab
    /// focus chain (mouse-only); `0` to put it back in normal flow.
    pub fn set_tabindex(&self, n: i32) {
        let _ = self.root.set_attribute("tabindex", &n.to_string());
    }

    /// Wire this from the host's `compositionstart` event handler.
    pub fn composition_start(&self) {
        self.composing.set(true);
    }

    /// Wire this from the host's `compositionend` event handler. The
    /// committed text is now stable in the DOM, so `read_dom_changes()`
    /// will once again report changes.
    pub fn composition_end(&self) {
        self.composing.set(false);
    }

    /// Whether an IME composition is in progress.
    pub fn is_composing(&self) -> bool {
        self.composing.get()
    }

    /// The mounted root element.
    pub fn root(&self) -> &Element {
        &self.root
    }

    /// The schema this view was mounted against.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The current document.
    pub fn doc(&self) -> &Node {
        &self.doc
    }

    /// The view descriptors mirroring the document's top-level children.
    pub fn children(&self) -> &[ViewDesc] {
        &self.children
    }

    /// Write the editor selection to the browser's `window.getSelection()`.
    ///
    /// Text selections map both endpoints; node selections collapse to the
    /// node's start/end positions; an all-selection covers the whole root.
    /// Returns `Err` if the underlying DOM call rejects (e.g. no window).
    pub fn set_selection(&self, sel: Selection) -> Result<(), JsValue> {
        let window = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?;
        let selection = window
            .get_selection()?
            .ok_or_else(|| JsValue::from_str("no Selection api"))?;

        let (anchor_pos, head_pos) = match sel {
            Selection::Text { anchor, head } => (anchor, head),
            Selection::Node { pos } => {
                let len = self.doc.node_at(pos).map(|n| n.node_size()).unwrap_or(0);
                (pos, pos + len)
            }
            Selection::Cell { anchor, head } => {
                // Render as a contiguous range covering both cells. A
                // browser Range can't paint a true rectangular cell
                // selection; the editor highlights cells via decorations.
                let lo = anchor.min(head);
                let hi = anchor.max(head);
                let hi_end = self
                    .doc
                    .node_at(hi)
                    .map(|n| hi + n.node_size())
                    .unwrap_or(hi);
                (lo, hi_end)
            }
            Selection::All => (0, self.doc.content().size()),
        };

        let (anchor_node, anchor_off) = self
            .blocks
            .point(&self.root, &self.children, anchor_pos)
            .ok_or_else(|| JsValue::from_str("anchor out of range"))?;
        let (focus_node, focus_off) = self
            .blocks
            .point(&self.root, &self.children, head_pos)
            .ok_or_else(|| JsValue::from_str("head out of range"))?;

        selection.remove_all_ranges()?;
        selection.set_base_and_extent(&anchor_node, anchor_off, &focus_node, focus_off)
    }

    /// Read the current browser selection and translate its endpoints back
    /// into a doc-level [`Selection::Text`]. `None` if the browser has no
    /// selection (or anchor/focus are outside the mounted root).
    pub fn read_selection(&self) -> Option<Selection> {
        let window = web_sys::window()?;
        let selection = window.get_selection().ok().flatten()?;
        let anchor_node = selection.anchor_node()?;
        let anchor = self.blocks.position(
            &self.root,
            &self.children,
            &anchor_node,
            selection.anchor_offset(),
        )?;
        let head = if selection.is_collapsed() {
            anchor
        } else {
            self.blocks.position(
                &self.root,
                &self.children,
                &selection.focus_node()?,
                selection.focus_offset(),
            )?
        };
        Some(Selection::Text { anchor, head })
    }

    /// Detect a divergence between a text node's DOM contents and its
    /// document text (the typical effect of typing/IME), and produce a
    /// [`Transform`] that, when applied to the current doc, brings them back
    /// into sync. Returns `None` if every text run matches.
    ///
    /// Only blocks observed to have changed are checked. Adapters call this
    /// from the input handler to reconcile the first divergent text run.
    /// During an IME composition (see [`composition_start`]) it returns
    /// `None` so transient glyph states never produce transactions; the
    /// host commits the change from the `compositionend` handler after
    /// calling [`composition_end`].
    ///
    /// [`composition_start`]: EditorView::composition_start
    /// [`composition_end`]: EditorView::composition_end
    pub fn read_dom_changes(&self) -> Option<Transform> {
        if self.composing.get() {
            return None;
        }
        let blocks = self.mutations.changed(&self.blocks, &self.children);
        for (slot, &i) in blocks.iter().enumerate() {
            if slot > 0 && blocks[slot - 1] == i {
                continue;
            }
            let block = std::slice::from_ref(&self.children[i]);
            if let Some(change) = self.read_block_change(block, self.blocks.starts[i]) {
                self.mutations
                    .report(i, &blocks[slot + 1..], &self.children);
                return Some(change);
            }
        }
        None
    }

    fn read_block_change(&self, block: &[ViewDesc], base: usize) -> Option<Transform> {
        let mut found = None;
        collect_text_changes(block, base, &mut |desc, doc_pos| {
            if found.is_some() {
                return;
            }
            if let ViewDesc::Text { node, text, .. } = desc {
                let dom_data = text.data();
                let doc_text = node.text().unwrap_or("");
                if dom_data != doc_text {
                    let caret = text
                        .owner_document()
                        .and_then(|doc| doc.get_selection().ok().flatten())
                        .filter(|sel| {
                            sel.is_collapsed() && text.is_same_node(sel.focus_node().as_ref())
                        })
                        .map(|sel| scalar_offset(&dom_data, sel.focus_offset()));
                    if let Some((offset, old_len, new_part)) = find_diff(doc_text, &dom_data, caret)
                    {
                        found = Some((doc_pos + offset, old_len, new_part, node.clone()));
                    }
                }
            }
        });
        if let Some((pos, old_len, new_text, prev_text_node)) = found {
            let mut transform = Transform::new(self.doc.clone());
            let replacement = if new_text.is_empty() {
                Slice::empty()
            } else {
                let new_node = self
                    .schema
                    .text(&new_text, prev_text_node.marks().to_vec())
                    .ok()?;
                Slice::new(Fragment::from_node(new_node), 0, 0)
            };
            transform
                .replace(pos, pos + old_len, replacement, &self.schema)
                .ok()?;
            return Some(transform);
        }

        // No existing text run changed. Detect text the browser inserted into a
        // previously-empty textblock (no text descriptor exists to diff), e.g.
        // typing into the new paragraph created by pressing Enter.
        if let Some((pos, text)) = find_empty_block_text(block, base) {
            let new_node = self.schema.text(&text, vec![]).ok()?;
            let mut transform = Transform::new(self.doc.clone());
            transform
                .replace(
                    pos,
                    pos,
                    Slice::new(Fragment::from_node(new_node), 0, 0),
                    &self.schema,
                )
                .ok()?;
            return Some(transform);
        }
        None
    }

    /// The currently-selected document range (or, when the selection lies
    /// outside the mounted root, `None`).
    fn paste_range(&self) -> Option<(usize, usize)> {
        let sel = self.read_selection()?;
        Some(match sel {
            Selection::Text { anchor, head } => (anchor.min(head), anchor.max(head)),
            Selection::Node { pos } => {
                let len = self.doc.node_at(pos).map(|n| n.node_size()).unwrap_or(0);
                (pos, pos + len)
            }
            Selection::Cell { anchor, head } => {
                let lo = anchor.min(head);
                let hi = anchor.max(head);
                let hi_end = self
                    .doc
                    .node_at(hi)
                    .map(|n| hi + n.node_size())
                    .unwrap_or(hi);
                (lo, hi_end)
            }
            Selection::All => (0, self.doc.content().size()),
        })
    }

    /// Paste plain text at the current DOM selection, returning the
    /// resulting [`Transform`]. The text becomes a new text node with no
    /// marks; the prior selection is replaced (range or caret).
    pub fn paste_text(&self, text: &str) -> Option<Transform> {
        let (from, to) = self.paste_range()?;
        let mut transform = Transform::new(self.doc.clone());
        let slice = if text.is_empty() {
            Slice::empty()
        } else {
            let node = self.schema.text(text, vec![]).ok()?;
            Slice::new(Fragment::from_node(node), 0, 0)
        };
        transform.replace(from, to, slice, &self.schema).ok()?;
        Some(transform)
    }

    /// Paste HTML at the current DOM selection. The HTML is parsed through
    /// [`Schema::parse_html`] — which is already strict and depth-bounded,
    /// so untrusted clipboard content cannot inject schema-illegal
    /// structure — and the resulting blocks are spliced into the range.
    /// Returns `None` when parsing fails or the replacement would violate
    /// the schema for the destination.
    pub fn paste_html(&self, html: &str) -> Option<Transform> {
        let parsed = self.schema.parse_html(html).ok()?;
        let (from, to) = self.paste_range()?;
        let slice = Slice::new(parsed.content().clone(), 0, 0);
        let mut transform = Transform::new(self.doc.clone());
        transform.replace(from, to, slice, &self.schema).ok()?;
        Some(transform)
    }

    /// Paste Markdown at the current DOM selection. The text is parsed
    /// through [`taino_edit_core::markdown::parse_markdown`] and validated
    /// against the schema, so unknown constructs are dropped rather than
    /// breaking the doc. Adapters prefer this over `paste_text` when the
    /// clipboard advertises `text/markdown`.
    pub fn paste_markdown(&self, md: &str) -> Option<Transform> {
        let parsed = taino_edit_core::markdown::parse_markdown(&self.schema, md).ok()?;
        let (from, to) = self.paste_range()?;
        let slice = Slice::new(parsed.content().clone(), 0, 0);
        let mut transform = Transform::new(self.doc.clone());
        transform.replace(from, to, slice, &self.schema).ok()?;
        Some(transform)
    }

    /// Extract a [`Slice`] of the document between `from` and `to` — what
    /// adapters dispatch as the "dragged content" on `dragstart`. Returns
    /// `None` if the range is out of bounds.
    pub fn extract_slice(&self, from: usize, to: usize) -> Option<Slice> {
        self.doc.slice(from, to).ok()
    }

    /// Insert `slice` at document position `at`, producing the
    /// [`Transform`] that commits the drop. Returns `None` when the
    /// resulting doc would violate the schema (e.g. dropping a block into
    /// inline content).
    pub fn drop_slice(&self, slice: &Slice, at: usize) -> Option<Transform> {
        let mut transform = Transform::new(self.doc.clone());
        transform
            .replace(at, at, slice.clone(), &self.schema)
            .ok()?;
        Some(transform)
    }

    /// Reconcile the mounted DOM with `new_doc`, performing minimal
    /// mutations: identical subtrees are kept, text-only changes set
    /// `nodeValue` in place, same-type elements recurse, and only nodes that
    /// truly changed are removed/replaced/appended.
    pub fn update(&mut self, new_doc: Node) {
        if self.doc == new_doc {
            return;
        }
        self.mutations.flush();
        let document = self
            .root
            .owner_document()
            .expect("root element has an owner Document");
        let changed = patch_children(
            &document,
            &self.root,
            &mut self.children,
            new_doc.content().children(),
        );
        self.blocks.refresh(&self.children, changed);
        self.doc = new_doc;
        self.mutations.rendered();
    }
}

/// Build a `ViewDesc` for `node`, creating its DOM subtree along the way.
fn render(node: &Node, document: &Document) -> ViewDesc {
    if node.is_text() {
        return render_text(node, document);
    }

    let dom_el = match node.node_type().spec().to_dom {
        Some(f) => create_element(document, &f(node)),
        // Transparent / unrendered nodes still need *some* container so
        // editing inside them works; a `<span>` is the conservative default.
        None => document
            .create_element("span")
            .expect("create_element succeeds for `span`"),
    };

    let mut children = Vec::with_capacity(node.child_count());
    for child in node.content().iter() {
        let cd = render(child, document);
        let _ = dom_el.append_child(&cd.dom_node());
        children.push(cd);
    }

    // An empty textblock needs a trailing <br> to be focusable / typable.
    if children.is_empty() && is_textblock(node) {
        append_trailing_break(document, &dom_el);
    }

    ViewDesc::Element {
        node: node.clone(),
        dom: dom_el,
        children,
    }
}

/// Render a text node, wrapping it with the DOM elements declared by its
/// marks (innermost = the raw text node).
fn render_text(node: &Node, document: &Document) -> ViewDesc {
    let text_node = document.create_text_node(node.text().unwrap_or(""));
    let mut current: web_sys::Node = text_node.clone().into();
    let mut wrapper: Option<Element> = None;
    for mark in node.marks() {
        let Some(f) = mark.mark_type().spec().to_dom else {
            continue;
        };
        let el = create_element(document, &f(mark));
        let _ = el.append_child(&current);
        current = el.clone().into();
        wrapper = Some(el);
    }
    ViewDesc::Text {
        node: node.clone(),
        text: text_node,
        wrapper,
    }
}

// The trailing-break marker and the textblock predicate live in
// `view_html`, shared with the host-safe serializer so the SSR markup and
// the mounted DOM can never disagree about either.
use crate::view_html::{is_textblock, TRAILING_BREAK_ATTR};

/// Append a synthetic trailing `<br>` to `el`.
fn append_trailing_break(document: &Document, el: &Element) {
    if let Ok(br) = document.create_element("br") {
        let _ = br.set_attribute(TRAILING_BREAK_ATTR, "");
        let _ = el.append_child(&br);
    }
}

/// Our trailing break among `el`'s **direct** children (never a descendant —
/// we must not touch a nested block's break).
fn direct_trailing_break(el: &Element) -> Option<Element> {
    let kids = el.child_nodes();
    for i in 0..kids.length() {
        if let Some(node) = kids.item(i) {
            if let Ok(e) = node.dyn_into::<Element>() {
                if e.has_attribute(TRAILING_BREAK_ATTR) {
                    return Some(e);
                }
            }
        }
    }
    None
}

/// Add our trailing break when `empty` and missing; remove it when not empty.
fn reconcile_trailing_break(document: &Document, el: &Element, empty: bool) {
    let existing = direct_trailing_break(el);
    match (empty, existing) {
        (true, None) => append_trailing_break(document, el),
        (false, Some(br)) => {
            if let Some(parent) = br.parent_node() {
                let _ = parent.remove_child(&br);
            }
        }
        _ => {}
    }
}

/// Concatenated data of `el`'s direct child *text* nodes (ignoring element
/// children such as the trailing `<br>`). Used to detect text the browser
/// inserted into a previously-empty textblock.
fn direct_text(el: &Element) -> String {
    let kids = el.child_nodes();
    let mut s = String::new();
    for i in 0..kids.length() {
        if let Some(n) = kids.item(i) {
            if n.node_type() == web_sys::Node::TEXT_NODE {
                if let Some(d) = n.text_content() {
                    s.push_str(&d);
                }
            }
        }
    }
    s
}

/// Find the first empty textblock whose DOM has gained text (the browser
/// inserting a character into a previously-empty block), returning the
/// document position just inside it and the typed text. Walks in document
/// order, mirroring [`collect_text_changes`]' position model.
fn find_empty_block_text(descs: &[ViewDesc], base: usize) -> Option<(usize, String)> {
    let mut pos = base;
    for d in descs {
        match d {
            ViewDesc::Text { node, .. } => pos += node.node_size(),
            ViewDesc::Element {
                node,
                dom,
                children,
            } => {
                let content_start = pos + 1;
                if children.is_empty() {
                    if is_textblock(node) {
                        let txt = direct_text(dom);
                        if !txt.is_empty() {
                            return Some((content_start, txt));
                        }
                    }
                } else if let Some(found) = find_empty_block_text(children, content_start) {
                    return Some(found);
                }
                pos += node.node_size();
            }
        }
    }
    None
}

/// Materialize a [`DomSpec`] into a `web_sys::Element` (tag + attrs).
fn create_element(document: &Document, spec: &DomSpec) -> Element {
    let el = document
        .create_element(spec.tag())
        .expect("create_element succeeds for spec tag");
    for (name, value) in spec.attrs() {
        let _ = el.set_attribute(name, value);
    }
    el
}

/// Walk descs in doc order, calling `visit` for each descriptor with its
/// absolute document position at the start of the descriptor's coverage.
fn collect_text_changes(
    descs: &[ViewDesc],
    base: usize,
    visit: &mut dyn FnMut(&ViewDesc, usize),
) -> usize {
    let mut pos = base;
    for d in descs {
        match d {
            ViewDesc::Text { node, .. } => {
                visit(d, pos);
                pos += node.node_size();
            }
            ViewDesc::Element { node, children, .. } => {
                collect_text_changes(children, pos + 1, visit);
                pos += node.node_size();
            }
        }
    }
    pos
}

// ---- decorations --------------------------------------------------------

fn apply_decoration(children: &[ViewDesc], deco: &Decoration, add: bool) {
    match deco {
        Decoration::Node { pos, class } => {
            if let Some(dom) = dom_element_at(children, 0, *pos) {
                let list = dom.class_list();
                if add {
                    let _ = list.add_1(class);
                } else {
                    let _ = list.remove_1(class);
                }
            }
        }
        // Inline decorations are drawn in the overlay layer, not by toggling
        // a class on document DOM — see `EditorView::render_inline_overlay`.
        Decoration::Inline { .. } => {}
    }
}

/// The document position directly before the node whose DOM element is
/// `target`, searched recursively. `None` if `target` isn't a node element
/// in the view tree.
fn pos_before_element(children: &[ViewDesc], base: usize, target: &Element) -> Option<usize> {
    let mut pos = base;
    for c in children {
        match c {
            ViewDesc::Text { node, .. } => {
                pos += node.node_size();
            }
            ViewDesc::Element {
                node,
                dom,
                children: kids,
            } => {
                if dom.is_same_node(Some(target.as_ref())) {
                    return Some(pos);
                }
                if let Some(p) = pos_before_element(kids, pos + 1, target) {
                    return Some(p);
                }
                pos += node.node_size();
            }
        }
    }
    None
}

/// The DOM element of the node that begins exactly at `target`, searched
/// recursively through element descriptors. `base` is the document position
/// just inside the parent of `children`. Returns the element for nested
/// nodes too (e.g. a table cell), not just top-level blocks.
fn dom_element_at(children: &[ViewDesc], base: usize, target: usize) -> Option<&Element> {
    let mut pos = base;
    for c in children {
        match c {
            ViewDesc::Text { node, .. } => {
                pos += node.node_size();
            }
            ViewDesc::Element {
                node,
                dom,
                children: kids,
            } => {
                if pos == target {
                    return Some(dom);
                }
                let size = node.node_size();
                if target > pos && target < pos + size {
                    if let Some(e) = dom_element_at(kids, pos + 1, target) {
                        return Some(e);
                    }
                }
                pos += size;
            }
        }
    }
    None
}

// ---- diff / patch -------------------------------------------------------

/// Same type + attrs + marks — i.e. only the inline content differs.
fn same_markup(a: &Node, b: &Node) -> bool {
    a.node_type() == b.node_type() && a.attrs() == b.attrs() && a.marks() == b.marks()
}

/// Only reconcile the changed middle. Keep the actual descriptors and DOM
/// nodes at both edges, even when an insertion shifts the entire suffix.
/// Return the indices whose DOM keys may have changed or moved.
fn patch_children(
    document: &Document,
    parent: &Element,
    children: &mut Vec<ViewDesc>,
    new: &[Node],
) -> std::ops::Range<usize> {
    let first = children
        .iter()
        .zip(new)
        .take_while(|(a, b)| a.node() == *b)
        .count();
    let tail = children[first..]
        .iter()
        .rev()
        .zip(new[first..].iter().rev())
        .take_while(|(a, b)| a.node() == *b)
        .count();
    let old_end = children.len() - tail;
    let new_end = new.len() - tail;
    let common = old_end.min(new_end);
    // A single contiguous insertion or deletion already has an empty
    // middle on one side. Only check for multiple gaps when both remain.
    if old_end != new_end
        && first < common
        && patch_interleaved(
            document,
            parent,
            children,
            first..old_end,
            &new[first..new_end],
        )
    {
        // Unchanged nodes, including the suffix, can have new block indices.
        return first..new.len();
    }
    for (desc, node) in children[first..common].iter_mut().zip(&new[first..common]) {
        if desc.node() != node && !try_patch(document, desc, node) {
            let fresh = render(node, document);
            let _ = parent.replace_child(&fresh.dom_node(), &desc.dom_node());
            *desc = fresh;
        }
    }
    if old_end == new_end {
        return first..new_end;
    }
    let before = children.get(old_end).map(ViewDesc::dom_node);
    for removed in children.drain(common..old_end) {
        let _ = parent.remove_child(&removed.dom_node());
    }
    let inserted = new[common..new_end].iter().map(|node| {
        let desc = render(node, document);
        let _ = parent.insert_before(&desc.dom_node(), before.as_ref());
        desc
    });
    children.splice(common..common, inserted);
    first..new.len()
}

/// Multiple insertions or deletions can shift every later sibling. Check
/// that the shorter sequence occurs in order before touching the DOM, so
/// mixed edits can still use the normal positional patch. Both passes
/// consume matches from left to right, including repeated identical nodes.
fn patch_interleaved(
    document: &Document,
    parent: &Element,
    children: &mut Vec<ViewDesc>,
    range: std::ops::Range<usize>,
    new: &[Node],
) -> bool {
    let mut old_nodes = children[range.clone()].iter().map(ViewDesc::node);
    let mut new_nodes = new.iter();
    let inserting = new.len() > range.len();
    let matches = if inserting {
        old_nodes.all(|old| new_nodes.any(|node| node == old))
    } else {
        new_nodes.all(|node| old_nodes.any(|old| node == old))
    };
    if !matches {
        return false;
    }

    let first = range.start;
    let mut result = Vec::with_capacity(new.len());
    if inserting {
        let suffix = children.get(range.end).map(ViewDesc::dom_node);
        let mut old = children.drain(range).peekable();
        for node in new {
            if old.peek().is_some_and(|desc| desc.node() == node) {
                result.push(old.next().unwrap());
            } else {
                let before = old.peek().map(|desc| desc.dom_node());
                let fresh = render(node, document);
                let _ =
                    parent.insert_before(&fresh.dom_node(), before.as_ref().or(suffix.as_ref()));
                result.push(fresh);
            }
        }
    } else {
        let mut keep = new.iter().peekable();
        for desc in children.drain(range) {
            if keep.peek().is_some_and(|node| desc.node() == *node) {
                result.push(desc);
                keep.next();
            } else {
                let _ = parent.remove_child(&desc.dom_node());
            }
        }
    }
    children.splice(first..first, result);
    true
}

/// Reuse an existing node when its DOM representation is compatible.
fn try_patch(document: &Document, old: &mut ViewDesc, new: &Node) -> bool {
    match old {
        ViewDesc::Text { node, text, .. } => {
            if !new.is_text() || !same_markup(node, new) {
                return false;
            }
            let value = new.text().unwrap_or_default();
            if text.data() != value {
                text.set_data(value);
            }
            *node = new.clone();
        }
        ViewDesc::Element {
            node,
            dom,
            children,
        } => {
            if new.is_text() || !same_markup(node, new) {
                return false;
            }
            // Empty blocks may have a trailing break and browser-inserted
            // text that has just been committed to the model.
            if children.is_empty() {
                dom.set_text_content(None);
            }
            patch_children(document, dom, children, new.content().children());
            if is_textblock(new) {
                reconcile_trailing_break(document, dom, children.is_empty());
            }
            *node = new.clone();
        }
    }
    true
}

fn find_diff(a: &str, b: &str, caret: Option<usize>) -> Option<(usize, usize, String)> {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let a_len = a_chars.len();
    let b_len = b_chars.len();

    // With repeated characters several diffs describe the same text. Prefer
    // the insertion/deletion ending at the browser caret when it is exact.
    if let Some(end) = caret.filter(|&end| end <= b_len) {
        let inserted = b_len.saturating_sub(a_len);
        let removed = a_len.saturating_sub(b_len);
        if (inserted > 0 || removed > 0) && end >= inserted {
            let start = end - inserted;
            if a_chars[..start] == b_chars[..start] && a_chars[start + removed..] == b_chars[end..]
            {
                return Some((start, removed, b_chars[start..end].iter().collect()));
            }
        }
    }
    let mut prefix_len = 0;
    while prefix_len < a_len && prefix_len < b_len && a_chars[prefix_len] == b_chars[prefix_len] {
        prefix_len += 1;
    }

    if prefix_len == a_len && prefix_len == b_len {
        return None;
    }

    let mut suffix_len = 0;
    while suffix_len < a_len - prefix_len
        && suffix_len < b_len - prefix_len
        && a_chars[a_len - 1 - suffix_len] == b_chars[b_len - 1 - suffix_len]
    {
        suffix_len += 1;
    }

    let old_start = prefix_len;
    let old_end = a_len - suffix_len;
    let new_end = b_len - suffix_len;

    let new_part: String = b_chars[old_start..new_end].iter().collect();
    Some((old_start, old_end - old_start, new_part))
}
