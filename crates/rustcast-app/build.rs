//! Embeds the crisp white VantaCast lightning-bolt logo (just the bolt, transparent background)
//! directly into `VantaCast.exe` as its native Windows application icon (File Explorer, Taskbar, Alt-Tab).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn render_bolt_bgra_bottom_up(size: u32) -> Vec<u8> {
    let pts: [(f32, f32); 7] = [
        (0.58, 0.08),
        (0.16, 0.55),
        (0.50, 0.55),
        (0.42, 0.92),
        (0.84, 0.45),
        (0.50, 0.45),
        (0.58, 0.08),
    ];
    let half_stroke = if size <= 20 { 0.082f32 } else { 0.062f32 };
    let mut bgra = vec![0u8; (size * size * 4) as usize];

    for py in 0..size {
        let flipped_y = size - 1 - py; // ICO DIB pixel rows are bottom-up
        for px in 0..size {
            let mut hit = 0u32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let u = (px as f32 + (sx as f32 + 0.5) * 0.25) / size as f32;
                    let v = (py as f32 + (sy as f32 + 0.5) * 0.25) / size as f32;
                    let mut min_d2 = f32::MAX;
                    for seg in pts.windows(2) {
                        let (ax, ay) = seg[0];
                        let (bx, by) = seg[1];
                        let vx = bx - ax;
                        let vy = by - ay;
                        let len2 = vx * vx + vy * vy;
                        let t = if len2 > 1e-6 {
                            (((u - ax) * vx + (v - ay) * vy) / len2).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let dx = u - (ax + vx * t);
                        let dy = v - (ay + vy * t);
                        min_d2 = min_d2.min(dx * dx + dy * dy);
                    }
                    if min_d2 <= half_stroke * half_stroke {
                        hit += 1;
                    }
                }
            }
            if hit > 0 {
                let idx = ((flipped_y * size + px) * 4) as usize;
                let a = ((hit as f32 / 16.0) * 255.0).round() as u8;
                bgra[idx] = 250; // B
                bgra[idx + 1] = 248; // G
                bgra[idx + 2] = 248; // R
                bgra[idx + 3] = a; // A
            }
        }
    }
    bgra
}

fn build_ico_dib_entry(size: u32) -> Vec<u8> {
    let xor_pixels = render_bolt_bgra_bottom_up(size);
    let and_stride = ((size.div_ceil(8) + 3) & !3) as usize;
    let and_mask = vec![0u8; and_stride * size as usize];

    let mut dib = Vec::with_capacity(40 + xor_pixels.len() + and_mask.len());
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&((xor_pixels.len() + and_mask.len()) as u32).to_le_bytes());
    dib.extend_from_slice(&[0u8; 16]); // pels/colors
    dib.extend_from_slice(&xor_pixels);
    dib.extend_from_slice(&and_mask);
    dib
}

fn write_multi_res_ico(path: &Path) -> std::io::Result<()> {
    let sizes = [16u32, 32, 48, 64];
    let entries: Vec<(u32, Vec<u8>)> = sizes
        .iter()
        .map(|&s| (s, build_ico_dib_entry(s)))
        .collect();

    let mut out = Vec::new();
    // ICONDIR header (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // type = ICO
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());

    let mut offset = (6 + 16 * entries.len()) as u32;
    for &(size, ref data) in &entries {
        let dim = if size >= 256 { 0u8 } else { size as u8 };
        out.push(dim); // width
        out.push(dim); // height
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bpp
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in entries {
        out.extend_from_slice(&data);
    }
    fs::write(path, out)
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(kits)
        .ok()?
        .flatten()
        .map(|e| e.path().join("x64").join("rc.exe"))
        .filter(|p| p.exists())
        .collect();
    versions.sort();
    versions.pop()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let Ok(out_dir) = env::var("OUT_DIR").map(PathBuf::from) else {
        return;
    };
    let ico_path = out_dir.join("vantacast.ico");
    let rc_path = out_dir.join("vantacast.rc");
    let res_path = out_dir.join("vantacast.res");

    if write_multi_res_ico(&ico_path).is_err() {
        return;
    }
    let ico_escaped = ico_path.to_string_lossy().replace('\\', "\\\\");
    if fs::write(&rc_path, format!("1 ICON \"{ico_escaped}\"\r\n")).is_err() {
        return;
    }
    let Some(rc_exe) = find_rc_exe() else {
        return;
    };
    let status = Command::new(rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status();
    if status.is_ok_and(|s| s.success()) && res_path.exists() {
        println!(
            "cargo:rustc-link-arg-bin=VantaCast={}",
            res_path.display()
        );
    }
}
