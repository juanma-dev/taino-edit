//! Keep browser edits pending until the input handler reads them. The observer
//! callback and the input event can arrive in either order, especially with IME.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use js_sys::Array;
use wasm_bindgen::{closure::Closure, JsCast};
use web_sys::{Element, MutationObserver, MutationObserverInit, MutationRecord, Node};

use crate::{position_map::BlockIndex, ViewDesc};

pub(crate) struct Mutations {
    observer: MutationObserver,
    _callback: Closure<dyn FnMut(Array)>,
    targets: Rc<RefCell<Vec<Node>>>,
    reported: Cell<Option<usize>>,
}

fn collect(records: Array, targets: &RefCell<Vec<Node>>) {
    let mut nodes = targets.borrow_mut();
    for record in records.iter() {
        if let Some(node) = record.unchecked_into::<MutationRecord>().target() {
            nodes.push(node);
        }
    }
}

impl Mutations {
    pub fn new(root: &Element) -> Self {
        let targets = Rc::new(RefCell::new(Vec::new()));
        let pending = targets.clone();
        let callback = Closure::<dyn FnMut(Array)>::new(move |records| collect(records, &pending));
        let observer =
            MutationObserver::new(callback.as_ref().unchecked_ref()).expect("mutation observer");
        let options = MutationObserverInit::new();
        options.set_subtree(true);
        options.set_character_data(true);
        options.set_child_list(true);
        observer
            .observe_with_options(root, &options)
            .expect("observe editor");
        Self {
            observer,
            _callback: callback,
            targets,
            reported: Cell::new(None),
        }
    }

    pub fn flush(&self) {
        collect(self.observer.take_records(), &self.targets);
    }

    /// Rendering is synchronous. These records describe our own patch.
    pub fn rendered(&self) {
        self.observer.take_records();
        self.reported.set(None);
    }

    pub fn changed(&self, index: &BlockIndex, children: &[ViewDesc]) -> Vec<usize> {
        self.flush();
        let mut blocks: Vec<_> = self
            .targets
            .borrow_mut()
            .drain(..)
            .filter_map(|node| index.block(children, &node))
            .chain(self.reported.take())
            .collect();
        blocks.sort_unstable();
        blocks
    }

    // A transform consumes one divergent run. Repeat that result until
    // update(), and carry any other mutations (even in the same block)
    // across the patch by DOM identity in case their indices shift.
    pub fn report(&self, block: usize, pending: &[usize], children: &[ViewDesc]) {
        self.reported.set(Some(block));
        self.targets
            .borrow_mut()
            .extend(pending.iter().map(|&i| children[i].dom_node()));
    }
}

impl Drop for Mutations {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}
