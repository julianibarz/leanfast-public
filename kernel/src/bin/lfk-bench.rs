//! Measurement tool for the kernel wrapper.
//!
//!   lfk-bench load LIBDIR[:LIBDIR..] ROOT.. [-j N]
//!       LFK_VERIFY=1 also checks every declaration of the library; LFK_MODULES=1 lists modules
//!   lfk-bench info LIBDIR[:LIBDIR..] MODULE
//!   lfk-bench replay LIBDIR[:LIBDIR..] MODULE [-j N] [--batch K] [--extra ROOT,..] [--repeat R]
//!
//! `replay` loads the module's imports (plus `--extra` roots that do not import it) as the
//! library and submits the module's own constants, as Lean would while elaborating it.

use lf_kernel::lean::tag;
use lf_kernel::{Item, Library, Options, Verdict, olean};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn rss_mib() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
        .map_or(0, |kb| kb / 1024)
}

fn pct(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut pos = Vec::new();
    let (mut jobs, mut batch, mut repeat, mut extra) = (1usize, usize::MAX, 1usize, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || it.next().expect("option needs a value").clone();
        match a.as_str() {
            "-j" => jobs = val().parse().expect("-j N"),
            "--batch" => batch = val().parse().expect("--batch K"),
            "--repeat" => repeat = val().parse().expect("--repeat R"),
            "--extra" => extra = val().split(',').map(str::to_owned).collect(),
            _ => pos.push(a.clone()),
        }
    }
    let usage = "usage: lfk-bench load|replay LIBDIRS (ROOT..|MODULE) [-j N] [--batch K] [--extra ROOTS] [--repeat R]";
    if pos.len() < 3 {
        eprintln!("{usage}");
        std::process::exit(2);
    }
    let search: Vec<PathBuf> = pos[1].split(':').map(PathBuf::from).collect();
    match pos[0].as_str() {
        "load" => {
            let roots: Vec<&str> = pos[2..].iter().map(String::as_str).collect();
            let t = Instant::now();
            let lib = Library::load(&search, &roots, jobs).unwrap_or_else(|e| panic!("{e}"));
            println!(
                "load: {:.2?}, {} modules, {} declarations, rss {} MiB (Lean {})",
                t.elapsed(),
                lib.modules().len(),
                lib.declarations(),
                rss_mib(),
                lib.lean_version()
            );
            if std::env::var_os("LFK_VERIFY").is_some() {
                let o = Options::default();
                let t = Instant::now();
                let (n, failed) = lib.verify(jobs, o.steps, o.arena_bytes);
                println!(
                    "verify: {n} declarations on {jobs} threads in {:.2?}, {} failures, rss {} MiB",
                    t.elapsed(),
                    failed.len(),
                    rss_mib()
                );
                for (name, v) in failed.iter().take(20) {
                    println!("  {name}: {v:?}");
                }
            }
            if std::env::var_os("LFK_MODULES").is_some() {
                for m in lib.modules() {
                    println!("module {m}");
                }
            }
        }
        "info" => {
            let module = olean::Module::open(&search, &pos[2]).unwrap_or_else(|e| panic!("{e}"));
            println!("imports: {}", module.imports().unwrap_or_else(|e| panic!("{e}")).join(" "));
            for c in module.in_dependency_order().unwrap_or_else(|e| panic!("{e}")) {
                println!("{} kind={} unchecked={}", c.name, c.kind, c.unchecked);
            }
        }
        "replay" => {
            let module = olean::Module::open(&search, &pos[2]).unwrap_or_else(|e| panic!("{e}"));
            let mut roots = module.imports().unwrap_or_else(|e| panic!("{e}"));
            roots.extend(extra);
            let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
            let t = Instant::now();
            let lib = Library::load(&search, &roots, jobs).unwrap_or_else(|e| panic!("{e}"));
            println!(
                "library: {:.2?}, {} modules, {} declarations, rss {} MiB",
                t.elapsed(),
                lib.modules().len(),
                lib.declarations(),
                rss_mib()
            );
            assert!(
                !lib.modules().contains(&module.name),
                "the library already holds {}",
                module.name
            );
            let consts = module.in_dependency_order().unwrap_or_else(|e| panic!("{e}"));
            // A module holds its own copy of auxiliary constants (equation lemmas and the
            // like) that an import already realized; Lean adds those only once.
            let duplicates = consts
                .iter()
                .filter(|c| unsafe { lib.declares_name(olean::name_of(c.info)) })
                .count();
            let items: Vec<Item> = consts
                .iter()
                .filter(|c| !c.unchecked && !unsafe { lib.declares_name(olean::name_of(c.info)) })
                .map(|c| match c.kind {
                    tag::AXIOM | tag::DEFN | tag::THM | tag::OPAQUE => Item::Check(c.info),
                    _ => Item::Given(c.info),
                })
                .collect();
            let opts = Options {
                threads: jobs,
                ..Options::default()
            };
            for round in 0..repeat {
                let mut scope = lib.scope();
                let (mut read, mut check, mut calls) = (Duration::ZERO, Duration::ZERO, Vec::new());
                let (mut acc, mut held, mut rej, mut gave) = (0, 0, 0, 0);
                let (mut kernel, mut slowest) = (Duration::ZERO, (Duration::ZERO, 0usize));
                let t = Instant::now();
                let mut at = 0;
                while at < items.len() {
                    // A block must not be split across batches.
                    let mut end = (at + batch.min(items.len())).min(items.len());
                    let in_block = |i: usize| {
                        matches!(items.get(i), Some(Item::Given(o))
                            if matches!(unsafe { o.ctor() }, Ok(tag::INFO_INDUCT | tag::INFO_CTOR | tag::INFO_REC)))
                    };
                    while end < items.len() && in_block(end - 1) && in_block(end) {
                        end += 1;
                    }
                    let call = Instant::now();
                    // SAFETY: the objects live in `module`'s mappings, which outlive the call.
                    let (out, times) = unsafe { scope.check_timed(&items[at..end], &opts) };
                    calls.push(call.elapsed());
                    read += times.read;
                    check += times.check;
                    for (k, o) in out.iter().enumerate() {
                        kernel += o.check_time;
                        if o.check_time > slowest.0 {
                            slowest = (o.check_time, at + k);
                        }
                        match &o.verdict {
                            Verdict::Accepted => acc += 1,
                            Verdict::Held => held += 1,
                            Verdict::Rejected(m) => {
                                rej += 1;
                                if rej <= 5 {
                                    println!("  rejected: item {}: {m}", at + k);
                                }
                            }
                            Verdict::GaveUp(m) => {
                                gave += 1;
                                if gave <= 5 {
                                    println!("  gave up: item {}: {m}", at + k);
                                }
                            }
                        }
                    }
                    at = end;
                }
                let wall = t.elapsed();
                calls.sort();
                println!(
                    "round {round}: {} items in {} calls, {jobs} threads: wall {wall:.2?} (read+key {read:.2?}, check {check:.2?}, kernel cpu {kernel:.2?})",
                    items.len(),
                    calls.len()
                );
                println!(
                    "  accepted {acc}, held {held}, rejected {rej}, gave up {gave}; not submitted: {} unsafe/partial, {duplicates} already in the library",
                    consts.iter().filter(|c| c.unchecked).count()
                );
                println!(
                    "  per call: median {:.1?}, p90 {:.1?}, p99 {:.1?}, max {:.1?}; slowest declaration {:.1?} (item {}); rss {} MiB",
                    pct(&calls, 0.5),
                    pct(&calls, 0.9),
                    pct(&calls, 0.99),
                    pct(&calls, 1.0),
                    slowest.0,
                    slowest.1,
                    rss_mib()
                );
            }
        }
        _ => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    }
}
