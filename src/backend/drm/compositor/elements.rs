use crate::{
    backend::renderer::{
        Color32F, Frame, Renderer,
        damage::VisibilityTracker,
        element::{Element, Id, RenderElement},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    render_elements,
    utils::{Buffer, Physical, Rectangle, Scale, Transform, user_data::UserDataMap},
};

render_elements! {
    pub DrmRenderElements<'a, R, E>;
    Holepunch=HolepunchRenderElement,
    Overlay=OverlayPlaneElement,
    Other=&'a E,
}

pub(super) struct OutputElement<'a, E> {
    pub element: &'a E,
    pub geometry: Rectangle<i32, Physical>,
    pub visible_area: usize,
    pub is_opaque: bool,
    pub needs_framebuffer: bool,
}

impl<'a, E: Element> OutputElement<'a, E> {
    pub fn new(
        element: &'a E,
        scale: Scale<f64>,
        geometry: Rectangle<i32, Physical>,
        clipped: Rectangle<i32, Physical>,
        visibility: &mut VisibilityTracker,
        opaque: &mut Vec<Rectangle<i32, Physical>>,
    ) -> Option<Self> {
        let start = opaque.len();
        let state = visibility.add(element, scale, geometry.loc, clipped, opaque)?;
        // Test opacity in output coordinates, including for partially off-screen elements.
        let is_opaque = visibility
            .uncovered(&[clipped], opaque[start..].iter().copied())
            .is_empty();
        Some(Self {
            element,
            geometry,
            visible_area: state.visible_area,
            is_opaque,
            needs_framebuffer: state.is_effect || state.sampled,
        })
    }

    pub fn can_replace_background(&self, output: Rectangle<i32, Physical>) -> bool {
        !self.needs_framebuffer && self.is_opaque && self.geometry.contains_rect(output)
    }
}

#[test]
fn sampled_elements_stay_on_the_primary_framebuffer() {
    use crate::backend::renderer::damage::tests::Layer;

    let output = Rectangle::from_size((16, 1).into());
    let scale = Scale::from(1.);
    let mut tracker = VisibilityTracker::default();
    let mut opaque = Vec::new();
    let layers = [
        Layer::new(4, 2, false),
        Layer::new(2, 6, true),
        Layer::new(4, 2, false),
        Layer::new(4, 2, false),
        Layer::new(10, 2, false),
        Layer::new(0, 16, false),
    ];
    let [front, effect, input, blocked, outside, background] = layers.each_ref().map(|layer| {
        let geometry = layer.geometry(scale);
        OutputElement::new(layer, scale, geometry, geometry, &mut tracker, &mut opaque)
    });
    assert!(!front.unwrap().needs_framebuffer);
    assert!(effect.unwrap().needs_framebuffer);
    let input = input.unwrap();
    assert!(input.needs_framebuffer);
    assert_eq!(input.visible_area, 0);
    assert!(blocked.is_none());
    assert!(!outside.unwrap().needs_framebuffer);
    let background = background.unwrap();
    assert!(background.is_opaque && background.needs_framebuffer);
    assert!(!background.can_replace_background(output));

    let opaque_effect = Layer::opaque_effect(2, 6);
    let geometry = opaque_effect.geometry(scale);
    let mut tracker = VisibilityTracker::default();
    let mut opaque = Vec::new();
    let opaque_effect = OutputElement::new(
        &opaque_effect,
        scale,
        geometry,
        geometry,
        &mut tracker,
        &mut opaque,
    )
    .unwrap();
    assert!(opaque_effect.is_opaque);
    assert!(opaque_effect.needs_framebuffer);
    assert!(!opaque_effect.can_replace_background(output));
}

pub struct HolepunchRenderElement {
    id: Id,
    geometry: Rectangle<i32, Physical>,
}

impl HolepunchRenderElement {
    pub fn from_render_element<R, E>(id: Id, element: &E, scale: impl Into<Scale<f64>>) -> Self
    where
        R: Renderer,
        E: RenderElement<R>,
    {
        HolepunchRenderElement {
            id,
            geometry: element.geometry(scale.into()),
        }
    }
}

impl<R> RenderElement<R> for HolepunchRenderElement
where
    R: Renderer,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        frame.clear(
            Color32F::TRANSPARENT,
            &damage
                .iter()
                .cloned()
                .map(|mut d| {
                    d.loc += dst.loc;
                    d
                })
                .collect::<Vec<_>>(),
        )
    }
}

impl Element for HolepunchRenderElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::default()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn transform(&self) -> Transform {
        Transform::Normal
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::from_slice(&[Rectangle::from_size(self.geometry.size)])
    }
}

pub struct OverlayPlaneElement {
    id: Id,
    geometry: Rectangle<i32, Physical>,
    opaque_regions: OpaqueRegions<i32, Physical>,
}

impl OverlayPlaneElement {
    pub fn from_render_element<R, E>(id: Id, element: &E, scale: impl Into<Scale<f64>>) -> Option<Self>
    where
        R: Renderer,
        E: RenderElement<R>,
    {
        let scale = scale.into();
        let opaque_regions = element.opaque_regions(scale);
        let geometry = element.geometry(scale);

        // We use the opaque regions to create a bounding box around them to
        // create a fake geometry that only includes the opaque regions.
        // If the element is not fully opaque this can save the renderer
        // from some damage when the element is moved.
        let mut opaque_geometry = opaque_regions
            .iter()
            .fold(Rectangle::default(), |acc, item| acc.merge(*item));

        if opaque_geometry.is_empty() {
            return None;
        }

        // Because we will move the geometry by the top-left corner of
        // the opaque geometry we calculated we have to subtract
        // that from the element local opaque regions.
        let opaque_regions = opaque_regions
            .into_iter()
            .map(|mut region| {
                region.loc -= opaque_geometry.loc;
                region
            })
            .collect();

        // Move the opaque geometry relative to the original
        // element location
        opaque_geometry.loc += geometry.loc;

        Some(OverlayPlaneElement {
            id,
            geometry: opaque_geometry,
            opaque_regions,
        })
    }
}

impl Element for OverlayPlaneElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::default()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn transform(&self) -> Transform {
        Transform::Normal
    }

    fn damage_since(&self, _scale: Scale<f64>, _commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        DamageSet::default()
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::from_slice(&self.opaque_regions)
    }
}

impl<R> RenderElement<R> for OverlayPlaneElement
where
    R: Renderer,
{
    fn draw(
        &self,
        _frame: &mut R::Frame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        // We do not actually draw anything here
        Ok(())
    }
}
