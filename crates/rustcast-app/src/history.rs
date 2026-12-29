//! Bounded, coalescing Undo / Redo history stack for studio scene & layer edits.
//!
//! Designed for zero-overhead immediate-mode UI (`egui`):
//! - Tracks only the lightweight scene tree (`Vec<Scene>`, `active_scene`, `selected_layer_id`),
//!   never pixel buffers or live capture handles.
//! - Coalesces continuous drags/sliders into ONE atomic Undo step once pointer release settles.
//! - Ignores pure navigation changes (selecting a layer or switching scenes) so the undo stack
//!   stays clean and strictly tracks real edits.

use rustcast_core::Scene;
use std::collections::VecDeque;

/// Maximum number of undo steps retained in memory.
pub const MAX_UNDO_HISTORY: usize = 60;

/// Lightweight snapshot of editable studio scene/layer state.
#[derive(Debug, Clone, PartialEq)]
pub struct StudioSnapshot {
    pub scenes: Vec<Scene>,
    pub active_scene: usize,
    pub selected_layer_id: Option<u64>,
}

/// Bounded undo/redo manager with drag-safe coalescing.
pub struct UndoHistory {
    committed: StudioSnapshot,
    undo_stack: VecDeque<StudioSnapshot>,
    redo_stack: Vec<StudioSnapshot>,
    max_entries: usize,
}

impl UndoHistory {
    pub fn new(initial: StudioSnapshot) -> Self {
        Self::with_capacity(initial, MAX_UNDO_HISTORY)
    }

    pub fn with_capacity(initial: StudioSnapshot, max_entries: usize) -> Self {
        let cap = max_entries.max(1);
        Self {
            committed: initial,
            undo_stack: VecDeque::with_capacity(cap),
            redo_stack: Vec::new(),
            max_entries: cap,
        }
    }

    /// Observes the live studio state after a UI frame.
    ///
    /// When `interaction_active` is `true` (e.g. mid-drag or holding a slider), does not commit yet
    /// so the entire drag collapses into a single clean Undo step on release.
    /// Returns `true` if a new undo checkpoint was recorded.
    pub fn observe(
        &mut self,
        scenes: &[Scene],
        active_scene: usize,
        selected_layer_id: Option<u64>,
        interaction_active: bool,
    ) -> bool {
        if interaction_active {
            return false;
        }
        if self.committed.scenes == scenes {
            // Pure selection or scene-switch navigation does not pollute Undo history
            self.committed.active_scene = active_scene;
            self.committed.selected_layer_id = selected_layer_id;
            return false;
        }

        let prev = std::mem::replace(
            &mut self.committed,
            StudioSnapshot {
                scenes: scenes.to_vec(),
                active_scene,
                selected_layer_id,
            },
        );
        if self.undo_stack.len() >= self.max_entries {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(prev);
        self.redo_stack.clear();
        true
    }

    /// Undoes the most recent edit, returning the snapshot to restore.
    ///
    /// If the user triggers Undo mid-edit (before `observe` committed it), reverts cleanly to the
    /// last committed state without losing an extra step.
    pub fn undo(
        &mut self,
        current_scenes: &[Scene],
        active_scene: usize,
        selected_layer_id: Option<u64>,
    ) -> Option<StudioSnapshot> {
        // If there is an uncommitted change in flight, revert straight to `self.committed`
        if self.committed.scenes != current_scenes {
            self.redo_stack.push(StudioSnapshot {
                scenes: current_scenes.to_vec(),
                active_scene,
                selected_layer_id,
            });
            return Some(self.committed.clone());
        }

        let target = self.undo_stack.pop_back()?;
        let current = std::mem::replace(&mut self.committed, target.clone());
        self.redo_stack.push(current);
        Some(target)
    }

    /// Redoes the most recently undone edit, returning the snapshot to restore.
    pub fn redo(&mut self) -> Option<StudioSnapshot> {
        let target = self.redo_stack.pop()?;
        let current = std::mem::replace(&mut self.committed, target.clone());
        if self.undo_stack.len() >= self.max_entries {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(current);
        Some(target)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo_len(&self) -> usize {
        self.undo_stack.len()
    }

    #[cfg(test)]
    pub fn redo_len(&self) -> usize {
        self.redo_stack.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustcast_core::{Layer, LayerKind, LayerTransform};

    fn make_scene(x: f32) -> Vec<Scene> {
        vec![Scene {
            id: 1,
            name: "Main Gameplay".to_owned(),
            layers: vec![Layer {
                id: 10,
                name: "Primary Display".to_owned(),
                kind: LayerKind::DisplayCapture { monitor_index: 0 },
                transform: LayerTransform::from_box(x, 0.0, 1.0, 1.0, 1.0, 0.0),
                vertical_transform: None,
                visible: true,
                visible_vertical: true,
                locked: false,
            }],
        }]
    }

    #[test]
    fn coalesces_continuous_drag_into_single_undo_step_and_supports_redo() {
        let s0 = make_scene(0.0);
        let mut hist = UndoHistory::new(StudioSnapshot {
            scenes: s0.clone(),
            active_scene: 0,
            selected_layer_id: Some(10),
        });

        // Mid-drag intermediate positions must NOT spam undo stack
        assert!(!hist.observe(&make_scene(0.1), 0, Some(10), true));
        assert!(!hist.observe(&make_scene(0.25), 0, Some(10), true));
        assert!(!hist.observe(&make_scene(0.4), 0, Some(10), true));
        assert_eq!(hist.undo_len(), 0);

        // Pointer released -> commits ONE clean Undo step
        let s1 = make_scene(0.5);
        assert!(hist.observe(&s1, 0, Some(10), false));
        assert_eq!(hist.undo_len(), 1);
        assert!(!hist.can_redo());

        // Selection change alone does NOT push an undo entry
        assert!(!hist.observe(&s1, 0, None, false));
        assert_eq!(hist.undo_len(), 1);

        // Alt+Z / Ctrl+Z restores s0 cleanly
        let undone = hist.undo(&s1, 0, Some(10)).expect("should undo drag");
        assert_eq!(undone.scenes, s0);
        assert_eq!(hist.undo_len(), 0);
        assert_eq!(hist.redo_len(), 1);

        // Redo restores s1 cleanly
        let redone = hist.redo().expect("should redo drag");
        assert_eq!(redone.scenes, s1);
        assert_eq!(hist.undo_len(), 1);
        assert_eq!(hist.redo_len(), 0);
    }

    #[test]
    fn respects_max_capacity_and_clears_redo_on_new_edit() {
        let mut hist = UndoHistory::with_capacity(
            StudioSnapshot {
                scenes: make_scene(0.0),
                active_scene: 0,
                selected_layer_id: Some(10),
            },
            3,
        );

        for step in 1..=5 {
            assert!(hist.observe(&make_scene(step as f32 * 0.1), 0, Some(10), false));
        }
        assert_eq!(hist.undo_len(), 3);

        // Undo once, then make a new edit -> redo stack must clear
        let after_undo = hist.undo(&make_scene(0.5), 0, Some(10)).unwrap();
        assert_eq!(hist.redo_len(), 1);
        let mut edited = after_undo.scenes.clone();
        edited[0].layers[0].locked = true;
        assert!(hist.observe(&edited, 0, Some(10), false));
        assert_eq!(hist.redo_len(), 0);
    }

    #[test]
    fn undo_during_uncommitted_in_flight_edit_reverts_to_last_committed() {
        let s0 = make_scene(0.0);
        let mut hist = UndoHistory::new(StudioSnapshot {
            scenes: s0.clone(),
            active_scene: 0,
            selected_layer_id: Some(10),
        });
        let mid = make_scene(0.35);
        assert!(!hist.observe(&mid, 0, Some(10), true));
        let restored = hist.undo(&mid, 0, Some(10)).expect("should revert mid-edit");
        assert_eq!(restored.scenes, s0);
        assert_eq!(hist.redo_len(), 1);
    }
}
