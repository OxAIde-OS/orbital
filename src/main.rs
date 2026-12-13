#![forbid(clippy::unwrap_used)]
#![forbid(clippy::expect_used)]

use log::{error, info, warn};
use redox_log::{OutputBuilder, RedoxLogger};
use std::{env, process::Command, rc::Rc};

use config::Config;
use core::Orbital;

mod ktrace;
mod gpu;
mod compositor;
mod config;
mod core;
mod scheme;
mod stream;
#[cfg(feature = "wayland")]
mod wayland;
mod widget;
mod window;
mod window_order;

/// Run orbital main event loop, starting a login command before entering the event loop.
fn orbital() -> Result<(), String> {
    // Ignore possible errors while enabling logging
    let mut logger = RedoxLogger::new().with_output(
        OutputBuilder::stdout()
            .with_filter(log::LevelFilter::Warn)
            .with_ansi_escape_codes()
            .build(),
    );
    // Info and up also to the logging scheme (/scheme/logging/gui/orbital),
    // so logd sinks (e.g. netlogd) get them: which compositor runs, errors.
    if let Ok(b) = OutputBuilder::in_redox_logging_scheme("gui", "orbital", "orbital.log") {
        logger = logger.with_output(b.with_filter(log::LevelFilter::Info).flush_on_newline(true).build());
    }
    let _ = logger.with_process_name("orbital".into()).enable();

    let mut args = env::args().skip(1);
    let vt = env::var("VT").expect("`VT` environment variable not set");
    unsafe {
        env::remove_var("VT");
    }
    let (scheme_name, login_cmd) = match args.next().ok_or("no login manager argument")? {
        arg if arg == "--scheme" => {
            let scheme_name = args.next().ok_or("no scheme name argument")?;
            let login_cmd = args.next().ok_or("no login manager argument")?;
            (scheme_name, login_cmd)
        }
        login_cmd => ("orbital".to_owned(), login_cmd),
    };

    let config = Rc::new(Config::from_path("/usr/share/ui/orbital.toml"));
    #[cfg(feature = "wayland")]
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", "/tmp");
    }

    let orbital = Orbital::open_display(config)
        .map_err(|e| format!("could not open display, caused by: {}", e))?;

    // Activate Orbital's own VT (inputd numbers consumers in open order, so
    // the VT= from init may be a console's VT, and then neither keys nor the
    // display would reach Orbital).
    let own = orbital.own_vt().map(|v| v.to_string());
    if let Some(own) = own.as_deref() {
        if own != vt {
            warn!("VT={vt} requested but this Orbital is VT {own}: activating {own}");
        }
    }
    let vt = own.unwrap_or(vt);
    match Command::new("inputd").arg("-A").arg(&vt).status() {
        Ok(status) => {
            if !status.success() {
                warn!("inputd -A '{}' exited with status: {:?}", vt, status);
            }
        }
        Err(err) => {
            warn!("inputd -A '{}' failed to run with error: {}", vt, err);
        }
    }

    orbital
        .run(&scheme_name, Command::new(login_cmd).args(args))
        .map_err(|e| format!("error in main loop, caused by {}", e))
}

/// Start orbital. This will start orbital main event loop.
///
/// Startup messages and errors are logged to RedoxLogger with filter set to DEBUG
fn main() {
    redox_log::RedoxLogger::init_timezone();
    // Orbital's stderr goes nowhere: keep panics where they can be read.
    std::panic::set_hook(Box::new(|info| {
        crate::core::orbital_note(&format!("orbital PANIC: {info}"));
    }));
    match orbital() {
        Ok(()) => {
            info!("ran to completion successfully, exiting with status=0");
            std::process::exit(0);
        }
        Err(e) => {
            crate::core::orbital_note(&format!("orbital: error during daemon execution, exiting with status=1: {e}"));
            std::process::exit(1);
        }
    }
}
