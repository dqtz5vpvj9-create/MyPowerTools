//! Pure-Rust ISO/IEC 18004 QR Code encoder (Byte mode, Error Correction Level L,
//! versions 1..=20, up to 858 bytes) with zero external dependencies.

/// Square boolean matrix of QR modules (`true` = dark).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub version: u8,
    pub size: usize,
    modules: Vec<bool>,
}

impl QrMatrix {
    pub fn get(&self, x: usize, y: usize) -> bool {
        self.modules[y * self.size + x]
    }
}

/// ECC Level L block layout per ISO/IEC 18004 Table 9 for versions 1..=20:
/// `(total_data_cw, ec_cw_per_block, g1_blocks, g1_data_cw, g2_blocks, g2_data_cw)`.
const ECC_L_TABLE: [(usize, usize, usize, usize, usize, usize); 20] = [
    (19, 7, 1, 19, 0, 0),     // v1
    (34, 10, 1, 34, 0, 0),    // v2
    (55, 15, 1, 55, 0, 0),    // v3
    (80, 20, 1, 80, 0, 0),    // v4
    (108, 26, 1, 108, 0, 0),  // v5
    (136, 18, 2, 68, 0, 0),   // v6
    (156, 20, 2, 78, 0, 0),   // v7
    (194, 24, 2, 97, 0, 0),   // v8
    (232, 30, 2, 116, 0, 0),  // v9
    (274, 18, 2, 68, 2, 69),  // v10
    (324, 20, 4, 81, 0, 0),   // v11
    (370, 24, 2, 92, 2, 93),  // v12
    (428, 26, 4, 107, 0, 0),  // v13
    (461, 30, 3, 115, 1, 116),// v14
    (523, 22, 5, 87, 1, 88),  // v15
    (589, 24, 5, 98, 1, 99),  // v16
    (647, 28, 1, 107, 5, 108),// v17
    (721, 30, 5, 120, 1, 121),// v18
    (795, 28, 3, 113, 4, 114),// v19
    (861, 28, 3, 107, 5, 108),// v20
];

/// Alignment pattern center coordinates per ISO/IEC 18004 Annex E for versions 1..=20.
fn alignment_centers(version: u8) -> &'static [usize] {
    match version {
        1 => &[],
        2 => &[6, 18],
        3 => &[6, 22],
        4 => &[6, 26],
        5 => &[6, 30],
        6 => &[6, 34],
        7 => &[6, 22, 38],
        8 => &[6, 24, 42],
        9 => &[6, 26, 46],
        10 => &[6, 28, 50],
        11 => &[6, 30, 54],
        12 => &[6, 32, 58],
        13 => &[6, 34, 62],
        14 => &[6, 26, 46, 66],
        15 => &[6, 26, 48, 70],
        16 => &[6, 26, 50, 74],
        17 => &[6, 30, 54, 78],
        18 => &[6, 30, 56, 82],
        19 => &[6, 30, 58, 86],
        20 => &[6, 34, 62, 90],
        _ => &[],
    }
}

/// Encodes `data` bytes into an ECC-L QR matrix, or returns `None` if it exceeds v20-L (858 bytes).
pub fn encode_bytes(data: &[u8]) -> Option<QrMatrix> {
    let version = choose_version(data.len())?;
    let spec = ECC_L_TABLE[(version - 1) as usize];
    let size = 17 + 4 * version as usize;

    let data_codewords = build_data_codewords(data, version, spec.0);
    let final_codewords = interleave_with_ecc(&data_codewords, spec);

    let mut base_modules = vec![false; size * size];
    let mut is_function = vec![false; size * size];

    place_function_patterns(version, size, &mut base_modules, &mut is_function);
    place_codewords(size, &final_codewords, &mut base_modules, &is_function);

    // Choose the mask (0..=7) minimizing ISO/IEC 18004 penalty score.
    let mut best_modules = base_modules.clone();
    let mut best_penalty = u32::MAX;
    for mask in 0u8..8 {
        let mut candidate = base_modules.clone();
        apply_mask(size, mask, &mut candidate, &is_function);
        place_format_info(size, mask, &mut candidate);
        let penalty = penalty_score(size, &candidate);
        if penalty < best_penalty {
            best_penalty = penalty;
            best_modules = candidate;
        }
    }

    Some(QrMatrix {
        version,
        size,
        modules: best_modules,
    })
}

fn choose_version(len: usize) -> Option<u8> {
    for (idx, &(total_data_cw, _, _, _, _, _)) in ECC_L_TABLE.iter().enumerate() {
        let version = (idx + 1) as u8;
        let count_bits = if version <= 9 { 8 } else { 16 };
        let header_bits = 4 + count_bits;
        let capacity_bytes = (total_data_cw * 8 - header_bits) / 8;
        if len <= capacity_bytes {
            return Some(version);
        }
    }
    None
}

fn build_data_codewords(data: &[u8], version: u8, total_data_cw: usize) -> Vec<u8> {
    let mut bits = Vec::with_capacity(total_data_cw * 8);
    // Byte mode indicator: 0100
    push_bits(&mut bits, 0b0100, 4);
    let count_bits = if version <= 9 { 8 } else { 16 };
    push_bits(&mut bits, data.len() as u32, count_bits);
    for &byte in data {
        push_bits(&mut bits, u32::from(byte), 8);
    }
    // Terminator (up to 4 zero bits).
    let max_bits = total_data_cw * 8;
    let term = (max_bits - bits.len()).min(4);
    push_bits(&mut bits, 0, term);
    // Pad to byte boundary.
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut cw = Vec::with_capacity(total_data_cw);
    for chunk in bits.chunks_exact(8) {
        let mut b = 0u8;
        for &bit in chunk {
            b = (b << 1) | u8::from(bit);
        }
        cw.push(b);
    }
    let mut toggle = true;
    while cw.len() < total_data_cw {
        cw.push(if toggle { 0xEC } else { 0x11 });
        toggle = !toggle;
    }
    cw
}

fn push_bits(bits: &mut Vec<bool>, value: u32, count: usize) {
    for shift in (0..count).rev() {
        bits.push(((value >> shift) & 1) != 0);
    }
}

fn interleave_with_ecc(
    data_cw: &[u8],
    spec: (usize, usize, usize, usize, usize, usize),
) -> Vec<u8> {
    let (_, ec_len, g1_blks, g1_data, g2_blks, g2_data) = spec;
    let total_blocks = g1_blks + g2_blks;
    let generator = rs_generator(ec_len);

    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(total_blocks);
    let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);
    let mut offset = 0usize;
    for _ in 0..g1_blks {
        let block = &data_cw[offset..offset + g1_data];
        offset += g1_data;
        ec_blocks.push(rs_remainder(block, &generator));
        data_blocks.push(block);
    }
    for _ in 0..g2_blks {
        let block = &data_cw[offset..offset + g2_data];
        offset += g2_data;
        ec_blocks.push(rs_remainder(block, &generator));
        data_blocks.push(block);
    }

    let max_data = g1_data.max(g2_data);
    let mut out = Vec::with_capacity(data_cw.len() + ec_len * total_blocks);
    for i in 0..max_data {
        for block in &data_blocks {
            if let Some(&b) = block.get(i) {
                out.push(b);
            }
        }
    }
    for i in 0..ec_len {
        for ec in &ec_blocks {
            out.push(ec[i]);
        }
    }
    out
}

/// Multiplication in GF(2^8) with primitive polynomial `x^8 + x^4 + x^3 + x^2 + 1` (0x11D).
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            acc ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    acc
}

/// Computes generator polynomial coefficients of degree `degree` (excluding leading 1).
fn rs_generator(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    poly
}

fn rs_remainder(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; generator.len()];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.rotate_left(1);
        if let Some(last) = rem.last_mut() {
            *last = 0;
        }
        for (slot, &coeff) in rem.iter_mut().zip(generator.iter()) {
            *slot ^= gf_mul(coeff, factor);
        }
    }
    rem
}

fn set_func(
    size: usize,
    x: usize,
    y: usize,
    dark: bool,
    modules: &mut [bool],
    is_func: &mut [bool],
) {
    let idx = y * size + x;
    modules[idx] = dark;
    is_func[idx] = true;
}

fn place_function_patterns(
    version: u8,
    size: usize,
    modules: &mut [bool],
    is_func: &mut [bool],
) {
    // Timing patterns.
    for i in 0..size {
        set_func(size, 6, i, i % 2 == 0, modules, is_func);
        set_func(size, i, 6, i % 2 == 0, modules, is_func);
    }

    // Finder patterns + separators.
    for &(ox, oy) in &[(0isize, 0isize), (size as isize - 7, 0), (0, size as isize - 7)] {
        for dy in -1isize..=7 {
            for dx in -1isize..=7 {
                let x = ox + dx;
                let y = oy + dy;
                if x < 0 || y < 0 || x >= size as isize || y >= size as isize {
                    continue;
                }
                let dist = (dx - 3).abs().max((dy - 3).abs());
                let dark = dist != 2 && dist != 4;
                set_func(size, x as usize, y as usize, dark, modules, is_func);
            }
        }
    }

    // Alignment patterns.
    let centers = alignment_centers(version);
    for (iy, &cy) in centers.iter().enumerate() {
        for (ix, &cx) in centers.iter().enumerate() {
            let last = centers.len() - 1;
            if (ix == 0 && iy == 0) || (ix == last && iy == 0) || (ix == 0 && iy == last) {
                continue;
            }
            for dy in -2isize..=2 {
                for dx in -2isize..=2 {
                    let dark = dx.abs().max(dy.abs()) != 1;
                    set_func(
                        size,
                        (cx as isize + dx) as usize,
                        (cy as isize + dy) as usize,
                        dark,
                        modules,
                        is_func,
                    );
                }
            }
        }
    }

    // Reserve format information areas (filled per mask later).
    for i in 0..=8 {
        if i != 6 {
            set_func(size, 8, i, false, modules, is_func);
            set_func(size, i, 8, false, modules, is_func);
        }
    }
    for i in 0..8 {
        set_func(size, size - 1 - i, 8, false, modules, is_func);
        set_func(size, 8, size - 1 - i, false, modules, is_func);
    }
    // Dark module.
    set_func(size, 8, size - 8, true, modules, is_func);

    // Version information for v7+.
    if version >= 7 {
        let bits = version_info_bits(version);
        for i in 0..18 {
            let dark = ((bits >> i) & 1) != 0;
            let a = size - 11 + (i % 3);
            let b = i / 3;
            set_func(size, a, b, dark, modules, is_func);
            set_func(size, b, a, dark, modules, is_func);
        }
    }
}

/// BCH(15,5) format bits for ECC Level L (`01`) and `mask` (`0..=7`), masked by `0x5412`.
fn format_info_bits(mask: u8) -> u32 {
    let data = (0b01u32 << 3) | u32::from(mask & 7);
    let mut rem = data << 10;
    for i in (10..15).rev() {
        if ((rem >> i) & 1) != 0 {
            rem ^= 0x537 << (i - 10);
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

/// BCH(18,6) version bits for versions 7..=40.
fn version_info_bits(version: u8) -> u32 {
    let data = u32::from(version);
    let mut rem = data << 12;
    for i in (12..18).rev() {
        if ((rem >> i) & 1) != 0 {
            rem ^= 0x1F25 << (i - 12);
        }
    }
    (data << 12) | rem
}

fn place_format_info(size: usize, mask: u8, modules: &mut [bool]) {
    let bits = format_info_bits(mask);
    // Primary copy around top-left finder pattern.
    for i in 0..6 {
        modules[i * size + 8] = ((bits >> i) & 1) != 0;
    }
    modules[7 * size + 8] = ((bits >> 6) & 1) != 0;
    modules[8 * size + 8] = ((bits >> 7) & 1) != 0;
    modules[8 * size + 7] = ((bits >> 8) & 1) != 0;
    for i in 9..15 {
        modules[8 * size + (14 - i)] = ((bits >> i) & 1) != 0;
    }
    // Secondary copy along bottom-left and top-right finder patterns.
    for i in 0..8 {
        modules[8 * size + (size - 1 - i)] = ((bits >> i) & 1) != 0;
    }
    for i in 8..15 {
        modules[(size - 15 + i) * size + 8] = ((bits >> i) & 1) != 0;
    }
    modules[(size - 8) * size + 8] = true;
}

fn place_codewords(size: usize, codewords: &[u8], modules: &mut [bool], is_func: &[bool]) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut right = size as isize - 1;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        for vert in 0..size {
            for j in 0..2 {
                let x = (right - j) as usize;
                let upward = ((right + 1) & 2) == 0;
                let y = if upward { size - 1 - vert } else { vert };
                let idx = y * size + x;
                if !is_func[idx] && bit_idx < total_bits {
                    let dark = ((codewords[bit_idx >> 3] >> (7 - (bit_idx & 7))) & 1) != 0;
                    modules[idx] = dark;
                    bit_idx += 1;
                }
            }
        }
        right -= 2;
    }
}

fn apply_mask(size: usize, mask: u8, modules: &mut [bool], is_func: &[bool]) {
    for y in 0..size {
        for x in 0..size {
            let idx = y * size + x;
            if is_func[idx] {
                continue;
            }
            let invert = match mask {
                0 => (x + y) % 2 == 0,
                1 => y % 2 == 0,
                2 => x % 3 == 0,
                3 => (x + y) % 3 == 0,
                4 => (x / 3 + y / 2) % 2 == 0,
                5 => (x * y) % 2 + (x * y) % 3 == 0,
                6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
                7 => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
                _ => false,
            };
            if invert {
                modules[idx] = !modules[idx];
            }
        }
    }
}

fn penalty_score(size: usize, modules: &[bool]) -> u32 {
    let mut score = 0u32;
    let at = |x: usize, y: usize| modules[y * size + x];

    // Rule 1: runs of 5+ same-color modules in rows and columns.
    for y in 0..size {
        let mut run_color = at(0, y);
        let mut run_len = 1u32;
        for x in 1..size {
            let c = at(x, y);
            if c == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_color = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }
    for x in 0..size {
        let mut run_color = at(x, 0);
        let mut run_len = 1u32;
        for y in 1..size {
            let c = at(x, y);
            if c == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    score += run_len - 2;
                }
                run_color = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            score += run_len - 2;
        }
    }

    // Rule 2: 2x2 blocks of same color.
    for y in 0..size.saturating_sub(1) {
        for x in 0..size.saturating_sub(1) {
            let c = at(x, y);
            if c == at(x + 1, y) && c == at(x, y + 1) && c == at(x + 1, y + 1) {
                score += 3;
            }
        }
    }

    // Rule 4: balance of dark modules.
    let dark = modules.iter().filter(|&&m| m).count() as i64;
    let total = (size * size) as i64;
    let k = ((dark * 20 - total * 10).abs() + total - 1) / total;
    score += ((k - 1).max(0) * 10) as u32;
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_short_and_pairing_length_payloads_with_valid_finders() {
        let q = encode_bytes(b"mpt://pair/test").expect("v1-v20 should encode");
        assert_eq!(q.size, 17 + 4 * q.version as usize);
        // Top-left finder corners and center must be dark.
        assert!(q.get(0, 0));
        assert!(q.get(6, 0));
        assert!(q.get(0, 6));
        assert!(q.get(3, 3));
        assert!(!q.get(1, 1));
        assert!(q.get(8, q.size - 8));

        let payload = vec![b'A'; 420];
        let large = encode_bytes(&payload).expect("420-byte pairing code should fit");
        assert!(large.version >= 13);
        assert!(encode_bytes(&vec![b'A'; 900]).is_none());
    }

    #[test]
    fn ecc_l_table_matches_exact_module_capacities() {
        for v in 1u8..=20 {
            let size = 17 + 4 * v as usize;
            let mut modules = vec![false; size * size];
            let mut is_func = vec![false; size * size];
            place_function_patterns(v, size, &mut modules, &mut is_func);
            let data_modules = is_func.iter().filter(|&&f| !f).count();
            let capacity_cw = data_modules / 8;
            let (total_data, ec_per_blk, g1, g1_data, g2, g2_data) = ECC_L_TABLE[(v - 1) as usize];
            assert_eq!(g1 * g1_data + g2 * g2_data, total_data);
            assert_eq!(total_data + ec_per_blk * (g1 + g2), capacity_cw, "version {v}");
        }
    }

    #[test]
    fn rs_codeword_has_zero_syndrome_and_format_bits_match_spec() {
        // Known ISO/IEC 18004 example: format bits for ECC-L (01), mask 0 -> 0x77C4.
        assert_eq!(format_info_bits(0), 0x77C4);
        // Known version info for v7 -> 0x07C94.
        assert_eq!(version_info_bits(7), 0x07C94);

        let data = b"hello world";
        let generator = rs_generator(7);
        let rem = rs_remainder(data, &generator);
        let mut full = data.to_vec();
        full.extend_from_slice(&rem);
        assert!(rs_remainder(&full, &generator).iter().all(|&b| b == 0));
    }
}
