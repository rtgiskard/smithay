use std::cell::Cell;

use super::*;
use crate::backend::renderer::{
    test::{DummyError, DummyFrame, DummyFramebuffer, DummyRenderer},
    utils::OpaqueRegions,
};

// A single row makes the pixels passed to draw directly comparable to the scene.
pub(crate) struct Layer {
    id: Id,
    geometry: Rectangle<i32, Physical>,
    effect: bool,
    opaque: bool,
    commit: CommitCounter,
    drawn: Cell<i32>,
    captures: Cell<usize>,
}

impl Layer {
    pub(crate) fn new(x: i32, width: i32, effect: bool) -> Self {
        Self {
            id: Id::new(),
            geometry: Rectangle::new((x, 0).into(), (width, 1).into()),
            effect,
            opaque: false,
            commit: CommitCounter::default(),
            drawn: Cell::default(),
            captures: Cell::default(),
        }
    }

    pub(crate) fn opaque_effect(x: i32, width: i32) -> Self {
        let mut effect = Self::new(x, width, true);
        effect.opaque = true;
        effect
    }
}

impl Element for Layer {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn geometry(&self, _: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size((self.geometry.size.w as f64, 1.).into())
    }

    fn is_framebuffer_effect(&self) -> bool {
        self.effect
    }

    fn opaque_regions(&self, _: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.effect && !self.opaque {
            OpaqueRegions::default()
        } else {
            OpaqueRegions::from_slice(&[Rectangle::from_size(self.geometry.size)])
        }
    }
}

impl RenderElement<DummyRenderer> for Layer {
    fn capture_framebuffer(
        &self,
        _: &mut DummyFrame,
        _: Rectangle<f64, BufferCoords>,
        _: Rectangle<i32, Physical>,
        _: &UserDataMap,
    ) -> Result<(), DummyError> {
        self.captures.set(self.captures.get() + 1);
        Ok(())
    }

    fn draw(
        &self,
        _: &mut DummyFrame,
        _: Rectangle<f64, BufferCoords>,
        _: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _: &[Rectangle<i32, Physical>],
        _: Option<&UserDataMap>,
    ) -> Result<(), DummyError> {
        self.drawn.set(damage.iter().map(|r| r.size.w).sum());
        Ok(())
    }
}

fn render_row(tracker: &mut OutputDamageTracker, layers: &[Layer]) {
    tracker
        .render_output(
            &mut DummyRenderer,
            &mut DummyFramebuffer,
            1,
            layers,
            Color32F::BLACK,
        )
        .unwrap();
}

#[test]
fn opaque_effect_keeps_sampling_its_backdrop() {
    let mut tracker = OutputDamageTracker::new((24, 1), 1., Transform::Normal);
    let mut layers = [
        Layer::new(0, 12, true),
        Layer::opaque_effect(2, 8),
        Layer::new(2, 8, false),
    ];
    render_row(&mut tracker, &layers);
    assert_eq!(layers[2].drawn.get(), 8);
    layers[2].drawn.set(0);
    layers[2].commit.increment();
    render_row(&mut tracker, &layers);
    assert_eq!(layers[2].drawn.get(), 8);
    assert_eq!(layers[1].captures.get(), 2);
    assert_eq!(layers[0].captures.get(), 2);
}

#[test]
fn render_with_states_uses_current_capture_request() {
    let mut tracker = OutputDamageTracker::new((24, 1), 1., Transform::Normal);
    let mut layers = [Layer::new(2, 8, true), Layer::new(0, 24, false)];
    render_row(&mut tracker, &layers);

    let (_, states) = tracker.damage_output(1, &layers).unwrap();
    layers[1].commit.increment();
    tracker
        .render_output_with_states(
            &mut DummyRenderer,
            &mut DummyFramebuffer,
            1,
            &layers,
            Color32F::BLACK,
            states,
        )
        .unwrap();
    assert_eq!(layers[0].captures.get(), 2);
}

#[test]
fn render_with_states_reacts_to_clear_color_change() {
    let mut tracker = OutputDamageTracker::new((24, 1), 1., Transform::Normal);
    let layers = [Layer::new(0, 24, true)];
    render_row(&mut tracker, &layers);

    let (_, states) = tracker.damage_output(1, &layers).unwrap();
    let result = tracker
        .render_output_with_states(
            &mut DummyRenderer,
            &mut DummyFramebuffer,
            1,
            &layers,
            Color32F::TRANSPARENT,
            states,
        )
        .unwrap();
    assert!(result.states.states[layers[0].id()].needs_capture);
    assert_eq!(layers[0].captures.get(), 2);
}

#[test]
fn age_reuses_previous_damage() {
    let mut tracker = OutputDamageTracker::new((24, 1), 1., Transform::Normal);
    let mut layers = [Layer::new(0, 2, false)];
    render_row(&mut tracker, &layers);
    layers[0].geometry.loc.x = 2;
    render_row(&mut tracker, &layers);

    // The unchanged frame still carries the damage from the previous frame when
    // the buffer age says that two frames need to be preserved.
    let (damage, _) = tracker.damage_output(2, &layers).unwrap();
    let damage = damage.unwrap();
    assert!(damage.iter().any(|r| r.contains((0, 0))));
    assert!(damage.iter().any(|r| r.contains((3, 0))));
    assert!(!damage.iter().any(|r| r.contains((23, 0))));
}

#[test]
fn nested_effects_sample_occluded_inputs_but_not_through_opaque_backdrops() {
    let mut tracker = OutputDamageTracker::new((24, 1), 1., Transform::Normal);
    let layers = [
        Layer::new(4, 16, false), // foreground
        Layer::new(2, 6, true),   // visible at 2..4, samples the next effect at 6..8
        Layer::new(6, 6, true),   // completely occluded, extends the sample to 12
        Layer::new(10, 2, false),
        Layer::new(10, 2, false), // behind the opaque input
        Layer::new(14, 2, false), // outside both effects
        Layer::new(0, 24, false),
    ];
    let mut render = |layers: &[Layer]| {
        tracker
            .render_output(
                &mut DummyRenderer,
                &mut DummyFramebuffer,
                1,
                layers,
                Color32F::BLACK,
            )
            .unwrap()
            .states
    };
    let states = render(&layers);
    assert_eq!(states.states[layers[1].id()].visible_area, 2);
    assert_eq!(states.states[layers[3].id()].visible_area, 0);
    assert_eq!(layers[3].drawn.get(), 2);
    assert_eq!(layers[6].drawn.get(), 14); // 0..10 and 20..24
    assert!(!states.element_was_presented(layers[4].id().clone()));
    assert!(!states.element_was_presented(layers[5].id().clone()));
}
