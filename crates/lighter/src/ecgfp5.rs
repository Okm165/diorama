//! Schnorr signatures over ECgFp5, as Lighter mainnet's API keys sign: the
//! curve over GF(p⁵) (`p` Goldilocks, `x⁵ = 3`), its short Weierstrass form,
//! a public key as the 40-byte encoding `w` of a point, and a signature as
//! two scalars `s ‖ e` (40 bytes each, little-endian) with
//! `e = H(encode(s·G + e·pk) ‖ h)`, `H` the five-element Poseidon2 hash and
//! `h` the signed 40-byte hash. Written from poseidon_crypto v0.0.15
//! (`curve/ecgfp5`, `signature/schnorr`, `field/goldilocks_quintic_extension`:
//! <https://github.com/elliottech/poseidon_crypto/tree/v0.0.15>) and held to
//! lighter-go's own outputs (`crates/lighter/fixtures/lighter-go-schnorr.json`).
//!
//! Verification follows the reference step for step (the window of four
//! bits, the addition and doubling formulas, the canonical square root's
//! sign, the scalar reduction mod the group order), so a result equal there
//! is equal here. Where the reference would panic (a division by zero no
//! valid point reaches), this answers "not valid".
use crate::poseidon::{add, hash_to_quintic, mul, P};
use alloy_primitives::ruint::Uint;

/// A scalar: an integer below the group order.
type Scalar = Uint<320, 5>;

/// The group order (prime: no cofactor).
const ORDER: Scalar = Uint::from_limbs([
    0xE80F_D996_948B_FFE1,
    0xE888_5C39_D724_A09C,
    0x7FFF_FFE6_CFB8_0639,
    0x7FFF_FFF1_0000_0016,
    0x7FFF_FFFD_8000_0007,
]);

// ---- the base field --------------------------------------------------------

fn neg(a: u64) -> u64 {
    if a == 0 {
        0
    } else {
        P - a
    }
}

fn sub(a: u64, b: u64) -> u64 {
    add(a, neg(b))
}

fn pow(mut base: u64, mut exp: u64) -> u64 {
    let mut acc = 1;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mul(acc, base);
        }
        base = mul(base, base);
        exp >>= 1;
    }
    acc
}

fn square_n(mut x: u64, n: u32) -> u64 {
    for _ in 0..n {
        x = mul(x, x);
    }
    x
}

fn inverse_or_zero(a: u64) -> u64 {
    if a == 0 {
        0
    } else {
        pow(a, P - 2)
    }
}

/// A square root (Tonelli–Shanks; `p − 1 = 2³² · (2³² − 1)`, 7 a
/// non-residue), when there is one. Which root does not matter: the
/// extension's canonical root fixes the sign.
fn sqrt(a: u64) -> Option<u64> {
    if a == 0 {
        return Some(0);
    }
    if pow(a, (P - 1) / 2) != 1 {
        return None;
    }
    let q = (P - 1) >> 32;
    let (mut m, mut c, mut t, mut r) = (32u32, pow(7, q), pow(a, q), pow(a, q.div_ceil(2)));
    while t != 1 {
        let mut i = 0;
        let mut t2 = t;
        while t2 != 1 {
            t2 = mul(t2, t2);
            i += 1;
        }
        let b = square_n(c, m - i - 1);
        m = i;
        c = mul(b, b);
        t = mul(t, c);
        r = mul(r, b);
    }
    Some(r)
}

// ---- GF(p⁵) ------------------------------------------------------------------

/// An element of GF(p⁵) = GF(p)[x] / (x⁵ − 3), canonical limbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fp5([u64; 5]);

/// `x⁵ = W`.
const W: u64 = 3;
/// A fifth root of unity: the Frobenius map's twist.
const DTH_ROOT: u64 = 1_041_288_259_238_279_555;

impl Fp5 {
    const ZERO: Fp5 = Fp5([0; 5]);

    fn of(a: u64) -> Self {
        Fp5([a % P, 0, 0, 0, 0])
    }

    fn from_le_bytes(bytes: &[u8; 40]) -> Self {
        Fp5(std::array::from_fn(|i| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
            u64::from_le_bytes(word) % P
        }))
    }

    fn is_zero(self) -> bool {
        self.0 == [0; 5]
    }

    fn add(self, o: Self) -> Self {
        Fp5(std::array::from_fn(|i| add(self.0[i], o.0[i])))
    }

    fn sub(self, o: Self) -> Self {
        Fp5(std::array::from_fn(|i| sub(self.0[i], o.0[i])))
    }

    fn neg(self) -> Self {
        Fp5(self.0.map(neg))
    }

    fn scale(self, k: u64) -> Self {
        Fp5(self.0.map(|a| mul(a, k)))
    }

    fn mul(self, o: Self) -> Self {
        let (a, b) = (self.0, o.0);
        let sum = |terms: &[(usize, usize)]| terms.iter().fold(0, |acc, (i, j)| add(acc, mul(a[*i], b[*j])));
        Fp5([
            add(sum(&[(0, 0)]), mul(W, sum(&[(1, 4), (2, 3), (3, 2), (4, 1)]))),
            add(sum(&[(0, 1), (1, 0)]), mul(W, sum(&[(2, 4), (3, 3), (4, 2)]))),
            add(sum(&[(0, 2), (1, 1), (2, 0)]), mul(W, sum(&[(3, 4), (4, 3)]))),
            add(sum(&[(0, 3), (1, 2), (2, 1), (3, 0)]), mul(W, sum(&[(4, 4)]))),
            sum(&[(0, 4), (1, 3), (2, 2), (3, 1), (4, 0)]),
        ])
    }

    fn square(self) -> Self {
        self.mul(self)
    }

    fn square_n(self, n: u32) -> Self {
        (0..n).fold(self, |x, _| x.square())
    }

    /// The Frobenius map applied `count` times.
    fn frobenius(self, count: u32) -> Self {
        let z = pow(DTH_ROOT, u64::from(count % 5));
        let mut power = 1;
        Fp5(std::array::from_fn(|i| {
            let limb = mul(self.0[i], power);
            power = mul(power, z);
            limb
        }))
    }

    /// The first limb of `self · f` for the norm's `f`: the norm to GF(p).
    fn norm_with(self, f: Self) -> u64 {
        let (a, f) = (self.0, f.0);
        let twisted = [(1, 4), (2, 3), (3, 2), (4, 1)].iter().fold(0, |acc, (i, j)| add(acc, mul(a[*i], f[*j])));
        add(mul(a[0], f[0]), mul(W, twisted))
    }

    fn inverse_or_zero(self) -> Self {
        if self.is_zero() {
            return Self::ZERO;
        }
        let d = self.frobenius(1);
        let e = d.mul(d.frobenius(1));
        let f = e.mul(e.frobenius(2));
        f.scale(inverse_or_zero(self.norm_with(f)))
    }

    /// `self / o`; `None` for a zero divisor (where the reference panics).
    fn div(self, o: Self) -> Option<Self> {
        (!o.is_zero()).then(|| self.mul(o.inverse_or_zero()))
    }

    /// Legendre symbol: 1, `p − 1` or 0.
    fn legendre(self) -> u64 {
        let frob1 = self.frobenius(1);
        let frob2 = frob1.frobenius(1);
        let f12 = frob1.mul(frob2);
        let xr = self.mul(f12).mul(f12.frobenius(2)).0[0];
        let xr31 = square_n(xr, 31);
        mul(square_n(xr31, 32), inverse_or_zero(xr31))
    }

    fn sqrt(self) -> Option<Self> {
        let v = self.square_n(31);
        let d = self.mul(v.square_n(32)).mul(v.inverse_or_zero());
        let e = d.mul(d.frobenius(2)).frobenius(1);
        let s = sqrt(self.norm_with(e.square()))?;
        Some(e.inverse_or_zero().scale(s))
    }

    /// The reference's sign: "negative" when the first limb is even (the
    /// loop sets the sign at the first limb and never clears it).
    fn sgn0(self) -> bool {
        let (mut sign, mut zero) = (false, true);
        for limb in self.0 {
            sign = sign || (zero && limb & 1 == 0);
            zero = zero && limb == 0;
        }
        sign
    }

    fn canonical_sqrt(self) -> Option<Self> {
        let root = self.sqrt()?;
        Some(if root.sgn0() { root.neg() } else { root })
    }
}

// ---- the curve, short Weierstrass form ---------------------------------------------

/// A point `(x, y)`, or the neutral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Point {
    x: Fp5,
    y: Fp5,
    inf: bool,
}

/// The curve's `a` (the double-odd form's; `A_ECgFp5Point`).
const A: Fp5 = Fp5([2, 0, 0, 0, 0]);
/// `4·b`, `b = 263·x`.
const B_MUL4: Fp5 = Fp5([0, 4 * 263, 0, 0, 0]);
/// The Weierstrass form's `a`.
const A_WEIERSTRASS: Fp5 = Fp5([6_148_914_689_804_861_439, 263, 0, 0, 0]);

const NEUTRAL: Point = Point {
    x: Fp5::ZERO,
    y: Fp5::ZERO,
    inf: true,
};

const GENERATOR: Point = Point {
    x: Fp5([
        11_712_523_173_042_564_207,
        14_090_224_426_659_529_053,
        13_197_813_503_519_687_414,
        16_280_770_174_934_269_299,
        15_998_333_998_318_935_536,
    ]),
    y: Fp5([
        14_639_054_205_878_357_578,
        17_426_078_571_020_221_072,
        2_548_978_194_165_003_307,
        8_663_895_577_921_260_088,
        9_793_640_284_382_595_140,
    ]),
    inf: false,
};

/// `a / 3`.
fn a_third() -> Fp5 {
    A.scale(inverse_or_zero(3))
}

impl Point {
    /// The point's 40-byte encoding `w = y / (a/3 − x)` (the neutral's 0).
    fn encode(self) -> Option<Fp5> {
        self.y.div(a_third().sub(self.x))
    }

    /// The point `w` encodes (`None`: no point does).
    fn decode(w: Fp5) -> Option<Self> {
        let e = w.square().sub(A);
        let delta = e.square().sub(B_MUL4);
        let root = delta.canonical_sqrt();
        let r = root.unwrap_or(Fp5::ZERO);
        let half = |v: Fp5| v.div(Fp5::of(2));
        let (x1, x2) = (half(e.add(r))?, half(e.sub(r))?);
        let x = if x1.legendre() == 1 { x1 } else { x2 };
        let y = w.mul(x).neg();
        match root {
            Some(_) => Some(Point {
                x: x.add(a_third()),
                y,
                inf: false,
            }),
            None if w.is_zero() => Some(Point {
                x: Fp5::ZERO,
                y,
                inf: true,
            }),
            None => None,
        }
    }

    fn add(self, q: Self) -> Option<Self> {
        if self.inf {
            return Some(q);
        }
        if q.inf {
            return Some(self);
        }
        let (x1, y1, x2, y2) = (self.x, self.y, q.x, q.y);
        let x_same = x1 == x2;
        let y_diff = y1 != y2;
        let lambda = if x_same {
            x1.square().scale(3).add(A_WEIERSTRASS).div(y1.add(y1))?
        } else {
            y2.sub(y1).div(x2.sub(x1))?
        };
        let x3 = lambda.square().sub(x1).sub(x2);
        let y3 = lambda.mul(x1.sub(x3)).sub(y1);
        Some(Point {
            x: x3,
            y: y3,
            inf: x_same && y_diff,
        })
    }

    fn double(self) -> Option<Self> {
        if self.inf {
            return Some(self);
        }
        let lambda = self.x.square().scale(3).add(A_WEIERSTRASS).div(self.y.add(self.y))?;
        let x2 = lambda.square().sub(self.x.add(self.x));
        let y2 = lambda.mul(self.x.sub(x2)).sub(self.y);
        Some(Point { x: x2, y: y2, inf: false })
    }

    /// The multiples `0 … 15` of the point.
    fn window(self) -> Option<[Point; 16]> {
        let mut multiples = [NEUTRAL; 16];
        multiples[1] = self;
        multiples[2] = self.double()?;
        for i in 3..16 {
            multiples[i] = self.add(multiples[i - 1])?;
        }
        Some(multiples)
    }
}

/// The scalar's 80 four-bit limbs, least significant first.
fn nibbles(s: Scalar) -> [usize; 80] {
    let limbs = s.as_limbs();
    std::array::from_fn(|i| ((limbs[i / 16] >> ((i % 16) * 4)) & 0xF) as usize)
}

/// `sa·a + sb·b`, the reference's four-bit windowed walk.
fn mul_add2(a: Point, b: Point, sa: Scalar, sb: Scalar) -> Option<Point> {
    let (aw, bw) = (a.window()?, b.window()?);
    let (an, bn) = (nibbles(sa), nibbles(sb));
    let mut acc = aw[an[79]].add(bw[bn[79]])?;
    for i in (0..79).rev() {
        for _ in 0..4 {
            acc = acc.double()?;
        }
        acc = acc.add(aw[an[i]].add(bw[bn[i]])?)?;
    }
    Some(acc)
}

/// A value below `2³²⁰` reduced mod the group order.
fn reduce(mut v: Scalar) -> Scalar {
    while v >= ORDER {
        v -= ORDER;
    }
    v
}

fn scalar(bytes: &[u8]) -> Scalar {
    reduce(Scalar::from_le_slice(bytes))
}

/// A hash's five elements as a scalar (`FromGfp5`).
fn scalar_of_hash(hash: &[u8; 40]) -> Scalar {
    scalar(hash)
}

/// The public key of the secret scalar `secret` (tests and vectors only).
#[cfg(test)]
fn public_of(secret: &[u8; 40]) -> Option<[u8; 40]> {
    let point = mul_add2(GENERATOR, NEUTRAL, scalar(secret), Scalar::ZERO)?;
    Some(to_bytes(point.encode()?))
}

#[cfg(test)]
fn to_bytes(e: Fp5) -> [u8; 40] {
    let mut out = [0u8; 40];
    for (bytes, limb) in out.as_chunks_mut::<8>().0.iter_mut().zip(e.0) {
        bytes.copy_from_slice(&limb.to_le_bytes());
    }
    out
}

/// Whether `public` encodes a point of the curve.
#[must_use]
pub fn is_point(public: &[u8; 40]) -> bool {
    Point::decode(Fp5::from_le_bytes(public)).is_some()
}

/// Whether `signature` (`s ‖ e`, 80 bytes) is `public`'s Schnorr signature
/// of the 40-byte hash `hash` (`IsSchnorrSignatureValid`): `s·G + e·pk`
/// encoded, hashed with `hash`, gives `e` back.
#[must_use]
pub fn verify(public: &[u8; 40], hash: &[u8; 40], signature: &[u8; 80]) -> bool {
    let (s, e) = (scalar(&signature[..40]), scalar(&signature[40..]));
    let Some(pk) = Point::decode(Fp5::from_le_bytes(public)) else {
        return false;
    };
    let Some(r) = mul_add2(GENERATOR, pk, s, e).and_then(Point::encode) else {
        return false;
    };
    let message = Fp5::from_le_bytes(hash);
    let preimage: Vec<u64> = r.0.iter().chain(message.0.iter()).copied().collect();
    scalar_of_hash(&hash_to_quintic(&preimage)) == e
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_primitives::hex;

    /// The public key of the secret 7·(1 + 2⁸ + …) (another key than the
    /// vectors').
    pub(crate) fn public_of_seven() -> [u8; 40] {
        public_of(&[7; 40]).unwrap()
    }

    fn vectors() -> serde_json::Value {
        serde_json::from_str(include_str!("../fixtures/lighter-go-schnorr.json")).unwrap()
    }

    fn bytes<const N: usize>(text: &str) -> [u8; N] {
        hex::decode(text).unwrap().try_into().unwrap()
    }

    /// Multiples of the generator encode as lighter-go encodes them: 0, 1,
    /// 2, 3, 255, a large scalar and the order less one.
    #[test]
    fn multiples_of_the_generator_encode_as_lighter_gos() {
        for multiple in vectors()["multiples"].as_array().unwrap() {
            let encoded = public_of(&bytes(multiple["scalar"].as_str().unwrap())).expect("a point");
            assert_eq!(hex::encode(encoded), multiple["encoded"].as_str().unwrap(), "{multiple}");
        }
    }

    /// lighter-go's signatures verify against its key; a flipped bit of the
    /// hash, of `s` or of `e`, or another key, does not.
    #[test]
    fn lighter_gos_signatures_verify_and_tampered_ones_do_not() {
        let vectors = vectors();
        let public: [u8; 40] = bytes(vectors["api_public"].as_str().unwrap());
        for case in vectors["signatures"].as_array().unwrap() {
            let hash: [u8; 40] = bytes(case["hash"].as_str().unwrap());
            let sig: [u8; 80] = bytes(case["sig"].as_str().unwrap());
            assert!(verify(&public, &hash, &sig), "{case}");
            let mut other = hash;
            other[0] ^= 1;
            assert!(!verify(&public, &other, &sig));
            for at in [3, 43] {
                let mut flipped = sig;
                flipped[at] ^= 1;
                assert!(!verify(&public, &hash, &flipped), "byte {at}");
            }
            let stranger = public_of(&[7; 40]).unwrap();
            assert!(!verify(&stranger, &hash, &sig));
        }
    }

    /// Square roots in GF(p): every square has one, a non-residue none.
    #[test]
    fn the_base_fields_square_root() {
        for a in [1u64, 4, 9, 123_456_789, P - 1, 7 * 7 * 13] {
            let square = mul(a, a);
            let root = sqrt(square).expect("a square has a root");
            assert_eq!(mul(root, root), square);
        }
        assert!(sqrt(7).is_none(), "7 generates the group: no root");
    }
}
