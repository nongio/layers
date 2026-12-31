#![allow(warnings)]

use indextree::{Arena, NodeId};
use skia::{FontStyle, Surface};
use skia_safe::Canvas;
use skia_safe::Contains;
use skia_safe::RoundOut;

use crate::{
    engine::{
        draw_to_picture::DrawDebugInfo,
        node::{SceneNode, SceneNodeRenderable},
        scene::Scene,
        storage::{FlatStorage, FlatStorageData, TreeStorageId},
        NodeRef,
    },
    layers::layer::render_layer::{self, RenderLayer},
    types::Color,
    utils::{self, save_image},
};

use super::layer::{draw_debug, draw_layer};
use std::{
    collections::{HashMap, HashSet},
    iter::IntoIterator,
};

/// Manual filter-chain downsample factor (scale-down → blur → scale-up).
///
/// Now that the backdrop downscaling is done by the save_layer itself via
/// [`set_backdrop_scale`] (Skia's experimental small-save-layer feature), the filter
/// chain blurs at full resolution — set to 1.0 so we don't downscale twice. The
/// `matrix_transform` stages collapse to identity and the blur uses the full sigma.
pub(crate) const BACKGROUND_BLUR_DOWNSAMPLE: f32 = 1.0;

/// Backdrop snapshot scale for the `BackgroundBlur` save_layer.
///
/// Passed to Skia's experimental `fExperimentalBackdropScale`: the backdrop is captured
/// and filtered into an offscreen buffer this much smaller in each dimension (so
/// `BACKGROUND_BLUR_SAVE_SCALE²` of the pixels). Since the result is heavily blurred the
/// reduced resolution is imperceptible, but the layer is far cheaper to allocate and blur.
pub(crate) const BACKGROUND_BLUR_SAVE_SCALE: f32 = 0.1;

/// A backdrop image handed to `BackgroundBlur` layers that render into isolated
/// buffers (e.g. KMS planes) and therefore can't see the content behind them.
///
/// - `image`: composite of the planes below, a uniformly scaled copy of the
///   whole scene (see `scale`).
/// - `scale`: the image's resolution relative to the scene (1.0 = full res,
///   0.25 = quarter). The layer's global region is sampled at this scale.
/// - `blurred`: the caller already blurred `image`. The consumer then seeds it
///   directly and SKIPS its own blur pass — blurring within the layer's clipped
///   shape samples transparent pixels at the edge and leaves a faded rim that
///   re-exposes the raw seed. Blurring the whole image once avoids that.
/// - `raw_image`: the *unblurred* composite of the planes below, at the same
///   `scale`. A layer with `blur_include_content` set seeds THIS instead of the
///   pre-blurred `image` and runs the real blur, so same-plane content painted
///   earlier in the pass (e.g. a popup underneath this one) is blurred into the
///   result — the pre-blurred `image` can't include it. `None` (the default)
///   leaves such layers on the pre-blurred fast path.
#[derive(Clone, Copy)]
pub struct ExternalBackdrop<'a> {
    pub image: &'a skia_safe::Image,
    pub scale: f32,
    pub blurred: bool,
    pub raw_image: Option<&'a skia_safe::Image>,
}

/// Sets the experimental backdrop downscale factor on a [`skia_safe::canvas::SaveLayerRec`].
///
/// skia-safe exposes no setter for `SkCanvas::SaveLayerRec::fExperimentalBackdropScale`
/// (the field is private and `NativeAccess` is not re-exported), so we mirror the
/// `#[repr(C)]` layout and write the trailing field directly. The compile-time size
/// assertion guards against the upstream layout drifting. Matches skia-safe 0.93.
fn set_backdrop_scale(rec: &mut skia_safe::canvas::SaveLayerRec, scale: f32) {
    // Mirror of skia_safe::canvas::SaveLayerRec (skia-safe 0.93, #[repr(C)]).
    // filters is an SkSpan = { ptr, len }.
    #[repr(C)]
    struct SaveLayerRecLayout<'a> {
        bounds: Option<&'a skia_safe::Rect>,
        paint: Option<&'a skia_safe::Paint>,
        filters_ptr: *const std::ffi::c_void,
        filters_len: usize,
        backdrop: *const std::ffi::c_void,
        backdrop_tile_mode: u32,
        color_space: *const std::ffi::c_void,
        flags: skia_safe::canvas::SaveLayerFlags,
        experimental_backdrop_scale: f32,
    }
    // Fail the build if the upstream layout ever drifts from our mirror.
    //
    // CAVEAT: this only catches *size* changes. If a future skia-safe version reorders
    // fields, or swaps two same-sized fields, the total size is unchanged and this
    // assertion still passes — yet we'd write `scale` into the wrong field. This is why
    // skia-safe is pinned to `=0.93` in Cargo.toml: a version bump is the only thing that
    // can change the upstream layout, so re-check the real `SaveLayerRec` definition (and
    // this mirror) whenever that pin moves.
    const _: () = assert!(
        std::mem::size_of::<SaveLayerRecLayout<'static>>()
            == std::mem::size_of::<skia_safe::canvas::SaveLayerRec<'static>>()
    );
    // SAFETY: identical #[repr(C)] layout (size asserted above); we only write the trailing f32.
    let mirror = unsafe { &mut *(rec as *mut _ as *mut SaveLayerRecLayout) };
    mirror.experimental_backdrop_scale = scale;
}

// Thread-local caches so the filter objects are built once per rendering thread
// and reused every frame. Skia ImageFilters are immutable ref-counted descriptors
// (no GPU state), so cloning is just an atomic ref-count bump.
thread_local! {
    static BACKDROP_FILTER_CACHE: std::cell::RefCell<Option<skia_safe::ImageFilter>> =
        const { std::cell::RefCell::new(None) };
    static BACKDROP_FILTER_VIBRANCY_CACHE: std::cell::RefCell<Option<skia_safe::ImageFilter>> =
        const { std::cell::RefCell::new(None) };
}

/// Returns the backdrop filter for `BackgroundBlur`, creating it on first call per thread.
///
/// The filter chain is: scale_down → blur (smaller kernel) → scale_up [→ vibrancy].
/// Parameters are derived from `BACKGROUND_BLUR_SIGMA` and `BACKGROUND_BLUR_DOWNSAMPLE`.
fn backdrop_filter(apply_vibrancy: bool) -> Option<skia_safe::ImageFilter> {
    let cache = if apply_vibrancy {
        &BACKDROP_FILTER_VIBRANCY_CACHE
    } else {
        &BACKDROP_FILTER_CACHE
    };
    cache.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            *opt = build_backdrop_filter(BACKGROUND_BLUR_SIGMA, apply_vibrancy);
        }
        opt.clone()
    })
}

/// The backdrop filter with its input confined to `bounds` (layer-local
/// coordinates) and mirrored beyond them, so the blur never samples pixels
/// outside the layer — see the `BackgroundBlur` paint path for why. Built per
/// call: the crop rect is the layer's own size, so it cannot share the cached
/// filter. The filter graph is a handful of small allocations; the blur itself
/// is where the time goes.
fn backdrop_filter_within(
    bounds: &skia_safe::Rect,
    apply_vibrancy: bool,
) -> Option<skia_safe::ImageFilter> {
    let input = skia_safe::image_filters::crop(bounds, skia_safe::TileMode::Mirror, None)?;
    build_backdrop_filter_with_input(BACKGROUND_BLUR_SIGMA, apply_vibrancy, Some(input))
}

/// Builds the backdrop `ImageFilter` from scratch.
///
/// Prefer `backdrop_filter()` over calling this directly so the result is cached.
fn build_backdrop_filter(blur_sigma: f32, apply_vibrancy: bool) -> Option<skia_safe::ImageFilter> {
    build_backdrop_filter_with_input(blur_sigma, apply_vibrancy, None)
}

/// [`build_backdrop_filter`] over an explicit input filter (`None` = the
/// source image).
fn build_backdrop_filter_with_input(
    blur_sigma: f32,
    apply_vibrancy: bool,
    input: Option<skia_safe::ImageFilter>,
) -> Option<skia_safe::ImageFilter> {
    let s = BACKGROUND_BLUR_DOWNSAMPLE;

    // Scale the backdrop down, blur with a proportionally smaller sigma, then scale back
    // up. The save_layer bounds already constrain the output region so no explicit
    // crop_rect is needed. When `s == 1.0` the scale stages are identity and the blur
    // runs at full resolution — downsampling is delegated to the save_layer's backdrop
    // scale (see [`set_backdrop_scale`]) instead, so skip building the no-op transforms.
    let blurred = if s == 1.0 {
        skia_safe::image_filters::blur(
            (blur_sigma, blur_sigma),
            skia_safe::TileMode::Mirror,
            input,
            None,
        )?
    } else {
        let sampling = skia_safe::SamplingOptions::new(
            skia_safe::FilterMode::Linear,
            skia_safe::MipmapMode::None,
        );
        let scale_down = skia_safe::image_filters::matrix_transform(
            &skia_safe::Matrix::scale((s, s)),
            sampling,
            input,
        )?;
        let blur = skia_safe::image_filters::blur(
            (blur_sigma * s, blur_sigma * s),
            skia_safe::TileMode::Mirror,
            scale_down,
            None,
        )?;
        skia_safe::image_filters::matrix_transform(
            &skia_safe::Matrix::scale((1.0 / s, 1.0 / s)),
            sampling,
            blur,
        )?
    };

    if apply_vibrancy {
        // Apply vibrancy on top of the upscaled blur.
        skia_safe::image_filters::color_filter(vibrancy_color_filter(), blurred, None)
    } else {
        Some(blurred)
    }
}

/// Saturation and contrast of the vibrancy tone map. Mild by design: the
/// point is to keep a frosted surface distinguishable from what is behind it
/// — a plain Gaussian blur of a flat white background is still flat white, and
/// a translucent material over it composites back to white — without the
/// backdrop reading as a filtered photograph.
const VIBRANCY_SATURATION: f32 = 1.10;
const VIBRANCY_CONTRAST: f32 = 1.06;

thread_local! {
    static VIBRANCY_FILTER_CACHE: std::cell::RefCell<Option<skia_safe::ColorFilter>> =
        const { std::cell::RefCell::new(None) };
}

/// The tone map applied to a blurred backdrop, built once per thread.
///
/// Every frosted surface goes through this, whichever path blurred it: layers
/// that blur their own backdrop in the scene, and consumers that seed an
/// already-blurred backdrop from outside (a compositor building one composite
/// for several render targets, where the blur happens once, up front, and the
/// layers skip their own). Both must grade the result identically or the same
/// material takes on two different tints depending on how it was drawn — which
/// is why this is a shared function rather than a constant each side copies.
pub fn vibrancy_color_filter() -> skia_safe::ColorFilter {
    VIBRANCY_FILTER_CACHE.with(|cell| {
        let mut opt = cell.borrow_mut();
        opt.get_or_insert_with(|| skia_safe::color_filters::matrix(&vibrancy_matrix(), None))
            .clone()
    })
}

/// The luma-preserving saturation matrix scaled by the contrast gain, as a
/// colour matrix. Rec. 709 coefficients.
fn vibrancy_matrix() -> skia_safe::ColorMatrix {
    let sat = VIBRANCY_SATURATION;
    let con = VIBRANCY_CONTRAST;
    let (lr, lg, lb) = (0.213_f32, 0.715_f32, 0.072_f32);
    #[rustfmt::skip]
    let matrix = skia_safe::ColorMatrix::new(
        con * (lr + (1.0 - lr) * sat), con * (lg - lg * sat),         con * (lb - lb * sat),         0.0, 0.0,
        con * (lr - lr * sat),         con * (lg + (1.0 - lg) * sat), con * (lb - lb * sat),         0.0, 0.0,
        con * (lr - lr * sat),         con * (lg - lg * sat),         con * (lb + (1.0 - lb) * sat), 0.0, 0.0,
        0.0,                           0.0,                           0.0,                           1.0, 0.0,
    );
    matrix
}

pub trait DrawScene {
    fn draw_scene(
        &self,
        scene: std::sync::Arc<Scene>,
        root_id: NodeRef,
        damage: Option<skia_safe::Rect>,
    );
}

/// Draw the scene to the given skia::Canvas
pub fn draw_scene(canvas: &skia::Canvas, scene: std::sync::Arc<Scene>, root_id: NodeRef) {
    scene.with_arena(|scene_arena| {
        scene.with_renderable_arena(|renderables_arena| {
            if let Some(root) = scene_arena.get(root_id.into()) {
                let node = root.get();
                let restore_point = canvas.save();
                set_node_transform(node, canvas);
                render_node_tree(
                    root_id,
                    scene_arena,
                    renderables_arena,
                    canvas,
                    1.0,
                    None,
                    None,
                    None,
                );
                canvas.restore_to_count(restore_point);
            }
        });
    });
}

pub fn node_tree_list(
    node_ref: NodeRef,
    arena: &Arena<SceneNode>,
    context_opacity: f32,
) -> Vec<(NodeRef, f32)> {
    let mut nodes = Vec::new();
    let node_id: TreeStorageId = node_ref.into();

    let node = arena.get(node_id).unwrap().get();
    let context_opacity = node.render_layer.opacity * context_opacity;
    if !node.hidden() && context_opacity > 0.0 {
        nodes.push((node_ref, context_opacity));
        let children = node_id.children(arena).collect::<Vec<NodeId>>();
        for child_id in children.iter() {
            let child_ref = NodeRef(child_id.clone());

            nodes.extend(node_tree_list(child_ref, arena, context_opacity));
        }
    }
    nodes
}

pub fn node_tree_list_visible<'a>(
    nodes: impl std::iter::DoubleEndedIterator<Item = &'a (NodeRef, f32)>,
    arena: &Arena<SceneNode>,
) -> Vec<(NodeRef, f32)> {
    let mut visible_nodes = Vec::new();
    let mut damage = Vec::<skia_safe::RRect>::new();

    for (node_ref, context_opacity) in nodes.into_iter().rev() {
        let node_id: TreeStorageId = node_ref.clone().into();
        let node = arena.get(node_id).unwrap().get();
        let rbounds = node.render_layer.global_transformed_rbounds;
        let bounds = node.render_layer.global_transformed_bounds;

        let is_covered = damage.iter().any(|rect| rect.contains(bounds));
        // If the rectangle is not completely covered, add the node to visible_nodes
        if !is_covered {
            visible_nodes.push((node_ref.clone(), context_opacity.clone()));

            if context_opacity.to_bits() == 1_f32.to_bits()
                && node.render_layer.blend_mode != crate::prelude::BlendMode::BackgroundBlur
            {
                damage.push(rbounds);
            }
        }
    }
    visible_nodes
}

use std::sync::{Mutex, Once};

static INIT_SURFACES: Once = Once::new();
static mut NODE_SURFACES: Option<Mutex<HashMap<NodeRef, (usize, Surface, skia::Image)>>> = None;

fn surface_offset_for_render_layer(render_layer: &RenderLayer) -> skia_safe::Point {
    skia_safe::Point::new(
        render_layer.border_width / 2.0,
        render_layer.border_width / 2.0,
    )
}
fn surface_size_for_render_layer(render_layer: &RenderLayer) -> skia_safe::Point {
    let bounds = render_layer
        .bounds_with_children
        .with_outset((render_layer.border_width, render_layer.border_width));
    skia_safe::Point::new(bounds.width(), bounds.height())
}
/// How a cached image is sampled when drawn at `at`: point sampled where each
/// of its pixels lands on one of the target's, which gives the same pixels as
/// any filter would and costs the least, bicubic everywhere else.
fn image_sampling(canvas: &Canvas, at: (f32, f32)) -> skia::SamplingOptions {
    let whole = |v: f32| (v - v.round()).abs() < 1e-3;
    let matrix = canvas.local_to_device_as_3x3();
    let pixel_for_pixel = matrix.is_translate()
        && whole(matrix.translate_x() + at.0)
        && whole(matrix.translate_y() + at.1);
    if pixel_for_pixel {
        skia::SamplingOptions::from(skia::FilterMode::Nearest)
    } else {
        skia::SamplingOptions::from(skia::CubicResampler::catmull_rom())
    }
}

/// `frame` without the `hole` inside it, as the four rectangles around it.
/// They share their edges, so drawn without antialiasing they leave no seam.
fn around(frame: &skia::Rect, hole: &skia::Rect) -> [skia::Rect; 4] {
    [
        skia::Rect::from_ltrb(frame.left, frame.top, frame.right, hole.top),
        skia::Rect::from_ltrb(frame.left, hole.top, hole.left, hole.bottom),
        skia::Rect::from_ltrb(hole.right, hole.top, frame.right, hole.bottom),
        skia::Rect::from_ltrb(frame.left, hole.bottom, frame.right, frame.bottom),
    ]
}

/// Drop the cached surfaces of nodes that have left the scene.
///
/// An `image_cache`d node keeps its raster here, keyed by id, and the entry
/// is otherwise replaced only when the node grows past it: without this, a
/// removed node's surface — a window's worth of GPU memory, unbudgeted, so
/// Skia's own cache never trims it — stayed allocated for the life of the
/// process, once per window ever closed.
pub fn forget_surfaces_for_nodes<'a>(nodes: impl IntoIterator<Item = &'a NodeRef>) -> usize {
    let mut freed = 0;
    unsafe {
        if let Some(ref surfaces) = NODE_SURFACES {
            let mut surfaces = surfaces.lock().unwrap();
            for node_ref in nodes {
                if surfaces.remove(node_ref).is_some() {
                    freed += 1;
                }
            }
        }
    }
    freed
}

/// How many node surfaces are cached, and their size in bytes (RGBA8).
pub fn node_surfaces_stats() -> (usize, usize) {
    unsafe {
        match NODE_SURFACES {
            Some(ref surfaces) => {
                let surfaces = surfaces.lock().unwrap();
                let bytes = surfaces
                    .values()
                    .map(|(_, s, _)| s.width() as usize * s.height() as usize * 4)
                    .sum();
                (surfaces.len(), bytes)
            }
            None => (0, 0),
        }
    }
}

pub fn set_surface_for_node(
    node_ref: &NodeRef,
    surface: Surface,
    image: skia::Image,
    frame: usize,
) {
    unsafe {
        if let Some(ref surfaces) = NODE_SURFACES {
            let mut surfaces = surfaces.lock().unwrap();
            surfaces.insert(node_ref.clone(), (frame, surface, image));
        }
    }
}
pub fn surface_for_node(
    node_ref: &NodeRef,
    node: &SceneNode,
    render_layer: &RenderLayer,
    context: &mut skia_safe::gpu::DirectContext,
) -> Option<(usize, Surface, skia::Image)> {
    INIT_SURFACES.call_once(|| unsafe {
        NODE_SURFACES = Some(Mutex::new(HashMap::new()));
    });

    unsafe {
        if let Some(ref surfaces) = NODE_SURFACES {
            let mut surfaces = surfaces.lock().unwrap();
            if let Some((frame, surface, image)) = surfaces.get(node_ref) {
                if surface.direct_context().unwrap().id() == context.id() {
                    let size = surface_size_for_render_layer(render_layer);
                    if surface.width() >= size.x as i32 && surface.height() >= size.y as i32 {
                        return Some((*frame, surface.clone(), image.clone()));
                    } else {
                        // Surface size is not enough, remove the surface
                        drop(surface);
                        surfaces.remove(&node_ref);
                    }
                } else {
                    // Surface is not created with the current context, remove the surface
                    drop(surface);
                    surfaces.remove(&node_ref);
                }
            }
            // Create a new surface for the node
            let mut surface = create_surface_for_node(node, render_layer, context)?;
            let image = surface.image_snapshot();

            surfaces.insert(node_ref.clone(), (0, surface.clone(), image.clone()));
            return Some((0, surface, image));
        }
    }
    None
}
pub fn create_surface_for_node(
    node: &SceneNode,
    render_layer: &RenderLayer,
    context: &mut skia_safe::gpu::DirectContext,
) -> Option<Surface> {
    let bounds = surface_size_for_render_layer(render_layer);
    let width = (bounds.x * SUBTREE_SAFE_MARGIN) as i32;
    let height = (bounds.y * SUBTREE_SAFE_MARGIN) as i32;
    if width == 0 || height == 0 {
        // tracing::warn!(
        //     "Invalid size for surface {:?} [{:?}]",
        //     node.id().unwrap(),
        //     bounds
        // );
        return None;
    }

    let image_info = skia_safe::ImageInfo::new(
        (width, height),
        skia_safe::ColorType::RGBA8888,
        skia_safe::AlphaType::Premul,
        None,
    );

    let surface = skia_safe::gpu::surfaces::render_target(
        context,
        skia_safe::gpu::Budgeted::No,
        &image_info,
        None,
        skia_safe::gpu::SurfaceOrigin::TopLeft,
        None,
        false,
        false,
    )
    .unwrap();

    Some(surface)
}

#[profiling::function]
/// paint a node and his subtree in the provided canvas
pub fn paint_node_tree(
    node_ref: NodeRef,
    scene_arena: &Arena<SceneNode>,
    renderables_arena: &FlatStorageData<SceneNodeRenderable>,
    render_canvas: &skia_safe::Canvas,
    render_layer: &RenderLayer,
    context_opacity: f32,
    offscreen: bool,
    dbg_info: Option<&DrawDebugInfo>,
    skip_self: bool,
    occluded: Option<&HashSet<NodeRef>>,
    damage_region: Option<&skia_safe::Region>,
    external_backdrop: Option<ExternalBackdrop>,
) {
    let node_id: TreeStorageId = node_ref.into();

    if !skip_self {
        paint_node(
            node_ref,
            scene_arena,
            renderables_arena,
            render_canvas,
            context_opacity,
            offscreen,
            damage_region,
            external_backdrop,
        );
        if let Some(dbg_info) = dbg_info {
            draw_debug(render_canvas, dbg_info, render_layer);
        }
    }
    let mut context_opacity = render_layer.opacity * context_opacity;
    // An image-cached subtree is drawn into its cache at full strength and
    // faded once, as a whole, when the cache is drawn: its children start
    // from 1.0 in there, or they would be faded by this node twice.
    if (offscreen) {
        context_opacity = 1.0;
    }
    // TODO: clip bounds only if the layer is set to clip children
    let restore_point = render_canvas.save();
    if render_layer.clip_children {
        render_layer.clip_to_shape(render_canvas, skia_safe::ClipOp::Intersect, true);
    }
    // let bounds = skia_safe::Rect::from_wh(render_layer.size.x, render_layer.size.y);
    // canvas.clip_rect(bounds, None, None);
    node_id.children(scene_arena).for_each(|child_id| {
        let child_ref = NodeRef(child_id);
        let child = scene_arena.get(child_id).unwrap().get();

        // Damage-based subtree culling: if the child (including all its
        // descendants) falls entirely outside the damage region, skip it.
        if let Some(region) = damage_region {
            let child_bounds = child.render_layer.global_transformed_bounds_with_children;
            let irect: skia_safe::IRect = child_bounds.round_out();
            if !region.intersects_rect(irect) {
                return;
            }
        }

        let restore_point = render_canvas.save();
        set_node_transform(child, render_canvas);
        render_node_tree(
            child_ref,
            scene_arena,
            renderables_arena,
            render_canvas,
            context_opacity,
            occluded,
            damage_region,
            external_backdrop,
        );
        render_canvas.restore_to_count(restore_point);
    });
    render_canvas.restore_to_count(restore_point);
}

pub fn set_node_transform(node: &SceneNode, canvas: &Canvas) {
    let transform = node.render_layer.local_transform.to_m33();
    canvas.concat(&transform);
}

/// Render a node and his subtree in the provided canvas
/// taking care of the image caching if needed
#[profiling::function]
pub fn render_node_tree(
    node_ref: NodeRef,
    scene_arena: &Arena<SceneNode>,
    renderables_arena: &FlatStorageData<SceneNodeRenderable>,
    render_canvas: &skia_safe::Canvas,
    context_opacity: f32,
    occluded: Option<&HashSet<NodeRef>>,
    damage_region: Option<&skia_safe::Region>,
    external_backdrop: Option<ExternalBackdrop>,
) {
    let node_id: TreeStorageId = node_ref.into();
    #[cfg(feature = "profile-with-puffin")]
    profiling::puffin::profile_scope!("render_node_tree", format!("{}", node_id));
    let scene_node = scene_arena.get(node_id);
    if (scene_node.is_none()) {
        return;
    }
    let node = scene_node.unwrap();
    if (node.is_removed()) {
        return;
    }
    let scene_node = node.get();
    if scene_node.hidden() {
        return;
    }
    // Skip fully occluded nodes' own painting, but still traverse children.
    // A child might be the occluder of its parent, so we cannot skip the subtree.
    let is_self_occluded = occluded.map_or(false, |set| set.contains(&node_ref));

    let render_layer = &scene_node.render_layer;
    let restore_point = render_canvas.save();
    // render_canvas.concat(&render_layer.local_transform.to_m33());
    let dbg_info = scene_node._debug_info.as_ref();
    if scene_node.is_image_cached() && !is_self_occluded {
        #[cfg(feature = "profile-with-puffin")]
        profiling::puffin::profile_scope!("image_cached");
        // in this case the layer is ping-ponged
        if let Some(rendering_surface) = unsafe { render_canvas.surface() } {
            if let Some(mut recording_ctx) = rendering_surface.recording_context() {
                if let Some((recorded_frame, mut recording_surface, mut image)) = surface_for_node(
                    &node_ref,
                    scene_node,
                    &render_layer,
                    &mut recording_ctx.as_direct_context().unwrap(),
                ) {
                    // if there is a surface for image caching draw in it
                    let surface_size = surface_size_for_render_layer(&render_layer);
                    let surface_offset = surface_offset_for_render_layer(&render_layer);

                    let surface_position_x = render_layer.bounds_with_children.x();
                    let surface_position_y = render_layer.bounds_with_children.y();

                    let bounds = render_layer.bounds;

                    let offset = skia_safe::M44::translate(
                        surface_offset.x - surface_position_x,
                        surface_offset.y - surface_position_y,
                        0.0,
                    );

                    // draw into the offscreen surface
                    let current_frame = scene_node.frame_number;

                    // A follower (replicate_node) repaints when its own
                    // frame moves, like any other node: the engine marks the
                    // followers of a node, and of every ancestor of a node,
                    // whose pixels changed, so the follower's frame number
                    // already covers its leader's subtree. Comparing the
                    // leader's frame number with the one recorded here would
                    // compare two unrelated counters — they are per node —
                    // and repaint the offscreen surface on every frame, at
                    // the leader's full size, for as long as it is visible.
                    let needs_repaint = current_frame != recorded_frame;

                    if needs_repaint || dbg_info.is_some() {
                        let surface_bounds = skia::Rect::from_wh(
                            recording_surface.width() as f32,
                            recording_surface.height() as f32,
                        );
                        let recording_canvas = recording_surface.canvas();
                        // recording_canvas.clip_rect(scene_node.bounds_with_children(), Some(skia::ClipOp::Intersect), false);

                        recording_canvas.clear(skia_safe::Color::TRANSPARENT);
                        recording_canvas.save();
                        recording_canvas.set_matrix(&offset);

                        paint_node_tree(
                            node_ref,
                            scene_arena,
                            renderables_arena,
                            &recording_canvas,
                            &render_layer,
                            context_opacity,
                            true,
                            dbg_info,
                            false, // not self-occluded (checked above)
                            occluded,
                            None, // damage is in screen-space, not offscreen-surface-space
                            // The offscreen surface has its own matrix; the global-space
                            // accumulator can't be aligned here, so cross-buffer blur is
                            // not applied to image-cached subtrees' descendants.
                            None,
                        );
                        // debug drawing
                        // let mut paint = skia_safe::Paint::default();
                        // paint.set_color4f(Color::new_hex("#27AC12").c4f(), None);
                        // paint.set_stroke(true);
                        // paint.set_stroke_width(4.0);
                        // recording_canvas.draw_rect(render_layer.bounds_with_children, &paint);
                        // let font_mgr = skia_safe::FontMgr::new();
                        // let typeface = font_mgr
                        //     .match_family_style("Inter", FontStyle::normal())
                        //     .unwrap();
                        // let font = skia::Font::from_typeface_with_params(typeface, 20.0, 1.0, 0.0);
                        // paint.set_stroke(false);
                        // recording_canvas.draw_str(
                        //     format!("{} | {}", render_layer.opacity, current_frame),
                        //     (
                        //         render_layer.bounds_with_children.x() + 5.0,
                        //         render_layer.bounds_with_children.y() + 25.0,
                        //     ),
                        //     &font,
                        //     &paint,
                        // );

                        recording_canvas.restore();

                        image = recording_surface.image_snapshot();
                        // Store the current frame as the recorded frame
                        // (we've now rendered with both our state and the followed state)
                        set_surface_for_node(
                            &node_ref,
                            recording_surface.clone(),
                            image.clone(),
                            current_frame,
                        );
                    } // end draw into the offscreen surface

                    let mut paint = skia_safe::Paint::default();
                    paint.set_color4f(skia_safe::Color4f::new(1.0, 0.0, 0.0, 1.0), None);

                    let width = recording_surface.width() as f32;
                    let height = recording_surface.height() as f32;
                    let x = render_layer.bounds.x();
                    let y = render_layer.bounds.y();

                    paint.set_alpha_f(context_opacity * render_layer.opacity);

                    if let Some(filter) = render_layer.image_filter.as_ref() {
                        if let Some(filter_bounds) = render_layer.image_filter_bounds.as_ref() {
                            render_canvas.clip_rect(&filter_bounds, None, None);
                        }
                        paint.set_image_filter(filter.clone());
                    }
                    if let Some(filter) = render_layer.color_filter.as_ref() {
                        if let Some(filter_bounds) = render_layer.image_filter_bounds.as_ref() {
                            render_canvas.clip_rect(&filter_bounds, None, None);
                        }
                        paint.set_color_filter(filter.clone());
                    }
                    // the render_canvas has already the transform applied
                    let x = render_layer.bounds_with_children.x() - surface_offset.x;
                    let y = render_layer.bounds_with_children.y() - surface_offset.y;

                    let opacity = context_opacity * render_layer.opacity;

                    // Apply backdrop effects for descendant regions that need it
                    // Converts Vec<RRect> to Path for clipping with rounded rectangles
                    //
                    // A `BackgroundBlur` descendant cannot blur anything inside the
                    // offscreen (the pixels behind the subtree are not in it), so the
                    // blur is done here instead, straight on the destination, under the
                    // region the descendant occupies. That only lines up while the
                    // cached image lands where the layout says it does. An image filter
                    // moves or deforms it — the genie minimize warps the window down
                    // into the dock — and the blur would stay behind as a crisp,
                    // undeformed rectangle of frosted desktop at the old position while
                    // the window animates away from it. No blur is the lesser artifact.
                    let deformed = render_layer.image_filter.is_some();
                    if let Some(backdrop_rrects) = render_layer
                        .backdrop_blur_region
                        .as_ref()
                        .filter(|_| !deformed)
                    {
                        profiling::scope!("background_blur_image_cached_descendants");

                        let before_backdrop = render_canvas.save();

                        // Build a path from all the rounded rects
                        let mut backdrop_builder = skia_safe::PathBuilder::new();
                        for rrect in backdrop_rrects {
                            backdrop_builder.add_rrect(*rrect, None, 0);
                        }
                        let backdrop_path = backdrop_builder.snapshot();

                        // Clip to the backdrop path (supports rounded rects)
                        render_canvas.clip_path(&backdrop_path, skia_safe::ClipOp::Intersect, true);

                        let path_bounds = backdrop_path.bounds();

                        // Use cached filter — same vibrancy as direct-rendered layers.
                        // The save_layer bounds constrains the output, no crop_rect needed.
                        if let Some(filter) = backdrop_filter(true) {
                            profiling::scope!("apply backdrop descendants");
                            let mut backdrop_paint = skia_safe::Paint::default();
                            backdrop_paint.set_alpha_f(opacity);
                            let mut save_layer_rec = skia_safe::canvas::SaveLayerRec::default();
                            save_layer_rec =
                                save_layer_rec.bounds(&path_bounds).paint(&backdrop_paint);
                            save_layer_rec = save_layer_rec.backdrop(&filter);
                            set_backdrop_scale(&mut save_layer_rec, BACKGROUND_BLUR_SAVE_SCALE);
                            render_canvas.save_layer(&save_layer_rec);
                        }

                        render_canvas.restore_to_count(before_backdrop);
                    }

                    let frame = skia::Rect::from_xywh(x, y, width, height);
                    let sampling = image_sampling(render_canvas, (x, y));
                    // A filter works on the image as a whole.
                    let hollow = scene_node
                        .image_hollow
                        .filter(|_| paint.image_filter().is_none())
                        .map(|inset| render_layer.bounds.with_inset((inset, inset)))
                        .filter(|hollow| !hollow.is_empty() && frame.contains(*hollow));
                    match hollow {
                        None => {
                            render_canvas.draw_image_with_sampling_options(
                                &image,
                                (x, y),
                                sampling,
                                Some(&paint),
                            );
                        }
                        Some(hollow) => {
                            // Short of the spare room the surface was made
                            // with, which is as empty as the middle.
                            let mut painted = skia::Rect::from_xywh(
                                x,
                                y,
                                surface_size.x.ceil() + 1.0,
                                surface_size.y.ceil() + 1.0,
                            );
                            painted.intersect(frame);
                            for part in around(&painted, &hollow) {
                                render_canvas.draw_image_rect_with_sampling_options(
                                    &image,
                                    Some((
                                        &part.with_offset((-x, -y)),
                                        skia::canvas::SrcRectConstraint::Fast,
                                    )),
                                    part,
                                    sampling,
                                    &paint,
                                );
                            }
                        }
                    }

                    render_canvas.restore_to_count(restore_point);
                    return;
                }
            }
        }
    }

    // here is when the layer is directly rendered to the screen

    paint_node_tree(
        node_ref,
        scene_arena,
        renderables_arena,
        render_canvas,
        &render_layer,
        context_opacity,
        false,
        dbg_info,
        is_self_occluded,
        occluded,
        damage_region,
        external_backdrop,
    );

    render_canvas.restore_to_count(restore_point);
}
pub(crate) const BACKGROUND_BLUR_SIGMA: f32 = 40.0;

/// Blurred backdrops kept per render thread. A handful of frosted layers is a
/// busy desktop; the cap only matters when many come and go.
const BLUR_CACHE_CAPACITY: usize = 32;

/// Everything a cached blurred backdrop was produced under. The cached pixels
/// are drawn again only while all of it still holds.
#[derive(Clone, PartialEq)]
pub(crate) struct BlurCacheKey {
    /// Where the blurred shape landed on the surface, clamped to it.
    pub(crate) device_rect: skia_safe::IRect,
    matrix: skia_safe::Matrix,
    size: skia_safe::Size,
    rbounds: skia_safe::RRect,
    blur_bounds: Option<skia_safe::RRect>,
    /// Left out of the blur; a kept image holds no backdrop there.
    opaque_region: Vec<skia_safe::Rect>,
    /// Bumped by the engine whenever damage lands beneath the shape.
    generation: u64,
    /// The external backdrop images seeded under the shape, by identity.
    backdrop: Option<(u32, Option<u32>)>,
}

impl BlurCacheKey {
    fn new(
        canvas: &skia_safe::Canvas,
        render_layer: &RenderLayer,
        external_backdrop: Option<ExternalBackdrop>,
    ) -> Option<Self> {
        // SAFETY: only read for its dimensions; the canvas outlives this call.
        let surface = unsafe { canvas.surface() }?;
        let matrix = canvas.local_to_device_as_3x3();
        let bounds =
            skia_safe::Rect::from_xywh(0.0, 0.0, render_layer.size.width, render_layer.size.height);
        let (mapped, _) = matrix.map_rect(bounds);
        let device_rect = skia_safe::IRect::intersect(
            &mapped.round_out(),
            &skia_safe::IRect::from_wh(surface.width(), surface.height()),
        )?;
        Some(Self {
            device_rect,
            matrix,
            size: render_layer.size,
            rbounds: render_layer.rbounds,
            blur_bounds: render_layer.blur_bounds,
            opaque_region: render_layer.opaque_region.clone(),
            generation: render_layer.backdrop_generation,
            backdrop: external_backdrop
                .map(|b| (b.image.unique_id(), b.raw_image.map(|raw| raw.unique_id()))),
        })
    }
}

struct BlurCacheEntry {
    key: BlurCacheKey,
    image: skia_safe::Image,
    used: u64,
}

thread_local! {
    static BLUR_CACHE: std::cell::RefCell<std::collections::HashMap<NodeRef, BlurCacheEntry>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static BLUR_CACHE_CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn blur_cache_tick() -> u64 {
    BLUR_CACHE_CLOCK.with(|clock| {
        let now = clock.get().wrapping_add(1);
        clock.set(now);
        now
    })
}

/// The blurred backdrop cached for `node`, if it was produced under `key`.
fn blur_cache_get(node: NodeRef, key: &BlurCacheKey) -> Option<skia_safe::Image> {
    let now = blur_cache_tick();
    BLUR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let entry = cache.get_mut(&node).filter(|entry| entry.key == *key)?;
        entry.used = now;
        Some(entry.image.clone())
    })
}

/// Keep the pixels the blur just left on the surface under the shape.
fn blur_cache_store(canvas: &skia_safe::Canvas, node: NodeRef, key: BlurCacheKey) {
    // SAFETY: the canvas belongs to this surface for the duration of the call.
    let Some(mut surface) = (unsafe { canvas.surface() }) else {
        return;
    };
    let Some(image) = surface.image_snapshot_with_bounds(key.device_rect) else {
        return;
    };
    let now = blur_cache_tick();
    BLUR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.insert(
            node,
            BlurCacheEntry {
                key,
                image,
                used: now,
            },
        );
        if cache.len() > BLUR_CACHE_CAPACITY {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.used)
                .map(|(node, _)| *node)
            {
                cache.remove(&oldest);
            }
        }
    });
}

/// Where on the surface this thread keeps a blurred backdrop for `node`, if
/// it was blurred at the layer's current `generation` — the pixels a repaint
/// covering only part of the shape draws again instead of blurring.
///
/// A renderer that splits its damage into passes has to know this rather than
/// assume it: the blur is kept only from a pass whose clip covered the whole
/// of the rect returned here, which is rounded out from the canvas matrix and
/// can differ by a pixel from the layer's bounds at a fractional scale. A
/// partial pass over a shape with no kept blur blurs only that part of it and
/// leaves a seam where the pass stopped.
pub fn kept_blur_rect(node: NodeRef, generation: u64) -> Option<skia_safe::IRect> {
    BLUR_CACHE.with(|cache| {
        cache
            .borrow()
            .get(&node)
            .filter(|entry| entry.key.generation == generation)
            .map(|entry| entry.key.device_rect)
    })
}

/// Drop every cached blurred backdrop on this thread — for a render context
/// that is being torn down, whose images must not outlive it.
pub fn clear_blur_cache() {
    BLUR_CACHE.with(|cache| cache.borrow_mut().clear());
}

// paint a single node in the provided canvas
#[profiling::function]
pub(crate) fn paint_node(
    node_ref: NodeRef,
    scene_arena: &Arena<SceneNode>,
    renderables_arena: &FlatStorageData<SceneNodeRenderable>,
    canvas: &skia_safe::Canvas,
    context_opacity: f32,
    offscreen: bool,
    damage_region: Option<&skia_safe::Region>,
    external_backdrop: Option<ExternalBackdrop>,
) -> usize {
    let node_id: TreeStorageId = node_ref.into();
    let node = scene_arena.get(node_id).unwrap().get();
    let node_u: usize = node_id.into();
    let node_renderable = renderables_arena.get(&node_u).unwrap();
    let render_layer = &node.render_layer;
    let node_opacity = render_layer.opacity;
    let mut opacity = 1.0;
    if !offscreen {
        opacity = context_opacity * node_opacity;
    }

    let blend_mode = render_layer.blend_mode;
    let restore_transform = canvas.save();
    if render_layer.size.width <= 0.0 || render_layer.size.height <= 0.0 {
        return restore_transform;
    }

    // Skip painting if nothing the node paints reaches the damage region.
    // Its painted extent is more than its bounds: the drop shadow is drawn
    // outside the shape, as far as the shadow reaches. Culling on the bare
    // bounds skipped a layer whose shadow alone crossed into the region, and
    // whatever was repainted beneath then showed through where the shadow
    // had been — a dock with its shadow wiped along the edge of a partial
    // repaint. The bounds with children cover the shadow reach.
    if let Some(region) = damage_region {
        let painted = render_layer.global_transformed_bounds_with_children;
        let irect: skia_safe::IRect = painted.round_out();
        if !region.intersects_rect(irect) {
            return restore_transform;
        }
    }

    let draw_cache = node_renderable.draw_cache.as_ref();

    let is_blur = blend_mode == crate::prelude::BlendMode::BackgroundBlur;
    // A fading blur layer must apply its opacity ONCE, over the composite of
    // backdrop seed + blur + content. Attenuating each piece separately stacks
    // their alphas in the buffer (≈3·o coverage) while colors only reach ≈1·o,
    // so the region dips towards black mid-fade instead of fading out. Group
    // them under a single save_layer and put the opacity on its restore paint.
    let blur_fade_group = is_blur && opacity > 0.001 && opacity < 1.0;
    let group_restore = canvas.save();
    if blur_fade_group {
        let mut group_paint = skia_safe::Paint::default();
        group_paint.set_alpha_f(opacity);
        // The group covers the layer plus its shadow, in layer space.
        let reach = (render_layer.shadow_radius * 3.0 + render_layer.shadow_spread).max(0.0);
        let group_bounds = skia_safe::Rect::from_xywh(
            render_layer.shadow_offset.x.min(0.0) - reach,
            render_layer.shadow_offset.y.min(0.0) - reach,
            render_layer.size.width + render_layer.shadow_offset.x.abs() + 2.0 * reach,
            render_layer.size.height + render_layer.shadow_offset.y.abs() + 2.0 * reach,
        );
        let mut rec = skia_safe::canvas::SaveLayerRec::default()
            .bounds(&group_bounds)
            .paint(&group_paint);
        // A fresh group is transparent, so the blur save_layer below would read
        // nothing and the layer fades in unfrosted, frost popping in at 1.0.
        // Start the group from what is already on the surface: the group then
        // holds backdrop + blur + content, and compositing it at the group's
        // opacity over that same backdrop is the crossfade wanted. An external
        // backdrop seeds the group itself and does not need the copy.
        //
        // Started from the surface, the group is as opaque as the surface is,
        // so text in it can keep the surface's subpixel layout. Skia drops a
        // layer's text to greyscale unless told it may keep it — right for a
        // transparent group, whose per-channel coverage would fringe once it
        // is blended down. On a surface with no layout the flag changes nothing.
        if external_backdrop.is_none() {
            rec = rec.flags(
                skia_safe::canvas::SaveLayerFlags::INIT_WITH_PREVIOUS
                    | skia_safe::canvas::SaveLayerFlags::PRESERVE_LCD_TEXT,
            );
        }
        canvas.save_layer(&rec);
    }
    // Inside the group everything paints at full strength; without a group the
    // per-piece paints carry the opacity directly.
    let draw_opacity = if blur_fade_group { 1.0 } else { opacity };

    let before_backdrop = canvas.save();

    let bounds_to_origin =
        skia_safe::Rect::from_xywh(0.0, 0.0, render_layer.size.width, render_layer.size.height);

    let mut paint = skia_safe::Paint::default();
    paint.set_alpha_f(draw_opacity);

    // Below ~0.001 the blur is invisible — skip the whole block so effectively
    // faded-out layers (spring animations settle near, not at, zero) neither
    // seed a backdrop nor pay for a blur.
    if is_blur && opacity > 0.001 {
        profiling::scope!("background_blur");
        // An explicit blur region confines the frost to part of the layer;
        // otherwise it covers the layer's whole shape. See
        // `Layer::set_blur_bounds`.
        match render_layer.blur_bounds {
            Some(blur_bounds) => {
                canvas.clip_rrect(blur_bounds, skia_safe::ClipOp::Intersect, Some(true));
            }
            None => render_layer.clip_to_shape(canvas, skia_safe::ClipOp::Intersect, true),
        }
        // Where the layer's own content is opaque, nothing of the backdrop can
        // be seen: it is covered the moment the content is drawn. Seeding,
        // blurring or replaying the kept blur there is work for pixels that
        // are painted over straight away — on a window whose listing covers
        // most of it, most of the frost's cost. See `Layer::set_opaque_region`.
        for opaque in &render_layer.opaque_region {
            canvas.clip_rect(opaque, skia_safe::ClipOp::Difference, false);
        }

        // Cross-buffer vibrancy (render_subtree): when this layer lives in an
        // isolated subtree buffer the pixels behind it are empty, so seed them
        // with the caller-supplied backdrop (composite of the planes below, in
        // global/scene coordinates). DstOver places it *behind* any content this
        // subtree already painted, so the backdrop the blur reads is the true
        // composite: lower planes plus earlier same-subtree content. Confined to
        // the blur clip set above.
        //
        // `scale` is the backdrop's resolution relative to the scene (1.0 = full,
        // 0.1 = a 1/10 image): the layer's global region is sampled at that scale
        // and stretched up to the layer bounds.
        let mut backdrop_preblurred = false;
        if let Some(ExternalBackdrop {
            image,
            scale,
            blurred,
            raw_image,
        }) = external_backdrop
        {
            profiling::scope!("seed external backdrop");
            // A layer that overlaps other same-plane content (popups stacked in
            // one plane) opts into `blur_include_content`: seed the RAW lower-
            // plane composite and fall through to the real blur below, so the
            // blur samples raw-desktop + whatever this pass already painted
            // behind it (the popup underneath). Everything else seeds the
            // pre-blurred image and skips the blur (crisp, rim-free panels).
            let use_raw = render_layer.blur_include_content && raw_image.is_some();
            let (backdrop, blurred) = if use_raw {
                (raw_image.unwrap(), false)
            } else {
                (image, blurred)
            };
            backdrop_preblurred = blurred;
            let gb = render_layer.global_transformed_bounds;
            let src = skia_safe::Rect::from_xywh(
                gb.x() * scale,
                gb.y() * scale,
                gb.width() * scale,
                gb.height() * scale,
            );
            let mut backdrop_paint = skia_safe::Paint::default();
            backdrop_paint.set_blend_mode(skia_safe::BlendMode::DstOver);
            // The seed must honor the layer's effective opacity (via the fade
            // group above, or directly): at full alpha a faded-out layer would
            // leave a permanent opaque backdrop patch in its shape — a "ghost".
            backdrop_paint.set_alpha_f(draw_opacity);
            // Raw seed: blur it here, from a source region OUTSET by the blur's
            // reach, rather than leaving it to the save_layer below.
            //
            // The seed has to precede the save_layer so the blur input is
            // OPAQUE — otherwise the blurred copy of same-pass content inherits
            // that content's alpha and a translucent menu underneath shows
            // through its own blurred copy (the submenu stops looking blurred).
            // But the save_layer can only sample what survives the shape clip,
            // so its output fades at the edges and whatever is beneath shows
            // through there — a raw seed would re-appear sharp exactly at the
            // rim. Pre-blurring the seed from a wider source makes that fade
            // land on correctly blurred desktop instead. The seed is then
            // blurred twice (once here, once by the save_layer); at this sigma
            // the extra pass is not perceptible.
            let (seed_src, seed_dst) = if use_raw {
                let reach = BACKGROUND_BLUR_SIGMA * 3.0;
                let wide = src.with_outset((reach * scale, reach * scale));
                let dst_wide = bounds_to_origin.with_outset((reach, reach));
                // Sampling past the image is undefined with `Fast`, so clamp the
                // source to the image and shrink the destination to match.
                let img_rect = skia_safe::Rect::from_iwh(backdrop.width(), backdrop.height());
                let mut clamped = wide;
                if !clamped.intersect(img_rect) {
                    clamped = wide;
                }
                let sx = dst_wide.width() / wide.width();
                let sy = dst_wide.height() / wide.height();
                let dst = skia_safe::Rect::new(
                    dst_wide.left + (clamped.left - wide.left) * sx,
                    dst_wide.top + (clamped.top - wide.top) * sy,
                    dst_wide.right - (wide.right - clamped.right) * sx,
                    dst_wide.bottom - (wide.bottom - clamped.bottom) * sy,
                );
                if let Some(blur) = backdrop_filter(true) {
                    backdrop_paint.set_image_filter(blur);
                }
                (clamped, dst)
            } else {
                (src, bounds_to_origin)
            };
            canvas.draw_image_rect(
                backdrop,
                Some((&seed_src, skia_safe::canvas::SrcRectConstraint::Fast)),
                seed_dst,
                &backdrop_paint,
            );
        }

        // A pre-blurred external backdrop is seeded as-is: running the blur
        // save_layer over the clipped shape would sample transparent pixels at
        // the shape edge and fade the rim, re-exposing the raw seed. Skip it and
        // rely on the caller's whole-image blur. For a raw backdrop (or an
        // in-scene BackgroundBlur with no external backdrop) do the real blur.
        // The blurred backdrop depends only on what lies beneath the shape, so
        // it is kept between frames: a repaint caused by this layer's own
        // content, or by anything above it, draws the pixels the blur produced
        // last time instead of blurring again. The engine bumps
        // `backdrop_generation` whenever damage lands beneath the shape, which
        // is part of the key. Not inside a fade group or an offscreen cache,
        // whose pixels are not on the surface a snapshot would read. Nor in a
        // mirror's copy: the generation counts damage beneath the layer where
        // it really is, and says nothing of what lies beneath the copy.
        let blur_cache_key = (!backdrop_preblurred
            && !blur_fade_group
            && !offscreen
            && !crate::layers::layer::drawing_a_mirror())
        .then(|| BlurCacheKey::new(canvas, render_layer, external_backdrop))
        .flatten();
        let cached = blur_cache_key
            .as_ref()
            .and_then(|key| blur_cache_get(node_ref, key));
        let mut blurred_live = false;

        if let (Some(image), Some(key)) = (cached.as_ref(), blur_cache_key.as_ref()) {
            profiling::scope!("cached backdrop");
            // Replace, not blend: the cached pixels already hold the seed and
            // the blur composited together.
            //
            // And not under the shape's anti-aliased clip: the kept pixels
            // were snapshotted after the blur was composited under that clip,
            // so along the rim they already hold the edge coverage, blended
            // with what lay beneath. Replaying them under the same clip
            // applies the coverage a second time and the rim comes out
            // different from a fresh blur — a shimmer wherever buffers
            // holding one and the other alternate. Everywhere in the kept
            // rect outside the shape they hold what lies beneath, which has
            // not changed while the generation holds, so the whole rect is
            // replayed as it was kept. Only the opaque region stays out, as
            // it was left out of the blur.
            canvas.restore_to_count(before_backdrop);
            let restore = canvas.save();
            for opaque in &render_layer.opaque_region {
                canvas.clip_rect(opaque, skia_safe::ClipOp::Difference, false);
            }
            canvas.reset_matrix();
            let mut cached_paint = skia_safe::Paint::default();
            cached_paint.set_blend_mode(skia_safe::BlendMode::Src);
            canvas.draw_image(
                image,
                (key.device_rect.left, key.device_rect.top),
                Some(&cached_paint),
            );
            canvas.restore_to_count(restore);
        } else if !backdrop_preblurred {
            // The blur reads the canvas as far as its reach past the layer's
            // bounds, and out there this buffer is transparent wherever nothing
            // was painted (an isolated plane holds only its own subtree). A
            // kernel that samples transparency thins the blurred layer's alpha,
            // and the sharp content underneath shows through by that much —
            // most visibly as a crisp edge wherever a same-pass surface ends
            // under the blur (a window's edge through a titlebar). Confine the
            // input to the layer's own bounds and mirror it past them, so the
            // kernel only ever sees pixels that were seeded or painted.
            if let Some(blur) = backdrop_filter_within(&bounds_to_origin, true) {
                profiling::scope!("apply backdrop");
                let mut save_layer_rec = skia_safe::canvas::SaveLayerRec::default();
                save_layer_rec = save_layer_rec.bounds(&bounds_to_origin).paint(&paint);
                save_layer_rec = save_layer_rec.backdrop(&blur);
                set_backdrop_scale(&mut save_layer_rec, BACKGROUND_BLUR_SAVE_SCALE);
                canvas.save_layer(&save_layer_rec);
                blurred_live = true;
            }
        }

        // Drop the shape clip (and any blur save_layer) before the layer paints
        // its own content: the drop shadow is drawn OUTSIDE the shape, so a
        // leaked clip erases it entirely. Pre-blurred seeds took an early-out
        // above and used to leave the clip active — no shadow on popups/panels
        // rendered through a plane's external backdrop.
        canvas.restore_to_count(before_backdrop);

        // Keep what the blur just produced, but only from a repaint that
        // covered the whole shape: anywhere a partial repaint did not reach,
        // the surface still holds last frame's pixels — this layer's own
        // content among them — and a snapshot of those would be wrong.
        if let (true, Some(key)) = (blurred_live, blur_cache_key) {
            let global: skia_safe::IRect = render_layer.global_transformed_bounds.round_out();
            let whole_repaint = damage_region.map_or(true, |region| region.contains(&global))
                && canvas
                    .device_clip_bounds()
                    .map_or(false, |clip| clip.contains(&key.device_rect));
            if whole_repaint {
                blur_cache_store(canvas, node_ref, key);
            }
        }
    }
    if node.is_picture_cached() && draw_cache.is_some() {
        let draw_cache = draw_cache.unwrap();
        // A picture is faded as a group, which costs an offscreen layer, so
        // only when there is a fade at all. The group is ours rather than the
        // one Skia makes for a picture drawn with a paint, which always drops
        // text to greyscale: see `save_fade`.
        if draw_opacity != 1.0 {
            let fade = canvas.save();
            crate::drawing::layer::save_fade(
                canvas,
                Some(&draw_cache.picture().cull_rect()),
                draw_opacity,
            );
            draw_cache.draw(canvas, None);
            canvas.restore_to_count(fade);
        } else {
            draw_cache.draw(canvas, None);
        }
    } else {
        draw_layer(canvas, &render_layer, draw_opacity, node_renderable);
    }
    // Applies the fade group's single opacity multiply (no-op otherwise).
    canvas.restore_to_count(group_restore);

    restore_transform
}
/// One rendered subtree buffer, ready to be handed to an external compositor
/// (e.g. uploaded to a KMS/DRM plane).
///
/// `image` holds ONLY this subtree's own painted content plus the blurred
/// backdrop baked inside any `BackgroundBlur` shapes — the planes below it are
/// not present outside those shapes, so the compositor still owns stacking.
#[derive(Clone)]
pub struct SubtreeBuffer {
    /// The subtree root this buffer was produced from.
    pub root: NodeRef,
    /// The rendered image (snapshot of the per-subtree surface).
    pub image: skia_safe::Image,
    /// Global top-left where the compositor should place `image`.
    pub origin: skia_safe::Point,
    /// Pixel size of `image`.
    pub size: skia_safe::ISize,
    /// `true` if this buffer was returned unchanged from the cache (the subtree
    /// and the supplied backdrop were identical to the previous call), so the
    /// caller can skip re-uploading it to its plane.
    pub from_cache: bool,
}

/// Edge margin applied to each subtree buffer so blur kernels and clipped
/// children near the bounds aren't cut off. Shared with `create_surface_for_node`
/// so the offscreen-cache and subtree-buffer surfaces grow by the same amount.
pub(crate) const SUBTREE_SAFE_MARGIN: f32 = 1.2;

/// Allocate a drawing surface, GPU-backed when a context is given, else raster.
fn alloc_subtree_surface(
    width: i32,
    height: i32,
    context: Option<&mut skia_safe::gpu::DirectContext>,
) -> Option<Surface> {
    match context {
        Some(ctx) => {
            let image_info = skia_safe::ImageInfo::new(
                (width, height),
                skia_safe::ColorType::RGBA8888,
                skia_safe::AlphaType::Premul,
                None,
            );
            skia_safe::gpu::surfaces::render_target(
                ctx,
                skia_safe::gpu::Budgeted::No,
                &image_info,
                None,
                skia_safe::gpu::SurfaceOrigin::TopLeft,
                None,
                false,
                false,
            )
        }
        None => skia_safe::surfaces::raster_n32_premul((width, height)),
    }
}

/// A cached subtree buffer plus the inputs it was rendered from, so a later
/// call can decide whether anything changed.
struct CachedSubtree {
    /// Sum of `frame_number` over the subtree — changes whenever any node in the
    /// subtree is repainted, added, or removed.
    dirty: usize,
    /// `unique_id()` of the backdrop image it was baked against (0 if none).
    backdrop_id: u32,
    /// Reused render surface (kept so the allocation survives across frames).
    surface: Surface,
    image: skia_safe::Image,
    origin: skia_safe::Point,
    size: skia_safe::ISize,
}

thread_local! {
    /// Per-subtree buffer cache. Skia surfaces/images are not `Send`, so this is
    /// thread-local — render each subtree on the same (render) thread.
    static SUBTREE_BUFFER_CACHE: std::cell::RefCell<HashMap<NodeRef, CachedSubtree>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Drop the cached subtree buffer for `root`, freeing its render surface and
/// image snapshot. Call this when a plane is retired (e.g. its window closed) so
/// its buffer doesn't linger in the cache for the lifetime of the process — the
/// cache is only ever populated on render and is not otherwise evicted. Returns
/// `true` if an entry was present. Must run on the render thread (same thread
/// that called `render_subtree_to_buffer`).
pub fn forget_subtree_buffer(root: NodeRef) -> bool {
    SUBTREE_BUFFER_CACHE.with(|c| c.borrow_mut().remove(&root).is_some())
}

/// Drop every cached subtree buffer, freeing all retained render surfaces and
/// image snapshots. Useful on teardown or when the whole plane set is rebuilt.
/// Must run on the render thread.
pub fn clear_subtree_buffer_cache() {
    SUBTREE_BUFFER_CACHE.with(|c| c.borrow_mut().clear());
}

/// Sum of `frame_number` across the subtree rooted at `node_id`. A node's frame
/// is bumped on any repaint, so the sum is a cheap monotonic dirty signal for
/// the whole subtree (unlike the root's own frame, which a deep descendant
/// change does not touch unless the root is `image_cache`d).
///
/// This is a heuristic: in principle two distinct subtree states could sum to
/// the same value and yield a false cache hit, but it requires `usize` wrap or an
/// exact cross-node cancellation between two polls, so the probability is
/// negligible and the cheap `O(nodes)` sum is preferred over hashing every node.
fn subtree_dirty_signature(node_id: NodeId, arena: &Arena<SceneNode>) -> usize {
    let mut sum: usize = 0;
    if let Some(node) = arena.get(node_id) {
        if node.is_removed() {
            return 0;
        }
        sum = sum.wrapping_add(node.get().frame_number());
        for child in node_id.children(arena) {
            sum = sum.wrapping_add(subtree_dirty_signature(child, arena));
        }
    }
    sum
}

/// Render a single subtree `root` into its own buffer, for an external
/// compositor (e.g. a KMS/DRM plane). Re-renders only when the subtree's content
/// or the supplied `backdrop` changed since the last call for this root;
/// otherwise returns the cached buffer (`SubtreeBuffer::from_cache == true`).
///
/// `backdrop` is the composite of the planes BELOW this one, in scene/global
/// coordinates (the caller owns plane order and compositing — typically the
/// stack of lower KMS framebuffers). It is used to bake any `BackgroundBlur`
/// layers in the subtree: the blur samples this image so vibrancy reflects the
/// real content behind the plane even though planes are rendered independently.
/// Pass `None` for the bottom plane or a subtree with no blur.
///
/// Pass a GPU `context` for GPU-backed surfaces, or `None` for raster surfaces.
///
/// Note: if `root` is itself `image_cache(true)`, cross-buffer blur is not
/// applied to its descendants (the offscreen cache has its own coordinate
/// space); render such subtrees without `image_cache` to get vibrancy.
pub fn render_subtree_to_buffer(
    scene: std::sync::Arc<Scene>,
    root: NodeRef,
    backdrop: Option<&skia_safe::Image>,
    context: Option<&mut skia_safe::gpu::DirectContext>,
) -> Option<SubtreeBuffer> {
    let nodes_arc = scene.nodes.data();
    let renderables_arc = scene.renderables.data();
    let scene_arena = crate::engine::storage::read_shared(&nodes_arc);
    let renderables_arena = crate::engine::storage::read_shared(&renderables_arc);

    let node_id: TreeStorageId = root.into();
    let node = scene_arena.get(node_id)?;
    if node.is_removed() || node.get().hidden() {
        // A removed/hidden root produces no buffer; drop any cached surface for it
        // so a retired plane (e.g. a closed window) reclaims its memory instead of
        // leaking, and a reused index slot can't inherit a stale entry.
        forget_subtree_buffer(root);
        return None;
    }
    let scene_node = node.get();
    let render_layer = &scene_node.render_layer;

    // Buffer geometry in global space.
    let gbounds = render_layer.global_transformed_bounds_with_children;
    let origin = skia_safe::Point::new(gbounds.x(), gbounds.y());
    let width = (gbounds.width() * SUBTREE_SAFE_MARGIN).ceil() as i32;
    let height = (gbounds.height() * SUBTREE_SAFE_MARGIN).ceil() as i32;
    if width <= 0 || height <= 0 {
        return None;
    }

    let dirty = subtree_dirty_signature(node_id.into(), &scene_arena);
    // The backdrop only affects the output if the subtree actually contains a
    // BackgroundBlur layer: either the root itself, or a descendant (whose region
    // bubbles into `backdrop_blur_region`). For non-blur subtrees the backdrop is
    // unused, so keep it out of the cache key — a plane that ignores the backdrop
    // must not be invalidated when it changes.
    let has_blur = render_layer.blend_mode == crate::prelude::BlendMode::BackgroundBlur
        || render_layer.backdrop_blur_region.is_some();
    let backdrop = if has_blur { backdrop } else { None };
    let backdrop_id = backdrop.map(|b| b.unique_id()).unwrap_or(0);

    // The backdrop may be supplied at a reduced resolution (e.g. 1/10 the scene
    // size) to keep it cheap to build and upload — the result is blurred anyway.
    // Infer its scale from `width / scene_width` so the blur samples the right
    // region: a backdrop covering the whole scene at scale `s` has dimensions
    // `scene_size * s`. (Pass a full-size backdrop for scale 1.0.) The contract
    // is a *uniformly* scaled copy of the *whole* scene; a partial or
    // non-uniformly scaled backdrop would sample the wrong region, so we assert
    // the inferred x/y scales agree (debug builds) rather than fail silently.
    let scaled_backdrop = backdrop.map(|b| {
        let scene_size = *scene.size.read().unwrap_or_else(|e| e.into_inner());
        let scale = if scene_size.x > 0.0 {
            b.width() as f32 / scene_size.x
        } else {
            1.0
        };
        debug_assert!(
            scene_size.y <= 0.0
                || (b.height() as f32 / scene_size.y - scale).abs() <= scale.max(1.0) * 0.05,
            "render_subtree backdrop must be a uniformly scaled copy of the whole scene \
             ({}x{}): got {}x{} (x-scale {:.3}, y-scale {:.3})",
            scene_size.x,
            scene_size.y,
            b.width(),
            b.height(),
            scale,
            b.height() as f32 / scene_size.y,
        );
        // render_subtree callers pass a raw (unblurred) backdrop; the consumer
        // applies its own blur. Pre-blurred backdrops go through render_node_tree.
        ExternalBackdrop {
            image: b,
            scale,
            blurred: false,
            raw_image: None,
        }
    });

    // Cache hit: same content, same backdrop, same buffer size -> reuse.
    let cached = SUBTREE_BUFFER_CACHE.with(|c| {
        let cache = c.borrow();
        cache.get(&root).and_then(|e| {
            // `origin` is part of the key: the buffer is rendered translated by
            // -origin, so the same content at a different origin is a different
            // image (and the plane placement the caller reads comes from here).
            // Since a pure move no longer bumps `frame_number`, `dirty` alone
            // would report a hit and hand back the buffer at its OLD origin.
            (e.dirty == dirty
                && e.backdrop_id == backdrop_id
                && e.origin == origin
                && e.size.width == width
                && e.size.height == height)
                .then(|| SubtreeBuffer {
                    root,
                    image: e.image.clone(),
                    origin: e.origin,
                    size: e.size,
                    from_cache: true,
                })
        })
    });
    if let Some(hit) = cached {
        return Some(hit);
    }

    // Cache miss: render the subtree into a (reused if possible) surface.
    let mut context = context;
    let mut surface = SUBTREE_BUFFER_CACHE
        .with(|c| {
            c.borrow_mut().remove(&root).and_then(|e| {
                (e.size.width == width && e.size.height == height).then_some(e.surface)
            })
        })
        .or_else(|| alloc_subtree_surface(width, height, context.as_deref_mut()))?;

    {
        let canvas = surface.canvas();
        canvas.clear(skia_safe::Color::TRANSPARENT);
        let restore_point = canvas.save();
        // buffer-local := global − origin; apply the root's *global* transform so
        // the subtree (and its blur regions) land in global coordinates shifted
        // into the buffer, aligning with the global-space backdrop.
        canvas.translate((-origin.x, -origin.y));
        canvas.concat(&render_layer.transform.to_m33());
        render_node_tree(
            root,
            &scene_arena,
            &renderables_arena,
            canvas,
            1.0,
            None,
            None,
            scaled_backdrop,
        );
        canvas.restore_to_count(restore_point);
    }

    let image = surface.image_snapshot();
    let size = skia_safe::ISize::new(width, height);

    SUBTREE_BUFFER_CACHE.with(|c| {
        c.borrow_mut().insert(
            root,
            CachedSubtree {
                dirty,
                backdrop_id,
                surface,
                image: image.clone(),
                origin,
                size,
            },
        );
    });

    Some(SubtreeBuffer {
        root,
        image,
        origin,
        size,
        from_cache: false,
    })
}

/// Print the node tree to the console
pub fn print_scene(scene: std::sync::Arc<Scene>, root_id: NodeRef) {
    scene.with_arena(|arena| {
        if let Some(_root) = arena.get(root_id.into()) {
            debug_node_tree(root_id, &arena, 1.0, 0);
        }
    });
}

fn debug_node_tree(
    node_ref: NodeRef,
    arena: &Arena<SceneNode>,
    context_opacity: f32,
    level: usize,
) {
    let node_id: TreeStorageId = node_ref.into();
    let scene_node = arena.get(node_id).unwrap().get();
    if scene_node.hidden() {
        return;
    }
    debug_node(node_ref, arena, context_opacity, level);

    let render_layer = &scene_node.render_layer;
    let context_opacity = render_layer.opacity * context_opacity;
    node_id.children(arena).for_each(|child_id| {
        if !child_id.is_removed(arena) {
            let child_ref = NodeRef(child_id);
            debug_node_tree(child_ref, arena, context_opacity, level + 1);
        }
    });
}

pub fn debug_node(node_id: NodeRef, arena: &Arena<SceneNode>, context_opacity: f32, level: usize) {
    let node_id: TreeStorageId = node_id.into();
    let node = arena.get(node_id).unwrap().get();
    let render_layer = &node.render_layer;

    let bounds =
        skia_safe::Rect::from_xywh(0.0, 0.0, render_layer.size.width, render_layer.size.height);

    println!(
        "{}Layer({}) key: {:?} position: {:?} size: {:?} opacity: {:?}",
        "* ".repeat(level),
        node_id,
        render_layer.key,
        (
            render_layer.global_transformed_bounds.x(),
            render_layer.global_transformed_bounds.y()
        ),
        (
            render_layer.global_transformed_bounds.width(),
            render_layer.global_transformed_bounds.height()
        ),
        render_layer.opacity,
    );
}
