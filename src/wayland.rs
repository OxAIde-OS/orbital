use std::{collections::HashMap, io, os::fd::AsRawFd, sync::Arc};

use event::EventQueue;
use orbclient::{Color, EventOption, rect::Rect};
use smithay::{
    backend::input::{Axis, ButtonState, KeyState, Keycode},
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_shm::Format,
    },
    utils::{SERIAL_COUNTER, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage,
            SurfaceAttributes, with_states,
        },
        output::{OutputHandler, OutputManagerState},
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            XdgToplevelSurfaceData,
        },
        shm::{ShmHandler, ShmState, with_buffer_contents},
    },
};
use smithay::{
    reexports::wayland_server::{
        BindError, Client, Display, ListeningSocket,
        backend::{ClientData, ClientId, DisconnectReason, InitError},
        protocol::{
            wl_buffer::WlBuffer, wl_callback::WlCallback, wl_seat::WlSeat, wl_surface::WlSurface,
        },
    },
    wayland::shm::BufferData,
};

use crate::{
    core::{Orbital, Source},
    window::WindowId,
};

#[derive(Default)]
struct WaylandClientData {
    compositor_state: CompositorClientState,
}

impl ClientData for WaylandClientData {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

pub struct WaylandState {
    pub(crate) compositor_state: CompositorState,
    pub(crate) shm_state: ShmState,
    pub(crate) xdg_shell_state: XdgShellState,
    pub(crate) data_device_state: DataDeviceState,
    pub(crate) seat_state: SeatState<Orbital>,
    pub(crate) seat: Seat<Orbital>,
    pub(crate) wl_windows: HashMap<WindowId, ToplevelSurface>,
    pub(crate) wl_callbacks: Vec<WlCallback>,
    pub(crate) last_buttons: (bool, bool, bool),
}

pub struct WaylandDisplay {
    display: Display<Orbital>,
    socket: ListeningSocket,
}

impl WaylandDisplay {
    pub fn new(width: u32, height: u32, scale: u32) -> io::Result<(Self, WaylandState)> {
        let display = Display::<Orbital>::new().map_err(|e| match e {
            InitError::Io(e) => e,
            InitError::NoWaylandLib => panic!("no wayland lib"),
        })?;
        let mut seat_state = SeatState::new();
        let dh = display.handle();
        let mut seat: Seat<Orbital> = seat_state.new_wl_seat(&dh, "orbital");
        seat.add_pointer();
        if let Err(err) = seat.add_keyboard(XkbConfig::default(), 200, 25) {
            eprintln!("wayland: add_keyboard failed: {err:?}");
        }
        {
            // TODO: use these variables?
            let _output_manager_state = OutputManagerState::new_with_xdg_output::<Orbital>(&dh);

            let output = Output::new(
                "orbital-0".to_string(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "Redox".to_string(),
                    model: "Orbital".to_string(),
                },
            );
            let mode = Mode {
                size: (width as i32, height as i32).into(),
                refresh: 60_000,
            };
            output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                Some(Scale::Integer(scale as i32)),
                Some((0, 0).into()),
            );
            output.set_preferred(mode);
            let _global = output.create_global::<Orbital>(&dh);
        }
        let state = WaylandState {
            compositor_state: CompositorState::new::<Orbital>(&dh),
            shm_state: ShmState::new::<Orbital>(&dh, vec![]),
            xdg_shell_state: XdgShellState::new::<Orbital>(&dh),
            data_device_state: DataDeviceState::new::<Orbital>(&dh),
            seat_state,
            wl_windows: HashMap::new(),
            wl_callbacks: Vec::new(),
            seat,
            last_buttons: (false, false, false),
        };
        let socket = ListeningSocket::bind_auto("wayland", 0..32).map_err(|e| match e {
            BindError::Io(e) => e,
            e => panic!("{}", e),
        })?;
        Ok((Self { display, socket }, state))
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.display.flush_clients()
    }

    pub fn bind(&mut self, event_queue: &EventQueue<Source>) -> io::Result<()> {
        if let Some(name) = self.socket.socket_name() {
            unsafe { std::env::set_var("WAYLAND_DISPLAY", name) };
        }
        event_queue.subscribe(
            self.socket.as_raw_fd() as usize,
            Source::WaylandSocket,
            event::EventFlags::READ,
        )?;
        event_queue.subscribe(
            self.display.backend().poll_fd().as_raw_fd() as usize,
            Source::WaylandDisplay,
            event::EventFlags::READ,
        )?;
        Ok(())
    }

    pub fn handle_socket(&mut self) -> io::Result<()> {
        while let Some(stream) = self.socket.accept()? {
            self.display
                .handle()
                .insert_client(stream, Arc::new(WaylandClientData::default()))
                .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub fn handle_display(&mut self, orbital: &mut Orbital) -> io::Result<()> {
        self.display.dispatch_clients(orbital)?;
        orbital.handle_after()?;

        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u32;
        for cb in orbital.wayland.wl_callbacks.drain(..) {
            cb.done(time);
        }

        self.display.flush_clients()?;
        Ok(())
    }
}

impl CompositorHandler for Orbital {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.wayland.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<WaylandClientData>()
            .unwrap()
            .compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        with_states(surface, |states| {
            let Some(&win_id) = states.data_map.get::<WindowId>() else {
                return;
            };

            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let current = attrs.current();

            self.wayland
                .wl_callbacks
                .extend(current.frame_callbacks.drain(..));

            if let Some(BufferAssignment::NewBuffer(buffer)) = current.buffer.take() {
                let mut buf_size = None;
                let _ = with_buffer_contents(&buffer, |ptr, len, spec| {
                    buf_size = Some((spec.width, spec.height));
                    let _ = self.handler.handle_window_resize(
                        win_id,
                        Some(spec.width as u32),
                        Some(spec.height as u32),
                    );
                    if let Ok(dst) = self.handler.handle_window_map(win_id, false) {
                        copy_shm_to_orbital(ptr, len, spec, dst);
                    }
                });
                buffer.release();

                let damages: Vec<Rect> = if let Some((bw, bh)) = buf_size {
                    let bounds = Rect::new(0, 0, bw as u32, bh as u32);
                    current
                        .damage
                        .drain(..)
                        .filter_map(|d| {
                            let (x, y, dw, dh) = match d {
                                Damage::Buffer(r) => (r.loc.x, r.loc.y, r.size.w, r.size.h),
                                Damage::Surface(r) => (r.loc.x, r.loc.y, r.size.w, r.size.h),
                            };
                            let r = bounds.intersection(&Rect::new(
                                x,
                                y,
                                dw.clamp(0, i32::MAX - x.max(0)) as u32,
                                dh.clamp(0, i32::MAX - y.max(0)) as u32,
                            ));
                            (!r.is_empty()).then_some(r)
                        })
                        .collect()
                } else {
                    current.damage.clear();
                    Vec::new()
                };

                let damage_opt = if damages.is_empty() {
                    None
                } else {
                    Some(damages)
                };
                let _ = self.handler.handle_window_sync(win_id, damage_opt);
            }
        });
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        let win_id = with_states(surface, |states| states.data_map.get::<WindowId>().copied());
        if let Some(id) = win_id {
            if self.wayland.wl_windows.remove(&id).is_some() {
                self.handler.handle_window_close(id);
            }
        }
    }
}

impl BufferHandler for Orbital {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for Orbital {
    fn shm_state(&self) -> &ShmState {
        &self.wayland.shm_state
    }
}

impl XdgShellHandler for Orbital {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.wayland.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        if let Ok(win_id) = self
            .handler // stubs to be replaced later by later events
            .handle_window_new(-1, -1, 640, 480, "art", String::new())
        {
            with_states(surface.wl_surface(), |states| {
                states.data_map.insert_if_missing(|| win_id);
            });
            self.wayland.wl_windows.insert(win_id, surface.clone());
        }
        surface.send_configure();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        let win_id = with_states(surface.wl_surface(), |states| {
            states.data_map.get::<WindowId>().copied()
        });
        if let Some(id) = win_id {
            self.wayland.wl_windows.remove(&id);
            self.handler.handle_window_close(id);
        }
    }

    fn new_popup(&mut self, _surface: PopupSurface, _positioner: PositionerState) {}
    fn grab(&mut self, _surface: PopupSurface, _seat: WlSeat, _serial: smithay::utils::Serial) {}
    fn reposition_request(
        &mut self,
        _surface: PopupSurface,
        _positioner: PositionerState,
        _token: u32,
    ) {
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        let (win_id, title) = with_states(surface.wl_surface(), |states| {
            let win_id = states.data_map.get::<WindowId>().copied();
            let title = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().unwrap().title.clone());
            (win_id, title)
        });

        if let (Some(id), Some(title)) = (win_id, title) {
            let _ = self.handler.handle_window_title(id, title);
        }
    }
}

impl SeatHandler for Orbital {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.wayland.seat_state
    }
}

impl SelectionHandler for Orbital {
    type SelectionUserData = ();
}

impl DataDeviceHandler for Orbital {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.wayland.data_device_state
    }
}

impl ClientDndGrabHandler for Orbital {}
impl ServerDndGrabHandler for Orbital {}
impl OutputHandler for Orbital {}

smithay::delegate_compositor!(Orbital);
smithay::delegate_shm!(Orbital);
smithay::delegate_xdg_shell!(Orbital);
smithay::delegate_seat!(Orbital);
smithay::delegate_data_device!(Orbital);
smithay::delegate_output!(Orbital);

impl Orbital {
    pub(crate) fn handle_wayland_events(&mut self) {
        if self.wayland.wl_windows.is_empty() {
            return;
        }

        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u32;

        let mut batch = Vec::new();
        for (&win_id, toplevel) in &self.wayland.wl_windows {
            if let Some(window) = self.handler.get_window_mut(win_id) {
                if !window.events.is_empty() {
                    let events: Vec<orbclient::Event> = window.events.drain(..).collect();
                    batch.push((toplevel.clone(), events));
                }
            }
        }

        let seat = self.wayland.seat.clone();
        let keyboard = seat.get_keyboard();
        let pointer = seat.get_pointer();

        for (toplevel, events) in batch {
            let surface = toplevel.wl_surface().clone();

            for event in events {
                let serial = SERIAL_COUNTER.next_serial();
                match event.to_option() {
                    EventOption::Quit(_) => {
                        toplevel.send_close();
                    }
                    // TODO: resizing currently doesn't work, it looks like conflicting
                    // with user resize, and the calculation is incorrect atleast in GTK.
                    EventOption::Resize(e) => {
                        toplevel.with_pending_state(|s| {
                            s.size = Some((e.width as i32, e.height as i32).into());
                        });
                        // TODO: track the serial?
                        toplevel.send_configure();
                    }
                    EventOption::Key(e) => {
                        if let Some(kb) = &keyboard {
                            let keycode = orbital_scancode_to_xkb(e.scancode);
                            let state = if e.pressed {
                                KeyState::Pressed
                            } else {
                                KeyState::Released
                            };
                            kb.input::<(), _>(self, keycode, state, serial, time, |_, _, _| {
                                FilterResult::Forward
                            });
                        }
                    }
                    EventOption::Mouse(e) => {
                        if let Some(ptr) = &pointer {
                            ptr.motion(
                                self,
                                Some((surface.clone(), (0.0, 0.0).into())),
                                &MotionEvent {
                                    location: (e.x as f64, e.y as f64).into(),
                                    serial,
                                    time,
                                },
                            );
                            ptr.frame(self);
                        }
                    }
                    EventOption::Button(e) => {
                        if let Some(ptr) = &pointer {
                            let prev = self.wayland.last_buttons;
                            let curr = (e.left, e.middle, e.right);
                            self.wayland.last_buttons = curr;

                            // evdev: BTN_LEFT, BTN_MIDDLE, BTN_RIGHT
                            let buttons = [
                                (0x110u32, prev.0, curr.0),
                                (0x112u32, prev.1, curr.1),
                                (0x111u32, prev.2, curr.2),
                            ];
                            let mut changed = false;
                            for (code, was, now) in buttons {
                                if was != now {
                                    changed = true;
                                    ptr.button(
                                        self,
                                        &ButtonEvent {
                                            button: code,
                                            state: if now {
                                                ButtonState::Pressed
                                            } else {
                                                ButtonState::Released
                                            },
                                            serial: SERIAL_COUNTER.next_serial(),
                                            time,
                                        },
                                    );
                                }
                            }
                            if changed {
                                ptr.frame(self);
                            }
                        }
                    }
                    EventOption::Scroll(e) => {
                        if let Some(ptr) = &pointer {
                            let mut frame = AxisFrame::new(time);
                            if e.y != 0 {
                                frame = frame.value(Axis::Vertical, -(e.y as f64) * 15.0);
                            }
                            if e.x != 0 {
                                frame = frame.value(Axis::Horizontal, (e.x as f64) * 15.0);
                            }
                            ptr.axis(self, frame);
                            ptr.frame(self);
                        }
                    }
                    EventOption::Focus(e) => {
                        toplevel.with_pending_state(|state| {
                            if e.focused {
                                state.states.set(xdg_toplevel::State::Activated);
                            } else {
                                state.states.unset(xdg_toplevel::State::Activated);
                            }
                        });
                        toplevel.send_configure();

                        if let Some(kb) = &keyboard {
                            let target = if e.focused {
                                Some(surface.clone())
                            } else {
                                None
                            };
                            kb.set_focus(self, target, serial);
                        }
                    }
                    EventOption::Hover(e) => {
                        if !e.entered {
                            // The motion function "take care" enter/motion/leave events
                            if let Some(ptr) = &pointer {
                                ptr.motion(
                                    self,
                                    None,
                                    &MotionEvent {
                                        location: (0.0, 0.0).into(),
                                        serial,
                                        time,
                                    },
                                );
                                ptr.frame(self);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn copy_shm_to_orbital(ptr: *const u8, len: usize, spec: BufferData, dst: &mut [Color]) {
    let (Ok(w), Ok(h), Ok(stride), Ok(offset)) = (
        usize::try_from(spec.width),
        usize::try_from(spec.height),
        usize::try_from(spec.stride),
        usize::try_from(spec.offset),
    ) else {
        return;
    };
    let (Some(row_bytes), Some(src_end), Some(dst_len)) = (
        w.checked_mul(4),
        h.checked_mul(stride).and_then(|n| offset.checked_add(n)),
        w.checked_mul(h),
    ) else {
        return;
    };
    if stride < row_bytes || src_end > len || dst_len > dst.len() {
        return;
    }

    // TODO: Allow orbclient::ImageRef from BufferData to avoid this
    unsafe {
        let src = ptr.add(offset);
        let dst = dst.as_mut_ptr().cast::<u8>();
        if stride == row_bytes {
            core::ptr::copy_nonoverlapping(src, dst, h * row_bytes);
        } else {
            for y in 0..h {
                core::ptr::copy_nonoverlapping(
                    src.add(y * stride),
                    dst.add(y * row_bytes),
                    row_bytes,
                );
            }
        }
    }

    // TODO: A way to disable window transparency flag to remove this
    if matches!(spec.format, Format::Xrgb8888) {
        for px in &mut dst[..dst_len] {
            px.data |= 0xFF00_0000;
        }
    }
}

// Copied from winit
fn orbital_scancode_to_xkb(scancode: u8) -> Keycode {
    let evdev: u32 = match scancode {
        // TODO: maybe remap these to match evdev
        orbclient::K_HOME => 102,
        orbclient::K_UP => 103,
        orbclient::K_PGUP => 104,
        orbclient::K_LEFT => 105,
        orbclient::K_RIGHT => 106,
        orbclient::K_END => 107,
        orbclient::K_DOWN => 108,
        orbclient::K_PGDN => 109,
        orbclient::K_DEL => 111,
        orbclient::K_SUPER => 125,
        other => other as u32,
    };
    Keycode::new(evdev + 8)
}
