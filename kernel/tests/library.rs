//! Checks against a real Lean 4.33 library. `LF_KERNEL_TEST_LIB` names its `lib/lean`
//! directory. Declarations come from two places: the library's own `.olean` files mapped as
//! Lean objects, and objects built here byte by byte in the runtime's layout.

use lf_kernel::lean::tag;
use lf_kernel::olean::{Constant, Module};
use lf_kernel::{Item, Key, Library, Obj, Options, Outcome, Verdict};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

fn search() -> Vec<PathBuf> {
    let dir = std::env::var_os("LF_KERNEL_TEST_LIB")
        .expect("set LF_KERNEL_TEST_LIB to the lib/lean directory of a Lean 4.33 toolchain");
    vec![PathBuf::from(dir)]
}

/// One library per root set and one mapping per module for the whole test binary: a module
/// can only be mapped once at its address.
fn library(roots: &[&str]) -> &'static Library {
    static LIBS: OnceLock<Mutex<HashMap<String, &'static Library>>> = OnceLock::new();
    let mut libs = LIBS.get_or_init(Default::default).lock().unwrap();
    *libs.entry(roots.join(",")).or_insert_with(|| {
        Box::leak(Box::new(
            Library::load(&search(), roots, 2).expect("library loads"),
        ))
    })
}

fn module(name: &str) -> &'static Module {
    static MODS: OnceLock<Mutex<HashMap<String, &'static Module>>> = OnceLock::new();
    let mut mods = MODS.get_or_init(Default::default).lock().unwrap();
    *mods
        .entry(name.to_owned())
        .or_insert_with(|| Box::leak(Box::new(Module::open(&search(), name).expect("module maps"))))
}

/// The library a module was compiled against, and its constants as Lean would add them.
fn replay_input(name: &str) -> (&'static Library, Vec<Constant>, Vec<Item>) {
    let m = module(name);
    let imports = m.imports().unwrap();
    let roots: Vec<&str> = imports.iter().map(String::as_str).collect();
    let lib = library(&roots);
    assert!(!lib.modules().contains(&m.name));
    let consts: Vec<Constant> = m
        .in_dependency_order()
        .unwrap()
        .into_iter()
        .filter(|c| !c.unchecked && !unsafe { lib.declares_name(lf_kernel::olean::name_of(c.info)) })
        .collect();
    let items = consts.iter().map(item).collect();
    (lib, consts, items)
}

fn item(c: &Constant) -> Item {
    match c.kind {
        tag::AXIOM | tag::DEFN | tag::THM | tag::OPAQUE => Item::Check(c.info),
        _ => Item::Given(c.info),
    }
}

fn opts(threads: usize) -> Options<'static> {
    Options {
        threads,
        ..Options::default()
    }
}

/// Lean objects laid out by hand. Blocks are never freed before the heap is.
#[derive(Default)]
struct Heap {
    blocks: Vec<Box<[u64]>>,
}

impl Heap {
    fn block(&mut self, words: Vec<u64>) -> Obj {
        let b = words.into_boxed_slice();
        let p = b.as_ptr().cast::<u8>();
        self.blocks.push(b);
        Obj(p)
    }

    fn header(tag: u8, objs: usize, bytes: usize) -> u64 {
        (u64::from(tag) << 56) | ((objs as u64) << 48) | ((bytes as u64 & 0xffff) << 32) | 1
    }

    fn ctor(&mut self, tag: u8, fields: &[Obj], scalars: &[u8]) -> Obj {
        let mut tail = scalars.to_vec();
        tail.resize(scalars.len().next_multiple_of(8), 0);
        let mut w = vec![Self::header(tag, fields.len(), 8 + 8 * fields.len() + tail.len())];
        w.extend(fields.iter().map(|f| f.0 as u64));
        w.extend(tail.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())));
        self.block(w)
    }

    fn string(&mut self, s: &str) -> Obj {
        let mut data = s.as_bytes().to_vec();
        data.push(0);
        let size = data.len();
        data.resize(size.next_multiple_of(8), 0);
        let mut w = vec![
            Self::header(249, 0, 0),
            size as u64,
            size as u64,
            s.chars().count() as u64,
        ];
        w.extend(data.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())));
        self.block(w)
    }

    /// A `Nat` too big for a boxed scalar, as GMP holds it.
    fn big(&mut self, limbs: &[u64]) -> Obj {
        let d = self.block(limbs.to_vec());
        let n = limbs.len() as u64;
        self.block(vec![Self::header(250, 0, 24), n | (n << 32), d.0 as u64])
    }

    fn list(&mut self, items: &[Obj]) -> Obj {
        items
            .iter()
            .rev()
            .fold(Obj::boxed(0), |tail, &h| self.ctor(1, &[h, tail], &[]))
    }

    fn name(&mut self, dotted: &str) -> Obj {
        dotted.split('.').fold(Obj::boxed(0), |pre, part| match part.parse::<usize>() {
            Ok(n) => self.ctor(2, &[pre, Obj::boxed(n)], &[0; 8]),
            Err(_) => {
                let s = self.string(part);
                self.ctor(1, &[pre, s], &[0; 8])
            }
        })
    }

    fn succ(&mut self, l: Obj) -> Obj {
        self.ctor(1, &[l], &[0; 8])
    }

    fn param(&mut self, n: &str) -> Obj {
        let n = self.name(n);
        self.ctor(4, &[n], &[0; 8])
    }

    fn bvar(&mut self, i: usize) -> Obj {
        self.ctor(0, &[Obj::boxed(i)], &[0; 8])
    }

    fn fvar(&mut self) -> Obj {
        let n = self.name("_uniq.1");
        self.ctor(1, &[n], &[0; 8])
    }

    fn sort(&mut self, l: Obj) -> Obj {
        self.ctor(3, &[l], &[0; 8])
    }

    fn konst(&mut self, n: &str, levels: &[Obj]) -> Obj {
        let (n, ls) = (self.name(n), self.list(levels));
        self.ctor(4, &[n, ls], &[0; 8])
    }

    fn app(&mut self, f: Obj, args: &[Obj]) -> Obj {
        args.iter().fold(f, |f, &a| self.ctor(5, &[f, a], &[0; 8]))
    }

    fn lam(&mut self, ty: Obj, body: Obj) -> Obj {
        let n = self.name("x");
        self.ctor(6, &[n, ty, body], &[0; 9])
    }

    fn pi(&mut self, ty: Obj, body: Obj) -> Obj {
        let n = self.name("x");
        self.ctor(7, &[n, ty, body], &[0; 9])
    }

    fn nat(&mut self, n: Obj) -> Obj {
        let lit = self.ctor(0, &[n], &[]);
        self.ctor(9, &[lit], &[0; 8])
    }

    fn small(&mut self, n: usize) -> Obj {
        self.nat(Obj::boxed(n))
    }

    fn cv(&mut self, name: &str, params: &[&str], ty: Obj) -> Obj {
        let ps: Vec<Obj> = params.iter().map(|p| self.name(p)).collect();
        let (n, ps) = (self.name(name), self.list(&ps));
        self.ctor(0, &[n, ps, ty], &[])
    }

    fn all(&mut self, name: &str) -> Obj {
        let n = self.name(name);
        self.list(&[n])
    }

    fn thm(&mut self, name: &str, params: &[&str], ty: Obj, value: Obj) -> Item {
        let (cv, all) = (self.cv(name, params, ty), self.all(name));
        let val = self.ctor(0, &[cv, value, all], &[]);
        Item::Check(self.ctor(2, &[val], &[]))
    }

    /// `safety`: 0 unsafe, 1 safe, 2 partial.
    fn def(&mut self, name: &str, params: &[&str], ty: Obj, value: Obj, safety: u8) -> Item {
        let (cv, all) = (self.cv(name, params, ty), self.all(name));
        let hints = self.ctor(2, &[], &[1, 0, 0, 0]);
        let val = self.ctor(0, &[cv, value, hints, all], &[safety]);
        Item::Check(self.ctor(1, &[val], &[]))
    }

    /// `Nat` literal equation `@Eq Nat a b`.
    fn nat_eq(&mut self, a: Obj, b: Obj) -> Obj {
        let one = self.succ(Obj::boxed(0));
        let (eq, nat) = (self.konst("Eq", &[one]), self.konst("Nat", &[]));
        self.app(eq, &[nat, a, b])
    }

    /// `@Eq.refl Nat a`.
    fn nat_refl(&mut self, a: Obj) -> Obj {
        let one = self.succ(Obj::boxed(0));
        let (refl, nat) = (self.konst("Eq.refl", &[one]), self.konst("Nat", &[]));
        self.app(refl, &[nat, a])
    }
}

fn check(scope: &mut lf_kernel::Scope<'_>, items: &[Item]) -> Vec<Verdict> {
    // SAFETY: the items point into a `Heap` or a mapped module that the caller keeps alive.
    unsafe { scope.check(items, &opts(2)) }
        .into_iter()
        .map(|o| o.verdict)
        .collect()
}

fn one(scope: &mut lf_kernel::Scope<'_>, item: Item) -> Verdict {
    check(scope, &[item]).pop().unwrap()
}

fn rejected(v: &Verdict) -> bool {
    matches!(v, Verdict::Rejected(_))
}

fn gave_up(v: &Verdict) -> bool {
    matches!(v, Verdict::GaveUp(_))
}

fn core() -> &'static Library {
    library(&["Init.Core"])
}

#[test]
fn accepts_true_and_rejects_false() {
    let (mut h, mut scope) = (Heap::default(), core().scope());
    let (t, f, intro) = (h.konst("True", &[]), h.konst("False", &[]), h.konst("True.intro", &[]));
    let good = h.thm("lf.t", &[], t, intro);
    let bad = h.thm("lf.f", &[], f, intro);
    assert_eq!(check(&mut scope, &[good, bad])[0], Verdict::Accepted);
    let mut scope = core().scope();
    let v = check(&mut scope, &[bad, good]);
    assert!(rejected(&v[0]), "{v:?}");
    assert_eq!(v[1], Verdict::Accepted);
}

#[test]
fn later_declarations_use_earlier_ones() {
    let (mut h, mut scope) = (Heap::default(), core().scope());
    let nat = h.konst("Nat", &[]);
    let (lit1, lit2) = (h.small(1), h.small(2));
    let one_def = h.def("lf.one", &[], nat, lit1, 1);
    let lf_one = h.konst("lf.one", &[]);
    let (eq1, eq2, refl1) = (h.nat_eq(lf_one, lit1), h.nat_eq(lf_one, lit2), h.nat_refl(lit1));
    let good = h.thm("lf.one_eq", &[], eq1, refl1);
    let bad = h.thm("lf.one_eq_two", &[], eq2, refl1);
    // One batch, then the same across batches in a fresh scope.
    let v = check(&mut scope, &[one_def, good, bad]);
    assert_eq!(v[..2], [Verdict::Accepted, Verdict::Accepted]);
    assert!(rejected(&v[2]), "{v:?}");
    let mut scope = core().scope();
    assert_eq!(one(&mut scope, one_def), Verdict::Accepted);
    assert_eq!(one(&mut scope, good), Verdict::Accepted);
    assert!(rejected(&one(&mut scope, bad)));
    // Without the definition the theorem mentions nothing known.
    let mut scope = core().scope();
    assert!(rejected(&one(&mut scope, good)));
}

#[test]
fn rejects_ill_formed_declarations() {
    let (mut h, mut scope) = (Heap::default(), core().scope());
    let (nat, t, intro) = (h.konst("Nat", &[]), h.konst("True", &[]), h.konst("True.intro", &[]));
    let zero = h.small(0);
    let not_a_prop = h.thm("lf.b1", &[], nat, zero);
    let mismatch = h.def("lf.b2", &[], nat, intro, 1);
    let nothing = h.konst("lf.nothing", &[]);
    let unknown = h.thm("lf.b3", &[], t, nothing);
    let loose = h.bvar(0);
    let loose = h.thm("lf.b4", &[], t, loose);
    let redeclared = h.thm("True.intro", &[], t, intro);
    for (why, item) in [
        ("not a proposition", not_a_prop),
        ("type mismatch", mismatch),
        ("unknown constant lf.nothing", unknown),
        ("loose bound variable", loose),
        ("True.intro has already been declared", redeclared),
    ] {
        let v = one(&mut scope, item);
        assert!(matches!(&v, Verdict::Rejected(m) if m.contains(why)), "{why}: {v:?}");
    }
    let twice = h.thm("lf.twice", &[], t, intro);
    assert_eq!(one(&mut scope, twice), Verdict::Accepted);
    assert!(rejected(&one(&mut scope, twice)));
    let v = check(&mut scope, &[h.thm("lf.pair", &[], t, intro), h.thm("lf.pair", &[], t, intro)]);
    assert_eq!(v[0], Verdict::Accepted);
    assert!(rejected(&v[1]), "{v:?}");
}

#[test]
fn checks_universe_parameters() {
    let (mut h, mut scope) = (Heap::default(), core().scope());
    // fun (α : Sort u) (a : α) => a : (α : Sort u) → α → α
    let u = h.param("u");
    let sort_u = h.sort(u);
    let (b0, b1) = (h.bvar(0), h.bvar(1));
    let inner_ty = h.pi(b0, b1);
    let ty = h.pi(sort_u, inner_ty);
    let inner = h.lam(b0, b0);
    let value = h.lam(sort_u, inner);
    assert_eq!(one(&mut scope, h.def("lf.id", &["u"], ty, value, 1)), Verdict::Accepted);
    let v = one(&mut scope, h.def("lf.id0", &[], ty, value, 1));
    assert!(rejected(&v), "undeclared parameter: {v:?}");
    let v = one(&mut scope, h.def("lf.id2", &["u", "u"], ty, value, 1));
    assert!(rejected(&v), "duplicate parameter: {v:?}");
    // Instantiating it: lf.id.{1} Nat 3 = 3.
    let one_l = h.succ(Obj::boxed(0));
    let (id1, nat, three) = (h.konst("lf.id", &[one_l]), h.konst("Nat", &[]), h.small(3));
    let applied = h.app(id1, &[nat, three]);
    let (eq, refl) = (h.nat_eq(applied, three), h.nat_refl(three));
    assert_eq!(one(&mut scope, h.thm("lf.id_three", &[], eq, refl)), Verdict::Accepted);
}

#[test]
fn reduces_literals_like_lean() {
    let (mut h, mut scope) = (Heap::default(), core().scope());
    let (two, four, five) = (h.small(2), h.small(4), h.small(5));
    let add = h.konst("Nat.add", &[]);
    let sum = h.app(add, &[two, two]);
    let (eq4, eq5, refl4) = (h.nat_eq(sum, four), h.nat_eq(sum, five), h.nat_refl(four));
    assert_eq!(one(&mut scope, h.thm("lf.sum", &[], eq4, refl4)), Verdict::Accepted);
    assert!(rejected(&one(&mut scope, h.thm("lf.sum5", &[], eq5, refl4))));
    // 2^64 * 2^64 = 2^128, with operands and result beyond a boxed scalar.
    let (a, c, wrong) = (h.big(&[0, 1]), h.big(&[0, 0, 1]), h.big(&[1, 0, 1]));
    let (a, c, wrong) = (h.nat(a), h.nat(c), h.nat(wrong));
    let mul = h.konst("Nat.mul", &[]);
    let product = h.app(mul, &[a, a]);
    let (eq, refl, bad) = (h.nat_eq(product, c), h.nat_refl(c), h.nat_eq(product, wrong));
    assert_eq!(one(&mut scope, h.thm("lf.big", &[], eq, refl)), Verdict::Accepted);
    assert!(rejected(&one(&mut scope, h.thm("lf.big_wrong", &[], bad, refl))));
}

#[test]
fn gives_up_on_what_it_does_not_take() {
    let (mut h, mut scope) = (Heap::default(), core().scope());
    let (nat, t, zero) = (h.konst("Nat", &[]), h.konst("True", &[]), h.small(0));
    let fvar = h.fvar();
    let v = one(&mut scope, h.thm("lf.g1", &[], t, fvar));
    assert!(gave_up(&v), "free variable: {v:?}");
    for (name, safety) in [("lf.unsafe", 0), ("lf.partial", 2)] {
        let v = one(&mut scope, h.def(name, &[], nat, zero, safety));
        assert!(gave_up(&v), "{name}: {v:?}");
    }
    // What mentions a constant that was not taken has no answer either, and neither has
    // what mentions that in turn.
    let unsafe_c = h.konst("lf.unsafe", &[]);
    let v = one(&mut scope, h.def("lf.user", &[], nat, unsafe_c, 1));
    assert!(gave_up(&v), "{v:?}");
    let user = h.konst("lf.user", &[]);
    let v = one(&mut scope, h.def("lf.user2", &[], nat, user, 1));
    assert!(gave_up(&v), "{v:?}");
    // Mutual definitions and inductive declarations are the stock kernel's.
    let v = one(&mut scope, Item::Check(h.ctor(5, &[Obj::boxed(0)], &[])));
    assert!(gave_up(&v), "{v:?}");
    let v = one(&mut scope, Item::Check(Obj::boxed(4)));
    assert!(gave_up(&v), "{v:?}");
    // Once the stock kernel has decided, the constant can be handed over and used.
    let Item::Check(decl) = h.def("lf.unsafe", &[], nat, zero, 1) else {
        unreachable!()
    };
    assert_eq!(one(&mut scope, Item::Given(decl)), Verdict::Held);
    assert_eq!(one(&mut scope, h.def("lf.user", &[], nat, unsafe_c, 1)), Verdict::Accepted);
}

#[test]
fn a_scope_may_declare_names_the_library_only_mentions() {
    let lib = core();
    // `x` is a binder name all over the library, so its node is the library's, shared by
    // every scope, and must not pick up a scope's declaration.
    assert!(lib.mentions("x") && !lib.declares("x"));
    let mut h = Heap::default();
    let (nat, five, x) = (h.konst("Nat", &[]), h.small(5), h.konst("x", &[]));
    let def_x = h.def("x", &[], nat, five, 1);
    let (eq, refl) = (h.nat_eq(x, five), h.nat_refl(five));
    let uses_x = h.thm("lf.x_eq", &[], eq, refl);
    let mut with = lib.scope();
    assert_eq!(check(&mut with, &[def_x, uses_x]), [Verdict::Accepted, Verdict::Accepted]);
    let mut without = lib.scope();
    assert!(rejected(&one(&mut without, uses_x)));
    assert!(!lib.declares("x"));
    // Still usable after the other scope is gone.
    drop(without);
    let six = h.small(6);
    let (eq6, refl6) = (h.nat_eq(x, six), h.nat_refl(six));
    assert!(rejected(&one(&mut with, h.thm("lf.x_eq6", &[], eq6, refl6))));
}

fn keys(out: &[Outcome]) -> Vec<Key> {
    out.iter().map(|o| o.key.expect("declaration was read")).collect()
}

#[test]
fn keys_follow_content_and_dependencies() {
    let mut h = Heap::default();
    let nat = h.konst("Nat", &[]);
    let (lit1, lit2) = (h.small(1), h.small(2));
    let lf_one = h.konst("lf.one", &[]);
    let (eq, refl) = (h.nat_eq(lf_one, lf_one), h.nat_refl(lf_one));
    let thm = h.thm("lf.self_eq", &[], eq, refl);
    let run = |def: Item| {
        let mut scope = core().scope();
        // SAFETY: the objects live in `h`.
        let out = unsafe { scope.check(&[def, thm], &opts(1)) };
        assert!(out.iter().all(|o| o.verdict == Verdict::Accepted));
        keys(&out)
    };
    let a = run(h.def("lf.one", &[], nat, lit1, 1));
    let again = run(h.def("lf.one", &[], nat, lit1, 1));
    let b = run(h.def("lf.one", &[], nat, lit2, 1));
    assert_eq!(a, again, "equal content, built from different objects");
    assert_ne!(a[0], b[0], "the definition changed");
    assert_ne!(a[1], b[1], "the theorem's text is the same but what it depends on changed");
}

#[test]
fn known_keys_are_not_checked_again() {
    let (lib, _, items) = replay_input("Init.Data.Nat.Basic");
    // SAFETY: the objects live in the module mapping.
    let first = unsafe { lib.scope().check(&items, &opts(2)) };
    let accepted: HashSet<Key> = first
        .iter()
        .filter(|o| o.verdict == Verdict::Accepted)
        .map(|o| o.key.unwrap())
        .collect();
    assert!(accepted.len() > 400);
    let known = |k: &Key| accepted.contains(k);
    let o = Options {
        known: Some(&known),
        ..opts(2)
    };
    let second = unsafe { lib.scope().check(&items, &o) };
    assert_eq!(keys(&first), keys(&second));
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.verdict, b.verdict);
        assert_eq!(b.cached, b.verdict == Verdict::Accepted);
    }
}

#[test]
fn replays_library_modules() {
    for name in [
        "Init.Data.Nat.Basic",
        "Init.Data.Option.Basic",
        "Init.Data.List.Basic",
        "Init.Data.Fin.Lemmas",
    ] {
        let (lib, consts, items) = replay_input(name);
        let v = check(&mut lib.scope(), &items);
        let mut checked = 0;
        for (c, v) in consts.iter().zip(&v) {
            match item(c) {
                Item::Check(_) => {
                    assert_eq!(*v, Verdict::Accepted, "{name}: {}", c.name);
                    checked += 1;
                }
                Item::Given(_) => assert_eq!(*v, Verdict::Held, "{name}: {}", c.name),
            }
        }
        assert!(checked > 100, "{name}: only {checked} declarations checked");
    }
}

#[test]
fn verdicts_and_keys_do_not_depend_on_threads_or_batching() {
    let (lib, _, items) = replay_input("Init.Data.Option.Basic");
    // SAFETY: the objects live in the module mapping.
    let whole = unsafe { lib.scope().check(&items, &opts(1)) };
    for (threads, batch) in [(3, items.len()), (1, 1), (2, 7)] {
        let mut scope = lib.scope();
        let mut out = Vec::new();
        let mut at = 0;
        while at < items.len() {
            // An inductive block stays in one batch.
            let mut end = (at + batch).min(items.len());
            let block = |i: usize| {
                matches!(items[i], Item::Given(o)
                    if matches!(unsafe { o.ctor() }, Ok(tag::INFO_INDUCT | tag::INFO_CTOR | tag::INFO_REC)))
            };
            while end < items.len() && block(end - 1) && block(end) {
                end += 1;
            }
            out.extend(unsafe { scope.check(&items[at..end], &opts(threads)) });
            at = end;
        }
        assert_eq!(keys(&whole), keys(&out), "threads {threads}, batch {batch}");
        for (a, b) in whole.iter().zip(&out) {
            assert_eq!(a.verdict, b.verdict, "threads {threads}, batch {batch}");
        }
    }
}

#[test]
fn scopes_on_other_threads_do_not_see_each_other() {
    let (lib, _, items) = replay_input("Init.Data.Option.Basic");
    std::thread::scope(|s| {
        let runs: Vec<_> = (0..3)
            .map(|_| {
                s.spawn(|| {
                    // SAFETY: the objects live in the module mapping.
                    let out = unsafe { lib.scope().check(&items, &opts(2)) };
                    out.iter()
                        .filter(|o| matches!(o.verdict, Verdict::Accepted | Verdict::Held))
                        .count()
                })
            })
            .collect();
        for r in runs {
            assert_eq!(r.join().unwrap(), items.len());
        }
    });
}

/// The two halves used apart, as a server with its own threads would: one thread reads the
/// batch, others run the jobs.
#[test]
fn jobs_run_on_threads_the_caller_owns() {
    let (lib, _, items) = replay_input("Init.Data.Option.Basic");
    let mut scope = lib.scope();
    // SAFETY: the objects live in the module mapping.
    let (mut out, jobs) = unsafe { scope.add(&items, None) };
    let o = Options::default();
    let scope = &scope;
    let verdicts: Vec<(usize, Verdict)> = std::thread::scope(|s| {
        let halves: Vec<_> = jobs
            .chunks(jobs.len().div_ceil(2))
            .map(|part| {
                std::thread::Builder::new()
                    .stack_size(64 << 20)
                    .spawn_scoped(s, move || {
                        let mut w = scope.worker();
                        part.iter()
                            .rev()
                            .map(|j| (j.item, w.check(j, o.steps, o.arena_bytes)))
                            .collect::<Vec<_>>()
                    })
                    .unwrap()
            })
            .collect();
        halves.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(verdicts.len(), jobs.len());
    for (i, v) in verdicts {
        out[i].verdict = v;
    }
    assert!(out.iter().all(|o| matches!(o.verdict, Verdict::Accepted | Verdict::Held)));
}

/// What a scope reads from Lean objects is what nano-lean's own importer builds from the
/// same `.olean` file.
#[test]
fn reads_declarations_as_the_importer_does() {
    for name in ["Init.Data.Option.Basic", "Init.Data.List.Basic"] {
        let (lib, _, items) = replay_input(name);
        let mut scope = lib.scope();
        check(&mut scope, &items);
        let full = library(&[name]);
        let ours = scope.structures();
        assert_eq!(ours.len(), items.len());
        for (n, s) in ours {
            assert_eq!(full.structure_of(&n), Some(s), "{name}: {n}");
        }
    }
}

/// Real proofs under new names: with their own statement they pass, with `False` as the
/// statement or with the universe parameters dropped they do not.
#[test]
fn renamed_proofs_pass_and_mutated_ones_do_not() {
    let (lib, consts, items) = replay_input("Init.Data.Nat.Basic");
    let mut scope = lib.scope();
    check(&mut scope, &items);
    let mut h = Heap::default();
    let falsum = h.konst("False", &[]);
    let (mut copies, mut falses, mut bare) = (Vec::new(), Vec::new(), Vec::new());
    for (i, c) in consts.iter().filter(|c| c.kind == tag::THM).enumerate() {
        // SAFETY: `c.info` is a `ConstantInfo.thmInfo` of the mapped module.
        let (params, ty, value) = unsafe {
            let val = c.info.field(0).unwrap();
            let cv = val.field(0).unwrap();
            (cv.field(1).unwrap(), cv.field(2).unwrap(), val.field(1).unwrap())
        };
        let mut thm = |name: String, params: Obj, ty: Obj| {
            let (n, all) = (h.name(&name), h.all(&name));
            let cv = h.ctor(0, &[n, params, ty], &[]);
            let val = h.ctor(0, &[cv, value, all], &[]);
            Item::Check(h.ctor(2, &[val], &[]))
        };
        copies.push(thm(format!("lf.copy.{i}"), params, ty));
        falses.push(thm(format!("lf.false.{i}"), params, falsum));
        if !params.is_scalar() {
            bare.push(thm(format!("lf.bare.{i}"), Obj::boxed(0), ty));
        }
    }
    assert!(copies.len() > 300 && bare.len() > 3, "{} {}", copies.len(), bare.len());
    assert!(check(&mut scope, &copies).iter().all(|v| *v == Verdict::Accepted));
    let v = check(&mut scope, &falses);
    assert!(v.iter().all(rejected), "{:?}", v.iter().find(|v| !rejected(v)));
    let v = check(&mut scope, &bare);
    assert!(v.iter().all(rejected), "{:?}", v.iter().find(|v| !rejected(v)));
}

#[test]
fn a_spent_budget_is_not_a_rejection() {
    let (lib, _, items) = replay_input("Init.Data.Nat.Basic");
    let o = Options {
        steps: 1,
        ..opts(2)
    };
    // SAFETY: the objects live in the module mapping.
    let out = unsafe { lib.scope().check(&items, &o) };
    assert!(out.iter().all(|o| !rejected(&o.verdict)));
    let spent = out.iter().filter(|o| gave_up(&o.verdict)).count();
    assert!(spent > 100, "only {spent} declarations ran out of budget");
}
