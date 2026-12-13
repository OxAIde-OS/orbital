//! SP3 input-latency trace (old-tracker#20): with /etc/cosmic-keytrace.enable every stage of the key path appends
//! `<unix us> <stage> <pid> <detail>` to /scheme/shm/keytrace.log (shared clock, so lines from usbhidd, orbital and
//! the comp merge into one timeline). Off: one cached bool.
use std::{io::Write, sync::OnceLock};

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::path::Path::new("/etc/cosmic-keytrace.enable").exists();
        eprintln!("ktrace: pid {} flag {}", std::process::id(), if on { "on" } else { "off (no /etc/cosmic-keytrace.enable)" });
        on
    })
}

pub fn now_us() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0)
}

pub fn ktrace(stage: &str, detail: &str) {
    if !on() {
        return;
    }
    // Boot-time drivers may not have the shm scheme in their namespace: fall back to /tmp (same file name).
    for path in ["/scheme/shm/keytrace.log", "/tmp/keytrace.log"] {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{} {} {} {}", now_us(), stage, std::process::id(), detail);
            return;
        }
    }
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| eprintln!("ktrace: pid {} cannot open /scheme/shm/keytrace.log nor /tmp/keytrace.log", std::process::id()));
}

