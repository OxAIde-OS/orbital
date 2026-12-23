//! GPU compositing: Mesa (EGL surfaceless + OpenGL ES 3) on the DRM render
//! node, rendering each frame into screen buffers that the display scans out.
//!
//! Mesa is loaded at run time (dlopen), so Orbital still starts and falls
//! back to CPU compositing where there is no Mesa, no render node or no
//! dma-buf support. ORBITAL_GPU=0 or a file /etc/orbital-gpu.disable force
//! the CPU path.
//!
//! Window contents stay wherever the window's memory is; each window has a
//! texture and only the rectangles the client reports as damaged are
//! uploaded. Moving, stacking and blending windows then costs no CPU copies.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

use orbclient::rect::Rect;
use orbclient::Color;

type Ptr = *mut c_void;

// ---- EGL / GLES constants ----
const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;
const EGL_OPENGL_ES_API: u32 = 0x30A0;
const EGL_CONTEXT_MAJOR_VERSION: i32 = 0x3098;
const EGL_NONE: i32 = 0x3038;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: i32 = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: i32 = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: i32 = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: i32 = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: i32 = 0x3444;
const DRM_FORMAT_ARGB8888: i32 = 0x3432_5241;

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_WRAP_S: u32 = 0x2802;
const GL_TEXTURE_WRAP_T: u32 = 0x2803;
const GL_NEAREST: i32 = 0x2600;
const GL_CLAMP_TO_EDGE: i32 = 0x812F;
const GL_BGRA_EXT: u32 = 0x80E1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_UNPACK_ROW_LENGTH: u32 = 0x0CF2;
const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_RENDERBUFFER: u32 = 0x8D41;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_VERTEX_SHADER: u32 = 0x8B31;
const GL_FRAGMENT_SHADER: u32 = 0x8B30;
const GL_COMPILE_STATUS: u32 = 0x8B81;
const GL_LINK_STATUS: u32 = 0x8B82;
const GL_FLOAT: u32 = 0x1406;
const GL_TRIANGLE_STRIP: u32 = 0x0005;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_BLEND: u32 = 0x0BE2;
const GL_SCISSOR_TEST: u32 = 0x0C11;
const GL_ONE: u32 = 1;
const GL_SRC_ALPHA: u32 = 0x0302;
const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
const GL_RENDERER: u32 = 0x1F01;

// ---- render node ioctls (i915 GEM; relibc marshals them for gpu.* fds) ----
const fn iowr(nr: u32, size: u32) -> u64 {
    (0xc000_0000 | (size << 16) | ((b'd' as u32) << 8) | nr) as u64
}
const PRIME_HANDLE_TO_FD: u64 = iowr(0x2d, 12);
const I915_GEM_CREATE: u64 = iowr(0x5b, 16);

macro_rules! fns {
    ($table:ident { $($name:ident: fn($($a:ty),*) $(-> $r:ty)?;)* }) => {
        #[allow(non_snake_case)]
        struct $table { $($name: unsafe extern "C" fn($($a),*) $(-> $r)?,)* }
        impl $table {
            unsafe fn load(lookup: &dyn Fn(&CStr) -> Ptr) -> Result<Self, String> {
                Ok($table { $($name: {
                    let p = lookup(unsafe { CStr::from_bytes_with_nul_unchecked(concat!(stringify!($name), "\0").as_bytes()) });
                    if p.is_null() {
                        return Err(format!("missing {}", stringify!($name)));
                    }
                    unsafe { std::mem::transmute::<Ptr, unsafe extern "C" fn($($a),*) $(-> $r)?>(p) }
                },)* })
            }
        }
    };
}

fns!(Egl {
    eglGetPlatformDisplayEXT: fn(u32, Ptr, *const i32) -> Ptr;
    eglInitialize: fn(Ptr, *mut i32, *mut i32) -> u32;
    eglBindAPI: fn(u32) -> u32;
    eglCreateContext: fn(Ptr, Ptr, Ptr, *const i32) -> Ptr;
    eglMakeCurrent: fn(Ptr, Ptr, Ptr, Ptr) -> u32;
    eglGetError: fn() -> i32;
    eglCreateImageKHR: fn(Ptr, Ptr, u32, Ptr, *const i32) -> Ptr;
    eglDestroyImageKHR: fn(Ptr, Ptr) -> u32;
});

fns!(Gl {
    glGenTextures: fn(i32, *mut u32);
    glDeleteTextures: fn(i32, *const u32);
    glBindTexture: fn(u32, u32);
    glTexParameteri: fn(u32, u32, i32);
    glTexImage2D: fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
    glTexSubImage2D: fn(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
    glPixelStorei: fn(u32, i32);
    glGenFramebuffers: fn(i32, *mut u32);
    glBindFramebuffer: fn(u32, u32);
    glFramebufferRenderbuffer: fn(u32, u32, u32, u32);
    glCheckFramebufferStatus: fn(u32) -> u32;
    glGenRenderbuffers: fn(i32, *mut u32);
    glBindRenderbuffer: fn(u32, u32);
    glEGLImageTargetRenderbufferStorageOES: fn(u32, Ptr);
    glEGLImageTargetTexture2DOES: fn(u32, Ptr);
    glCreateShader: fn(u32) -> u32;
    glShaderSource: fn(u32, i32, *const *const c_char, *const i32);
    glCompileShader: fn(u32);
    glGetShaderiv: fn(u32, u32, *mut i32);
    glGetShaderInfoLog: fn(u32, i32, *mut i32, *mut c_char);
    glCreateProgram: fn() -> u32;
    glAttachShader: fn(u32, u32);
    glBindAttribLocation: fn(u32, u32, *const c_char);
    glLinkProgram: fn(u32);
    glGetProgramiv: fn(u32, u32, *mut i32);
    glUseProgram: fn(u32);
    glGetUniformLocation: fn(u32, *const c_char) -> i32;
    glUniform1i: fn(i32, i32);
    glUniform2f: fn(i32, f32, f32);
    glUniform4f: fn(i32, f32, f32, f32, f32);
    glVertexAttribPointer: fn(u32, i32, u32, u8, i32, *const c_void);
    glEnableVertexAttribArray: fn(u32);
    glDrawArrays: fn(u32, i32, i32);
    glViewport: fn(i32, i32, i32, i32);
    glScissor: fn(i32, i32, i32, i32);
    glClearColor: fn(f32, f32, f32, f32);
    glClear: fn(u32);
    glEnable: fn(u32);
    glDisable: fn(u32);
    glBlendFuncSeparate: fn(u32, u32, u32, u32);
    glFinish: fn();
    glGetString: fn(u32) -> *const u8;
    glReadPixels: fn(i32, i32, i32, i32, u32, u32, *mut c_void);
    glGetError: fn() -> u32;
});

const VS: &str = "#version 300 es
in vec2 a_pos;
in vec2 a_uv;
uniform vec2 u_screen;
out vec2 v_uv;
void main() {
    v_uv = a_uv;
    // Screen row 0 is the buffer's first row, which is clip y = -1 when
    // rendering into a framebuffer: no flip.
    gl_Position = vec4(a_pos / u_screen * 2.0 - 1.0, 0.0, 1.0);
}
\0";

const FS: &str = "#version 300 es
precision mediump float;
in vec2 v_uv;
uniform sampler2D u_tex;
uniform int u_mode; // 0: blended texture, 1: solid colour, 2: opaque texture
uniform vec4 u_color;
out vec4 o;
void main() {
    if (u_mode == 1) {
        o = u_color;
    } else {
        vec4 t = texture(u_tex, v_uv);
        o = u_mode == 2 ? vec4(t.rgb, 1.0) : t;
    }
}
\0";

/// Textures Orbital keeps besides window contents.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Key {
    Chrome(usize),
    Popup,
    Fps,
    Cursor,
}

struct Tex {
    id: u32,
    w: u32,
    h: u32,
}

/// A client's dma-buf slot imported as a texture (B2: zero-copy window contents).
struct DmabufTex {
    image: Ptr,
    tex: u32,
}

struct Output {
    w: u32,
    h: u32,
    fbo: u32,
    _rb: u32,
    _gem: u32,
}

pub struct Gpu {
    egl: Egl,
    dpy: Ptr,
    gl: Gl,
    render: OwnedFd,
    u_screen: i32,
    u_mode: i32,
    u_color: i32,
    outputs: Vec<Output>,
    windows: HashMap<usize, Tex>,
    /// (window id, slot) -> imported client buffer.
    dmabufs: HashMap<(usize, usize), DmabufTex>,
    keyed: HashMap<Key, Tex>,
    current: usize,
    pub renderer: String,
    /// Windows drawn in the current frame (diagnostics).
    pub drawn: u32,
    /// Damage-limited drawing: the next `begin` clears and draws only inside this rectangle
    /// (x, y, w, h in output pixels). The compositor clears it again before the mirrors.
    pub scissor: Option<(i32, i32, i32, i32)>,
}

unsafe fn dlopen(name: &CStr) -> Ptr {
    unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) }
}

fn ioctl(fd: RawFd, req: u64, arg: *mut c_void) -> Result<(), String> {
    let r = unsafe { libc::ioctl(fd, req as _, arg) };
    if r != 0 {
        return Err(format!("ioctl {req:#x}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

impl Gpu {
    pub fn new() -> Result<Gpu, String> {
        if std::env::var("ORBITAL_GPU").as_deref() == Ok("0") {
            return Err("disabled by ORBITAL_GPU=0".into());
        }
        if std::path::Path::new("/etc/orbital-gpu.disable").exists() {
            return Err("disabled by /etc/orbital-gpu.disable".into());
        }
        let render = unsafe { libc::open(c"/dev/dri/renderD128".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if render < 0 {
            return Err(format!("render node: {}", std::io::Error::last_os_error()));
        }
        let render = unsafe { OwnedFd::from_raw_fd(render) };

        let egl_lib = unsafe { dlopen(c"libEGL.so.1") };
        let gles_lib = unsafe { dlopen(c"libGLESv2.so.2") };
        if egl_lib.is_null() || gles_lib.is_null() {
            return Err("libEGL.so.1 / libGLESv2.so.2 not found".into());
        }
        let get_proc: unsafe extern "C" fn(*const c_char) -> Ptr = unsafe {
            let p = libc::dlsym(egl_lib, c"eglGetProcAddress".as_ptr());
            if p.is_null() {
                return Err("no eglGetProcAddress".into());
            }
            std::mem::transmute(p)
        };
        let lookup = |lib: Ptr| {
            move |name: &CStr| {
                let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
                if p.is_null() { unsafe { get_proc(name.as_ptr()) } } else { p }
            }
        };
        let egl = unsafe { Egl::load(&lookup(egl_lib))? };
        let gl = unsafe { Gl::load(&lookup(gles_lib))? };

        unsafe {
            let dpy = (egl.eglGetPlatformDisplayEXT)(EGL_PLATFORM_SURFACELESS_MESA, std::ptr::null_mut(), std::ptr::null());
            if dpy.is_null() || (egl.eglInitialize)(dpy, std::ptr::null_mut(), std::ptr::null_mut()) == 0 {
                return Err(format!("eglInitialize: {:#x}", (egl.eglGetError)()));
            }
            (egl.eglBindAPI)(EGL_OPENGL_ES_API);
            let attrs = [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE];
            let ctx = (egl.eglCreateContext)(dpy, std::ptr::null_mut(), std::ptr::null_mut(), attrs.as_ptr());
            if ctx.is_null() || (egl.eglMakeCurrent)(dpy, std::ptr::null_mut(), std::ptr::null_mut(), ctx) == 0 {
                return Err(format!("GLES 3 context: {:#x}", (egl.eglGetError)()));
            }
            let renderer = CStr::from_ptr((gl.glGetString)(GL_RENDERER).cast()).to_string_lossy().into_owned();
            if renderer.contains("llvmpipe") || renderer.contains("softpipe") {
                // Software rendering would only add copies to the CPU path.
                return Err(format!("no GPU driver (Mesa chose {renderer})"));
            }

            let vs = Self::shader(&gl, GL_VERTEX_SHADER, VS)?;
            let fs = Self::shader(&gl, GL_FRAGMENT_SHADER, FS)?;
            let prog = (gl.glCreateProgram)();
            (gl.glAttachShader)(prog, vs);
            (gl.glAttachShader)(prog, fs);
            (gl.glBindAttribLocation)(prog, 0, c"a_pos".as_ptr());
            (gl.glBindAttribLocation)(prog, 1, c"a_uv".as_ptr());
            (gl.glLinkProgram)(prog);
            let mut ok = 0;
            (gl.glGetProgramiv)(prog, GL_LINK_STATUS, &mut ok);
            if ok == 0 {
                return Err("shader program did not link".into());
            }
            (gl.glUseProgram)(prog);
            (gl.glUniform1i)((gl.glGetUniformLocation)(prog, c"u_tex".as_ptr()), 0);
            let u_screen = (gl.glGetUniformLocation)(prog, c"u_screen".as_ptr());
            let u_mode = (gl.glGetUniformLocation)(prog, c"u_mode".as_ptr());
            let u_color = (gl.glGetUniformLocation)(prog, c"u_color".as_ptr());
            (gl.glEnableVertexAttribArray)(0);
            (gl.glEnableVertexAttribArray)(1);
            (gl.glBlendFuncSeparate)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA, GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            (gl.glPixelStorei)(GL_UNPACK_ALIGNMENT, 4);

            Ok(Gpu {
                egl,
                dpy,
                gl,
                render,
                u_screen,
                u_mode,
                u_color,
                outputs: Vec::new(),
                windows: HashMap::new(),
                dmabufs: HashMap::new(),
                keyed: HashMap::new(),
                current: 0,
                scissor: None,
                renderer,
                drawn: 0,
            })
        }
    }

    unsafe fn shader(gl: &Gl, kind: u32, src: &str) -> Result<u32, String> {
        unsafe {
            let s = (gl.glCreateShader)(kind);
            let p = src.as_ptr().cast::<c_char>();
            (gl.glShaderSource)(s, 1, &p, std::ptr::null());
            (gl.glCompileShader)(s);
            let mut ok = 0;
            (gl.glGetShaderiv)(s, GL_COMPILE_STATUS, &mut ok);
            if ok == 0 {
                let mut log = [0u8; 512];
                let mut n = 0;
                (gl.glGetShaderInfoLog)(s, log.len() as i32, &mut n, log.as_mut_ptr().cast());
                return Err(format!("shader: {}", String::from_utf8_lossy(&log[..n.max(0) as usize])));
            }
            Ok(s)
        }
    }

    /// A w x h screen buffer from the render node, as a framebuffer to render
    /// into. Returns its index and a dma-buf fd and pitch for the display to
    /// scan it out.
    pub fn add_output(&mut self, w: u32, h: u32) -> Result<(usize, OwnedFd, u32), String> {
        let pitch = w * 4;
        let rfd = std::os::fd::AsRawFd::as_raw_fd(&self.render);
        // struct drm_i915_gem_create { u64 size; u32 handle; u32 pad; }
        let mut create = [0u64; 2];
        create[0] = u64::from(pitch) * u64::from(h);
        ioctl(rfd, I915_GEM_CREATE, create.as_mut_ptr().cast())?;
        let gem = create[1] as u32;
        // struct drm_prime_handle { u32 handle; u32 flags; s32 fd; }
        let mut prime = [gem, (libc::O_CLOEXEC | libc::O_RDWR) as u32, u32::MAX];
        ioctl(rfd, PRIME_HANDLE_TO_FD, prime.as_mut_ptr().cast())?;
        let dmabuf = unsafe { OwnedFd::from_raw_fd(prime[2] as RawFd) };
        let dfd = std::os::fd::AsRawFd::as_raw_fd(&dmabuf);
        let gl = &self.gl;
        unsafe {
            let attrs = [
                EGL_WIDTH, w as i32, EGL_HEIGHT, h as i32,
                EGL_LINUX_DRM_FOURCC_EXT, DRM_FORMAT_ARGB8888,
                EGL_DMA_BUF_PLANE0_FD_EXT, dfd,
                EGL_DMA_BUF_PLANE0_OFFSET_EXT, 0,
                EGL_DMA_BUF_PLANE0_PITCH_EXT, pitch as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, 0, EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, 0,
                EGL_NONE,
            ];
            let dpy = self.dpy;
            let image = (self.egl.eglCreateImageKHR)(dpy, std::ptr::null_mut(), EGL_LINUX_DMA_BUF_EXT, std::ptr::null_mut(), attrs.as_ptr());
            if image.is_null() {
                return Err(format!("screen buffer EGLImage: {:#x}", (self.egl.eglGetError)()));
            }
            let (mut rb, mut fbo) = (0, 0);
            (gl.glGenRenderbuffers)(1, &mut rb);
            (gl.glBindRenderbuffer)(GL_RENDERBUFFER, rb);
            (gl.glEGLImageTargetRenderbufferStorageOES)(GL_RENDERBUFFER, image);
            (gl.glGenFramebuffers)(1, &mut fbo);
            (gl.glBindFramebuffer)(GL_FRAMEBUFFER, fbo);
            (gl.glFramebufferRenderbuffer)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, rb);
            if (gl.glCheckFramebufferStatus)(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE {
                return Err("screen framebuffer incomplete".into());
            }
            self.outputs.push(Output { w, h, fbo, _rb: rb, _gem: gem });
        }
        let idx = self.outputs.len() - 1;
        Ok((idx, dmabuf, pitch))
    }

    /// Start a frame on output `idx`, cleared to `bg`.
    pub fn begin(&mut self, idx: usize, bg: Color) {
        self.drawn = 0;
        let o = &self.outputs[idx];
        let gl = &self.gl;
        self.current = idx;
        unsafe {
            (gl.glBindFramebuffer)(GL_FRAMEBUFFER, o.fbo);
            (gl.glViewport)(0, 0, o.w as i32, o.h as i32);
            match self.scissor {
                Some((x, y, w, h)) => {
                    (gl.glEnable)(GL_SCISSOR_TEST);
                    (gl.glScissor)(x, y, w, h);
                }
                None => (gl.glDisable)(GL_SCISSOR_TEST),
            }
            (gl.glUniform2f)(self.u_screen, o.w as f32, o.h as f32);
            let c = bg.data;
            (gl.glClearColor)(
                ((c >> 16) & 0xff) as f32 / 255.0,
                ((c >> 8) & 0xff) as f32 / 255.0,
                (c & 0xff) as f32 / 255.0,
                1.0,
            );
            (gl.glClear)(GL_COLOR_BUFFER_BIT);
        }
    }

    /// Start a frame on output `idx` showing a `lw` x `lh` screen scaled to
    /// fit it (letterboxed): the mirror of the primary display.
    pub fn begin_mirror(&mut self, idx: usize, bg: Color, lw: u32, lh: u32) {
        self.begin(idx, Color::rgb(0, 0, 0));
        let o = &self.outputs[idx];
        let sc = (o.w as f32 / lw as f32).min(o.h as f32 / lh as f32);
        let (vw, vh) = ((lw as f32 * sc) as i32, (lh as f32 * sc) as i32);
        let (vx, vy) = ((o.w as i32 - vw) / 2, (o.h as i32 - vh) / 2);
        let gl = &self.gl;
        unsafe {
            (gl.glViewport)(vx, vy, vw, vh);
            (gl.glUniform2f)(self.u_screen, lw as f32, lh as f32);
        }
        // Fill the screen area with the desktop background (the rest stays black).
        self.fill(&Rect::new(0, 0, lw, lh), Color::rgba(bg.r(), bg.g(), bg.b(), 255));
    }

    /// Wait for the frame to be in memory (the display reads it directly).
    pub fn end(&mut self) {
        unsafe { (self.gl.glFinish)() };
    }

    fn quad(&self, dst: &Rect, mode: i32) {
        let (x0, y0) = (dst.left() as f32, dst.top() as f32);
        let (x1, y1) = (dst.right() as f32, dst.bottom() as f32);
        let pos = [x0, y0, x1, y0, x0, y1, x1, y1];
        let uv = [0.0f32, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let gl = &self.gl;
        unsafe {
            (gl.glUniform1i)(self.u_mode, mode);
            (gl.glVertexAttribPointer)(0, 2, GL_FLOAT, 0, 0, pos.as_ptr().cast());
            (gl.glVertexAttribPointer)(1, 2, GL_FLOAT, 0, 0, uv.as_ptr().cast());
            (gl.glDrawArrays)(GL_TRIANGLE_STRIP, 0, 4);
        }
    }

    /// A solid rectangle (output coordinates), blended by `color`'s alpha.
    pub fn fill(&mut self, dst: &Rect, color: Color) {
        let c = color.data;
        let a = ((c >> 24) & 0xff) as f32 / 255.0;
        let gl = &self.gl;
        unsafe {
            (gl.glUniform4f)(
                self.u_color,
                ((c >> 16) & 0xff) as f32 / 255.0,
                ((c >> 8) & 0xff) as f32 / 255.0,
                (c & 0xff) as f32 / 255.0,
                a,
            );
            if a < 1.0 { (gl.glEnable)(GL_BLEND) } else { (gl.glDisable)(GL_BLEND) }
        }
        self.quad(dst, 1);
    }

    /// Make `tex` hold a w x h image and upload `dirty` (image coordinates;
    /// all of it when the texture is new or resized) from `data`.
    fn upload(gl: &Gl, tex: &mut Option<Tex>, data: &[Color], w: u32, h: u32, dirty: Option<Rect>) {
        let fresh = !matches!(tex, Some(t) if t.w == w && t.h == h);
        unsafe {
            if fresh {
                let mut id = match tex.take() {
                    Some(t) => t.id,
                    None => 0,
                };
                if id == 0 {
                    (gl.glGenTextures)(1, &mut id);
                }
                (gl.glBindTexture)(GL_TEXTURE_2D, id);
                (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
                (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
                (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
                (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
                (gl.glPixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
                // Color is 0xAARRGGBB: B, G, R, A in memory.
                (gl.glTexImage2D)(GL_TEXTURE_2D, 0, GL_BGRA_EXT as i32, w as i32, h as i32, 0, GL_BGRA_EXT, GL_UNSIGNED_BYTE, data.as_ptr().cast());
                *tex = Some(Tex { id, w, h });
                return;
            }
            let t = tex.as_ref().unwrap();
            (gl.glBindTexture)(GL_TEXTURE_2D, t.id);
            let Some(d) = dirty else { return };
            let d = d.intersection(&Rect::new(0, 0, w, h));
            if d.is_empty() {
                return;
            }
            (gl.glPixelStorei)(GL_UNPACK_ROW_LENGTH, w as i32);
            let start = d.top() as usize * w as usize + d.left() as usize;
            (gl.glTexSubImage2D)(
                GL_TEXTURE_2D, 0, d.left(), d.top(), d.width() as i32, d.height() as i32,
                GL_BGRA_EXT, GL_UNSIGNED_BYTE, data[start..].as_ptr().cast(),
            );
            (gl.glPixelStorei)(GL_UNPACK_ROW_LENGTH, 0);
        }
    }

    /// A window's contents, w x h in `data`, drawn at `dst` (output
    /// coordinates, same size). `dirty` is what changed since last frame.
    pub fn window(&mut self, id: usize, data: &[Color], w: u32, h: u32, dirty: Option<Rect>, dst: &Rect, opaque: bool) {
        if w == 0 || h == 0 || data.len() < (w * h) as usize {
            return;
        }
        self.drawn += 1;
        let mut tex = self.windows.remove(&id);
        Self::upload(&self.gl, &mut tex, data, w, h, dirty);
        self.windows.insert(id, tex.unwrap());
        unsafe { if opaque { (self.gl.glDisable)(GL_BLEND) } else { (self.gl.glEnable)(GL_BLEND) } };
        self.quad(dst, if opaque { 2 } else { 0 });
    }

    /// One of Orbital's own images (title bar, popup, cursor), blended at
    /// `dst`; `changed` re-uploads it.
    pub fn image(&mut self, key: Key, data: &[Color], w: u32, h: u32, changed: bool, dst: &Rect) {
        if w == 0 || h == 0 || data.len() < (w * h) as usize {
            return;
        }
        let mut tex = self.keyed.remove(&key);
        Self::upload(&self.gl, &mut tex, data, w, h, if changed { Some(Rect::new(0, 0, w, h)) } else { None });
        self.keyed.insert(key, tex.unwrap());
        unsafe { (self.gl.glEnable)(GL_BLEND) };
        self.quad(dst, 0);
    }

    /// One pixel of the current frame (0xAARRGGBB) and the GL error state,
    /// for diagnostics.
    pub fn probe(&self, x: i32, y: i32) -> (u32, u32) {
        let mut rgba = [0u8; 4];
        unsafe {
            (self.gl.glReadPixels)(x, y, 1, 1, 0x1908 /* GL_RGBA */, GL_UNSIGNED_BYTE, rgba.as_mut_ptr().cast());
            let px = u32::from_be_bytes([rgba[3], rgba[0], rgba[1], rgba[2]]);
            (px, (self.gl.glGetError)())
        }
    }

    /// Read the current (just drawn) screen buffer back as BGRA bytes, top row first.
    pub fn read_frame(&self, w: u32, h: u32, out: &mut Vec<u8>) {
        out.resize(w as usize * h as usize * 4, 0);
        unsafe {
            (self.gl.glReadPixels)(0, 0, w as i32, h as i32, 0x1908 /* GL_RGBA */, GL_UNSIGNED_BYTE, out.as_mut_ptr().cast());
        }
        for px in out.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
    }

    pub fn has_image(&self, key: Key) -> bool {
        self.keyed.contains_key(&key)
    }

    /// Import a client's dma-buf (window `win`, buffer slot `slot`) as a texture. The fd is
    /// only borrowed: EGL dups what it needs. Replaces what the slot held before.
    #[allow(clippy::too_many_arguments)]
    pub fn attach_dmabuf(&mut self, win: usize, slot: usize, fd: RawFd, w: u32, h: u32, fourcc: u32, stride: u32, offset: u32, modifier: u64) -> Result<(), String> {
        self.drop_dmabuf(win, slot);
        unsafe {
            let attrs = [
                EGL_WIDTH, w as i32, EGL_HEIGHT, h as i32,
                EGL_LINUX_DRM_FOURCC_EXT, fourcc as i32,
                EGL_DMA_BUF_PLANE0_FD_EXT, fd,
                EGL_DMA_BUF_PLANE0_OFFSET_EXT, offset as i32,
                EGL_DMA_BUF_PLANE0_PITCH_EXT, stride as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, (modifier & 0xffff_ffff) as i32,
                EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (modifier >> 32) as i32,
                EGL_NONE,
            ];
            let image = (self.egl.eglCreateImageKHR)(self.dpy, std::ptr::null_mut(), EGL_LINUX_DMA_BUF_EXT, std::ptr::null_mut(), attrs.as_ptr());
            if image.is_null() {
                return Err(format!("window dma-buf EGLImage: {:#x}", (self.egl.eglGetError)()));
            }
            let gl = &self.gl;
            let mut tex = 0;
            (gl.glGenTextures)(1, &mut tex);
            (gl.glBindTexture)(GL_TEXTURE_2D, tex);
            (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (gl.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (gl.glEGLImageTargetTexture2DOES)(GL_TEXTURE_2D, image);
            let err = (gl.glGetError)();
            if err != 0 {
                (gl.glDeleteTextures)(1, &tex);
                (self.egl.eglDestroyImageKHR)(self.dpy, image);
                return Err(format!("window dma-buf texture: GL error {err:#x}"));
            }
            self.dmabufs.insert((win, slot), DmabufTex { image, tex });
        }
        Ok(())
    }

    fn drop_dmabuf(&mut self, win: usize, slot: usize) {
        if let Some(d) = self.dmabufs.remove(&(win, slot)) {
            unsafe {
                (self.gl.glDeleteTextures)(1, &d.tex);
                (self.egl.eglDestroyImageKHR)(self.dpy, d.image);
            }
        }
    }

    /// Drop all of a window's imported buffers (window closed or re-attaching after a resize).
    pub fn drop_dmabufs(&mut self, win: usize) {
        let slots: Vec<usize> = self.dmabufs.keys().filter(|k| k.0 == win).map(|k| k.1).collect();
        for slot in slots {
            self.drop_dmabuf(win, slot);
        }
    }

    pub fn has_dmabuf(&self, win: usize, slot: usize) -> bool {
        self.dmabufs.contains_key(&(win, slot))
    }

    /// Draw the window's imported buffer `slot` at `dst`; false when the slot is not attached.
    pub fn window_dmabuf(&mut self, win: usize, slot: usize, dst: &Rect, opaque: bool) -> bool {
        let Some(d) = self.dmabufs.get(&(win, slot)) else { return false };
        self.drawn += 1;
        unsafe {
            (self.gl.glBindTexture)(GL_TEXTURE_2D, d.tex);
            if opaque { (self.gl.glDisable)(GL_BLEND) } else { (self.gl.glEnable)(GL_BLEND) }
        }
        self.quad(dst, if opaque { 2 } else { 0 });
        true
    }

    /// A window went away: drop its textures.
    pub fn forget_window(&mut self, id: usize) {
        self.drop_dmabufs(id);
        for tex in [self.windows.remove(&id), self.keyed.remove(&Key::Chrome(id))].into_iter().flatten() {
            unsafe { (self.gl.glDeleteTextures)(1, &tex.id) };
        }
    }
}

