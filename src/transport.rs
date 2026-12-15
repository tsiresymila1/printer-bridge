//! Printer discovery + byte delivery: USB (libusb), network (TCP), Bluetooth (RFCOMM, BlueZ-paired).
use serde_json::{json, Value};
use std::{io::Write, net::TcpStream, process::Command, time::Duration};

pub fn list() -> Vec<Value> {
    let mut v = usb_list();
    v.extend(bt_list());
    v
}

fn usb_list() -> Vec<Value> {
    let Ok(devs) = rusb::devices() else { return vec![] };
    devs.iter()
        .filter_map(|d| {
            let desc = d.device_descriptor().ok()?;
            let is_printer = d.config_descriptor(0).ok()?.interfaces()
                .any(|i| i.descriptors().any(|x| x.class_code() == 7));
            if !is_printer { return None; }
            let name = d.open().ok()
                .and_then(|h| h.read_product_string_ascii(&desc).ok())
                .unwrap_or_else(|| format!("USB {:04x}:{:04x}", desc.vendor_id(), desc.product_id()));
            Some(json!({
                "name": name,
                "address": format!("usb:{:04x}:{:04x}", desc.vendor_id(), desc.product_id()),
                "vendorId": desc.vendor_id().to_string(),
                "productId": desc.product_id().to_string(),
                "connectionType": "USB",
                "isConnected": true,
            }))
        })
        .collect()
}

// ponytail: only already-paired devices (pair once with bluetoothctl); no in-app scan/pairing.
fn bt_list() -> Vec<Value> {
    let Ok(o) = Command::new("bluetoothctl").args(["devices", "Paired"]).output() else { return vec![] };
    String::from_utf8_lossy(&o.stdout).lines()
        .filter_map(|l| {
            let mut p = l.splitn(3, ' ');
            (p.next()? == "Device").then_some(())?;
            let (addr, name) = (p.next()?, p.next().unwrap_or(""));
            Some(json!({"name": name, "address": addr, "connectionType": "BLE", "isConnected": false}))
        })
        .collect()
}

pub fn send(address: &str, data: &[u8]) -> Result<(), String> {
    if let Some(rest) = address.strip_prefix("usb:") {
        let (v, p) = rest.split_once(':').ok_or("bad usb address")?;
        send_usb(u16::from_str_radix(v, 16).map_err(|e| e.to_string())?,
                 u16::from_str_radix(p, 16).map_err(|e| e.to_string())?, data)
    } else {
        send_rfcomm(address, data)
    }
}

/// The on-board USB hub of some tablets drops ports repeatedly ("disabled by hub"): the printer vanishes and is back
/// a few seconds later. Retry until it is back and accepts the first chunk. A failure AFTER bytes were accepted is not
/// retried: the printer may already have printed part of the ticket and a retry would print it twice.
fn send_usb(vid: u16, pid: u16, data: &[u8]) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        match try_send_usb(vid, pid, data) {
            Ok(()) => return Ok(()),
            Err((e, started)) => {
                if started || std::time::Instant::now() >= deadline { return Err(e); }
                std::thread::sleep(Duration::from_millis(400));
            }
        }
    }
}

/// Err((message, bytes_already_accepted)).
fn try_send_usb(vid: u16, pid: u16, data: &[u8]) -> Result<(), (String, bool)> {
    let f = |e: String| (e, false);
    // look the device up ourselves so the error says WHY (unplugged vs. cannot open), not a generic "not found"
    let dev = rusb::devices().map_err(|e| f(format!("usb list: {e}")))?.iter()
        .find(|d| d.device_descriptor().map(|x| x.vendor_id() == vid && x.product_id() == pid).unwrap_or(false))
        .ok_or_else(|| f(format!("usb printer {vid:04x}:{pid:04x} not found (unplugged?)")))?;
    let h = dev.open().map_err(|e| f(format!("usb open {vid:04x}:{pid:04x}: {e}")))?;
    let cfg = h.device().active_config_descriptor().map_err(|e| f(e.to_string()))?;
    let (iface, ep) = cfg.interfaces()
        .flat_map(|i| i.descriptors().collect::<Vec<_>>())
        .filter(|d| d.class_code() == 7)
        .find_map(|d| {
            d.endpoint_descriptors()
                .find(|e| e.direction() == rusb::Direction::Out && e.transfer_type() == rusb::TransferType::Bulk)
                .map(|e| (d.interface_number(), e.address()))
        })
        .ok_or_else(|| f("no bulk OUT endpoint".into()))?;
    let _ = h.set_auto_detach_kernel_driver(true);
    h.claim_interface(iface).map_err(|e| f(format!("usb claim interface {iface}: {e} (another driver/process holds it?)")))?;
    let mut started = false;
    for chunk in data.chunks(4096) {
        h.write_bulk(ep, chunk, Duration::from_secs(10)).map_err(|e| (format!("usb write: {e}"), started))?;
        started = true;
    }
    Ok(())
}

pub fn send_network(host: &str, port: u16, data: &[u8]) -> Result<(), String> {
    let addr = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
        .map_err(|e| e.to_string())?.next().ok_or("bad host")?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    s.write_all(data).map_err(|e| e.to_string())?;
    s.flush().map_err(|e| e.to_string())
}

// RFCOMM socket straight to the printer; channel 1 (SPP default on thermal printers).
#[cfg(target_os = "linux")]
fn send_rfcomm(mac: &str, data: &[u8]) -> Result<(), String> {
    use std::os::fd::{FromRawFd, OwnedFd};
    #[repr(C, packed)]
    struct SockaddrRc { family: u16, bdaddr: [u8; 6], channel: u8 }
    let mut bd = [0u8; 6];
    let parts: Vec<_> = mac.split(':').collect();
    if parts.len() != 6 { return Err("bad bluetooth address".into()); }
    for (i, p) in parts.iter().enumerate() {
        bd[5 - i] = u8::from_str_radix(p, 16).map_err(|e| e.to_string())?; // bdaddr is little-endian
    }
    unsafe {
        let fd = libc::socket(libc::AF_BLUETOOTH, libc::SOCK_STREAM, 3 /* BTPROTO_RFCOMM */);
        if fd < 0 { return Err("rfcomm socket failed".into()); }
        let owned = OwnedFd::from_raw_fd(fd);
        let sa = SockaddrRc { family: libc::AF_BLUETOOTH as u16, bdaddr: bd, channel: 1 };
        if libc::connect(fd, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<SockaddrRc>() as u32) < 0 {
            return Err(format!("rfcomm connect: {}", std::io::Error::last_os_error()));
        }
        let mut f = std::fs::File::from(owned);
        f.write_all(data).map_err(|e| e.to_string())
    }
}
#[cfg(not(target_os = "linux"))]
fn send_rfcomm(_: &str, _: &[u8]) -> Result<(), String> { Err("bluetooth only on Linux".into()) }
