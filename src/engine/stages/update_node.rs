use indextree::{Arena, NodeId};
use taffy::TaffyTree;

use crate::{
    engine::{node::do_repaint, storage::TreeStorageData, *},
    layers::layer::render_layer::RenderLayer,
};

#[derive(Debug, Clone)]
pub(crate) struct NodeUpdateResult {
    pub damage: skia::Rect,
    /// Whether this node's transform/opacity change should force children to recompute.
    pub propagate_to_children: bool,
    /// Whether the node changed within its parent, so that a picture of an
    /// ancestor (an image cache, a mirror) is out of date. False for a node
    /// that an ancestor only carried along: it damages the screen, but the
    /// picture holds it in the same place.
    pub changed_in_parent: bool,
}

fn subtree_has_visible_drawables(arena: &Arena<SceneNode>, node_id: NodeId) -> bool {
    let mut stack = vec![node_id];
    while let Some(id) = stack.pop() {
        if let Some(node) = arena.get(id) {
            let scene_node = node.get();
            if scene_node.hidden() {
                continue;
            }
            if scene_node.render_layer.has_visible_drawables() {
                return true;
            }
            id.children(arena).for_each(|child_id| stack.push(child_id));
        }
    }
    false
}

/// Where a layer sits within its parent, and how far its subtree reaches.
fn placement_in_parent(layer: &RenderLayer) -> (skia::M44, skia::Rect, skia::Rect, bool) {
    (
        layer.local_transform.clone(),
        layer.bounds,
        layer.bounds_with_children,
        layer.visible,
    )
}

// This function updates a single node's RenderLayer, repaints if needed, and calculates damage.
// It compares the node's state before and after updates to determine what screen areas need
// to be redrawn, taking into account position, size, opacity, and content changes.
#[profiling::function]
pub(crate) fn update_node_single(
    engine: &Engine,
    layout_tree: &TaffyTree,
    node_id: NodeId,
    parent: Option<&RenderLayer>,
    parent_changed: bool,
) -> NodeUpdateResult {
    // Fast path: if this node has no dirty flags and the parent didn't change,
    // nothing can have changed — skip all expensive work (get_layer, arena reads,
    // subtree walks, render layer update).
    if !parent_changed {
        let is_clean = engine.scene.with_arena(|arena| {
            arena
                .get(node_id)
                .map(|n| {
                    let sn = n.get();
                    !sn.needs_repaint() && !sn.needs_layout()
                })
                .unwrap_or(true)
        });
        if is_clean {
            return NodeUpdateResult {
                damage: skia::Rect::default(),
                propagate_to_children: false,
                changed_in_parent: false,
            };
        }
    }

    let Some(layer) = engine.get_layer(&NodeRef(node_id)) else {
        return NodeUpdateResult {
            damage: skia::Rect::default(),
            propagate_to_children: false,
            changed_in_parent: false,
        };
    };
    let node_layout = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        layout_tree.layout(layer.layout_id).cloned()
    })) {
        Ok(Ok(layout)) => layout,
        Ok(Err(_)) | Err(_) => {
            tracing::warn!(
                "update_node_single: invalid layout_id on node {:?}, marking for deletion",
                node_id
            );
            // Mark the node for deletion so cleanup_nodes removes it from the scene tree
            // instead of leaving it stuck with a broken layout forever.
            engine.mark_for_delete(NodeRef(node_id));
            return NodeUpdateResult {
                damage: skia::Rect::default(),
                propagate_to_children: false,
                changed_in_parent: false,
            };
        }
    };

    // First, read the previous state for comparisons
    let (
        prev_transformed_bounds,
        prev_global_bounds,
        prev_opacity,
        prev_visible,
        prev_needs_paint,
        prev_has_filters,
        prev_is_layout_only_passthrough,
        // render_layer.visible accounts for the hidden flag (set by update_render_layer_if_needed);
        // this lets us detect hidden-state changes separately from drawable-content changes.
        prev_render_layer_visible,
        prev_global_bounds_shadow,
        prev_local,
    ) = engine.scene.with_arena(|arena| {
        if let Some(node) = arena.get(node_id) {
            let scene_node = node.get();
            (
                scene_node
                    .render_layer
                    .global_transformed_bounds_with_children,
                scene_node.render_layer.global_transformed_bounds,
                scene_node.render_layer.premultiplied_opacity,
                scene_node.render_layer.has_visible_drawables(),
                scene_node.needs_repaint(),
                scene_node.render_layer.has_filters(),
                scene_node.render_layer.is_layout_only_passthrough(),
                scene_node.render_layer.visible,
                scene_node.render_layer.global_bounds_with_shadow(),
                Some(placement_in_parent(&scene_node.render_layer)),
            )
        } else {
            (
                skia_safe::Rect::default(),
                skia_safe::Rect::default(),
                0.0,
                false,
                false,
                false,
                false,
                false,
                skia_safe::Rect::default(),
                None,
            )
        }
    });

    let prev_children_visible = engine.scene.with_arena(|arena| {
        node_id
            .children(arena)
            .any(|child_id| subtree_has_visible_drawables(arena, child_id))
    });

    // Aggregate children bounds in the node's local space
    let local_children_bounds = engine.scene.with_arena(|arena| {
        let mut bounds = skia::Rect::default();
        node_id.children(arena).for_each(|child_id| {
            if let Some(child) = arena.get(child_id) {
                bounds.join(
                    child
                        .get()
                        .render_layer
                        .local_transformed_bounds_with_children,
                );
            }
        });
        bounds
    });

    // Account for parent transform/opacity
    let cumulative_transform = parent.map(|p| &p.transform);
    let context_opacity = parent.map(|p| p.premultiplied_opacity).unwrap_or(1.0);

    // Ensure nodes refresh when only the parent opacity changes.
    engine.scene.with_arena_mut(|arena| {
        if let Some(node) = arena.get_mut(node_id) {
            let scene_node = node.get_mut();
            let prev_premultiplied = scene_node.render_layer.premultiplied_opacity;
            let context_premultiplied = scene_node.render_layer.opacity * context_opacity;
            if (prev_premultiplied - context_premultiplied).abs() > f32::EPSILON {
                scene_node.set_needs_repaint(true);
            }
        }
    });

    // Update the render layer using the latest model/layout state
    let (changed_render_layer, is_debug) = engine.scene.with_arena_mut(|arena| {
        arena
            .get_mut(node_id)
            .map(|node| {
                let scene_node = node.get_mut();
                let update = scene_node.update_render_layer_if_needed(
                    &node_layout,
                    layer.model.clone(),
                    cumulative_transform,
                    context_opacity,
                    local_children_bounds,
                    parent_changed,
                );
                let is_debug = scene_node._debug_info.is_some();
                let changed = update.any() || is_debug;

                // Only a size change (or debug overlay) invalidates the recorded
                // picture: it is recorded in the layer's own local space, so a
                // pure move/scale/rotation is replayed under a different canvas
                // transform and stays correct. Marking NEEDS_PAINT here would
                // force `do_repaint` to re-run the content closure and re-record
                // the picture on every frame of any translation.
                if update.size_changed || is_debug {
                    scene_node.set_needs_repaint(true);
                }

                (changed, is_debug)
            })
            .unwrap_or((false, false))
    });

    // Capture the new state after the update
    let (
        new_transformed_bounds,
        new_global_bounds,
        new_opacity,
        new_visible,
        current_needs_paint,
        new_has_filters,
        new_is_layout_only_passthrough,
        is_now_hidden,
        new_global_bounds_shadow,
    ) = engine.scene.with_arena(|arena| {
        let node = arena.get(node_id).unwrap();
        let scene_node = node.get();
        (
            scene_node
                .render_layer
                .global_transformed_bounds_with_children,
            scene_node.render_layer.global_transformed_bounds,
            scene_node.render_layer.premultiplied_opacity,
            scene_node.render_layer.has_visible_drawables(),
            scene_node.needs_repaint(),
            scene_node.render_layer.has_filters(),
            scene_node.render_layer.is_layout_only_passthrough(),
            scene_node.hidden(),
            scene_node.render_layer.global_bounds_with_shadow(),
        )
    });

    let new_children_visible = engine.scene.with_arena(|arena| {
        node_id
            .children(arena)
            .any(|child_id| subtree_has_visible_drawables(arena, child_id))
    });

    let prev_effective_visible = prev_visible || prev_children_visible;
    let new_effective_visible = new_visible || new_children_visible;

    // Determine which properties changed
    let layout_changed_self = prev_global_bounds.width() != new_global_bounds.width()
        || prev_global_bounds.height() != new_global_bounds.height();
    let position_changed_self = prev_global_bounds.x() != new_global_bounds.x()
        || prev_global_bounds.y() != new_global_bounds.y();
    let layout_changed_children = prev_transformed_bounds.width() != new_transformed_bounds.width()
        || prev_transformed_bounds.height() != new_transformed_bounds.height();
    let position_changed_children = prev_transformed_bounds.x() != new_transformed_bounds.x()
        || prev_transformed_bounds.y() != new_transformed_bounds.y();

    let geometry_changed_self = layout_changed_self || position_changed_self;
    let geometry_changed_children = layout_changed_children || position_changed_children;
    let layout_changed = layout_changed_self || layout_changed_children;
    let position_changed = position_changed_self || position_changed_children;
    let opacity_changed = prev_opacity != new_opacity;
    let visibility_changed = prev_effective_visible != new_effective_visible;

    // If nothing relevant changed, bail out early
    if !parent_changed
        && !prev_needs_paint
        && !current_needs_paint
        && !layout_changed
        && !position_changed
        && !opacity_changed
        && !changed_render_layer
        && !visibility_changed
    {
        return NodeUpdateResult {
            damage: skia_safe::Rect::default(),
            propagate_to_children: parent_changed,
            changed_in_parent: false,
        };
    }
    let changed_filters = prev_has_filters != new_has_filters;

    // A node is passthrough-only when both before and after the update it has no own
    // visible drawables, no filters, no clipping, and uses Normal blend mode.
    // In that case geometry changes on the node itself don't produce damage – only
    // the children's damage matters.
    let passthrough_only = prev_is_layout_only_passthrough && new_is_layout_only_passthrough;

    // Take externally reported damage from the node under a write lock so
    // it is consumed exactly once per paint, then pass it into do_repaint.
    let pending_damage = engine.scene.with_arena_mut(|arena| {
        arena
            .get_mut(node_id)
            .and_then(|node| node.get_mut().pending_damage.take())
    });

    let mut updated_renderable = None;
    let content_damage = engine.scene.with_arena(|arena| {
        let opt_renderable = engine.scene.renderables.get(&node_id.into());
        let node = arena.get(node_id);
        if let (Some(node), Some(renderable)) = (node, opt_renderable) {
            let scene_node = node.get();
            let mut repaint_damage = skia_safe::Rect::default();
            // Re-record only when the picture can actually be stale:
            //   * an explicit NEEDS_PAINT (content, colors, shadow, damage...)
            //   * a size change (the picture is recorded at the layer's size);
            //     the render-layer update raises NEEDS_PAINT for it
            //   * no cache yet (first paint, or the layer was skipped at opacity 0)
            // Deliberately NOT on a pure position change, a scale or other
            // transform change (own or an ancestor's) or an opacity change: the
            // picture is local-space and opacity is applied by the paint at
            // replay time. `layout_changed` compares *transformed* bounds, so
            // it moves under any scale; re-recording on it ran the content
            // closure on every frame of a scale animation, and a mirror's
            // closure replays its leader's whole subtree.
            if scene_node.needs_repaint() || renderable.draw_cache.is_none() {
                let new_renderable = do_repaint(&renderable, scene_node, pending_damage);
                repaint_damage = new_renderable.repaint_damage;
                updated_renderable = Some(new_renderable);
            }
            repaint_damage
        } else {
            skia_safe::Rect::default()
        }
    });

    let repainted = updated_renderable.is_some();
    if let Some(renderable) = updated_renderable {
        engine
            .scene
            .renderables
            .insert_with_id(renderable, node_id.into());
    }

    // Clear repaint/layout flags now that the node has been updated
    engine.scene.with_arena_mut(|arena| {
        if let Some(node) = arena.get_mut(node_id) {
            let scene_node = node.get_mut();
            scene_node.set_needs_repaint(false);
            scene_node.set_needs_layout(false);
        }
    });

    // Map content damage to global coordinates
    let (mapped_content_damage, _) = engine.scene.with_arena(|arena| {
        let node = arena.get(node_id).unwrap();
        node.get()
            .render_layer
            .transform_33
            .map_rect(content_damage)
    });

    let mut total_damage = mapped_content_damage;
    let has_visible_drawables = prev_effective_visible || new_effective_visible;
    let self_contributes_visual_output = !passthrough_only;

    if geometry_changed_self
        && ((has_visible_drawables && self_contributes_visual_output) || is_debug)
    {
        // Shadow-inclusive: a shadowed layer that moves or resizes must repaint
        // the band its shadow covered, or the old shadow stays on screen.
        total_damage.join(prev_global_bounds_shadow);
        total_damage.join(new_global_bounds_shadow);
    }

    if geometry_changed_children && (has_visible_drawables || is_debug) && !passthrough_only {
        total_damage.join(prev_transformed_bounds);
        total_damage.join(new_transformed_bounds);
    }

    // When a layer loses all drawable content, damage its previous bounds so the
    // compositor redraws the area it occupied.
    if prev_effective_visible && !new_effective_visible {
        total_damage.join(prev_transformed_bounds);
    }

    // Hidden-state changes: use render_layer.visible (reflects the hidden flag) to distinguish
    // a visibility change due to set_hidden() from a change due to gaining/losing drawables.
    // - visible→hidden: damage previous bounds (area must be cleared)
    // - hidden→visible: damage new bounds (area must be drawn)
    if prev_render_layer_visible && is_now_hidden {
        total_damage.join(prev_transformed_bounds);
    }
    if !prev_render_layer_visible && prev_visible && !is_now_hidden {
        // The layer had drawables before (prev_visible=true) but was suppressed by the hidden
        // flag (prev_render_layer_visible=false); it is now un-hidden, so damage its new bounds.
        total_damage.join(new_transformed_bounds);
    }

    if opacity_changed && has_visible_drawables && !passthrough_only {
        if prev_opacity <= 0.0 && new_opacity > 0.0 {
            total_damage.join(new_transformed_bounds);
        } else if prev_opacity > 0.0 && new_opacity <= 0.0 {
            total_damage.join(prev_transformed_bounds);
        } else {
            total_damage.join(new_transformed_bounds);
        }
    }
    // When only a filter is added/removed and the node has no own visible drawables
    // (pure filter container), do_repaint produces no picture so content_damage is empty.
    // We must still damage the full subtree bounds so the compositor redraws the children.
    if changed_filters && has_visible_drawables && content_damage.is_empty() {
        total_damage.join(prev_transformed_bounds);
        total_damage.join(new_transformed_bounds);
    }
    // `frame_number` is the "my painted pixels changed" signal: it drives the
    // image-cache offscreen surface (drawing/scene.rs) and the per-subtree
    // buffer cache used by the KMS plane path. A node that only MOVED produces
    // the same pixels, so bumping it there would re-render an offscreen surface
    // that is already correct. Visibility/filter flips do change the pixels
    // even when no picture was re-recorded.
    if repainted || visibility_changed || changed_filters {
        engine.scene.with_arena_mut(|arena| {
            if let Some(node) = arena.get_mut(node_id) {
                node.get_mut().increase_frame();
            }
        });
    }

    let propagate_to_children = parent_changed || geometry_changed_self || opacity_changed;
    // A container that draws nothing itself reports no damage when it moves,
    // and its children are only carried along: the change is still its own.
    let moved_in_parent = engine.scene.with_arena(|arena| {
        arena
            .get(node_id)
            .map(|node| placement_in_parent(&node.get().render_layer))
            != prev_local
    });
    let changed_in_parent = if moved_in_parent {
        has_visible_drawables
    } else {
        !total_damage.is_empty()
            && (!parent_changed
                || repainted
                || visibility_changed
                || changed_filters
                || opacity_changed)
    };
    NodeUpdateResult {
        damage: total_damage,
        propagate_to_children,
        changed_in_parent,
    }
}

#[cfg(test)]
mod tests {
    use super::update_node_single;
    use crate::engine::stages::{execute_transactions, update_layout_tree};
    use crate::engine::Engine;
    use crate::types::{Color, PaintColor, Size};

    // Helper: run the minimal pipeline for a single node after scheduling changes
    fn apply_changes_and_update_layout(engine: &Engine) {
        let _ = execute_transactions(engine);
        update_layout_tree(engine);
    }

    #[test]
    // Ensures a layer position change returns the union of old and new bounds.
    fn update_node_single_position_change_damages_union() {
        let engine = Engine::create(1000.0, 1000.0);
        let layer = engine.new_layer();
        layer.set_position((100.0, 100.0), None);
        layer.set_background_color(Color::new_hex("#ff0000ff"), None);
        layer.set_size(Size::points(100.0, 100.0), None);
        let _ = engine.add_layer(&layer);

        // Prime initial state so previous bounds are non-empty
        engine.update(0.016);
        engine.clear_damage();

        // Move the layer
        layer.set_position((200.0, 100.0), None);
        apply_changes_and_update_layout(&engine);

        let layout = engine.layout_tree.read().unwrap();
        let node_id: indextree::NodeId = layer.id.0;
        let result = update_node_single(&engine, &layout, node_id, None, false);

        // Expect union of old (100,100,100x100) and new (200,100,100x100) bounds => (100,100,200x100)
        assert_eq!(
            result.damage,
            skia_safe::Rect::from_xywh(100.0, 100.0, 200.0, 100.0)
        );
    }

    #[test]
    fn update_node_single_opacity_transitions_damage() {
        let engine = Engine::create(1000.0, 100.0);
        let layer = engine.new_layer();
        layer.set_position((100.0, 0.0), None);
        layer.set_size(Size::points(100.0, 100.0), None);
        // Give it visible content (not required by logic, but realistic)
        layer.set_background_color(
            PaintColor::Solid {
                color: Color::new_hex("#ff0000ff"),
            },
            None,
        );
        let _ = engine.add_layer(&layer);

        // Prime baseline (opacity = 1.0)
        engine.update(0.016);
        engine.clear_damage();

        // Fade out: 1.0 -> 0.0 damages previous bounds
        layer.set_opacity(0.0, None);
        apply_changes_and_update_layout(&engine);
        let layout = engine.layout_tree.read().unwrap();
        let node_id: indextree::NodeId = layer.id.0;
        let result = update_node_single(&engine, &layout, node_id, None, false);
        assert_eq!(
            result.damage,
            skia_safe::Rect::from_xywh(100.0, 0.0, 100.0, 100.0)
        );

        // Fade in: 0.0 -> 0.1 damages new bounds
        engine.clear_damage();
        drop(layout);
        layer.set_opacity(0.1, None);
        apply_changes_and_update_layout(&engine);
        let layout = engine.layout_tree.read().unwrap();
        let result = update_node_single(&engine, &layout, node_id, None, false);
        assert_eq!(
            result.damage,
            skia_safe::Rect::from_xywh(100.0, 0.0, 100.0, 100.0)
        );

        // Opacity change while visible: 0.1 -> 0.5 damages current bounds
        engine.clear_damage();
        drop(layout);
        layer.set_opacity(0.5, None);
        apply_changes_and_update_layout(&engine);
        let layout = engine.layout_tree.read().unwrap();
        let result = update_node_single(&engine, &layout, node_id, None, false);
        assert_eq!(
            result.damage,
            skia_safe::Rect::from_xywh(100.0, 0.0, 100.0, 100.0)
        );
    }

    #[test]
    fn update_node_single_content_damage_is_mapped() {
        let engine = Engine::create(1000.0, 1000.0);
        let layer = engine.new_layer();
        layer.set_position((100.0, 100.0), None);
        layer.set_size(Size::points(100.0, 100.0), None);
        let _ = engine.add_layer(&layer);

        // Prime initial state
        engine.update(0.016);
        engine.clear_damage();

        // Content draws a small rect in layer space (0,0,10x10)
        let draw_func = |_c: &skia_safe::Canvas, _w: f32, _h: f32| -> skia_safe::Rect {
            skia_safe::Rect::from_xywh(0.0, 0.0, 10.0, 10.0)
        };
        layer.set_draw_content(draw_func);

        apply_changes_and_update_layout(&engine);
        let layout = engine.layout_tree.read().unwrap();
        let node_id: indextree::NodeId = layer.id.0;
        let result = update_node_single(&engine, &layout, node_id, None, false);

        // Expect content damage mapped by the node transform => translated by (100,100)
        assert_eq!(
            result.damage,
            skia_safe::Rect::from_xywh(100.0, 100.0, 10.0, 10.0)
        );
    }

    #[test]
    fn update_node_single_no_changes_no_damage() {
        let engine = Engine::create(1000.0, 1000.0);
        let layer = engine.new_layer();
        layer.set_position((100.0, 100.0), None);
        layer.set_size(Size::points(100.0, 100.0), None);
        // Give the layer some visible content to ensure non-empty bounds
        layer.set_background_color(
            PaintColor::Solid {
                color: Color::new_hex("#ffffffff"),
            },
            None,
        );
        let _ = engine.add_layer(&layer);

        // Prime initial state so previous/new states are identical and stable
        engine.update(0.016);
        engine.clear_damage();

        // No property changes are applied here
        let layout = engine.layout_tree.read().unwrap();
        let node_id: indextree::NodeId = layer.id.0;
        let result = update_node_single(&engine, &layout, node_id, None, false);

        // Expect no damage when nothing changed
        assert_eq!(
            result.damage,
            skia_safe::Rect::from_xywh(0.0, 0.0, 0.0, 0.0)
        );
    }

    #[test]
    fn child_bounds_follow_parent_transform() {
        let engine = Engine::create(1000.0, 1000.0);

        let parent = engine.new_layer();
        parent.set_position((10.0, 10.0), None);

        let child = engine.new_layer();
        child.set_position((5.0, 5.0), None);

        let _ = engine.add_layer(&parent);
        let _ = engine.append_layer(&child.id, Some(parent.id));

        // Prime initial layout/state
        engine.update(0.016);

        // Move the parent; child global bounds should shift by the same delta.
        parent.set_position((50.0, 0.0), None);
        engine.update(0.016);

        let child_bounds = child.render_bounds_transformed();

        assert_eq!(
            child_bounds,
            skia_safe::Rect::from_xywh(55.0, 5.0, 0.0, 0.0)
        );
    }

    #[test]
    // Replacing a layer's content on a worker, while the render thread holds
    // the scene arena and reads that content, must not deadlock.
    fn set_draw_content_releases_content_lock_before_touching_the_arena() {
        use std::sync::mpsc;
        use std::time::Duration;

        let engine = Engine::create(100.0, 100.0);
        let layer = engine.new_layer();
        let _ = engine.add_layer(&layer);
        engine.update(0.016);

        let draw = |_c: &skia_safe::Canvas, _w: f32, _h: f32| skia_safe::Rect::default();
        // Leaves a pending change, so the worker's call below cancels it and
        // flags the node, which needs the arena.
        layer.set_draw_content(draw);

        let (done_tx, done_rx) = mpsc::channel();
        let render_engine = engine.clone();
        let render_layer = layer.clone();
        let render = std::thread::spawn(move || {
            let worker = render_engine.scene.with_arena_mut(|_arena| {
                let worker_layer = render_layer.clone();
                let worker = std::thread::spawn(move || worker_layer.set_draw_content(draw));
                // Let the worker reach the arena and block on it.
                std::thread::sleep(Duration::from_millis(100));
                let _ = render_layer.model.draw_content.read().unwrap().is_some();
                Some(worker)
            });
            worker.expect("arena closure ran").join().unwrap();
            done_tx.send(()).unwrap();
        });

        assert!(
            done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "render thread and set_draw_content deadlocked"
        );
        render.join().unwrap();
    }
}
