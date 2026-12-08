use drm::buffer::{Buffer as _, DrmFourcc};
use drm::control::connector::{self, State};
use drm::control::dumbbuffer::{DumbBuffer, DumbMapping};
use drm::control::{ClipRect, Device as _, crtc, framebuffer};
use drm::{ClientCapability, Device as _, DriverCapability};
use drm_ffi::DRM_PLANE_TYPE_CURSOR;
use graphics_ipc::redox_uapi_exts::REDOX_DRM_CLIENT_CAP_HOTPLUG_EVENTS;
use graphics_ipc::{CpuBackedBuffer, DrmHandle, RedoxDrmEvent};
use log::error;
use orbclient::image::{Image, ImageRef, ImageRoiMut};
use orbclient::rect::{Rect, RectEdge};
use orbclient::{Color, Renderer};
use std::mem;
use std::os::fd::{AsFd, BorrowedFd};
use std::{convert::TryInto, io, slice};

pub const SCALE_BASELINE: u32 = 160;

struct V2DisplayMap {
    fb: framebuffer::Handle,
    connector: connector::Handle,
    crtc: crtc::Handle,
    buffer: CpuBackedBuffer,
}

impl V2DisplayMap {
    fn new(
        display_handle: &DrmHandle,
        connector: connector::Handle,
        connector_info: connector::Info,
    ) -> io::Result<Self> {
        let mode = connector_info.modes()[0];
        let (width, height) = mode.size();

        // FIXME do something smarter that avoids conflicts
        let crtc = display_handle.resource_handles().unwrap().filter_crtcs(
            display_handle
                .get_encoder(connector_info.encoders()[0])
                .unwrap()
                .possible_crtcs(),
        )[0];

        let buffer = CpuBackedBuffer::new(
            display_handle,
            (width.into(), height.into()),
            DrmFourcc::Argb8888,
            32,
        )?;
        let fb = display_handle.add_framebuffer(buffer.buffer(), 32, 32)?;
        log::info!("CPU display buffer: fb {fb:?}");

        display_handle.set_crtc(crtc, Some(fb), (0, 0), &[connector], Some(mode))?;

        Ok(Self {
            fb,
            connector,
            crtc,
            buffer,
        })
    }

    fn resize_if_necessary(&mut self, display_handle: &DrmHandle) -> io::Result<bool> {
        let connector_info = display_handle.get_connector(self.connector, true).unwrap();

        let mode = connector_info.modes()[0];
        let (width, height) = mode.size();

        if (u32::from(width), u32::from(height)) == self.buffer.buffer().size() {
            return Ok(false);
        }

        let new_buffer = CpuBackedBuffer::new(
            display_handle,
            (u32::from(mode.size().0), u32::from(mode.size().1)),
            DrmFourcc::Argb8888,
            32,
        )?;
        let new_fb = display_handle.add_framebuffer(new_buffer.buffer(), 32, 32)?;

        let old_buffer = mem::replace(&mut self.buffer, new_buffer);
        old_buffer.destroy(display_handle)?;

        let old_fb = mem::replace(&mut self.fb, new_fb);
        display_handle.set_crtc(
            self.crtc,
            Some(self.fb),
            (0, 0),
            &[self.connector],
            Some(mode),
        )?;
        let _ = display_handle.destroy_framebuffer(old_fb);

        Ok(true)
    }

    fn image_mut(&mut self) -> ImageRef<'_> {
        let (width, height) = self.buffer.buffer().size();
        let display_slice = unsafe {
            slice::from_raw_parts_mut(
                self.buffer.shadow_buf().as_mut_ptr() as *mut Color,
                (width * height) as usize,
            )
        };
        ImageRef::from_data(width, height, display_slice)
    }
}

/// A buffer from another device (a dma-buf), as the drm crate wants it.
struct ExternalBuffer {
    size: (u32, u32),
    pitch: u32,
    handle: drm::buffer::Handle,
}

impl drm::buffer::Buffer for ExternalBuffer {
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn format(&self) -> DrmFourcc {
        DrmFourcc::Xrgb8888
    }
    fn pitch(&self) -> u32 {
        self.pitch
    }
    fn handle(&self) -> drm::buffer::Handle {
        self.handle
    }
}

struct CursorMap {
    buffer: DumbBuffer,
    mapping: DumbMapping<'static>,
}

impl CursorMap {
    fn new(display_handle: &DrmHandle, width: u32, height: u32) -> io::Result<Self> {
        let mut buffer =
            display_handle.create_dumb_buffer((width, height), DrmFourcc::Argb8888, 32)?;

        let map = display_handle.map_dumb_buffer(&mut buffer)?;
        let map = unsafe { mem::transmute::<DumbMapping<'_>, DumbMapping<'static>>(map) };

        Ok(Self {
            buffer,
            mapping: map,
        })
    }

    fn image_mut(&mut self) -> ImageRef<'_> {
        let (width, height) = self.buffer.size();
        let display_slice = unsafe {
            slice::from_raw_parts_mut(
                self.mapping.as_mut_ptr() as *mut Color,
                (width * height) as usize,
            )
        };
        ImageRef::from_data(width, height, display_slice)
    }
}

pub(super) struct Displays {
    pub(super) display_handle: DrmHandle,
    supports_hw_cursor: bool,
    pub(super) displays: Vec<Display>,
    /// Further connected outputs (e.g. the SP3's mini DisplayPort): they
    /// mirror the primary display (GPU compositing only).
    pub(super) extra: Vec<ExtraOutput>,
}

/// A connected output that mirrors the primary display.
#[derive(Clone)]
pub(super) struct ExtraOutput {
    pub connector: connector::Handle,
    pub name: String,
    pub mode: drm::control::Mode,
}

impl ExtraOutput {
    pub fn size(&self) -> (u32, u32) {
        let (w, h) = self.mode.size();
        (u32::from(w), u32::from(h))
    }

    /// A CRTC for this output that is not in `taken`.
    pub fn pick_crtc(&self, handle: &DrmHandle, taken: &[crtc::Handle]) -> io::Result<crtc::Handle> {
        let info = handle.get_connector(self.connector, false)?;
        let res = handle.resource_handles()?;
        let mut possible = Vec::new();
        for enc in info.encoders() {
            if let Ok(e) = handle.get_encoder(*enc) {
                possible.extend(res.filter_crtcs(e.possible_crtcs()));
            }
        }
        possible
            .into_iter()
            .find(|c| !taken.contains(c))
            .ok_or_else(|| io::Error::other("no free CRTC for the mirror output"))
    }

    pub fn import_dmabuf(&self, handle: &DrmHandle, fd: BorrowedFd<'_>, pitch: u32) -> io::Result<framebuffer::Handle> {
        let size = self.size();
        let bo = handle.prime_fd_to_buffer(fd)?;
        handle.add_framebuffer(&ExternalBuffer { size, pitch, handle: bo }, 24, 32)
    }

    pub fn show(&self, handle: &DrmHandle, crtc: crtc::Handle, fb: framebuffer::Handle) -> io::Result<()> {
        handle.set_crtc(crtc, Some(fb), (0, 0), &[self.connector], Some(self.mode))
    }
}

impl Displays {
    pub(super) fn new(display_handle: DrmHandle) -> io::Result<Self> {
        display_handle.set_client_capability(ClientCapability::UniversalPlanes, true)?;
        // It is fine if this returns an error. It means either there is no support for hardware
        // cursors, or we are not in a virtualized environment and thus don't need to set the cursor
        // hotspot.
        // FIXME technically CursorPlaneHotspot needs Atomic, but we don't support that yet
        let _ = display_handle.set_client_capability(ClientCapability::CursorPlaneHotspot, true);

        drm_ffi::set_capability(
            display_handle.as_fd(),
            u64::from(REDOX_DRM_CLIENT_CAP_HOTPLUG_EVENTS),
            true,
        )
        .unwrap();

        // NOTE: This assumes either all CRTCs have a cursor plane or none have one
        let hw_cursor = if display_handle
            .plane_handles()
            .unwrap()
            .iter()
            .any(|&plane| {
                display_handle
                    .get_properties(plane)
                    .unwrap()
                    .iter()
                    .any(|(&prop, &val)| {
                        let prop = display_handle.get_property(prop).unwrap();
                        prop.name() == c"type" && val == u64::from(DRM_PLANE_TYPE_CURSOR)
                    })
            }) {
            let cursor_width = display_handle
                .get_driver_capability(DriverCapability::CursorHeight)
                .unwrap();
            let cursor_height = display_handle
                .get_driver_capability(DriverCapability::CursorWidth)
                .unwrap();
            // We only support 64x64 cursors currently
            Some((cursor_width, cursor_height))
        } else {
            None
        };

        let mut connected = Vec::new();
        for &connector in display_handle
            .resource_handles()
            .unwrap()
            .connectors()
            .iter()
        {
            let connector_info = display_handle.get_connector(connector, true)?;
            let probe_msg = format!(
                "probe: connector {:?} {:?}: {:?}, {} modes{}",
                connector,
                connector_info.interface(),
                connector_info.state(),
                connector_info.modes().len(),
                connector_info
                    .modes()
                    .first()
                    .map(|m| format!(", first {}x{}@{}", m.size().0, m.size().1, m.vrefresh()))
                    .unwrap_or_default()
            );
            log::info!("{probe_msg}");
            crate::core::orbital_file("/tmp/orbital-gpu.log", &probe_msg);
            if connector_info.state() == State::Connected && !connector_info.modes().is_empty() {
                connected.push((connector, connector_info));
            }
        }
        // The internal panel is the primary display (login, focus, GPU
        // compositing); other outputs mirror it.
        connected.sort_by_key(|(_, info)| {
            !matches!(
                info.interface(),
                connector::Interface::EmbeddedDisplayPort | connector::Interface::LVDS | connector::Interface::DSI
            )
        });

        let mut displays: Vec<Display> = vec![];
        let mut extra = Vec::new();
        for (connector, connector_info) in connected {
            if displays.is_empty() {
                displays.push(Display::new(
                    0,
                    0,
                    &display_handle,
                    connector,
                    connector_info,
                    hw_cursor,
                )?);
            } else {
                extra.push(ExtraOutput {
                    connector,
                    name: format!("{:?}", connector_info.interface()),
                    mode: connector_info.modes()[0],
                });
            }
        }
        for e in &extra {
            let (w, h) = e.size();
            let m = format!("mirror output {:?} {}: {}x{}", e.connector, e.name, w, h);
            log::info!("{m}");
            crate::core::orbital_file("/tmp/orbital-gpu.log", &m);
        }

        if displays.is_empty() {
            // A display scheme without a connected output (a GPU driver that claimed a GPU with
            // no panel): fail cleanly instead of panicking later on displays()[0].
            return Err(io::Error::other("the display has no connected output"));
        }

        Ok(Displays {
            display_handle,
            supports_hw_cursor: hw_cursor.is_some(),
            displays,
            extra,
        })
    }

    pub(super) fn event_handle(&self) -> BorrowedFd<'_> {
        self.display_handle.as_fd()
    }

    pub(super) fn handle_display_event(&mut self) -> io::Result<bool> {
        let mut any_resized = false;
        for event in self.display_handle.redox_receive_events()? {
            match event {
                RedoxDrmEvent::RedoxConnectorHotplug(event) => {
                    // FIXME handle connecting and disconnecting displays
                    for display in &mut self.displays {
                        if event.connector == display.map.connector.into() {
                            any_resized |= display.resize_if_necessary(&mut self.display_handle);
                        }
                    }
                }
                RedoxDrmEvent::Vblank(_)
                | RedoxDrmEvent::PageFlip(_)
                | RedoxDrmEvent::Unknown(_) => todo!(),
            }
        }
        Ok(any_resized)
    }

    pub(crate) fn displays(&self) -> &[Display] {
        &self.displays
    }

    pub(super) fn supports_hw_cursor(&self) -> bool {
        self.supports_hw_cursor
    }
}

pub struct Display {
    x: i32,
    y: i32,
    scale: u32,
    factored_scale: u32,
    map: V2DisplayMap,
    cursor_map: Option<CursorMap>,
}

impl Display {
    fn new(
        x: i32,
        y: i32,
        display_handle: &DrmHandle,
        connector: connector::Handle,
        connector_info: connector::Info,
        hw_cursor: Option<(u64, u64)>,
    ) -> io::Result<Self> {
        let map = V2DisplayMap::new(display_handle, connector, connector_info)?;
        let (width, height) = map.buffer.buffer().size();
        let cursor_map = hw_cursor
            .map(|(width, height)| CursorMap::new(&display_handle, width as u32, height as u32))
            .transpose()?;
        let scale = Self::calculate_scale(height as u32);
        let factored_scale = Self::calculate_factored(height as u32);

        log::info!("Display at {}, {}, {}, {}", x, y, width, height);

        Ok(Self {
            x,
            y,
            scale,
            factored_scale,
            map,
            cursor_map,
        })
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    pub fn factored_scale(&self) -> u32 {
        self.factored_scale
    }

    /// Non-fractional scaling (e.g. 1600px -> 2x, 3200px -> 3x)
    /// used for orbital elements
    fn calculate_scale(height: u32) -> u32 {
        height / 1600 + 1
    }

    /// Fractional scaling (e.g. 1600px -> 1.5x, 2400px -> 2x, 3200px -> 2.5x)
    /// used for windows that implements scalable
    fn calculate_factored(height: u32) -> u32 {
        const BASELINE_OFFSET: u32 = SCALE_BASELINE * 5;
        if height < BASELINE_OFFSET {
            return SCALE_BASELINE;
        }
        SCALE_BASELINE + ((height - BASELINE_OFFSET) / 10)
    }

    pub fn rect(&mut self, rect: &Rect, color: Color) {
        let x = self.x;
        let y = self.y;
        self.map.image_mut().rect(
            rect.left() - x,
            rect.top() - y,
            rect.width().try_into().unwrap_or(0),
            rect.height().try_into().unwrap_or(0),
            color,
        );
    }

    pub fn border_rect(&mut self, rect: &Rect, color: Color, thickness: u32) {
        self.rect(&rect.edge(thickness, 0, RectEdge::Top), color);
        self.rect(&rect.edge(thickness, 0, RectEdge::Bottom), color);
        self.rect(&rect.edge(thickness, 0, RectEdge::Left), color);
        self.rect(&rect.edge(thickness, 0, RectEdge::Right), color);
    }

    pub(super) fn resize_if_necessary(&mut self, display_handle: &DrmHandle) -> bool {
        match self.map.resize_if_necessary(display_handle) {
            Ok(resized) => {
                if resized {
                    let (_, height) = self.map.buffer.buffer().size();
                    self.scale = Self::calculate_scale(height);
                }
                resized
            }
            Err(err) => {
                error!("failed to resize display: {err}");
                false
            }
        }
    }

    pub fn roi_mut(&mut self, rect: &Rect) -> ImageRoiMut<'_> {
        let x = self.x;
        let y = self.y;
        self.map.image_mut().into_roi_mut(Rect::new(
            rect.left() - x,
            rect.top() - y,
            rect.width(),
            rect.height(),
        ))
    }

    /// Make a framebuffer of a buffer rendered elsewhere (the GPU
    /// compositor's screen buffer, a dma-buf from the render node), at this
    /// display's size.
    pub(super) fn import_dmabuf(
        &mut self,
        display_handle: &DrmHandle,
        fd: BorrowedFd<'_>,
        pitch: u32,
    ) -> io::Result<framebuffer::Handle> {
        let size = self.map.buffer.buffer().size();
        let handle = display_handle.prime_fd_to_buffer(fd)?;
        display_handle.add_framebuffer(&ExternalBuffer { size, pitch, handle }, 24, 32)
    }

    /// Put a framebuffer on this display (a page flip for the GPU path).
    pub(super) fn crtc(&self) -> crtc::Handle {
        self.map.crtc
    }

    pub(super) fn show_fb(&mut self, display_handle: &DrmHandle, fb: framebuffer::Handle) -> io::Result<()> {
        let mode = display_handle.get_connector(self.map.connector, false)?.modes()[0];
        display_handle.set_crtc(self.map.crtc, Some(fb), (0, 0), &[self.map.connector], Some(mode))
    }

    /// Back to the CPU-composited buffer (after GPU compositing stops).
    pub(super) fn scanout_cpu(&mut self, display_handle: &DrmHandle) -> io::Result<()> {
        let mode = display_handle.get_connector(self.map.connector, false)?.modes()[0];
        display_handle.set_crtc(self.map.crtc, Some(self.map.fb), (0, 0), &[self.map.connector], Some(mode))
    }

    /// The CPU-composited screen as BGRA bytes (width, height, data).
    pub fn frame_bytes(&mut self) -> (u32, u32, &[u8]) {
        let (w, h) = self.map.buffer.buffer().size();
        let ptr = self.map.image_mut().data().as_ptr() as *const u8;
        // Safety: the mapping lives as long as `self` and holds w*h 4-byte pixels.
        (w as u32, h as u32, unsafe { slice::from_raw_parts(ptr, (w * h * 4) as usize) })
    }

    pub fn screen_rect(&self) -> Rect {
        let size = self.map.buffer.buffer().size();
        Rect::new(self.x, self.y, size.0, size.1)
    }

    pub(super) fn move_cursor(
        &mut self,
        display_handle: &DrmHandle,
        x: i32,
        y: i32,
    ) -> io::Result<()> {
        #[allow(deprecated)]
        display_handle.move_cursor(self.map.crtc, (x - self.x, y - self.y))
    }

    pub(super) fn set_cursor(
        &mut self,
        display_handle: &DrmHandle,
        hot_x: i32,
        hot_y: i32,
        image: &Image,
    ) -> io::Result<()> {
        let cursor_map = self.cursor_map.as_mut().unwrap();

        let mut cursor_image = cursor_map.image_mut();
        cursor_image.set(Color::rgba(0, 0, 0, 0));
        cursor_image.image(
            0,
            0,
            image.width() as u32,
            image.height() as u32,
            image.data(),
        );

        #[allow(deprecated)]
        display_handle.set_cursor2(
            self.map.crtc,
            Some(&self.cursor_map.as_ref().unwrap().buffer),
            (hot_x, hot_y),
        )
    }

    pub(super) fn disable_cursor(&mut self, display_handle: &DrmHandle) -> io::Result<()> {
        #[allow(deprecated)]
        display_handle.set_cursor2(self.map.crtc, None::<&DumbBuffer>, (0, 0))
    }

    pub(super) fn sync_rect(&mut self, display_handle: &DrmHandle, rect: Rect) -> io::Result<()> {
        let x1 = (rect.left() - self.x) as usize;
        let y1 = (rect.top() - self.y) as usize;
        let x2 = (rect.right() - self.x) as usize;
        let y2 = (rect.bottom() - self.y) as usize;

        self.map.buffer.sync_rect(
            x1 as u32,
            y1 as u32,
            rect.width() as u32,
            rect.height() as u32,
        );

        display_handle
            .dirty_framebuffer(
                self.map.fb,
                &[ClipRect::new(x1 as u16, y1 as u16, x2 as u16, y2 as u16)],
            )
            .map(|_| ())
    }
}
