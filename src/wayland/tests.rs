//! Exercise both sides of the protocol over a local socket, without a display server.
use std::{os::unix::net::UnixStream, sync::Arc};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_compositor::WlCompositor, wl_keyboard, wl_registry, wl_seat::WlSeat, wl_surface},
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self as ti, ZwpTextInputV3},
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2::{self as grab, ZwpInputMethodKeyboardGrabV2},
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
    zwp_input_method_v2::{self as im, ZwpInputMethodV2},
    zwp_input_popup_surface_v2::ZwpInputPopupSurfaceV2,
};
use wayland_server::{Client, Display, backend::ClientData, protocol::wl_surface::WlSurface};

use super::{
    buffer::BufferHandler,
    compositor::with_states,
    input_method::{InputMethodHandler, InputMethodManagerState, InputMethodSeat, PopupSurface},
    shell::wlr_layer::{
        Layer, LayerSurface, LayerSurfaceCachedState, WlrLayerShellHandler, WlrLayerShellState,
    },
    single_pixel_buffer::SinglePixelBufferState,
};
use crate::{
    backend::input::{InputTime, KeyState},
    input::{Seat, SeatHandler, SeatState, keyboard::FilterResult},
    utils::{Logical, Rectangle},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        pointer_constraints::PointerConstraintsHandler,
        text_input::{TextInputActivation, TextInputManagerState, TextInputSeat},
    },
};
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
};

#[derive(Default)]
struct Peer {
    globals: Vec<(String, u32)>,
    text: Vec<ti::Event>,
    method: Vec<im::Event>,
    grab: Vec<grab::Event>,
    keyboard: Vec<wl_keyboard::Event>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Peer {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            state.globals.push((interface, name));
        }
    }
}

macro_rules! record {
    ($proxy:ty, $field:ident) => {
        impl Dispatch<$proxy, ()> for Peer {
            fn event(
                state: &mut Self,
                _: &$proxy,
                event: <$proxy as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                state.$field.push(event);
            }
        }
    };
}
record!(ZwpTextInputV3, text);
record!(ZwpInputMethodV2, method);
record!(ZwpInputMethodKeyboardGrabV2, grab);
record!(wl_keyboard::WlKeyboard, keyboard);
delegate_noop!(Peer: ignore WlCompositor);
delegate_noop!(Peer: ignore wl_surface::WlSurface);
delegate_noop!(Peer: ignore WlSeat);
delegate_noop!(Peer: ignore ZwpTextInputManagerV3);
delegate_noop!(Peer: ignore ZwpInputMethodManagerV2);
delegate_noop!(Peer: ignore ZwpInputPopupSurfaceV2);
delegate_noop!(Peer: ignore ZwlrLayerShellV1);
delegate_noop!(Peer: ignore ZwlrLayerSurfaceV1);
delegate_noop!(Peer: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(Peer: ignore wayland_client::protocol::wl_buffer::WlBuffer);

struct Server {
    compositor: CompositorState,
    layers: WlrLayerShellState,
    seats: SeatState<Self>,
    latest_surface: Option<WlSurface>,
    popups: Vec<PopupSurface>,
    moves: usize,
    deactivations: usize,
    grab_ends: usize,
}

struct Data(CompositorClientState);
impl ClientData for Data {}
crate::delegate_dispatch2!(Server);
impl CompositorHandler for Server {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<Data>().unwrap().0
    }
    fn new_surface(&mut self, surface: &WlSurface) {
        self.latest_surface = Some(surface.clone());
    }
    fn commit(&mut self, _: &WlSurface) {}
}
impl PointerConstraintsHandler for Server {}
impl WlrLayerShellHandler for Server {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layers
    }
    fn new_layer_surface(
        &mut self,
        _: LayerSurface,
        _: Option<wayland_server::protocol::wl_output::WlOutput>,
        _: Layer,
        _: String,
    ) {
    }
}
impl BufferHandler for Server {
    fn buffer_destroyed(&mut self, _: &wayland_server::protocol::wl_buffer::WlBuffer) {}
}
impl SeatHandler for Server {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
}
impl TextInputActivation for Server {
    fn deactivated(&mut self) {
        self.deactivations += 1;
    }
}
impl InputMethodHandler for Server {
    fn new_popup(&mut self, popup: PopupSurface) {
        self.popups.push(popup);
    }
    fn dismiss_popup(&mut self, popup: PopupSurface) {
        let index = self.popups.iter().position(|p| p == &popup).unwrap();
        self.popups.remove(index);
    }
    fn popup_repositioned(&mut self, _: PopupSurface) {
        self.moves += 1;
    }
    fn parent_geometry(&self, _: &WlSurface) -> Rectangle<i32, Logical> {
        Rectangle::default()
    }
    fn keyboard_grab_ended(&mut self) {
        self.grab_ends += 1;
    }
}

struct Session {
    display: Display<Server>,
    server: Server,
    seat: Seat<Server>,
    connection: Connection,
    queue: EventQueue<Peer>,
    peer: Peer,
    registry: wl_registry::WlRegistry,
}

impl Session {
    fn new() -> Self {
        let display = Display::new().unwrap();
        let mut dh = display.handle();
        let mut seats = SeatState::new();
        let mut seat = seats.new_wl_seat(&dh, "test");
        seat.add_keyboard(Default::default(), 200, 25).unwrap();
        let server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            layers: WlrLayerShellState::new::<Server>(&dh),
            seats,
            latest_surface: None,
            popups: Vec::new(),
            moves: 0,
            deactivations: 0,
            grab_ends: 0,
        };
        SinglePixelBufferState::new::<Server>(&dh);
        TextInputManagerState::new::<Server>(&dh);
        InputMethodManagerState::new::<Server, _>(&dh, |_| true);
        let (socket, peer) = UnixStream::pair().unwrap();
        dh.insert_client(socket, Arc::new(Data(Default::default())))
            .unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        let mut session = Self {
            display,
            server,
            seat,
            connection,
            queue,
            peer: Peer::default(),
            registry,
        };
        session.dispatch();
        let _: wl_surface::WlSurface = session
            .bind::<WlCompositor>()
            .create_surface(&session.queue.handle(), ());
        session.dispatch();
        let focus = session.server.latest_surface.take().unwrap();
        session
            .seat
            .get_keyboard()
            .unwrap()
            .set_focus(&mut session.server, Some(focus), 1.into());
        session
    }

    fn bind<P: Proxy + 'static>(&self) -> P
    where
        Peer: Dispatch<P, ()>,
    {
        let name = self
            .peer
            .globals
            .iter()
            .find(|(interface, _)| interface == P::interface().name)
            .unwrap()
            .1;
        let version = if P::interface().name == ZwlrLayerShellV1::interface().name {
            2
        } else {
            1
        };
        self.registry.bind(name, version, &self.queue.handle(), ())
    }

    fn text(&self) -> ZwpTextInputV3 {
        self.bind::<ZwpTextInputManagerV3>()
            .get_text_input(&self.bind::<WlSeat>(), &self.queue.handle(), ())
    }

    fn method(&self) -> ZwpInputMethodV2 {
        self.bind::<ZwpInputMethodManagerV2>().get_input_method(
            &self.bind::<WlSeat>(),
            &self.queue.handle(),
            (),
        )
    }

    fn key(&mut self, code: u32, state: KeyState) {
        self.seat.get_keyboard().unwrap().input::<(), _>(
            &mut self.server,
            code.into(),
            state,
            crate::utils::SERIAL_COUNTER.next_serial(),
            InputTime::now(),
            |_, _, _| FilterResult::Forward,
        );
    }

    fn dispatch(&mut self) {
        self.connection.flush().unwrap();
        self.display.dispatch_clients(&mut self.server).unwrap();
        self.display.flush_clients().unwrap();
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => (),
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    ()
                }
                Err(e) => panic!("{e}"),
            }
        }
        self.queue.dispatch_pending(&mut self.peer).unwrap();
    }
}

#[test]
fn layer_remap_restores_creation_layer_only_after_unmap() {
    let mut s = Session::new();
    let qh = s.queue.handle();
    let surface = s.bind::<WlCompositor>().create_surface(&qh, ());
    let layer = s.bind::<ZwlrLayerShellV1>().get_layer_surface(
        &surface,
        None,
        zwlr_layer_shell_v1::Layer::Top,
        "test".into(),
        &qh,
        (),
    );
    layer.set_layer(zwlr_layer_shell_v1::Layer::Overlay);
    layer.set_size(1, 1);
    surface.attach(None, 0, 0);
    surface.commit();
    s.dispatch();
    let role = s.server.layers.layer_surfaces().next().unwrap();
    let current = || {
        with_states(role.wl_surface(), |states| {
            *states.cached_state.get::<LayerSurfaceCachedState>().current()
        })
    };
    assert_eq!(current().layer, Layer::Overlay);
    let buffer = s
        .bind::<WpSinglePixelBufferManagerV1>()
        .create_u32_rgba_buffer(0, 0, 0, u32::MAX, &qh, ());
    for expected in [Layer::Overlay, Layer::Top] {
        let serial = role.send_configure();
        s.dispatch();
        layer.ack_configure(serial.into());
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        s.dispatch();
        assert_eq!(current().layer, expected);
        assert!(current().last_acked.is_some());
        surface.attach(None, 0, 0);
        surface.commit();
        s.dispatch();
        assert_eq!(current().layer, Layer::Top);
        assert!(current().last_acked.is_none());
        layer.set_size(1, 1);
        surface.commit();
        s.dispatch();
    }
}

#[test]
fn editor_transactions_survive_provider_changes_but_not_focus_loss() {
    let mut s = Session::new();
    let handle = s.seat.text_input().clone();
    handle.set_compositor_input_method(&mut s.server, true);
    let ti = s.text();
    ti.enable();
    ti.set_surrounding_text("abc".into(), 2, 2);
    ti.commit();
    s.dispatch();
    assert!(handle.commit_string("x".into()));
    let method = s.method();
    s.dispatch();
    assert!(
        matches!(&s.peer.text[..], [ti::Event::Enter { .. }, ti::Event::CommitString { text: Some(text) }, ti::Event::Done {serial: 1}] if text == "x")
    );
    assert!(
        matches!(&s.peer.method[..], [im::Event::Activate, im::Event::SurroundingText { text, .. }, im::Event::Done] if text == "abc")
    );
    method.destroy();
    s.dispatch();
    assert_eq!(s.server.deactivations, 0);
    assert!(handle.commit_string("y".into()));
    s.seat
        .get_keyboard()
        .unwrap()
        .set_focus(&mut s.server, None, 2.into());
    assert!(!handle.commit_string("z".into()));
    s.dispatch();
    ti.destroy();
    s.dispatch();
    assert_eq!(s.server.deactivations, 1);
    assert_eq!(
        s.peer
            .text
            .iter()
            .filter(|e| matches!(e, ti::Event::Leave { .. }))
            .count(),
        1
    );
}

#[test]
fn suspension_discards_edits_and_restores_each_live_popup() {
    let mut s = Session::new();
    let qh = s.queue.handle();
    let im = s.method();
    let ti = s.text();
    let compositor = s.bind::<WlCompositor>();
    let first = im.get_input_popup_surface(&compositor.create_surface(&qh, ()), &qh, ());
    let _second = im.get_input_popup_surface(&compositor.create_surface(&qh, ()), &qh, ());
    s.dispatch();
    assert!(s.server.popups.is_empty());
    ti.enable();
    ti.set_cursor_rectangle(3, 4, 0, 10);
    ti.commit();
    s.dispatch();
    assert_eq!(s.server.popups.len(), 2);
    for _ in 0..2 {
        ti.set_cursor_rectangle(5, 6, 0, 10);
        ti.commit();
    }
    im.commit_string("old".into());
    s.dispatch();
    assert_eq!(s.server.moves, 2);
    assert!(s.server.popups.iter().all(|p| p.location() == (5, 6).into()));
    let handle = s.seat.text_input().clone();
    handle.set_suspended(&mut s.server, true);
    assert!(s.server.popups.is_empty());
    ti.enable();
    ti.commit();
    first.destroy();
    s.dispatch();
    handle.set_suspended(&mut s.server, false);
    s.dispatch();
    assert!(s.server.popups.is_empty());
    ti.enable();
    ti.commit();
    s.dispatch();
    assert_eq!(s.server.popups.len(), 1);
    assert_eq!(s.server.popups[0].location(), (0, 0).into());
    s.peer.text.clear();
    im.commit(3);
    im.commit_string("late".into());
    im.commit(3);
    im.commit_string("new".into());
    im.commit(5);
    s.dispatch();
    assert!(
        matches!(&s.peer.text[..], [ti::Event::CommitString { text: Some(text) }, ti::Event::Done {serial: 5}] if text == "new")
    );
    ti.disable();
    ti.commit();
    ti.disable();
    ti.commit();
    s.dispatch();
    assert_eq!(s.server.deactivations, 2);
    assert!(s.server.popups.is_empty());
}

#[test]
fn inactive_objects_cannot_end_another_editor_or_grab() {
    let mut s = Session::new();
    let qh = s.queue.handle();
    let im = s.method();
    let _grab = im.grab_keyboard(&qh, ());
    let ti = s.text();
    ti.enable();
    ti.commit();
    let other = s.text();
    other.enable();
    other.commit();
    other.destroy();
    let rejected = s.method();
    let ignored = rejected.grab_keyboard(&qh, ());
    s.dispatch();
    assert!(matches!(s.peer.method.last(), Some(im::Event::Unavailable)));
    ignored.release();
    rejected.destroy();
    s.dispatch();
    assert_eq!(s.server.deactivations, 0);
    assert!(s.seat.input_method().keyboard_grabbed());
    ti.destroy();
    s.dispatch();
    assert_eq!(s.server.deactivations, 1);
    assert!(matches!(
        s.peer.method.as_slice(),
        [.., im::Event::Deactivate, im::Event::Done]
    ));
    im.destroy();
    s.dispatch();
    assert_eq!(s.server.grab_ends, 1);
    assert!(!s.seat.get_keyboard().unwrap().is_grabbed());
}

#[test]
fn destroying_an_old_focus_does_not_clear_a_replacement_keyboards_enter() {
    let mut s = Session::new();
    let compositor = s.bind::<WlCompositor>();
    let old = compositor.create_surface(&s.queue.handle(), ());
    s.dispatch();
    let keyboard = s.seat.get_keyboard().unwrap();
    let original = keyboard.current_focus();
    let old_focus = s.server.latest_surface.take();
    keyboard.set_focus(&mut s.server, old_focus, 2.into());
    let replacement = s.seat.add_keyboard(Default::default(), 200, 25).unwrap();
    replacement.set_focus(&mut s.server, original, 2.into());
    old.destroy();
    s.dispatch();
    assert_eq!(replacement.last_enter(), Some(2.into()));
}

#[test]
fn removing_a_source_resets_modifiers_consumed_by_the_grab() {
    use crate::input::keyboard::KeyboardSource;
    let mut s = Session::new();
    let im = s.method();
    let _grab = im.grab_keyboard(&s.queue.handle(), ());
    s.dispatch();
    s.key(50, KeyState::Pressed);
    s.dispatch();
    assert!(
        matches!(s.peer.grab.last(), Some(grab::Event::Modifiers { mods_depressed, .. }) if *mods_depressed != 0)
    );
    s.seat
        .get_keyboard()
        .unwrap()
        .release_source(&mut s.server, KeyboardSource::MAIN);
    s.dispatch();
    assert!(matches!(
        s.peer.grab.last(),
        Some(grab::Event::Modifiers {
            mods_depressed: 0,
            ..
        })
    ));
}

#[test]
fn late_keyboard_replays_only_the_current_targets_delivered_keys() {
    let mut s = Session::new();
    let qh = s.queue.handle();
    s.key(38, KeyState::Pressed);
    let im = s.method();
    let _grab = im.grab_keyboard(&qh, ());
    s.dispatch();
    s.key(50, KeyState::Pressed);
    s.key(38, KeyState::Released);
    let _late = s.bind::<WlSeat>().get_keyboard(&qh, ());
    s.dispatch();
    assert!(s.peer.keyboard.iter().any(|event| matches!(event, wl_keyboard::Event::Enter {keys, ..} if keys.as_slice() == 30u32.to_ne_bytes())));
    assert!(matches!(
        s.peer.keyboard.last(),
        Some(wl_keyboard::Event::Modifiers {
            mods_depressed: 0,
            ..
        })
    ));
}

#[test]
fn grab_end_does_not_deliver_unpaired_or_duplicate_releases() {
    use crate::input::keyboard::KeyboardSource;
    use wl_keyboard::Event;

    let mut s = Session::new();
    let qh = s.queue.handle();
    let keyboard = s.seat.get_keyboard().unwrap();
    let _client = s.bind::<WlSeat>().get_keyboard(&qh, ());
    s.dispatch();
    s.key(38, KeyState::Pressed);
    let im = s.method();
    let _grab = im.grab_keyboard(&qh, ());
    s.dispatch();
    s.peer.keyboard.clear();

    // The grab consumes Shift. The other key's release is still awaiting a decision.
    s.key(50, KeyState::Pressed);
    let (_, changed) = keyboard
        .input_intercept(
            KeyboardSource::MAIN,
            &mut s.server,
            38u32.into(),
            KeyState::Released,
            |_, _, _| (),
        )
        .unwrap();
    keyboard.unset_grab(&mut s.server);
    s.dispatch();
    assert!(matches!(
        &s.peer.keyboard[..],
        [
            Event::Key {
                key: 30,
                state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Released),
                ..
            },
            Event::Modifiers { .. }
        ]
    ));
    s.peer.keyboard.clear();
    keyboard.input_forward(
        &mut s.server,
        38u32.into(),
        KeyState::Released,
        3.into(),
        InputTime::now(),
        changed,
    );
    s.key(50, KeyState::Released);
    s.dispatch();

    assert!(matches!(
        &s.peer.keyboard[..],
        [Event::Modifiers {
            mods_depressed: 0,
            ..
        }]
    ));
}

#[test]
fn grab_end_balances_only_keys_previously_delivered_to_the_focus() {
    let mut s = Session::new();
    let qh = s.queue.handle();
    let keyboard = s.seat.get_keyboard().unwrap();
    let _client = s.bind::<WlSeat>().get_keyboard(&qh, ());
    s.dispatch();
    let focus = keyboard.current_focus();
    keyboard.set_focus(&mut s.server, None, 2.into());
    s.key(38, KeyState::Pressed);
    keyboard.set_focus(&mut s.server, focus.clone(), 4.into());
    let im = s.method();
    let _grab = im.grab_keyboard(&qh, ());
    s.dispatch();
    assert!(s.peer.keyboard.iter().any(|event| {
        matches!(event, wl_keyboard::Event::Enter { keys, .. } if keys.as_slice() == 30u32.to_ne_bytes())
    }));
    s.peer.keyboard.clear();
    s.key(38, KeyState::Released);
    s.key(39, KeyState::Pressed);
    keyboard.unset_grab(&mut s.server);
    keyboard.set_focus(&mut s.server, None, 7.into());
    keyboard.set_focus(&mut s.server, focus, 8.into());
    s.dispatch();
    use wl_keyboard::Event::*;
    assert!(matches!(
        &s.peer.keyboard[..],
        [Key { key: 30, state: wayland_client::WEnum::Value(wl_keyboard::KeyState::Released), .. },
         Modifiers { .. }, Leave { .. }, Enter { keys, .. }, Modifiers { .. }] if keys.is_empty()
    ));
}

#[test]
fn grab_replacement_suspension_and_release_follow_keyboard_ownership() {
    let mut s = Session::new();
    let qh = s.queue.handle();
    let _client_keyboard = s.bind::<WlSeat>().get_keyboard(&qh, ());
    let im = s.method();
    let old = im.grab_keyboard(&qh, ());
    let current = im.grab_keyboard(&qh, ());
    old.release();
    s.dispatch();
    assert_eq!(s.server.grab_ends, 1);
    assert!(s.seat.input_method().keyboard_grabbed());
    let keyboard = s.seat.get_keyboard().unwrap();
    keyboard.change_repeat_info(30, 250);
    s.dispatch();
    assert!(matches!(
        s.peer.grab.last(),
        Some(grab::Event::RepeatInfo { rate: 30, delay: 250 })
    ));
    let handle = s.seat.text_input().clone();
    handle.set_suspended(&mut s.server, true);
    s.peer.grab.clear();
    s.key(50, KeyState::Pressed);
    s.dispatch();
    assert!(s.peer.grab.is_empty());
    assert!(
        s.peer
            .keyboard
            .iter()
            .any(|e| matches!(e, wl_keyboard::Event::Key { key: 42, .. }))
    );
    handle.set_suspended(&mut s.server, false);
    s.dispatch();
    assert!(
        matches!(s.peer.grab.last(), Some(grab::Event::Modifiers {mods_depressed, ..}) if *mods_depressed != 0)
    );
    keyboard.unset_grab(&mut s.server);
    assert!(!s.seat.input_method().keyboard_grabbed());
    assert_eq!(s.server.grab_ends, 2);
    current.release();
    s.dispatch();
    assert_eq!(s.server.grab_ends, 2);
}
