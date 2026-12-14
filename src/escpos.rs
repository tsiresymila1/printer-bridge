//! JSON command list -> ESC/POS bytes. Mirrors the old Dart PrinterCommandParser (80mm, 576 dots, 48 cols).
use base64::Engine;
use serde_json::Value;

const DOTS: u32 = 576;
const COLS: usize = 48;

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }
fn n(v: &Value, k: &str, d: i64) -> i64 {
    match v.get(k) {
        Some(Value::Number(x)) => x.as_i64().unwrap_or(d),
        Some(Value::String(x)) => x.parse().unwrap_or(d),
        _ => d,
    }
}
fn b(v: &Value, k: &str) -> bool { v.get(k).and_then(Value::as_bool).unwrap_or(false) }

pub fn parse(json: &str) -> Result<Vec<u8>, String> {
    let doc: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let cmds = doc["commands"].as_array().ok_or("missing commands")?;
    let mut out = vec![0x1B, 0x40];
    for c in cmds {
        match s(c, "type").unwrap_or("") {
            "text" => out.extend(text(c)),
            "row" => out.extend(row(c)),
            "qrcode" => out.extend(qrcode(c)),
            "barcode" => out.extend(barcode(c)),
            "image" => out.extend(image(c)),
            "feed" => out.extend([0x1B, 0x64, n(c, "lines", 1).clamp(0, 255) as u8]),
            "divider" => {
                out.extend(s(c, "text").unwrap_or("-").bytes().cycle().take(COLS).collect::<Vec<_>>());
                out.push(b'\n');
            }
            "cut" => {
                let m = if s(c, "mode") == Some("partial") { 1 } else { 0 };
                out.extend([0x1B, 0x64, 3, 0x1D, 0x56, m]);
            }
            "raw" => out.extend(raw(c)),
            "init" => out.extend([0x1B, 0x40]),
            _ => {}
        }
    }
    Ok(out)
}

fn style(c: &Value) -> Vec<u8> {
    let align = match s(c, "align") { Some("center") => 1, Some("right") => 2, _ => 0 };
    let size = n(c, "size", 1).clamp(1, 8) as u8;
    let mut o = vec![
        0x1B, 0x61, align,
        0x1B, 0x45, b(c, "bold") as u8,
        0x1B, 0x2D, b(c, "underline") as u8,
        0x1D, 0x42, b(c, "reverse") as u8,
        0x1B, 0x4D, (s(c, "font") == Some("B")) as u8,
        0x1D, 0x21, ((size - 1) << 4) | (size - 1),
    ];
    // ponytail: numeric codeTable only (ESC t n); named esc_pos_utils tables not ported.
    if let Some(t) = c.get("codeTable").and_then(Value::as_u64) { o.extend([0x1B, 0x74, t as u8]); }
    o
}

fn encode(txt: &str, enc: &str) -> Vec<u8> {
    match enc {
        "utf8" => txt.as_bytes().to_vec(),
        "latin1" => txt.chars().map(|c| if (c as u32) < 256 { c as u8 } else { b'?' }).collect(),
        _ => txt.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' }).collect(),
    }
}

fn text(c: &Value) -> Vec<u8> {
    let mut o = style(c);
    o.extend(encode(s(c, "data").unwrap_or(""), s(c, "encoding").unwrap_or("ascii")));
    o.push(b'\n');
    o
}

fn row(c: &Value) -> Vec<u8> {
    let mut o = vec![];
    let mut col = 0u32;
    for cell in c["columns"].as_array().into_iter().flatten() {
        let w = n(cell, "width", 4).clamp(1, 12) as u32;
        let (start, width) = (col * DOTS / 12, w * DOTS / 12);
        o.extend(style(cell));
        let (body, text_w) = match s(cell, "type").unwrap_or("text") {
            "text" => {
                let t = encode(s(cell, "text").unwrap_or(""), "ascii");
                let size = n(cell, "size", 1).clamp(1, 8) as u32;
                let tw = t.len() as u32 * 12 * size; // ponytail: assumes font A, 12 dots/char
                (t, tw)
            }
            "image" => (image(cell), 0),
            "barcode" => (barcode(cell), 0),
            "qrcode" => (qrcode(cell), 0),
            "raw" => (raw(cell), 0),
            _ => continue,
        };
        let pos = match s(cell, "align") {
            Some("center") => start + width.saturating_sub(text_w) / 2,
            Some("right") => start + width.saturating_sub(text_w),
            _ => start,
        };
        // ESC a 0 so the absolute position (ESC $) isn't re-aligned by the printer
        o.extend([0x1B, 0x61, 0, 0x1B, 0x24, (pos & 255) as u8, (pos >> 8) as u8]);
        o.extend(body);
        col += w;
    }
    o.push(b'\n');
    o
}

fn qrcode(c: &Value) -> Vec<u8> {
    let data = s(c, "data").unwrap_or("").as_bytes();
    let size = n(c, "size", 6).clamp(1, 8) as u8;
    let l = data.len() + 3;
    let mut o = vec![
        0x1D, 0x28, 0x6B, 4, 0, 0x31, 0x41, 0x32, 0,
        0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x43, size,
        0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x45, 0x30,
        0x1D, 0x28, 0x6B, (l & 255) as u8, (l >> 8) as u8, 0x31, 0x50, 0x30,
    ];
    o.extend(data);
    o.extend([0x1D, 0x28, 0x6B, 3, 0, 0x31, 0x51, 0x30]);
    o
}

fn barcode(c: &Value) -> Vec<u8> {
    let mut data = s(c, "data").unwrap_or("").as_bytes().to_vec();
    let (m, fmt128) = match s(c, "format").unwrap_or("code128").to_lowercase().as_str() {
        "upca" => (65, false), "ean13" => (67, false), "ean8" => (68, false),
        "code39" => (69, false), "code93" => (72, false), _ => (73, true),
    };
    if fmt128 && !data.starts_with(b"{") { data.splice(0..0, *b"{B"); }
    let tp = match s(c, "textPos") { Some("none") => 0, Some("above") => 1, Some("both") => 3, _ => 2 };
    let mut o = vec![
        0x1D, 0x68, n(c, "height", 162).clamp(1, 255) as u8,
        0x1D, 0x77, n(c, "width", 3).clamp(2, 6) as u8,
        0x1D, 0x48, tp,
        0x1D, 0x6B, m, data.len().min(255) as u8,
    ];
    o.extend(&data[..data.len().min(255)]);
    o
}

fn raw(c: &Value) -> Vec<u8> {
    let mut o = vec![];
    for it in c["bytes"].as_array().into_iter().flatten() {
        match it {
            Value::String(x) => match x.strip_prefix("0x").and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(v) => o.push(v),
                None => o.extend(x.bytes()),
            },
            Value::Number(x) => o.push(x.as_u64().unwrap_or(0) as u8),
            _ => {}
        }
    }
    o
}

fn load_image(c: &Value) -> Option<image::DynamicImage> {
    let bytes = if let Some(p) = s(c, "path") {
        std::fs::read(p).ok()?
    } else if let Some(u) = s(c, "url") {
        let mut v = vec![];
        std::io::Read::read_to_end(&mut ureq::get(u).call().ok()?.into_reader(), &mut v).ok()?;
        v
    } else if let Some(d) = s(c, "base64") {
        base64::engine::general_purpose::STANDARD.decode(d.rsplit("base64,").next()?).ok()?
    } else {
        return None;
    };
    image::load_from_memory(&bytes).ok()
}

fn image(c: &Value) -> Vec<u8> {
    let Some(img) = load_image(c) else { return vec![] };
    let w = n(c, "width", 384).clamp(8, DOTS as i64) as u32;
    let h = match c.get("height").and_then(Value::as_i64) {
        Some(h) => h.clamp(1, 4000) as u32,
        None => (img.height() * w / img.width().max(1)).max(1),
    };
    let rgba = img.resize_exact(w, h, image::imageops::FilterType::Triangle).to_rgba8();
    let row_bytes = w.div_ceil(8);
    let mut o = vec![0x1D, 0x76, 0x30, 0, (row_bytes & 255) as u8, (row_bytes >> 8) as u8, (h & 255) as u8, (h >> 8) as u8];
    for y in 0..h {
        for xb in 0..row_bytes {
            let mut byte = 0u8;
            for bit in 0..8 {
                let x = xb * 8 + bit;
                if x < w {
                    let p = rgba.get_pixel(x, y).0;
                    // composite on white, then threshold like the Dart version (r > 128 = white)
                    let l = (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000;
                    let l = (l * p[3] as u32 + 255 * (255 - p[3] as u32)) / 255;
                    if l <= 128 { byte |= 0x80 >> bit; }
                }
            }
            o.push(byte);
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basic_doc() {
        let b = parse(r#"{"commands":[{"type":"text","data":"Hi","align":"center","bold":true},{"type":"feed","lines":2},{"type":"raw","bytes":["0x1B",64,"A"]},{"type":"cut"}]}"#).unwrap();
        assert_eq!(&b[..2], [0x1B, 0x40]);
        assert!(b.windows(5).any(|w| w == [0x1B, 0x61, 1, 0x1B, 0x45]));
        assert!(b.windows(3).any(|w| w == [b'H', b'i', b'\n']));
        assert!(b.windows(3).any(|w| w == [0x1B, 0x64, 2]));
        assert!(b.windows(3).any(|w| w == [0x1B, 64, b'A']));
        assert!(b.ends_with(&[0x1D, 0x56, 0]));
    }
}
