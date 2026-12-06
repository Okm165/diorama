//! The hash Lighter signs a transaction over: Poseidon2 over the Goldilocks
//! field (`p = 2^64 − 2^32 + 1`), plonky2's instance (width 12, rate 8, x⁷
//! S-box, 8 full and 22 partial rounds), squeezed to five elements and served
//! as 40 bytes little-endian (`HashToQuinticExtension(...).ToLittleEndianBytes()`
//! in lighter-go). Written from poseidon_crypto v0.0.15
//! (<https://github.com/elliottech/poseidon_crypto/tree/v0.0.15/hash/poseidon2_goldilocks_plonky2>)
//! and held to lighter-go's own outputs (`crates/lighter/fixtures/lighter-go.json`).
//!
//! The sponge overwrites, it does not add: each block of up to eight inputs
//! replaces the rate part of the state, then the state is permuted; an empty
//! input is never permuted (its hash is zero). Arithmetic is plain modular
//! arithmetic over `u128`; the reference keeps non-canonical forms between
//! operations, which denote the same field elements, and canonicalises its
//! output as this does.

/// The Goldilocks prime.
pub(crate) const P: u64 = 0xFFFF_FFFF_0000_0001;
const WIDTH: usize = 12;
const RATE: usize = 8;
const ROUNDS_F_HALF: usize = 4;
const ROUNDS_P: usize = 22;

/// The full rounds' constants (poseidon_crypto `EXTERNAL_CONSTANTS`).
const EXTERNAL: [[u64; WIDTH]; 2 * ROUNDS_F_HALF] = [
    [
        15_492_826_721_047_263_190, 11_728_330_187_201_910_315, 8_836_021_247_773_420_868, 16_777_404_051_263_952_451,
        5_510_875_212_538_051_896, 6_173_089_941_271_892_285, 2_927_757_366_422_211_339, 10_340_958_981_325_008_808,
        8_541_987_352_684_552_425, 9_739_599_543_776_434_497, 15_073_950_188_101_532_019, 12_084_856_431_752_384_512,
    ],
    [
        4_584_713_381_960_671_270, 8_807_052_963_476_652_830, 54_136_601_502_601_741, 4_872_702_333_905_478_703,
        5_551_030_319_979_516_287, 12_889_366_755_535_460_989, 16_329_242_193_178_844_328, 412_018_088_475_211_848,
        10_505_784_623_379_650_541, 9_758_812_378_619_434_837, 7_421_979_329_386_275_117, 375_240_370_024_755_551,
    ],
    [
        3_331_431_125_640_721_931, 15_684_937_309_956_309_981, 578_521_833_432_107_983, 14_379_242_000_670_861_838,
        17_922_409_828_154_900_976, 8_153_494_278_429_192_257, 15_904_673_920_630_731_971, 11_217_863_998_460_634_216,
        3_301_540_195_510_742_136, 9_937_973_023_749_922_003, 3_059_102_938_155_026_419, 1_895_288_289_490_976_132,
    ],
    [
        5_580_912_693_628_927_540, 10_064_804_080_494_788_323, 9_582_481_583_369_602_410, 10_186_259_561_546_797_986,
        247_426_333_829_703_916, 13_193_193_905_461_376_067, 6_386_232_593_701_758_044, 17_954_717_245_501_896_472,
        1_531_720_443_376_282_699, 2_455_761_864_255_501_970, 11_234_429_217_864_304_495, 4_746_959_618_548_874_102,
    ],
    [
        13_571_697_342_473_846_203, 17_477_857_865_056_504_753, 15_963_032_953_523_553_760, 16_033_593_225_279_635_898,
        14_252_634_232_868_282_405, 8_219_748_254_835_277_737, 7_459_165_569_491_914_711, 15_855_939_513_193_752_003,
        16_788_866_461_340_278_896, 7_102_224_659_693_946_577, 3_024_718_005_636_976_471, 13_695_468_978_618_890_430,
    ],
    [
        8_214_202_050_877_825_436, 2_670_727_992_739_346_204, 16_259_532_062_589_659_211, 11_869_922_396_257_088_411,
        3_179_482_916_972_760_137, 13_525_476_046_633_427_808, 3_217_337_278_042_947_412, 14_494_689_598_654_046_340,
        15_837_379_330_312_175_383, 8_029_037_639_801_151_344, 2_153_456_285_263_517_937, 8_301_106_462_311_849_241,
    ],
    [
        13_294_194_396_455_217_955, 17_394_768_489_610_594_315, 12_847_609_130_464_867_455, 14_015_739_446_356_528_640,
        5_879_251_655_839_607_853, 9_747_000_124_977_436_185, 8_950_393_546_890_284_269, 10_765_765_936_405_694_368,
        14_695_323_910_334_139_959, 16_366_254_691_123_000_864, 15_292_774_414_889_043_182, 10_910_394_433_429_313_384,
    ],
    [
        17_253_424_460_214_596_184, 3_442_854_447_664_030_446, 3_005_570_425_335_613_727, 10_859_158_614_900_201_063,
        9_763_230_642_109_343_539, 6_647_722_546_511_515_039, 909_012_944_955_815_706, 18_101_204_076_790_399_111,
        11_588_128_829_349_125_809, 15_863_878_496_612_806_566, 5_201_119_062_417_750_399, 176_665_553_780_565_743,
    ],
];

/// The partial rounds' constants (poseidon_crypto `INTERNAL_CONSTANTS`).
const INTERNAL: [u64; ROUNDS_P] = [
    11_921_381_764_981_422_944, 10_318_423_381_711_320_787, 8_291_411_502_347_000_766, 229_948_027_109_387_563,
    9_152_521_390_190_983_261, 7_129_306_032_690_285_515, 15_395_989_607_365_232_011, 8_641_397_269_074_305_925,
    17_256_848_792_241_043_600, 6_046_475_228_902_245_682, 12_041_608_676_381_094_092, 12_785_542_378_683_951_657,
    14_546_032_085_337_914_034, 3_304_199_118_235_116_851, 16_499_627_707_072_547_655, 10_386_478_025_625_759_321,
    13_475_579_315_436_919_170, 16_042_710_511_297_532_028, 1_411_266_850_385_657_080, 9_024_840_976_168_649_958,
    14_047_056_970_978_379_368, 838_728_605_080_212_101,
];

/// The internal layer's diagonal (Plonky3's `MATRIX_DIAG_12_GOLDILOCKS`).
const DIAGONAL: [u64; WIDTH] = [
    0xc3b6_c08e_23ba_9300, 0xd84b_5de9_4a32_4fb6, 0x0d0c_371c_5b35_b84f, 0x7964_f570_e718_8037,
    0x5daf_18bb_d996_604b, 0x6743_bc47_b959_5257, 0x5528_b936_2c59_bb70, 0xac45_e25b_7127_b68b,
    0xa207_7d7d_fbb6_06b5, 0xf3fa_ac6f_aee3_78ae, 0x0c63_88b5_1545_e883, 0xd27d_bb69_4491_7b60,
];

pub(crate) fn reduce(x: u128) -> u64 {
    // The remainder of a division by a u64 modulus fits in u64.
    u64::try_from(x % u128::from(P)).unwrap_or_default()
}

pub(crate) fn add(a: u64, b: u64) -> u64 {
    reduce(u128::from(a) + u128::from(b))
}

pub(crate) fn mul(a: u64, b: u64) -> u64 {
    reduce(u128::from(a) * u128::from(b))
}

/// `x⁷`.
fn sbox(x: u64) -> u64 {
    let x2 = mul(x, x);
    let x3 = mul(x2, x);
    mul(mul(x3, x3), x)
}

/// The external layer: each block of four through Poseidon2's 4×4 matrix,
/// then every lane plus the sum of its column across the three blocks.
fn external(s: &mut [u64; WIDTH]) {
    for block in s.as_chunks_mut::<4>().0 {
        let [a, b, c, d] = *block;
        let (ab, cd) = (add(a, b), add(c, d));
        let all = add(ab, cd);
        block[0] = add(add(all, ab), b);
        block[1] = add(add(all, b), add(c, c));
        block[2] = add(add(all, cd), d);
        block[3] = add(add(all, d), add(a, a));
    }
    let sums: [u64; 4] = std::array::from_fn(|i| add(add(s[i], s[i + 4]), s[i + 8]));
    for (i, lane) in s.iter_mut().enumerate() {
        *lane = add(*lane, sums[i % 4]);
    }
}

/// The internal layer: every lane `sum + lane × diagonal`.
fn internal(s: &mut [u64; WIDTH]) {
    let sum = s.iter().fold(0, |acc, lane| add(acc, *lane));
    for (lane, diagonal) in s.iter_mut().zip(DIAGONAL) {
        *lane = add(sum, mul(*lane, diagonal));
    }
}

fn full_rounds(s: &mut [u64; WIDTH], constants: &[[u64; WIDTH]]) {
    for round in constants {
        for (lane, constant) in s.iter_mut().zip(round) {
            *lane = sbox(add(*lane, *constant));
        }
        external(s);
    }
}

fn permute(s: &mut [u64; WIDTH]) {
    external(s);
    full_rounds(s, &EXTERNAL[..ROUNDS_F_HALF]);
    for constant in INTERNAL {
        s[0] = sbox(add(s[0], constant));
        internal(s);
    }
    full_rounds(s, &EXTERNAL[ROUNDS_F_HALF..]);
}

/// The five-element hash of `input`, as lighter-go's 40 bytes.
#[must_use]
pub fn hash_to_quintic(input: &[u64]) -> [u8; 40] {
    let mut state = [0u64; WIDTH];
    for block in input.chunks(RATE) {
        for (lane, value) in state.iter_mut().zip(block) {
            *lane = reduce(u128::from(*value));
        }
        permute(&mut state);
    }
    let mut out = [0u8; 40];
    for (bytes, lane) in out.as_chunks_mut::<8>().0.iter_mut().zip(state) {
        bytes.copy_from_slice(&lane.to_le_bytes());
    }
    out
}

/// The 40 bytes as the five field elements they encode (canonical).
#[must_use]
pub fn elements(hash: &[u8; 40]) -> [u64; 5] {
    std::array::from_fn(|i| {
        let mut word = [0u8; 8];
        word.copy_from_slice(&hash[i * 8..i * 8 + 8]);
        u64::from_le_bytes(word)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// lighter-go's own outputs (`fixtures/lighter-go.json`).
    #[test]
    fn the_hash_is_lighter_gos() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/lighter-go.json")).unwrap();
        let cases = vectors["poseidon2"].as_array().unwrap();
        assert_eq!(cases.len(), 5);
        for case in cases {
            let input: Vec<u64> = case["in"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().parse().unwrap())
                .collect();
            let out = alloy_primitives::hex::encode(hash_to_quintic(&input));
            assert_eq!(out, case["out"].as_str().unwrap(), "input {input:?}");
        }
    }
}
