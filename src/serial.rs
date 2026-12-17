//! Raw serial port (USB-serial / CDC-ACM) for the ticket kiosk: list, write, and a broadcast of everything received.
//! 8N1, no flow control, raw bytes (the protocol belongs to the web page).
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    sync::{Arc, LazyLock, Mutex},
};
use tokio::sync::broadcast;

pub struct Port {
    file: Mutex<File>,
    pub rx: broadcast::Sender<Vec<u8>>,
}

static OPEN: LazyLock<Mutex<HashMap<String, Arc<Port>>>> = LazyLock::new(Default::default);

/// The bridge runs as root: only serial adapters may be opened (never ttyGS0, the console, or other files).
fn allowed(path: &str) -> bool {
    path == "/dev/kiosque"
        || ["/dev/ttyUSB", "/dev/ttyACM"].iter().any(|p| path.strip_prefix(p).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
}

pub fn list() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir("/dev").into_iter().flatten().flatten()
        .map(|e| e.path().to_string_lossy().into_owned())
        .filter(|p| allowed(p))
        .collect();
    v.sort_by_key(|p| (p != "/dev/kiosque", p.clone())); // the configured kiosk adapter first
    v
}

fn speed(baud: u64) -> Result<libc::speed_t, String> {
    Ok(match baud {
        1200 => libc::B1200, 2400 => libc::B2400, 4800 => libc::B4800, 9600 => libc::B9600, 19200 => libc::B19200,
        38400 => libc::B38400, 57600 => libc::B57600, 115200 => libc::B115200, 230400 => libc::B230400,
        b => return Err(format!("unsupported baud {b}")),
    })
}

fn configure(f: &File, baud: u64) -> Result<(), String> {
    let s = speed(baud)?;
    // SAFETY: fd is valid for the lifetime of `f`; termios is fully initialised by tcgetattr before use.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(f.as_raw_fd(), &mut t) != 0 { return Err(format!("not a serial port: {}", std::io::Error::last_os_error())); }
        libc::cfmakeraw(&mut t);
        t.c_cflag |= libc::CLOCAL | libc::CREAD;
        t.c_cflag &= !(libc::CSTOPB | libc::CRTSCTS);
        t.c_cc[libc::VMIN] = 1;
        t.c_cc[libc::VTIME] = 0;
        libc::cfsetispeed(&mut t, s);
        libc::cfsetospeed(&mut t, s);
        if libc::tcsetattr(f.as_raw_fd(), libc::TCSANOW, &t) != 0 { return Err(std::io::Error::last_os_error().to_string()); }
    }
    Ok(())
}

/// Open (or reuse) a port. A given `baud` reconfigures an already open port.
pub fn open(path: &str, baud: Option<u64>) -> Result<Arc<Port>, String> {
    if !allowed(path) { return Err(format!("port not allowed: {path}")); }
    open_any(path, baud)
}

fn open_any(path: &str, baud: Option<u64>) -> Result<Arc<Port>, String> {
    let mut ports = OPEN.lock().unwrap();
    if let Some(p) = ports.get(path) {
        if let Some(b) = baud { configure(&p.file.lock().unwrap(), b)?; }
        return Ok(p.clone());
    }
    let file = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOCTTY).open(path).map_err(|e| format!("open {path}: {e}"))?;
    configure(&file, baud.unwrap_or(9600))?;
    let mut reader = file.try_clone().map_err(|e| e.to_string())?;
    let port = Arc::new(Port { file: Mutex::new(file), rx: broadcast::channel(256).0 });
    ports.insert(path.to_string(), port.clone());
    let (p, path) = (port.clone(), path.to_string());
    std::thread::spawn(move || {
        let mut buf = [0u8; 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(n) if n > 0 => { let _ = p.rx.send(buf[..n].to_vec()); }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                _ => break, // unplugged (the hub of some tablets drops ports): forget it, the next call reopens
            }
        }
        let mut ports = OPEN.lock().unwrap();
        if ports.get(&path).is_some_and(|cur| Arc::ptr_eq(cur, &p)) { ports.remove(&path); }
        let _ = p.rx.send(Vec::new()); // empty chunk = closed
    });
    Ok(port)
}

impl Port {
    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        self.file.lock().unwrap().write_all(data).map_err(|e| format!("serial write: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;

    #[test]
    fn only_serial_adapters_are_allowed() {
        for ok in ["/dev/kiosque", "/dev/ttyUSB0", "/dev/ttyACM12"] { assert!(allowed(ok), "{ok}"); }
        for no in ["/dev/ttyGS0", "/dev/ttyS2", "/dev/ttyUSB", "/dev/ttyUSB0/../sda", "/etc/shadow", "/dev/mmcblk0"] { assert!(!allowed(no), "{no}"); }
    }

    #[test]
    fn bytes_go_both_ways_through_a_pty() {
        let (mut m, mut s) = (0, 0);
        let mut name = [0 as libc::c_char; 128];
        let rc = unsafe { libc::openpty(&mut m, &mut s, name.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut()) };
        assert_eq!(rc, 0);
        let path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }.to_str().unwrap().to_string();
        let mut device = unsafe { File::from_raw_fd(m) };
        let port = open_any(&path, Some(115200)).unwrap();
        let mut rx = port.rx.subscribe();
        port.write(b"PRINT\r\n\x00\xff").unwrap();
        let mut got = [0u8; 9];
        device.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"PRINT\r\n\x00\xff"); // raw: no newline translation
        device.write_all(b"OK\n").unwrap();
        let mut all = Vec::new();
        while all.len() < 3 { all.extend(rx.blocking_recv().unwrap()); }
        assert_eq!(all, b"OK\n");
        unsafe { libc::close(s) };
    }
}
