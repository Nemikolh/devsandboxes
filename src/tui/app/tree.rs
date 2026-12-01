//! Instances-tree selection and navigation: clamping, collapse/expand, and
//! parent jumps.

use crate::tui::data::{Node, ORPHANS_NAME, group_key};
use crate::tui::remote::instance_key;

use super::{App, Tab};

impl App {
    pub(super) fn select_up(&mut self) {
        let slot = self.tab.index();
        self.selected[slot] = self.selected[slot].saturating_sub(1);
        self.needs_proc_fetch = true;
    }

    pub(super) fn select_down(&mut self) {
        let rows = self.row_count();
        if rows == 0 {
            return;
        }
        let slot = self.tab.index();
        self.selected[slot] = (self.selected[slot] + 1).min(rows - 1);
        self.needs_proc_fetch = true;
    }

    fn collapse_key(&self, node: Node) -> Option<String> {
        let snapshot = self.snapshot.as_ref()?;
        match node {
            Node::Sandbox(i) => snapshot.sandboxes.get(i).map(|r| group_key(r).collapse_key()),
            Node::Orphans => Some(ORPHANS_NAME.to_string()),
            Node::Instance(_) | Node::Empty(_) | Node::Proc { .. } => None,
        }
    }

    pub(super) fn tree_expand(&mut self) {
        match self.selected_node() {
            Some(Node::Instance(_)) => self.expand_procs(),
            Some(node) => {
                if let Some(key) = self.collapse_key(node) {
                    self.collapsed.remove(&key);
                    self.clamp_selection();
                }
            }
            None => {}
        }
    }

    pub(super) fn tree_toggle(&mut self) {
        match self.selected_node() {
            Some(Node::Instance(_)) => {
                if let Some(name) = self.selected_instance_name() {
                    if !self.expanded_procs.remove(&name) {
                        self.expanded_procs.insert(name);
                        self.needs_proc_fetch = true;
                    }
                    self.clamp_selection();
                }
            }
            Some(node) => {
                if let Some(key) = self.collapse_key(node) {
                    if !self.collapsed.remove(&key) {
                        self.collapsed.insert(key);
                    }
                    self.clamp_selection();
                }
            }
            None => {}
        }
    }

    fn expand_procs(&mut self) {
        if let Some(name) = self.selected_instance_name() {
            if self.expanded_procs.insert(name) {
                self.needs_proc_fetch = true;
            }
            self.clamp_selection();
        }
    }

    pub(super) fn tree_collapse(&mut self) {
        let Some(node) = self.selected_node() else {
            return;
        };
        match node {
            Node::Sandbox(_) | Node::Orphans => {
                if let Some(key) = self.collapse_key(node) {
                    self.collapsed.insert(key);
                    self.clamp_selection();
                }
            }
            Node::Proc { instance, .. } => {
                if let Some(pos) = self.instance_node_position(instance) {
                    self.selected[Tab::Instances.index()] = pos;
                }
            }
            Node::Instance(_) => {
                if let Some(name) = self.selected_instance_name() {
                    if self.expanded_procs.remove(&name) {
                        self.clamp_selection();
                        return;
                    }
                }
                if let Some(parent) = self.parent_index(self.selected[Tab::Instances.index()]) {
                    self.selected[Tab::Instances.index()] = parent;
                }
            }
            Node::Empty(_) => {
                if let Some(parent) = self.parent_index(self.selected[Tab::Instances.index()]) {
                    self.selected[Tab::Instances.index()] = parent;
                }
            }
        }
    }

    pub(super) fn selected_instance_index(&self) -> Option<usize> {
        match self.selected_node()? {
            Node::Instance(i) => Some(i),
            Node::Proc { instance, .. } => Some(instance),
            _ => None,
        }
    }

    pub(super) fn selected_instance_name(&self) -> Option<String> {
        let snapshot = self.snapshot.as_ref()?;
        let idx = self.selected_instance_index()?;
        snapshot.instances.get(idx).map(instance_key)
    }

    fn instance_node_position(&self, instance: usize) -> Option<usize> {
        self.visible_nodes()
            .iter()
            .position(|n| matches!(n, Node::Instance(i) if *i == instance))
    }

    fn parent_index(&self, pos: usize) -> Option<usize> {
        let nodes = self.visible_nodes();
        nodes[..pos.min(nodes.len())]
            .iter()
            .rposition(|n| matches!(n, Node::Sandbox(_) | Node::Orphans))
    }
}

#[cfg(test)]
mod tests {
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;

    #[test]
    fn selection_clamps() {
        let mut app = new_app();
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.selected(), 0);

        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected(), 0);
    }

    #[test]
    fn selection_clamps_when_snapshot_shrinks() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(3));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 3);

        app.set_snapshot(snapshot_with(1));
        assert_eq!(app.selected(), 1);

        app.set_snapshot(snapshot_with(0));
        assert_eq!(app.selected(), 1);
    }

    #[test]
    fn left_on_instance_jumps_to_parent_sandbox() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(2));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 2);
        assert_eq!(app.selected_node(), Some(Node::Instance(1)));

        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected(), 0);
        assert_eq!(app.selected_node(), Some(Node::Sandbox(0)));
    }

    #[test]
    fn collapse_hides_children_and_reclamps_selection() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(2));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 2);

        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected(), 0);
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.visible_nodes(), vec![Node::Sandbox(0)]);
        assert_eq!(app.selected(), 0);

        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(
            app.visible_nodes(),
            vec![Node::Sandbox(0), Node::Instance(0), Node::Instance(1)],
        );
    }

    #[test]
    fn collapse_survives_snapshot_refresh_and_clamps() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(3));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 3);
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.visible_nodes().len(), 1);

        app.set_snapshot(snapshot_with(3));
        assert_eq!(app.visible_nodes().len(), 1);
        assert_eq!(app.selected(), 0);
    }

    #[test]
    fn right_on_instance_expands_procs_and_signals_fetch() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(1));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Right));
        assert!(app.expanded_procs.contains("inst0"));
        assert!(app.take_needs_proc_fetch());
        assert!(!app.take_needs_proc_fetch());
    }

    #[test]
    fn space_toggles_procs_on_instance() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(1));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char(' ')));
        assert!(app.expanded_procs.contains("inst0"));
        app.on_key(key(KeyCode::Char(' ')));
        assert!(!app.expanded_procs.contains("inst0"));
    }

    #[test]
    fn left_ladder_proc_to_instance_to_sandbox() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with(1));
        expand_with_rows(&mut app, "inst0", &["10", "20"]);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected_node(), Some(Node::Proc { instance: 0, row: 1 }));

        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected_node(), Some(Node::Instance(0)));
        assert!(app.expanded_procs.contains("inst0"));

        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected_node(), Some(Node::Instance(0)));
        assert!(!app.expanded_procs.contains("inst0"));

        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected_node(), Some(Node::Sandbox(0)));
    }

    fn mesh_app() -> App {
        let mut app = machine_app();
        let mut s = app.snapshot.clone().unwrap();
        for r in &mut s.sandboxes {
            r.mesh_root = Some("tree".into());
        }
        for r in &mut s.instances {
            r.mesh_root = Some("tree".into());
        }
        app.set_snapshot(s);
        app
    }

    #[test]
    fn unsigned_roots_on_two_machines_are_separate_groups() {
        let mut app = machine_app();
        let tree = [Node::Sandbox(0), Node::Instance(0), Node::Instance(1), Node::Sandbox(1), Node::Instance(2), Node::Instance(3)];
        assert_eq!(app.visible_nodes(), tree);
        let mut s = app.snapshot.clone().unwrap();
        s.sandboxes.reverse();
        s.instances.reverse();
        app.set_snapshot(s);
        assert_eq!(app.visible_nodes()[0], Node::Sandbox(1));
        app.set_snapshot(machine_app().snapshot.unwrap());

        app.selected[Tab::Instances.index()] = 3;
        app.on_key(key(KeyCode::Char(' ')));
        let boxed = crate::tui::data::group_key(&app.snapshot.as_ref().unwrap().sandboxes[1]).collapse_key();
        assert!(app.collapsed.contains(&boxed));
        assert_eq!(app.visible_nodes(), tree[..4]);
    }

    #[test]
    fn a_mesh_roots_rows_merge_across_machines() {
        let mut app = mesh_app();
        let tree = [Node::Sandbox(0), Node::Instance(0), Node::Instance(1), Node::Instance(2), Node::Instance(3)];
        assert_eq!(app.visible_nodes(), tree);
        let mut s = app.snapshot.clone().unwrap();
        s.sandboxes.reverse();
        app.set_snapshot(s);
        assert_eq!(app.visible_nodes()[..2], [Node::Sandbox(1), Node::Instance(0)]);
        assert_eq!(app.visible_nodes().len(), 5);
        let mut app = mesh_app();

        app.on_key(key(KeyCode::Char(' ')));
        let mesh = crate::tui::data::GroupKey::Mesh { root: "tree".into(), sandbox: "s".into() };
        assert!(app.collapsed.contains(&mesh.collapse_key()));
        assert_eq!(app.visible_nodes(), [Node::Sandbox(0)]);
        app.on_key(key(KeyCode::Char(' ')));

        app.selected[Tab::Instances.index()] = 3;
        assert_eq!(app.selected_instance_name().as_deref(), Some("box/inst0"));
        app.on_key(key(KeyCode::Right));
        assert!(app.expanded_procs.contains("box/inst0") && !app.expanded_procs.contains("inst0"));
        assert_eq!(app.visible_nodes()[4], Node::Proc { instance: 2, row: crate::tui::procs::MESSAGE_ROW });
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.selected_node(), Some(Node::Sandbox(0)));
    }

    #[test]
    fn two_roots_on_one_host_are_separate_groups() {
        let mut app = machine_app();
        let mut s = app.snapshot.clone().unwrap();
        let mut second = s.sandboxes[1].clone();
        second.root = Some("/r/two".into());
        s.sandboxes.push(second);
        s.instances[3].root = Some("/r/two".into());
        app.set_snapshot(s);
        assert_eq!(
            app.visible_nodes(),
            [Node::Sandbox(0), Node::Instance(0), Node::Instance(1), Node::Sandbox(1), Node::Instance(2), Node::Sandbox(2), Node::Instance(3)]
        );
    }

    #[test]
    fn a_rootless_instance_backfills_into_the_mesh_group() {
        let mut app = machine_app();
        let mut s = app.snapshot.clone().unwrap();
        s.sandboxes[0].mesh_root = Some("tree".into());
        s.instances[0].mesh_root = Some("tree".into());
        s.instances[1].mesh_root = Some("tree".into());
        s.instances[3].root = None;
        app.set_snapshot(s);
        assert_eq!(
            app.visible_nodes(),
            [Node::Sandbox(0), Node::Instance(0), Node::Instance(1), Node::Instance(3), Node::Sandbox(1), Node::Instance(2)]
        );
    }
}
