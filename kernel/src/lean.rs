//! Read-only view of Lean runtime objects, following `src/include/lean/lean.h` of Lean 4.33
//! on a 64-bit little-endian target. Nothing here touches reference counts.

use num_bigint::BigUint;

const ARRAY: u8 = 246;
const STRING: u8 = 249;
const MPZ: u8 = 250;
/// Largest constructor tag (`LeanMaxCtorTag`).
const MAX_CTOR: u8 = 243;

/// A Lean value: a pointer to an object, or a scalar boxed in the pointer itself.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(transparent)]
pub struct Obj(pub *const u8);

// SAFETY: an `Obj` is only an address. Reading through it is `unsafe` and asks the caller for
// an object that stays alive and unmodified, which makes shared reads fine.
unsafe impl Send for Obj {}
unsafe impl Sync for Obj {}

#[derive(Debug)]
pub struct Malformed(pub &'static str);

pub type Res<T> = Result<T, Malformed>;

impl Obj {
    pub const fn boxed(n: usize) -> Self {
        Obj(((n << 1) | 1) as *const u8)
    }

    #[inline]
    pub fn is_scalar(self) -> bool {
        self.0 as usize & 1 == 1
    }

    #[inline]
    pub fn unbox(self) -> usize {
        self.0 as usize >> 1
    }

    #[inline]
    pub fn addr(self) -> usize {
        self.0 as usize
    }

    /// # Safety
    /// `self` points to a live Lean object.
    #[inline]
    pub unsafe fn tag(self) -> u8 {
        unsafe { *self.0.add(7) }
    }

    /// Constructor index of a value of an inductive type, whether boxed or allocated.
    ///
    /// # Safety
    /// `self` is a scalar or points to a live Lean object.
    #[inline]
    pub unsafe fn ctor(self) -> Res<usize> {
        if self.is_scalar() {
            return Ok(self.unbox());
        }
        let t = unsafe { self.tag() };
        if t > MAX_CTOR {
            return Err(Malformed("expected a constructor object"));
        }
        Ok(usize::from(t))
    }

    #[inline]
    unsafe fn num_objs(self) -> usize {
        usize::from(unsafe { *self.0.add(6) })
    }

    /// The `i`th object field of a constructor object.
    ///
    /// # Safety
    /// `self` points to a live constructor object.
    #[inline]
    pub unsafe fn field(self, i: usize) -> Res<Obj> {
        if self.is_scalar() || i >= unsafe { self.num_objs() } {
            return Err(Malformed("missing constructor field"));
        }
        Ok(Obj(unsafe {
            self.0.add(8 + 8 * i).cast::<*const u8>().read_unaligned()
        }))
    }

    /// Byte `k` of the scalar area that follows a constructor's object fields.
    ///
    /// # Safety
    /// `self` points to a live constructor object with at least `k + 1` scalar bytes.
    #[inline]
    pub unsafe fn scalar_u8(self, k: usize) -> Res<u8> {
        if self.is_scalar() {
            return Err(Malformed("expected a constructor object"));
        }
        Ok(unsafe { *self.0.add(8 + 8 * self.num_objs() + k) })
    }

    /// # Safety
    /// As [`Obj::scalar_u8`], for four bytes at `k`.
    #[inline]
    pub unsafe fn scalar_u32(self, k: usize) -> Res<u32> {
        if self.is_scalar() {
            return Err(Malformed("expected a constructor object"));
        }
        Ok(unsafe {
            self.0
                .add(8 + 8 * self.num_objs() + k)
                .cast::<u32>()
                .read_unaligned()
        })
    }

    /// # Safety
    /// `self` is a scalar or points to a live Lean object that outlives `'a`.
    pub unsafe fn str<'a>(self) -> Res<&'a str> {
        if self.is_scalar() || unsafe { self.tag() } != STRING {
            return Err(Malformed("expected a string"));
        }
        unsafe {
            // `m_size` counts the terminating NUL.
            let size = self.0.add(8).cast::<usize>().read_unaligned();
            let bytes = std::slice::from_raw_parts(self.0.add(32), size.saturating_sub(1));
            std::str::from_utf8(bytes).map_err(|_| Malformed("string is not UTF-8"))
        }
    }

    /// # Safety
    /// `self` is a scalar or points to a live Lean object that outlives `'a`.
    pub unsafe fn array<'a>(self) -> Res<&'a [Obj]> {
        if self.is_scalar() || unsafe { self.tag() } != ARRAY {
            return Err(Malformed("expected an array"));
        }
        unsafe {
            let size = self.0.add(8).cast::<usize>().read_unaligned();
            Ok(std::slice::from_raw_parts(self.0.add(24).cast::<Obj>(), size))
        }
    }

    /// The elements of a `List`.
    ///
    /// # Safety
    /// `self` is a live Lean `List`.
    pub unsafe fn list(mut self) -> Res<Vec<Obj>> {
        let mut out = Vec::new();
        while !self.is_scalar() {
            unsafe {
                out.push(self.field(0)?);
                self = self.field(1)?;
            }
        }
        Ok(out)
    }

    /// A `Nat` that fits a machine word.
    pub fn small_nat(self) -> Option<u64> {
        self.is_scalar().then(|| self.unbox() as u64)
    }

    /// A `Nat` of at most `max_limbs` 64-bit limbs, read from a GMP `mpz_t` when it is not a
    /// boxed scalar. `Ok(None)` is a number over the limit.
    ///
    /// # Safety
    /// `self` is a live Lean `Nat` of a runtime built with GMP.
    pub unsafe fn nat(self, max_limbs: usize) -> Res<Option<BigUint>> {
        if self.is_scalar() {
            return Ok(Some(BigUint::from(self.unbox() as u64)));
        }
        if unsafe { self.tag() } != MPZ {
            return Err(Malformed("expected a Nat"));
        }
        unsafe {
            // `lean_object` header, then `__mpz_struct { int alloc; int size; mp_limb_t *d; }`.
            let size = self.0.add(12).cast::<i32>().read_unaligned();
            if size < 0 {
                return Err(Malformed("negative Nat"));
            }
            let n = size as usize;
            if n > max_limbs {
                return Ok(None);
            }
            let d = self.0.add(16).cast::<*const u64>().read_unaligned();
            let limbs = std::slice::from_raw_parts(d, n);
            let digits: Vec<u32> = limbs
                .iter()
                .flat_map(|&l| [l as u32, (l >> 32) as u32])
                .collect();
            Ok(Some(BigUint::new(digits)))
        }
    }
}

/// `Lean.Name` as dotted text, for messages and tests. Not escaped.
///
/// # Safety
/// `o` is a live Lean `Name`.
pub unsafe fn name_string(mut o: Obj) -> Res<String> {
    let mut parts = Vec::new();
    unsafe {
        while !o.is_scalar() {
            match o.tag() {
                1 => parts.push(o.field(1)?.str()?.to_owned()),
                2 => match o.field(1)?.small_nat() {
                    Some(n) => parts.push(n.to_string()),
                    None => return Err(Malformed("name component is too large")),
                },
                _ => return Err(Malformed("unexpected name tag")),
            }
            o = o.field(0)?;
        }
    }
    parts.reverse();
    Ok(parts.join("."))
}

/// `ConstantInfo` and `Declaration` constructor tags.
pub mod tag {
    pub const AXIOM: usize = 0;
    pub const DEFN: usize = 1;
    pub const THM: usize = 2;
    pub const OPAQUE: usize = 3;
    pub const QUOT: usize = 4;
    pub const INFO_INDUCT: usize = 5;
    pub const INFO_CTOR: usize = 6;
    pub const INFO_REC: usize = 7;
    pub const DECL_MUTUAL: usize = 5;
    pub const DECL_INDUCT: usize = 6;
}

/// The names of the constants an `Expr` mentions, as `Name` objects, each object once.
///
/// # Safety
/// `root` is a live Lean `Expr`.
pub unsafe fn constants_in(
    root: Obj,
    seen: &mut rustc_hash::FxHashSet<usize>,
    out: &mut Vec<Obj>,
) -> Res<()> {
    let mut work = vec![root];
    while let Some(o) = work.pop() {
        if o.is_scalar() {
            return Err(Malformed("expected an expression"));
        }
        if !seen.insert(o.addr()) {
            continue;
        }
        unsafe {
            match o.tag() {
                4 | 11 => {
                    let n = o.field(0)?;
                    if seen.insert(n.addr()) {
                        out.push(n);
                    }
                    if o.tag() == 11 {
                        work.push(o.field(2)?);
                    }
                }
                5 => work.extend([o.field(0)?, o.field(1)?]),
                6 | 7 => work.extend([o.field(1)?, o.field(2)?]),
                8 => work.extend([o.field(1)?, o.field(2)?, o.field(3)?]),
                10 => work.push(o.field(1)?),
                _ => {}
            }
        }
    }
    Ok(())
}
