fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/fastlsp.ico");
        #[cfg(windows)]
        embed_icon().expect("failed to embed fastlsp.ico");
        #[cfg(not(windows))]
        panic!("Windows icon compilation requires a Windows build host");
    }
}

#[cfg(windows)]
fn embed_icon() -> Result<(), Box<dyn std::error::Error>> {
    use object::{
        write::{Object, Relocation},
        Architecture, BinaryFormat, Endianness, RelocationEncoding, RelocationFlags,
        RelocationKind, SectionKind,
    };
    use std::{env, fs, path::PathBuf};

    let arch = match env::var("CARGO_CFG_TARGET_ARCH")?.as_str() {
        "x86_64" => Architecture::X86_64,
        "aarch64" => Architecture::Aarch64,
        "x86" => Architecture::I386,
        other => panic!("unsupported Windows architecture {other}"),
    };
    let mut obj = Object::new(BinaryFormat::Coff, arch, Endianness::Little);
    let section = obj.add_section(vec![], b".rsrc".to_vec(), SectionKind::ReadOnlyData);
    let symbol = obj.section_symbol(section);
    let ico = fs::read("assets/fastlsp.ico")?;
    assert_eq!(&ico[..4], &[0, 0, 1, 0]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert!(count > 0);
    let mut group = ico[..6].to_vec();
    let mut images = Vec::new();
    for (i, entry) in ico[6..6 + 16 * count].chunks_exact(16).enumerate() {
        let size = u32::from_le_bytes(entry[8..12].try_into()?) as usize;
        let start = u32::from_le_bytes(entry[12..].try_into()?) as usize;
        images.push(&ico[start..start + size]);
        // RT_GROUP_ICON uses resource IDs in place of ICO file offsets.
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&(i as u16 + 1).to_le_bytes());
    }

    // PE resource directories contain a 16-byte header and 8-byte ID entries.
    // Each path is type -> image ID -> neutral language -> data descriptor.
    fn directory(data: &mut Vec<u32>, count: usize) -> usize {
        let start = data.len();
        data.extend([0, 0, 0, (count as u32) << 16]);
        data.resize(data.len() + 2 * count, 0);
        start + 4
    }
    let mut tree = Vec::new();
    let root = directory(&mut tree, 2);
    let mut payloads = Vec::new();
    for (index, (kind, items)) in [(3, images), (14, vec![group.as_slice()])]
        .into_iter()
        .enumerate()
    {
        let entry = root + index * 2;
        tree[entry] = kind;
        tree[entry + 1] = 0x80000000 | (tree.len() * 4) as u32;
        let ids = directory(&mut tree, items.len());
        for (i, bytes) in items.into_iter().enumerate() {
            tree[ids + i * 2] = i as u32 + 1;
            tree[ids + i * 2 + 1] = 0x80000000 | (tree.len() * 4) as u32;
            let lang = directory(&mut tree, 1);
            tree[lang + 1] = (tree.len() * 4) as u32;
            payloads.push(((tree.len() * 4) as u64, bytes));
            tree.extend([0, bytes.len() as u32, 0, 0]);
        }
    }
    let headers: Vec<_> = tree.into_iter().flat_map(u32::to_le_bytes).collect();
    obj.append_section_data(section, &headers, 4);
    for (offset, bytes) in payloads {
        let addend = obj.append_section_data(section, bytes, 4) as i64;
        obj.add_relocation(
            section,
            Relocation {
                offset,
                symbol,
                addend,
                flags: RelocationFlags::Generic {
                    kind: RelocationKind::ImageOffset,
                    encoding: RelocationEncoding::Generic,
                    size: 32,
                },
            },
        )?;
    }
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("icon.obj");
    fs::write(&path, obj.write()?)?;
    println!("cargo:rustc-link-arg-bin=fastlsp={}", path.display());
    Ok(())
}
