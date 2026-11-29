//! A cross-check of the gfx10 opcode tables against AMD's machine-readable RDNA 2 ISA
//! specification (#646), when `VICTORY_AMD_ISA_XML` names the archive's `amdgpu_isa_rdna2.xml`
//! (gpuopen.com's Machine-Readable ISA download, MIT, about 11 MB — never committed,
//! docs/asset-policy.md). Skipped without it, as the repo's real-file tests are.
//!
//! What it holds: every instruction the specification lists under a `default` encoding sits in
//! our table for that encoding, at the specification's opcode, with the specification's name —
//! and the recorded gaps below are exactly the ones that remain, so a table change that
//! regresses or grows them fails until the list is refreshed. Names of ours the specification
//! does not carry are variant forms (`_src2`, the literal widths LLVM names) at opcodes the
//! specification's default encodings do not cover, not errors: wherever our opcode and the
//! specification's meet, the names agree.

use std::collections::{BTreeMap, BTreeSet};

use super::opcodes::{
    DS, FLAT, GLOBAL, MIMG, MTBUF, MUBUF, SCRATCH, SMEM, SOP1, SOP2, SOPC, SOPK, SOPP, VINTRP,
    VOP1, VOP2, VOP3, VOP3P, VOPC,
};

/// The specification's default-encoding gaps our tables do not decode (against release
/// 2026-02-20): exactly the ones that remain, so the list only shrinks — a new gap fails until
/// it is decoded or recorded, a closed one until it is removed.
const KNOWN_MISSING: &[(&str, u16, &str)] = &[
    ("MIMG", 0x042, "image_load_by2"),
    ("MIMG", 0x043, "image_load_by4"),
    ("MIMG", 0x04a, "image_load_mip_by2"),
    ("MIMG", 0x04b, "image_load_mip_by4"),
    ("MIMG", 0x052, "image_store_by2"),
    ("MIMG", 0x053, "image_store_by4"),
    ("MIMG", 0x05a, "image_store_mip_by2"),
    ("MIMG", 0x05b, "image_store_mip_by4"),
    ("MIMG", 0x061, "image_gather4h"),
    ("MIMG", 0x062, "image_gather4h_pck"),
    ("MIMG", 0x063, "image_gather8h_pck"),
    ("MIMG", 0x070, "image_load_pck2"),
    ("MIMG", 0x071, "image_load_pck4"),
    ("MIMG", 0x073, "image_load_mip_pck2"),
    ("MIMG", 0x074, "image_load_mip_pck4"),
    ("MIMG", 0x076, "image_store_pck2"),
    ("MIMG", 0x077, "image_store_pck4"),
    ("MIMG", 0x079, "image_store_mip_pck2"),
    ("MIMG", 0x07a, "image_store_mip_pck4"),
    ("VOP3", 0x000, "v_cmp_f_f32"),
    ("VOP3", 0x001, "v_cmp_lt_f32"),
    ("VOP3", 0x002, "v_cmp_eq_f32"),
    ("VOP3", 0x003, "v_cmp_le_f32"),
    ("VOP3", 0x004, "v_cmp_gt_f32"),
    ("VOP3", 0x005, "v_cmp_lg_f32"),
    ("VOP3", 0x006, "v_cmp_ge_f32"),
    ("VOP3", 0x007, "v_cmp_o_f32"),
    ("VOP3", 0x008, "v_cmp_u_f32"),
    ("VOP3", 0x009, "v_cmp_nge_f32"),
    ("VOP3", 0x00a, "v_cmp_nlg_f32"),
    ("VOP3", 0x00b, "v_cmp_ngt_f32"),
    ("VOP3", 0x00c, "v_cmp_nle_f32"),
    ("VOP3", 0x00d, "v_cmp_neq_f32"),
    ("VOP3", 0x00e, "v_cmp_nlt_f32"),
    ("VOP3", 0x00f, "v_cmp_tru_f32"),
    ("VOP3", 0x010, "v_cmpx_f_f32"),
    ("VOP3", 0x011, "v_cmpx_lt_f32"),
    ("VOP3", 0x012, "v_cmpx_eq_f32"),
    ("VOP3", 0x013, "v_cmpx_le_f32"),
    ("VOP3", 0x014, "v_cmpx_gt_f32"),
    ("VOP3", 0x015, "v_cmpx_lg_f32"),
    ("VOP3", 0x016, "v_cmpx_ge_f32"),
    ("VOP3", 0x017, "v_cmpx_o_f32"),
    ("VOP3", 0x018, "v_cmpx_u_f32"),
    ("VOP3", 0x019, "v_cmpx_nge_f32"),
    ("VOP3", 0x01a, "v_cmpx_nlg_f32"),
    ("VOP3", 0x01b, "v_cmpx_ngt_f32"),
    ("VOP3", 0x01c, "v_cmpx_nle_f32"),
    ("VOP3", 0x01d, "v_cmpx_neq_f32"),
    ("VOP3", 0x01e, "v_cmpx_nlt_f32"),
    ("VOP3", 0x01f, "v_cmpx_tru_f32"),
    ("VOP3", 0x020, "v_cmp_f_f64"),
    ("VOP3", 0x021, "v_cmp_lt_f64"),
    ("VOP3", 0x022, "v_cmp_eq_f64"),
    ("VOP3", 0x023, "v_cmp_le_f64"),
    ("VOP3", 0x024, "v_cmp_gt_f64"),
    ("VOP3", 0x025, "v_cmp_lg_f64"),
    ("VOP3", 0x026, "v_cmp_ge_f64"),
    ("VOP3", 0x027, "v_cmp_o_f64"),
    ("VOP3", 0x028, "v_cmp_u_f64"),
    ("VOP3", 0x029, "v_cmp_nge_f64"),
    ("VOP3", 0x02a, "v_cmp_nlg_f64"),
    ("VOP3", 0x02b, "v_cmp_ngt_f64"),
    ("VOP3", 0x02c, "v_cmp_nle_f64"),
    ("VOP3", 0x02d, "v_cmp_neq_f64"),
    ("VOP3", 0x02e, "v_cmp_nlt_f64"),
    ("VOP3", 0x02f, "v_cmp_tru_f64"),
    ("VOP3", 0x030, "v_cmpx_f_f64"),
    ("VOP3", 0x031, "v_cmpx_lt_f64"),
    ("VOP3", 0x032, "v_cmpx_eq_f64"),
    ("VOP3", 0x033, "v_cmpx_le_f64"),
    ("VOP3", 0x034, "v_cmpx_gt_f64"),
    ("VOP3", 0x035, "v_cmpx_lg_f64"),
    ("VOP3", 0x036, "v_cmpx_ge_f64"),
    ("VOP3", 0x037, "v_cmpx_o_f64"),
    ("VOP3", 0x038, "v_cmpx_u_f64"),
    ("VOP3", 0x039, "v_cmpx_nge_f64"),
    ("VOP3", 0x03a, "v_cmpx_nlg_f64"),
    ("VOP3", 0x03b, "v_cmpx_ngt_f64"),
    ("VOP3", 0x03c, "v_cmpx_nle_f64"),
    ("VOP3", 0x03d, "v_cmpx_neq_f64"),
    ("VOP3", 0x03e, "v_cmpx_nlt_f64"),
    ("VOP3", 0x03f, "v_cmpx_tru_f64"),
    ("VOP3", 0x080, "v_cmp_f_i32"),
    ("VOP3", 0x081, "v_cmp_lt_i32"),
    ("VOP3", 0x082, "v_cmp_eq_i32"),
    ("VOP3", 0x083, "v_cmp_le_i32"),
    ("VOP3", 0x084, "v_cmp_gt_i32"),
    ("VOP3", 0x085, "v_cmp_ne_i32"),
    ("VOP3", 0x086, "v_cmp_ge_i32"),
    ("VOP3", 0x087, "v_cmp_t_i32"),
    ("VOP3", 0x088, "v_cmp_class_f32"),
    ("VOP3", 0x089, "v_cmp_lt_i16"),
    ("VOP3", 0x08a, "v_cmp_eq_i16"),
    ("VOP3", 0x08b, "v_cmp_le_i16"),
    ("VOP3", 0x08c, "v_cmp_gt_i16"),
    ("VOP3", 0x08d, "v_cmp_ne_i16"),
    ("VOP3", 0x08e, "v_cmp_ge_i16"),
    ("VOP3", 0x08f, "v_cmp_class_f16"),
    ("VOP3", 0x090, "v_cmpx_f_i32"),
    ("VOP3", 0x091, "v_cmpx_lt_i32"),
    ("VOP3", 0x092, "v_cmpx_eq_i32"),
    ("VOP3", 0x093, "v_cmpx_le_i32"),
    ("VOP3", 0x094, "v_cmpx_gt_i32"),
    ("VOP3", 0x095, "v_cmpx_ne_i32"),
    ("VOP3", 0x096, "v_cmpx_ge_i32"),
    ("VOP3", 0x097, "v_cmpx_t_i32"),
    ("VOP3", 0x098, "v_cmpx_class_f32"),
    ("VOP3", 0x099, "v_cmpx_lt_i16"),
    ("VOP3", 0x09a, "v_cmpx_eq_i16"),
    ("VOP3", 0x09b, "v_cmpx_le_i16"),
    ("VOP3", 0x09c, "v_cmpx_gt_i16"),
    ("VOP3", 0x09d, "v_cmpx_ne_i16"),
    ("VOP3", 0x09e, "v_cmpx_ge_i16"),
    ("VOP3", 0x09f, "v_cmpx_class_f16"),
    ("VOP3", 0x0a0, "v_cmp_f_i64"),
    ("VOP3", 0x0a1, "v_cmp_lt_i64"),
    ("VOP3", 0x0a2, "v_cmp_eq_i64"),
    ("VOP3", 0x0a3, "v_cmp_le_i64"),
    ("VOP3", 0x0a4, "v_cmp_gt_i64"),
    ("VOP3", 0x0a5, "v_cmp_ne_i64"),
    ("VOP3", 0x0a6, "v_cmp_ge_i64"),
    ("VOP3", 0x0a7, "v_cmp_t_i64"),
    ("VOP3", 0x0a8, "v_cmp_class_f64"),
    ("VOP3", 0x0a9, "v_cmp_lt_u16"),
    ("VOP3", 0x0aa, "v_cmp_eq_u16"),
    ("VOP3", 0x0ab, "v_cmp_le_u16"),
    ("VOP3", 0x0ac, "v_cmp_gt_u16"),
    ("VOP3", 0x0ad, "v_cmp_ne_u16"),
    ("VOP3", 0x0ae, "v_cmp_ge_u16"),
    ("VOP3", 0x0b0, "v_cmpx_f_i64"),
    ("VOP3", 0x0b1, "v_cmpx_lt_i64"),
    ("VOP3", 0x0b2, "v_cmpx_eq_i64"),
    ("VOP3", 0x0b3, "v_cmpx_le_i64"),
    ("VOP3", 0x0b4, "v_cmpx_gt_i64"),
    ("VOP3", 0x0b5, "v_cmpx_ne_i64"),
    ("VOP3", 0x0b6, "v_cmpx_ge_i64"),
    ("VOP3", 0x0b7, "v_cmpx_t_i64"),
    ("VOP3", 0x0b8, "v_cmpx_class_f64"),
    ("VOP3", 0x0b9, "v_cmpx_lt_u16"),
    ("VOP3", 0x0ba, "v_cmpx_eq_u16"),
    ("VOP3", 0x0bb, "v_cmpx_le_u16"),
    ("VOP3", 0x0bc, "v_cmpx_gt_u16"),
    ("VOP3", 0x0bd, "v_cmpx_ne_u16"),
    ("VOP3", 0x0be, "v_cmpx_ge_u16"),
    ("VOP3", 0x0c0, "v_cmp_f_u32"),
    ("VOP3", 0x0c1, "v_cmp_lt_u32"),
    ("VOP3", 0x0c2, "v_cmp_eq_u32"),
    ("VOP3", 0x0c3, "v_cmp_le_u32"),
    ("VOP3", 0x0c4, "v_cmp_gt_u32"),
    ("VOP3", 0x0c5, "v_cmp_ne_u32"),
    ("VOP3", 0x0c6, "v_cmp_ge_u32"),
    ("VOP3", 0x0c7, "v_cmp_t_u32"),
    ("VOP3", 0x0c8, "v_cmp_f_f16"),
    ("VOP3", 0x0c9, "v_cmp_lt_f16"),
    ("VOP3", 0x0ca, "v_cmp_eq_f16"),
    ("VOP3", 0x0cb, "v_cmp_le_f16"),
    ("VOP3", 0x0cc, "v_cmp_gt_f16"),
    ("VOP3", 0x0cd, "v_cmp_lg_f16"),
    ("VOP3", 0x0ce, "v_cmp_ge_f16"),
    ("VOP3", 0x0cf, "v_cmp_o_f16"),
    ("VOP3", 0x0d0, "v_cmpx_f_u32"),
    ("VOP3", 0x0d1, "v_cmpx_lt_u32"),
    ("VOP3", 0x0d2, "v_cmpx_eq_u32"),
    ("VOP3", 0x0d3, "v_cmpx_le_u32"),
    ("VOP3", 0x0d4, "v_cmpx_gt_u32"),
    ("VOP3", 0x0d5, "v_cmpx_ne_u32"),
    ("VOP3", 0x0d6, "v_cmpx_ge_u32"),
    ("VOP3", 0x0d7, "v_cmpx_t_u32"),
    ("VOP3", 0x0d8, "v_cmpx_f_f16"),
    ("VOP3", 0x0d9, "v_cmpx_lt_f16"),
    ("VOP3", 0x0da, "v_cmpx_eq_f16"),
    ("VOP3", 0x0db, "v_cmpx_le_f16"),
    ("VOP3", 0x0dc, "v_cmpx_gt_f16"),
    ("VOP3", 0x0dd, "v_cmpx_lg_f16"),
    ("VOP3", 0x0de, "v_cmpx_ge_f16"),
    ("VOP3", 0x0df, "v_cmpx_o_f16"),
    ("VOP3", 0x0e0, "v_cmp_f_u64"),
    ("VOP3", 0x0e1, "v_cmp_lt_u64"),
    ("VOP3", 0x0e2, "v_cmp_eq_u64"),
    ("VOP3", 0x0e3, "v_cmp_le_u64"),
    ("VOP3", 0x0e4, "v_cmp_gt_u64"),
    ("VOP3", 0x0e5, "v_cmp_ne_u64"),
    ("VOP3", 0x0e6, "v_cmp_ge_u64"),
    ("VOP3", 0x0e7, "v_cmp_t_u64"),
    ("VOP3", 0x0e8, "v_cmp_u_f16"),
    ("VOP3", 0x0e9, "v_cmp_nge_f16"),
    ("VOP3", 0x0ea, "v_cmp_nlg_f16"),
    ("VOP3", 0x0eb, "v_cmp_ngt_f16"),
    ("VOP3", 0x0ec, "v_cmp_nle_f16"),
    ("VOP3", 0x0ed, "v_cmp_neq_f16"),
    ("VOP3", 0x0ee, "v_cmp_nlt_f16"),
    ("VOP3", 0x0ef, "v_cmp_tru_f16"),
    ("VOP3", 0x0f0, "v_cmpx_f_u64"),
    ("VOP3", 0x0f1, "v_cmpx_lt_u64"),
    ("VOP3", 0x0f2, "v_cmpx_eq_u64"),
    ("VOP3", 0x0f3, "v_cmpx_le_u64"),
    ("VOP3", 0x0f4, "v_cmpx_gt_u64"),
    ("VOP3", 0x0f5, "v_cmpx_ne_u64"),
    ("VOP3", 0x0f6, "v_cmpx_ge_u64"),
    ("VOP3", 0x0f7, "v_cmpx_t_u64"),
    ("VOP3", 0x0f8, "v_cmpx_u_f16"),
    ("VOP3", 0x0f9, "v_cmpx_nge_f16"),
    ("VOP3", 0x0fa, "v_cmpx_nlg_f16"),
    ("VOP3", 0x0fb, "v_cmpx_ngt_f16"),
    ("VOP3", 0x0fc, "v_cmpx_nle_f16"),
    ("VOP3", 0x0fd, "v_cmpx_neq_f16"),
    ("VOP3", 0x0fe, "v_cmpx_nlt_f16"),
    ("VOP3", 0x0ff, "v_cmpx_tru_f16"),
    ("VOP3", 0x101, "v_cndmask_b32"),
    ("VOP3", 0x103, "v_add_f32"),
    ("VOP3", 0x104, "v_sub_f32"),
    ("VOP3", 0x105, "v_subrev_f32"),
    ("VOP3", 0x106, "v_fmac_legacy_f32"),
    ("VOP3", 0x107, "v_mul_legacy_f32"),
    ("VOP3", 0x108, "v_mul_f32"),
    ("VOP3", 0x109, "v_mul_i32_i24"),
    ("VOP3", 0x10a, "v_mul_hi_i32_i24"),
    ("VOP3", 0x10b, "v_mul_u32_u24"),
    ("VOP3", 0x10c, "v_mul_hi_u32_u24"),
    ("VOP3", 0x10f, "v_min_f32"),
    ("VOP3", 0x110, "v_max_f32"),
    ("VOP3", 0x111, "v_min_i32"),
    ("VOP3", 0x112, "v_max_i32"),
    ("VOP3", 0x113, "v_min_u32"),
    ("VOP3", 0x114, "v_max_u32"),
    ("VOP3", 0x116, "v_lshrrev_b32"),
    ("VOP3", 0x118, "v_ashrrev_i32"),
    ("VOP3", 0x11a, "v_lshlrev_b32"),
    ("VOP3", 0x11b, "v_and_b32"),
    ("VOP3", 0x11c, "v_or_b32"),
    ("VOP3", 0x11d, "v_xor_b32"),
    ("VOP3", 0x11e, "v_xnor_b32"),
    ("VOP3", 0x125, "v_add_nc_u32"),
    ("VOP3", 0x126, "v_sub_nc_u32"),
    ("VOP3", 0x127, "v_subrev_nc_u32"),
    ("VOP3", 0x12b, "v_fmac_f32"),
    ("VOP3", 0x12f, "v_cvt_pkrtz_f16_f32"),
    ("VOP3", 0x132, "v_add_f16"),
    ("VOP3", 0x133, "v_sub_f16"),
    ("VOP3", 0x134, "v_subrev_f16"),
    ("VOP3", 0x135, "v_mul_f16"),
    ("VOP3", 0x136, "v_fmac_f16"),
    ("VOP3", 0x139, "v_max_f16"),
    ("VOP3", 0x13a, "v_min_f16"),
    ("VOP3", 0x13b, "v_ldexp_f16"),
    ("VOP3", 0x180, "v_nop"),
    ("VOP3", 0x181, "v_mov_b32"),
    ("VOP3", 0x182, "v_readfirstlane_b32"),
    ("VOP3", 0x183, "v_cvt_i32_f64"),
    ("VOP3", 0x184, "v_cvt_f64_i32"),
    ("VOP3", 0x185, "v_cvt_f32_i32"),
    ("VOP3", 0x186, "v_cvt_f32_u32"),
    ("VOP3", 0x187, "v_cvt_u32_f32"),
    ("VOP3", 0x188, "v_cvt_i32_f32"),
    ("VOP3", 0x18a, "v_cvt_f16_f32"),
    ("VOP3", 0x18b, "v_cvt_f32_f16"),
    ("VOP3", 0x18c, "v_cvt_rpi_i32_f32"),
    ("VOP3", 0x18d, "v_cvt_flr_i32_f32"),
    ("VOP3", 0x18e, "v_cvt_off_f32_i4"),
    ("VOP3", 0x18f, "v_cvt_f32_f64"),
    ("VOP3", 0x190, "v_cvt_f64_f32"),
    ("VOP3", 0x191, "v_cvt_f32_ubyte0"),
    ("VOP3", 0x192, "v_cvt_f32_ubyte1"),
    ("VOP3", 0x193, "v_cvt_f32_ubyte2"),
    ("VOP3", 0x194, "v_cvt_f32_ubyte3"),
    ("VOP3", 0x195, "v_cvt_u32_f64"),
    ("VOP3", 0x196, "v_cvt_f64_u32"),
    ("VOP3", 0x197, "v_trunc_f64"),
    ("VOP3", 0x198, "v_ceil_f64"),
    ("VOP3", 0x199, "v_rndne_f64"),
    ("VOP3", 0x19a, "v_floor_f64"),
    ("VOP3", 0x19b, "v_pipeflush"),
    ("VOP3", 0x1a0, "v_fract_f32"),
    ("VOP3", 0x1a1, "v_trunc_f32"),
    ("VOP3", 0x1a2, "v_ceil_f32"),
    ("VOP3", 0x1a3, "v_rndne_f32"),
    ("VOP3", 0x1a4, "v_floor_f32"),
    ("VOP3", 0x1a5, "v_exp_f32"),
    ("VOP3", 0x1a7, "v_log_f32"),
    ("VOP3", 0x1aa, "v_rcp_f32"),
    ("VOP3", 0x1ab, "v_rcp_iflag_f32"),
    ("VOP3", 0x1ae, "v_rsq_f32"),
    ("VOP3", 0x1af, "v_rcp_f64"),
    ("VOP3", 0x1b1, "v_rsq_f64"),
    ("VOP3", 0x1b3, "v_sqrt_f32"),
    ("VOP3", 0x1b4, "v_sqrt_f64"),
    ("VOP3", 0x1b5, "v_sin_f32"),
    ("VOP3", 0x1b6, "v_cos_f32"),
    ("VOP3", 0x1b7, "v_not_b32"),
    ("VOP3", 0x1b8, "v_bfrev_b32"),
    ("VOP3", 0x1b9, "v_ffbh_u32"),
    ("VOP3", 0x1ba, "v_ffbl_b32"),
    ("VOP3", 0x1bb, "v_ffbh_i32"),
    ("VOP3", 0x1bc, "v_frexp_exp_i32_f64"),
    ("VOP3", 0x1bd, "v_frexp_mant_f64"),
    ("VOP3", 0x1be, "v_fract_f64"),
    ("VOP3", 0x1bf, "v_frexp_exp_i32_f32"),
    ("VOP3", 0x1c0, "v_frexp_mant_f32"),
    ("VOP3", 0x1c1, "v_clrexcp"),
    ("VOP3", 0x1c2, "v_movreld_b32"),
    ("VOP3", 0x1d0, "v_cvt_f16_u16"),
    ("VOP3", 0x1d1, "v_cvt_f16_i16"),
    ("VOP3", 0x1d2, "v_cvt_u16_f16"),
    ("VOP3", 0x1d3, "v_cvt_i16_f16"),
    ("VOP3", 0x1d4, "v_rcp_f16"),
    ("VOP3", 0x1d5, "v_sqrt_f16"),
    ("VOP3", 0x1d6, "v_rsq_f16"),
    ("VOP3", 0x1d7, "v_log_f16"),
    ("VOP3", 0x1d8, "v_exp_f16"),
    ("VOP3", 0x1d9, "v_frexp_mant_f16"),
    ("VOP3", 0x1da, "v_frexp_exp_i16_f16"),
    ("VOP3", 0x1db, "v_floor_f16"),
    ("VOP3", 0x1dc, "v_ceil_f16"),
    ("VOP3", 0x1dd, "v_trunc_f16"),
    ("VOP3", 0x1de, "v_rndne_f16"),
    ("VOP3", 0x1df, "v_fract_f16"),
    ("VOP3", 0x1e0, "v_sin_f16"),
    ("VOP3", 0x1e1, "v_cos_f16"),
    ("VOP3", 0x1e2, "v_sat_pk_u8_i16"),
    ("VOP3", 0x1e3, "v_cvt_norm_i16_f16"),
    ("VOP3", 0x1e4, "v_cvt_norm_u16_f16"),
    ("VOP3", 0x200, "v_interp_p1_f32"),
    ("VOP3", 0x201, "v_interp_p2_f32"),
    ("VOP3", 0x202, "v_interp_mov_f32"),
    ("VOP3P", 0x018, "v_dot8_i32_i4"),

];

/// `VICTORY_AMD_ISA_XML`-gated: the whole check needs the archive.
#[test]
fn the_tables_match_amds_machine_readable_rdna2_isa() {
    let Ok(path) = std::env::var("VICTORY_AMD_ISA_XML") else {
        return;
    };
    let xml = std::fs::read_to_string(&path).unwrap();
    let tables: &[(&str, &[(u16, &str)])] = &[
        ("SOP2", SOP2),
        ("SOPK", SOPK),
        ("SOP1", SOP1),
        ("SOPC", SOPC),
        ("SOPP", SOPP),
        ("SMEM", SMEM),
        ("VOP2", VOP2),
        ("VOP1", VOP1),
        ("VOPC", VOPC),
        ("VOP3", VOP3),
        ("VOP3P", VOP3P),
        ("VINTRP", VINTRP),
        ("DS", DS),
        ("MUBUF", MUBUF),
        ("MTBUF", MTBUF),
        ("MIMG", MIMG),
        ("FLAT", FLAT),
        ("GLOBAL", GLOBAL),
        ("SCRATCH", SCRATCH),
    ];
    let (spec, _) = spec(&xml);
    let mut wrong = Vec::new();
    let mut missing = BTreeSet::new();
    for ((encoding, opcode), name) in &spec {
        let Some((_, table)) = tables.iter().find(|(t, _)| t == encoding) else {
            continue;
        };
        match table.iter().find(|&&(o, _)| o == *opcode) {
            Some(&(_, ours)) if ours != name => wrong.push((encoding, *opcode, name, ours)),
            Some(_) => {}
            None => {
                missing.insert((*encoding, *opcode, name.clone()));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "our tables disagree with the specification (encoding, opcode, spec, ours): {wrong:#?}"
    );
    let known: BTreeSet<_> = KNOWN_MISSING
        .iter()
        .map(|&(encoding, opcode, name)| (encoding, opcode, name.to_string()))
        .collect();
    let new: Vec<_> = missing.difference(&known).collect();
    let closed: Vec<_> = known.difference(&missing).collect();
    assert!(
        new.is_empty(),
        "{} specification instructions no table decodes (decode them, or record the gap):\n{new:#?}",
        new.len()
    );
    assert!(
        closed.is_empty(),
        "{} recorded gaps are decoded now; remove them from KNOWN_MISSING:\n{closed:#?}",
        closed.len()
    );
    eprintln!(
        "gfx10 vs the specification: {} default encodings, {} in our tables, {} gaps",
        spec.len(),
        spec.len() - missing.len(),
        missing.len()
    );
}

/// The specification's `(encoding, opcode) -> name` for its `default` encodings, and all its
/// instruction names, parsed out of the archive's XML: one `<Instruction>` block per
/// instruction, its `<InstructionEncoding>` blocks each naming an encoding and, at the
/// `default` condition, the base opcode.
fn spec(xml: &str) -> (BTreeMap<(&'static str, u16), String>, BTreeSet<String>) {
    let mut encodings = BTreeMap::new();
    let mut names = BTreeSet::new();
    let mut at = 0;
    while let Some(found) = xml[at..].find("<Instruction>") {
        let start = at + found;
        let Some(end) = xml[start..].find("</Instruction>") else {
            break;
        };
        let block = &xml[start..start + end];
        at = start + end;
        let name = text(block, "<InstructionName>");
        if name.is_empty() {
            continue;
        }
        names.insert(name.to_ascii_lowercase());
        let mut eat = 0;
        while let Some(found) = block[eat..].find("<InstructionEncoding>") {
            let es = eat + found;
            let Some(ee) = block[es..].find("</InstructionEncoding>") else {
                break;
            };
            let encoding = &block[es..es + ee];
            eat = es + ee;
            let Some(table) = encoding_table(text(encoding, "<EncodingName>")) else {
                continue;
            };
            if text(encoding, "<EncodingCondition>") != "default" {
                continue;
            }
            let Some(opcode) = number(encoding, "<Opcode Radix=\"10\">") else {
                continue;
            };
            encodings.insert((table, opcode), name.to_ascii_lowercase());
        }
    }
    (encodings, names)
}

/// Our table for a specification encoding name (`ENC_FLAT_GLBL` is the global one; `EXP`
/// has no opcode table of its own and `ENC_INST_LITERAL` is the literal, not an encoding).
fn encoding_table(encoding: &str) -> Option<&'static str> {
    Some(match encoding {
        "ENC_SOP2" => "SOP2",
        "ENC_SOPK" => "SOPK",
        "ENC_SOP1" => "SOP1",
        "ENC_SOPC" => "SOPC",
        "ENC_SOPP" => "SOPP",
        "ENC_SMEM" => "SMEM",
        "ENC_VOP2" => "VOP2",
        "ENC_VOP1" => "VOP1",
        "ENC_VOPC" => "VOPC",
        "ENC_VOP3" => "VOP3",
        "ENC_VOP3P" => "VOP3P",
        "ENC_VINTRP" => "VINTRP",
        "ENC_DS" => "DS",
        "ENC_MUBUF" => "MUBUF",
        "ENC_MTBUF" => "MTBUF",
        "ENC_MIMG" => "MIMG",
        "ENC_FLAT" => "FLAT",
        "ENC_FLAT_GLBL" => "GLOBAL",
        "ENC_FLAT_SCRATCH" => "SCRATCH",
        _ => return None,
    })
}

/// The text of the first `tag` element in `block`, `""` when there is none.
fn text<'a>(block: &'a str, tag: &str) -> &'a str {
    let Some(start) = block.find(tag) else {
        return "";
    };
    let rest = &block[start + tag.len()..];
    let end = rest.find('<').unwrap_or(rest.len());
    rest[..end].trim()
}

/// The number in the first `tag` element in `block`.
fn number(block: &str, tag: &str) -> Option<u16> {
    let start = block.find(tag)?;
    let rest = &block[start + tag.len()..];
    let end = rest.find('<')?;
    rest[..end].trim().parse().ok()
}
