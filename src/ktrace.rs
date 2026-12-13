//! SP3 input-latency trace (old-tracker#20): with /etc/cosmic-keytrace.enable every stage of the key path appends
//! `<unix us> <stage> <pid> <detail>` to /scheme/shm/keytrace.log (shared clock, so lines from usbhidd, orbital and
//! the comp merge into one timeline). Off: one cached bool.
use std::{io::Write, sync::OnceLock};

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::path::Path::new("/etc/cosmic-keytrace.enable").exists())
}

pub fn now_us() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0)
}

pub fn ktrace(stage: &str, detail: &str) {
    if !on() {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("/scheme/shm/keytrace.log") {
        let _ = writeln!(f, "{} {} {} {}", now_us(), stage, std::process::id(), detail);
    }
}

