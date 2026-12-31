//! `Layer::set_content_cached(false)`: the content closure draws into the
//! target itself, every frame, instead of into a recording that is replayed.
//! That is what gives a mirror's image-cached descendants a surface to use
//! their images on.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use layers::{
    drawing::{clear_blur_cache, render_node_tree},
    prelude::*,
    skia, taffy,
    types::{BlendMode, Color, Size},
};

const S: i32 = 600;

fn layer(engine: &Engine, parent: Option<&Layer>, x: f32, size: f32) -> Layer {
    let layer = engine.new_layer();
    layer.set_layout_style(taffy::Style {
        position: taffy::Position::Absolute,
        ..Default::default()
    });
    layer.set_position((x, 0.0), None);
    layer.set_size(Size::points(size, size), None);
    match parent {
        Some(parent) => engine.append_layer(&layer, parent.id).unwrap(),
        None => engine.add_layer(&layer).unwrap(),
    }
    layer
}

fn render(engine: &Engine, from: &Layer) -> skia::Surface {
    let mut surface = skia::surfaces::raster_n32_premul((S, S)).unwrap();
    let scene = engine.scene();
    scene.with_arena(|arena| {
        scene.with_renderable_arena(|renderables| {
            render_node_tree(
                from.id,
                arena,
                renderables,
                surface.canvas(),
                1.0,
                None,
                None,
                None,
            );
        });
    });
    surface
}

fn pixel(surface: &mut skia::Surface, x: i32, y: i32) -> [u8; 4] {
    let info = skia::ImageInfo::new(
        (1, 1),
        skia::ColorType::RGBA8888,
        skia::AlphaType::Premul,
        None,
    );
    let mut px = [0u8; 4];
    assert!(surface.read_pixels(&info, &mut px, 4, (x, y)));
    px
}

/// Closure calls and whether the last had a surface, over two frames.
fn draws(content_cached: bool) -> (usize, bool) {
    let engine = Engine::create(S as f32, S as f32);
    let live = layer(&engine, None, 0.0, 100.0);
    live.set_picture_cached(false);
    live.set_content_cached(content_cached);
    let calls = Arc::new(AtomicUsize::new(0));
    let surface = Arc::new(AtomicBool::new(false));
    let (c, s) = (calls.clone(), surface.clone());
    live.set_draw_content(move |canvas: &skia::Canvas, w: f32, h: f32| {
        c.fetch_add(1, Ordering::SeqCst);
        // SAFETY: only asked whether it is there.
        s.store(unsafe { canvas.surface() }.is_some(), Ordering::SeqCst);
        canvas.draw_rect(skia::Rect::from_wh(w, h), &skia::Paint::default());
        skia::Rect::from_wh(w, h)
    });
    engine.update(0.016);
    let before = calls.load(Ordering::SeqCst);
    render(&engine, &live);
    render(&engine, &live);
    (
        calls.load(Ordering::SeqCst) - before,
        surface.load(Ordering::SeqCst),
    )
}

#[test]
fn live_content_draws_into_the_target_every_frame() {
    assert_eq!(draws(true), (0, false), "recorded: replayed, not called");
    assert_eq!(draws(false), (2, true), "live: called with the target");
}

/// The frosted leader never moves and nothing changes beneath it, so its
/// generation holds; what changes lies beneath the mirror alone, further from
/// the leader than a blur reaches. Only the mirror's side is drawn, as in an
/// overview: a kept blur is one per layer, and drawing both would replace it
/// each time.
#[test]
fn a_live_mirror_blurs_what_is_beneath_it_now() {
    clear_blur_cache();
    let engine = Engine::create(S as f32, S as f32);
    let root = layer(&engine, None, 0.0, S as f32);
    let overview = layer(&engine, Some(&root), 0.0, S as f32);
    let beneath = layer(&engine, Some(&overview), 450.0, 150.0);
    beneath.set_background_color(Color::new_rgba(1.0, 0.0, 0.0, 1.0), None);
    let frosted = layer(&engine, Some(&root), 0.0, 80.0);
    frosted.set_background_color(Color::new_rgba(1.0, 1.0, 1.0, 0.1), None);
    frosted.set_blend_mode(BlendMode::BackgroundBlur);
    let mirror = layer(&engine, Some(&overview), 480.0, 80.0);
    mirror.set_draw_content(frosted.as_content());
    mirror.set_picture_cached(false);
    mirror.set_content_cached(false);
    frosted.add_follower_node(&mirror);
    engine.update(0.016);
    engine.update(0.016);

    let red = pixel(&mut render(&engine, &overview), 520, 40);
    assert!(red[0] > red[2], "red beneath the mirror: {red:?}");
    beneath.set_background_color(Color::new_rgba(0.0, 0.0, 1.0, 1.0), None);
    engine.update(0.016);
    let blue = pixel(&mut render(&engine, &overview), 520, 40);
    assert!(blue[2] > blue[0], "blue beneath the mirror: {blue:?}");
    clear_blur_cache();
}
