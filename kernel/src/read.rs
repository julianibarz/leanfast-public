//! Copies Lean `Declaration` and `ConstantInfo` objects into a store layered over the library.

use crate::lean::{Malformed, Obj, tag};
use nano_lean::term::FxHashMap;
use nano_lean::term::arena::Arena;
use nano_lean::term::decl::{Constructor, Declar, Hint, Inductive, Info, RecRule, Recursor};
use nano_lean::term::expr::{Expr, LetData, Meta, NLB_MASK, mk};
use nano_lean::term::intern::Store;
use nano_lean::term::level::{IMAX_HASH, Level, MAX_HASH, PARAM_HASH, SUCC_HASH};
use nano_lean::term::name::{NUM_HASH, Name, NameNode, STR_HASH};
use nano_lean::term::ptr::{BigUintPtr, ExprPtr, LevelPtr, LevelsPtr, NamePtr, StringPtr};
use num_bigint::BigUint;
use rustc_hash::FxHashSet;

/// Same recipe as nano-lean's crate-private `hash64!`, which the node hashes must match.
macro_rules! hash64 {
    ($($x:expr),* $(,)?) => {{
        use std::hash::{Hash, Hasher};
        let mut h = nano_lean::term::MixHasher::default();
        $( ($x).hash(&mut h); )*
        h.finish()
    }};
}

/// nano-lean's importer limits, which the library was loaded under.
const BVAR_LIMIT: u64 = (NLB_MASK - 1) as u64;
/// 3400 limbs stay under the importer's 65,536 decimal digits.
const MAX_NAT_LIMBS: usize = 3400;
const MAX_NAME_DEPTH: usize = 256;
const MAX_LEVEL_DEPTH: u32 = 256;

pub(crate) enum Skip {
    /// Outside what this kernel takes; the stock kernel has to decide.
    Unsupported(String),
    /// Not the object the caller said it was.
    Malformed(&'static str),
    /// Wrong whatever the terms say, as the stock kernel's own pre-checks would find.
    Reject(String),
}

impl From<Malformed> for Skip {
    fn from(m: Malformed) -> Self {
        Skip::Malformed(m.0)
    }
}

fn unsupported<T>(s: &str) -> Result<T, Skip> {
    Err(Skip::Unsupported(s.to_owned()))
}

type R<T> = Result<T, Skip>;

/// A store whose declarations follow the library's. All `'static` lifetimes here are erased:
/// the nodes live in `arena` or in the library, which the owning scope borrows.
pub(crate) struct Overlay {
    // Dropped before `arena`, which it points into.
    pub store: Store<'static>,
    pub arena: Box<Arena>,
    pub base: &'static Store<'static>,
    /// Constants declared here whose interned name node belongs to the library. That node is
    /// shared with every other scope, so the declaration index sits on a private copy, which
    /// every reference to the constant uses.
    pub shadow: FxHashMap<NamePtr<'static>, NamePtr<'static>>,
    /// The inverse of `shadow`.
    pub interned: FxHashMap<NamePtr<'static>, NamePtr<'static>>,
    /// Constants this scope was shown and did not take.
    pub unavailable: FxHashSet<NamePtr<'static>>,
    /// Closure key of each declaration in `store.declars`.
    pub keys: Vec<[u8; 32]>,
}

impl Overlay {
    pub fn new(base: &'static Store<'static>) -> Self {
        let offset = u32::try_from(base.declars.len()).expect("declaration count fits u32");
        Overlay {
            store: Store {
                dag: Default::default(),
                anon: base.anon,
                zero: base.zero,
                declars: Vec::new(),
                own: 0,
                blocks: Default::default(),
                names: base.names,
                stats: Default::default(),
                deps: None,
                flagged: base.flagged,
                base: Some(base),
                offset,
            },
            arena: Box::default(),
            base,
            shadow: FxHashMap::default(),
            interned: FxHashMap::default(),
            unavailable: FxHashSet::default(),
            keys: Vec::new(),
        }
    }

    pub fn offset(&self) -> u32 {
        self.store.offset
    }

    /// The node that references to the constant named `canonical` use.
    pub fn target(&self, canonical: NamePtr<'static>) -> NamePtr<'static> {
        self.shadow.get(&canonical).copied().unwrap_or(canonical)
    }

    fn arena(&self) -> &'static Arena {
        // SAFETY: the arena is boxed and outlives every node handed out, see the type's note.
        unsafe { &*(&raw const *self.arena) }
    }

    pub fn push(&mut self, d: Declar<'static>) -> u32 {
        let idx = self.offset() + self.store.declars.len() as u32;
        self.store.declars.push(d);
        d.name().set_decl_idx(idx);
        idx
    }

    /// Takes back the declarations from `idx` on and marks their names as not held.
    pub fn retract(&mut self, idx: u32) {
        let keep = (idx - self.offset()) as usize;
        for d in self.store.declars.drain(keep..) {
            d.name().set_decl_idx(u32::MAX);
            self.unavailable.insert(d.name());
        }
        self.keys.truncate(keep);
    }
}

/// The library's node for a `Name`, if it has one. Interns nothing.
///
/// # Safety
/// `o` is a live Lean `Name`.
pub(crate) unsafe fn find(base: &Store<'static>, o: Obj) -> Option<NamePtr<'static>> {
    let mut chain = Vec::new();
    let mut cur = o;
    while !cur.is_scalar() && unsafe { cur.tag() } != 0 {
        if chain.len() >= MAX_NAME_DEPTH {
            return None;
        }
        chain.push(cur);
        cur = unsafe { cur.field(0).ok()? };
    }
    let mut at = base.anon;
    for c in chain.into_iter().rev() {
        let part = unsafe { c.field(1).ok()? };
        let kind = match unsafe { c.tag() } {
            1 => {
                let s = base.dag.find_str(unsafe { part.str().ok()? })?;
                Name::Str(at, s, hash64!(STR_HASH, at, s))
            }
            2 => {
                let n = part.small_nat()?;
                Name::Num(at, n, hash64!(NUM_HASH, at, n))
            }
            _ => return None,
        };
        at = base.dag.find_name(&kind)?;
    }
    Some(at)
}

/// Reads the objects of one batch. Lean shares subterms by pointer, so each object is
/// translated once; the maps are only valid while the batch's objects are alive.
pub(crate) struct Reader<'o> {
    pub ov: &'o mut Overlay,
    arena: &'static Arena,
    names: FxHashMap<usize, NamePtr<'static>>,
    levels: FxHashMap<usize, LevelPtr<'static>>,
    exprs: FxHashMap<usize, ExprPtr<'static>>,
}

impl<'o> Reader<'o> {
    pub fn new(ov: &'o mut Overlay) -> Self {
        let arena = ov.arena();
        Reader {
            ov,
            arena,
            names: FxHashMap::default(),
            levels: FxHashMap::default(),
            exprs: FxHashMap::default(),
        }
    }

    fn intern_name(&mut self, kind: Name<'static>) -> NamePtr<'static> {
        if let Some(p) = self.ov.base.dag.find_name(&kind) {
            return p;
        }
        self.ov.store.dag.intern_name(self.arena, kind)
    }

    fn string(&mut self, s: &str) -> StringPtr<'static> {
        if let Some(p) = self.ov.base.dag.find_str(s) {
            return p;
        }
        self.ov.store.dag.intern_str(self.arena, s)
    }

    fn intern_level(&mut self, l: Level<'static>) -> LevelPtr<'static> {
        if let Some(p) = self.ov.base.dag.find_level(&l) {
            return p;
        }
        self.ov.store.dag.intern_level(self.arena, l)
    }

    fn intern_levels(&mut self, ls: &[LevelPtr<'static>]) -> R<LevelsPtr<'static>> {
        if ls.len() > usize::from(u16::MAX) {
            return unsupported("too many universe levels");
        }
        if let Some(p) = self.ov.base.dag.find_levels(ls) {
            return Ok(p);
        }
        Ok(self.ov.store.dag.intern_levels(self.arena, ls))
    }

    fn intern_nat(&mut self, n: BigUint) -> BigUintPtr<'static> {
        if let Some(p) = self.ov.base.dag.find_nat(&n) {
            return p;
        }
        self.ov.store.dag.intern_nat(self.arena, n)
    }

    fn intern_expr(&mut self, (e, meta): (Expr<'static>, Meta)) -> ExprPtr<'static> {
        self.ov.store.dag.intern_expr(self.arena, e, meta)
    }

    /// The interned node for a `Name`: the library's if it has one.
    ///
    /// # Safety
    /// `o` is a live Lean `Name`.
    pub unsafe fn name(&mut self, o: Obj) -> R<NamePtr<'static>> {
        let mut chain = Vec::new();
        let mut cur = o;
        let mut at = loop {
            if cur.is_scalar() || unsafe { cur.tag() } == 0 {
                break self.ov.base.anon;
            }
            if let Some(&p) = self.names.get(&cur.addr()) {
                break p;
            }
            if chain.len() >= MAX_NAME_DEPTH {
                return unsupported("name with too many components");
            }
            chain.push(cur);
            cur = unsafe { cur.field(0)? };
        };
        for c in chain.into_iter().rev() {
            let part = unsafe { c.field(1)? };
            let kind = match unsafe { c.tag() } {
                1 => {
                    let s = self.string(unsafe { part.str()? });
                    Name::Str(at, s, hash64!(STR_HASH, at, s))
                }
                2 => {
                    let Some(n) = part.small_nat() else {
                        return unsupported("numeric name component too large");
                    };
                    Name::Num(at, n, hash64!(NUM_HASH, at, n))
                }
                _ => return Err(Skip::Malformed("unexpected name tag")),
            };
            at = self.intern_name(kind);
            self.names.insert(c.addr(), at);
        }
        Ok(at)
    }

    /// The node a reference to the constant named by `o` uses.
    unsafe fn constant(&mut self, o: Obj) -> R<NamePtr<'static>> {
        let n = unsafe { self.name(o)? };
        Ok(self.ov.target(n))
    }

    unsafe fn constants(&mut self, list: Obj) -> R<&'static [NamePtr<'static>]> {
        let mut ns = Vec::new();
        for o in unsafe { list.list()? } {
            ns.push(unsafe { self.constant(o)? });
        }
        Ok(self.arena.alloc_slice_copy(&ns))
    }

    unsafe fn level(&mut self, o: Obj, depth: u32) -> R<LevelPtr<'static>> {
        if o.is_scalar() {
            return if o.unbox() == 0 {
                Ok(self.ov.base.zero)
            } else {
                Err(Skip::Malformed("unexpected boxed level"))
            };
        }
        if let Some(&l) = self.levels.get(&o.addr()) {
            return Ok(l);
        }
        if depth > MAX_LEVEL_DEPTH {
            return unsupported("universe level nested too deeply");
        }
        let l = unsafe {
            match o.tag() {
                0 => return Ok(self.ov.base.zero),
                1 => {
                    let a = self.level(o.field(0)?, depth + 1)?;
                    Level::Succ(a, hash64!(SUCC_HASH, a))
                }
                t @ (2 | 3) => {
                    let a = self.level(o.field(0)?, depth + 1)?;
                    let b = self.level(o.field(1)?, depth + 1)?;
                    if t == 2 {
                        Level::Max(a, b, hash64!(MAX_HASH, a, b))
                    } else {
                        Level::IMax(a, b, hash64!(IMAX_HASH, a, b))
                    }
                }
                4 => {
                    let n = self.name(o.field(0)?)?;
                    Level::Param(n, hash64!(PARAM_HASH, n))
                }
                5 => return unsupported("universe metavariable"),
                _ => return Err(Skip::Malformed("unexpected level tag")),
            }
        };
        let p = self.intern_level(l);
        self.levels.insert(o.addr(), p);
        Ok(p)
    }

    /// Reads on a worklist: proof terms nest far deeper than the caller's stack allows.
    ///
    /// # Safety
    /// `root` is a live Lean `Expr`.
    pub unsafe fn expr(&mut self, root: Obj) -> R<ExprPtr<'static>> {
        let mut work = vec![(root, false)];
        while let Some((o, ready)) = work.pop() {
            if o.is_scalar() {
                return Err(Skip::Malformed("expected an expression"));
            }
            if self.exprs.contains_key(&o.addr()) {
                continue;
            }
            let t = unsafe { o.tag() };
            let f = |i| unsafe { o.field(i) };
            if !ready {
                let subs: &[usize] = match t {
                    5 => &[0, 1],
                    6 | 7 => &[1, 2],
                    8 => &[1, 2, 3],
                    10 => &[1],
                    11 => &[2],
                    _ => &[],
                };
                if !subs.is_empty() {
                    work.push((o, true));
                    for &i in subs.iter().rev() {
                        work.push((f(i)?, false));
                    }
                    continue;
                }
            }
            let node = match t {
                0 => match f(0)?.small_nat() {
                    Some(v) if v < BVAR_LIMIT => mk::var(v as u16),
                    _ => return unsupported("bound variable index too large"),
                },
                1 | 2 => return unsupported("free or meta variable in a declaration"),
                3 => {
                    let l = unsafe { self.level(f(0)?, 0)? };
                    mk::sort(l)
                }
                4 => {
                    let n = unsafe { self.constant(f(0)?)? };
                    let mut us = Vec::new();
                    for u in unsafe { f(1)?.list()? } {
                        us.push(unsafe { self.level(u, 0)? });
                    }
                    mk::konst(n, self.intern_levels(&us)?)
                }
                5 => mk::app(self.done(f(0)?)?, self.done(f(1)?)?),
                6 => mk::lam(self.done(f(1)?)?, self.done(f(2)?)?),
                7 => mk::pi(self.done(f(1)?)?, self.done(f(2)?)?),
                8 => {
                    // The library's lets carry `nondep: false` (olean-export follows
                    // lean4export), and the flag is part of a node's identity.
                    let d = LetData {
                        ty: self.done(f(1)?)?,
                        val: self.done(f(2)?)?,
                        body: self.done(f(3)?)?,
                        nondep: false,
                    };
                    let (hash, sup, meta) = mk::let_(d);
                    let probe = Expr::Let {
                        data: &d,
                        hash,
                        sup,
                    };
                    let p = match self.ov.store.dag.find_expr(&probe) {
                        Some(p) => p,
                        None => {
                            let data = self.arena.alloc(d);
                            self.ov
                                .store
                                .dag
                                .add_expr(self.arena, Expr::Let { data, hash, sup }, meta)
                        }
                    };
                    self.exprs.insert(o.addr(), p);
                    continue;
                }
                9 => {
                    let lit = f(0)?;
                    let val = unsafe { lit.field(0)? };
                    match unsafe { lit.ctor()? } {
                        0 => match unsafe { val.nat(MAX_NAT_LIMBS)? } {
                            Some(n) => mk::nat(self.intern_nat(n)),
                            None => return unsupported("natural literal too long"),
                        },
                        1 => mk::str(self.string(unsafe { val.str()? })),
                        _ => return Err(Skip::Malformed("unexpected literal tag")),
                    }
                }
                10 => {
                    let p = self.done(f(1)?)?;
                    self.exprs.insert(o.addr(), p);
                    continue;
                }
                11 => {
                    let n = unsafe { self.constant(f(0)?)? };
                    let Some(idx) = f(1)?.small_nat().and_then(|i| u16::try_from(i).ok()) else {
                        return unsupported("projection index too large");
                    };
                    mk::proj(n, idx, self.done(f(2)?)?)
                }
                _ => return Err(Skip::Malformed("unexpected expression tag")),
            };
            let p = self.intern_expr(node);
            self.exprs.insert(o.addr(), p);
        }
        self.done(root)
    }

    fn done(&self, o: Obj) -> R<ExprPtr<'static>> {
        self.exprs
            .get(&o.addr())
            .copied()
            .ok_or(Skip::Malformed("subterm read out of order"))
    }

    unsafe fn closed(&mut self, o: Obj) -> R<ExprPtr<'static>> {
        let e = unsafe { self.expr(o)? };
        if !e.closed() {
            return Err(Skip::Reject("loose bound variable".to_owned()));
        }
        Ok(e)
    }

    /// The name object of the constant a `Declaration` (tags 0 to 3) or `ConstantInfo` holds.
    ///
    /// # Safety
    /// `o` is a live Lean object of one of those types.
    pub unsafe fn declared_name(o: Obj) -> R<Obj> {
        if o.is_scalar() {
            return unsupported("declaration without a value");
        }
        unsafe { Ok(o.field(0)?.field(0)?.field(0)?) }
    }

    /// Gives the constant named by `o` a node that can carry a declaration index.
    ///
    /// # Safety
    /// `o` is a live Lean `Name`.
    pub unsafe fn reserve(&mut self, o: Obj) -> R<NamePtr<'static>> {
        let canonical = unsafe { self.name(o)? };
        if canonical == self.ov.base.anon {
            return Err(Skip::Malformed("declaration without a name"));
        }
        let target = self.ov.target(canonical);
        if target.decl_idx().is_some() {
            return Err(Skip::Reject(format!("{target} has already been declared")));
        }
        if target == canonical && self.ov.base.dag.find_name(&canonical.kind) == Some(canonical) {
            let copy = NamePtr::new(self.arena.alloc(NameNode::new(canonical.kind)));
            self.ov.shadow.insert(canonical, copy);
            self.ov.interned.insert(copy, canonical);
            return Ok(copy);
        }
        Ok(target)
    }

    unsafe fn info(&mut self, cv: Obj, name: NamePtr<'static>) -> R<Info<'static>> {
        let mut ls = Vec::new();
        for p in unsafe { cv.field(1)?.list()? } {
            let n = unsafe { self.name(p)? };
            ls.push(self.intern_level(Level::Param(n, hash64!(PARAM_HASH, n))));
        }
        let uparams = self.intern_levels(&ls)?;
        if !uparams.distinct_params() {
            return Err(Skip::Reject("duplicate universe parameter".to_owned()));
        }
        let ty = unsafe { self.closed(cv.field(2)?)? };
        Ok(Info { name, uparams, ty })
    }

    /// The four kinds both `Declaration` and `ConstantInfo` hold under the same tags.
    unsafe fn plain(&mut self, t: usize, val: Obj, name: NamePtr<'static>) -> R<Declar<'static>> {
        unsafe {
            let f = |i| val.field(i);
            match t {
                tag::AXIOM => {
                    if val.scalar_u8(0)? != 0 {
                        return unsupported("unsafe axiom");
                    }
                    Ok(Declar::Axiom(self.info(f(0)?, name)?))
                }
                tag::DEFN => {
                    match val.scalar_u8(0)? {
                        1 => {}
                        0 => return unsupported("unsafe definition"),
                        _ => return unsupported("partial definition"),
                    }
                    let h = f(2)?;
                    let hint = if !h.is_scalar() {
                        Hint::Regular(h.scalar_u32(0)?)
                    } else if h.unbox() == 0 {
                        Hint::Opaque
                    } else {
                        Hint::Abbrev
                    };
                    let info = self.info(f(0)?, name)?;
                    Ok(Declar::Def(info, self.closed(f(1)?)?, hint))
                }
                tag::THM => {
                    let info = self.info(f(0)?, name)?;
                    Ok(Declar::Thm(info, self.closed(f(1)?)?))
                }
                tag::OPAQUE => {
                    if val.scalar_u8(0)? != 0 {
                        return unsupported("unsafe opaque constant");
                    }
                    let info = self.info(f(0)?, name)?;
                    Ok(Declar::Opaque(info, self.closed(f(1)?)?))
                }
                _ => Err(Skip::Malformed("unexpected declaration tag")),
            }
        }
    }

    /// A `Lean.Declaration` to check.
    ///
    /// # Safety
    /// `o` is a live Lean `Declaration` whose name `name` was reserved for.
    pub unsafe fn declaration(&mut self, o: Obj, name: NamePtr<'static>) -> R<Declar<'static>> {
        match unsafe { o.ctor()? } {
            t @ (tag::AXIOM | tag::DEFN | tag::THM | tag::OPAQUE) => unsafe {
                self.plain(t, o.field(0)?, name)
            },
            tag::QUOT => unsupported("quotient declaration"),
            tag::DECL_MUTUAL => unsupported("mutual unsafe or partial definitions"),
            tag::DECL_INDUCT => unsupported(
                "inductive declaration: the stock kernel checks it and generates its constants",
            ),
            _ => Err(Skip::Malformed("unexpected declaration tag")),
        }
    }

    /// A `Lean.ConstantInfo` the stock kernel already holds.
    ///
    /// # Safety
    /// `o` is a live Lean `ConstantInfo` whose name `name` was reserved for.
    pub unsafe fn constant_info(&mut self, o: Obj, name: NamePtr<'static>) -> R<Declar<'static>> {
        unsafe {
            let t = o.ctor()?;
            if o.is_scalar() {
                return Err(Skip::Malformed("constant without a value"));
            }
            let val = o.field(0)?;
            let f = |i| val.field(i);
            let small = |o: Obj| match o.small_nat().and_then(|n| u16::try_from(n).ok()) {
                Some(n) => Ok(n),
                None => unsupported("count too large"),
            };
            match t {
                tag::AXIOM | tag::DEFN | tag::THM | tag::OPAQUE => self.plain(t, val, name),
                tag::QUOT => unsupported("quotient constant outside the library"),
                tag::INFO_INDUCT => {
                    if val.scalar_u8(1)? != 0 {
                        return unsupported("unsafe inductive type");
                    }
                    Ok(Declar::Ind(Inductive {
                        info: self.info(f(0)?, name)?,
                        is_rec: val.scalar_u8(0)? != 0,
                        num_nested: usize::from(small(f(5)?)?),
                        is_reflexive: Some(val.scalar_u8(2)? != 0),
                        num_params: small(f(1)?)?,
                        num_indices: small(f(2)?)?,
                        all: self.constants(f(3)?)?,
                        ctors: self.constants(f(4)?)?,
                        flags: None,
                    }))
                }
                tag::INFO_CTOR => {
                    if val.scalar_u8(0)? != 0 {
                        return unsupported("unsafe constructor");
                    }
                    Ok(Declar::Ctor(Constructor {
                        info: self.info(f(0)?, name)?,
                        induct: self.constant(f(1)?)?,
                        cidx: small(f(2)?)?,
                        num_params: small(f(3)?)?,
                        num_fields: small(f(4)?)?,
                    }))
                }
                tag::INFO_REC => {
                    if val.scalar_u8(1)? != 0 {
                        return unsupported("unsafe recursor");
                    }
                    let mut rules = Vec::new();
                    for r in f(6)?.list()? {
                        rules.push(RecRule {
                            ctor: self.constant(r.field(0)?)?,
                            nfields: small(r.field(1)?)?,
                            rhs: self.closed(r.field(2)?)?,
                        });
                    }
                    Ok(Declar::Rec(Recursor {
                        info: self.info(f(0)?, name)?,
                        all: self.constants(f(1)?)?,
                        num_params: small(f(2)?)?,
                        num_indices: small(f(3)?)?,
                        num_motives: small(f(4)?)?,
                        num_minors: small(f(5)?)?,
                        rules: self.arena.alloc_slice_copy(&rules),
                        is_k: val.scalar_u8(0)? != 0,
                    }))
                }
                _ => Err(Skip::Malformed("unexpected constant tag")),
            }
        }
    }
}
