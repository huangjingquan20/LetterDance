//! 零外部依赖的 Windows 原生资源 (`.res`) 构建脚本。
//!
//! 在 `x86_64-pc-windows-msvc` 目标下，将多分辨率应用图标 (`assets/letter_dance.ico`)、
//! 现代视觉样式与 Per-Monitor V2 DPI 清单 (`assets/letter_dance.manifest`)、以及
//! 文件版本信息 (`VS_VERSION_INFO`) 打包为标准 Win32 `.res` 并直接交由 MSVC 链接器嵌入
//! `letter_dance.exe`，不依赖 `rc.exe` 路径探测，也不增加任何第三方 crate。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/letter_dance.ico");
    println!("cargo:rerun-if-changed=assets/letter_dance.manifest");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let ico_path = manifest_dir.join("assets").join("letter_dance.ico");
    let manifest_path = manifest_dir.join("assets").join("letter_dance.manifest");

    let mut res = Vec::<u8>::new();
    // 标准 32 字节空资源文件头（Win32 `.res` 格式强制要求）
    write_res_entry(&mut res, 0, 0, 0, 0, &[]);

    // 1. 嵌入多分辨率应用图标 (RT_ICON + RT_GROUP_ICON ID=1)
    if let Ok(ico_bytes) = fs::read(&ico_path) {
        append_ico_resources(&mut res, &ico_bytes);
    } else {
        panic!("Missing required icon file: {}", ico_path.display());
    }

    // 2. 嵌入应用程序清单 (RT_MANIFEST ID=1)：启用 ComCtl32 v6 视觉样式、EM_SETCUEBANNER、PerMonitorV2 与 asInvoker
    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.1".to_string());
    let (major, minor, patch, build) = parse_version_quad(&pkg_ver);
    let ver_quad_str = format!("{major}.{minor}.{patch}.{build}");
    let manifest_raw = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|e| panic!("Missing manifest {}: {e}", manifest_path.display()));
    let manifest_stamped = stamp_manifest_version(&manifest_raw, &ver_quad_str);
    write_res_entry(
        &mut res,
        RT_MANIFEST,
        1,
        0x0030,
        0x0409,
        manifest_stamped.as_bytes(),
    );

    // 3. 嵌入文件版本与产品元数据 (RT_VERSION ID=1)
    let ver_bytes = build_version_info(&pkg_ver);
    write_res_entry(&mut res, RT_VERSION, 1, 0x0030, 0x0409, &ver_bytes);

    let res_path = out_dir.join("letter_dance.res");
    fs::write(&res_path, &res)
        .unwrap_or_else(|e| panic!("Failed to write {}: {e}", res_path.display()));

    // 仅链接到主二进制 `letter_dance.exe`，避免影响单元测试二进制行为。
    emit_link_arg(&res_path);
}

fn emit_link_arg(res_path: &Path) {
    println!(
        "cargo:rustc-link-arg-bin=letter_dance={}",
        res_path.display()
    );
}

fn write_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    mem_flags: u16,
    lang_id: u16,
    data: &[u8],
) {
    pad4(out);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize (both type & name are 16-bit ordinals)
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&lang_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    pad4(out);
}

fn append_ico_resources(out: &mut Vec<u8>, ico: &[u8]) {
    assert!(ico.len() >= 6, "ICO file too small");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(reserved == 0 && ico_type == 1 && count > 0, "Invalid ICO header");
    assert!(ico.len() >= 6 + count * 16, "Truncated ICO directory");

    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&0u16.to_le_bytes());
    group_dir.extend_from_slice(&1u16.to_le_bytes());
    group_dir.extend_from_slice(&(count as u16).to_le_bytes());

    for i in 0..count {
        let off = 6 + i * 16;
        let entry = &ico[off..off + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        assert!(
            img_offset
                .checked_add(bytes_in_res)
                .map(|end| end <= ico.len())
                .unwrap_or(false),
            "ICO image entry {i} out of bounds"
        );
        let icon_id = (i + 1) as u16;
        write_res_entry(
            out,
            RT_ICON,
            icon_id,
            0x1010,
            0x0000,
            &ico[img_offset..img_offset + bytes_in_res],
        );

        group_dir.extend_from_slice(&entry[0..12]);
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_entry(out, RT_GROUP_ICON, 1, 0x1030, 0x0000, &group_dir);
}

fn stamp_manifest_version(manifest_xml: &str, ver_quad: &str) -> String {
    // 仅替换根 `<assemblyIdentity ... version="x.x.x.x" ...>`，绝不触碰 Common-Controls 6.0.0.0。
    if let Some(id_start) = manifest_xml.find("<assemblyIdentity") {
        if let Some(id_end_rel) = manifest_xml[id_start..].find("/>") {
            let id_end = id_start + id_end_rel;
            let block = &manifest_xml[id_start..id_end];
            if let Some(ver_key_rel) = block.find("version=\"") {
                let val_start = id_start + ver_key_rel + "version=\"".len();
                if let Some(val_end_rel) = manifest_xml[val_start..id_end].find('"') {
                    let val_end = val_start + val_end_rel;
                    let mut out = String::with_capacity(manifest_xml.len() + 16);
                    out.push_str(&manifest_xml[..val_start]);
                    out.push_str(ver_quad);
                    out.push_str(&manifest_xml[val_end..]);
                    return out;
                }
            }
        }
    }
    manifest_xml.to_string()
}

fn parse_version_quad(ver: &str) -> (u16, u16, u16, u16) {
    let clean = ver.split(['-', '+']).next().unwrap_or(ver);
    let mut parts = clean.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(1);
    let patch = parts.next().unwrap_or(0);
    let build = parts.next().unwrap_or(0);
    (major, minor, patch, build)
}

fn build_version_info(pkg_ver: &str) -> Vec<u8> {
    let (major, minor, patch, build) = parse_version_quad(pkg_ver);
    let ver_quad_str = format!("{major}.{minor}.{patch}.{build}");

    // VS_FIXEDFILEINFO (52 bytes)
    let mut ffi = Vec::with_capacity(52);
    let ver_ms = ((major as u32) << 16) | (minor as u32);
    let ver_ls = ((patch as u32) << 16) | (build as u32);
    ffi.extend_from_slice(&0xFEEF04BDu32.to_le_bytes()); // dwSignature
    ffi.extend_from_slice(&0x00010000u32.to_le_bytes()); // dwStrucVersion
    ffi.extend_from_slice(&ver_ms.to_le_bytes()); // dwFileVersionMS
    ffi.extend_from_slice(&ver_ls.to_le_bytes()); // dwFileVersionLS
    ffi.extend_from_slice(&ver_ms.to_le_bytes()); // dwProductVersionMS
    ffi.extend_from_slice(&ver_ls.to_le_bytes()); // dwProductVersionLS
    ffi.extend_from_slice(&0x0000003Fu32.to_le_bytes()); // dwFileFlagsMask
    ffi.extend_from_slice(&0x00000000u32.to_le_bytes()); // dwFileFlags
    ffi.extend_from_slice(&0x00040004u32.to_le_bytes()); // dwFileOS (VOS_NT_WINDOWS32)
    ffi.extend_from_slice(&0x00000001u32.to_le_bytes()); // dwFileType (VFT_APP)
    ffi.extend_from_slice(&0x00000000u32.to_le_bytes()); // dwFileSubtype
    ffi.extend_from_slice(&0x00000000u32.to_le_bytes()); // dwFileDateMS
    ffi.extend_from_slice(&0x00000000u32.to_le_bytes()); // dwFileDateLS

    let strings = [
        ("CompanyName", "LetterDance"),
        (
            "FileDescription",
            "LetterDance - Windows 打字上浮与微抖动效工具",
        ),
        ("FileVersion", ver_quad_str.as_str()),
        ("InternalName", "letter_dance"),
        ("LegalCopyright", "MIT License"),
        ("OriginalFilename", "letter_dance.exe"),
        ("ProductName", "LetterDance"),
        ("ProductVersion", pkg_ver),
    ];

    let mut string_children = Vec::new();
    for (k, v) in strings {
        pad4(&mut string_children);
        string_children.extend_from_slice(&build_vi_string(k, v));
    }
    let string_table = build_vi_block("040904B0", 1, 0, &[], &string_children);
    let string_file_info = build_vi_block("StringFileInfo", 1, 0, &[], &string_table);

    let mut translation_val = Vec::with_capacity(4);
    translation_val.extend_from_slice(&0x0409u16.to_le_bytes()); // US English
    translation_val.extend_from_slice(&0x04B0u16.to_le_bytes()); // Unicode (1200)
    let var_block = build_vi_block("Translation", 0, 4, &translation_val, &[]);
    let var_file_info = build_vi_block("VarFileInfo", 1, 0, &[], &var_block);

    let mut root_children = Vec::new();
    root_children.extend_from_slice(&string_file_info);
    pad4(&mut root_children);
    root_children.extend_from_slice(&var_file_info);

    build_vi_block("VS_VERSION_INFO", 0, ffi.len() as u16, &ffi, &root_children)
}

fn build_vi_string(key: &str, value: &str) -> Vec<u8> {
    let val_utf16 = encode_utf16_nul(value);
    let val_words = (val_utf16.len() / 2) as u16;
    build_vi_block(key, 1, val_words, &val_utf16, &[])
}

fn build_vi_block(
    key: &str,
    w_type: u16,
    w_value_len: u16,
    value: &[u8],
    children: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0u16.to_le_bytes()); // placeholder wLength
    buf.extend_from_slice(&w_value_len.to_le_bytes());
    buf.extend_from_slice(&w_type.to_le_bytes());
    buf.extend_from_slice(&encode_utf16_nul(key));
    if !value.is_empty() {
        pad4(&mut buf);
        buf.extend_from_slice(value);
    }
    if !children.is_empty() {
        pad4(&mut buf);
        buf.extend_from_slice(children);
    }
    let total_len = buf.len() as u16;
    buf[0..2].copy_from_slice(&total_len.to_le_bytes());
    buf
}

fn encode_utf16_nul(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity((s.len() + 1) * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}
