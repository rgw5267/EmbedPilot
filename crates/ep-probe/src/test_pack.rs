//! 测试专用的纯 Rust 合成 CMSIS-Pack 素材生成器（不依赖任何本机绝对路径或外部 `.FLM` 文件）。
//! 生成符合 CMSIS Flash Loader ELF32 布局的合成 FLM（含 `PrgCode`/`PrgData`/`FlashDevice` 符号）、
//! 最小 PDSC XML 与使用仓库内 `GD32F30x_HD.svd` fixture 打包的 `.pack` 文件。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 最小 GD32F30x 测试 PDSC（family `GD32F30x Series`，器件 `GD32F303VE`，版本 2.2.1）。
pub const SYNTHETIC_PDSC: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<package>
  <vendor>GigaDevice</vendor>
  <name>GD32F30x_DFP</name>
  <releases><release version="2.2.1" date="2022-07-27">Synthetic offline test pack</release></releases>
  <devices>
    <family Dfamily="GD32F30x Series" Dvendor="GigaDevice:123">
      <processor Dcore="Cortex-M4" Dfpu="1" Dmpu="1" Dendian="Little-endian"/>
      <device Dname="GD32F303VE">
        <memory id="IROM1" start="0x08000000" size="0x080000" startup="1" default="1"/>
        <memory id="IRAM1" start="0x20000000" size="0x010000" init="0" default="1"/>
        <algorithm name="Flash/GD32F30x_HD.FLM" start="0x08000000" size="0x080000" default="1"/>
        <debug svd="SVD/GD32F30x_HD.svd"/>
      </device>
    </family>
  </devices>
</package>
"#;

/// 仓库内置的真实 `GD32F30x_HD.svd` fixture 路径（按调用方 crate 的 CARGO_MANIFEST_DIR 定位）。
pub fn repo_svd_path(manifest_dir: &str) -> PathBuf {
    Path::new(manifest_dir).join("../ep-target/tests/fixtures/GD32F30x_HD.svd")
}

fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// 构造合成 ARM ELF32 Flash Loader：
/// - `PrgCode` @ VMA 0，长度 `0xfc`（Thumb NOP `00 bf`）
/// - `PrgData` @ VMA `0xfc`，含 160B `FlashDevice` + 1 个扇区项(0x800) + 结束标记
/// - PT_LOAD 覆盖整个 PrgCode+PrgData，供 `read_elf_vaddr` 读取
pub fn synthetic_flm_elf() -> Vec<u8> {
    const CODE_LEN: usize = 0xfc;
    const FLASH_DEV_OFF: usize = 160;
    const SECTOR_REC: usize = 8;
    let prg_data_len = FLASH_DEV_OFF + 2 * SECTOR_REC;

    let mut code = vec![0x00u8, 0xbf]; // Thumb NOP
    code.resize(CODE_LEN, 0x00);
    let mut prg_data = vec![0u8; prg_data_len];
    put_u16(&mut prg_data, 0, 0x0101);
    let name = b"Synthetic GD32F30x HD Flash";
    prg_data[2..2 + name.len()].copy_from_slice(name);
    put_u16(&mut prg_data, 130, 1); // DevType = NOR
    put_u32(&mut prg_data, 132, 0x0800_0000); // DevAddr
    put_u32(&mut prg_data, 136, 0x0008_0000); // SzDev = 512 KiB
    put_u32(&mut prg_data, 140, 0x400); // SzPage = 1 KiB
    prg_data[148] = 0xFF; // ValEmpty
    put_u32(&mut prg_data, 152, 100); // TOProg
    put_u32(&mut prg_data, 156, 3000); // TOErase
    put_u32(&mut prg_data, 160, 0x800); // sector size
    put_u32(&mut prg_data, 164, 0); // sector addr
    put_u32(&mut prg_data, 168, 0xFFFF_FFFF); // end marker
    put_u32(&mut prg_data, 172, 0xFFFF_FFFF);

    // 布局：ELF header(52) + Phdr(32) -> data @ 0x100，之后 shstrtab/strtab/symtab，最后 section headers @ shoff。
    let data_off: u32 = 0x100;
    let code_off = data_off as usize;
    let data_sec_off = code_off + CODE_LEN;
    let mut blob = vec![0u8; data_off as usize];
    blob.extend_from_slice(&code);
    blob.extend_from_slice(&prg_data);

    // .shstrtab
    let shstr_off = blob.len() as u32;
    let shstr: &[u8] = b"\0PrgCode\0PrgData\0.symtab\0.strtab\0.shstrtab\0";
    blob.extend_from_slice(shstr);
    let name_prgcode = 1u32;
    let name_prgdata = 9u32;
    let name_symtab = 17u32;
    let name_strtab = 25u32;
    let name_shstrtab = 33u32;

    // .strtab
    while blob.len() % 4 != 0 {
        blob.push(0);
    }
    let strtab_off = blob.len() as u32;
    let names: [&[u8]; 5] = [
        b"Init\0",
        b"EraseChip\0",
        b"EraseSector\0",
        b"ProgramPage\0",
        b"FlashDevice\0",
    ];
    let mut name_offs = Vec::new();
    let mut cur = 1u32; // leading NUL
    blob.push(0);
    for n in names {
        name_offs.push(cur);
        cur += n.len() as u32;
        blob.extend_from_slice(n);
    }
    let strtab_size = (blob.len() as u32) - strtab_off;

    // .symtab: null + 5 entries (16B each)
    while blob.len() % 4 != 0 {
        blob.push(0);
    }
    let symtab_off = blob.len() as u32;
    let syms = [
        (name_offs[0], 0x1u32, 0x12u8, 1u16),  // Init (Thumb bit)
        (name_offs[1], 0x43u32, 0x12u8, 1u16), // EraseChip
        (name_offs[2], 0x71u32, 0x12u8, 1u16), // EraseSector
        (name_offs[3], 0xa1u32, 0x12u8, 1u16), // ProgramPage
        (name_offs[4], CODE_LEN as u32, 0x11u8, 2u16), // FlashDevice in PrgData
    ];
    blob.extend_from_slice(&[0u8; 16]);
    for (st_name, value, info, shndx) in syms {
        let mut e = [0u8; 16];
        put_u32(&mut e, 0, st_name);
        put_u32(&mut e, 4, value);
        put_u32(&mut e, 8, 4);
        e[12] = info;
        put_u16(&mut e, 14, shndx);
        blob.extend_from_slice(&e);
    }
    let symtab_size = (blob.len() as u32) - symtab_off;

    while blob.len() % 4 != 0 {
        blob.push(0);
    }
    let shoff = blob.len() as u32;
    // 6 section headers x 40B
    blob.resize(blob.len() + 6 * 40, 0u8);

    // Section headers: (name, type, flags, addr, offset, size, link, info, addralign, entsize)
    let sh = [
        (0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
        (
            name_prgcode,
            1,
            0x6, // ALLOC | EXECINSTR
            0,
            code_off as u32,
            CODE_LEN as u32,
            0,
            0,
            4,
            0,
        ),
        (
            name_prgdata,
            1,
            0x3, // WRITE | ALLOC
            CODE_LEN as u32,
            data_sec_off as u32,
            prg_data_len as u32,
            0,
            0,
            4,
            0,
        ),
        (
            name_symtab,
            2,
            0,
            0,
            symtab_off,
            symtab_size,
            4, // link to .strtab (index 4)
            1,
            4,
            16,
        ),
        (name_strtab, 3, 0, 0, strtab_off, strtab_size, 0, 0, 1, 0),
        (
            name_shstrtab,
            3,
            0,
            0,
            shstr_off,
            shstr.len() as u32,
            0,
            0,
            1,
            0,
        ),
    ];
    for (i, (n, t, fl, addr, off, sz, link, info, align, entsz)) in sh.iter().enumerate() {
        let base = shoff as usize + i * 40;
        put_u32(&mut blob, base, *n);
        put_u32(&mut blob, base + 4, *t);
        put_u32(&mut blob, base + 8, *fl);
        put_u32(&mut blob, base + 12, *addr);
        put_u32(&mut blob, base + 16, *off);
        put_u32(&mut blob, base + 20, *sz);
        put_u32(&mut blob, base + 24, *link);
        put_u32(&mut blob, base + 28, *info);
        put_u32(&mut blob, base + 32, *align);
        put_u32(&mut blob, base + 36, *entsz);
    }

    // ELF header
    blob[0..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 1, 1, 1]);
    put_u16(&mut blob, 16, 2); // ET_EXEC
    put_u16(&mut blob, 18, 40); // EM_ARM
    put_u32(&mut blob, 20, 1); // version
    put_u32(&mut blob, 24, 1); // e_entry (Thumb)
    put_u32(&mut blob, 28, 52); // e_phoff
    put_u32(&mut blob, 32, shoff); // e_shoff
    put_u32(&mut blob, 36, 0x0500_0000); // ARM EABI v5 flags
    put_u16(&mut blob, 40, 52); // e_ehsize
    put_u16(&mut blob, 42, 32); // e_phentsize
    put_u16(&mut blob, 44, 1); // e_phnum
    put_u16(&mut blob, 46, 40); // e_shentsize
    put_u16(&mut blob, 48, 6); // e_shnum
    put_u16(&mut blob, 50, 5); // e_shstrndx

    // PT_LOAD segment header at 52
    put_u32(&mut blob, 52, 1); // PT_LOAD
    put_u32(&mut blob, 56, data_off); // p_offset
    put_u32(&mut blob, 60, 0); // p_vaddr
    put_u32(&mut blob, 64, 0); // p_paddr
    let seg_filesz = (CODE_LEN + prg_data_len) as u32;
    put_u32(&mut blob, 68, seg_filesz); // p_filesz
    put_u32(&mut blob, 72, seg_filesz); // p_memsz
    put_u32(&mut blob, 76, 0x7); // PF_R|PF_W|PF_X
    put_u32(&mut blob, 80, 4); // p_align

    blob
}

/// 把合成 PDSC、FLM 与仓库内 SVD 写入一个目录（供目录导入测试）。
pub fn write_synthetic_pack_dir(dir: &Path, manifest_dir: &str) -> PathBuf {
    let root = dir.join("synthetic-dfp");
    fs::create_dir_all(root.join("Flash")).unwrap();
    fs::create_dir_all(root.join("SVD")).unwrap();
    fs::write(root.join("GigaDevice.GD32F30x_DFP.pdsc"), SYNTHETIC_PDSC).unwrap();
    fs::write(root.join("Flash/GD32F30x_HD.FLM"), synthetic_flm_elf()).unwrap();
    let svd_src = repo_svd_path(manifest_dir);
    fs::copy(&svd_src, root.join("SVD/GD32F30x_HD.svd"))
        .unwrap_or_else(|e| panic!("copy SVD fixture {} failed: {e}", svd_src.display()));
    root
}

/// 打包上述合成素材为 `.pack` zip 文件。
pub fn write_synthetic_pack_zip(zip_path: &Path, manifest_dir: &str) -> PathBuf {
    let tmp = zip_path.parent().unwrap().join(format!(
        "synth-src-{}-{}",
        std::process::id(),
        zip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("pack")
    ));
    let root = write_synthetic_pack_dir(&tmp, manifest_dir);
    let file = fs::File::create(zip_path).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for rel in [
        "GigaDevice.GD32F30x_DFP.pdsc",
        "Flash/GD32F30x_HD.FLM",
        "SVD/GD32F30x_HD.svd",
    ] {
        writer.start_file(rel, opts).unwrap();
        writer
            .write_all(&fs::read(root.join(rel)).unwrap())
            .unwrap();
    }
    writer.finish().unwrap();
    let _ = fs::remove_dir_all(&tmp);
    zip_path.to_path_buf()
}
