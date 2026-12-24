# M2 Architecture Notes and Limits

This note documents design choices, supported boundaries and known limits of
the M2 target semantics layer (`ep-target` + `FakeBackend` + `ep-daemon` +
`ep-cli`). It is intended for reviewers and the HIL validation worker.

## 1. Crate choices and dependency boundaries

- **`object` 0.39** (`read`, `std`, `elf`): ELF header, program headers (`PT_LOAD`),
  section headers, `.symtab` symbol lookup. Small, pure-Rust, well-tested reader.
- **`gimli` 0.32** (`read`, `std`, `endian-reader`, `fallible-iterator`): DWARF v3–v5
  `.debug_info` / `.debug_abbrev` / `.debug_str` / `.debug_line` / `.debug_ranges` /
  `.debug_loc` (or DWARF5 `.debug_rnglists` / `.debug_loclists` via `gimli::Dwarf`) and
  `.debug_frame` / `.eh_frame` CFI. Reader type is `EndianArcSlice<RunTimeEndian>` so
  `LoadedElf` is `Send + Sync` (can be cached inside `Arc<LoadedElf>` in daemon sessions).
- **`roxmltree` 0.21**: DOM-style XML traversal. SVD `derivedFrom` flattening resolves
  registers/fields across arbitrary order and inheritance chains, so DOM lookup by
  element name/ID is simpler and clearer than streaming `quick-xml`. 1.13 MB real SVD
  parses in tens of milliseconds. BOM and leading whitespace before `<?xml` are
  stripped before `roxmltree::Document::parse`.
- **`sha2` 0.10**: SHA-256 of the ELF file for `image_info` identity (never used as a
  substitute for comparing target Flash bytes).
- `ep-target` depends only on `ep-core` and pure parser crates (plus `serde` for its
  serializable result structs). It has no dependency on `ep-probe` and performs no
  hardware access; all target reads go through injected closures.

## 2. Symbol, DWARF line and variable evaluation limits

- Address -> location: `pc & !1` strips the Thumb bit. DWARF line table rows give file
  (full compilation path plus `basename`), line, column, function name and inline
  frames when `DW_TAG_inlined_subroutine` DIEs are present. When `.debug_line` is
  missing (such as real AC5 `gd32f303ve_led120.axf` `-O2` output) or has no row for the
  PC, resolution falls back to nearest `.symtab` symbol + offset (Thumb bit in
  `st_value` normalized) with `line_info_available = false` and warning
  `DWARF_LINE_INFO_MISSING`.
- `symbol` subcommand supports `--name` or `--address` (mutually exclusive via clap
  `ArgGroup`). MAP file fallback is provided in the library (`parse_map_file`) for
  Keil and GNU `.map` symbol lines.
- Variable reading (`read_variable` / `VariableReadContext`):
  - `DW_AT_location`: `DW_OP_*` expression blocks (`Exprloc`) and `DW_AT_loclist`
    / `.debug_loc` / `.debug_loclists` ranges matched against current `pc`.
  - `DW_AT_frame_base` expression evaluation and `CFA` (from CFI) handling.
  - Types: integer (`int`/`uint` with signed sign-extension and bit width),
    `bool`, `float`/`double`, `pointer` (recursive deref while `depth > 0`),
    `struct`/`union` members by byte offset, `array` (up to `MAX_ARRAY_PREVIEW = 16`
    elements with total `length` and `truncated` flag), `enum` (numeric value plus
    enumerator `enum_name` when matched), `typedef`/`const`/`volatile` unwrapping.
  - `depth` defaults to 3 and is capped at `MAX_VAR_DEPTH = 5` (`--depth` 1..=5 on CLI).
  - Missing location or unmatched location list range at current PC ->
    `optimized_out: true` (`kind: "optimized_out"`), never fabricated zero.
  - Memory read failure during value fetch -> explicit `read_error` field with the
    error message (not a silent 0). Unsupported DWARF forms (multi-piece `DW_OP_piece`,
    implicit-value-only objects, complex frame base expressions) return `read_error`
    explaining the limitation rather than guessing.

## 3. CFI unwind and frame-pointer fallback limits

- Primary unwinder: `.debug_frame` (with fallback to `.eh_frame` if present) via
  `gimli` unwind tables and register/CFA rules (`RegisterAndOffset` CFA, `Offset`,
  `ValOffset`, `Register`, `SameValue`, `Undefined` rules).
- **ARMCC `.debug_frame` compatibility**: bare-metal ARM Compiler 5 and 6 emit CIE
  augmentation string `armcc+` (with no augmentation payload). `gimli` rejects
  non-`z` augmentations with `UnknownAugmentation`, and defaults CIE version < 4
  `address_size` to host pointer width (8 on x86_64). We sanitize `armcc+` CIEs
  in-memory (rewriting them to empty augmentation without changing record
  lengths/offsets, padding with `DW_CFA_nop`) and set `address_size` to 4 on 32-bit ELF.
- Max frames: `MAX_STACK_FRAMES = 32`; exceeding sets `truncated: true`.
  Each frame reports `method` (`"cfi"` or `"fp_heuristic"`) and `confidence` (`high`,
  `medium`, `low`); `StackTrace` also reports aggregate `method`
  (`cfi` / `fp_heuristic` / `mixed`) and `confidence`.
- Limits:
  - `CfaRule::Expression` and `RegisterRule::{Expression, ValExpression}` bytecode in
    CFI are not evaluated (uncommon on Cortex-M AC5/AC6); when CFI cannot compute a
    caller or has no FDE for the PC, optional `r7` frame-pointer heuristic fallback
    runs and emits `FP_HEURISTIC_UNWIND` warning and `method="fp_heuristic"` /
    `confidence="low"`.
  - Thumb bit is cleared on PCs; no symbolic stack unwinding of nonstandard tail-call
    veneers without FDEs.

## 4. HardFault diagnosis and SVD limits

- Strict `EXC_RETURN`: `(lr & 0xFFFF_FFE0) == 0xFFFF_FFE0` and low 5 bits in
  `{0x01, 0x09, 0x0D, 0x11, 0x19, 0x1D}` (so `0xFFFFFFFF` is rejected).
- Exception number from `ICSR & 0x1FF` (SCS read via closure). Frame location:
  bit2 of `EXC_RETURN` selects MSP (`in_handler` uses current MSP) vs `PSP`.
  Basic 8-word frame (`32` bytes); when bit4 == 0 (`extended_fp`) reads 104-byte
  frame with basic 8-word frame at offset `+72` and emits `possible_extended_fp_frame`
  warning. SP in target RAM range and 4-byte alignment are checked and reported.
  If LR is not strict `EXC_RETURN` while inside a fault handler (`ICSR` exception != 0),
  uses `handler_sp_heuristic` with `EXC_RETURN_MISSING` warning.
- Only `BFARVALID` makes `BFAR` eligible for SVD address lookup and hypotheses; only
  `MMARVALID` makes `MMFAR` eligible. Hypotheses capped at 3, ranked by priority and
  confidence, each with `rank`, `code`, `summary`, `supporting_evidence`, `confidence`,
  and `next_action { command, reason }`. When `active_fault == false`, `hypotheses` is
  `[]` and summary explicitly states no active fault.
- `diagnose` / `state` (halted) / `symbol` (with session) / `periph` (online) check
  `current_stop_id()` and `run_state()` before and after every backend read via
  `check_snapshot_state` and return `MIXED_STOP_STATE` (exit 2, category `target`,
  `retryable: true`, with `stop_id_before`/`stop_id_after`) on any mismatch.
  `state` on a running target returns `state=running`, `run_state="running"`,
  `registers=null`, `fault_registers=null`, and explicit warning.
- Evidence: JSON `Evidence.data` larger than 8 KiB is written to the daemon artifact
  directory and replaced by `{ summary, file, artifact_id }`.

## 5. Real fixtures verified

- `GD32F30x_HD.svd` (1,134,959 bytes, 2 leading spaces before `<?xml`): 54 peripherals,
  `GPIOD` at `0x40011400` with 8 inherited registers (`CTL0..LOCK`, `SPD`), `CTL0` has
  16 fields (`MD0` bits 0..1, `CTL0` bits 2..3 ... `CTL7` bits 30..31). The real vendor
  file does not declare `<enumeratedValues>` for GPIO `CTL0`; enum decoding is covered
  by synthetic SVD tests with hex/decimal/`#` binary literals.
- `gd32f303ve_led120_ac5_nodwarf.axf` (74,844 bytes, AC5 `-O2`): `.symtab` and
  `.debug_frame` present, no `.debug_info` / `.debug_line`; resolves `main` via symtab
  with `DWARF_LINE_INFO_MISSING`. Note: its `.debug_frame` also has `armcc+` CIEs,
  handled by the sanitizer above.

## 6. HIL 实机 GDB RSP 协议修正记录

- **SEGGER `qRcmd` 回复格式差异**：J-Link GDB Server（V8.46 实测）的 `monitor` 命令不遵循 OpenOCD 的 `O<hex>...$OK` 多包流约定，而是直接返回单包 hex 编码 ASCII 文本（如 `monitor reset` 返回 `"Resetting target\r\n"` 的 hex，**无尾部 `OK`**；`monitor halt` 返回字面 `OK`）。`GdbRspClient::monitor` 现同时兼容两种风格：非 `O` 且非 `OK`/`E..` 的包若是偶数长度合法 hex 则解码进 `output` 并立即结束，避免干等 `OK` 超时或残留包错位。
- **J-Link 不支持 `reset halt` 组合参数**：`monitor reset halt` 在 J-Link 上返回 hex 文本 `"Expected an decimal digit (0-9)\r\n"`（`monitor reset` 仅接受可选十进制复位类型）。`GdbBackendSession` 引入 `GdbServerFlavor::{JLink, OpenOcd, Generic}`：J-Link 在 `connect(ResetAndHalt)` 与 `reset()` 中依次执行 `monitor reset` → `monitor halt`；OpenOCD 继续使用 `monitor reset halt`（空回复或失败时回退 `reset` + `halt`）。
- **复位防假成功校验**：`monitor` 返回的解码文本会做大小写不敏感的失败语义检查（`expected `、`error`、`failed`、`unknown command`、`cannot `、`could not `），命中即返回 `GDB_RSP_ERROR`（exit 2）。随后通过 `?`（`S05`/`T05`）确认 halted，并比对实际 PC 与 VTOR+4（回退 `flash_base+4`）处的复位向量；若 PC 停留在复位前旧地址且不等于复位向量，返回 `RESET_PC_INVALID`（exit 2）且不递增 `stop_id`，杜绝 HardFault 现场被误报为复位成功。
