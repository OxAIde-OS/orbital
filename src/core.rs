use std::{
    collections::{HashMap, VecDeque},
    io::{self, Write},
    mem,
    os::unix::io::{AsRawFd, FromRawFd},
    rc::Rc,
    slice,
    str::{self, FromStr},
};

use event::{EventQueue, user_data};
use graphics_ipc::DrmHandle;
use inputd::{ConsumerHandle, ConsumerHandleEvent};
use log::error;
use orbclient::{Color, Event, WindowDragKind, WindowFlags, rect::Rect};
use redox_scheme::{
    CallerCtx, OpenResult, RequestKind, Response, SignalBehavior, Socket,
    scheme::{IntoTag, Op, OpRead, OpWrite, SchemeState, SchemeSync, register_scheme_inner},
};
use syscall::EVENT_READ;
use syscall::{
    EACCES, EAGAIN, EBADF, ECANCELED, EINVAL, ENOSYS, EOPNOTSUPP, EWOULDBLOCK, flag::EventFlags,
    schemev2::NewFdFlags,
};

use crate::compositor::Compositor;
use crate::config::Config;
use crate::scheme::OrbitalScheme;
use crate::window::WindowId;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error")]
    IoError(#[from] io::Error),
    #[error("syscall error: {0}")]
    SyscallError(syscall::Error),
    #[error("system error")]
    LibredoxError(#[from] libredox::error::Error),
}
impl From<syscall::Error> for Error {
    fn from(err: syscall::Error) -> Self {
        Error::SyscallError(err)
    }
}

pub struct Properties<'a> {
    pub flags: WindowFlags,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub title: &'a str,
}

enum Handle {
    SchemeRoot,
    DisplaySize(usize),
    Window(WindowId),
    Clipboard(WindowId),
}

#[derive(Clone, Copy)]
struct DmabufMeta {
    slot: usize,
    w: u32,
    h: u32,
    fourcc: u32,
    stride: u32,
    offset: u32,
    modifier: u64,
}

pub struct Orbital {
    scheme: Socket,
    delayed: VecDeque<(CallerCtx, OpRead)>,
    /// B2: `X,P` presents whose reply waits for the frame that shows them (the client's throttle and
    /// the signal that the previous buffer is free).
    pending_present: Vec<(OpWrite, usize)>,
    /// A present was answered but its frame is not drawn yet: the next one waits for the draw.
    present_unshown: bool,

    /// Handle to "/scheme/input/consumer" to receive input events.
    input: ConsumerHandle,

    pub(crate) handler: OrbitalScheme,
    handles: HashMap<usize, Handle>,
    /// B2: layout announced by a `B` write, consumed by the sendfd that follows (per handle).
    dmabuf_meta: HashMap<usize, DmabufMeta>,
    next_id: usize,
    #[cfg(feature = "wayland")]
    pub(crate) wayland: crate::wayland::WaylandState,
    #[cfg(feature = "wayland")]
    pub(crate) wayland_display: Option<crate::wayland::WaylandDisplay>,
}

user_data! {
    pub enum Source {
        Scheme,
        Input,
        DisplayHandle,
        WaylandSocket,
        WaylandDisplay,
    }
}

/// Append a line to /tmp/orbital-error.log (and the normal log): Orbital's stderr is lost.
pub(crate) fn orbital_note(msg: &str) {
    error!("{msg}");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/orbital-error.log")
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// Append a line to a file (best effort).
pub(crate) fn orbital_file(path: &str, msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{msg}");
    }
}

/// Log which call failed before the error propagates.
fn octx<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> Result<T, E> {
    if let Err(e) = &r {
        orbital_note(&format!("orbital: main loop error in {what}: {e}"));
    }
    r
}

impl Orbital {
    /// Open an orbital display and connect to the scheme
    /// The VT inputd gave this Orbital (it numbers consumers in open order, so
    /// it is not necessarily the VT= the init script asked for).
    pub fn own_vt(&self) -> Option<usize> {
        let mut buf = [0u8; 256];
        let n = libredox::call::fpath(std::os::fd::AsRawFd::as_raw_fd(&self.input.event_handle()) as usize, &mut buf).ok()?;
        let path = std::str::from_utf8(&buf[..n]).ok()?;
        path.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
    }

    pub fn open_display(config: Rc<Config>) -> io::Result<Self> {
        let input_handle = ConsumerHandle::new_vt()?;

        let display = input_handle.open_display().map_err(|err| {
            error!("failed to open display: {}", err);
            err
        })?;

        let scheme = Socket::nonblock().map_err(|err| {
            error!("failed to create scheme: {}", err);
            err
        })?;

        let compositor = Compositor::new(DrmHandle::from_file(display)?)?;
        #[cfg(feature = "wayland")]
        let rect = compositor.screen_rect();

        let handler =
            OrbitalScheme::new(compositor, config).map_err(|err| io::Error::other(err))?;

        #[cfg(feature = "wayland")]
        let (display, wayland) =
            crate::wayland::WaylandDisplay::new(rect.width(), rect.height(), 1)?;

        Ok(Orbital {
            scheme,
            delayed: VecDeque::new(),
            input: input_handle,

            handler,
            pending_present: Vec::new(),
            present_unshown: false,
            handles: HashMap::new(),
            dmabuf_meta: HashMap::new(),
            next_id: 0,
            #[cfg(feature = "wayland")]
            wayland: wayland,
            #[cfg(feature = "wayland")]
            wayland_display: Some(display),
        })
    }

    /// Write a Packet to scheme I/O
    fn scheme_write(&self, response: Response) -> io::Result<()> {
        match self
            .scheme
            .write_response(response, SignalBehavior::Restart)
        {
            Ok(_) => Ok(()),
            // A client that went away (or whose handle is already gone) must
            // not take the whole desktop down: the response has no reader.
            Err(err)
                if matches!(
                    err.errno,
                    syscall::ENODEV
                        | syscall::EBADF
                        | syscall::ENOENT
                        | syscall::EPIPE
                        | syscall::ESRCH
                ) =>
            {
                log::warn!("orbital: dropped a response for a vanished client: {err}");
                Ok(())
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Start the main loop
    pub fn run(
        mut self,
        scheme_name: &str,
        login_cmd: &mut std::process::Command,
    ) -> Result<(), Error> {
        let event_queue = EventQueue::<Source>::new()?;

        //TODO: Figure out why rand: gets opened after this: libredox::call::setrens(0, 0)?;

        let scheme_fd = self.scheme.inner().raw();
        let input_fd = self.input.event_handle().as_raw_fd();

        let mut state = SchemeState::new();
        let cap_id = self.scheme_root()?;
        register_scheme_inner(&mut self.scheme, scheme_name, cap_id)?;

        unsafe {
            // FIXME remove DISPLAY env var once orbclient no longer depends on it
            std::env::set_var("DISPLAY", "orbital:99.0");

            std::env::set_var("ORBITAL_DISPLAY", format!("/scheme/{scheme_name}"))
        };

        #[cfg(feature = "wayland")]
        let mut wayland_display = self
            .wayland_display
            .take()
            .expect("wayland display missing");
        #[cfg(feature = "wayland")]
        let _ = wayland_display.bind(&event_queue);

        event_queue.subscribe(scheme_fd, Source::Scheme, event::EventFlags::READ)?;
        event_queue.subscribe(input_fd as usize, Source::Input, event::EventFlags::READ)?;
        event_queue.subscribe(
            self.handler.display_event_handle().as_raw_fd() as usize,
            Source::DisplayHandle,
            event::EventFlags::READ,
        )?;

        login_cmd.spawn()?;

        let mut display_fd = self.handler.display_event_handle().as_raw_fd() as usize;
        let mut event_iter =
            std::iter::from_fn(|| Some(event_queue.next_event())).map(|e| e.map(|e| e.user_data));
        let mut fake_input_event = None; // TODO: a hack
        let mut request_buf = Vec::with_capacity(16);

        'events: while let Some(event_res) = fake_input_event.take().or_else(|| event_iter.next()) {
            match octx(event_res, "event queue")? {
                Source::Scheme => {
                    loop {
                        match self
                            .scheme
                            .read_requests(&mut request_buf, SignalBehavior::Restart)
                        {
                            Ok(()) => (),
                            Err(err) => {
                                if err.errno == EWOULDBLOCK || err.errno == EAGAIN {
                                    continue 'events;
                                } else {
                                    orbital_note(&format!("orbital: scheme read_requests failed: {err}"));
                                    return Err(err.into());
                                }
                            }
                        }
                        if request_buf.is_empty() {
                            break 'events;
                        }
                        for request in request_buf.drain(..) {
                            let req = match request.kind() {
                                RequestKind::Call(req) => req,
                                RequestKind::OnClose { id } => {
                                    self.on_close(id);
                                    continue;
                                }
                                // B2: a client sends its dma-buf fd with sendfd; it must be answered
                                // (silently dropping it left the client blocked forever).
                                RequestKind::SendFd(req) => {
                                    let res = SchemeSync::on_sendfd(&mut self, &req);
                                    octx(self.scheme_write(Response::new(res, req)), "scheme_write(sendfd response)")?;
                                    continue;
                                }
                                // TODO: faster than search?
                                RequestKind::Cancellation(req) => {
                                    if let Some(idx) = self
                                        .delayed
                                        .iter()
                                        .position(|(_, op)| op.req_id() == req.id)
                                    {
                                        let (_, op) = self
                                            .delayed
                                            .remove(idx)
                                            .expect("already found at index");
                                        octx(self.scheme_write(Response::err(ECANCELED, op)), "scheme_write(ECANCELED)")?;
                                    }
                                    fake_input_event = Some(Ok(Source::Input));
                                    continue;
                                }
                                _ => continue, // TODO?
                            };
                            let caller_ctx = req.caller();
                            let op = match req.op() {
                                Ok(op) => op,
                                Err(req) => {
                                    octx(self.scheme_write(Response::err(EOPNOTSUPP, req)), "scheme_write(EOPNOTSUPP)")?;
                                    continue;
                                }
                            };
                            let op = match op {
                                Op::Write(w) if w.buf().starts_with(b"X,P,") => {
                                    match self.write(w.fd, w.buf(), w.offset, w.flags, &caller_ctx) {
                                        // One frame in flight: answer now unless the previous present is
                                        // still undrawn (then the reply waits for that draw).
                                        Ok(n) if self.present_unshown => self.pending_present.push((w, n)),
                                        Ok(n) => {
                                            self.present_unshown = true;
                                            octx(self.scheme_write(Response::new(Ok(n), w)), "scheme_write(present)")?;
                                        }
                                        Err(e) => octx(self.scheme_write(Response::new(Err(e), w)), "scheme_write(present error)")?,
                                    }
                                    continue;
                                }
                                op => op,
                            };
                            if let Op::Read(mut read_op) = op {
                                let should_delay = self.should_delay(read_op.fd);
                                let res = self.read(
                                    read_op.fd,
                                    read_op.buf(),
                                    // dont-care
                                    0,
                                    // dont-care
                                    0,
                                    &caller_ctx,
                                );
                                if should_delay && res == Ok(0) {
                                    self.delayed.push_back((caller_ctx, read_op));
                                } else {
                                    octx(self.scheme_write(Response::new(res, read_op)), "scheme_write(read response)")?;
                                }
                            } else {
                                let resp = op.handle_sync(caller_ctx, &mut self, &mut state);
                                octx(self.scheme_write(resp), "scheme_write(response)")?;
                            }
                        }
                        if let Err(e) = self.handle_after() { orbital_note(&format!("orbital: handle_after failed (continuing): {e}")); }
                    }
                }
                Source::Input => {
                    let mut events = [Event::new(); 16];
                    loop {
                        match octx(self.input.read_events(&mut events), "input read_events")? {
                            ConsumerHandleEvent::Events(&[]) => break,
                            ConsumerHandleEvent::Events(events) => {
                                let mut delayed_left = self.delayed.len();

                                while delayed_left > 0
                                    && let Some((ctx, mut read_op)) = self.delayed.pop_front()
                                {
                                    delayed_left -= 1;

                                    let should_delay = self.should_delay(read_op.fd);

                                    // TODO: deduplicate with the same code above
                                    let res = self.read(
                                        read_op.fd,
                                        read_op.buf(),
                                        // dont-care
                                        0,
                                        // dont-care
                                        0,
                                        &ctx,
                                    );
                                    if should_delay && res == Ok(0) {
                                        self.delayed.push_back((ctx, read_op));
                                    } else {
                                        octx(self.scheme_write(Response::new(res, read_op)), "scheme_write(read response)")?;
                                    }
                                }

                                self.handler.handle_input(events);
                            }
                            ConsumerHandleEvent::Handoff => {
                                // A new display took over this VT (e.g. a native GPU
                                // driver replacing the boot framebuffer): move to it.
                                match self.input.open_display() {
                                    Ok(display) => {
                                        let _ = event_queue.unsubscribe(display_fd);
                                        match self.handler.handoff(display) {
                                            Ok(()) => log::info!("orbital: handed off to a new display"),
                                            Err(err) => error!("orbital: handoff failed: {err}"),
                                        }
                                        display_fd =
                                            self.handler.display_event_handle().as_raw_fd() as usize;
                                        event_queue.subscribe(
                                            display_fd,
                                            Source::DisplayHandle,
                                            event::EventFlags::READ,
                                        )?;
                                    }
                                    Err(err) => error!("orbital: handoff: no display: {err}"),
                                }
                            }
                        }
                    }
                    if let Err(e) = self.handle_after() { orbital_note(&format!("orbital: handle_after failed (continuing): {e}")); }
                    #[cfg(feature = "wayland")]
                    octx(wayland_display.flush(), "wayland flush")?;
                }
                Source::DisplayHandle => {
                    self.handler.handle_display_event();
                    if let Err(e) = self.handle_after() { orbital_note(&format!("orbital: handle_after failed (continuing): {e}")); }
                }
                Source::WaylandSocket => {
                    #[cfg(feature = "wayland")]
                    let _ = wayland_display.handle_socket();
                }
                Source::WaylandDisplay => {
                    #[cfg(feature = "wayland")]
                    let _ = wayland_display.handle_display(&mut self);
                }
            }
        }

        //TODO: Cleanup and handle TODO
        Ok(())
    }
}
impl SchemeSync for Orbital {
    fn scheme_root(&mut self) -> syscall::Result<usize> {
        let new_id = self.next_id;
        self.handles.insert(new_id, Handle::SchemeRoot);
        self.next_id += 1;
        Ok(new_id)
    }
    fn openat(
        &mut self,
        dirfd: usize,
        path: &str,
        flags: usize,
        fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> syscall::Result<OpenResult> {
        let res = self.openat_impl(dirfd, path, flags, fcntl_flags, ctx);
        if std::path::Path::new("/etc/orbital-keytrace").exists() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/orbital-open.log")
            {
                let _ = writeln!(
                    f,
                    "openat dirfd {} path {:?} flags {:#x} from pid {} uid {} gid {} -> {:?}",
                    dirfd,
                    path,
                    flags,
                    ctx.pid,
                    ctx.uid,
                    ctx.gid,
                    res.as_ref().map(|_| "ok").map_err(|e| e.to_string())
                );
            }
        }
        res
    }
    fn dup(&mut self, id: usize, buf: &[u8], _ctx: &CallerCtx) -> syscall::Result<OpenResult> {
        let Some(&Handle::Window(id) | &Handle::Clipboard(id)) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        if buf == b"clipboard" {
            //TODO: implement better clipboard mechanism
            let new_id = self.next_id;
            self.handles.insert(new_id, Handle::Clipboard(id));
            self.next_id += 1;
            Ok(OpenResult::ThisScheme {
                number: new_id,
                flags: NewFdFlags::POSITIONED,
            })
        } else {
            Err(syscall::Error::new(EINVAL))
        }
    }
    fn read(
        &mut self,
        id: usize,
        buf: &mut [u8],
        offset: u64,
        _flags: u32,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        let Some(handle) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        //TODO: implement better clipboard mechanism
        let id = match *handle {
            Handle::Clipboard(id) => return self.handler.handle_clipboard_read(id, offset, buf),
            Handle::Window(id) => id,
            Handle::SchemeRoot | Handle::DisplaySize(_) => return Err(syscall::Error::new(EBADF)),
        };

        let slice: &mut [Event] = unsafe {
            slice::from_raw_parts_mut(
                buf.as_mut_ptr() as *mut Event,
                buf.len() / mem::size_of::<Event>(),
            )
        };
        let n = self.handler.handle_window_read(id, slice)?;
        Ok(n * mem::size_of::<Event>())
    }
    fn write(
        &mut self,
        id: usize,
        buf: &[u8],
        offset: u64,
        _flags: u32,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        let Some(handle) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        let hid = id;
        //TODO: implement better clipboard mechanism
        let id = match *handle {
            Handle::Clipboard(id) => return self.handler.handle_clipboard_write(id, offset, buf),
            Handle::Window(id) => id,
            Handle::SchemeRoot | Handle::DisplaySize(_) => return Err(syscall::Error::new(EBADF)),
        };

        if let Ok(msg) = str::from_utf8(buf) {
            let (kind, data) = {
                let mut parts = msg.splitn(2, ',');
                let kind = parts.next().unwrap_or("");
                let data = parts.next().unwrap_or("");
                (kind, data)
            };
            match kind {
                "A" => match data {
                    "0" => {
                        self.handler.handle_window_async(id, false)?;
                        Ok(buf.len())
                    }
                    "1" => {
                        self.handler.handle_window_async(id, true)?;
                        Ok(buf.len())
                    }
                    _ => Err(syscall::Error::new(EINVAL)),
                },
                "D" => {
                    let Ok(mode) = WindowDragKind::from_str(data) else {
                        return Err(syscall::Error::new(EINVAL));
                    };
                    self.handler.handle_window_drag(id, mode)?;
                    Ok(buf.len())
                }
                "F" => {
                    let mut parts = data.split(',');
                    let flags = parts.next().unwrap_or("");
                    let value = match parts.next().unwrap_or("") {
                        "0" => false,
                        "1" => true,
                        _ => return Err(syscall::Error::new(EINVAL)),
                    };
                    let Ok(flags) = WindowFlags::from_str(flags) else {
                        return Err(syscall::Error::new(EINVAL));
                    };
                    for flag in flags {
                        self.handler.handle_window_set_flag(id, flag, value)?;
                    }
                    Ok(buf.len())
                }
                // B2 dma-buf windows, "X,<cmd>": "X,B,slot,w,h,fourcc,stride,offset,modifier" announces a buffer
                // whose fd follows as a sendfd on this handle; "X,R" drops all buffers; "X,P,slot,alpha" presents one.
                "X" => {
                    if !self.handler.gpu_active() {
                        return Err(syscall::Error::new(ENOSYS));
                    }
                    let (sub, rest) = data.split_once(',').unwrap_or((data, ""));
                    let num: Vec<u64> = rest.split(',').filter(|v| !v.is_empty()).map(|v| v.trim().parse().unwrap_or(u64::MAX)).collect();
                    match (sub, num.as_slice()) {
                        ("B", &[slot, w, h, fourcc, stride, offset, modifier])
                            if slot < 8 && w > 0 && h > 0 && w < 16384 && h < 16384 && fourcc < u64::from(u32::MAX) && stride < u64::from(u32::MAX) && offset < u64::from(u32::MAX) =>
                        {
                            self.dmabuf_meta.insert(hid, DmabufMeta { slot: slot as usize, w: w as u32, h: h as u32, fourcc: fourcc as u32, stride: stride as u32, offset: offset as u32, modifier });
                            Ok(buf.len())
                        }
                        ("R", _) => {
                            self.dmabuf_meta.remove(&hid);
                            self.handler.handle_window_dmabuf_reset(id)?;
                            Ok(buf.len())
                        }
                        ("P", &[slot, alpha]) if slot < 8 => {
                            self.handler.handle_window_dmabuf_present(id, slot as usize, alpha != 0)?;
                            Ok(buf.len())
                        }
                        _ => Err(syscall::Error::new(EINVAL)),
                    }
                }
                "M" => match data {
                    "C,0" => {
                        self.handler.handle_window_mouse_cursor(id, false)?;
                        Ok(buf.len())
                    }
                    "C,1" => {
                        self.handler.handle_window_mouse_cursor(id, true)?;
                        Ok(buf.len())
                    }
                    "G,0" => {
                        self.handler.handle_window_mouse_grab(id, false)?;
                        Ok(buf.len())
                    }
                    "G,1" => {
                        self.handler.handle_window_mouse_grab(id, true)?;
                        Ok(buf.len())
                    }
                    "R,0" => {
                        self.handler.handle_window_mouse_relative(id, false)?;
                        Ok(buf.len())
                    }
                    "R,1" => {
                        self.handler.handle_window_mouse_relative(id, true)?;
                        Ok(buf.len())
                    }
                    _ => Err(syscall::Error::new(EINVAL)),
                },
                "P" => {
                    let mut parts = data.split(',');
                    let x = parts.next().unwrap_or("").parse::<i32>().ok();
                    let y = parts.next().unwrap_or("").parse::<i32>().ok();

                    self.handler.handle_window_position(id, x, y)?;

                    Ok(buf.len())
                }
                "S" => {
                    let mut parts = data.split(',');
                    let w = parts.next().unwrap_or("").parse::<u32>().ok();
                    let h = parts.next().unwrap_or("").parse::<u32>().ok();

                    self.handler.handle_window_resize(id, w, h)?;

                    Ok(buf.len())
                }
                "T" => {
                    self.handler.handle_window_title(id, data.to_string())?;

                    Ok(buf.len())
                }
                "Y" => {
                    let mut parts = data.split(',').peekable();
                    let mut damages = Vec::new();
                    while parts.peek().is_some() {
                        let x = parts.next().unwrap_or("").parse::<i32>().unwrap_or(0);
                        let y = parts.next().unwrap_or("").parse::<i32>().unwrap_or(0);
                        let w = parts.next().unwrap_or("").parse::<u32>().unwrap_or(0);
                        let h = parts.next().unwrap_or("").parse::<u32>().unwrap_or(0);
                        damages.push(Rect::new(x, y, w, h));
                    }
                    self.handler.handle_window_sync(id, Some(damages))?;

                    Ok(buf.len())
                }
                _ => Err(syscall::Error::new(EINVAL)),
            }
        } else {
            Err(syscall::Error::new(EINVAL))
        }
    }
    fn fevent(
        &mut self,
        id: usize,
        _flags: EventFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<EventFlags> {
        let Some(&Handle::Window(id) | &Handle::Clipboard(id)) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        self.handler
            .handle_window_clear_notified(id)
            .and(Ok(EventFlags::empty()))
    }
    /*
    fn fmap(&mut self, id: usize, map: &syscall::Map) -> syscall::Result<usize> {
        let page_size = 4096;
        let map_pages = (map.offset + map.size + page_size - 1)/page_size;
        let data = self.handler.handle_window_map(&mut self.orb, id)?;
        let data_addr = data.as_mut_ptr() as usize;
        let data_size = data.len() * mem::size_of::<Color>();
        // Do not allow leaking data before or after window to the user
        if data_addr & (page_size - 1) == 0 && map_pages * page_size <= data_size {
            let address = data_addr + map.offset;
            self.orb.maps.insert(address, (id, map.size));
            Ok(address)
        } else {
            self.handler.handle_window_unmap(&mut self.orb, id)?;
            Err(syscall::Error::new(EINVAL))
        }
    }
    fn funmap(&mut self, address: usize, size: usize) -> syscall::Result<usize> {
        match self.orb.maps.remove(&address) {
            Some((id, map_size)) => {
                if size != map_size {
                    log::warn!("orbital: mapping 0x{:x} has size {} instead of {}", address, map_size, size);
                }
                self.handler.handle_window_unmap(&mut self.orb, id)?;
            },
            None => {
                error!("failed to found mapping 0x{:x}", address);
            }
        }
        Ok(0)
    }
    */
    fn fpath(&mut self, id: usize, mut buf: &mut [u8], _ctx: &CallerCtx) -> syscall::Result<usize> {
        match self.handles.get(&id) {
            Some(&Handle::DisplaySize(display)) => {
                let (width, height, scale) = self.handler.display_size(display);
                let original_len = buf.len();
                let _ = write!(buf, "orbital:99.{display}/{}/{}/{}", width, height, scale);
                Ok(original_len - buf.len())
            }
            Some(&Handle::Window(id) | &Handle::Clipboard(id)) => {
                let props = self.handler.handle_window_properties(id)?;
                let original_len = buf.len();
                #[allow(clippy::write_literal)] // TODO: Z order
                let _ = write!(
                    buf,
                    "{}/{}/{}/{}/{}/{}",
                    props.flags, props.x, props.y, props.width, props.height, props.title
                );
                Ok(original_len - buf.len())
            }
            _ => Err(syscall::Error::new(EBADF)),
        }
    }
    fn fsync(&mut self, id: usize, _ctx: &CallerCtx) -> syscall::Result<()> {
        let Some(&Handle::Window(id) | &Handle::Clipboard(id)) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        self.handler.handle_window_sync(id, None)
    }
    fn mmap_prep(
        &mut self,
        id: usize,
        _offset: u64,
        size: usize,
        _flags: syscall::MapFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<usize> {
        let Some(&Handle::Window(id) | &Handle::Clipboard(id)) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        //TODO: handle offset, flags?
        let data = self.handler.handle_window_map(id, true)?;

        if size > data.len() * core::mem::size_of::<Color>() {
            return Err(syscall::Error::new(EINVAL));
        }

        Ok(data.as_mut_ptr() as usize)
    }
    fn on_sendfd(&mut self, sendfd_request: &redox_scheme::SendFdRequest) -> syscall::Result<usize> {
        let hid = sendfd_request.id();
        let Some(&Handle::Window(id)) = self.handles.get(&hid) else {
            return Err(syscall::Error::new(EBADF));
        };
        let Some(meta) = self.dmabuf_meta.remove(&hid) else {
            return Err(syscall::Error::new(EINVAL));
        };
        let mut fds = [usize::MAX];
        sendfd_request.obtain_fd(&self.scheme, syscall::FobtainFdFlags::empty(), &mut fds)?;
        // Close the received fd once the import is done (EGL dups what it keeps).
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0] as i32) };
        self.handler.handle_window_dmabuf_attach(
            id,
            meta.slot,
            std::os::fd::AsRawFd::as_raw_fd(&owned),
            meta.w,
            meta.h,
            meta.fourcc,
            meta.stride,
            meta.offset,
            meta.modifier,
        )?;
        Ok(1)
    }
    fn munmap(
        &mut self,
        id: usize,
        _offset: u64,
        _size: usize,
        _flags: syscall::MunmapFlags,
        _ctx: &CallerCtx,
    ) -> syscall::Result<()> {
        let Some(&Handle::Window(id) | &Handle::Clipboard(id)) = self.handles.get(&id) else {
            return Err(syscall::Error::new(EBADF));
        };
        //TODO: handle offset, size, flags?
        self.handler.handle_window_unmap(id)?;

        Ok(())
    }
}
impl Orbital {
    fn should_delay(&self, id: usize) -> bool {
        if let Some(handle) = self.handles.get(&id) {
            match *handle {
                Handle::Clipboard(id) | Handle::Window(id) => self.handler.should_delay(id),
                Handle::SchemeRoot | Handle::DisplaySize(_) => false,
            }
        } else {
            false
        }
    }

    fn on_close(&mut self, id: usize) {
        let hid_closed = id;
        let Some(handle) = self.handles.remove(&id) else {
            return;
        };
        //TODO: implement better clipboard mechanism
        match handle {
            Handle::Clipboard(_id) => {}
            Handle::Window(id) => {
                self.dmabuf_meta.remove(&hid_closed);
                self.handler.handle_window_close(id)
            }
            Handle::SchemeRoot | Handle::DisplaySize(_) => {}
        };
    }

    /// Called after a batch of any events have been handled
    pub(crate) fn handle_after(&mut self) -> io::Result<()> {
        for (handle_id, handle) in &self.handles {
            let crate::core::Handle::Window(window_id) = *handle else {
                continue;
            };

            let window = self.handler.get_window_mut(window_id).unwrap();
            if !window.events.is_empty() {
                if !window.notified_read || window.asynchronous {
                    window.notified_read = true;

                    self.scheme_write(Response::post_fevent(*handle_id, EVENT_READ.bits()))?;
                }
            } else {
                window.notified_read = false;
            }
        }

        #[cfg(feature = "wayland")]
        self.handle_wayland_events();

        self.handler.redraw();
        // The frame that shows the presented buffers is drawn (and finished: gpu.end() is a glFinish):
        // answer the presents, which tells the clients the previous buffer is free.
        self.present_unshown = false;
        for (w, n) in std::mem::take(&mut self.pending_present) {
            self.scheme_write(Response::new(Ok(n), w))?;
        }
        Ok(())
    }
}

impl Orbital {
    fn openat_impl(
        &mut self,

        dirfd: usize,
        path: &str,
        _flags: usize,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> syscall::Result<OpenResult> {
        {
            let Some(handle) = self.handles.get(&dirfd) else {
                return Err(syscall::Error::new(EBADF));
            };
            if !matches!(handle, Handle::SchemeRoot) {
                return Err(syscall::Error::new(EACCES));
            }
        }

        // FIXME remove once orbclient no longer depends on the DISPLAY env var
        if let Some(display) = path.strip_prefix("99.") {
            let display = display.parse().map_err(|_| syscall::Error::new(EINVAL))?;
            if display >= self.handler.display_count() {
                return Err(syscall::Error::new(EINVAL));
            }

            let new_id = self.next_id;
            self.handles.insert(new_id, Handle::DisplaySize(display));
            self.next_id += 1;
            return Ok(OpenResult::ThisScheme {
                number: new_id,
                flags: NewFdFlags::empty(),
            });
        }

        let mut parts = path.split('/');

        let path_first_char = path.chars().nth(0).unwrap_or('\0');
        let flags = if path_first_char.is_ascii_digit() || path_first_char == '-' {
            // to handle case like `/scheme/orbital//` being assumed as one slash
            ""
        } else {
            parts.next().unwrap_or("")
        };

        let x = parts.next().unwrap_or("").parse::<i32>().unwrap_or(0);
        let y = parts.next().unwrap_or("").parse::<i32>().unwrap_or(0);
        let width = parts.next().unwrap_or("").parse::<u32>().unwrap_or(0);
        let height = parts.next().unwrap_or("").parse::<u32>().unwrap_or(0);

        let mut title = parts.next().unwrap_or("").to_string();
        for part in parts {
            title.push('/');
            title.push_str(part);
        }

        let id = self
            .handler
            .handle_window_new(x, y, width, height, flags, title)?;
        let new_id = self.next_id;
        self.handles.insert(new_id, Handle::Window(id));
        self.next_id += 1;
        Ok(OpenResult::ThisScheme {
            number: new_id,
            flags: NewFdFlags::empty(),
        })
    }
}
