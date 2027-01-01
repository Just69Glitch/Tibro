//! Puts the icon into the program file, where Windows looks for it. The linker of Microsoft takes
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
