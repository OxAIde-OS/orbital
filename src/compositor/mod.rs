use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::time::Instant;
use std::{cmp, io};

use drm::control::{Device as _, framebuffer};
use graphics_ipc::DrmHandle;
use log::{debug, error, info};
use orbclient::rect::Rect;
use orbclient::{Color, image::Image};

mod display;

use self::display::{Displays, ExtraOutput};

pub(crate) use self::display::{Display, SCALE_BASELINE};

/// Screen buffers rotated per GPU output. The display driver queues a page
/// flip and returns, so the buffer just shown may still be scanned out, and
/// the one shown before it is only free once that flip has completed (the
/// next show waits for it): drawing into the third can never hit either.
const SCREEN_BUFS: usize = 3;

/// An extra output (mini DP) showing the primary display scaled, triple-buffered.
struct Mirror {
    out: ExtraOutput,
    crtc: drm::control::crtc::Handle,
    /// (GPU output index, framebuffer) of the two buffers
    bufs: Vec<(usize, framebuffer::Handle)>,
    front: usize,
    frames: u64,
}

pub struct Compositor {
    displays: Displays,
    mirrors: Vec<Mirror>,
    /// Mirror shows a 1:1 crop that follows the activity (sharp text) instead of the scaled whole screen.
    mirror_crop: bool,
    mirror_off: (i32, i32),
    mirror_cursor_last: Instant,
    /// GPU compositing (None: CPU compositing): the GPU, the framebuffer
    /// each display scans out, and the screen buffers' dma-bufs.
    gpu: Option<crate::gpu::Gpu>,
    gpu_fbs: Vec<framebuffer::Handle>,
    _gpu_bufs: Vec<std::os::fd::OwnedFd>,
    gpu_cursor_changed: bool,
    gpu_frames: u64,
    /// Frame timing (ms accumulated per 100 frames): drawing the scene vs show_fb, logged to /tmp/orbital-gpu.log.
    gpu_ms: (f64, f64, f64, Option<std::time::Instant>),
    /// Which of the two screen buffers is on the display.
    gpu_front: usize,
    /// Damage each of the two GPU buffers has not seen yet (it holds an older frame): a frame
    /// redraws its own damage plus what its target buffer missed.
    gpu_missed: [Option<Rect>; SCREEN_BUFS],
    gpu_damage: bool,
    mirror_last: Instant,
    mirror_ms: f64,
    mirror_show_ms: f64,
    mirror_cost: f64,
    scale: u32,
    factored_scale: u32,

    redraws: Vec<Rect>,

    hw_cursor: bool,
    damage_borders: bool,
    //QEMU UIs do not grab the pointer in case an absolute pointing device is present
    //and since releasing our gpu cursor makes it disappear, updating it every second fixes it
    update_cursor_timer: Instant,
    cursor: Arc<Image>,
    cursor_display: Option<usize>,
    cursor_x: i32,
    cursor_y: i32,
    cursor_hot_x: i32,
    cursor_hot_y: i32,
    stream: Option<crate::stream::Streamer>,
}

/// Log a compositing-mode message to the normal log and to /tmp/orbital-gpu.log
/// (Orbital's own log is hard to find on the SP3).
macro_rules! gnote {
    ($($t:tt)*) => {{
        let m = format!($($t)*);
        log::info!("{m}");
        crate::core::orbital_file("/tmp/orbital-gpu.log", &m);
    }};
}

impl Compositor {
    pub fn new(display_handle: DrmHandle) -> io::Result<Self> {
        let displays = Displays::new(display_handle)?;

        let mut redraws = Vec::new();
        for display in displays.displays.iter() {
            redraws.push(display.screen_rect());
        }

        let hw_cursor: bool = displays.supports_hw_cursor();
        if hw_cursor {
            info!("Hardware cursor detected");
        }

        let mut scale = 1;
        let mut factored_scale = 160;
        for display in displays.displays().iter() {
            scale = cmp::max(scale, display.scale());
            factored_scale = cmp::max(factored_scale, display.factored_scale());
        }

        let mut compositor = Compositor {
            displays,
            gpu: None,
            mirrors: Vec::new(),
            mirror_crop: std::path::Path::new("/etc/orbital-mirror-crop").exists(),
            mirror_off: (0, 0),
            mirror_cursor_last: Instant::now(),
            gpu_fbs: Vec::new(),
            _gpu_bufs: Vec::new(),
            gpu_cursor_changed: true,
            gpu_frames: 0,
            gpu_ms: (0.0, 0.0, 0.0, None),
            gpu_front: 0,
            gpu_missed: [None; SCREEN_BUFS],
            gpu_damage: true,
            mirror_last: Instant::now(),
            mirror_ms: 0.0,
            mirror_show_ms: 0.0,
            mirror_cost: 0.0,
            scale,
            factored_scale,

            redraws,

            hw_cursor,
            damage_borders: false,
            update_cursor_timer: Instant::now(),
            cursor: Arc::new(Image::new(0, 0)),
            cursor_display: None,
            cursor_x: 0,
            cursor_y: 0,
            cursor_hot_x: 0,
            cursor_hot_y: 0,
            stream: crate::stream::Streamer::from_config(),
        };
        compositor.init_gpu();
        Ok(compositor)
    }

    /// Switch to GPU compositing if this display can: Mesa with a hardware
    /// driver on the render node, and a display that imports its buffers.
    /// Any failure leaves CPU compositing in place.
    fn init_gpu(&mut self) {
        self.stop_gpu();
        if self.displays.displays.len() != 1 {
            gnote!("CPU compositing ({} displays; GPU compositing handles one)", self.displays.displays.len());
            return;
        }
        let mut gpu = match crate::gpu::Gpu::new() {
            Ok(gpu) => gpu,
            Err(err) => {
                gnote!("CPU compositing: {err}");
                return;
            }
        };
        // Screen buffers (SCREEN_BUFS): each frame is drawn into one that is neither
        // shown nor queued to be, which then replaces the shown one in one step
        // (no half-drawn frames).
        let handle = &self.displays.display_handle;
        let display = &mut self.displays.displays[0];
        let screen = display.screen_rect();
        let mut fbs = Vec::new();
        let mut bufs = Vec::new();
        let mut bufs_keep: Vec<std::os::fd::OwnedFd> = Vec::new();
        for _ in 0..SCREEN_BUFS {
            let result = gpu.add_output(screen.width(), screen.height()).and_then(|(_, fd, pitch)| {
                let fb = display
                    .import_dmabuf(handle, std::os::fd::AsFd::as_fd(&fd), pitch)
                    .map_err(|e| format!("display import: {e}"))?;
                Ok((fb, fd))
            });
            match result {
                Ok((fb, fd)) => {
                    fbs.push(fb);
                    bufs.push(fd);
                }
                Err(err) => {
                    gnote!("CPU compositing: {err}");
                    for fb in fbs {
                        let _ = handle.destroy_framebuffer(fb);
                    }
                    return;
                }
            }
        }
        gnote!("GPU compositing on {} ({}x{}), {SCREEN_BUFS}-buffered: fbs {:?}", gpu.renderer, screen.width(), screen.height(), fbs);
        // Mirror the other connected outputs (mini DP) on their own CRTCs.
        let mut taken = vec![self.displays.displays[0].crtc()];
        self.mirrors.clear();
        for out in self.displays.extra.clone() {
            let (w, h) = out.size();
            let built = (|| -> Result<Mirror, String> {
                let crtc = out.pick_crtc(handle, &taken).map_err(|e| e.to_string())?;
                let mut bufs = Vec::new();
                for _ in 0..SCREEN_BUFS {
                    let (idx, fd, pitch) = gpu.add_output(w, h)?;
                    let fb = out.import_dmabuf(handle, std::os::fd::AsFd::as_fd(&fd), pitch).map_err(|e| format!("import: {e}"))?;
                    bufs.push((idx, fb));
                    bufs_keep.push(fd);
                }
                out.show(handle, crtc, bufs[1].1).map_err(|e| format!("show: {e}"))?;
                Ok(Mirror { out: out.clone(), crtc, bufs, front: 1, frames: 0 })
            })();
            match built {
                Ok(m) => {
                    gnote!("mirroring {} ({}x{}) on {:?}", m.out.name, w, h, m.crtc);
                    taken.push(m.crtc);
                    self.mirrors.push(m);
                }
                Err(err) => gnote!("mirror of {} failed: {err}", out.name),
            }
        }
        bufs.extend(bufs_keep);
        self.gpu = Some(gpu);
        self.gpu_fbs = fbs;
        self._gpu_bufs = bufs;
        self.gpu_front = 1;
        self.gpu_missed = [Some(screen); SCREEN_BUFS];
        self.gpu_cursor_changed = true;
        self.redraws = vec![screen];
    }

    fn stop_gpu(&mut self) {
        if self.gpu.take().is_some() {
            for display in self.displays.displays.iter_mut() {
                if let Err(err) = display.scanout_cpu(&self.displays.display_handle) {
                    error!("failed to return to CPU scanout: {err}");
                }
            }
            for fb in self.gpu_fbs.drain(..) {
                let _ = self.displays.display_handle.destroy_framebuffer(fb);
            }
            for m in self.mirrors.drain(..) {
                let _ = self.displays.display_handle.set_crtc(m.crtc, None, (0, 0), &[], None);
                for (_, fb) in m.bufs {
                    let _ = self.displays.display_handle.destroy_framebuffer(fb);
                }
            }
            self._gpu_bufs.clear();
        }
    }

    pub fn gpu_active(&self) -> bool {
        self.gpu.is_some()
    }

    /// Import a client's dma-buf for window `win` (B2). Errors when there is no GPU compositor.
    #[allow(clippy::too_many_arguments)]
    pub fn attach_dmabuf(&mut self, win: usize, slot: usize, fd: std::os::fd::RawFd, w: u32, h: u32, fourcc: u32, stride: u32, offset: u32, modifier: u64) -> Result<(), String> {
        match self.gpu.as_mut() {
            Some(gpu) => gpu.attach_dmabuf(win, slot, fd, w, h, fourcc, stride, offset, modifier),
            None => Err("no GPU compositor".into()),
        }
    }

    pub fn drop_dmabufs(&mut self, win: usize) {
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.drop_dmabufs(win);
        }
    }

    /// A window is gone: free its GPU textures.
    pub fn forget_window(&mut self, id: usize) {
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.forget_window(id);
        }
    }

    /// Draw a frame with the GPU if anything changed: `draw` adds the
    /// windows and overlays on top of the background; the cursor follows.
    pub fn redraw_gpu(&mut self, background: Color, mut draw: impl FnMut(&mut crate::gpu::Gpu, (i32, i32))) {
        let mut total: Option<Rect> = None;
        for r in self.redraws.drain(..) {
            if !r.is_empty() {
                total = Some(total.map_or(r, |t| t.container(&r)));
            }
        }
        // Hardware cursor upkeep (does nothing without one or without damage).
        self.redraw_cursor(None);
        let Some(total) = total else {
            return;
        };
        let screen = self.displays.displays[0].screen_rect();
        let origin = (screen.left(), screen.top());
        let cursor_rect = self.cursor_rect();
        let changed = std::mem::replace(&mut self.gpu_cursor_changed, false);
        let Some(gpu) = self.gpu.as_mut() else { return };
        // Draw into the hidden buffer.
        let back = (self.gpu_front + 1) % SCREEN_BUFS;
        let t_start = std::time::Instant::now();
        if let Some(prev) = self.gpu_ms.3 {
            self.gpu_ms.2 += t_start.duration_since(prev).as_secs_f64() * 1000.0;
        }
        // Damage-limited frame: only this frame's damage plus what the target buffer missed.
        if self.gpu_frames % 60 == 0 {
            self.gpu_damage = !std::path::Path::new("/tmp/orbital-nodamage").exists();
        }
        let local = Rect::new(total.left() - origin.0, total.top() - origin.1, total.width() as u32, total.height() as u32);
        let mut dmg = self.gpu_missed[back].map_or(local, |m| m.container(&local));
        let (sw, sh) = (screen.width() as i32, screen.height() as i32);
        let (x0, y0) = (dmg.left().max(0), dmg.top().max(0));
        let (x1, y1) = (dmg.right().min(sw), dmg.bottom().min(sh));
        dmg = Rect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32);
        let full = !self.gpu_damage || (dmg.width() as i32 >= sw && dmg.height() as i32 >= sh);
        gpu.scissor = if full || dmg.is_empty() { None } else { Some((dmg.left(), dmg.top(), dmg.width() as i32, dmg.height() as i32)) };
        gpu.begin(back, background);
        draw(gpu, origin);
        if !self.hw_cursor {
            gpu.image(
                crate::gpu::Key::Cursor,
                orbclient::Renderer::data(&*self.cursor),
                self.cursor.width(),
                self.cursor.height(),
                changed,
                &cursor_rect.translate(-origin.0, -origin.1),
            );
        }
        gpu.end();
        gpu.scissor = None;
        // The buffer just drawn is current; the others missed this frame's damage.
        for (i, m) in self.gpu_missed.iter_mut().enumerate() {
            *m = if i == back { None } else { Some(m.map_or(local, |m| m.container(&local))) };
        }
        if let Some(st) = self.stream.as_mut() {
            if st.due() {
                let (w, h) = (screen.width(), screen.height());
                let mut buf = Vec::new();
                gpu.read_frame(w, h, &mut buf);
                st.offer(w, h, &buf);
            } else {
                // Capture the settled state on a later pass.
                self.redraws.push(Rect::new(0, 0, 1, 1));
            }
        }
        self.gpu_frames += 1;
        let n = self.gpu_frames;
        let probe = if n <= 5 || n % 100 == 0 {
            let w = screen.width() as i32;
            let h = screen.height() as i32;
            Some((gpu.drawn, gpu.probe(w / 2, h / 2), gpu.probe(10, 10)))
        } else {
            None
        };
        let t_drawn = std::time::Instant::now();
        // Tell the driver which rows of this buffer the GPU wrote since it was last shown (only they
        // need flushing to memory before scanout); without the hint it flushes all of it.
        {
            use drm::control::{ClipRect, Device as _};
            let (x1, y1, x2, y2) = if full {
                (0, 0, sw, sh)
            } else {
                (dmg.left(), dmg.top(), dmg.right(), dmg.bottom())
            };
            if let Err(err) = self.displays.display_handle.dirty_framebuffer(
                self.gpu_fbs[back],
                &[ClipRect::new(x1.max(0) as u16, y1.max(0) as u16, x2.max(0) as u16, y2.max(0) as u16)],
            ) {
                debug!("dirty hint for the GPU frame: {err}");
            }
        }
        let shown = self.displays.displays[0].show_fb(&self.displays.display_handle, self.gpu_fbs[back]);
        if shown.is_ok() {
            self.gpu_front = back;
        }
        let t_shown = std::time::Instant::now();
        self.gpu_ms.0 += t_drawn.duration_since(t_start).as_secs_f64() * 1000.0;
        self.gpu_ms.1 += t_shown.duration_since(t_drawn).as_secs_f64() * 1000.0;
        self.gpu_ms.3 = Some(t_shown);
        if n % 100 == 0 {
            let (d, f, g, _) = self.gpu_ms;
            crate::core::orbital_file(
                "/tmp/orbital-gpu.log",
                &format!("frame timing, last 100 frames avg: draw {:.1} ms, show_fb {:.1} ms, mirrors {:.1} ms (of which show {:.1}), idle between frames {:.1} ms", d / 100.0, f / 100.0, self.mirror_ms / 100.0, self.mirror_show_ms / 100.0, (g - self.mirror_ms).max(0.0) / 100.0),
            );
            self.gpu_ms = (0.0, 0.0, 0.0, self.gpu_ms.3);
            self.mirror_ms = 0.0;
            self.mirror_show_ms = 0.0;
        }
        // The mirrors: the same scene with a software cursor, scaled to fit, or (crop mode)
        // a 1:1 window onto it that follows the latest damage.
        // Mirrors are secondary displays that redraw the whole scene: at most every 33 ms, and a tiny
        // follow-up frame brings them up to date when a frame was skipped.
        // A mirror frame costs ~25 ms (draw + a blocking flip on its own display): spend at most ~40% of
        // the time on it, so the primary display keeps its frame rate.
        let mirror_due = !self.gpu_damage || self.mirror_last.elapsed().as_secs_f64() * 1000.0 >= (2.5 * self.mirror_cost).max(33.0);
        let mut mshow_ms = 0.0f64;
        if !self.mirrors.is_empty() && !mirror_due {
            self.redraws.push(Rect::new(0, 0, 1, 1));
        }
        let t_mirror = Instant::now();
        if !self.mirrors.is_empty() && mirror_due {
            self.mirror_last = t_mirror;
            let (sw, sh) = (screen.width(), screen.height());
            let handle = &self.displays.display_handle;
            let cursor_rect = self.cursor_rect();
            if self.mirror_crop && (total.width() as u64 * total.height() as u64) < (sw as u64 * sh as u64) / 2 {
                let (cx, cy) = (total.left() - origin.0 + total.width() as i32 / 2, total.top() - origin.1 + total.height() as i32 / 2);
                self.mirror_off = (cx, cy);
            }
            let crop = self.mirror_crop;
            let center = self.mirror_off;
            for m in self.mirrors.iter_mut() {
                let mback = (m.front + 1) % SCREEN_BUFS;
                let (idx, fb) = m.bufs[mback];
                let Some(gpu) = self.gpu.as_mut() else { break };
                let (ow, oh) = m.out.size();
                let (mut view_origin, view_w, view_h) = (origin, sw, sh);
                if crop {
                    let ox = (center.0 - ow as i32 / 2).clamp(0, (sw as i32 - ow as i32).max(0));
                    let oy = (center.1 - oh as i32 / 2).clamp(0, (sh as i32 - oh as i32).max(0));
                    view_origin = (origin.0 + ox, origin.1 + oy);
                    gpu.begin(idx, background);
                } else {
                    gpu.begin_mirror(idx, background, sw, sh);
                }
                draw(gpu, view_origin);
                gpu.image(
                    crate::gpu::Key::Cursor,
                    orbclient::Renderer::data(&*self.cursor),
                    self.cursor.width(),
                    self.cursor.height(),
                    true,
                    &cursor_rect.translate(-view_origin.0, -view_origin.1),
                );
                // A thin red frame marks the mirror image (what is on the external monitor).
                let (fw, fh) = if crop { (ow, oh) } else { (view_w, view_h) };
                let red = Color::rgba(255, 0, 0, 255);
                for r in [
                    Rect::new(0, 0, fw, 4),
                    Rect::new(0, fh as i32 - 4, fw, 4),
                    Rect::new(0, 0, 4, fh),
                    Rect::new(fw as i32 - 4, 0, 4, fh),
                ] {
                    gpu.fill(&r, red);
                }
                gpu.end();
                let t_show = Instant::now();
                let shown = m.out.show(handle, m.crtc, fb);
                mshow_ms += t_show.elapsed().as_secs_f64() * 1000.0;
                m.frames += 1;
                if m.frames <= 3 || m.frames % 200 == 0 {
                    gnote!("mirror frame {}: out {} fb {:?} {}x{} crop {} -> {:?}", m.frames, idx, fb, sw, sh, crop, shown.as_ref().map(|_| ()));
                }
                if let Err(err) = shown {
                    error!("failed to show the mirror frame: {err}");
                } else {
                    m.front = mback;
                }
            }
        }
        if !self.mirrors.is_empty() && mirror_due {
            let cost = t_mirror.elapsed().as_secs_f64() * 1000.0;
            self.mirror_ms += cost;
            self.mirror_show_ms += mshow_ms;
            self.mirror_cost = cost;
        }
        if let Some((drawn, (centre, err), (corner, _))) = probe {
            info!(
                "GPU frame {n}: redraw {}x{} at {},{}; {drawn} windows; centre {centre:#010x}, corner {corner:#010x}; GL error {err:#x}; flip {:?}",
                total.width(), total.height(), total.left(), total.top(), shown.as_ref().map(|_| ())
            );
        }
        if let Err(err) = shown {
            error!("failed to show the GPU frame: {err}");
        }
    }

    /// Move to a new display (inputd handoff, e.g. from the boot framebuffer
    /// to a native driver): rebuild the display set on it and redraw all.
    pub fn handoff(&mut self, display_handle: DrmHandle) -> io::Result<()> {
        let displays = Displays::new(display_handle)?;
        if displays.displays.is_empty() {
            return Err(io::Error::other("no connected display after handoff"));
        }
        self.redraws = displays.displays.iter().map(|d| d.screen_rect()).collect();
        self.hw_cursor = displays.supports_hw_cursor();
        self.scale = 1;
        self.factored_scale = 160;
        for display in displays.displays() {
            self.scale = cmp::max(self.scale, display.scale());
            self.factored_scale = cmp::max(self.factored_scale, display.factored_scale());
        }
        self.cursor_display = None;
        // The old display's framebuffers go with it.
        self.gpu = None;
        self.mirrors.clear();
        self.gpu_fbs.clear();
        self._gpu_bufs.clear();
        self.displays = displays;
        self.init_gpu();
        Ok(())
    }

    pub fn displays(&self) -> &[Display] {
        &self.displays.displays
    }

    pub fn toggle_damage_border(&mut self) {
        self.damage_borders = !self.damage_borders;
    }

    /// Return the first display screen rectangle
    pub fn screen_rect(&self) -> Rect {
        self.displays()[0].screen_rect()
    }

    /// Return the first display scale rectangle
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// Return the first display factored scale
    pub fn factored_scale(&self) -> u32 {
        self.factored_scale
    }

    /// Find the display that a window (`rect`) most overlaps and return it's screen_rect
    pub fn get_screen_rect_for_window(&self, rect: &Rect) -> Rect {
        let mut screen_rect = self.displays()[0].screen_rect();
        let mut max_intersection_area = 0;
        for display in self.displays() {
            let intersect = display.screen_rect().intersection(rect);
            if intersect.area() > max_intersection_area {
                screen_rect = display.screen_rect();
                max_intersection_area = intersect.area();
            }
        }
        screen_rect
    }

    /// Reduce the rect height based on orblauncher bar height
    pub fn get_window_rect_from_screen_rect(&self, screen_rect: &Rect) -> Rect {
        let height = screen_rect.height();
        // TODO: This is a hack, orblauncher should
        // talk with orbital to register this value
        // SP3: the COSMIC session has no orblauncher bar; it drops this marker so windows
        // (the comp's maximized one) use the whole screen. Absent = classic desktop with the bar.
        let taskbar_h = if std::path::Path::new("/tmp/orbital-no-taskbar").exists() {
            0
        } else {
            48 * ((height / 1600) + 1)
        };
        Rect::new(
            screen_rect.left(),
            screen_rect.top(),
            screen_rect.width(),
            height.saturating_sub(taskbar_h),
        )
    }

    pub fn display_event_handle(&self) -> BorrowedFd<'_> {
        self.displays.event_handle()
    }

    pub fn handle_display_event(&mut self) -> bool {
        //TODO: should screens be moved after a resize?
        let any_resized = match self.displays.handle_display_event() {
            Ok(any_resized) => any_resized,
            Err(err) => {
                error!("failed to handle display events: {}", err);
                return false;
            }
        };

        if any_resized && self.gpu.is_some() {
            // New size: new screen buffer (the display already switched to
            // its resized CPU buffer).
            self.gpu = None;
            self.mirrors.clear();
            self.gpu_fbs.clear();
            self._gpu_bufs.clear();
            self.init_gpu();
        }
        if any_resized {
            let mut max_scale = 1;
            let mut max_factored_scale = 160;
            for display in self.displays.displays.iter() {
                max_scale = cmp::max(max_scale, display.scale());
                max_factored_scale = cmp::max(max_factored_scale, display.factored_scale());
            }
        }

        any_resized
    }

    pub fn schedule(&mut self, request: Rect) {
        if request.is_empty() {
            return;
        }

        for rect in self.redraws.iter_mut() {
            //If contained, ignore new redraw request
            let container = rect.container(&request);
            if container.width() == request.width() && container.height() == request.height() {
                *rect = container;
                return;
            }
        }

        self.redraws.push(request);
    }

    fn cursor_rect(&self) -> Rect {
        Rect::new(
            self.cursor_x - self.cursor_hot_x,
            self.cursor_y - self.cursor_hot_y,
            self.cursor.width(),
            self.cursor.height(),
        )
    }

    /// With a mirror output the cursor has to be redrawn (software cursor on the mirror) although
    /// the primary display uses the hardware cursor; at most every 30 ms.
    fn schedule_mirror_cursor(&mut self) {
        if self.mirrors.is_empty() {
            return;
        }
        if self.mirror_cursor_last.elapsed().as_millis() >= 30 {
            self.mirror_cursor_last = Instant::now();
            let r = self.cursor_rect();
            self.schedule(r);
        }
    }

    pub fn update_cursor(&mut self, x: i32, y: i32, hot_x: i32, hot_y: i32, cursor: &Arc<Image>) {
        if !self.hw_cursor {
            self.schedule(self.cursor_rect());
        }
        self.schedule_mirror_cursor();

        if self.hw_cursor {
            // FIXME support cursor spanning displays
            let cursor_display = self
                .displays
                .displays()
                .iter()
                .enumerate()
                .find(|(_, display)| display.screen_rect().contains(x, y))
                .map(|(i, _)| i);

            if Arc::ptr_eq(&self.cursor, cursor)
                && self.cursor_display == cursor_display
                && self.cursor_hot_x == hot_x
                && self.cursor_hot_y == hot_y
            {
                if let Some(cursor_display) = cursor_display {
                    match self.displays.displays[cursor_display].move_cursor(
                        &self.displays.display_handle,
                        x,
                        y,
                    ) {
                        Ok(_) => (),
                        Err(err) => error!("failed to move cursor: {}", err),
                    }
                }
            } else {
                if self.cursor_display != cursor_display
                    && let Some(old_cursor_display) = self.cursor_display
                {
                    match self.displays.displays[old_cursor_display]
                        .disable_cursor(&self.displays.display_handle)
                    {
                        Ok(()) => {}
                        Err(err) => error!("failed to disable cursor: {err}"),
                    }
                }

                self.cursor_display = cursor_display;

                if let Some(cursor_display) = cursor_display {
                    match self.displays.displays[cursor_display].set_cursor(
                        &self.displays.display_handle,
                        hot_x,
                        hot_y,
                        cursor,
                    ) {
                        Ok(_) => (),
                        Err(err) => error!("failed to update cursor: {}", err),
                    }

                    match self.displays.displays[cursor_display].move_cursor(
                        &self.displays.display_handle,
                        x,
                        y,
                    ) {
                        Ok(_) => (),
                        Err(err) => error!("failed to move cursor: {}", err),
                    }
                }
            }
        }

        self.cursor_x = x;
        self.cursor_y = y;
        self.cursor_hot_x = hot_x;
        self.cursor_hot_y = hot_y;
        if !Arc::ptr_eq(&self.cursor, cursor) {
            self.gpu_cursor_changed = true;
        }
        self.cursor = cursor.clone();

        if !self.hw_cursor {
            self.schedule(self.cursor_rect());
        }
        self.schedule_mirror_cursor();
    }

    pub fn redraw(&mut self, draw_windows: impl Fn(&mut Display, Rect)) {
        let total_redraw_opt = self.redraw_windows(draw_windows);
        self.redraw_cursor(total_redraw_opt);

        // Sync any parts of displays that changed
        if let Some(total_redraw) = total_redraw_opt {
            self.sync_rect(total_redraw);
            self.stream_cpu_frame();
        }
    }

    /// Frame streaming of the CPU-composited screen (rate limited; a throttled capture asks for
    /// one more redraw so the final state of an animation is still sent).
    fn stream_cpu_frame(&mut self) {
        let Some(st) = self.stream.as_mut() else { return };
        if !st.due() {
            self.redraws.push(Rect::new(0, 0, 1, 1));
            return;
        }
        let (w, h, data) = self.displays.displays[0].frame_bytes();
        st.offer(w, h, data);
    }

    fn redraw_windows(&mut self, draw_windows: impl Fn(&mut Display, Rect)) -> Option<Rect> {
        let mut total_redraw_opt: Option<Rect> = None;

        // go through the list of rectangles pending a redraw and expand the total redraw rectangle
        // to encompass all of them
        for original_rect in self.redraws.drain(..) {
            if !original_rect.is_empty() {
                total_redraw_opt = Some(
                    total_redraw_opt
                        .unwrap_or(original_rect)
                        .container(&original_rect),
                );
            }

            for display in self.displays.displays.iter_mut() {
                let rect = original_rect.intersection(&display.screen_rect());
                if rect.is_empty() {
                    continue;
                }

                draw_windows(display, rect);
            }
        }

        total_redraw_opt
    }

    fn redraw_cursor(&mut self, total_redraw: Option<Rect>) {
        if self.hw_cursor {
            // QEMU QUIRK: Without this toggling cursor grabbing will keep the cursor hidden
            if self.update_cursor_timer.elapsed().as_millis() > 1000 {
                if let Some(cursor_display) = self.cursor_display {
                    match self.displays.displays[cursor_display].set_cursor(
                        &self.displays.display_handle,
                        self.cursor_hot_x,
                        self.cursor_hot_y,
                        &self.cursor,
                    ) {
                        Ok(_) => (),
                        Err(err) => error!("failed to update cursor: {}", err),
                    }

                    match self.displays.displays[cursor_display].move_cursor(
                        &self.displays.display_handle,
                        self.cursor_x,
                        self.cursor_y,
                    ) {
                        Ok(_) => (),
                        Err(err) => error!("failed to move cursor: {}", err),
                    }
                }

                self.update_cursor_timer = Instant::now();
            }

            return;
        }

        let Some(total_redraw) = total_redraw else {
            return;
        };

        let cursor_rect = self.cursor_rect();

        for display in self.displays.displays.iter_mut() {
            let rect = total_redraw.intersection(&display.screen_rect());
            if !rect.is_empty() {
                let cursor_intersect = rect.intersection(&cursor_rect);
                if !cursor_intersect.is_empty() {
                    display.roi_mut(&cursor_intersect).blend(
                        &self.cursor.roi(
                            &cursor_intersect.translate(-cursor_rect.left(), -cursor_rect.top()),
                        ),
                    );
                }
            }
        }
    }

    fn sync_rect(&mut self, total_redraw: Rect) {
        // Sync any parts of displays that changed
        for (i, display) in self.displays.displays.iter_mut().enumerate() {
            let display_redraw = total_redraw.intersection(&display.screen_rect());
            if !display_redraw.is_empty() {
                if self.damage_borders {
                    const DAMAGE_COLOR: Color = Color::rgba(255, 0, 255, 80);
                    display.border_rect(&display_redraw, DAMAGE_COLOR, 2);
                }
                match display.sync_rect(&self.displays.display_handle, display_redraw) {
                    Ok(()) => (),
                    Err(err) => error!("failed to sync display {}: {}", i, err),
                }
            }
        }
    }
}
