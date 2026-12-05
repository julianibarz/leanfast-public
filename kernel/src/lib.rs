//! Checks new Lean declarations against a library that stays loaded, with the nano-lean kernel.
//!
//! A [`Library`] is read once from `.olean` files and never changes, so any number of threads
//! may use it. A [`Scope`] holds the declarations one file adds on top of it. Declarations are
//! passed as the Lean objects themselves ([`Obj`]): `Lean.Declaration` values to check, and
//! `Lean.ConstantInfo` values for constants the stock kernel has already produced (inductive
//! types with their constructors and recursors).
//!
//! Locks: none in this crate. nano-lean and olean-export take locks only while a library is
//! being loaded (their reader pool); a check touches no lock and no shared mutable state.

mod key;
pub mod lean;
pub mod olean;
mod read;

pub use key::Key;
pub use lean::Obj;

use nano_lean::checker::Limits;
use nano_lean::term::arena::Arena;
use nano_lean::term::decl::Declar;
use nano_lean::term::intern::Store;
use nano_lean::Budget;
use nano_lean::term::outcome::{Decline, Failure};
use nano_lean::value_checker::Session;
use read::{Overlay, Reader, Skip};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Proof terms recurse deeply; nano-lean's own driver gives its workers this much.
const WORKER_STACK_BYTES: usize = 256 << 20;
/// A worker starts over with empty tables once its arena has grown past this.
const SESSION_BYTES: usize = 64 << 20;

/// An immutable set of checked declarations: the import closure of some modules.
pub struct Library {
    // Dropped before `arena`, which it points into.
    store: Box<Store<'static>>,
    #[allow(dead_code)]
    arena: Box<Arena>,
    identity: Key,
    modules: Vec<String>,
    lean_version: String,
    lean_githash: String,
}

// SAFETY: the arena is `!Sync` only because allocating through it is; after `load` nothing
// allocates, and the store's nodes are read-only apart from atomics that are never written.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

#[derive(Debug)]
pub struct LoadError(pub String);

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LoadError {}

impl Library {
    /// Reads `roots` and everything they import from the `.olean` files under `search`, on
    /// `jobs` threads. Unsafe and partial constants are left out, as they are not checkable.
    pub fn load(search: &[PathBuf], roots: &[&str], jobs: usize) -> Result<Self, LoadError> {
        let env = olean_export::Env::load_with(search, roots, jobs.max(1), &|_, _| {})
            .map_err(|e| LoadError(format!("reading .olean files: {e}")))?;
        if !env.header.gmp {
            return Err(LoadError(
                "this Lean was built without GMP; its big-number layout is not supported".into(),
            ));
        }
        let arena = Box::<Arena>::default();
        // SAFETY: the box is never moved out of or reset while `store` exists.
        let arena_ref: &'static Arena = unsafe { &*(&raw const *arena) };
        // `nano_lean::import::from_env` leaves out auxiliary constants (`_simp_1`, `_proof_1`,
        // private names) that nothing in the library mentions, as lean4export does. A later
        // file may mention any of them, so every constant is exported here.
        let nodes = env.names.len() + env.levels.len() + env.exprs.len();
        let mut sink = nano_lean::import::blean::Records::new(arena_ref, nodes);
        let mut ex = olean_export::Exporter::with_sink(&env, &mut sink);
        ex.meta()
            .and_then(|()| env.order.iter().try_for_each(|&c| ex.constant(c)))
            .and_then(|()| ex.finish())
            .map_err(|e| LoadError(format!("exporting the library: {e}")))?;
        let store = sink
            .finish()
            .map_err(|e| LoadError(format!("building the store: {e}")))?;
        let mut h = blake3::Hasher::new();
        h.update(b"lf-kernel library 1");
        h.update(env.header.githash.as_bytes());
        for m in &env.modules {
            h.update(m.as_bytes());
            h.update(&[0]);
            let stamp = olean_export::resolve(search, m)
                .ok()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|md| {
                    let t = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_nanos());
                    (md.len(), t)
                });
            let (len, t) = stamp.unwrap_or_default();
            h.update(&len.to_le_bytes());
            h.update(&t.to_le_bytes());
        }
        Ok(Library {
            store: Box::new(store),
            arena,
            identity: *h.finalize().as_bytes(),
            modules: env.modules.clone(),
            lean_version: env.header.version.clone(),
            lean_githash: env.header.githash.clone(),
        })
    }

    /// What closure keys take the library's content to be. The default covers the Lean commit
    /// and each module's name, file size and modification time; a caller that already has a
    /// content identity for its dependencies should set that instead.
    pub fn identity(&self) -> &Key {
        &self.identity
    }

    pub fn set_identity(&mut self, identity: Key) {
        self.identity = identity;
    }

    pub fn declarations(&self) -> usize {
        self.store.declars.len()
    }

    /// The modules the library holds, in import order.
    pub fn modules(&self) -> &[String] {
        &self.modules
    }

    pub fn lean_version(&self) -> &str {
        &self.lean_version
    }

    pub fn lean_githash(&self) -> &str {
        &self.lean_githash
    }

    /// Whether the library declares a constant of this dotted name.
    pub fn declares(&self, dotted: &str) -> bool {
        self.store
            .dag
            .lookup(self.store.anon, dotted)
            .is_some_and(|n| n.decl_idx().is_some())
    }

    /// Whether the library declares the constant this `Lean.Name` object names.
    ///
    /// # Safety
    /// `name` is a live Lean `Name`.
    pub unsafe fn declares_name(&self, name: Obj) -> bool {
        unsafe { read::find(&self.store, name) }.is_some_and(|n| n.decl_idx().is_some())
    }

    /// Whether the name occurs anywhere in the library, declared or not.
    pub fn mentions(&self, dotted: &str) -> bool {
        self.store.dag.lookup(self.store.anon, dotted).is_some()
    }

    /// A hash of the named declaration's own content (kind, universe parameters, type, value
    /// and the like), with the constants it mentions taken by name. Equal across a library and
    /// a scope exactly when both hold the same declaration; meant for tests and diagnosis.
    pub fn structure_of(&self, dotted: &str) -> Option<Key> {
        let n = self.store.dag.lookup(self.store.anon, dotted)?;
        let d = self.store.declars[n.decl_idx()? as usize];
        Some(structure(None, &d))
    }

    /// Checks every declaration of the library itself, inductive types included, on `threads`
    /// threads. Returns how many were checked and the failures by name. The server never
    /// needs this (Lean checked the library when it was built); it measures the kernel and
    /// audits the loader.
    pub fn verify(&self, threads: usize, steps: u64, arena_bytes: usize) -> (usize, Vec<(String, Verdict)>) {
        let store: &Store<'_> = &self.store;
        let n = store.declars.len();
        let limits = Limits { steps, arena_bytes };
        let next = AtomicUsize::new(0);
        const CHUNK: usize = 64;
        let failures = deep_threads(threads.max(1), || {
            let mut failed = Vec::new();
            let mut session = Session::new(store);
            let mut adapter = nano_lean::checker::Adapter::new(store);
            loop {
                let from = next.fetch_add(CHUNK, Relaxed);
                if from >= n {
                    break;
                }
                for idx in from..(from + CHUNK).min(n) {
                    let r = session.check(idx as u32, limits, Some(&mut adapter), false);
                    let bad = match r {
                        Ok(_) => None,
                        Err(Failure::Rejected(m)) => Some(Verdict::Rejected(m)),
                        Err(f) => Some(Verdict::GaveUp(format!("{}: {}", f.status(), f.reason()))),
                    };
                    if let Some(v) = bad {
                        failed.push((store.declars[idx].name().to_string(), v));
                        session.reset();
                    } else if session.arena().allocated_bytes() > SESSION_BYTES {
                        session.reset();
                    }
                }
            }
            failed
        });
        (n, failures)
    }

    pub fn scope(&self) -> Scope<'_> {
        // SAFETY: the scope borrows the library, so the store outlives the erased reference.
        let base: &'static Store<'static> = unsafe { &*(&raw const *self.store) };
        Scope {
            ov: Overlay::new(base),
            lib: self,
        }
    }
}

/// What to do with one object of a batch.
#[derive(Clone, Copy, Debug)]
pub enum Item {
    /// A `Lean.Declaration` (`axiomDecl`, `defnDecl`, `thmDecl` or `opaqueDecl`) to check.
    Check(Obj),
    /// A `Lean.ConstantInfo` to hold without checking. The constants of one inductive block
    /// (types, then constructors, then recursors) must be adjacent items of one batch.
    Given(Obj),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Type-correct, provided the scope's earlier declarations are.
    Accepted,
    /// A `Given` item was taken.
    Held,
    /// Not type-correct according to this kernel. The text is not Lean's.
    Rejected(String),
    /// No answer: out of budget, or outside what this kernel handles.
    GaveUp(String),
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub verdict: Verdict,
    /// Identifies the declaration together with everything it depends on. `None` when the
    /// declaration could not be read.
    pub key: Option<Key>,
    /// `Accepted` came from `Options::known`, not from a check.
    pub cached: bool,
    /// Time in the kernel for this declaration.
    pub check_time: Duration,
}

#[derive(Clone, Copy)]
pub struct Options<'a> {
    pub threads: usize,
    /// Work budget per declaration, in nano-lean's steps.
    pub steps: u64,
    /// Memory budget per declaration.
    pub arena_bytes: usize,
    /// Keys already accepted; a declaration with such a key is not checked again.
    pub known: Option<&'a (dyn Fn(&Key) -> bool + Sync)>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            threads: 1,
            steps: 200_000_000,
            arena_bytes: 4096 << 20,
            known: None,
        }
    }
}

/// The declarations one file has added to a library so far. One batch at a time.
pub struct Scope<'l> {
    ov: Overlay,
    lib: &'l Library,
}

// SAFETY: as for `Library`. Only `&mut self` methods allocate through the scope's arena or
// write a declaration index, so shared references only ever read.
unsafe impl Send for Scope<'_> {}
unsafe impl Sync for Scope<'_> {}

/// How long the last batch spent outside the kernel.
#[derive(Clone, Copy, Debug, Default)]
pub struct BatchTimes {
    pub read: Duration,
    pub check: Duration,
}

impl Scope<'_> {
    pub fn declarations(&self) -> usize {
        self.ov.store.declars.len()
    }

    /// Name and [`Library::structure_of`] hash of every declaration the scope holds.
    pub fn structures(&self) -> Vec<(String, Key)> {
        let ds = &self.ov.store.declars;
        ds.iter()
            .map(|d| {
                let n = d.name();
                let n = self.ov.interned.get(&n).copied().unwrap_or(n);
                (n.to_string(), structure(Some(&self.ov), d))
            })
            .collect()
    }

    /// Reads the batch, then checks its `Check` items on `opts.threads` threads. Outcomes are
    /// in item order. Later items may use earlier ones, and earlier batches.
    ///
    /// # Safety
    /// Every object is a live Lean object of the type its item states, from a runtime with
    /// the layout of Lean 4.33 built with GMP, and nothing frees or mutates it during the call.
    pub unsafe fn check(&mut self, items: &[Item], opts: &Options<'_>) -> Vec<Outcome> {
        unsafe { self.check_timed(items, opts).0 }
    }

    /// # Safety
    /// As [`Scope::check`].
    pub unsafe fn check_timed(
        &mut self,
        items: &[Item],
        opts: &Options<'_>,
    ) -> (Vec<Outcome>, BatchTimes) {
        let started = Instant::now();
        let (mut out, jobs) = unsafe { self.add(items, opts.known) };
        let read = started.elapsed();
        let started = Instant::now();
        for (i, r, t) in self.run(&jobs, opts) {
            out[i].verdict = r;
            out[i].check_time = t;
        }
        (
            out,
            BatchTimes {
                read,
                check: started.elapsed(),
            },
        )
    }

    /// The first half of [`Scope::check`]: reads the batch and gives every item its key.
    /// Items that need the kernel come back as jobs, with a placeholder verdict in their
    /// outcome; any thread may then run them through a [`Worker`], in any order.
    ///
    /// # Safety
    /// As [`Scope::check`].
    pub unsafe fn add(
        &mut self,
        items: &[Item],
        known: Option<&(dyn Fn(&Key) -> bool + Sync)>,
    ) -> (Vec<Outcome>, Vec<Job>) {
        let mut out: Vec<Outcome> = items
            .iter()
            .map(|_| Outcome {
                verdict: Verdict::GaveUp(String::new()),
                key: None,
                cached: false,
                check_time: Duration::ZERO,
            })
            .collect();
        let jobs = unsafe { self.read(items, known, &mut out) };
        for j in &jobs {
            out[j.item].verdict = Verdict::GaveUp("not checked yet".to_owned());
        }
        (out, jobs)
    }

    /// Kernel state for one thread. While any worker exists the scope cannot take a batch.
    pub fn worker(&self) -> Worker<'_> {
        let store: &Store<'_> = &self.ov.store;
        Worker {
            session: Session::new(store),
            store,
        }
    }

    /// Adds the batch to the store and returns what to check.
    unsafe fn read(
        &mut self,
        items: &[Item],
        known: Option<&(dyn Fn(&Key) -> bool + Sync)>,
        out: &mut [Outcome],
    ) -> Vec<Job> {
        let identity = self.lib.identity;
        let mut reader = Reader::new(&mut self.ov);
        let fail = |o: &mut Outcome, s: Skip| {
            o.verdict = match s {
                Skip::Reject(m) => Verdict::Rejected(m),
                Skip::Unsupported(m) => Verdict::GaveUp(m),
                Skip::Malformed(m) => Verdict::GaveUp(format!("malformed object: {m}")),
            }
        };
        // Names first: the constants of an inductive block mention each other before they
        // are declared, and such a mention must already be the node the declaration will use.
        let mut names = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let (Item::Check(o) | Item::Given(o)) = *item;
            let name = unsafe { Reader::declared_name(o).and_then(|n| reader.reserve(n)) };
            names.push(match name {
                Ok(n) => Some(n),
                Err(s) => {
                    fail(&mut out[i], s);
                    None
                }
            });
        }
        let mut jobs = Vec::new();
        let mut i = 0;
        while i < items.len() {
            // A run of adjacent block constants is keyed as one unit.
            let mut end = i + 1;
            if block_member(items[i]) {
                while end < items.len() && block_member(items[end]) {
                    end += 1;
                }
            }
            let first = reader.ov.offset() + reader.ov.store.declars.len() as u32;
            let mut problem = None;
            for k in i..end {
                let Some(name) = names[k] else {
                    problem.get_or_insert(k);
                    continue;
                };
                if name.decl_idx().is_some() {
                    fail(
                        &mut out[k],
                        Skip::Reject(format!("{name} has already been declared")),
                    );
                    problem.get_or_insert(k);
                    continue;
                }
                let d = unsafe {
                    match items[k] {
                        Item::Check(o) => reader.declaration(o, name),
                        Item::Given(o) => reader.constant_info(o, name),
                    }
                };
                match d {
                    Ok(d) => {
                        reader.ov.push(d);
                    }
                    Err(s) => {
                        reader.ov.unavailable.insert(name);
                        fail(&mut out[k], s);
                        problem.get_or_insert(k);
                    }
                }
            }
            let key = if problem.is_some() {
                Err(Skip::Unsupported(
                    "a constant of the same inductive block could not be taken".to_owned(),
                ))
            } else {
                let mut w = key::Writer::new(key::View::of(reader.ov), first);
                for d in &reader.ov.store.declars[(first - reader.ov.offset()) as usize..] {
                    w.declaration(d);
                }
                w.finish(&identity)
            };
            match key {
                Ok(key) => {
                    for k in i..end {
                        let idx = first + (k - i) as u32;
                        let d: Declar<'static> = reader.ov.store.declar(idx);
                        let key = if end - i == 1 {
                            key
                        } else {
                            key::member(&key, &d.name().to_string())
                        };
                        reader.ov.keys.push(key);
                        reader.ov.unavailable.remove(&d.name());
                        out[k].key = Some(key);
                        match items[k] {
                            Item::Given(_) => out[k].verdict = Verdict::Held,
                            Item::Check(_) if known.is_some_and(|f| f(&key)) => {
                                out[k].verdict = Verdict::Accepted;
                                out[k].cached = true;
                            }
                            Item::Check(_) => jobs.push(Job { item: k, idx }),
                        }
                    }
                }
                Err(s) => {
                    reader.ov.retract(first);
                    let why = match s {
                        Skip::Reject(m) => Verdict::Rejected(m),
                        Skip::Unsupported(m) => Verdict::GaveUp(m),
                        Skip::Malformed(m) => Verdict::GaveUp(m.to_owned()),
                    };
                    for k in i..end {
                        if problem != Some(k) && matches!(&out[k].verdict, Verdict::GaveUp(m) if m.is_empty())
                        {
                            out[k].verdict = why.clone();
                        }
                        if let Some(n) = names[k] {
                            reader.ov.unavailable.insert(n);
                        }
                    }
                }
            }
            i = end;
        }
        jobs
    }

    /// Runs the jobs: on the calling thread when one thread is asked for, otherwise on scoped
    /// threads that each own a worker and take the next job from a shared counter.
    fn run(&self, jobs: &[Job], opts: &Options<'_>) -> Vec<(usize, Verdict, Duration)> {
        if jobs.is_empty() {
            return Vec::new();
        }
        let next = AtomicUsize::new(0);
        let work = |deep: bool| {
            let mut done = Vec::new();
            let mut worker = self.worker();
            loop {
                let j = next.fetch_add(1, Relaxed);
                let Some(job) = jobs.get(j) else {
                    break;
                };
                let started = Instant::now();
                let (verdict, starved) = worker.check_job(job, opts.steps, opts.arena_bytes);
                done.push((job.item, verdict, started.elapsed(), starved && !deep));
            }
            done
        };
        let threads = opts.threads.clamp(1, jobs.len());
        let mut done = if threads == 1 {
            work(false)
        } else {
            deep_threads(threads, || work(true))
        };
        // The caller's stack was too small for these; a deep one settles them.
        let again: Vec<Job> = done
            .iter()
            .filter(|d| d.3)
            .map(|d| *jobs.iter().find(|j| j.item == d.0).expect("job of the item"))
            .collect();
        if !again.is_empty() {
            let redo = deep_threads(1, || {
                let mut worker = self.worker();
                again
                    .iter()
                    .map(|job| {
                        let started = Instant::now();
                        let (v, _) = worker.check_job(job, opts.steps, opts.arena_bytes);
                        (job.item, v, started.elapsed(), false)
                    })
                    .collect::<Vec<_>>()
            });
            done.retain(|d| !d.3);
            done.extend(redo);
        }
        done.into_iter().map(|(i, v, t, _)| (i, v, t)).collect()
    }
}

/// Runs `f` on `n` threads with stacks deep enough for any proof term the budgets allow.
fn deep_threads<T: Send>(n: usize, f: impl Fn() -> Vec<T> + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|_| {
                std::thread::Builder::new()
                    .stack_size(WORKER_STACK_BYTES)
                    .spawn_scoped(s, &f)
                    .expect("spawn kernel worker")
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("kernel worker does not unwind"))
            .collect()
    })
}

/// A declaration of a scope that is waiting for the kernel.
#[derive(Clone, Copy, Debug)]
pub struct Job {
    /// Position in the batch that [`Scope::add`] was given.
    pub item: usize,
    idx: u32,
}

/// One thread's kernel state over a scope: tables and an arena that later checks reuse.
pub struct Worker<'s> {
    session: Session<'s>,
    store: &'s Store<'s>,
}

impl Worker<'_> {
    /// Checks one declaration on the calling thread. A proof too deep for this thread's stack
    /// comes back as `GaveUp`; [`Scope::check`] retries those on a 256 MiB stack.
    pub fn check(&mut self, job: &Job, steps: u64, arena_bytes: usize) -> Verdict {
        self.check_job(job, steps, arena_bytes).0
    }

    /// The verdict, and whether the thread's stack was what ran out.
    fn check_job(&mut self, job: &Job, steps: u64, arena_bytes: usize) -> (Verdict, bool) {
        let limits = Limits { steps, arena_bytes };
        let session = &mut self.session;
        let r = catch_unwind(AssertUnwindSafe(|| session.check(job.idx, limits, None, false)));
        let mut starved = false;
        let verdict = match r {
            Ok(Ok(_)) => Verdict::Accepted,
            Ok(Err(Failure::Rejected(m))) => Verdict::Rejected(m),
            Ok(Err(f)) => {
                starved = matches!(f, Failure::Declined(Decline::Exhausted(Budget::Stack)));
                Verdict::GaveUp(format!("{}: {}", f.status(), f.reason()))
            }
            Err(p) => {
                let m = p
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| p.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                Verdict::GaveUp(format!("kernel panic: {m}"))
            }
        };
        if verdict != Verdict::Accepted {
            // A failed or unwound check leaves tables that must not be reused.
            self.session = Session::new(self.store);
        } else if self.session.arena().allocated_bytes() > SESSION_BYTES {
            self.session.reset();
        }
        (verdict, starved)
    }
}

fn structure(ov: Option<&Overlay>, d: &Declar<'static>) -> Key {
    let mut w = key::Writer::new(key::View::structure(ov), u32::MAX);
    w.declaration(d);
    w.finish(&[0; 32]).unwrap_or([0; 32])
}

fn block_member(item: Item) -> bool {
    let Item::Given(o) = item else {
        return false;
    };
    // SAFETY: the caller of `Scope::check` vouches for the object.
    matches!(
        unsafe { o.ctor() },
        Ok(lean::tag::INFO_INDUCT | lean::tag::INFO_CTOR | lean::tag::INFO_REC)
    )
}
