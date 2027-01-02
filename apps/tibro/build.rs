//! Embed the icon and the name used by Open with. The linker of Microsoft takes
//! a compiled resource file as it is, so no resource compiler and no further package is needed.
use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=tibro.ico");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let icon = fs::read("tibro.ico").expect("tibro.ico");
    let file = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("tibro.res");
    fs::write(&file, resources(&icon)).expect("write the resource file");
    println!("cargo:rustc-link-arg-bins={}", file.display());
}

/// https://learn.microsoft.com/windows/win32/menurc/resourceheader
fn resources(icon: &[u8]) -> Vec<u8> {
    const ICON: u16 = 3;
    const GROUP: u16 = 14;
    const VERSION: u16 = 16;
    let number = |at: usize| u32::from_le_bytes(icon[at..at + 4].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes([icon[4], icon[5]]);
    let mut out = Vec::new();
    // Every such file starts with an empty entry.
    add(&mut out, 0, 0, &[]);
    let mut group = icon[..6].to_vec();
    for id in 1..=count {
        let entry = 6 + 16 * (usize::from(id) - 1);
        let (size, place) = (number(entry + 8), number(entry + 12));
        add(&mut out, ICON, id, &icon[place..place + size]);
        // The same entry, but with the number of the picture for its place.
        group.extend(&icon[entry..entry + 12]);
        group.extend(id.to_le_bytes());
    }
    add(&mut out, GROUP, 1, &group);
    add(&mut out, VERSION, 1, &version_info());
    out
}

// Each VERSIONINFO block starts on a DWORD boundary. Its size is in bytes, but
// the length of a string value counts UTF-16 code units including the terminator.
fn block(out: &mut Vec<u8>, key: &str, kind: u16, length: u16, body: impl FnOnce(&mut Vec<u8>)) {
    out.resize(out.len().next_multiple_of(4), 0);
    let start = out.len();
    out.extend([0, length, kind].into_iter().flat_map(u16::to_le_bytes));
    wide(out, key);
    out.resize(out.len().next_multiple_of(4), 0);
    body(out);
    let size = u16::try_from(out.len() - start).expect("VERSIONINFO block too large");
    out[start..start + 2].copy_from_slice(&size.to_le_bytes());
}

fn wide(out: &mut Vec<u8>, value: &str) {
    out.extend(value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
}

fn version_info() -> Vec<u8> {
    let number = |s: &str| u32::from(s.parse::<u16>().expect("Windows version field"));
    let ms =
        number(env!("CARGO_PKG_VERSION_MAJOR")) << 16 | number(env!("CARGO_PKG_VERSION_MINOR"));
    let ls = number(env!("CARGO_PKG_VERSION_PATCH")) << 16;
    let version = env!("CARGO_PKG_VERSION");
    let mut out = Vec::new();
    block(&mut out, "VS_VERSION_INFO", 0, 52, |out| {
        // VS_FIXEDFILEINFO: signature, format, file/product versions, flags,
        // NT/Win32 application, subtype and date.
        let fixed = [
            0xfeef04bd, 0x10000, ms, ls, ms, ls, 0x3f, 0, 0x40004, 1, 0, 0, 0,
        ];
        out.extend(fixed.into_iter().flat_map(u32::to_le_bytes));
        block(out, "StringFileInfo", 1, 0, |out| {
            block(out, "040904B0", 1, 0, |out| {
                for (key, value) in [
                    ("CompanyName", env!("CARGO_PKG_AUTHORS")),
                    ("FileDescription", "Tibro"),
                    ("FileVersion", version),
                    ("InternalName", "tibro"),
                    ("OriginalFilename", "tibro.exe"),
                    ("ProductName", "Tibro"),
                    ("ProductVersion", version),
                ] {
                    let length = u16::try_from(value.encode_utf16().count() + 1).unwrap();
                    block(out, key, 1, length, |out| wide(out, value));
                }
            });
        });
        block(out, "VarFileInfo", 1, 0, |out| {
            block(out, "Translation", 0, 4, |out| {
                out.extend(0x0409_u16.to_le_bytes());
                out.extend(1200_u16.to_le_bytes());
            });
        });
    });
    out
}

fn add(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    const MOVEABLE_PURE_DISCARDABLE: u16 = 0x1030;
    let flags = if kind == 0 {
        0
    } else {
        MOVEABLE_PURE_DISCARDABLE
    };
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32_u32.to_le_bytes());
    for part in [0xffff, kind, 0xffff, id] {
        out.extend(part.to_le_bytes());
    }
    out.extend(0_u32.to_le_bytes());
    out.extend(flags.to_le_bytes());
    out.extend([0; 10]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}
