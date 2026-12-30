//! A picture of a subtree — an image cache, a mirror — holds it in the
//! subtree's own space. Moving something above the subtree carries it along
//! unchanged, so the picture must not be drawn again. Moving something inside
//! it changes the picture.

use layers::prelude::*;
use layers::skia::Contains;
use layers::types::{Color, Point, Size};
use std::sync::Arc;

fn layer(engine: &Engine, parent: Option<&Layer>, size: f32) -> Layer {
    let layer = engine.new_layer();
    layer.set_layout_style(layers::taffy::Style {
        position: layers::taffy::Position::Absolute,
        ..Default::default()
    });
    layer.set_size(Size::points(size, size), None);
    match parent {
        Some(parent) => engine.append_layer(&layer, parent.id).unwrap(),
        None => engine.add_layer(&layer).unwrap(),
    }
    layer
}

struct Scene {
    engine: Arc<Engine>,
    strip: Layer,
    cached: Layer,
    inner: Layer,
    drawn: Layer,
    mirror: Layer,
    unrelated: Layer,
}

/// root → strip → cached (image cache) → inner → drawn, and a mirror of
/// `cached` elsewhere.
fn scene() -> Scene {
    let engine = Engine::create(1000.0, 1000.0);
    let root = layer(&engine, None, 1000.0);
    let strip = layer(&engine, Some(&root), 400.0);
    let cached = layer(&engine, Some(&strip), 200.0);
    cached.set_image_cached(true);
    let inner = layer(&engine, Some(&cached), 100.0);
    let drawn = layer(&engine, Some(&inner), 50.0);
    drawn.set_background_color(Color::new_rgba(1.0, 0.0, 0.0, 1.0), None);
    let mirror = layer(&engine, Some(&root), 200.0);
    mirror.set_draw_content(cached.as_content());
    cached.add_follower_node(&mirror);
    let unrelated = layer(&engine, Some(&root), 10.0);
    // Building the scene leaves the mirror marked, and an update without a
    // change does not look at it.
    for x in [1.0, 0.0] {
        engine.update(0.016);
        strip.set_position(Point { x, y: 0.0 }, None);
        engine.update(0.016);
    }
    engine.clear_damage();
    Scene {
        engine,
        strip,
        cached,
        inner,
        drawn,
        mirror,
        unrelated,
    }
}

impl Scene {
    fn frame(&self, layer: &Layer) -> usize {
        self.engine
            .scene()
            .with_arena(|arena| arena.get(layer.id.0).unwrap().get().frame_number())
    }

    /// Repaints of the cache and of the mirror while `change` runs.
    fn repaints(&self, change: impl Fn(f32)) -> (usize, usize) {
        let before = (self.frame(&self.cached), self.frame(&self.mirror));
        for step in 1..=4 {
            change(step as f32 * 10.0);
            self.engine.update(0.016);
            self.engine.update(0.016);
        }
        // A mirror is marked after its own turn in an update, so it draws the
        // last change in the next one that has anything to do.
        self.unrelated.set_opacity(0.5, None);
        self.engine.update(0.016);
        (
            self.frame(&self.cached) - before.0,
            self.frame(&self.mirror) - before.1,
        )
    }
}

#[test]
fn moving_an_ancestor_keeps_the_picture_and_damages_the_screen() {
    let scene = scene();
    let repaints = scene.repaints(|y| {
        scene.strip.set_position(Point { x: 0.0, y }, None);
    });
    assert_eq!(repaints, (0, 0));
    let damage = scene.engine.damage();
    assert!(
        damage.contains(layers::skia::Rect::from_xywh(0.0, 0.0, 50.0, 90.0)),
        "the drawn layer went from y 0 to 40: {damage:?}"
    );
}

#[test]
fn moving_the_cached_layer_itself_keeps_its_picture() {
    let scene = scene();
    let repaints = scene.repaints(|y| {
        scene.cached.set_position(Point { x: 0.0, y }, None);
    });
    assert_eq!(repaints, (0, 0));
}

#[test]
fn moving_a_layer_inside_draws_the_picture_again() {
    let scene = scene();
    for layer in [&scene.inner, &scene.drawn] {
        let (cache, mirror) = scene.repaints(|y| {
            layer.set_position(Point { x: 0.0, y }, None);
        });
        assert!((cache, mirror) == (4, 4), "{cache} and {mirror} of 4 moves");
    }
}

#[test]
fn a_move_inside_counts_while_an_ancestor_moves_too() {
    let scene = scene();
    let (cache, mirror) = scene.repaints(|y| {
        scene.strip.set_position(Point { x: y, y: 0.0 }, None);
        scene.inner.set_position(Point { x: 0.0, y }, None);
    });
    assert!((cache, mirror) == (4, 4), "{cache} and {mirror} of 4 moves");
}

#[test]
fn a_new_colour_inside_draws_the_picture_again() {
    let scene = scene();
    let (cache, mirror) = scene.repaints(|v| {
        scene
            .drawn
            .set_background_color(Color::new_rgba(v / 40.0, 0.0, 1.0, 1.0), None);
    });
    assert!(
        (cache, mirror) == (4, 4),
        "{cache} and {mirror} of 4 changes"
    );
}

/// Skipping the repaint must not skip the layout: a neighbour pushed along by
/// a flex row follows on the same update.
#[test]
fn a_neighbour_in_a_row_keeps_up_with_a_shrinking_layer() {
    let engine = Engine::create(1000.0, 1000.0);
    let row = engine.new_layer();
    row.set_layout_style(layers::taffy::Style {
        display: layers::taffy::Display::Flex,
        ..Default::default()
    });
    row.set_size(Size::points(1000.0, 100.0), None);
    engine.add_layer(&row).unwrap();
    let item = |size: f32| {
        let item = engine.new_layer();
        item.set_size(Size::points(size, size), None);
        engine.append_layer(&item, row.id).unwrap();
        item
    };
    let (first, second) = (item(100.0), item(100.0));
    // Drawn two levels down, as in Otto's workspace strip.
    let inner = layer(&engine, Some(&second), 50.0);
    let drawn = layer(&engine, Some(&inner), 50.0);
    drawn.set_background_color(Color::new_rgba(1.0, 0.0, 0.0, 1.0), None);
    for _ in 0..5 {
        engine.update(0.016);
    }

    first.set_size(Size::points(0.0, 100.0), Transition::linear(0.5));
    for _ in 0..40 {
        engine.update(0.016);
        let edge = first.render_bounds_transformed().right;
        let neighbour = drawn.render_bounds_transformed().left;
        assert!((neighbour - edge).abs() < 0.01, "{neighbour} after {edge}");
    }
}
