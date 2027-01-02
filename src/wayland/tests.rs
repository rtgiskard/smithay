//! Exercise both sides of the protocol over a local socket, without a display server.
use std::{os::unix::net::UnixStream, sync::Arc};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_compositor::WlCompositor, wl_registry, wl_surface},
};
use wayland_server::{Client, Display, backend::ClientData, protocol::wl_surface::WlSurface};

use super::{
    buffer::BufferHandler,
    compositor::with_states,
    shell::wlr_layer::{
        Layer, LayerSurface, LayerSurfaceCachedState, WlrLayerShellHandler, WlrLayerShellState,
    },
    single_pixel_buffer::SinglePixelBufferState,
};
use crate::{
    input::{SeatHandler, SeatState},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        pointer_constraints::PointerConstraintsHandler,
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

delegate_noop!(Peer: ignore WlCompositor);
delegate_noop!(Peer: ignore wl_surface::WlSurface);
delegate_noop!(Peer: ignore ZwlrLayerShellV1);
delegate_noop!(Peer: ignore ZwlrLayerSurfaceV1);
delegate_noop!(Peer: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(Peer: ignore wayland_client::protocol::wl_buffer::WlBuffer);

struct Server {
    compositor: CompositorState,
    layers: WlrLayerShellState,
    seats: SeatState<Self>,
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

struct Session {
    display: Display<Server>,
    server: Server,
    connection: Connection,
    queue: EventQueue<Peer>,
    peer: Peer,
    registry: wl_registry::WlRegistry,
}

impl Session {
    fn new() -> Self {
        let display = Display::new().unwrap();
        let mut dh = display.handle();
        let server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            layers: WlrLayerShellState::new::<Server>(&dh),
            seats: SeatState::new(),
        };
        SinglePixelBufferState::new::<Server>(&dh);
        let (socket, peer) = UnixStream::pair().unwrap();
        dh.insert_client(socket, Arc::new(Data(Default::default())))
            .unwrap();
        let connection = Connection::from_socket(peer).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        let mut session = Self {
            display,
            server,
            connection,
            queue,
            peer: Peer::default(),
            registry,
        };
        session.dispatch();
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
