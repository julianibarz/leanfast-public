//! Closure keys: a hash of a declaration's own content in which every constant it mentions
//! stands for that constant's content too. Library constants are named, since the library's
//! identity fixes them; constants of the scope are written as their own keys.

use crate::read::{Overlay, Skip};
use nano_lean::term::FxHashMap;
use nano_lean::term::decl::{Declar, Hint, Info};
use nano_lean::term::expr::Expr;
use nano_lean::term::level::Level;
use nano_lean::term::name::Name;
use nano_lean::term::ptr::{ExprPtr, LevelPtr, NamePtr};
use rustc_hash::FxHashSet;

pub type Key = [u8; 32];

/// Covers the encoding below and the checker the verdicts come from.
const DOMAIN: &[u8] = b"lf-kernel key 1; nano-lean a9f57bb";

const C_BASE: u8 = 0;
const C_SCOPE: u8 = 1;
const C_GROUP: u8 = 2;

/// How a writer sees the constants a declaration mentions.
pub(crate) struct View<'o> {
    /// Declarations below this index are the library's.
    pub offset: u32,
    /// Keys of the scope's declarations, from `offset` on.
    pub keys: &'o [Key],
    pub unavailable: Option<&'o FxHashSet<NamePtr<'static>>>,
    /// From a scope's private copy of a name node back to the interned node.
    pub interned: Option<&'o FxHashMap<NamePtr<'static>, NamePtr<'static>>>,
    /// Write every constant as its name: the result describes the declaration alone.
    pub names_only: bool,
}

impl<'o> View<'o> {
    pub fn of(ov: &'o Overlay) -> Self {
        View {
            offset: ov.offset(),
            keys: &ov.keys,
            unavailable: Some(&ov.unavailable),
            interned: Some(&ov.interned),
            names_only: false,
        }
    }

    pub fn structure(ov: Option<&'o Overlay>) -> Self {
        View {
            offset: u32::MAX,
            keys: &[],
            unavailable: None,
            interned: ov.map(|o| &o.interned),
            names_only: true,
        }
    }
}

/// Writes declarations as a byte stream that depends on structure only: nodes are numbered in
/// the order a fixed traversal first meets them, and a node met again is written as its number.
pub(crate) struct Writer<'o> {
    view: View<'o>,
    buf: Vec<u8>,
    names: FxHashMap<NamePtr<'static>, u32>,
    levels: FxHashMap<LevelPtr<'static>, u32>,
    exprs: FxHashMap<ExprPtr<'static>, u32>,
    /// Declarations from this index on are being written together and name each other.
    group: u32,
    problem: Option<Skip>,
}

impl<'o> Writer<'o> {
    pub fn new(view: View<'o>, group: u32) -> Self {
        Writer {
            view,
            buf: Vec::new(),
            names: FxHashMap::default(),
            levels: FxHashMap::default(),
            exprs: FxHashMap::default(),
            group,
            problem: None,
        }
    }

    fn uint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.uint(b.len() as u64);
        self.buf.extend_from_slice(b);
    }

    fn name(&mut self, n: NamePtr<'static>) -> u32 {
        // Collected root-last so that a long name does not recurse.
        let mut chain = Vec::new();
        let mut cur = self
            .view
            .interned
            .and_then(|m| m.get(&n).copied())
            .unwrap_or(n);
        let mut at = loop {
            if cur.is_anon() {
                break 0;
            }
            if let Some(&i) = self.names.get(&cur) {
                break i;
            }
            chain.push(cur);
            cur = match cur.kind {
                Name::Str(p, ..) | Name::Num(p, ..) => p,
                Name::Anon => unreachable!("anonymous names end the walk"),
            };
        };
        for c in chain.into_iter().rev() {
            match c.kind {
                Name::Str(_, s, _) => {
                    self.buf.push(b's');
                    self.uint(u64::from(at));
                    self.bytes(s.s.as_bytes());
                }
                Name::Num(_, k, _) => {
                    self.buf.push(b'n');
                    self.uint(u64::from(at));
                    self.uint(k);
                }
                Name::Anon => {}
            }
            at = self.names.len() as u32 + 1;
            self.names.insert(c, at);
        }
        at
    }

    /// A constant, by what fixes its content.
    fn constant(&mut self, n: NamePtr<'static>) {
        match n.decl_idx() {
            _ if self.view.names_only => {
                let k = self.name(n);
                self.buf.push(C_BASE);
                self.uint(u64::from(k));
            }
            Some(i) if i < self.view.offset => {
                let k = self.name(n);
                self.buf.push(C_BASE);
                self.uint(u64::from(k));
            }
            Some(i) if i >= self.group => {
                let k = self.name(n);
                self.buf.push(C_GROUP);
                self.uint(u64::from(k));
            }
            Some(i) => {
                self.buf.push(C_SCOPE);
                let key = self.view.keys[(i - self.view.offset) as usize];
                self.buf.extend_from_slice(&key);
            }
            None => {
                if self.problem.is_none() {
                    let gone = self.view.unavailable.is_some_and(|u| u.contains(&n));
                    self.problem = Some(if gone {
                        Skip::Unsupported(format!("depends on {n}, which this kernel did not take"))
                    } else {
                        Skip::Reject(format!("unknown constant {n}"))
                    });
                }
            }
        }
    }

    fn level(&mut self, root: LevelPtr<'static>) -> u32 {
        let mut work = vec![(root, false)];
        while let Some((l, ready)) = work.pop() {
            if self.levels.contains_key(&l) {
                continue;
            }
            match *l {
                Level::Zero => self.buf.push(b'0'),
                Level::Param(n, _) => {
                    let k = self.name(n);
                    self.buf.push(b'p');
                    self.uint(u64::from(k));
                }
                Level::Succ(a, _) => {
                    if !ready {
                        work.extend([(l, true), (a, false)]);
                        continue;
                    }
                    self.buf.push(b'+');
                    self.uint(u64::from(self.levels[&a]));
                }
                Level::Max(a, b, _) | Level::IMax(a, b, _) => {
                    if !ready {
                        work.extend([(l, true), (b, false), (a, false)]);
                        continue;
                    }
                    self.buf
                        .push(if matches!(*l, Level::Max(..)) { b'm' } else { b'i' });
                    self.uint(u64::from(self.levels[&a]));
                    self.uint(u64::from(self.levels[&b]));
                }
            }
            let i = self.levels.len() as u32;
            self.levels.insert(l, i);
        }
        self.levels[&root]
    }

    fn expr(&mut self, root: ExprPtr<'static>) -> u32 {
        let mut work = vec![(root, false)];
        while let Some((e, ready)) = work.pop() {
            if self.exprs.contains_key(&e) {
                continue;
            }
            let at = |w: &Self, x: &ExprPtr<'static>| u64::from(w.exprs[x]);
            match *e {
                Expr::Var { idx, .. } => {
                    self.buf.push(b'V');
                    self.uint(u64::from(idx));
                }
                Expr::Sort { level, .. } => {
                    let l = self.level(level);
                    self.buf.push(b'S');
                    self.uint(u64::from(l));
                }
                Expr::Const { name, levels, .. } => {
                    let ls: Vec<u32> = levels.iter().map(|&l| self.level(l)).collect();
                    self.buf.push(b'C');
                    self.constant(name);
                    self.uint(ls.len() as u64);
                    for l in ls {
                        self.uint(u64::from(l));
                    }
                }
                Expr::App { fun, arg, .. } => {
                    if !ready {
                        work.extend([(e, true), (arg, false), (fun, false)]);
                        continue;
                    }
                    self.buf.push(b'A');
                    let (f, a) = (at(self, &fun), at(self, &arg));
                    self.uint(f);
                    self.uint(a);
                }
                Expr::Lam { ty, body, .. } | Expr::Pi { ty, body, .. } => {
                    if !ready {
                        work.extend([(e, true), (body, false), (ty, false)]);
                        continue;
                    }
                    self.buf
                        .push(if matches!(*e, Expr::Lam { .. }) { b'L' } else { b'P' });
                    let (t, b) = (at(self, &ty), at(self, &body));
                    self.uint(t);
                    self.uint(b);
                }
                Expr::Let { data, .. } => {
                    if !ready {
                        work.extend([
                            (e, true),
                            (data.body, false),
                            (data.val, false),
                            (data.ty, false),
                        ]);
                        continue;
                    }
                    self.buf.push(b'Z');
                    let (t, v, b) = (at(self, &data.ty), at(self, &data.val), at(self, &data.body));
                    self.uint(t);
                    self.uint(v);
                    self.uint(b);
                }
                Expr::Proj { name, idx, e: x, .. } => {
                    if !ready {
                        work.extend([(e, true), (x, false)]);
                        continue;
                    }
                    self.buf.push(b'J');
                    self.constant(name);
                    self.uint(u64::from(idx));
                    let x = at(self, &x);
                    self.uint(x);
                }
                Expr::NatLit { n, .. } => {
                    self.buf.push(b'N');
                    let b = n.to_bytes_le();
                    self.bytes(&b);
                }
                Expr::StrLit { s, .. } => {
                    self.buf.push(b'T');
                    self.bytes(s.s.as_bytes());
                }
                Expr::Local { .. } => unreachable!("declarations hold no locals"),
            }
            let i = self.exprs.len() as u32;
            self.exprs.insert(e, i);
        }
        self.exprs[&root]
    }

    fn info(&mut self, kind: u8, i: &Info<'static>) {
        let n = self.name(i.name);
        let ps: Vec<u32> = i.uparams.iter().map(|&l| self.level(l)).collect();
        let t = self.expr(i.ty);
        self.buf.push(kind);
        self.uint(u64::from(n));
        self.uint(ps.len() as u64);
        for p in ps {
            self.uint(u64::from(p));
        }
        self.uint(u64::from(t));
    }

    fn names(&mut self, ns: &[NamePtr<'static>]) {
        let ks: Vec<u32> = ns.iter().map(|&n| self.name(n)).collect();
        self.uint(ks.len() as u64);
        for k in ks {
            self.uint(u64::from(k));
        }
    }

    pub fn declaration(&mut self, d: &Declar<'static>) {
        match d {
            Declar::Axiom(i) => self.info(b'a', i),
            Declar::Quot(i) => self.info(b'q', i),
            Declar::Thm(i, v) => {
                self.info(b't', i);
                let v = self.expr(*v);
                self.uint(u64::from(v));
            }
            Declar::Opaque(i, v) => {
                self.info(b'o', i);
                let v = self.expr(*v);
                self.uint(u64::from(v));
            }
            Declar::Def(i, v, h) => {
                self.info(b'd', i);
                let v = self.expr(*v);
                self.uint(u64::from(v));
                match h {
                    Hint::Opaque => self.buf.push(0),
                    Hint::Abbrev => self.buf.push(1),
                    Hint::Regular(n) => {
                        self.buf.push(2);
                        self.uint(u64::from(*n));
                    }
                }
            }
            Declar::Ind(t) => {
                self.info(b'I', &t.info);
                self.buf.extend_from_slice(&[
                    u8::from(t.is_rec),
                    t.is_reflexive.map_or(2, u8::from),
                    t.flags.map_or(0xff, |f| f.bits()),
                ]);
                self.uint(t.num_nested as u64);
                self.uint(u64::from(t.num_params));
                self.uint(u64::from(t.num_indices));
                self.names(t.all);
                self.names(t.ctors);
            }
            Declar::Ctor(c) => {
                self.info(b'K', &c.info);
                let n = self.name(c.induct);
                self.uint(u64::from(n));
                self.uint(u64::from(c.cidx));
                self.uint(u64::from(c.num_params));
                self.uint(u64::from(c.num_fields));
            }
            Declar::Rec(r) => {
                self.info(b'R', &r.info);
                self.names(r.all);
                self.uint(u64::from(r.num_params));
                self.uint(u64::from(r.num_indices));
                self.uint(u64::from(r.num_motives));
                self.uint(u64::from(r.num_minors));
                self.uint(r.rules.len() as u64);
                for rule in r.rules {
                    let (c, x) = (self.name(rule.ctor), self.expr(rule.rhs));
                    self.uint(u64::from(c));
                    self.uint(u64::from(rule.nfields));
                    self.uint(u64::from(x));
                }
                self.buf.push(u8::from(r.is_k));
            }
        }
    }

    /// The key of what was written, or why it has none.
    pub fn finish(self, identity: &Key) -> Result<Key, Skip> {
        if let Some(p) = self.problem {
            return Err(p);
        }
        let mut h = blake3::Hasher::new();
        h.update(DOMAIN);
        h.update(identity);
        h.update(&self.buf);
        Ok(*h.finalize().as_bytes())
    }
}

/// The key of one member of a group that was written together.
pub(crate) fn member(group: &Key, name: &str) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"lf-kernel member 1");
    h.update(group);
    h.update(name.as_bytes());
    *h.finalize().as_bytes()
}
