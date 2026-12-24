//! Pure GDB ELF32 core (ET_CORE, EM_ARM) builder.
//!
//! Layout:
//! - 52-byte ELF32 header (`e_type=4`, `e_machine=40`, `e_phoff=52`, `e_ehsize=52`, `e_phentsize=32`)
//! - `1 + n_load` program headers (PT_NOTE first, then PT_LOAD segments)
//! - 4-byte aligned `PT_NOTE` section containing one `NT_PRSTATUS` note (`CORE\0`, desc 148 bytes)
//! - 4-byte aligned `PT_LOAD` segment payloads.

use ep_core::CoreRegisters;

pub const ET_CORE: u16 = 4;
pub const EM_ARM: u16 = 40;
pub const PT_LOAD: u32 = 1;
pub const PT_NOTE: u32 = 4;
pub const NT_PRSTATUS: u32 = 1;

pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreSegment {
    pub address: u32,
    pub data: Vec<u8>,
    pub flags: u32,
}

/// Build 148-byte 32-bit ARM `elf_prstatus` note descriptor.
///
/// Offsets:
/// - `0..72`: siginfo/cursig/pending/pid/times (`pr_pid` at byte 24 = 1, others 0)
/// - `72..144`: `pr_reg` 18 u32 words (Linux ARM `struct pt_regs` order):
///   `[0..13]=r0..r12`, `[13]=sp`, `[14]=lr`, `[15]=pc`, `[16]=cpsr(xpsr)`, `[17]=0` (pad/ORIG_r0)
/// - `144..148`: `pr_fpvalid` = 0
pub fn build_prstatus_desc(regs: &CoreRegisters) -> [u8; 148] {
    let mut desc = [0u8; 148];
    desc[24..28].copy_from_slice(&1u32.to_le_bytes()); // pr_pid = 1
    let words = [
        regs.r0, regs.r1, regs.r2, regs.r3, regs.r4, regs.r5, regs.r6, regs.r7, regs.r8, regs.r9,
        regs.r10, regs.r11, regs.r12, regs.sp, regs.lr, regs.pc, regs.xpsr, 0u32,
    ];
    for (i, w) in words.iter().enumerate() {
        let off = 72 + i * 4;
        desc[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    desc
}

pub fn build_nt_prstatus_note(regs: &CoreRegisters) -> Vec<u8> {
    let desc = build_prstatus_desc(regs);
    let mut note = Vec::with_capacity(12 + 8 + 148);
    note.extend_from_slice(&5u32.to_le_bytes()); // n_namesz = 5 ("CORE\0")
    note.extend_from_slice(&148u32.to_le_bytes()); // n_descsz = 148
    note.extend_from_slice(&NT_PRSTATUS.to_le_bytes()); // n_type = 1
    note.extend_from_slice(b"CORE\0");
    note.extend_from_slice(&[0u8; 3]); // pad name to 8 bytes
    note.extend_from_slice(&desc);
    note
}

fn push_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_phdr(buf: &mut Vec<u8>, p_type: u32, offset: u32, vaddr: u32, filesz: u32, flags: u32) {
    push_u32(buf, p_type);
    push_u32(buf, offset);
    push_u32(buf, vaddr);
    push_u32(buf, vaddr); // p_paddr == p_vaddr
    push_u32(buf, filesz);
    push_u32(buf, filesz); // p_memsz == p_filesz
    push_u32(buf, flags);
    push_u32(buf, 4); // p_align = 4
}

/// Assemble a complete 32-bit little-endian ARM ELF core file.
pub fn build_arm_elf_core(
    e_flags: u32,
    regs: &CoreRegisters,
    segments: &[CoreSegment],
) -> Result<Vec<u8>, String> {
    let phnum = 1usize
        .checked_add(segments.len())
        .ok_or_else(|| "program header count overflow".to_owned())?;
    if phnum > u16::MAX as usize {
        return Err(format!("program header count {phnum} exceeds u16 max"));
    }
    let note = build_nt_prstatus_note(regs);
    let eh_size = 52u32;
    let ph_size = 32u32;
    let ph_table_end = eh_size + ph_size * phnum as u32;
    let note_offset = align4(ph_table_end);
    let note_size = note.len() as u32;
    let mut next_offset = align4(note_offset + note_size);

    let mut load_offsets = Vec::with_capacity(segments.len());
    for seg in segments {
        if seg.data.is_empty() {
            return Err(format!("segment at 0x{:08X} is empty", seg.address));
        }
        if seg.address & 3 != 0 {
            return Err(format!(
                "segment address 0x{:08X} is not 4-byte aligned",
                seg.address
            ));
        }
        load_offsets.push(next_offset);
        next_offset = align4(next_offset.saturating_add(seg.data.len() as u32));
    }

    let mut out = Vec::with_capacity(next_offset as usize);
    // ELF32 header (52 bytes)
    out.extend_from_slice(&[0x7F, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    push_u16(&mut out, ET_CORE);
    push_u16(&mut out, EM_ARM);
    push_u32(&mut out, 1); // e_version
    push_u32(&mut out, 0); // e_entry
    push_u32(&mut out, eh_size); // e_phoff = 52
    push_u32(&mut out, 0); // e_shoff = 0
    push_u32(&mut out, e_flags); // e_flags from target ELF
    push_u16(&mut out, eh_size as u16);
    push_u16(&mut out, ph_size as u16);
    push_u16(&mut out, phnum as u16);
    push_u16(&mut out, 0); // e_shentsize
    push_u16(&mut out, 0); // e_shnum
    push_u16(&mut out, 0); // e_shstrndx
    debug_assert_eq!(out.len(), 52);

    // Phdr[0]: PT_NOTE
    write_phdr(&mut out, PT_NOTE, note_offset, 0, note_size, 0);
    // Remaining Phdrs: PT_LOAD
    for (seg, &off) in segments.iter().zip(load_offsets.iter()) {
        write_phdr(
            &mut out,
            PT_LOAD,
            off,
            seg.address,
            seg.data.len() as u32,
            seg.flags,
        );
    }

    pad_to(&mut out, note_offset);
    out.extend_from_slice(&note);
    for (seg, &off) in segments.iter().zip(load_offsets.iter()) {
        pad_to(&mut out, off);
        out.extend_from_slice(&seg.data);
    }
    Ok(out)
}

fn align4(v: u32) -> u32 {
    v.saturating_add(3) & !3
}

fn pad_to(buf: &mut Vec<u8>, target: u32) {
    while (buf.len() as u32) < target {
        buf.push(0);
    }
}
