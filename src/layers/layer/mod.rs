pub(crate) mod model;
pub(crate) mod render_layer;
pub(crate) mod state;
pub(crate) use self::model::ModelLayer;

use model::ContentDrawFunctionInternal;
use render_layer::RenderLayer;
use skia::{ColorFilter, Contains, ImageFilter};
use std::cell::RefCell;
use std::collections::HashSet;
use std::{fmt, sync::Arc};
use std::{
    hash::{Hash, Hasher},
    sync::RwLock,
};
use taffy::style::Display;
use taffy::style::Style;

use self::model::{ContentDrawFunction, PointerHandlerFunction};

use crate::engine::{command::*, PointerEventType};
use crate::engine::{node::RenderableFlags, TransactionCallback};
use crate::engine::{Engine, NodeRef, TransactionRef};
use crate::shape::Shape;
use crate::types::*;
use crate::{
    drawing::render_node_tree,
    engine::{animation::*, storage::TreeStorageId, AnimatedNodeChange},
};

#[cfg(feature = "layer_state")]
use state::LayerDataProps;

// Thread-local set to track layers currently being rendered via as_content
// to prevent infinite recursion when a follower is a descendant of its leader
thread_local! {
    static RENDERING_LAYERS: RefCell<HashSet<NodeRef>> = RefCell::new(HashSet::new());
}

/// Whether this thread is drawing a mirror's copy of another layer.
pub(crate) fn drawing_a_mirror() -> bool {
    RENDERING_LAYERS.with(|set| !set.borrow().is_empty())
}

#[allow(private_interfaces)]
#[repr(C)]
#[derive(Clone)]
pub struct Layer {
    pub engine: Arc<Engine>,
    pub id: NodeRef,
    pub layout_id: taffy::tree::NodeId,
    pub(crate) model: Arc<ModelLayer>,
    pub(crate) effect: Arc<RwLock<Option<Arc<dyn Effect>>>>,

    #[cfg(feature = "layer_state")]
    pub(crate) state: Arc<RwLock<LayerDataProps>>,
}

pub trait Effect: Send + Sync {
    fn init(&self, layer: &Layer);
    fn start(&self, layer: &Layer);
    fn update(&self, layer: &Layer, time: f32);
    fn finish(&self, layer: &Layer);
}

impl Layer {
    pub(crate) fn with_engine(
        engine: Arc<Engine>,
        id: NodeRef,
        layout_id: taffy::tree::NodeId,
    ) -> Self {
        Self {
            id,
            layout_id,
            engine: engine.clone(),
            model: Arc::new(ModelLayer::default()),
            effect: Arc::new(RwLock::new(None)),
            #[cfg(feature = "layer_state")]
            state: Arc::new(RwLock::new(LayerDataProps::new())),
        }
    }
    pub fn id(&self) -> NodeRef {
        self.id
    }
    pub fn set_key(&self, key: impl Into<String>) {
        let key = key.into();
        *self.model.key.write().unwrap() = key;
    }
    pub fn key(&self) -> String {
        let key = self.model.key.read().unwrap();
        key.clone()
    }
    pub fn set_hidden(&self, hidden: bool) {
        if self.hidden() == hidden {
            return;
        }

        // when hidden we set display to none so that the layout engine
        // doesn't layout the node
        let mut display = Display::None;

        if !hidden {
            display = self.model.display.value();
        }

        let mut style = self.engine.get_node_layout_style(self.layout_id);
        style.display = display;

        // self.engine.set_node_layout_style(self.layout_node_id, style);

        self.engine.scene.with_arena_mut(|arena| {
            let id = self.id.into();
            if let Some(node) = arena.get_mut(id).filter(|n| !n.is_removed()) {
                let node = node.get_mut();
                node.set_hidden(hidden);
                node.insert_flags(RenderableFlags::NEEDS_LAYOUT | RenderableFlags::NEEDS_PAINT);
            }
            if !hidden {
                // A mirror in a hidden subtree is not told when its leader
                // changes (see `mark_ancestors`), so
                // what it recorded may be stale by now — a window that got
                // its first buffer after its exposé preview was recorded
                // shows up as a bare titlebar. Repaint the mirrors once on
                // the way back in.
                let mirrors: Vec<indextree::NodeId> = id
                    .descendants(arena)
                    .filter(|d| {
                        arena
                            .get(*d)
                            .is_some_and(|n| !n.is_removed() && n.get().following.is_some())
                    })
                    .collect();
                for mirror in mirrors {
                    if let Some(node) = arena.get_mut(mirror) {
                        node.get_mut().insert_flags(RenderableFlags::NEEDS_PAINT);
                    }
                }
            }
            let mut iter = id.ancestors(arena);
            iter.next(); // skip self
            if let Some(parent_id) = iter.next() {
                if let Some(parent_node) = arena.get_mut(parent_id).filter(|n| !n.is_removed()) {
                    let parent = parent_node.get_mut();
                    parent
                        .insert_flags(RenderableFlags::NEEDS_LAYOUT | RenderableFlags::NEEDS_PAINT);
                }
            }
        });
        // Invalidate hit test node list since visibility affects hit-testing
        self.engine.invalidate_hit_test_node_list();
        // Visibility changes affect rendering traversal — ensure update_nodes
        // runs so render layers and caches are refreshed.
        self.engine.invalidate_traversal_cache();
    }
    pub fn hidden(&self) -> bool {
        self.engine.scene.with_arena(|a| {
            a.get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| node.get().hidden)
                .unwrap_or(false)
        })
    }
    pub fn set_pointer_events(&self, pointer_events: bool) {
        self.model
            .pointer_events
            .store(pointer_events, std::sync::atomic::Ordering::Relaxed);
        // Invalidate hit test node list since pointer_events affects hit-testing
        self.engine.invalidate_hit_test_node_list();
    }
    pub fn pointer_events(&self) -> bool {
        self.model
            .pointer_events
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    change_model!(position, Point, RenderableFlags::NEEDS_LAYOUT);
    change_model!(scale, Point, RenderableFlags::NEEDS_LAYOUT);
    change_model!(rotation, Point3d, RenderableFlags::NEEDS_LAYOUT);
    change_model!(anchor_point, Point, RenderableFlags::NEEDS_LAYOUT);
    change_model!(
        opacity,
        f32,
        RenderableFlags::NEEDS_LAYOUT.union(RenderableFlags::NEEDS_PAINT)
    );

    change_model!(background_color, PaintColor, RenderableFlags::NEEDS_PAINT);
    change_model!(
        border_corner_radius,
        BorderRadius,
        RenderableFlags::NEEDS_PAINT
    );

    change_model!(border_color, PaintColor, RenderableFlags::NEEDS_PAINT);
    change_model!(border_width, f32, RenderableFlags::NEEDS_PAINT);
    change_model!(shadow_offset, Point, RenderableFlags::NEEDS_PAINT);
    change_model!(shadow_radius, f32, RenderableFlags::NEEDS_PAINT);
    change_model!(shadow_spread, f32, RenderableFlags::NEEDS_PAINT);
    change_model!(shadow_color, Color, RenderableFlags::NEEDS_PAINT);
    change_model!(image_filter_progress, f32, RenderableFlags::NEEDS_PAINT);
    change_model!(clip_content, bool, RenderableFlags::NEEDS_PAINT);
    change_model!(clip_children, bool, RenderableFlags::NEEDS_PAINT);

    /// Set a custom shape for this layer.
    ///
    /// The shape affects the layer's visual boundary for rendering, hit-testing, and clipping.
    /// By default, layers use `Shape::RoundRect` with the `border_corner_radius` attribute.
    ///
    /// # Examples
    /// ```ignore
    /// use layers::prelude::*;
    ///
    /// // Create a triangle path
    /// let mut path = skia_safe::Path::new();
    /// path.move_to((50.0, 0.0));
    /// path.line_to((100.0, 100.0));
    /// path.line_to((0.0, 100.0));
    /// path.close();
    ///
    /// layer.shape(Shape::from_path(&path));
    /// ```
    pub fn shape(&self, shape: Shape) {
        *self.model.shape.write().unwrap() = shape;
        // Trigger repaint to regenerate shape bounds and redraw
        self.engine
            .set_node_flags(self.id, RenderableFlags::NEEDS_PAINT);
    }

    /// Sets the anchor point while compensating the `position` so the layer stays in the
    /// same place on screen. Returns the newly applied position.
    pub fn set_anchor_point_preserving_position(&self, anchor_point: impl Into<Point>) -> Point {
        let new_anchor = anchor_point.into();
        let current_anchor = self.anchor_point();

        if new_anchor.x == current_anchor.x && new_anchor.y == current_anchor.y {
            return self.position();
        }

        let layout_size = {
            let layout_tree = self
                .engine
                .layout_tree
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let layout = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                layout_tree.layout(self.layout_id).cloned()
            })) {
                Ok(Ok(l)) => l,
                _ => return self.position(),
            };
            layout.size
        };

        let scale = self.scale();
        let rotation = self.rotation();

        let mut linear = M44::scale(scale.x, scale.y, 1.0);
        let rotate_x = M44::rotate(
            V3 {
                x: 1.0,
                y: 0.0,
                z: 0.0,
            },
            rotation.x,
        );
        let rotate_y = M44::rotate(
            V3 {
                x: 0.0,
                y: 1.0,
                z: 0.0,
            },
            rotation.y,
        );
        let rotate_z = M44::rotate(
            V3 {
                x: 0.0,
                y: 0.0,
                z: 1.0,
            },
            rotation.z,
        );

        linear = M44::concat(&linear, &rotate_x);
        linear = M44::concat(&linear, &rotate_y);
        linear = M44::concat(&linear, &rotate_z);

        let mut new_position = self.position();
        let delta_local = (
            (new_anchor.x - current_anchor.x) * layout_size.width,
            (new_anchor.y - current_anchor.y) * layout_size.height,
        );
        let delta = linear.map(delta_local.0, delta_local.1, 0.0, 0.0);
        new_position.x += delta.x;
        new_position.y += delta.y;

        self.set_position(new_position, None);
        self.set_anchor_point(new_anchor, None);

        new_position
    }

    pub fn change_size(&self, value: Size) -> AnimatedNodeChange {
        let flags = RenderableFlags::NEEDS_LAYOUT;
        let change: Arc<ModelChange<Size>> = Arc::new(ModelChange {
            value_change: self.model.size.to(value, None),
            flag: flags,
        });

        AnimatedNodeChange {
            node_id: self.id,
            animation_id: None,
            change,
        }
    }
    pub fn set_size(
        &self,
        value: impl Into<Size>,
        transition: impl Into<Option<Transition>>,
    ) -> TransactionRef {
        let transition = transition.into();
        let value: Size = value.into();

        let flags = RenderableFlags::NEEDS_LAYOUT;
        let value_id = self.model.size.id;

        let change: Arc<ModelChange<Size>> = Arc::new(ModelChange {
            value_change: self.model.size.to(value, transition.clone()),
            flag: flags,
        });

        let animation = transition.map(|t| {
            // if there is a transition
            let merged_timing = if let TimingFunction::Spring(mut spring) = t.timing {
                // and the transition is a spring, check if there is already a running transaction
                let velocity = self
                    .engine
                    .get_transaction_for_value(value_id)
                    .map(|running_transaction| {
                        if let Some(animation_id) = running_transaction.animation_id {
                            let animation_state = self.engine.get_animation(animation_id).unwrap();
                            let animation = animation_state.animation;
                            match animation.timing {
                                TimingFunction::Spring(s) => {
                                    let (_current_position, current_velocity) =
                                        s.update_pos_vel_at(animation_state.time);
                                    current_velocity
                                }
                                _ => 0.0,
                            }
                        } else {
                            0.0
                        }
                    })
                    .unwrap_or(0.0);
                spring.initial_velocity = velocity;
                TimingFunction::Spring(spring)
            } else {
                t.timing
            };
            self.engine.add_animation(
                Animation {
                    timing: merged_timing,
                    start: t.delay + self.engine.now(),
                },
                true,
            )
        });
        if animation.is_none() {
            self.model.size.set(value);
        }
        self.engine.schedule_change(self.id, change, animation)
    }
    pub fn size(&self) -> Size {
        self.model.size.value()
    }
    pub fn get_node_layout_style(&self) -> Style {
        self.engine.get_node_layout_style(self.layout_id)
    }
    pub fn set_layout_style(&self, style: Style) {
        self.engine.set_node_layout_style(self.layout_id, style);
    }

    pub fn set_node_layout_size(&self, size: Size) {
        self.engine.set_node_layout_size(self.layout_id, size);
    }

    pub fn node_layout_style(&self) -> Style {
        self.engine.get_node_layout_style(self.layout_id)
    }

    /// Sets the closure that draws this layer's content and schedules a repaint.
    ///
    /// The model's draw-content lock is released before the engine is told:
    /// the render thread reads it while holding the scene arena, so scheduling
    /// the change under it inverts the lock order and deadlocks.
    pub fn set_draw_content<F: Into<ContentDrawFunction>>(&self, content_handler: F) {
        let draw: ContentDrawFunction = content_handler.into();
        *self.model.draw_content.write().unwrap() = Some(draw.into());

        let attribute_id = self.model.blend_mode.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }
    #[allow(unused)]
    pub(crate) fn set_draw_content_internal<F: Into<ContentDrawFunctionInternal>>(
        &self,
        content_handler: F,
    ) {
        *self.model.draw_content.write().unwrap() = Some(content_handler.into());

        self.engine
            .set_node_flags(self.id, RenderableFlags::NEEDS_PAINT);
    }
    pub fn remove_draw_content(&self) {
        *self.model.draw_content.write().unwrap() = None;
        self.engine
            .set_node_flags(self.id, RenderableFlags::NEEDS_PAINT);
    }
    pub fn add_sublayer<'a>(
        &self,
        layer: impl Into<&'a NodeRef>,
    ) -> Result<(), crate::layers::error::LayerError> {
        self.engine.append_layer(layer, self.id)
    }

    pub fn prepend_sublayer(&self, layer: Layer) -> Result<(), crate::layers::error::LayerError> {
        self.engine.prepend_layer(layer, self.id)
    }

    pub fn set_blend_mode(&self, blend_mode: BlendMode) {
        self.model.blend_mode.set(blend_mode);
        let attribute_id = self.model.blend_mode.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }
    /// Whether this layer opts into blurring same-plane content behind it.
    /// See [`Self::set_blur_include_content`].
    pub fn blur_include_content(&self) -> bool {
        self.model.blur_include_content.value()
    }
    /// Opt a `BackgroundBlur` layer into blurring same-plane content painted
    /// behind it (e.g. a popup stacked over another popup in one plane) rather
    /// than only the pre-blurred lower-plane backdrop. See
    /// `RenderLayer::blur_include_content`.
    pub fn set_blur_include_content(&self, include: bool) {
        self.model.blur_include_content.set(include);
        let attribute_id = self.model.blur_include_content.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }

    /// The explicit `BackgroundBlur` region, if one was set.
    /// See [`Self::set_blur_bounds`].
    pub fn blur_bounds(&self) -> Option<skia_safe::RRect> {
        *self.model.blur_bounds.read().unwrap()
    }

    /// Confine this layer's `BackgroundBlur` to `bounds` (layer-local
    /// coordinates) instead of its own rounded bounds.
    ///
    /// A layer normally frosts everything behind its `rbounds`, which assumes
    /// the layer's rectangle and the area meant to be frosted are the same
    /// thing. They are not for a client that paints a transparent margin —
    /// `ext-background-effect-v1` lets it hand over a region, and an
    /// input-method candidate panel uses that to keep the frost inside its
    /// rounded body and out of the drop shadow it draws around it. Without
    /// this the blur squares off the corners and wipes the content behind the
    /// margin, which then shows through the shadow.
    ///
    /// `None` restores the default. Layer-local, so it follows the layer as it
    /// moves; it is NOT clipped to the layer's bounds, so keep it inside them.
    pub fn set_blur_bounds(&self, bounds: Option<skia_safe::RRect>) {
        *self.model.blur_bounds.write().unwrap() = bounds;
        self.engine
            .set_node_flags(self.id, RenderableFlags::NEEDS_PAINT);
    }

    /// Tell the engine where this layer's own content is opaque, in
    /// layer-local coordinates.
    ///
    /// A `BackgroundBlur` layer draws its backdrop everywhere under its shape
    /// and then its content over it. Wherever that content is opaque the
    /// backdrop is covered straight away, so seeding it, blurring it or
    /// replaying a kept blur there is work nobody sees — and on a window whose
    /// opaque listing covers most of it, most of what a repaint costs. The
    /// backdrop leaves these rects out. Empty (the default) leaves nothing out.
    ///
    /// A promise about pixels: a rect that is not really opaque shows through
    /// to whatever was on the surface before, not to the blur.
    pub fn set_opaque_region(&self, rects: Vec<skia_safe::Rect>) {
        *self.model.opaque_region.write().unwrap() = rects;
        self.engine
            .set_node_flags(self.id, RenderableFlags::NEEDS_PAINT);
    }
    pub fn set_display(&self, display: Display) {
        self.model.display.set(display);
    }

    pub fn add_on_pointer_move<F: Into<PointerHandlerFunction>>(&self, handler: F) -> usize {
        let handler = handler.into();

        self.engine
            .add_pointer_handler(self.id, PointerEventType::Move, handler)
    }
    pub fn remove_on_pointer_move(&self, handler_id: usize) {
        self.engine.remove_pointer_handler(self.id, handler_id);
    }
    pub fn add_on_pointer_in<F: Into<PointerHandlerFunction>>(&self, handler: F) -> usize {
        let handler = handler.into();

        self.engine
            .add_pointer_handler(self.id, PointerEventType::In, handler)
    }
    pub fn remove_on_pointer_in(&self, handler_id: Option<usize>) {
        let handler_id = handler_id.unwrap();
        self.engine.remove_pointer_handler(self.id, handler_id);
    }
    pub fn add_on_pointer_out<F: Into<PointerHandlerFunction>>(&self, handler: F) -> usize {
        let handler = handler.into();

        self.engine
            .add_pointer_handler(self.id, PointerEventType::Out, handler)
    }
    pub fn remove_on_pointer_out(&self, handler_id: Option<usize>) {
        let handler_id = handler_id.unwrap();
        self.engine.remove_pointer_handler(self.id, handler_id);
    }
    pub fn add_on_pointer_press<F: Into<PointerHandlerFunction>>(&self, handler: F) -> usize {
        let handler = handler.into();

        self.engine
            .add_pointer_handler(self.id, PointerEventType::Down, handler)
    }
    pub fn remove_on_pointer_press(&self, handler_id: Option<usize>) {
        let handler_id = handler_id.unwrap();
        self.engine.remove_pointer_handler(self.id, handler_id);
    }
    pub fn add_on_pointer_release<F: Into<PointerHandlerFunction>>(&self, handler: F) -> usize {
        let handler = handler.into();

        self.engine
            .add_pointer_handler(self.id, PointerEventType::Up, handler)
    }
    pub fn remove_on_pointer_release(&self, handler_id: Option<usize>) {
        let handler_id = handler_id.unwrap();
        self.engine.remove_pointer_handler(self.id, handler_id);
    }
    pub fn remove_all_pointer_handlers(&self) {
        self.engine.remove_all_pointer_handlers(self.id);
    }
    pub fn render_layer(&self) -> RenderLayer {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.0)
                .filter(|n| !n.is_removed())
                .map(|node| node.get().render_layer.clone())
                .unwrap_or_default()
        })
    }
    pub fn render_position(&self) -> Point {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| {
                    let rl = &node.get().render_layer;
                    Point {
                        x: rl.global_transformed_bounds.x(),
                        y: rl.global_transformed_bounds.y(),
                    }
                })
                .unwrap_or(Point { x: 0.0, y: 0.0 })
        })
    }
    pub fn render_size_transformed(&self) -> Point {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| {
                    let rl = &node.get().render_layer;
                    Point {
                        x: rl.global_transformed_bounds.width(),
                        y: rl.global_transformed_bounds.height(),
                    }
                })
                .unwrap_or(Point { x: 0.0, y: 0.0 })
        })
    }
    pub fn render_size(&self) -> Point {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| {
                    let rl = &node.get().render_layer;
                    Point {
                        x: rl.bounds.width(),
                        y: rl.bounds.height(),
                    }
                })
                .unwrap_or(Point { x: 0.0, y: 0.0 })
        })
    }
    pub fn render_bounds_transformed(&self) -> skia_safe::Rect {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| node.get().render_layer.global_transformed_bounds)
                .unwrap_or_else(skia_safe::Rect::new_empty)
        })
    }
    pub fn render_bounds_with_children_transformed(&self) -> skia_safe::Rect {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| {
                    node.get()
                        .render_layer
                        .global_transformed_bounds_with_children
                })
                .unwrap_or_else(skia_safe::Rect::new_empty)
        })
    }
    pub fn render_bounds_with_children(&self) -> skia_safe::Rect {
        self.engine.scene.with_arena(|arena| {
            arena
                .get(self.id.into())
                .filter(|n| !n.is_removed())
                .map(|node| node.get().render_layer.bounds_with_children)
                .unwrap_or_else(skia_safe::Rect::new_empty)
        })
    }
    pub fn cointains_point(&self, point: impl Into<skia_safe::Point>) -> bool {
        let point = point.into();
        self.render_bounds_transformed().contains(point)
    }
    pub fn children_nodes(&self) -> Vec<NodeRef> {
        let node_id: TreeStorageId = self.id.into();
        {
            self.engine
                .scene
                .with_arena(|arena| node_id.children(arena).map(NodeRef).collect())
        }
    }
    pub fn children(&self) -> Vec<Layer> {
        let node_id: TreeStorageId = self.id.into();
        {
            self.engine.scene.with_arena(|arena| {
                node_id
                    .children(arena)
                    .filter_map(|cid| self.engine.get_layer(&NodeRef(cid)))
                    .collect()
            })
        }
    }
    #[cfg(feature = "layer_state")]
    pub fn with_state<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&LayerDataProps) -> T,
    {
        let data = self.state.read().unwrap();
        f(&data)
    }
    #[cfg(feature = "layer_state")]
    pub fn with_mut_state<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&mut LayerDataProps) -> T,
    {
        let mut data = self.state.write().unwrap();
        f(&mut data)
    }

    /// Sets the image filter for this layer.
    pub fn set_image_filter(&self, filter: impl Into<Option<ImageFilter>>) {
        self.model.image_filter.set(filter.into());
        let attribute_id = self.model.image_filter.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }

    /// Returns the current image filter.
    pub fn image_filter(&self) -> Option<ImageFilter> {
        self.model.image_filter.value()
    }

    /// Returns the value ID for the image filter attribute.
    pub fn image_filter_value_id(&self) -> usize {
        self.model.image_filter.id
    }

    /// Sets the color filter for this layer.
    pub fn set_color_filter(&self, filter: impl Into<Option<ColorFilter>>) {
        self.model.color_filter.set(filter.into());
        let attribute_id = self.model.color_filter.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }

    /// Returns the current color filter.
    pub fn color_filter(&self) -> Option<ColorFilter> {
        self.model.color_filter.value()
    }

    /// Returns the value ID for the color filter attribute.
    pub fn color_filter_value_id(&self) -> usize {
        self.model.color_filter.id
    }

    pub fn set_filter_bounds(&self, bounds: impl Into<Option<skia::Rect>>) {
        let mut model_filter_bounds = self.model.filter_bounds.write().unwrap();
        let bounds = bounds.into();
        *model_filter_bounds = bounds;
    }
    pub fn remove(&self) {
        self.engine.mark_for_delete(self.id);
    }
    pub fn set_effect(&self, effect: impl Effect + 'static) {
        let effect = Arc::new(effect);
        effect.init(self);
        let effect_ref = effect.clone();
        let value_id = self.image_filter_progress_value_id();

        // Clear previous handlers so we don’t accumulate duplicates
        self.engine.clear_value_handlers(value_id);

        self.engine.on_update_value(
            value_id,
            move |l: &Layer, _p| {
                effect_ref.update(l, l.model.image_filter_progress.value());
            },
            false,
        );
        let effect_ref = effect.clone();
        self.engine.on_start_value(
            value_id,
            move |l: &Layer, _| {
                effect_ref.start(l);
            },
            false,
        );
        *self.effect.write().unwrap() = Some(effect.clone());
    }
    pub fn remove_effect(&self) {
        let value_id = self.image_filter_progress_value_id();

        // Clear previous handlers so we don’t accumulate duplicates
        self.engine.clear_value_handlers(value_id);
        let mut effect = self.effect.write().unwrap();

        if let Some(effect) = &*effect {
            effect.finish(self);
        }

        *effect = None;
    }
    pub fn clear_on_change_size_handlers(&self) {
        let size_id = self.model.size.id;
        self.engine.clear_value_handlers(size_id);
    }
    pub fn on_change_size<F: Into<TransactionCallback>>(&self, f: F, once: bool) {
        let size_id = self.model.size.id;
        self.engine.on_update_value(size_id, f, once);
    }
    pub fn set_image_cached(&self, image_cached: bool) {
        self.engine.scene.with_arena_mut(|arena| {
            if let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().set_image_cached(image_cached);
            }
        });
    }

    /// Declare that the custom draw content fills the entire layer bounds with
    /// opaque pixels. This allows occlusion culling to treat the layer as an
    /// occluder even when its background color is transparent.
    pub fn set_content_opaque(&self, content_opaque: bool) {
        self.engine.scene.with_arena_mut(|arena| {
            if let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().set_content_opaque(content_opaque);
            }
        });
    }

    pub fn set_picture_cached(&self, picture_cache: bool) {
        self.engine.scene.with_arena_mut(|arena| {
            if let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().set_picture_cached(picture_cache);
            }
        });
        if !picture_cache {
            self.engine.scene.with_renderable_arena_mut(|arena| {
                let id: usize = self.id.into();
                let node = arena.get_mut(&id).unwrap();
                node.draw_cache = None;
            });
        }
    }

    /// Says that the image of an `image_cached` layer is empty in the middle,
    /// from `inset` inside the layer's box, so that part of it is not drawn.
    ///
    /// For a frame around something else, a window's shadow say, whose image
    /// is large and mostly transparent: blending the transparent part costs
    /// as much as the rest. Whatever the layer does paint there is lost.
    /// `None` (the default) draws the whole image.
    pub fn set_image_hollow(&self, inset: Option<f32>) {
        self.engine.scene.with_arena_mut(|arena| {
            if let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().image_hollow = inset;
            }
        });
    }

    /// Whether what the content closure draws is recorded once and replayed
    /// (the default), or drawn into the target itself on every frame.
    ///
    /// A recording has no GPU surface behind it, so an `image_cached` layer
    /// in a mirrored subtree cannot use its image there: it is recorded as
    /// the drawing it was meant to save, and drawn again at every replay.
    /// Turning the recording off for a mirror ([`Layer::as_content`]) lets
    /// those images be used, at the cost of walking the subtree every frame.
    /// The layer must not be picture cached either, which records it whole.
    pub fn set_content_cached(&self, content_cached: bool) {
        self.engine.scene.with_arena_mut(|arena| {
            if let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().content_cached = content_cached;
            }
        });
        if !content_cached {
            self.engine.scene.with_renderable_arena_mut(|arena| {
                let id: usize = self.id.into();
                if let Some(node) = arena.get_mut(&id) {
                    node.content_cache = None;
                }
            });
        }
    }

    /// Report externally sourced content damage in layer-local coordinates.
    /// Unioned with any existing pending damage. Used when the caller knows
    /// a content region changed but the draw closure itself has no way to
    /// detect it (e.g. Wayland surface buffer damage).
    ///
    /// Sets `NEEDS_PAINT` on this layer and on every follower so mirrors
    /// repaint. Followers fall back to full-bounds repaint (no pending
    /// rect is copied across); partial-damage mirroring is a future
    /// optimisation.
    pub fn add_damage(&self, rect: skia::Rect) {
        let follower_ids: Vec<NodeRef> = self.engine.scene.with_arena_mut(|arena| {
            let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) else {
                return Vec::new();
            };
            let scene_node = node.get_mut();
            scene_node.pending_damage = Some(match scene_node.pending_damage {
                Some(existing) => {
                    let mut u = existing;
                    u.join(rect);
                    u
                }
                None => rect,
            });
            scene_node.insert_flags(RenderableFlags::NEEDS_PAINT);
            scene_node.followers.iter().copied().collect()
        });
        self.mark_followers_needs_paint(&follower_ids);
        let attribute_id = self.model.blend_mode.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }

    /// Replace externally sourced content damage in layer-local coordinates.
    /// Unlike [`Layer::add_damage`], any previously pending rect is discarded.
    /// Useful when the caller has already unioned its damage rects and
    /// wants to hand over the authoritative region for this frame.
    pub fn set_damage(&self, rect: skia::Rect) {
        let follower_ids: Vec<NodeRef> = self.engine.scene.with_arena_mut(|arena| {
            let Some(node) = arena.get_mut(self.id.0).filter(|n| !n.is_removed()) else {
                return Vec::new();
            };
            let scene_node = node.get_mut();
            scene_node.pending_damage = Some(rect);
            scene_node.insert_flags(RenderableFlags::NEEDS_PAINT);
            scene_node.followers.iter().copied().collect()
        });
        self.mark_followers_needs_paint(&follower_ids);
        let attribute_id = self.model.blend_mode.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }

    fn mark_followers_needs_paint(&self, follower_ids: &[NodeRef]) {
        if follower_ids.is_empty() {
            return;
        }
        self.engine.scene.with_arena_mut(|arena| {
            for follower_id in follower_ids {
                if let Some(node) = arena.get_mut(follower_id.0).filter(|n| !n.is_removed()) {
                    node.get_mut().insert_flags(RenderableFlags::NEEDS_PAINT);
                }
            }
        });
    }

    pub fn add_follower_node(&self, follower: impl Into<NodeRef>) {
        let follower = follower.into();
        let leader = self.id;
        self.engine.scene.with_arena_mut(|node_arena| {
            if let Some(node) = node_arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().followers.insert(follower);
            }
            // Record the link on the follower too: it reproduces this node's
            // content, so it needs to know whose subtree extent its own
            // painted area is (see `RenderLayer::content_overflow`).
            if let Some(node) = node_arena.get_mut(follower.0).filter(|n| !n.is_removed()) {
                node.get_mut().following = Some(leader);
            }
        });
        let attribute_id = self.model.blend_mode.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::layout(attribute_id)), None);
    }
    pub fn remove_follower_node(&self, follower: impl Into<NodeRef>) {
        let follower = follower.into();
        let leader = self.id;
        self.engine.scene.with_arena_mut(|node_arena| {
            if let Some(node) = node_arena.get_mut(self.id.0).filter(|n| !n.is_removed()) {
                node.get_mut().followers.remove(&follower);
            }
            if let Some(node) = node_arena.get_mut(follower.0).filter(|n| !n.is_removed()) {
                let scene_node = node.get_mut();
                if scene_node.following == Some(leader) {
                    scene_node.following = None;
                }
            }
        });
    }
    pub fn as_content(&self) -> ContentDrawFunction {
        let engine_ref = self.engine.clone();
        let layer_id = self.id();
        let draw_function = move |c: &skia::Canvas, w: f32, h: f32| {
            // Check if this layer is already being rendered to prevent infinite recursion
            // This can happen when a follower is a descendant of its leader
            let already_rendering = RENDERING_LAYERS.with(|set| set.borrow().contains(&layer_id));
            if already_rendering {
                // Return empty damage to break the recursion
                return skia::Rect::from_xywh(0.0, 0.0, w, h);
            }

            // Mark this layer as being rendered
            RENDERING_LAYERS.with(|set| {
                set.borrow_mut().insert(layer_id);
            });

            let scene = engine_ref.scene.clone();
            let damage = scene
                .try_with_arena(|arena| {
                    scene.with_renderable_arena(|renderable_arena| {
                        render_node_tree(
                            layer_id,
                            arena,
                            renderable_arena,
                            c,
                            1.0,
                            None,
                            None,
                            None,
                        );
                    });
                    // the damage of a mirrored layer is the bounds with children
                    if let Some(scene_node) = arena.get(layer_id.0) {
                        if scene_node.is_removed() {
                            return skia::Rect::from_xywh(0.0, 0.0, w, h);
                        }
                        let render_layer = &scene_node.get().render_layer;
                        let damage = render_layer.bounds_with_children;
                        return damage;
                    }
                    skia::Rect::from_xywh(0.0, 0.0, w, h)
                })
                .unwrap_or(skia::Rect::from_xywh(0.0, 0.0, w, h));

            // Unmark this layer
            RENDERING_LAYERS.with(|set| {
                set.borrow_mut().remove(&layer_id);
            });

            damage
        };
        ContentDrawFunction::from(draw_function)
    }
    pub fn redraw(&self) {
        self.engine
            .set_node_flags(self.id, RenderableFlags::NEEDS_PAINT);
        let attribute_id = self.model.blend_mode.id;
        self.engine
            .schedule_change(self.id, Arc::new(NoopChange::paint(attribute_id)), None);
    }
}

impl fmt::Debug for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Layer")
            .field("id", &self.id)
            // .field("model", &self.model)
            .finish()
    }
}

impl PartialEq for Layer {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Layer {}

impl Hash for Layer {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl From<Layer> for NodeRef {
    fn from(val: Layer) -> Self {
        val.id
    }
}

impl From<&Layer> for NodeRef {
    fn from(val: &Layer) -> Self {
        val.id
    }
}

impl<'a> From<&'a Layer> for &'a NodeRef {
    fn from(val: &'a Layer) -> Self {
        &val.id
    }
}

impl From<Layer> for Option<NodeRef> {
    fn from(val: Layer) -> Self {
        Some(val.id)
    }
}
