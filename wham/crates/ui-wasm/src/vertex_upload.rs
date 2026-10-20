//! CPU side of the vertex buffer upload, free of any GL type so host tests can run it.
//!
//! The renderer double-buffers its VBOs. Each slot keeps a shadow copy of what its GPU buffer
//! holds. A frame uploads only the float ranges that differ from the shadow of the slot it
//! writes, so the GPU buffer always equals a full upload of the new batch. The plan never
//! trusts the UI's `DirtyTracker`: `Ui::end_frame` resets it before the renderer sees it, and
//! a clean widget's vertices can sit at a new offset, or in the other slot's buffer.

use std::ops::Range;

use ui_core::batch::Vertex;

/// Floats per vertex: pos(2) uv(2) color(4) flags(1).
pub const FLOATS_PER_VERTEX: usize = 9;

/// Gaps shorter than this many floats are uploaded rather than split into two calls.
const MERGE_GAP_FLOATS: usize = 64;

/// Serialise vertices into the interleaved layout the shader reads.
pub fn pack_vertices(vertices: &[Vertex]) -> Vec<f32> {
    let mut out = Vec::with_capacity(vertices.len() * FLOATS_PER_VERTEX);
    for v in vertices {
        out.extend_from_slice(&[
            v.pos.x,
            v.pos.y,
            v.uv.x,
            v.uv.y,
            v.color.r,
            v.color.g,
            v.color.b,
            v.color.a,
            v.flags as f32,
        ]);
    }
    out
}

/// How to bring one slot's GPU vertex buffer up to date.
#[derive(Debug, PartialEq)]
pub enum UploadPlan {
    /// Reallocate the buffer and upload everything (`bufferData`).
    Full,
    /// `bufferSubData` each float range. An empty list means the buffer is already correct.
    Ranges(Vec<Range<usize>>),
}

/// Shadow copies of the two VBOs.
#[derive(Default)]
pub struct VertexShadow {
    slots: [Vec<f32>; 2],
}

impl VertexShadow {
    /// Forget everything. The GPU buffers are gone (context restore).
    pub fn reset(&mut self) {
        self.slots = [Vec::new(), Vec::new()];
    }

    /// Decide how to upload `packed` into `slot`, and record the result in the shadow.
    pub fn plan(&mut self, slot: usize, packed: &[f32]) -> UploadPlan {
        let shadow = &mut self.slots[slot];
        if packed.len() > shadow.len() {
            shadow.clear();
            shadow.extend_from_slice(packed);
            return UploadPlan::Full;
        }
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (i, (old, new)) in shadow.iter().zip(packed).enumerate() {
            // Compare bits so NaN payloads and -0.0 still count as changed.
            if old.to_bits() == new.to_bits() {
                continue;
            }
            match ranges.last_mut() {
                Some(last) if i - last.end <= MERGE_GAP_FLOATS => last.end = i + 1,
                _ => ranges.push(i..i + 1),
            }
        }
        for r in &ranges {
            shadow[r.clone()].copy_from_slice(&packed[r.clone()]);
        }
        UploadPlan::Ranges(ranges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ui_core::theme::Theme;
    use ui_core::ui::{Tone, Ui};

    /// A stand-in for the two GPU vertex buffers.
    #[derive(Default)]
    struct FakeGpu {
        slots: [Vec<f32>; 2],
    }

    impl FakeGpu {
        fn upload(&mut self, shadow: &mut VertexShadow, slot: usize, packed: &[f32]) {
            match shadow.plan(slot, packed) {
                UploadPlan::Full => self.slots[slot] = packed.to_vec(),
                UploadPlan::Ranges(ranges) => {
                    for r in ranges {
                        self.slots[slot][r.clone()].copy_from_slice(&packed[r]);
                    }
                }
            }
        }
    }

    /// Build one frame of the real `Ui` with `n` buttons and the batch it produces.
    fn frame(ui: &mut Ui, n: usize, banner: bool) -> Vec<f32> {
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        if banner {
            ui.banner(Tone::Info, "heads up");
        }
        for i in 0..n {
            ui.button(&format!("button {i}"));
        }
        let _ = ui.end_frame();
        let batch = ui.take_batch();
        pack_vertices(&batch.vertices)
    }

    #[test]
    fn tree_changes_upload_exactly_what_a_full_upload_would() {
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        let mut gpu = FakeGpu::default();
        let mut shadow = VertexShadow::default();
        // More elements, fewer, a banner added or removed above the rest (every later
        // widget moves), the same tree twice, then back up.
        let tree = [
            (3, false),
            (3, false),
            (6, false),
            (2, false),
            (2, true),
            (2, true),
            (2, false),
            (9, true),
            (4, false),
            (1, false),
        ];
        for (frame_no, (n, banner)) in tree.iter().enumerate() {
            let slot = frame_no % 2;
            let expected = frame(&mut ui, *n, *banner);
            gpu.upload(&mut shadow, slot, &expected);
            assert_eq!(
                &gpu.slots[slot][..expected.len()],
                &expected[..],
                "frame {frame_no}: GPU vertices differ from a full upload of the new tree"
            );
        }
    }

    #[test]
    fn the_ui_dirty_tracker_cannot_drive_the_upload() {
        // The root cause: by the time the renderer runs, `end_frame` has reset the tracker,
        // so it reports "nothing dirty" even though the tree just changed.
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        frame(&mut ui, 3, false);
        frame(&mut ui, 5, true);
        assert!(!ui.dirty_tracker().is_fully_dirty());
        assert!(!ui.dirty_tracker().is_dirty(u64::MAX));
    }

    #[test]
    fn an_unchanged_frame_uploads_nothing() {
        let mut shadow = VertexShadow::default();
        let packed = vec![1.0_f32; 90];
        assert_eq!(shadow.plan(0, &packed), UploadPlan::Full);
        assert_eq!(shadow.plan(0, &packed), UploadPlan::Ranges(vec![]));
    }

    #[test]
    fn a_shrunk_then_regrown_frame_is_correct() {
        let mut shadow = VertexShadow::default();
        let mut gpu = FakeGpu::default();
        let big: Vec<f32> = (0..200).map(|i| i as f32).collect();
        let small: Vec<f32> = (0..50).map(|i| (i * 2) as f32).collect();
        for packed in [&big, &small, &big] {
            gpu.upload(&mut shadow, 1, packed);
            assert_eq!(&gpu.slots[1][..packed.len()], &packed[..]);
        }
    }

    #[test]
    fn reset_forces_a_full_upload() {
        let mut shadow = VertexShadow::default();
        let packed = vec![2.0_f32; 18];
        shadow.plan(0, &packed);
        shadow.reset();
        assert_eq!(shadow.plan(0, &packed), UploadPlan::Full);
    }
}
