use std::env;
use std::fs;
use std::path::PathBuf;

const MANIFEST_XML: &[u8] = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*" />
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

struct IcoEntry {
    width: u8,
    height: u8,
    color_count: u8,
    planes: u16,
    bit_count: u16,
    data: Vec<u8>,
}

fn load_ico_entries() -> Vec<IcoEntry> {
    let mut candidates = Vec::new();
    if let Ok(md) = env::var("CARGO_MANIFEST_DIR") {
        candidates.push(PathBuf::from(md).join("icons").join("icon.ico"));
    }
    candidates.push(PathBuf::from("icons").join("icon.ico"));
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent().and_then(|d| d.parent()) {
            candidates.push(p.join("icons").join("icon.ico"));
        }
    }

    let bytes = match candidates.into_iter().find_map(|p| fs::read(p).ok()) {
        Some(b) if b.len() >= 6 => b,
        _ => return Vec::new(),
    };
    let count = read_u16(&bytes, 4) as usize;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let e = 6 + i * 16;
        if e + 16 > bytes.len() {
            break;
        }
        let size = read_u32(&bytes, e + 8) as usize;
        let offset = read_u32(&bytes, e + 12) as usize;
        if offset + size > bytes.len() {
            continue;
        }
        out.push(IcoEntry {
            width: bytes[e],
            height: bytes[e + 1],
            color_count: bytes[e + 2],
            planes: read_u16(&bytes, e + 4),
            bit_count: read_u16(&bytes, e + 6),
            data: bytes[offset..offset + size].to_vec(),
        });
    }
    out
}

fn build_group_icon_data(entries: &[IcoEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + entries.len() * 14);
    push_u16(&mut out, 0);
    push_u16(&mut out, 1); // ICO
    push_u16(&mut out, entries.len() as u16);
    for (i, e) in entries.iter().enumerate() {
        out.push(e.width);
        out.push(e.height);
        out.push(e.color_count);
        out.push(0);
        push_u16(&mut out, e.planes);
        push_u16(&mut out, e.bit_count);
        push_u32(&mut out, e.data.len() as u32);
        push_u16(&mut out, (i + 1) as u16); // RT_ICON resource ID
    }
    out
}

fn write_dir(buf: &mut Vec<u8>, num_id_entries: u16) {
    push_u32(buf, 0);
    push_u32(buf, 0);
    push_u16(buf, 0);
    push_u16(buf, 0);
    push_u16(buf, 0);
    push_u16(buf, num_id_entries);
}

fn write_entry(buf: &mut Vec<u8>, id: u32, offset: u32, is_subdir: bool) {
    push_u32(buf, id);
    push_u32(buf, if is_subdir { offset | 0x8000_0000 } else { offset });
}

/// Emit a valid x86_64 Windows COFF `.rsrc` object embedding:
/// - Type 3  (RT_ICON)       from icons/icon.ico
/// - Type 14 (RT_GROUP_ICON) ID 1
/// - Type 24 (RT_MANIFEST)   ID 1 (PerMonitorV2 DPI + Common Controls v6)
fn build_rsrc_coff() -> Vec<u8> {
    let icons = load_ico_entries();
    let has_icons = !icons.is_empty();
    let group_data = if has_icons {
        build_group_icon_data(&icons)
    } else {
        Vec::new()
    };

    // Types sorted ascending: [3, 14, 24] (or [24] if no icon found)
    let n_types: u32 = if has_icons { 3 } else { 1 };
    let n_icons = icons.len() as u32;

    let off_root = 0u32;
    let size_root = 16 + n_types * 8;

    let off_type_icon = off_root + size_root;
    let size_type_icon = if has_icons { 16 + n_icons * 8 } else { 0 };

    let off_type_group = off_type_icon + size_type_icon;
    let size_type_group = if has_icons { 24u32 } else { 0 };

    let off_type_manifest = off_type_group + size_type_group;
    let size_type_manifest = 24u32;

    // Level 3 language dirs (1 per leaf, each 24 bytes):
    // leafs = [icon_1 .. icon_N, group_icon, manifest]
    let total_leafs = if has_icons { n_icons + 2 } else { 1 };
    let off_lang_base = off_type_manifest + size_type_manifest;
    let off_data_entries = off_lang_base + total_leafs * 24;
    let off_payload_start = (off_data_entries + total_leafs * 16 + 7) & !7;

    let mut rsrc = Vec::new();

    // Level 1: Root Directory (IDs strictly ascending!)
    write_dir(&mut rsrc, n_types as u16);
    if has_icons {
        write_entry(&mut rsrc, 3, off_type_icon, true);
        write_entry(&mut rsrc, 14, off_type_group, true);
    }
    write_entry(&mut rsrc, 24, off_type_manifest, true);

    // Level 2: Type Directories
    if has_icons {
        write_dir(&mut rsrc, n_icons as u16);
        for i in 0..n_icons {
            write_entry(&mut rsrc, i + 1, off_lang_base + i * 24, true);
        }
        write_dir(&mut rsrc, 1);
        write_entry(&mut rsrc, 1, off_lang_base + n_icons * 24, true);
    }
    write_dir(&mut rsrc, 1);
    let manifest_leaf_idx = if has_icons { n_icons + 1 } else { 0 };
    write_entry(&mut rsrc, 1, off_lang_base + manifest_leaf_idx * 24, true);

    // Level 3: Language Directories (0x0409)
    for leaf_idx in 0..total_leafs {
        write_dir(&mut rsrc, 1);
        write_entry(&mut rsrc, 0x0409, off_data_entries + leaf_idx * 16, false);
    }

    // Collect payloads in leaf order
    let mut payloads: Vec<(&[u8], u32)> = Vec::with_capacity(total_leafs as usize);
    if has_icons {
        for ic in &icons {
            payloads.push((ic.data.as_slice(), 0));
        }
        payloads.push((group_data.as_slice(), 0));
    }
    payloads.push((MANIFEST_XML, 65001));

    let mut relocs = Vec::with_capacity(payloads.len());
    let mut cur_off = off_payload_start;
    for (data, codepage) in &payloads {
        relocs.push(rsrc.len() as u32);
        push_u32(&mut rsrc, cur_off);
        push_u32(&mut rsrc, data.len() as u32);
        push_u32(&mut rsrc, *codepage);
        push_u32(&mut rsrc, 0);
        cur_off = (cur_off + (data.len() as u32) + 7) & !7;
    }

    while (rsrc.len() as u32) < off_payload_start {
        rsrc.push(0);
    }
    for (data, _) in &payloads {
        rsrc.extend_from_slice(data);
        while rsrc.len() % 8 != 0 {
            rsrc.push(0);
        }
    }

    let raw_data_ptr: u32 = 20 + 40;
    let reloc_ptr: u32 = raw_data_ptr + rsrc.len() as u32;
    let symtab_ptr: u32 = reloc_ptr + (relocs.len() as u32) * 10;

    let mut obj = Vec::with_capacity(symtab_ptr as usize + 64);
    push_u16(&mut obj, 0x8664); // AMD64
    push_u16(&mut obj, 1);
    push_u32(&mut obj, 0);
    push_u32(&mut obj, symtab_ptr);
    push_u32(&mut obj, 1);
    push_u16(&mut obj, 0);
    push_u16(&mut obj, 0);

    obj.extend_from_slice(b".rsrc\0\0\0");
    push_u32(&mut obj, 0);
    push_u32(&mut obj, 0);
    push_u32(&mut obj, rsrc.len() as u32);
    push_u32(&mut obj, raw_data_ptr);
    push_u32(&mut obj, reloc_ptr);
    push_u32(&mut obj, 0);
    push_u16(&mut obj, relocs.len() as u16);
    push_u16(&mut obj, 0);
    push_u32(&mut obj, 0x4000_0040);

    obj.extend_from_slice(&rsrc);

    for r_off in relocs {
        push_u32(&mut obj, r_off);
        push_u32(&mut obj, 0);
        push_u16(&mut obj, 3); // IMAGE_REL_AMD64_ADDR32NB
    }

    obj.extend_from_slice(b".rsrc\0\0\0");
    push_u32(&mut obj, 0);
    push_u16(&mut obj, 1);
    push_u16(&mut obj, 0);
    obj.push(3);
    obj.push(0);

    push_u32(&mut obj, 4);
    obj
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("GNU windres (RowCraft Embedded Icon & Manifest Tool) 2.40");
        return;
    }
    let mut out_path: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if a == "-o" || a == "--output" {
            if i + 1 < args.len() {
                out_path = Some(args[i + 1].clone());
                i += 2;
                continue;
            }
        } else if let Some(rest) = a.strip_prefix("-o") {
            if !rest.is_empty() {
                out_path = Some(rest.to_string());
            }
        }
        i += 1;
    }
    if out_path.is_none() && args.len() >= 3 {
        out_path = args.last().cloned();
    }
    if let Some(p) = out_path {
        let obj = build_rsrc_coff();
        let _ = fs::write(p, obj);
    }
}
