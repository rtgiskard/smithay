//! Helper for effective output damage tracking
//!
//! # Why use this implementation
//!
//! The [`OutputDamageTracker`] in combination with the [`RenderElement`] trait
//! can help you to reduce resource consumption by tracking what elements have
//! been damaged and only redraw the damaged parts on an output.
//!
//! It does so by keeping track of the last used [`CommitCounter`] for all provided
//! [`RenderElement`]s and queries the element for new damage on each call to [`render_output`](OutputDamageTracker::render_output) or [`damage_output`](OutputDamageTracker::damage_output).
//!
//! Additionally the damage tracker will automatically generate damage in the following situations:
//! - Current geometry for elements entering the output
//! - Current and last known geometry for moved elements (includes z-index changes)
//! - Last known geometry for elements no longer present
//!
//! Fully occluded elements are skipped unless a framebuffer effect needs their pixels.
//! The actual action taken by the damage tracker can be inspected from the returned [`RenderElementStates`].
//!
//! You can initialize it with a static output by using [`OutputDamageTracker::new`] or
//! allow it to track a specific [`Output`] with [`OutputDamageTracker::from_output`].
//!
//! See the [`renderer::element`](crate::backend::renderer::element) module for more information
//! about how to use [`RenderElement`].
//!
//! # How to use it
//!
//! ```no_run
//! # use smithay::{
//! #     backend::renderer::{Color32F, DebugFlags, Frame, ImportMem, Renderer, Texture, TextureFilter, sync::SyncPoint, test::{DummyRenderer, DummyFramebuffer}},
//! #     utils::{Buffer, Physical, Rectangle, Size},
//! # };
//! use smithay::{
//!     backend::{
//!         allocator::Fourcc,
//!         renderer::{
//!             damage::OutputDamageTracker,
//!             element::{
//!                 Kind,
//!                 memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
//!             }
//!         },
//!     },
//!     utils::{Point, Transform},
//! };
//! use std::time::{Duration, Instant};
//!
//! const WIDTH: i32 = 10;
//! const HEIGHT: i32 = 10;
//! # let mut renderer = DummyRenderer::default();
//! # let mut framebuffer = DummyFramebuffer;
//! # let buffer_age = 0;
//!
//! // Initialize a new damage tracker for a static output
//! let mut damage_tracker = OutputDamageTracker::new((800, 600), 1.0, Transform::Normal);
//!
//! // Initialize a buffer to render
//! let mut memory_buffer = MemoryRenderBuffer::new(Fourcc::Argb8888, (WIDTH, HEIGHT), 1, Transform::Normal, None);
//!
//! let mut last_update = Instant::now();
//!
//! loop {
//!     let now = Instant::now();
//!     if now.duration_since(last_update) >= Duration::from_secs(3) {
//!         let mut render_context = memory_buffer.render();
//!
//!         render_context.draw(|_buffer| {
//!             // Update the changed parts of the buffer
//!
//!             // Return the updated parts
//!             Result::<_, ()>::Ok(vec![Rectangle::from_size((WIDTH, HEIGHT).into())])
//!         });
//!
//!         last_update = now;
//!     }
//!
//!     // Create a render element from the buffer
//!     let location = Point::from((100.0, 100.0));
//!     let render_element =
//!         MemoryRenderBufferRenderElement::from_buffer(&mut renderer, location, &memory_buffer, None, None, None, Kind::Unspecified)
//!         .expect("Failed to upload memory to gpu");
//!
//!     // Render the output
//!     damage_tracker
//!         .render_output(
//!             &mut renderer,
//!             &mut framebuffer,
//!             buffer_age,
//!             &[render_element],
//!             [0.8, 0.8, 0.9, 1.0],
//!         )
//!         .expect("failed to render the output");
//! }
//! ```

use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::Once,
};

use indexmap::IndexMap;
use smallvec::{SmallVec, smallvec};
use tracing::{info_span, instrument, trace, warn};

use crate::{
    backend::renderer::{Frame, element::RenderElementPresentationState},
    output::{Output, OutputModeSource, OutputNoMode},
    utils::{
        Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap,
    },
};

use super::{
    Color32F,
    element::{Element, Id, RenderElement, RenderElementState, RenderElementStates},
    sync::SyncPoint,
    utils::CommitCounter,
};

use super::{Renderer, Texture};

mod shaper;
#[cfg(test)]
pub(crate) mod tests;

use shaper::DamageShaper;

const MAX_AGE: usize = 4;

// Both the DRM plane picker and the damage tracker walk the scene front to back.
// Keep physical visibility separate from the pixels still needed by effects:
// an opaque region above an effect hides its output, but not its input.
#[derive(Debug, Default)]
pub(crate) struct VisibilityTracker {
    scratch: Vec<Rectangle<i32, Physical>>,
    samples: Vec<Rectangle<i32, Physical>>,
}

impl VisibilityTracker {
    pub(crate) fn reset(&mut self) {
        self.samples.clear();
    }

    pub(crate) fn uncovered(
        &mut self,
        areas: &[Rectangle<i32, Physical>],
        opaque: impl IntoIterator<Item = Rectangle<i32, Physical>>,
    ) -> &[Rectangle<i32, Physical>] {
        self.scratch.clear();
        self.scratch.extend_from_slice(areas);
        self.scratch = Rectangle::subtract_rects_many_in_place(std::mem::take(&mut self.scratch), opaque);
        &self.scratch
    }

    pub(crate) fn add(
        &mut self,
        element: &impl Element,
        scale: Scale<f64>,
        location: Point<i32, Physical>,
        clipped: Rectangle<i32, Physical>,
        opaque: &mut Vec<Rectangle<i32, Physical>>,
    ) -> Option<ElementVisibility> {
        let visible_area = self
            .uncovered(&[clipped], opaque.iter().copied())
            .iter()
            .map(|r| r.size.w as usize * r.size.h as usize)
            .sum();
        let sampled = self.samples.iter().any(|r| r.overlaps(clipped));
        if visible_area == 0 && !sampled {
            return None;
        }

        let is_effect = element.is_framebuffer_effect();
        let visibility = ElementVisibility {
            visible_area,
            visible_bounds: match self.scratch.as_slice() {
                [visible] => *visible,
                _ => clipped,
            },
            sampled,
            is_effect,
        };
        let start = opaque.len();
        opaque.extend(element.opaque_regions(scale).into_iter().filter_map(|mut r| {
            r.loc += location;
            r.intersection(clipped)
        }));
        // An effect samples its entire geometry, including any opaque output it
        // contributes to an upper effect. Only ordinary layers stop that demand.
        if is_effect {
            if !self.samples.iter().any(|r| r.contains_rect(clipped)) {
                self.samples.push(clipped);
            }
        } else if sampled && opaque.len() != start {
            self.samples = Rectangle::subtract_rects_many_in_place(
                std::mem::take(&mut self.samples),
                opaque[start..].iter().copied(),
            );
        }
        Some(visibility)
    }
}

pub(crate) struct ElementVisibility {
    pub(crate) visible_area: usize,
    visible_bounds: Rectangle<i32, Physical>,
    pub(crate) sampled: bool,
    pub(crate) is_effect: bool,
}

#[derive(Debug)]
struct FramebufferEffect {
    z_index: usize,
    last_z_index: Option<usize>,
    damage_index: usize,
    geometry: Rectangle<i32, Physical>,
    needs_capture: bool,
}

#[derive(Debug, Clone, Copy)]
struct ElementInstanceState {
    last_src: Rectangle<f64, BufferCoords>,
    last_geometry: Rectangle<i32, Physical>,
    last_transform: Transform,
    last_alpha: f32,
    last_z_index: usize,
    last_is_framebuffer_effect: bool,
}

impl ElementInstanceState {
    #[inline]
    fn matches(
        &self,
        src: Rectangle<f64, BufferCoords>,
        geometry: Rectangle<i32, Physical>,
        transform: Transform,
        alpha: f32,
        is_framebuffer_effect: bool,
    ) -> bool {
        self.last_src == src
            && self.last_geometry == geometry
            && self.last_transform == transform
            && self.last_alpha == alpha
            && self.last_is_framebuffer_effect == is_framebuffer_effect
    }
}

#[derive(Debug, Clone)]
struct ElementState {
    last_commit: CommitCounter,
    last_instances: SmallVec<[ElementInstanceState; 1]>,
    matched: usize,
}

impl ElementState {
    // Match repeated IDs in stacking order, leaving any unused instances for removal.
    fn next_instance(&mut self) -> Option<&ElementInstanceState> {
        let instance = self.last_instances.get(self.matched)?;
        self.matched += 1;
        Some(instance)
    }
}

#[derive(Debug, Default)]
struct RendererState {
    transform: Option<Transform>,
    size: Option<Size<i32, Physical>>,
    elements: IndexMap<Id, ElementState>,
    effects_cache: HashMap<Id, UserDataMap>,
    old_damage: VecDeque<Vec<Rectangle<i32, Physical>>>,
    pending_damage: bool,
    opaque_regions: Vec<Rectangle<i32, Physical>>,
    clear_color: Option<Color32F>,
}

/// Damage tracker for a single output
#[derive(Debug)]
pub struct OutputDamageTracker {
    mode: OutputModeSource,
    last_state: RendererState,
    damage_shaper: DamageShaper,
    damage: Vec<Rectangle<i32, Physical>>,
    element_damage: Vec<Rectangle<i32, Physical>>,
    opaque_regions: Vec<Rectangle<i32, Physical>>,
    opaque_regions_index: Vec<Range<usize>>,
    effects: Vec<FramebufferEffect>,
    element_opaque_regions: Vec<Rectangle<i32, Physical>>,
    visibility: VisibilityTracker,
    span: tracing::Span,
}

/// Errors thrown by [`OutputDamageTracker::render_output`]
#[derive(thiserror::Error)]
pub enum Error<E: std::error::Error> {
    /// The provided [`Renderer`] returned an error
    #[error(transparent)]
    Rendering(E),
    /// The given [`Output`] has no mode set
    #[error(transparent)]
    OutputNoMode(#[from] OutputNoMode),
}

/// Represents the result from rendering the output
#[derive(Debug)]
pub struct RenderOutputResult<'a> {
    /// Holds the sync point of the rendering operation
    pub sync: SyncPoint,
    /// Holds the damage from the rendering operation
    pub damage: Option<&'a Vec<Rectangle<i32, Physical>>>,
    /// Holds the render element states
    pub states: RenderElementStates,
}

impl RenderOutputResult<'_> {
    fn skipped(states: RenderElementStates) -> Self {
        Self {
            sync: SyncPoint::signaled(),
            damage: None,
            states,
        }
    }
}

impl<E: std::error::Error> std::fmt::Debug for Error<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Rendering(err) => std::fmt::Debug::fmt(err, f),
            Error::OutputNoMode(err) => std::fmt::Debug::fmt(err, f),
        }
    }
}

impl OutputDamageTracker {
    /// Initialize a static [`OutputDamageTracker`]
    pub fn new(
        size: impl Into<Size<i32, Physical>>,
        scale: impl Into<Scale<f64>>,
        transform: Transform,
    ) -> Self {
        Self {
            mode: OutputModeSource::Static {
                size: size.into(),
                scale: scale.into(),
                transform,
            },
            last_state: Default::default(),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            effects: Default::default(),
            element_opaque_regions: Default::default(),
            visibility: Default::default(),
            span: info_span!("renderer_damage"),
        }
    }

    /// Initialize a new [`OutputDamageTracker`] from an [`Output`]
    ///
    /// The renderer will keep track of changes to the [`Output`]
    /// and handle size and scaling changes automatically on the
    /// next call to [`render_output`](OutputDamageTracker::render_output)
    pub fn from_output(output: &Output) -> Self {
        Self {
            mode: OutputModeSource::Auto(output.downgrade()),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            effects: Default::default(),
            element_opaque_regions: Default::default(),
            visibility: Default::default(),
            last_state: Default::default(),
            span: info_span!("renderer_damage", output = output.name()),
        }
    }

    /// Initialize a new [`OutputDamageTracker`] from an [`OutputModeSource`].
    ///
    /// This should only be used when trying to support both static and automatic output mode
    /// sources. For known modes use [`OutputDamageTracker::new`] or
    /// [`OutputDamageTracker::from_output`] instead.
    pub fn from_mode_source(output_mode_source: impl Into<OutputModeSource>) -> Self {
        Self {
            mode: output_mode_source.into(),
            span: info_span!("render_damage"),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            element_opaque_regions: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            effects: Default::default(),
            visibility: Default::default(),
            last_state: Default::default(),
        }
    }

    /// Get the [`OutputModeSource`] of the [`OutputDamageTracker`]
    pub fn mode(&self) -> &OutputModeSource {
        &self.mode
    }

    /// Render this output with the provided [`Renderer`]
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, elements, clear_color))]
    #[profiling::function]
    pub fn render_output<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        age: usize,
        elements: &[E],
        clear_color: impl Into<Color32F>,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let clear_color = clear_color.into();
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        // This will hold all the damage we need for this rendering step
        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            Some(clear_color),
            &mut render_elements,
            None,
        );

        if self.damage.is_empty() {
            trace!("no damage, skipping rendering");
            return Ok(RenderOutputResult::skipped(states));
        }

        self.render_output_internal(renderer, framebuffer, &render_elements, clear_color, states)
    }

    /// Render this output with the provided [`Renderer`] and provided states.
    ///
    /// Note: This is meant for cases, where rendering should happen with a different
    /// age value, but `damage_output` was used previously to reflect some internal
    /// damage tracking.
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, elements, clear_color, states))]
    #[profiling::function]
    pub fn render_output_with_states<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        age: usize,
        elements: &[E],
        clear_color: impl Into<Color32F>,
        states: RenderElementStates,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let clear_color = clear_color.into();
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        // This will hold all the damage we need for this rendering step
        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            Some(clear_color),
            &mut render_elements,
            Some(&states),
        );

        if self.damage.is_empty() {
            trace!("no damage, skipping rendering");
            return Ok(RenderOutputResult::skipped(states));
        }

        self.render_output_internal(renderer, framebuffer, &render_elements, clear_color, states)
    }

    /// Damage this output and return the damage without actually rendering the difference
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(elements))]
    #[profiling::function]
    pub fn damage_output<'a, 'e, E>(
        &'a mut self,
        age: usize,
        elements: &'e [E],
    ) -> Result<(Option<&'a Vec<Rectangle<i32, Physical>>>, RenderElementStates), OutputNoMode>
    where
        E: Element,
    {
        let (output_size, output_scale, output_transform) = self.mode.clone().try_into()?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            self.last_state.clear_color,
            &mut render_elements,
            None,
        );

        if self.damage.is_empty() {
            Ok((None, states))
        } else {
            self.last_state.pending_damage = true;
            Ok((Some(&self.damage), states))
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[profiling::function]
    fn damage_output_internal<'a, E>(
        &mut self,
        age: usize,
        elements: &'a [E],
        output_scale: Scale<f64>,
        output_transform: Transform,
        output_geo: Rectangle<i32, Physical>,
        clear_color: Option<Color32F>,
        render_elements: &mut Vec<&'a E>,
        with_states: Option<&RenderElementStates>,
    ) -> RenderElementStates
    where
        E: Element,
    {
        self.damage.clear();
        self.opaque_regions.clear();
        self.opaque_regions_index.clear();
        self.effects.clear();
        self.visibility.reset();

        let mut element_render_states = RenderElementStates {
            states: HashMap::with_capacity(elements.len()),
        };

        // Reuse the draw scratch for damage that cannot affect any capture.
        let mut output_only = std::mem::take(&mut self.element_damage);
        output_only.clear();
        let mut next_z = 0;

        for element in elements.iter() {
            let element_id = element.id();
            let element_geometry = element.geometry(output_scale);
            let element_loc = element_geometry.loc;
            let Some(element_output_geometry) = element_geometry.intersection(output_geo) else {
                continue;
            };

            let opaque_start = self.opaque_regions.len();
            let Some(visibility) = self.visibility.add(
                element,
                output_scale,
                element_loc,
                element_output_geometry,
                &mut self.opaque_regions,
            ) else {
                // We allow multiple instance of a single element, so do not
                // override the state if we already have one
                if !element_render_states.states.contains_key(element_id) {
                    element_render_states
                        .states
                        .insert(element_id.clone(), RenderElementState::skipped());
                }
                continue;
            };

            let element_src = element.src();
            let element_transform = element.transform();
            let element_alpha = element.alpha();
            let last = self.last_state.elements.get_mut(element_id);
            let last_commit = last.as_ref().map(|state| state.last_commit);
            let shared_cache = last.as_ref().is_some_and(|state| state.last_instances.len() > 1);
            let previous = last.and_then(ElementState::next_instance);
            let element_visible_area = visibility.visible_area;
            let element_is_framebuffer_effect = visibility.is_effect;
            let render_element_z_index = render_elements.len();
            if element_is_framebuffer_effect {
                self.effects.push(FramebufferEffect {
                    z_index: render_element_z_index,
                    last_z_index: previous.map(|i| i.last_z_index),
                    damage_index: self.damage.len(),
                    geometry: element_output_geometry,
                    // The cache may hold a different instance from the previous frame.
                    needs_capture: shared_cache,
                });
            }
            // Insertions and removals shift absolute indices without changing the backdrop.
            // For each inversion, damage the element now behind the one it crossed. This
            // includes an effect whose input moved in front of it, even if that input moved
            // outside its bounds. Track order even for elements whose geometry changed.
            let unchanged = previous.is_some_and(|instance| {
                let in_order = instance.last_z_index >= next_z;
                next_z = next_z.max(instance.last_z_index + 1);
                in_order
                    && instance.matches(
                        element_src,
                        element_geometry,
                        element_transform,
                        element_alpha,
                        element_is_framebuffer_effect,
                    )
            });
            if !unchanged {
                self.damage.push(element_output_geometry);
                if let Some(old) = previous.and_then(|i| i.last_geometry.intersection(output_geo)) {
                    self.damage.push(old);
                }
            } else {
                // Content changes on a surface visible only outside all samples cannot
                // invalidate a capture. Clip to a single uncovered rectangle when possible;
                // don't multiply damage rectangles for fragmented visibility.
                let screen_only =
                    !visibility.sampled && !element_is_framebuffer_effect && !self.effects.is_empty();
                let clip = if screen_only {
                    visibility.visible_bounds
                } else {
                    output_geo
                };
                let element_output_damage = element
                    .damage_since(output_scale, last_commit)
                    .into_iter()
                    .map(|mut d| {
                        d.loc += element_loc;
                        d
                    })
                    .filter_map(|geo| geo.intersection(clip));
                if screen_only {
                    output_only.extend(element_output_damage);
                } else {
                    self.damage.extend(element_output_damage);
                }
            }

            self.opaque_regions_index
                .push(opaque_start..self.opaque_regions.len());
            render_elements.push(element);

            if let Some(state) = element_render_states.states.get_mut(element_id) {
                if matches!(state.presentation_state, RenderElementPresentationState::Skipped) {
                    *state = RenderElementState::rendered(element_visible_area);
                } else {
                    state.visible_area += element_visible_area;
                }
                if element_is_framebuffer_effect {
                    // if we have multiple instance of the same Id, we need to force a call
                    // to `capture_framebuffer` before both `draw`-calls, as we can't rely on the cache.
                    static WARN_ONCE: Once = Once::new();
                    WARN_ONCE.call_once(|| {
                        warn!("Duplicated FramebufferEffect element. Re-capturing every frame");
                    });
                    state.needs_capture = true;
                }
            } else {
                element_render_states.states.insert(
                    element_id.clone(),
                    RenderElementState::rendered(element_visible_area),
                );
            }
        }

        // A removed instance has no current stack position. Only effects that were in
        // front of it could have sampled it. Its exposed pixels still need repainting.
        for state in self.last_state.elements.values_mut() {
            let matched = std::mem::take(&mut state.matched);
            for old in &state.last_instances[matched..] {
                let Some(area) = old.last_geometry.intersection(output_geo) else {
                    continue;
                };
                output_only.push(area);
                for effect in &mut self.effects {
                    if effect.last_z_index.is_some_and(|z| z < old.last_z_index)
                        && area.overlaps(effect.geometry)
                    {
                        effect.needs_capture = true;
                    }
                }
            }
        }

        let mut force_effect_redraw = false;

        if self.last_state.size != Some(output_geo.size)
            || self.last_state.transform != Some(output_transform)
            || self.last_state.clear_color != clear_color
        {
            // The output geometry or transform changed, so just damage everything
            trace!(
                previous_geometry = ?self.last_state.size,
                current_geometry = ?output_geo.size,
                previous_transform = ?self.last_state.transform,
                current_transform = ?output_transform,
                previous_clear_color = ?self.last_state.clear_color,
                current_clear_color = ?clear_color,
                "Output geometry, transform or clear color changed, damaging whole output geometry");
            self.damage.clear();
            self.damage.push(output_geo);
            force_effect_redraw = true;
        }

        // for backdrop elements check if anything below them changed and add full-damage, if it did.
        for effect in self.effects.iter_mut().rev() {
            let element = render_elements[effect.z_index];
            let damage_index = if force_effect_redraw {
                0
            } else {
                effect.damage_index
            };
            let element_state = element_render_states.states.get_mut(element.id()).unwrap();
            let with_element_state = with_states
                .as_ref()
                .and_then(|states| states.states.get(element.id()));

            if effect.needs_capture
                || element_state.needs_capture
                || with_element_state.is_some_and(|state| state.needs_capture)
                || self
                    .damage
                    .iter()
                    .skip(damage_index)
                    .any(|d| d.overlaps(effect.geometry))
            {
                effect.needs_capture = true;
                element_state.needs_capture = true;
                self.damage.push(effect.geometry);
            }
        }

        if !force_effect_redraw {
            self.damage.append(&mut output_only);
            // Lost opacity exposes pixels on screen. Actual content changes and removed
            // inputs have already been accounted for at their own stack positions.
            output_only.extend_from_slice(&self.last_state.opaque_regions);
            output_only =
                Rectangle::subtract_rects_many_in_place(output_only, self.opaque_regions.iter().copied());
            self.damage.append(&mut output_only);
        }
        self.element_damage = output_only;

        // A preceding damage_output already advanced the scene for this frame. Merge its
        // delta after capture decisions, but before applying the actual buffer age.
        let pending = std::mem::take(&mut self.last_state.pending_damage);
        if pending && with_states.is_some() {
            let first_pass = self.last_state.old_damage.pop_front().unwrap();
            if !force_effect_redraw {
                self.damage.extend(first_pass);
            }
        }
        let new_damage = self.damage.clone();

        // We now add old damage states, if we have an age value
        if age > 0 && self.last_state.old_damage.len() >= age {
            trace!("age of {} recent enough, using old damage", age);
            // We do not need even older states anymore
            self.last_state.old_damage.truncate(age);
            self.damage
                .extend(self.last_state.old_damage.iter().take(age - 1).flatten().copied());
        } else {
            trace!(
                "no old damage available, re-render everything. age: {} old_damage len: {}",
                age,
                self.last_state.old_damage.len(),
            );
            // we still truncate the old damage to prevent growing
            // indefinitely in case we are continuously called with
            // an age of 0
            self.last_state.old_damage.truncate(MAX_AGE);
            // just damage everything, if we have no damage
            self.damage.clear();
            self.damage.push(output_geo);
        };

        // Optimize the damage for rendering

        // Clamp all rectangles to the bounds removing the ones without intersection.
        self.damage.retain_mut(|rect| {
            if let Some(intersected) = rect.intersection(output_geo) {
                *rect = intersected;
                true
            } else {
                false
            }
        });

        self.damage_shaper.shape_damage(&mut self.damage);

        if self.damage.is_empty() {
            trace!("nothing damaged, exiting early");
            return element_render_states;
        }

        let mut new_elements_state = std::mem::take(&mut self.last_state.elements);
        new_elements_state.clear();
        new_elements_state.reserve(render_elements.len());
        for (z_index, element) in render_elements.iter().enumerate() {
            let state = new_elements_state
                .entry(element.id().clone())
                .or_insert_with(|| ElementState {
                    last_commit: element.current_commit(),
                    matched: 0,
                    last_instances: smallvec![],
                });
            state.last_instances.push(ElementInstanceState {
                last_src: element.src(),
                last_geometry: element.geometry(output_scale),
                last_transform: element.transform(),
                last_alpha: element.alpha(),
                last_z_index: z_index,
                last_is_framebuffer_effect: element.is_framebuffer_effect(),
            });
        }

        self.last_state
            .effects_cache
            .retain(|id, _| new_elements_state.contains_key(id));
        self.last_state.size = Some(output_geo.size);
        self.last_state.transform = Some(output_transform);
        self.last_state.elements = new_elements_state;
        self.last_state.old_damage.push_front(new_damage);
        self.last_state.opaque_regions.clear();
        self.last_state
            .opaque_regions
            .extend(self.opaque_regions.iter().copied());
        self.last_state.clear_color = clear_color;

        element_render_states
    }

    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, render_elements, clear_color, states))]
    #[profiling::function]
    fn render_output_internal<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        render_elements: &[E],
        clear_color: Color32F,
        states: RenderElementStates,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;
        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // Include the effect itself: its opaque output doesn't exist yet at capture time.
        // Rebuild draw-time ranges without changing the scene used for future damage.
        if let Some(last) = self.effects.iter().rfind(|effect| effect.needs_capture)
            && self.opaque_regions_index[last.z_index].end != 0
        {
            self.opaque_regions.clear();
            for (z_index, range) in self.opaque_regions_index.iter_mut().enumerate() {
                let regions = &self.last_state.opaque_regions[range.clone()];
                let start = self.opaque_regions.len();
                if z_index <= last.z_index && !regions.is_empty() {
                    let captures = self.effects.iter().rev().take_while(|e| e.z_index >= z_index);
                    self.opaque_regions.extend_from_slice(
                        self.visibility
                            .uncovered(regions, captures.filter(|e| e.needs_capture).map(|e| e.geometry)),
                    );
                } else {
                    self.opaque_regions.extend_from_slice(regions);
                }
                *range = start..self.opaque_regions.len();
            }
        }
        trace!(
            "rendering with damage {:?} and opaque regions {:?}",
            self.damage, self.opaque_regions
        );

        let render_res = (|| {
            // we have to take the element damage to be able to move it around
            let mut element_damage = std::mem::take(&mut self.element_damage);
            let mut element_opaque_regions = std::mem::take(&mut self.element_opaque_regions);
            let mut frame = renderer.render(framebuffer, output_size, output_transform)?;

            element_damage.clear();
            element_damage.extend_from_slice(&self.damage);
            element_damage =
                Rectangle::subtract_rects_many_in_place(element_damage, self.opaque_regions.iter().copied());

            trace!("clearing damage {:?}", element_damage);
            frame.clear(clear_color, &element_damage)?;

            for (z_index, element) in render_elements.iter().rev().enumerate() {
                let element_id = element.id();
                let element_geometry = element.geometry(output_scale);

                element_damage.clear();
                element_damage.extend(
                    self.damage
                        .iter()
                        .filter_map(|d| d.intersection(element_geometry)),
                );

                let element_opaque_regions_range =
                    self.opaque_regions_index.iter().rev().nth(z_index).unwrap();
                element_damage = Rectangle::subtract_rects_many_in_place(
                    element_damage,
                    self.opaque_regions[..element_opaque_regions_range.start]
                        .iter()
                        .copied(),
                );
                element_damage.iter_mut().for_each(|d| {
                    d.loc -= element_geometry.loc;
                });

                if element_damage.is_empty() {
                    trace!(
                        "skipping rendering element {:?} with geometry {:?}, no damage",
                        element_id, element_geometry
                    );
                    continue;
                }

                element_opaque_regions.clear();
                element_opaque_regions.extend(
                    self.opaque_regions[element_opaque_regions_range.start..element_opaque_regions_range.end]
                        .iter()
                        .copied()
                        .map(|mut rect| {
                            rect.loc -= element_geometry.loc;
                            rect
                        }),
                );

                trace!(
                    "rendering element {:?} with geometry {:?} and damage {:?}",
                    element_id, element_geometry, element_damage,
                );

                let element_src = element.src();
                if states
                    .states
                    .get(element_id)
                    .is_some_and(|state| state.needs_capture)
                {
                    let cache = self
                        .last_state
                        .effects_cache
                        .entry(element_id.clone())
                        .or_default();
                    element.capture_framebuffer(&mut frame, element_src, element_geometry, cache)?;
                }

                element.draw(
                    &mut frame,
                    element_src,
                    element_geometry,
                    &element_damage,
                    &element_opaque_regions,
                    self.last_state.effects_cache.get(element_id),
                )?;
            }

            // return the element damage so that we can re-use the allocation
            std::mem::swap(&mut self.element_damage, &mut element_damage);
            std::mem::swap(&mut self.element_opaque_regions, &mut element_opaque_regions);
            frame.finish()
        })();

        match render_res {
            Ok(sync) => Ok(RenderOutputResult {
                sync,
                damage: Some(&self.damage),
                states,
            }),
            Err(err) => {
                // if the rendering errors on us, we need to be prepared, that this whole buffer was partially updated and thus now unusable.
                // thus clean our old states before returning
                self.last_state = Default::default();
                Err(Error::Rendering(err))
            }
        }
    }
}
